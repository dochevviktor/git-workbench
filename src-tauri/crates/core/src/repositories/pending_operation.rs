//! Which Git operation is in progress in a worktree, read from the files Git leaves behind.
//!
//! Git has no command that answers this. It keeps the state of an interrupted merge, rebase,
//! cherry-pick or revert in files of the worktree's own Git directory, and the services that
//! commit, resolve conflicts, recover and change references all have to agree on what those files
//! mean. This module is that one reading.
//!
//! Every `git_dir` here is the directory of the *worktree* (`.git/worktrees/<name>` for a linked
//! one): `MERGE_HEAD` and its relatives are per-worktree state.
//!
//! Two readers of Git's metadata files exist on purpose. [`read_git_dir_text`] treats everything it
//! cannot use as absent, because a commit composer must open whatever the state of a message file.
//! [`git_dir_text`] refuses what it cannot read safely, because the snapshot that guards a conflict
//! resolution must know the difference. The names of the two sides are only shown, so
//! [`read_operation_info`] does without a file it cannot read. The same split separates
//! [`optional_output`] from [`optional_trimmed_output`].

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::stash_application::read_stash_application;
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;
use crate::text::{strip_final_newline, truncate_utf16};

const COMMIT_READ_TIMEOUT_MS: u64 = 10_000;
const COMMIT_READ_OUTPUT_LIMIT: usize = 1024 * 1024;
const CONFLICT_READ_TIMEOUT_MS: u64 = 15_000;
const CONFLICT_LABEL_OUTPUT_LIMIT: usize = 8 * 1024;

/// The largest metadata file either reader accepts.
const METADATA_BYTE_LIMIT: u64 = 64 * 1024;

/// `repositoryCommitPendingOperationSchema`: the operation a worktree is in the middle of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryCommitPendingOperation {
    Stash,
    Merge,
    Squash,
    CherryPick,
    Revert,
    Rebase,
}

impl RepositoryCommitPendingOperation {
    /// The contract's spelling. For a merge, cherry-pick, revert or rebase it is also the name of
    /// the Git command that owns the operation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stash => "stash",
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Rebase => "rebase",
        }
    }
}

/// `repositoryConflictOperationSchema`: the operation a conflict belongs to. A squash merge
/// conflicts as a merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryConflictOperation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Stash,
    Unknown,
}

impl RepositoryConflictOperation {
    /// The contract's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Stash => "stash",
            Self::Unknown => "unknown",
        }
    }
}

/// Where a rebase stands with respect to an `edit` step: the `rebaseEdit` field of the commit
/// context and of the recovery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RebaseEditState {
    /// The rebase is not stopped at an `edit` step.
    None,
    /// The commit chosen for editing is still as it was.
    NeedsAmend,
    /// The commit was changed; the rebase can go on.
    ReadyToContinue,
}

/// How a conflict's operation and its two sides are named to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationInfo {
    pub operation: RepositoryConflictOperation,
    pub operation_label: String,
    pub ours_label: String,
    pub theirs_label: String,
}

/// A conflict request that cannot be served, with a message for the user. The facade recognises
/// it with [`Error::downcast_ref`] and turns it into an expected failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ConflictRequestError {
    pub message: String,
}

impl ConflictRequestError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<ConflictRequestError> for Error {
    fn from(error: ConflictRequestError) -> Self {
        Error::other(error)
    }
}

