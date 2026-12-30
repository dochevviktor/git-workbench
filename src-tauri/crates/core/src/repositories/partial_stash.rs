//! Stashes that hold part of the local changes: selected files, or a hunk or lines of one file.
//!
//! Both kinds are saved first and removed from the working tree afterwards, and `HEAD` never moves.
//! Whether something was saved is read from `refs/stash`, not from Git's messages or exit status:
//! Git also succeeds when there was nothing to save, and it can fail after it has saved.
//!
//! Both functions expect to run inside the repository's mutation queue.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::diff::{
    read_repository_diff, ReadRepositoryDiffInput, RepositoryDiff, RepositoryDiffState, RepositoryDiffTarget,
};
use super::file_history::js_trim;
use super::history_operation::read_hidden_edits;
use super::pending_operation::detect_pending_operation;
use super::staging::{
    nul_terminated, parse_patch, path_batches, refuse_partial_link, select_patch, shown_path, stage_arguments,
    Numbering, Observed, RepositoryWorkingChangeSelection, StaleWorkingSnapshotError, TargetRange,
    WorkingChangeActionError,
};
use super::working_tree::{
    is_revision_path, read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeArea,
    RepositoryWorkingChangeTarget,
};
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_object_id, is_repository_id, is_snapshot, len_between, max_items, max_len, Validate, Validation,
};
use crate::text::{truncate_utf16, utf16_len};

const FILE_STASH_TIMEOUT_MS: u64 = 120_000;
const SELECTION_STASH_TIMEOUT_MS: u64 = 30_000;
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// The longest message the contract accepts for a stash. A default message is cut to as many UTF-16
/// code units, which is never more characters than that.
const STASH_MESSAGE_LIMIT: usize = 512;
/// The most files one request names, as many as the list of changes shows.
const STASH_PATH_LIMIT: usize = 10_000;

/// `repositoryStashActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryStashAction {
    /// Save a hunk or lines of one file.
    SaveSelection {
        message: String,
        target: RepositoryWorkingChangeTarget,
        selection: RepositoryWorkingChangeSelection,
        snapshot: String,
    },
    Save {
        message: String,
        include_untracked: bool,
        /// Stage previously untracked paths before saving a two-parent stash.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        stage_new_files: Option<bool>,
        /// Empty means all supported local changes; otherwise these are validated changed paths.
        paths: Vec<String>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Apply {
        stash_id: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Pop {
        stash_id: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Drop {
        stash_id: String,
    },
    /// The message is used without surrounding white space; the schema measures it that way.
    Rename {
        stash_id: String,
        message: String,
    },
}

impl Validate for RepositoryStashAction {
    fn validate(&self) -> Validation {
        let snapshot = |value: &Option<String>| check(value.as_deref().is_none_or(is_snapshot), "changes snapshot");
        match self {
            Self::SaveSelection {
                message,
                target,
                selection,
                snapshot,
            } => {
                max_len(message, STASH_MESSAGE_LIMIT, "stash message")?;
                target.validate()?;
                selection.validate()?;
                check(!selection.is_file(), "Choose a hunk or lines.")?;
                check(is_snapshot(snapshot), "stash snapshot")
            }
            Self::Save {
                message,
                paths,
                changes_snapshot,
                ..
            } => {
                max_len(message, STASH_MESSAGE_LIMIT, "stash message")?;
                max_items(paths, STASH_PATH_LIMIT, "stash paths")?;
                check(
                    paths.iter().all(|path| !path.is_empty() && is_revision_path(path)),
                    "stash path",
                )?;
                snapshot(changes_snapshot)
            }
            Self::Apply {
                stash_id,
                changes_snapshot,
            }
            | Self::Pop {
                stash_id,
                changes_snapshot,
            } => {
                check(is_object_id(stash_id), "stash id")?;
                snapshot(changes_snapshot)
            }
            Self::Drop { stash_id } => check(is_object_id(stash_id), "stash id"),
            Self::Rename { stash_id, message } => {
                check(is_object_id(stash_id), "stash id")?;
                len_between(js_trim(message), 1, STASH_MESSAGE_LIMIT, "stash message")
            }
        }
    }
}

/// `repositoryStashActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryStashActionRequest {
    pub id: String,
    pub request: RepositoryStashAction,
}

impl Validate for RepositoryStashActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.request.validate()
    }
}

