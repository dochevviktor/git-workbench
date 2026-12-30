//! The saved stashes, the content of one of them, and patches for export.
//!
//! Stashes are listed from their reflog and identified by commit ID. A `stash@{n}` expression moves
//! whenever a stash is saved or dropped, so it leaves this module only as a label, and every read
//! that takes a stash looks its current expression up again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::file_history::js_trim;
use super::history_operation::{read_hidden_edits, shown_hidden_edits, HIDDEN_LISTING_LIMIT};
use super::patch::RepositoryPatchTarget;
use super::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeStatus, RepositoryWorkingChanges,
};
use crate::clock::iso_timestamp;
use crate::error::{Error, GitError, OutputStream, Result};
use crate::git::{CommandResult, GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_ecmascript_whitespace, is_object_id, is_repository_id, Validate, Validation};
use crate::text::{truncate_utf16, utf16_len};

const STASH_READ_TIMEOUT_MS: u64 = 15_000;
const STASH_READ_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
/// The whole list has no limit on the number of stashes.
const STASH_LIST_OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
/// The most stashes the window lists. Every action finds a stash of any age by its commit.
pub(super) const LISTED_STASHES: usize = 1_000;
const STASH_LIST_FORMAT: &str = "--format=%gd%x00%H%x00%P%x00%ct%x00%gs";
const STASH_CHANGE_TIMEOUT_MS: u64 = 120_000;
const PATCH_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// UTF-16 units that the paths of one command may take. Windows allows 32,767 for all of it.
const PATH_ARGUMENTS_LIMIT: usize = 24_000;
/// How many new files are read at once for a patch, each by a Git of its own.
const UNTRACKED_READS: usize = 8;
/// The last second of the year 9999. The contract's dates have four-digit years.
const LAST_CONTRACT_SECOND: i64 = 253_402_300_799;
const MAX_STASH_MESSAGE: usize = 16_384;
const MAX_STASH_BRANCH: usize = 4_096;

/// `repositoryStashEntrySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryStashEntry {
    /// A display selector only; mutations use the stable commit ID after re-reading the list.
    pub selector: String,
    pub commit_id: String,
    /// The message without Git's `On <branch>:` prefix. Empty when the stash was stored without one.
    pub message: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub branch: Option<String>,
    pub created_at: String,
    pub includes_untracked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryStashDetailsState {
    Text,
    TooLarge,
}

/// `repositoryStashDetailsSchema`: a stash as an inert patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryStashDetails {
    pub repository_id: String,
    pub stash_id: String,
    pub entry: RepositoryStashEntry,
    pub state: RepositoryStashDetailsState,
    /// Empty in the `TooLarge` state.
    pub content: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub byte_length: Option<u32>,
    #[serde(deserialize_with = "strict::nullable")]
    pub message: Option<String>,
}

/// `repositoryStashDetailsRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryStashDetailsRequest {
    pub id: String,
    pub stash_id: String,
}

impl Validate for RepositoryStashDetailsRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.stash_id), "stash id")
    }
}

/// The selected stash does not exist (any more).
///
/// The repository facade recognises this type and shows its message as `OPERATION_FAILED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("That stash is no longer available. Refresh the stash list and try again.")]
pub struct StashNotFoundError;

/// The commit selected for a patch does not exist (any more).
///
/// The repository facade recognises this type and shows its message as `OPERATION_FAILED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("That commit is no longer available. Refresh the history and try again.")]
pub struct PatchCommitNotFoundError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadStashDetailsInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    pub stash_id: String,
}

fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(STASH_READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
}

pub(super) fn outside_contract(what: &str) -> Error {
    Error::internal(format!("Git returned a value the contract does not allow: {what}."))
}