/// The operation in progress in the worktree, or `None`.
///
/// The reference workflows use it too: they must not check out while a sequencer is running. The
/// only failure is a stash-application record that exists but cannot be trusted
/// (`OPERATION_FAILED`, from [`read_stash_application`]).
pub async fn detect_pending_operation(git_dir: &Path) -> Result<Option<RepositoryCommitPendingOperation>> {
    use RepositoryCommitPendingOperation as Pending;

    // Rebase owns replay conflicts even when Git also leaves CHERRY_PICK_HEAD.
    if path_exists(&git_dir.join("rebase-merge")).await || path_exists(&git_dir.join("rebase-apply")).await {
        return Ok(Some(Pending::Rebase));
    }
    if path_exists(&git_dir.join("MERGE_HEAD")).await {
        return Ok(Some(Pending::Merge));
    }
    if path_exists(&git_dir.join("CHERRY_PICK_HEAD")).await {
        return Ok(Some(Pending::CherryPick));
    }
    if path_exists(&git_dir.join("REVERT_HEAD")).await {
        return Ok(Some(Pending::Revert));
    }
    // Between two picks of a series only the sequencer's list tells what is running.
    let todo = read_git_dir_text(git_dir, "sequencer/todo").await.unwrap_or_default();
    if has_line_starting(&todo, "pick ") {
        return Ok(Some(Pending::CherryPick));
    }
    if has_line_starting(&todo, "revert ") {
        return Ok(Some(Pending::Revert));
    }
    if path_exists(&git_dir.join("SQUASH_MSG")).await {
        return Ok(Some(Pending::Squash));
    }
    if read_stash_application(git_dir).await?.is_some() {
        return Ok(Some(Pending::Stash));
    }
    Ok(None)
}

/// The operation behind an interrupted `--no-commit` cherry-pick or revert of exactly one commit:
/// `Some(CherryPick)`, `Some(Revert)` or `None`, never another member.
///
/// Such an operation is over as soon as its result is committed, but Git keeps its sequencer
/// state; the caller ends it with `git <operation> --quit`.
pub async fn read_single_no_commit_operation(git_dir: &Path) -> Option<RepositoryCommitPendingOperation> {
    let options = read_git_dir_text(git_dir, "sequencer/opts").await?;
    if !sets_no_commit(&options) {
        return None;
    }
    let todo = read_git_dir_text(git_dir, "sequencer/todo").await?;
    let mut steps = todo
        .split('\n')
        .filter(|line| line.starts_with("pick ") || line.starts_with("revert "));
    let step = steps.next()?;
    if steps.next().is_some() {
        return None;
    }
    Some(if step.starts_with("pick ") {
        RepositoryCommitPendingOperation::CherryPick
    } else {
        RepositoryCommitPendingOperation::Revert
    })
}

/// Identifies the pause of an interactive rebase at an `edit` step without treating an ordinary
/// rebase as amendable. `head_commit` is the commit `HEAD` points at, `None` on an unborn branch.
///
/// Fails only when Git cannot be run or does not finish; a commit Git cannot show counts as not
/// amended yet.
pub async fn read_rebase_edit_state(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    head_commit: Option<&str>,
) -> Result<RebaseEditState> {
    let Some(head_commit) = head_commit.filter(|commit| !commit.is_empty()) else {
        return Ok(RebaseEditState::None);
    };
    let done = read_git_dir_text(git_dir, "rebase-merge/done")
        .await
        .unwrap_or_default();
    let last = done
        .split('\n')
        .rfind(|line| !line.is_empty() && !line.starts_with('#'));
    if !last.is_some_and(|line| line.starts_with("edit ")) {
        return Ok(RebaseEditState::None);
    }
    let stopped = match read_git_dir_text(git_dir, "rebase-merge/stopped-sha").await {
        Some(stopped) => Some(stopped),
        None => read_git_dir_text(git_dir, "rebase-apply/stopped-sha").await,
    };
    let Some(stopped) = stopped.filter(|stopped| is_object_id(stopped)) else {
        return Ok(RebaseEditState::None);
    };
    // The commit service records an amend made here. The record holds for exactly that result.
    let amended = read_git_dir_text(git_dir, "rebase-merge/git-workbench-amended").await;
    if amended.is_some_and(|amended| amended == format!("{stopped}\n{head_commit}")) {
        return Ok(RebaseEditState::ReadyToContinue);
    }
    // Git records the commit it stopped with. Any other is an amend, whatever it changed.
    let to_amend = read_git_dir_text(git_dir, "rebase-merge/amend").await;
    if let Some(to_amend) = to_amend.filter(|commit| is_object_id(commit)) {
        return Ok(if to_amend == head_commit {
            RebaseEditState::NeedsAmend
        } else {
            RebaseEditState::ReadyToContinue
        });
    }
    // The commit had conflicts, so it is not there to be amended before the rebase continues.
    if stopped == head_commit {
        return Ok(RebaseEditState::NeedsAmend);
    }
    let show = |commit: &str| git_args!["show", "-s", "--format=%T%x00%an%x00%ae%x00%B", commit];
    let (original_args, current_args) = (show(&stopped), show(head_commit));
    let (original, current) = tokio::try_join!(
        optional_output(runner, cwd, &original_args),
        optional_output(runner, cwd, &current_args),
    )?;
    Ok(match (original, current) {
        (Some(original), Some(current))
            if normalize_edit_signature(&original) != normalize_edit_signature(&current) =>
        {
            RebaseEditState::ReadyToContinue
        }
        _ => RebaseEditState::NeedsAmend,
    })
}