/// The files to stash, and how.
#[derive(Debug, Clone, Copy)]
pub struct SelectedFileStashInput<'a> {
    /// The root of the working tree.
    pub cwd: &'a Path,
    /// The changed paths to save, with both names of a rename.
    pub paths: &'a [String],
    /// Those of `paths` that are untracked and are saved as staged files.
    pub new_paths: &'a [String],
    /// Trimmed. Git writes its own message when it is empty.
    pub message: &'a str,
    /// Save the untracked files among `paths` in the stash's third parent.
    pub include_untracked: bool,
    pub cancel: &'a CancellationToken,
}

/// The selected changes of one file to stash: the fields of [`RepositoryStashAction::SaveSelection`].
#[derive(Debug, Clone, Copy)]
pub struct PartialStashInput<'a> {
    pub repository_id: &'a str,
    /// The root of the working tree.
    pub cwd: &'a Path,
    /// The worktree's own Git directory.
    pub git_dir: &'a Path,
    pub target: &'a RepositoryWorkingChangeTarget,
    pub selection: &'a RepositoryWorkingChangeSelection,
    /// The token of the diff the selection was made in.
    pub snapshot: &'a str,
    pub message: &'a str,
    pub cancel: &'a CancellationToken,
}

pub(super) fn check_cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(GitError::Cancelled.into())
    } else {
        Ok(())
    }
}

pub(super) fn refused<T>(message: impl Into<String>) -> Result<T> {
    Err(WorkingChangeActionError::new(message).into())
}

fn temporary_directory(prefix: &str) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new().prefix(prefix).tempdir()?)
}

/// The failure after the changes were saved as the stash `stash` and before all of them were gone
/// from the working tree. `saved` says what was saved.
pub(super) fn saved_but_not_removed(saved: &str, stash: &str, cause: &Error) -> Error {
    let why = if cause.is_cancelled() {
        "the operation was cancelled before Git had removed all of the saved changes from the working tree"
    } else if cause.is_timeout() {
        "Git took too long to remove all of the saved changes from the working tree"
    } else {
        "Git could not remove all of the saved changes from the working tree"
    };
    Error::operation_failed(format!(
        "{saved} saved as stash {}, but {why}. Review the retained stash and remaining changes before applying it.",
        short_id(stash)
    ))
}

fn perhaps_saved() -> Error {
    Error::operation_failed(
        "The stash list could not be read, so it is not known whether the changes were saved. Review the stash list \
         and the remaining changes before saving them again.",
    )
}

pub(super) fn short_id(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The stash made since the list had `previous` entries. After a failure nothing else tells.
pub(super) async fn added_stash(runner: &dyn GitRun, options: RunOptions, previous: usize) -> Result<Option<String>> {
    let stashes = stash_commits(runner, options).await.map_err(|_| perhaps_saved())?;
    let added = stashes.len() > previous;
    Ok(stashes.into_iter().next().filter(|_| added))
}

/// The commits of the stash list, newest first. The whole list tells whether a stash was added: one
/// made twice within a second can have the ID of the one before it.
pub(super) async fn stash_commits(runner: &dyn GitRun, options: RunOptions) -> Result<Vec<String>> {
    let output = runner.run(&git_args!["stash", "list", "--format=%H"], options).await?;
    Ok(output.text().lines().map(str::to_owned).collect())
}

/// The index records (`<mode> <id> <stage>\t<path>`) of exactly these paths.
async fn index_records(runner: &dyn GitRun, options: &RunOptions, paths: &[&str]) -> Result<Vec<Vec<u8>>> {
    let selected: HashSet<&[u8]> = paths.iter().map(|path| path.as_bytes()).collect();
    let mut records = Vec::new();
    for batch in path_batches(paths) {
        let mut args = git_args!["--literal-pathspecs", "ls-files", "--stage", "-z", "--"];
        args.extend(batch.iter().map(|path| (*path).to_owned()));
        let output = runner.run(&args, options.clone()).await?.stdout;
        records.extend(
            output
                .split(|byte| *byte == 0)
                // A path also selects what is below it.
                .filter(|record| selected.contains(record_path(record)))
                .map(<[u8]>::to_vec),
        );
    }
    Ok(records)
}

fn record_path(record: &[u8]) -> &[u8] {
    record.splitn(2, |byte| *byte == b'\t').nth(1).unwrap_or_default()
}

async fn stash_base(runner: &dyn GitRun, options: &RunOptions) -> Result<String> {
    let args = git_args!["rev-parse", "--verify", "HEAD^{commit}"];
    Ok(runner.run(&args, options.clone()).await?.line())
}

/// `git commit-tree` for the commits of a stash. Nobody publishes those, so they do not need to know
/// who made them: what is missing of an identity is replaced as `git stash` replaces it.
async fn commit_tree(runner: &dyn GitRun, options: &RunOptions) -> Vec<String> {
    let mut args = Vec::new();
    let mut known = true;
    for name in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
        known = known && runner.run(&git_args!["var", name], options.clone()).await.is_ok();
    }
    if !known {
        for (key, fallback) in [("user.name", "git"), ("user.email", "git@stash")] {
            if runner
                .run(&git_args!["config", "--get", key], options.clone())
                .await
                .is_err()
            {
                args.extend(git_args!["-c", format!("{key}={fallback}")]);
            }
        }
    }
    args.push(String::from("commit-tree"));
    args
}