/// Decodes Git output, replacing invalid UTF-8, without copying output that is valid.
fn into_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// Reads the newest stashes, newest first, and whether there are more than [`LISTED_STASHES`].
///
/// An unusual stash never hides the others: a text beyond the contract's limits is cut, and a date
/// the contract cannot carry becomes the epoch, as Git shows a date it cannot interpret.
///
/// A commit that is in the list twice, after an interrupted rename for example, is one stash with
/// the same contents under two names. It is listed once, under its newest name.
pub async fn read_stashes(runner: &dyn GitRun, cwd: &Path) -> Result<(Vec<RepositoryStashEntry>, bool)> {
    let count = format!("--max-count={}", LISTED_STASHES + 1);
    let result = runner
        .run(
            &git_args!["stash", "list", count, STASH_LIST_FORMAT],
            read_options(cwd, STASH_LIST_OUTPUT_LIMIT),
        )
        .await?;
    let mut entries = parse_stash_list(&result.stdout)?;
    let more = entries.len() > LISTED_STASHES;
    entries.truncate(LISTED_STASHES);
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.commit_id.clone()));
    Ok((entries, more))
}

/// The stash whose commit is `commit_id`, however old it is.
pub(crate) async fn read_stash(
    runner: &dyn GitRun,
    cwd: &Path,
    commit_id: &str,
) -> Result<Option<RepositoryStashEntry>> {
    let result = runner
        .run(
            &git_args!["stash", "list", STASH_LIST_FORMAT],
            read_options(cwd, STASH_LIST_OUTPUT_LIMIT),
        )
        .await?;
    let entries = parse_stash_list(&result.stdout)?;
    Ok(entries.into_iter().find(|entry| entry.commit_id == commit_id))
}

fn parse_stash_list(output: &[u8]) -> Result<Vec<RepositoryStashEntry>> {
    let mut lines = output.split(|byte| *byte == b'\n').peekable();
    let mut entries = Vec::new();
    while let Some(line) = lines.next() {
        // A carriage return is part of a line ending only when a line feed follows it.
        let line = match line.strip_suffix(b"\r") {
            Some(rest) if lines.peek().is_some() => rest,
            _ => line,
        };
        if !line.is_empty() {
            entries.push(parse_stash_line(line, entries.len())?);
        }
    }
    Ok(entries)
}

fn is_stash_selector(value: &str) -> bool {
    value
        .strip_prefix("stash@{")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

fn parse_stash_line(line: &[u8], index: usize) -> Result<RepositoryStashEntry> {
    let line = String::from_utf8_lossy(line);
    let invalid = || Error::internal(format!("Git returned an invalid stash record at index {index}."));
    let mut fields = line.split('\0');
    let (Some(selector), Some(commit_id), Some(parents), Some(timestamp), Some(subject), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(invalid());
    };
    if !is_stash_selector(selector) || !is_object_id(commit_id) {
        return Err(invalid());
    }
    let created_at = timestamp
        .parse()
        .ok()
        .filter(|seconds| (0..=LAST_CONTRACT_SECOND).contains(seconds))
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let (branch, message) = parse_subject(subject);
    Ok(RepositoryStashEntry {
        selector: selector.to_owned(),
        commit_id: commit_id.to_owned(),
        message: truncate_utf16(message, MAX_STASH_MESSAGE).to_owned(),
        branch: branch.map(|branch| truncate_utf16(branch, MAX_STASH_BRANCH).to_owned()),
        created_at: iso_timestamp(created_at),
        // Git records untracked files as a third parent.
        includes_untracked: parents
            .split(is_ecmascript_whitespace)
            .filter(|parent| !parent.is_empty())
            .count()
            >= 3,
    })
}

/// Splits `On <branch>: <message>`, `WIP on <branch>: ...` and `index on <branch>: ...`. Any other
/// subject is a message without a branch.
fn parse_subject(subject: &str) -> (Option<&str>, &str) {
    // The characters a `.` of a JavaScript regular expression does not match.
    let line_terminator = |character: char| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let Some(rest) = ["On ", "WIP on ", "index on "]
        .iter()
        .find_map(|prefix| subject.strip_prefix(prefix))
    else {
        return (None, subject);
    };
    for (colon, _) in rest.match_indices(':') {
        let branch = &rest[..colon];
        if branch.is_empty() {
            continue;
        }
        if branch.contains(line_terminator) {
            break;
        }
        let message = rest[colon + 1..].trim_start_matches(is_ecmascript_whitespace);
        if !message.contains(line_terminator) {
            return (Some(branch), message);
        }
    }
    (None, subject)
}

/// Why `git stash push` cannot save `paths`, all of which it reports as changed: one of them has
/// staged changes and, on top of them, an edit that Git was told to ignore. Git makes the stash
/// without that edit, and then fails to take the staged changes out of the file.
///
/// Such an edit in any other file is no obstacle: it stays where it is. When the check itself fails
/// there is no refusal, because nothing would be lost without it.
pub(crate) async fn refuse_saving_hidden_edits(runner: &dyn GitRun, cwd: &Path, paths: &[String]) -> Option<String> {
    let limits = read_options(cwd, HIDDEN_LISTING_LIMIT);
    let mut edits = read_hidden_edits(runner, cwd, limits).await.ok()?;
    edits.retain(|edit| paths.contains(&edit.path));
    if edits.is_empty() {
        return None;
    }
    let (have, setting) = if edits.len() == 1 {
        ("which also has", "that setting")
    } else {
        ("which also have", "those settings")
    };
    Some(format!(
        "Git is set to ignore changes to {}, {have} staged changes, so nothing was saved. Clear {setting} with git \
         update-index (--no-assume-unchanged or --no-skip-worktree) and save again.",
        shown_hidden_edits(&edits)
    ))
}

/// One line of the whole stash list. Its position in the list is the `n` of `stash@{n}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StashListLine {
    pub commit_id: String,
    /// The message as the list has it, with Git's `On <branch>:` prefix. A renamed stash has
    /// another one than its commit.
    pub message: String,
}