fn normalize_edit_signature(value: &str) -> String {
    let mut normalized = normalize_line_endings(value);
    normalized.truncate(normalized.trim_end_matches('\n').len());
    normalized
}

/// The operation as the subject of a sentence ("A merge is in progress, ...").
pub fn pending_operation_label(operation: RepositoryCommitPendingOperation) -> &'static str {
    match operation {
        RepositoryCommitPendingOperation::Stash => "A stash application",
        RepositoryCommitPendingOperation::Merge => "A merge",
        RepositoryCommitPendingOperation::Squash => "A squash merge",
        RepositoryCommitPendingOperation::CherryPick => "A cherry-pick",
        RepositoryCommitPendingOperation::Revert => "A revert",
        RepositoryCommitPendingOperation::Rebase => "A rebase",
    }
}

/// Names the operation in progress and what its two conflict sides are, in the direction Git uses
/// them: during a rebase "ours" is the base and "theirs" the commit being replayed.
///
/// A metadata file that cannot be read safely costs only the name it holds, and a record of a stash
/// application that cannot be trusted makes the operation unknown: the conflicts are still there to
/// be resolved. Fails only when Git cannot be run or does not finish.
pub async fn read_operation_info(runner: &dyn GitRun, cwd: &Path, git_dir: &Path) -> Result<OperationInfo> {
    use RepositoryCommitPendingOperation as Pending;

    let pending = detect_pending_operation(git_dir).await.unwrap_or(None);
    let current_branch = optional_trimmed_output(runner, cwd, &git_args!["branch", "--show-current"]).await?;
    // A rebase detaches HEAD and remembers the branch it will put back.
    let rebase_branch = if pending == Some(Pending::Rebase) {
        first_name(git_dir, ["rebase-merge/head-name", "rebase-apply/head-name"]).await
    } else {
        None
    };
    let current = current_branch
        .or(rebase_branch)
        .unwrap_or_else(|| String::from("current branch"));
    let current = short_reference(&current);
    let ours_label = format!("Current '{current}'");

    Ok(match pending {
        Some(Pending::Stash) => {
            let application = read_stash_application(git_dir).await.unwrap_or(None);
            let source = application
                .as_ref()
                .map_or("", |application| truncate_utf16(&application.source, 7));
            OperationInfo {
                operation: RepositoryConflictOperation::Stash,
                operation_label: format!("Applying stash {source} to '{current}'"),
                ours_label,
                theirs_label: String::from("Stashed changes"),
            }
        }
        Some(Pending::Squash) => OperationInfo {
            operation: RepositoryConflictOperation::Merge,
            operation_label: format!("Squashing commits into '{current}'"),
            ours_label,
            theirs_label: String::from("Squashed changes"),
        },
        Some(Pending::Merge) => {
            let incoming = match name_text(git_dir, "MERGE_HEAD").await {
                Some(incoming) => name_revision(runner, cwd, &incoming).await?,
                None => None,
            }
            .unwrap_or_else(|| String::from("incoming branch"));
            let incoming = short_reference(&incoming);
            OperationInfo {
                operation: RepositoryConflictOperation::Merge,
                operation_label: format!("Merging branch '{incoming}' into '{current}'"),
                ours_label,
                theirs_label: format!("Merged '{incoming}'"),
            }
        }
        Some(Pending::Rebase) => {
            let onto = match first_name(git_dir, ["rebase-merge/onto", "rebase-apply/onto"]).await {
                Some(onto) => name_revision(runner, cwd, &onto).await?.unwrap_or(onto),
                None => String::from("upstream"),
            };
            OperationInfo {
                operation: RepositoryConflictOperation::Rebase,
                operation_label: format!("Rebase conflict while replaying '{current}'"),
                ours_label: format!("Rebase base '{}'", short_reference(&onto)),
                theirs_label: String::from("Commit being replayed"),
            }
        }
        Some(Pending::CherryPick) => {
            let picked = selected_commit_label(runner, cwd, git_dir, "CHERRY_PICK_HEAD").await?;
            OperationInfo {
                operation: RepositoryConflictOperation::CherryPick,
                operation_label: format!("Cherry-pick conflict on '{current}'"),
                ours_label,
                theirs_label: format!("Cherry-picked '{}'", short_reference(&picked)),
            }
        }
        Some(Pending::Revert) => {
            let reverted = selected_commit_label(runner, cwd, git_dir, "REVERT_HEAD").await?;
            OperationInfo {
                operation: RepositoryConflictOperation::Revert,
                operation_label: format!("Revert conflict on '{current}'"),
                ours_label,
                theirs_label: format!("Reverted '{}'", short_reference(&reverted)),
            }
        }
        None => OperationInfo {
            operation: RepositoryConflictOperation::Unknown,
            operation_label: String::from("Unfinished conflict"),
            ours_label: String::from("Current worktree"),
            theirs_label: String::from("Incoming change"),
        },
    })
}