/// Stores an index as a stash in which the files are as staged.
async fn store_index(
    runner: &dyn GitRun,
    head: &str,
    message: &str,
    options: &RunOptions,
    scoped: RunOptions,
) -> Result<()> {
    let line = |args: Vec<String>, options: RunOptions| async move {
        Ok::<_, Error>(runner.run(&args, options).await?.line())
    };
    let branch = line(git_args!["branch", "--show-current"], options.clone()).await?;
    let branch = if branch.is_empty() { "(no branch)" } else { &branch };
    let subject = line(git_args!["log", "-1", "--format=%h %s", head], options.clone()).await?;
    let message = if message.is_empty() {
        format!("WIP on {branch}: {subject}")
    } else {
        format!("On {branch}: {message}")
    };
    let tree = line(git_args!["write-tree"], scoped).await?;
    let commit = commit_tree(runner, options).await;
    let index = line(
        [commit.clone(), git_args![tree.as_str(), "-p", head]].concat(),
        options.clone().stdin(format!("index on {branch}: {subject}\n")),
    )
    .await?;
    let stash = line(
        [commit, git_args![tree, "-p", head, "-p", index]].concat(),
        options.clone().stdin(format!("{message}\n")),
    )
    .await?;
    runner
        .run(
            &git_args!["stash", "store", "--message", message, stash],
            options.clone(),
        )
        .await?;
    Ok(())
}