/// How the removal of one stash from the list ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StashDrop {
    Dropped,
    /// Another program changed the list at that moment, so Git deleted another stash. That one is
    /// at the top of the list again under its message, and the chosen one is still there.
    AnotherPutBack {
        message: String,
    },
}

/// Commands that change the stash list. They are short and never cancelled: a cancelled one would
/// not say what it did.
fn list_change_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(STASH_CHANGE_TIMEOUT_MS)
        .max_output_bytes(STASH_READ_OUTPUT_LIMIT)
}

/// Reads the whole stash list, newest first.
pub(crate) async fn read_stash_list(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<StashListLine>> {
    let listed = runner
        .run(
            &git_args!["stash", "list", "--format=%H%x00%gs"],
            read_options(cwd, STASH_LIST_OUTPUT_LIMIT),
        )
        .await?
        .text();
    listed
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| match line.split_once('\0') {
            Some((commit_id, message)) if is_object_id(commit_id) => Ok(StashListLine {
                commit_id: commit_id.to_owned(),
                message: message.to_owned(),
            }),
            _ => Err(Error::internal("Git returned an invalid line of the stash list.")),
        })
        .collect()
}

/// Deletes the stash `commit_id` from the list, with every name it has there. `None` when the list
/// does not have it.
pub(crate) async fn drop_stash(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<Option<StashDrop>> {
    let mut dropped = None;
    loop {
        let list = read_stash_list(runner, cwd).await?;
        let mut positions = (0..list.len()).filter(|position| list[*position].commit_id == commit_id);
        let Some(position) = positions.next() else {
            return Ok(dropped);
        };
        let more = positions.next().is_some();
        let result = drop_stash_at(runner, cwd, &list, position).await?;
        if !more || result != StashDrop::Dropped {
            return Ok(Some(result));
        }
        dropped = Some(result);
    }
}

/// Deletes one entry of `list`, which must have been read just before.
///
/// Git deletes by position only, and another program can move the positions after the list was
/// read. Git names the commit it deleted; one that was not chosen is stored again. That puts it at
/// the top of the list: Git has no way to put a stash back in its place.
pub(crate) async fn drop_stash_at(
    runner: &dyn GitRun,
    cwd: &Path,
    list: &[StashListLine],
    position: usize,
) -> Result<StashDrop> {
    let chosen = list
        .get(position)
        .ok_or_else(|| Error::internal("The stash list has no such entry."))?;
    let output = runner
        .run(
            &git_args!["stash", "drop", format!("stash@{{{position}}}")],
            list_change_options(cwd),
        )
        .await?
        .text();
    // "Dropped stash@{0} (<commit>)"
    let dropped = output
        .trim()
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .filter(|commit| is_object_id(commit));
    let Some(other) = dropped.filter(|commit| *commit != chosen.commit_id) else {
        return Ok(StashDrop::Dropped);
    };
    let message = match list.iter().find(|line| line.commit_id == other) {
        Some(line) => line.message.clone(),
        // It was added after the list was read. Git gives a new stash and its commit one message.
        None => runner
            .run(&git_args!["show", "-s", "--format=%s", other], list_change_options(cwd))
            .await
            .map(|result| result.text().trim().to_owned())
            .unwrap_or_default(),
    };
    store_stash(runner, cwd, other, &message).await.map_err(|_| {
        Error::operation_failed(format!(
            "The stash list changed at that moment, so Git deleted another stash, and it could not be put back. \
             Restore it with git stash store {other}"
        ))
    })?;
    Ok(StashDrop::AnotherPutBack { message })
}

/// Puts the commit of a stash at the top of the list. Git does nothing, and says nothing, when that
/// commit is at the top already, whatever its message there is.
async fn store_stash(runner: &dyn GitRun, cwd: &Path, commit_id: &str, message: &str) -> Result<()> {
    let args = git_args!["stash", "store", "--message", message, commit_id];
    runner.run(&args, list_change_options(cwd)).await.map(drop)
}

/// How a new name for a stash ended. The stash is in the list in every case but the second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StashRename {
    Renamed,
    NotFound,
    /// The list has the stash twice, under the new and the old name.
    OldNameKept {
        /// Another stash that Git deleted by mistake, see [`StashDrop::AnotherPutBack`].
        put_back: Option<String>,
    },
    /// The list has the stash under its old name only.
    NotRenamed {
        put_back: Option<String>,
    },
}