/// The commit a pseudo-reference file names: by reference when one leads to it, otherwise by its
/// abbreviated ID. Without that file, as in a `--no-commit` operation, it is the commit the
/// sequencer stopped at.
async fn selected_commit_label(runner: &dyn GitRun, cwd: &Path, git_dir: &Path, file: &str) -> Result<String> {
    let commit = match name_text(git_dir, file).await {
        Some(commit) => Some(commit),
        None => current_sequencer_commit(git_dir).await,
    };
    Ok(match commit {
        Some(commit) => match name_revision(runner, cwd, &commit).await? {
            Some(name) => name,
            None => truncate_utf16(&commit, 7).to_owned(),
        },
        None => String::from("selected commit"),
    })
}

/// The commit of the first step the sequencer has not finished, as Git abbreviated it.
async fn current_sequencer_commit(git_dir: &Path) -> Option<String> {
    let todo = read_git_dir_text(git_dir, "sequencer/todo").await?;
    let step = todo.lines().find(|line| !line.is_empty() && !line.starts_with('#'))?;
    let commit = step.split(' ').nth(1)?;
    let is_commit = (4..=64).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_commit.then(|| commit.to_owned())
}

async fn name_revision(runner: &dyn GitRun, cwd: &Path, revision: &str) -> Result<Option<String>> {
    let args = git_args!["name-rev", "--name-only", "--no-undefined", revision];
    optional_trimmed_output(runner, cwd, &args).await
}

/// The text of a file that only names something to the user.
async fn name_text(git_dir: &Path, name: &str) -> Option<String> {
    git_dir_text(git_dir, name).await.unwrap_or(None)
}

async fn first_name(git_dir: &Path, names: [&str; 2]) -> Option<String> {
    match name_text(git_dir, names[0]).await {
        Some(text) => Some(text),
        None => name_text(git_dir, names[1]).await,
    }
}

/// Whether the path leads to something, following symbolic links. A path that cannot be examined
/// counts as absent.
pub(crate) async fn path_exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

/// The text of a file in the Git directory for the commit workflows: line endings normalized to
/// `\n`, trailing newlines removed, everything else (leading and trailing spaces included) kept.
///
/// `None` when the file is missing, unreadable, not a regular file (symbolic links are followed),
/// larger than 64 KiB, or blank.
pub(crate) async fn read_git_dir_text(git_dir: &Path, name: &str) -> Option<String> {
    let path = git_dir.join(name);
    let details = tokio::fs::metadata(&path).await.ok()?;
    if !details.is_file() || details.len() > METADATA_BYTE_LIMIT {
        return None;
    }
    let bytes = tokio::fs::read(&path).await.ok()?;
    let contents = normalize_edit_signature(&String::from_utf8_lossy(&bytes));
    (!trim_javascript(&contents).is_empty()).then_some(contents)
}