/// Saves the changes of the selected files, staged state included, as an ordinary stash and
/// removes them from the working tree and the index. Returns the stash commit.
///
/// Git's path-limited stash also saves unrelated staged entries unless its input index is scoped. It
/// also refuses a name that its index does not have: the old name of a staged rename, or a file whose
/// deletion is staged. The scoped index records those deletions, and the files are written back here
/// afterwards. A new file that is by now in the place of a deleted one stays there; it is saved only
/// as one of `new_paths`.
///
/// Fails with `OPERATION_FAILED` when the changes are saved but could not all be removed, and with
/// [`WorkingChangeActionError`] when there was nothing to save. After any other error no stash was
/// made and nothing was removed.
pub async fn save_selected_file_stash(runner: &dyn GitRun, input: SelectedFileStashInput<'_>) -> Result<String> {
    let directory = temporary_directory("git-workbench-selected-stash-")?;
    let index_file = directory.path().join("index");
    let options = RunOptions::new(input.cwd)
        .timeout_ms(FILE_STASH_TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT);
    let scoped = || options.clone().index_file(&index_file);

    let paths: Vec<&str> = input.paths.iter().map(String::as_str).collect();
    let head = stash_base(runner, &options).await?;
    runner.run(&git_args!["read-tree", head.as_str()], scoped()).await?;
    let records = index_records(runner, &options, &paths).await?;
    let present: HashSet<&[u8]> = records.iter().map(|record| record_path(record)).collect();
    let new_paths: HashSet<&str> = input.new_paths.iter().map(String::as_str).collect();
    let absent: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|path| !present.contains(path.as_bytes()) && !new_paths.contains(path))
        .collect();
    let deleted = index_records(runner, &scoped(), &absent).await?;
    let deleted: HashSet<&[u8]> = deleted.iter().map(|record| record_path(record)).collect();
    runner
        .run(
            &git_args!["update-index", "--force-remove", "-z", "--stdin"],
            scoped().stdin(nul_terminated(&paths)),
        )
        .await?;
    runner
        .run(
            &git_args!["update-index", "-z", "--index-info"],
            scoped().stdin(nul_terminated(&records)),
        )
        .await?;
    if !input.new_paths.is_empty() {
        runner
            .run(
                &stage_arguments(),
                scoped()
                    .stdin(nul_terminated(input.new_paths))
                    .cancel(Some(input.cancel.clone())),
            )
            .await?;
    }
    let previous = stash_commits(runner, options.clone()).await?.len();
    check_cancelled(input.cancel)?;

    let message = js_trim(input.message);
    let selected: Vec<String> = paths
        .iter()
        .filter(|path| !deleted.contains(path.as_bytes()))
        .map(|path| format!(":(literal){path}"))
        .collect();
    let pushed = if selected.is_empty() {
        // Without a path Git would save every change there is.
        store_index(runner, &head, message, &options, scoped()).await
    } else {
        let mut args = git_args!["stash", "push"];
        if !message.is_empty() {
            args.push(format!("--message={message}"));
        }
        if input.include_untracked {
            args.push(String::from("--include-untracked"));
        }
        args.extend(git_args!["--pathspec-from-file=-", "--pathspec-file-nul"]);
        let options = scoped()
            .stdin(nul_terminated(selected))
            .cancel(Some(input.cancel.clone()));
        runner.run(&args, options).await.map(|_| ())
    };
    let Some(stash) = added_stash(runner, options.clone(), previous).await? else {
        pushed?;
        return refused("There are no local changes to stash.");
    };
    // Stash reset only its temporary index. Restore just the selected entries in the real index.
    // Once the save succeeds this short cleanup is not interrupted; the saved object is retained.
    let removed = async {
        match pushed {
            Err(cause @ Error::Git(GitError::Command(_))) => {
                let saved: Vec<&str> = paths
                    .iter()
                    .copied()
                    .filter(|path| !deleted.contains(path.as_bytes()))
                    .collect();
                let known = |path: &str| present.contains(path.as_bytes()) || new_paths.contains(path);
                if remove_saved(runner, &scoped(), &head, &stash, &saved, known)
                    .await
                    .is_err()
                {
                    return Err(cause);
                }
            }
            pushed => pushed?,
        }
        runner
            .run(
                &git_args![
                    "--literal-pathspecs",
                    "reset",
                    "--quiet",
                    "HEAD",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul"
                ],
                options.clone().stdin(nul_terminated(&paths)),
            )
            .await?;
        // Without `--force` Git writes only what is not there.
        let gone: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|path| deleted.contains(path.as_bytes()))
            .filter(|path| {
                !input
                    .cwd
                    .join(path)
                    .symlink_metadata()
                    .is_ok_and(|found| !found.is_dir())
            })
            .collect();
        if !gone.is_empty() {
            runner
                .run(
                    &git_args!["checkout-index", "--quiet", "--index", "-z", "--stdin"],
                    options.clone().stdin(nul_terminated(gone)),
                )
                .await?;
        }
        Ok::<_, Error>(())
    };
    match removed.await {
        Ok(()) => Ok(stash),
        Err(cause) => Err(saved_but_not_removed("The selected files were", &stash, &cause)),
    }
}