/// Gives the stash `commit_id` another message in the list and moves it to the top. The commit
/// itself stays as it is.
pub(crate) async fn rename_stash(
    runner: &dyn GitRun,
    cwd: &Path,
    commit_id: &str,
    message: &str,
) -> Result<StashRename> {
    let list = read_stash_list(runner, cwd).await?;
    let position = list.iter().position(|line| line.commit_id == commit_id);
    let old_name = match position {
        None => return Ok(StashRename::NotFound),
        Some(0) => return rename_newest_stash(runner, cwd, &list, message).await,
        Some(position) => list[position].message.as_str(),
    };
    // Store before deleting: a rename that is interrupted leaves the stash in the list twice.
    store_stash(runner, cwd, commit_id, message).await?;
    let list = read_stash_list(runner, cwd).await?;
    let mut entries = (0..list.len()).filter(|position| list[*position].commit_id == commit_id);
    match entries.next() {
        None => return Ok(StashRename::NotFound),
        // Everything above the stash was deleted by another program, and Git did nothing.
        Some(0) if list[0].message != message => return rename_newest_stash(runner, cwd, &list, message).await,
        Some(_) => {}
    }
    let Some(old) = entries.find(|position| list[*position].message == old_name) else {
        return Ok(StashRename::Renamed);
    };
    if let StashDrop::AnotherPutBack { message } = drop_stash_at(runner, cwd, &list, old).await? {
        return Ok(StashRename::OldNameKept {
            put_back: Some(message),
        });
    }
    // Both entries are the same commit, so Git's answer does not tell which of them it deleted.
    Ok(if has_name(runner, cwd, commit_id, message).await? {
        StashRename::Renamed
    } else {
        StashRename::NotRenamed { put_back: None }
    })
}

async fn has_name(runner: &dyn GitRun, cwd: &Path, commit_id: &str, message: &str) -> Result<bool> {
    let list = read_stash_list(runner, cwd).await?;
    Ok(list
        .iter()
        .any(|line| line.commit_id == commit_id && line.message == message))
}