/// The text of a file in the Git directory for the conflict workflows, trimmed at both ends; line
/// endings inside it are kept.
///
/// `Ok(None)` when the file is missing or blank. A path that is not a regular file (a symbolic link
/// included) or is larger than 64 KiB is a [`ConflictRequestError`]; any other failure to read it
/// is the I/O error.
pub(crate) async fn git_dir_text(git_dir: &Path, name: &str) -> Result<Option<String>> {
    let path = git_dir.join(name);
    let bytes = async {
        let details = tokio::fs::symlink_metadata(&path).await?;
        if !details.is_file() || details.len() > METADATA_BYTE_LIMIT {
            return Err(ConflictRequestError::new("Git operation metadata could not be read safely.").into());
        }
        Ok(tokio::fs::read(&path).await?)
    }
    .await;
    match bytes {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let text = trim_javascript(&text);
            Ok((!text.is_empty()).then(|| text.to_owned()))
        }
        Err(error) if Error::is_not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Runs a read for the commit workflows (10 seconds, 1 MiB). `Ok(None)` when Git exits with a
/// failure or prints nothing. One final line ending is removed; other whitespace is kept.
pub(crate) async fn optional_output(runner: &dyn GitRun, cwd: &Path, args: &[String]) -> Result<Option<String>> {
    let options = RunOptions::new(cwd)
        .timeout_ms(COMMIT_READ_TIMEOUT_MS)
        .max_output_bytes(COMMIT_READ_OUTPUT_LIMIT);
    match runner.run(args, options).await {
        Ok(result) => {
            let text = result.text();
            let output = strip_final_newline(&text);
            Ok((!output.is_empty()).then(|| output.to_owned()))
        }
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Runs a read for the conflict workflows (15 seconds, 8 KiB). `Ok(None)` when Git exits with a
/// failure or prints only whitespace. The output is trimmed at both ends.
pub(crate) async fn optional_trimmed_output(
    runner: &dyn GitRun,
    cwd: &Path,
    args: &[String],
) -> Result<Option<String>> {
    let options = RunOptions::new(cwd)
        .timeout_ms(CONFLICT_READ_TIMEOUT_MS)
        .max_output_bytes(CONFLICT_LABEL_OUTPUT_LIMIT);
    match runner.run(args, options).await {
        Ok(result) => {
            let text = result.text();
            let output = trim_javascript(&text);
            Ok((!output.is_empty()).then(|| output.to_owned()))
        }
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// A reference name for a label: without its namespace, and at most 200 UTF-16 code units.
pub(crate) fn short_reference(value: &str) -> &str {
    let mut value = ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix))
        .unwrap_or(value);
    if let Some(rest) = value.strip_prefix("undefined") {
        let trimmed = rest.trim_start_matches(is_javascript_whitespace);
        if trimmed.len() < rest.len() {
            value = trimmed;
        }
    }
    truncate_utf16(value, 200)
}

fn normalize_line_endings(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

/// Whether any line starts with `prefix`. Lines also end at U+2028 and U+2029, which a commit
/// subject in the list may contain.
fn has_line_starting(text: &str, prefix: &str) -> bool {
    text.split(['\n', '\u{2028}', '\u{2029}'])
        .any(|line| line.starts_with(prefix))
}

fn sets_no_commit(options: &str) -> bool {
    options.match_indices("no-commit").any(|(index, name)| {
        options[index + name.len()..]
            .trim_start_matches(is_javascript_whitespace)
            .strip_prefix('=')
            .is_some_and(|value| value.trim_start_matches(is_javascript_whitespace).starts_with("true"))
    })
}

/// What JavaScript's `\s` and `trim()` treat as whitespace: Unicode white space with U+FEFF and
/// without U+0085.
pub(crate) fn is_javascript_whitespace(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

fn trim_javascript(value: &str) -> &str {
    value.trim_matches(is_javascript_whitespace)
}

#[cfg(test)]
mod tests;