/// Takes what `stash` has of `paths` out of the working tree, in Git's place. `git stash push` hands
/// its paths to other Git commands as arguments, and Windows starts none whose command line is longer
/// than 32,767 characters. The stash exists by then, and the files are still there.
///
/// `scoped` uses the index of the stash; `known` tells whether that has a path. Fails, and removes
/// nothing, when the files are not as they were saved.
async fn remove_saved(
    runner: &dyn GitRun,
    scoped: &RunOptions,
    head: &str,
    stash: &str,
    paths: &[&str],
    known: impl Fn(&str) -> bool,
) -> Result<()> {
    let run = |args: Vec<String>, paths: &[&str]| {
        let options = scoped.clone().stdin(nul_terminated(paths));
        async move { runner.run(&args, options).await }
    };
    let of_paths = |command: &[&str]| -> Vec<String> {
        let literal = ["--literal-pathspecs"].iter();
        let source = ["--pathspec-from-file=-", "--pathspec-file-nul"].iter();
        literal
            .chain(command)
            .chain(source)
            .map(|&part| part.to_owned())
            .collect()
    };
    let changed = "The files are no longer as they were saved.";
    let (tracked, untracked): (Vec<&str>, Vec<&str>) = paths.iter().partition(|path| known(path));
    // Without a path Git would add every change there is.
    if !tracked.is_empty() {
        run(of_paths(&["add", "--update"]), &tracked).await?;
    }
    let now = runner.run(&git_args!["write-tree"], scoped.clone()).await?.line();
    let tree = git_args!["rev-parse", "--verify", format!("{stash}^{{tree}}")];
    if now != runner.run(&tree, scoped.clone()).await?.line() {
        return refused(changed);
    }
    if !untracked.is_empty() {
        // The third parent of a stash has the untracked files, and nothing else.
        run(of_paths(&["add"]), &untracked).await?;
        let files = git_args!["ls-tree", "-r", "-z", "--full-tree", format!("{stash}^3")];
        let files = runner.run(&files, scoped.clone()).await?.stdout;
        // `<mode> blob <id>`, where the index has `<mode> <id> 0`.
        let saved: HashSet<Vec<u8>> = files
            .split(|byte| *byte == 0)
            .filter_map(|record| {
                let details = std::str::from_utf8(record.split(|byte| *byte == b'\t').next()?).ok()?;
                let mut details = details.split(' ');
                let (mode, _, id) = (details.next()?, details.next()?, details.next()?);
                Some([format!("{mode} {id} 0\t").as_bytes(), record_path(record)].concat())
            })
            .collect();
        let now = index_records(runner, scoped, &untracked).await?;
        if now.len() != untracked.len() || now.iter().any(|record| !saved.contains(record)) {
            return refused(changed);
        }
    }
    let source = format!("--source={head}");
    run(of_paths(&["restore", &source, "--staged", "--worktree"]), paths).await?;
    Ok(())
}