/// Renames the stash at the top of `list`. Git does not store a stash again that is at the top, so
/// it has to leave the list first. Until it is back, a reference of its own keeps it.
async fn rename_newest_stash(
    runner: &dyn GitRun,
    cwd: &Path,
    list: &[StashListLine],
    message: &str,
) -> Result<StashRename> {
    let StashListLine {
        commit_id,
        message: old_name,
    } = &list[0];
    if old_name == message {
        return Ok(StashRename::Renamed);
    }
    let guard = format!("refs/git-workbench/renamed-stash/{commit_id}");
    runner
        .run(
            &git_args!["update-ref", guard.as_str(), commit_id.as_str()],
            list_change_options(cwd),
        )
        .await?;
    let renamed = async {
        if let StashDrop::AnotherPutBack { message } = drop_stash_at(runner, cwd, list, 0).await? {
            return Ok(StashRename::NotRenamed {
                put_back: Some(message),
            });
        }
        if let Err(error) = store_stash(runner, cwd, commit_id, message).await {
            store_stash(runner, cwd, commit_id, old_name).await?;
            return Err(error);
        }
        Ok(if has_name(runner, cwd, commit_id, message).await? {
            StashRename::Renamed
        } else {
            StashRename::NotRenamed { put_back: None }
        })
    }
    .await;
    let list = read_stash_list(runner, cwd).await?;
    if !list.iter().any(|line| line.commit_id == *commit_id) {
        return Err(Error::operation_failed(format!(
            "The stash left the list while it was renamed. Its contents are kept: restore it with git stash store \
             {commit_id}"
        )));
    }
    let _ = runner
        .run(
            &git_args!["update-ref", "-d", guard, commit_id.as_str()],
            list_change_options(cwd),
        )
        .await;
    renamed
}

async fn find_stash(runner: &dyn GitRun, cwd: &Path, stash_id: &str) -> Result<RepositoryStashEntry> {
    if !is_object_id(stash_id) {
        return Err(Error::other(StashNotFoundError));
    }
    read_stash(runner, cwd, stash_id)
        .await?
        .ok_or_else(|| Error::other(StashNotFoundError))
}