/// Stores an ordinary two-parent stash of the selected lines, then removes only that reviewed
/// selection. `HEAD` never moves. Returns the stash commit.
///
/// Fails with [`StaleWorkingSnapshotError`] when the diff is no longer the reviewed one, with
/// [`WorkingChangeActionError`] when the selection cannot be stashed, with
/// [`super::revision::RevisionPathError`] when the file is no longer changed, and with
/// `OPERATION_FAILED` when the selection is saved but still in the working tree. After any other
/// error, cancellation included, no stash was made and nothing was changed.
pub async fn save_partial_stash(runner: &dyn GitRun, input: PartialStashInput<'_>) -> Result<String> {
    let area = input.target.area;
    if area == RepositoryWorkingChangeArea::Ignored {
        return refused("Select changed text in the staged or unstaged diff.");
    }
    if detect_pending_operation(input.git_dir).await?.is_some() {
        return refused("Finish the current Git operation before saving selected changes.");
    }
    let observed = Observed::new(runner);
    let diff = read_target(&observed, &input).await?;
    if diff.snapshot.as_deref() != Some(input.snapshot) {
        return Err(StaleWorkingSnapshotError.into());
    }
    if diff.state != RepositoryDiffState::Text {
        return refused("Only bounded text changes support hunk or line stashes.");
    }
    let content = observed.diff();
    let details = observed.status();
    refuse_partial_link(&details, input.target, &content, input.selection)?;
    if details.intended.contains(&input.target.path) {
        return refused(format!(
            "{} is only marked to be added. Stage or unmark it before stashing part of it.",
            shown_path(&input.target.path)
        ));
    }
    let forward = select_patch(&content, input.selection, false, Numbering::Applied { offset: 0 })?;
    let reverse = select_patch(&content, input.selection, true, Numbering::Applied { offset: 0 })?;
    if forward.bytes.is_empty() || reverse.bytes.is_empty() {
        return refused("Select at least one changed line.");
    }

    let options = RunOptions::new(input.cwd)
        .timeout_ms(SELECTION_STASH_TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT);
    let run = |args: Vec<String>, options: RunOptions| async move {
        let output = runner.run(&args, options).await?.text();
        Ok::<_, Error>(output.trim().to_owned())
    };
    let path = input.target.path.as_str();
    let staged = area == RepositoryWorkingChangeArea::Staged;
    // The staged text is at another line in the file when lines before it are changed again.
    let from_worktree = if staged {
        let offset = worktree_offset(&observed, &input, &options, reverse.target).await?;
        select_patch(&content, input.selection, true, Numbering::Applied { offset })?.bytes
    } else {
        reverse.bytes.clone()
    };

    let head = run(git_args!["rev-parse", "--verify", "HEAD"], options.clone()).await?;
    let branch = run(git_args!["branch", "--show-current"], options.clone()).await?;
    let branch = if branch.is_empty() { "detached HEAD" } else { &branch };
    let directory = temporary_directory("git-workbench-partial-stash-")?;
    let index_file = directory.path().join("index");
    let scoped = || options.clone().index_file(&index_file);
    let apply = |flags: &[&str]| {
        let mut args = git_args!["apply", "--whitespace=nowarn"];
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        if input.selection.has_no_context() {
            args.push(String::from("--unidiff-zero"));
        }
        args.push(String::from("-"));
        args
    };

    run(git_args!["read-tree", head.as_str()], scoped()).await?;
    if area == RepositoryWorkingChangeArea::Unstaged {
        // An unstaged selection is relative to the index. A synthetic base preserves this context
        // without adding the user's other staged changes to the stash's change set. Of a staged
        // rename the old name is gone from the index and so from the base; the origin of a copy is
        // still there.
        let mut paths = vec![path];
        paths.extend(
            input
                .target
                .previous_path
                .as_deref()
                .filter(|previous| *previous != path),
        );
        let records = index_records(runner, &options, &paths).await?;
        run(
            git_args!["update-index", "--force-remove", "-z", "--stdin"],
            scoped().stdin(nul_terminated(&paths)),
        )
        .await?;
        run(
            git_args!["update-index", "-z", "--index-info"],
            scoped().stdin(nul_terminated(records)),
        )
        .await?;
    }
    let base_tree = run(git_args!["write-tree"], scoped()).await?;
    let head_tree = run(git_args!["rev-parse", format!("{head}^{{tree}}")], options.clone()).await?;
    let commit = commit_tree(runner, &options).await;
    let base = if base_tree == head_tree {
        head
    } else {
        run(
            [commit.clone(), git_args![base_tree.as_str(), "-p", head]].concat(),
            options.clone().stdin(format!("Partial stash base for {path}\n")),
        )
        .await?
    };
    run(apply(&["--cached"]), scoped().stdin(forward.bytes)).await?;
    let selected_tree = run(git_args!["write-tree"], scoped()).await?;
    let index_commit = run(
        [
            commit.clone(),
            git_args![
                if staged {
                    selected_tree.as_str()
                } else {
                    base_tree.as_str()
                },
                "-p",
                base.as_str()
            ],
        ]
        .concat(),
        options.clone().stdin(format!("index on {branch}: selected changes\n")),
    )
    .await?;
    let message = match js_trim(input.message) {
        "" => default_message(path),
        message => message.to_owned(),
    };
    let message = format!("On {branch}: {message}");
    let stash = run(
        [
            commit,
            git_args![selected_tree, "-p", base.as_str(), "-p", index_commit],
        ]
        .concat(),
        options.clone().stdin(format!("{message}\n")),
    )
    .await?;

    let worktree = || options.clone().stdin(from_worktree.clone());
    let index = || options.clone().stdin(reverse.bytes.clone());
    run(apply(&["--reverse", "--check"]), worktree()).await?;
    if staged {
        run(apply(&["--cached", "--reverse", "--check"]), index()).await?;
    }
    if read_target(&observed, &input).await?.snapshot.as_deref() != Some(input.snapshot) {
        return Err(StaleWorkingSnapshotError.into());
    }
    check_cancelled(input.cancel)?;
    // Publish before changing files. A failure after this point always leaves the selected bytes
    // saved.
    if let Err(error) = run(
        git_args!["stash", "store", "--message", message, stash.as_str()],
        options.clone(),
    )
    .await
    {
        let stashes = stash_commits(runner, options.clone()).await;
        if stashes.map_err(|_| perhaps_saved())?.first() != Some(&stash) {
            return Err(error);
        }
    }
    let removed = async {
        if staged {
            run(apply(&["--cached", "--reverse"]), index()).await?;
        }
        run(apply(&["--reverse"]), worktree()).await
    };
    match removed.await {
        Ok(_) => Ok(stash),
        Err(cause) => Err(saved_but_not_removed("The selection was", &stash, &cause)),
    }
}