/// Reads a stash as an inert, bounded patch for the inspect and export surfaces.
pub async fn read_stash_details(runner: &dyn GitRun, input: ReadStashDetailsInput) -> Result<RepositoryStashDetails> {
    let entry = find_stash(runner, &input.cwd, &input.stash_id).await?;
    let result = runner
        .run(
            &git_args![
                "stash",
                "show",
                "--patch",
                "--binary",
                "--include-untracked",
                "--no-color",
                "--format=",
                // Not its place in the list, which can be another stash's by now.
                entry.commit_id.as_str(),
            ],
            read_options(&input.cwd, PATCH_OUTPUT_LIMIT),
        )
        .await;
    let content = match result {
        // Replacement characters can make the text longer than the output it was decoded from.
        Ok(result) => Some(into_text(result.stdout)).filter(|content| content.len() <= PATCH_OUTPUT_LIMIT),
        Err(error) if error.is_output_limit() => None,
        Err(error) => return Err(error),
    };
    let (state, content, byte_length, message) = match content {
        Some(content) => {
            let byte_length = content.len() as u32;
            let message = content
                .is_empty()
                .then(|| "This stash has no displayable file changes.".to_owned());
            (RepositoryStashDetailsState::Text, content, Some(byte_length), message)
        }
        None => (
            RepositoryStashDetailsState::TooLarge,
            String::new(),
            None,
            Some("This stash is too large to display inline.".to_owned()),
        ),
    };
    Ok(RepositoryStashDetails {
        repository_id: input.repository_id,
        stash_id: input.stash_id,
        entry,
        state,
        content,
        byte_length,
        message,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadPatchInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    pub target: RepositoryPatchTarget,
}

/// Creates a bounded patch for a commit, a stash, or selected working-tree paths, as exact bytes.
pub async fn read_patch(runner: &dyn GitRun, input: ReadPatchInput) -> Result<Vec<u8>> {
    let cwd = input.cwd.as_path();
    match &input.target {
        RepositoryPatchTarget::Commit { commit_id, parent } => {
            ensure_commit(runner, cwd, commit_id).await?;
            let parents = runner
                .run(
                    &git_args!["show", "-s", "--format=%P", commit_id.as_str()],
                    read_options(cwd, STASH_READ_OUTPUT_LIMIT),
                )
                .await?
                .text();
            let parent_ids: Vec<&str> = parents.split_whitespace().collect();
            if parent.is_some() || parent_ids.len() > 1 {
                let parent_id = parent
                    .and_then(|parent| usize::from(parent).checked_sub(1))
                    .and_then(|index| parent_ids.get(index))
                    .ok_or_else(|| Error::unavailable("Choose a valid parent for the merge commit patch."))?;
                return run_patch(
                    runner,
                    cwd,
                    &git_args![
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--src-prefix=a/",
                        "--dst-prefix=b/",
                        "--binary",
                        "--full-index",
                        "--no-color",
                        "--find-renames",
                        *parent_id,
                        commit_id.as_str(),
                        "--",
                    ],
                )
                .await;
            }
            run_patch(
                runner,
                cwd,
                &git_args![
                    "format-patch",
                    "--root",
                    "--stdout",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--binary",
                    "--no-signature",
                    "--no-stat",
                    "--max-count=1",
                    commit_id.as_str(),
                    "--",
                ],
            )
            .await
        }
        RepositoryPatchTarget::Stash { stash_id } => {
            let entry = find_stash(runner, cwd, stash_id).await?;
            run_patch(
                runner,
                cwd,
                &git_args![
                    "stash",
                    "show",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--patch",
                    "--binary",
                    "--include-untracked",
                    "--no-color",
                    "--format=",
                    entry.commit_id,
                ],
            )
            .await
        }
        RepositoryPatchTarget::Working {
            paths,
            include_untracked,
            changes_snapshot: _,
        } => read_working_patch(runner, cwd, paths, *include_untracked).await,
    }
}

async fn ensure_commit(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<()> {
    if !is_object_id(commit_id) {
        return Err(Error::other(PatchCommitNotFoundError));
    }
    let args = git_args!["cat-file", "-e", format!("{commit_id}^{{commit}}")];
    match runner.run(&args, read_options(cwd, 1_024)).await {
        Ok(_) => Ok(()),
        Err(error) if error.is_git_command() => Err(Error::other(PatchCommitNotFoundError)),
        Err(error) => Err(error),
    }
}

/// What is exported can be imported again: no patch larger than this is read either.
fn patch_too_large() -> Error {
    Error::unavailable("The patch is larger than 8 MiB, which is the most that can be copied or saved.")
}

async fn run_patch(runner: &dyn GitRun, cwd: &Path, args: &[String]) -> Result<Vec<u8>> {
    let result = runner
        .run(args, read_options(cwd, PATCH_OUTPUT_LIMIT))
        .await
        .and_then(|result| {
            if result.stdout.len() > PATCH_OUTPUT_LIMIT {
                Err(GitError::OutputLimit(OutputStream::Stdout).into())
            } else {
                Ok(result.stdout)
            }
        });
    result.map_err(|error| {
        if error.is_output_limit() {
            patch_too_large()
        } else {
            error
        }
    })
}

async fn read_working_patch(
    runner: &dyn GitRun,
    cwd: &Path,
    paths: &[String],
    include_untracked: bool,
) -> Result<Vec<u8>> {
    // The repository ID is only echoed in the listing, which does not leave this function.
    let changes = read_working_changes(
        runner,
        ReadWorkingChangesInput::new(format!("repo-{}", "0".repeat(64)), cwd).untracked(true),
    )
    .await?;
    let mut seen = HashSet::new();
    let selected: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|path| seen.insert(*path))
        .collect();
    let known: HashSet<&str> = [&changes.staged, &changes.unstaged, &changes.untracked]
        .into_iter()
        .flatten()
        .flat_map(|change| std::iter::once(change.path.as_str()).chain(change.previous_path.as_deref()))
        .collect();
    if selected.iter().any(|path| !known.contains(path)) {
        return Err(Error::internal(
            "A selected working-tree path is no longer changed. Refresh and try again.",
        ));
    }
    let untracked: HashSet<&str> = changes.untracked.iter().map(|change| change.path.as_str()).collect();
    let (untracked_paths, tracked_paths): (Vec<&str>, Vec<&str>) =
        selected.into_iter().partition(|path| untracked.contains(path));
    if !include_untracked && !untracked_paths.is_empty() {
        return Err(Error::internal(
            "The selected patch includes untracked files, but untracked files were excluded.",
        ));
    }
    let mut patch = Vec::new();
    if !tracked_paths.is_empty() {
        let base = if has_head_commit(runner, cwd).await? {
            "HEAD"
        } else {
            "--cached"
        };
        let args = git_args![
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--binary",
            "--patch",
            "--unified=3",
            "-M",
            "-C",
            base,
            "--",
        ];
        // A renamed file comes with its old name, or the patch would leave that file in place.
        let renamed: HashMap<&str, &str> = changes
            .staged
            .iter()
            .chain(&changes.unstaged)
            .filter(|change| change.status == RepositoryWorkingChangeStatus::Renamed)
            .filter_map(|change| Some((change.path.as_str(), change.previous_path.as_deref()?)))
            .collect();
        let mut named = HashSet::new();
        let tracked_paths: Vec<&str> = tracked_paths
            .into_iter()
            .flat_map(|path| renamed.get(path).copied().into_iter().chain([path]))
            .filter(|path| named.insert(*path))
            .collect();
        // Git also reads what is below a path, which must not appear a second time.
        let tracked_paths: Vec<&str> = tracked_paths
            .into_iter()
            .filter(|path| !path.match_indices('/').any(|(end, _)| named.contains(&path[..end])))
            .collect();
        for batch in path_batches(tracked_paths, &changes) {
            let mut args = args.clone();
            args.extend(batch.into_iter().map(str::to_owned));
            append_patch(&mut patch, run_patch(runner, cwd, &args).await?)?;
        }
    }
    let reads = untracked_paths.into_iter().map(|path| {
        git_args![
            "diff",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-color",
            "--full-index",
            "--binary",
            "--no-index",
            "--",
            "/dev/null",
            path,
        ]
    });
    let reads: Vec<Vec<String>> = reads.collect();
    let mut untracked =
        futures::stream::iter(reads.into_iter().map(|args| read_new_file(runner, cwd, args))).buffered(UNTRACKED_READS);
    while let Some(bytes) = untracked.next().await {
        append_patch(&mut patch, bytes?)?;
    }
    Ok(patch)
}

/// Divides `paths` into lists that fit on one command line. Both names of a renamed file stay in one
/// list, because Git finds a rename only among the files of one command.
fn path_batches<'a>(mut paths: Vec<&'a str>, changes: &'a RepositoryWorkingChanges) -> Vec<Vec<&'a str>> {
    let former: HashMap<&str, &str> = changes
        .staged
        .iter()
        .chain(&changes.unstaged)
        .filter_map(|change| Some((change.path.as_str(), change.previous_path.as_deref()?)))
        .collect();
    let family = |path: &'a str| former.get(path).copied().unwrap_or(path);
    paths.sort_by_key(|path| family(path));
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut length = 0;
    for relatives in paths.chunk_by(|one, other| family(one) == family(other)) {
        // Each is followed by a space, and Windows puts it into quotes.
        let added: usize = relatives.iter().map(|path| utf16_len(path) + 3).sum();
        if !batch.is_empty() && length + added > PATH_ARGUMENTS_LIMIT {
            batches.push(std::mem::take(&mut batch));
            length = 0;
        }
        batch.extend_from_slice(relatives);
        length += added;
    }
    batches.push(batch);
    batches
}

async fn read_new_file(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Vec<u8>> {
    // `--no-index` reports a difference with exit status 1.
    match runner.run(&args, read_options(cwd, PATCH_OUTPUT_LIMIT)).await {
        Ok(CommandResult { stdout, .. }) => Ok(stdout),
        Err(Error::Git(GitError::Command(command))) if command.exit_code == Some(1) => Ok(command.stdout),
        Err(error) => Err(error),
    }
}

fn append_patch(patch: &mut Vec<u8>, bytes: Vec<u8>) -> Result<()> {
    if patch.len() + bytes.len() > PATCH_OUTPUT_LIMIT {
        return Err(patch_too_large());
    }
    if patch.is_empty() {
        *patch = bytes;
    } else {
        patch.extend_from_slice(&bytes);
    }
    Ok(())
}

async fn has_head_commit(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    let args = git_args!["rev-parse", "--verify", "HEAD^{commit}"];
    match runner.run(&args, read_options(cwd, 1_024)).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

/// A Git field that may be blank: trimmed as JavaScript does, `None` when nothing is left.
pub(super) fn non_blank(value: &str) -> Option<&str> {
    Some(js_trim(value)).filter(|value| !value.is_empty())
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