/// The message of a selection saved without one. A long path is cut so that the whole stays within
/// what a stash message may have.
fn default_message(path: &str) -> String {
    const LEAD: &str = "Selected changes in ";
    let room = STASH_MESSAGE_LIMIT - LEAD.len();
    if utf16_len(path) <= room {
        format!("{LEAD}{path}")
    } else {
        format!("{LEAD}{}…", truncate_utf16(path, room - 1))
    }
}

async fn read_target(runner: &Observed<'_>, input: &PartialStashInput<'_>) -> Result<RepositoryDiff> {
    let target = RepositoryDiffTarget::from(input.target.clone());
    read_repository_diff(
        runner,
        ReadRepositoryDiffInput::new(input.repository_id, input.cwd, target).options(input.selection.diff_options()),
    )
    .await
}

/// How many lines further down than in the index the `range` of a staged file is in the working
/// tree.
///
/// The selected text must be there unchanged. `git apply` alone would settle for a copy of it
/// elsewhere in the file and remove that one.
async fn worktree_offset(
    observed: &Observed<'_>,
    input: &PartialStashInput<'_>,
    options: &RunOptions,
    range: TargetRange,
) -> Result<i64> {
    let path = input.target.path.as_str();
    match read_hidden_edits(observed, input.cwd, options.clone()).await {
        Ok(edits) if edits.iter().all(|edit| edit.path != path) => {}
        Ok(_) => {
            return refused(format!(
                "Git is set to ignore changes to {}, so stashing part of it could mix them up with the selection. Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them.",
                shown_path(path)
            ));
        }
        Err(_) => {
            return refused(
                "The files Git is set to ignore changes to could not be checked for edits, so nothing was stashed.",
            );
        }
    }
    let changes = read_working_changes(observed, ReadWorkingChangesInput::new(input.repository_id, input.cwd)).await?;
    if !changes.unstaged.iter().any(|change| change.path == path) {
        return Ok(0);
    }
    let args = git_args![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--patch",
        "--unified=0",
        "--inter-hunk-context=0",
        "--no-renames",
        "--",
        path
    ];
    let output = observed.run(&args, options.clone()).await?.stdout;
    let overlapping = || {
        refused(format!(
            "{} has unstaged changes in the selected lines. Stage or discard them before stashing the selection.",
            shown_path(path)
        ))
    };
    if !output
        .split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"@@ -"))
    {
        // Only the mode changed, or Git does not compare the file as text.
        return if output
            .split(|byte| *byte == b'\n')
            .any(|line| line.starts_with(b"Binary files "))
        {
            overlapping()
        } else {
            Ok(0)
        };
    }
    let mut offset = 0;
    for hunk in &parse_patch(&output)?.hunks {
        let end = hunk.old.start + hunk.old.count;
        if end <= range.start {
            offset += hunk.new.count as i64 - hunk.old.count as i64;
        } else if hunk.old.start < range.start + range.count {
            return overlapping();
        }
    }
    Ok(offset)
}

#[cfg(test)]
mod tests;
