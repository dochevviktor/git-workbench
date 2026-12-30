//! The state an interrupted operation left a worktree in, and the ways out of it.
//!
//! Nothing here may lose work. Local changes that an operation would overwrite are first saved as
//! a stash with a name of its own, a private reference that keeps the stash commit alive whatever
//! happens to the stash list, and an entry in a small document in the Git directory. The entry is
//! written before the stash is made and completed afterwards, so an application that stops at any
//! point in between still finds the saved work. Every way out is checked against a token of the
//! state the user reviewed, and the order of the steps is part of the guarantee: each destructive
//! step comes after the record that makes it reversible.
//!
//! The functions expect to run one at a time per repository (inside its mutation queue), except
//! the two reads [`read_recovery`] and [`preview_local_changes`].

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::time::SystemTime;

use futures::future::try_join_all;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

mod exact_files;

use exact_files::ExactFiles;

use super::complete_stash::{unsaved_obstacles, NewFiles};
use super::history_operation::{
    abandoned_edits, keep_edits_from_before, keep_hidden_edits, read_hidden_edits, shown_hidden_edits, KeptEdits,
    Threat, HIDDEN_LISTING_LIMIT,
};
use super::interactive_rebase::finish_without_dependent_branches;
use super::interactive_rebase_artifacts::{
    cleanup_interactive_rebase_artifacts, dismiss_rebase_backup, is_utc_datetime, read_rebase_backups,
    RepositoryRebaseBackup,
};
use super::network::display_output;
use super::pending_operation::{
    detect_pending_operation, read_git_dir_text, read_operation_info, read_rebase_edit_state,
    read_single_no_commit_operation, RebaseEditState, RepositoryCommitPendingOperation,
};
use super::reference::read_head;
use super::staging::shown_paths;
use super::stash::{drop_stash, read_stash_list, StashListLine};
use super::stash_application::journal_file::{
    remove_if_present, temporary_sibling, write_new_private_file, LiteralOne,
};
use super::stash_application::{
    abort_stash_application, begin_stash_application, finish_stash_application, forget_refused_stash_application,
    read_stash_application, refuse_stash_over_edits, return_from_stash_checkout, StashCheckoutOrigin,
};
use super::working_snapshot::create_working_snapshot;
use super::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChange, RepositoryWorkingChangeStatus,
    RepositoryWorkingChanges,
};
use crate::clock::now_iso;
use crate::dto::{HeadState, RepositoryHead};
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_snapshot, is_uuid, Validate, Validation};
use crate::text::{contract_len, truncate_utf16};

/// The document in the worktree's Git directory that lists the saved copies.
pub const RECOVERY_FILE: &str = "git-workbench-recovery.json";

/// The most saved copies one worktree keeps.
pub const RECOVERY_COPY_LIMIT: usize = 100;

/// The longest title of a saved copy, in UTF-16 code units. Longer ones are cut.
pub const RECOVERY_TITLE_LIMIT: usize = 512;

/// The most tracked paths a preview lists.
const PREVIEW_PATH_LIMIT: usize = 10_000;

const MIB: u64 = 1024 * 1024;

const DOCUMENT_SIZE_LIMIT: u64 = MIB;
const ANCHOR_SIZE_LIMIT: u64 = 8 * MIB;
const FINGERPRINT_CHANGE_LIMIT: u64 = 8 * MIB;
const FINGERPRINT_TOTAL_LIMIT: u64 = 64 * MIB;
const PREVIEW_SIZE_LIMIT: u64 = 256 * MIB;

/// Files of the Git directory that tell the state of an operation. A change to any of them makes
/// a reviewed recovery state stale.
const ANCHORS: [&str; 22] = [
    "HEAD",
    "ORIG_HEAD",
    "MERGE_HEAD",
    "SQUASH_MSG",
    "REBASE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge/head-name",
    "rebase-merge/onto",
    "rebase-merge/orig-head",
    "rebase-merge/msgnum",
    "rebase-merge/git-rebase-todo",
    "rebase-merge/done",
    "rebase-merge/update-refs",
    "rebase-apply/head-name",
    "rebase-apply/onto",
    "rebase-apply/orig-head",
    "rebase-apply/next",
    "sequencer/todo",
    "sequencer/opts",
    "sequencer/head",
    "git-workbench-stash-apply.json",
];

/// `repositoryLocalChangesPolicySchema`: what happens to local changes before an operation that
/// replaces the working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryLocalChangesPolicy {
    /// They stay where they are; Git refuses the operation when they are in its way.
    Keep,
    /// They are saved and applied again afterwards.
    Stash,
    /// They are removed from the working tree. A recovery copy is kept all the same.
    Discard,
}

/// `repositoryLocalChangesPreviewSchema`: what a stash or discard would take away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLocalChangesPreview {
    /// The token [`with_local_changes`] compares before it saves anything.
    pub snapshot: String,
    /// Tracked paths with staged or unstaged changes, each once; a rename lists both names.
    pub paths: Vec<String>,
    pub untracked_paths: Vec<String>,
    /// Untracked nested repositories and changed submodules. Git leaves their folders as they are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
}

/// `repositoryRecoveryCopySchema`: one saved copy of local changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRecoveryCopy {
    /// A UUID. It names the copy's reference and appears in its stash message.
    pub id: String,
    /// The stash commit. `None` when the application stopped before the stash was made.
    #[serde(deserialize_with = "strict::nullable")]
    pub commit_id: Option<String>,
    pub title: String,
    pub created_at: String,
    /// The copy still has to be applied, or its application still has to be completed.
    pub pending: bool,
}

impl RepositoryRecoveryCopy {
    /// Whether the value satisfies every bound of `repositoryRecoveryCopySchema`.
    pub fn is_valid(&self) -> bool {
        is_uuid(&self.id)
            && self.commit_id.as_deref().is_none_or(is_object_id)
            && contract_len(&self.title) <= RECOVERY_TITLE_LIMIT
            && is_utc_datetime(&self.created_at)
    }
}

/// `repositoryRecoveryStateSchema`: what is in progress, and what can be recovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRecoveryState {
    pub copies: Vec<RepositoryRecoveryCopy>,
    /// The branch an interrupted checkout can return to.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub checkout_return_branch: Option<String>,
    pub rebase_backups: Vec<RepositoryRebaseBackup>,
    pub operation_label: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
    pub conflicted_count: u32,
    pub rebase_edit: RebaseEditState,
    /// Folders with edits that an operation kept safe and never put back, because the application
    /// was killed for example.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_edits: Vec<String>,
    /// The token [`recover`] compares before it acts.
    pub snapshot: String,
}

/// The `action` of a [`RepositoryRecoveryRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryRecoveryAction {
    Continue,
    Skip,
    Abort,
    /// Undo a stash application that followed a checkout, and return to the original branch.
    AbortCheckout,
    /// Apply a saved copy to a clean working tree.
    Apply,
    /// Declare a saved copy handled.
    Finish,
    /// Forget a saved copy and its reference, if it still has one. Its Git stash stays.
    Drop,
    DismissRebaseBackup,
}

impl RepositoryRecoveryAction {
    /// The contract's spelling. For continue, skip and abort it is also Git's option name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Skip => "skip",
            Self::Abort => "abort",
            Self::AbortCheckout => "abort-checkout",
            Self::Apply => "apply",
            Self::Finish => "finish",
            Self::Drop => "drop",
            Self::DismissRebaseBackup => "dismiss-rebase-backup",
        }
    }
}

/// `repositoryRecoveryRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRecoveryRequest {
    pub id: String,
    pub snapshot: String,
    pub action: RepositoryRecoveryAction,
    /// The saved copy, or the rebase backup, the action is about.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub copy_id: Option<String>,
}

impl Validate for RepositoryRecoveryRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_snapshot(&self.snapshot), "recovery snapshot")?;
        check(self.copy_id.as_deref().is_none_or(is_uuid), "recovery copy id")
    }
}

/// The worktree a recovery function works on.
#[derive(Debug, Clone, Copy)]
pub struct RecoveryContext<'a> {
    /// The repository's ID.
    pub id: &'a str,
    pub cwd: &'a Path,
    /// The worktree's own Git directory.
    pub git_dir: &'a Path,
    /// `HEAD` as the caller last read it. It is part of both tokens, and in
    /// [`with_local_changes`] it names the branch a checkout can return to.
    pub head: &'a RepositoryHead,
}

/// How [`with_local_changes`] treats the local changes.
#[derive(Debug, Clone, Copy)]
pub struct LocalChangesInput<'a> {
    pub policy: RepositoryLocalChangesPolicy,
    /// The token of the preview the user confirmed. Required unless the policy is `Keep`.
    pub expected: Option<&'a str>,
    /// Names the saved copy to the user. Cut to [`RECOVERY_TITLE_LIMIT`].
    pub title: &'a str,
    pub cancel: Option<&'a CancellationToken>,
}

/// Why the changes saved around a checkout are not simply back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutRecoveryOutcome {
    /// Applying them left conflicts to resolve.
    Conflicted,
    /// Their contents are back, but what was staged is not staged.
    IndexNotRestored,
    /// They are kept in Recovery. The text says why, in full sentences.
    NotReapplied(String),
}

/// The failure of work whose saved changes were not put back: something had changed by then.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ChangesKeptInRecovery(Error);

impl ChangesKeptInRecovery {
    /// Why the work failed, and whether its saved changes are still in Recovery.
    pub fn cause(error: &Error) -> (&Error, bool) {
        match error.downcast_ref::<Self>() {
            Some(Self(cause)) => (cause, true),
            None => (error, false),
        }
    }

    /// `error` as the user reads it: when the saved changes are still in Recovery it says so. `what`
    /// is the work, as in "The pull".
    pub fn explain(error: Error, what: &str) -> Error {
        let (cause, true) = Self::cause(&error) else {
            return error;
        };
        let message = cause.as_expected().map_or_else(
            || format!("{what} did not complete."),
            |expected| expected.message.clone(),
        );
        Error::operation_failed(format!("{message} Saved changes are available in Recovery."))
    }
}

/// Turns the result of a checkout into one that tells the user about the unfinished
/// reapplication. Giving one to [`with_local_changes`] marks the work as a checkout.
pub type CheckoutRecovery<'a, T> = Box<dyn FnOnce(T, CheckoutRecoveryOutcome) -> T + Send + 'a>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<Copies> {
    version: LiteralOne,
    copies: Copies,
}

/// The reference that keeps the commit of a saved copy alive.
pub fn recovery_ref(id: &str) -> String {
    format!("refs/git-workbench/recovery/{id}")
}

fn options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(120_000)
        .max_output_bytes(4 * 1024 * 1024)
}

fn cancelled() -> Error {
    GitError::Cancelled.into()
}

fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// The bytes of a file whose own directory entry is at most `limit` bytes.
async fn read_limited(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    if tokio::fs::symlink_metadata(path).await?.len() > limit {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    tokio::fs::read(path).await
}

/// A title within the bound every reader of the document enforces.
fn cut_title(title: &str) -> &str {
    truncate_utf16(title, RECOVERY_TITLE_LIMIT)
}

/// The commit of the stash that was made for the copy `id`. The ID in its message is unique, so
/// neither the user's own stashes nor the position in the list can lead to another one.
fn find_saved_stash(stashes: &[StashListLine], id: &str) -> Option<String> {
    let name = format!("Git Workbench recovery {id}:");
    stashes
        .iter()
        .find(|stash| stash.message.contains(&name))
        .map(|stash| stash.commit_id.clone())
}

/// Whether a reference with exactly this name exists. A failure to look is an error, not "no".
async fn reference_exists(runner: &dyn GitRun, cwd: &Path, name: &str) -> Result<bool> {
    let args = git_args!["for-each-ref", "--format=%(refname)", name];
    let listed = runner.run(&args, options(cwd)).await?.text();
    Ok(listed.lines().any(|line| line == name))
}

/// The newest stash, or `None` when there is none.
async fn newest_stash(runner: &dyn GitRun, cwd: &Path) -> Result<Option<String>> {
    let args = git_args!["rev-parse", "--verify", "--quiet", "refs/stash"];
    match runner.run(&args, options(cwd)).await {
        Ok(result) => Ok(Some(result.text().trim().to_owned())),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn load(runner: &dyn GitRun, context: RecoveryContext<'_>) -> Result<Vec<RepositoryRecoveryCopy>> {
    let unreadable = || {
        Error::operation_failed(
            "Recovery metadata could not be read. Saved changes remain in Git stashes and refs/git-workbench/recovery.",
        )
    };
    let bytes = match read_limited(&context.git_dir.join(RECOVERY_FILE), DOCUMENT_SIZE_LIMIT).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unreadable()),
    };
    let mut copies = serde_json::from_str::<Document<Vec<RepositoryRecoveryCopy>>>(&String::from_utf8_lossy(&bytes))
        .ok()
        .map(|document| document.copies)
        // Earlier versions could write a title over the limit. It is only a label: refusing the
        // document for it would lock the user out of the work saved behind it.
        .map(|mut copies| {
            for copy in &mut copies {
                copy.title = cut_title(&copy.title).to_owned();
            }
            copies
        })
        .filter(|copies| copies.len() <= RECOVERY_COPY_LIMIT && copies.iter().all(RepositoryRecoveryCopy::is_valid))
        .ok_or_else(unreadable)?;
    // If the app stopped after stash push, its journal entry still identifies the exact saved stash.
    if copies.iter().any(|copy| copy.commit_id.is_none()) {
        let stashes = read_stash_list(runner, context.cwd).await?;
        for copy in copies.iter_mut().filter(|copy| copy.commit_id.is_none()) {
            copy.commit_id = find_saved_stash(&stashes, &copy.id);
        }
    }
    Ok(copies)
}

async fn save(context: RecoveryContext<'_>, copies: &[RepositoryRecoveryCopy]) -> Result<()> {
    let temporary = temporary_sibling(context.git_dir, RECOVERY_FILE);
    let mut contents = serde_json::to_vec(&Document {
        version: LiteralOne,
        copies,
    })?;
    contents.push(b'\n');
    let result = async {
        write_new_private_file(&temporary, &contents).await?;
        tokio::fs::rename(&temporary, context.git_dir.join(RECOVERY_FILE)).await
    }
    .await;
    if result.is_err() {
        let _ = remove_if_present(&temporary).await;
    }
    Ok(result?)
}

/// The list with `pending` set on every copy `matches` selects.
fn with_pending(
    copies: &[RepositoryRecoveryCopy],
    pending: bool,
    matches: impl Fn(&RepositoryRecoveryCopy) -> bool,
) -> Vec<RepositoryRecoveryCopy> {
    copies
        .iter()
        .cloned()
        .map(|mut copy| {
            if matches(&copy) {
                copy.pending = pending;
            }
            copy
        })
        .collect()
}

async fn working_changes(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    include_untracked: bool,
) -> Result<RepositoryWorkingChanges> {
    read_working_changes(
        runner,
        ReadWorkingChangesInput::new(context.id, context.cwd).untracked(include_untracked),
    )
    .await
}

/// The digest of an anchor file, or an empty string when there is none.
async fn anchor(git_dir: &Path, name: &str) -> Result<String> {
    match read_limited(&git_dir.join(name), ANCHOR_SIZE_LIMIT).await {
        Ok(bytes) => Ok(hex::encode(Sha256::digest(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(Error::operation_failed(
            "Git recovery state could not be inspected safely.",
        )),
    }
}

/// What a file's directory entry says about it, for files too large to hash.
#[derive(Serialize)]
struct FileState<'a> {
    path: &'a str,
    mode: Option<u32>,
    size: u64,
    modified: Option<(i64, i64)>,
    changed: Option<(i64, i64)>,
}

async fn file_state<'a>(cwd: &Path, path: &'a str) -> FileState<'a> {
    let details = tokio::fs::symlink_metadata(cwd.join(path)).await.ok();
    let (mode, modified, changed) = details.as_ref().map(entry_state).unwrap_or_default();
    FileState {
        path,
        mode,
        size: details.map_or(0, |details| details.len()),
        modified,
        changed,
    }
}

type EntryState = (Option<u32>, Option<(i64, i64)>, Option<(i64, i64)>);

/// Mode, modification time and change time.
#[cfg(unix)]
fn entry_state(details: &std::fs::Metadata) -> EntryState {
    use std::os::unix::fs::MetadataExt;
    (
        Some(details.mode()),
        Some((details.mtime(), details.mtime_nsec())),
        Some((details.ctime(), details.ctime_nsec())),
    )
}

/// The standard library exposes no change time here; the creation time takes its place.
#[cfg(not(unix))]
fn entry_state(details: &std::fs::Metadata) -> EntryState {
    let time = |value: std::io::Result<std::time::SystemTime>| {
        let elapsed = value.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((elapsed.as_secs() as i64, i64::from(elapsed.subsec_nanos())))
    };
    (
        Some(u32::from(details.permissions().readonly())),
        time(details.modified()),
        time(details.created()),
    )
}

async fn fingerprint_changes(cwd: &Path, changes: &RepositoryWorkingChanges) -> Result<Vec<String>> {
    let mut fingerprints = Vec::new();
    let mut hashed_bytes = 0;
    for change in changes.staged.iter().chain(&changes.unstaged) {
        let mut files = Vec::with_capacity(2);
        for path in changed_paths(change) {
            files.push(file_state(cwd, path).await);
        }
        let size: u64 = files.iter().map(|file| file.size).sum();
        // Ordinary idle polling must not hash the entire working tree. Active recovery fingerprints
        // are bounded; very large files retain their status, size, mode and change-time guards.
        if size <= FINGERPRINT_CHANGE_LIMIT && hashed_bytes + size <= FINGERPRINT_TOTAL_LIMIT {
            hashed_bytes += size;
            fingerprints.push(create_working_snapshot(cwd, &change.target(), change).await?);
        } else {
            fingerprints.push(serde_json::to_string(&(change, files))?);
        }
    }
    Ok(fingerprints)
}

/// The path of a change, then the path it was renamed from.
fn changed_paths(change: &RepositoryWorkingChange) -> impl Iterator<Item = &str> {
    std::iter::once(change.path.as_str()).chain(change.previous_path.as_deref().filter(|path| !path.is_empty()))
}

/// Reads what is in progress in the worktree and which saved copies and rebase backups it has.
///
/// The snapshot covers `HEAD`, the copies and backups, the files in which Git keeps the state of
/// an operation and, while one is in progress, the changed files themselves. Nothing is modified.
///
/// Fails with `OPERATION_FAILED` when the recovery document, the stash application record or one
/// of Git's state files exists but cannot be read safely; an unreadable document is never treated
/// as "nothing saved".
pub async fn read_recovery(runner: &dyn GitRun, context: RecoveryContext<'_>) -> Result<RepositoryRecoveryState> {
    let (copies, pending_operation, changes, rebase_edit, rebase_backups) = tokio::try_join!(
        load(runner, context),
        detect_pending_operation(context.git_dir),
        working_changes(runner, context, false),
        read_rebase_edit_state(runner, context.cwd, context.git_dir, context.head.commit.as_deref()),
        read_rebase_backups(context.git_dir),
    )?;
    let anchors = try_join_all(ANCHORS.map(|name| anchor(context.git_dir, name))).await?;
    let fingerprints = if pending_operation.is_some() {
        fingerprint_changes(context.cwd, &changes).await?
    } else {
        Vec::new()
    };
    let operation_label = if pending_operation.is_some() || changes.counts.conflicted > 0 {
        read_operation_info(runner, context.cwd, context.git_dir)
            .await?
            .operation_label
    } else {
        String::from("No operation in progress")
    };
    let checkout_return_branch = if pending_operation == Some(RepositoryCommitPendingOperation::Stash) {
        read_stash_application(context.git_dir)
            .await?
            .and_then(|application| application.checkout_from)
            .map(|origin| origin.branch)
    } else {
        None
    };
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&(
        context.head,
        &copies,
        &rebase_backups,
        pending_operation,
        rebase_edit,
        &anchors,
        &fingerprints,
    ))?));
    Ok(RepositoryRecoveryState {
        copies,
        checkout_return_branch,
        rebase_backups,
        operation_label,
        pending_operation,
        conflicted_count: changes.counts.conflicted,
        rebase_edit,
        kept_edits: abandoned_edits(context.git_dir).await,
        snapshot,
    })
}

/// Lists the local changes a stash or discard would take away, with a token over their contents.
/// Nothing is modified.
///
/// Submodules and nested repositories are named apart: Git neither saves nor touches their folders.
/// A staged change of a submodule is saved together with files, but never alone.
///
/// Fails with `UNAVAILABLE` for changes that could not be saved completely: more than 10,000 in
/// one area or 10,000 tracked paths together, or more than 256 MiB.
pub async fn preview_local_changes(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
) -> Result<RepositoryLocalChangesPreview> {
    let changes = working_changes(runner, context, true).await?;
    preview_of(context, &changes).await
}

async fn preview_of(
    context: RecoveryContext<'_>,
    changes: &RepositoryWorkingChanges,
) -> Result<RepositoryLocalChangesPreview> {
    let saves = changes.has_changed_files();
    // Its folder is there, or there is nothing to save it with.
    let stays = |change: &RepositoryWorkingChange| {
        change.is_submodule() && (!saves || change.status != RepositoryWorkingChangeStatus::Deleted)
    };
    let tracked = || changes.staged.iter().chain(&changes.unstaged);
    let mut seen = HashSet::new();
    let paths: Vec<String> = tracked()
        .filter(|change| !stays(change))
        .flat_map(changed_paths)
        .filter(|path| seen.insert(*path))
        .map(str::to_owned)
        .collect();
    let left_out: Vec<String> = tracked()
        .filter(|change| stays(change))
        .chain(changes.untracked.iter().filter(|change| change.nested_repository))
        .map(|change| change.path.as_str())
        .filter(|path| seen.insert(*path))
        .take(PREVIEW_PATH_LIMIT)
        .map(str::to_owned)
        .collect();
    // Each area can be within its own limit while staged, unstaged and former names together are not.
    if changes.truncated || paths.len() > PREVIEW_PATH_LIMIT {
        return Err(Error::unavailable(
            "There are too many changes to preview safely. Commit or stash them with Git first.",
        ));
    }
    let mut fingerprints = Vec::new();
    let mut bytes = 0;
    for change in tracked().chain(&changes.untracked) {
        let details = tokio::fs::symlink_metadata(context.cwd.join(&change.path)).await.ok();
        // Not what is in the folder, but that it is there and what is staged for it.
        if change.nested_repository || change.is_submodule() && details.as_ref().is_none_or(std::fs::Metadata::is_dir) {
            fingerprints.push(serde_json::to_string(change)?);
            continue;
        }
        bytes += details.map_or(0, |details| details.len());
        if bytes > PREVIEW_SIZE_LIMIT {
            return Err(Error::unavailable(
                "Local changes exceed the safe preview size. Save them with Git first.",
            ));
        }
        fingerprints.push(create_working_snapshot(context.cwd, &change.target(), change).await?);
    }
    let pending_operation = detect_pending_operation(context.git_dir).await?;
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&(
        context.head,
        &fingerprints,
        pending_operation,
    ))?));
    Ok(RepositoryLocalChangesPreview {
        snapshot,
        paths,
        untracked_paths: changes
            .untracked
            .iter()
            .filter(|change| !change.nested_repository)
            .map(|change| change.path.clone())
            .collect(),
        left_out,
        pending_operation,
    })
}

fn changed_after_preview() -> Error {
    Error::stale_snapshot("Local changes changed after the preview. Review them again.")
}

/// Refuses to save by stash while a file marked assume-unchanged has an edit: `git stash push`
/// saves what the diff shows and then resets hard, which replaces such a file. A file marked
/// skip-worktree is left alone.
async fn refuse_unsaved_hidden_edits(runner: &dyn GitRun, cwd: &Path) -> Result<()> {
    let limit = options(cwd).max_output_bytes(HIDDEN_LISTING_LIMIT);
    let Ok(mut edits) = read_hidden_edits(runner, cwd, limit).await else {
        return Err(Error::operation_failed(
            "The files Git is set to ignore changes to could not be checked for edits, so nothing was saved.",
        ));
    };
    edits.retain(|edit| !edit.skip_worktree);
    if edits.is_empty() {
        return Ok(());
    }
    Err(Error::operation_failed(format!(
        "Git is set to ignore changes to {}, so saving the local changes could overwrite them without a Recovery \
         copy. Clear that setting with git update-index --no-assume-unchanged, then commit, stash, or restore them.",
        shown_hidden_edits(&edits)
    )))
}

/// Runs `work` with the local changes out of its way, as the policy says.
///
/// Runs inside the common-repository mutation queue. Recovery refs always retain the saved data.
///
/// With `Keep` this is just `work`. Otherwise the changes must still be the ones the user
/// reviewed (`STALE_SNAPSHOT`), no operation may be in progress, no earlier copy may be waiting and
/// no file marked assume-unchanged may have an edit (`OPERATION_FAILED`). Then they are saved, untracked files included, and `work` runs. When the
/// changes are gone by the time they should be saved, that is `STALE_SNAPSHOT` too: nothing is
/// recorded and `work` does not run. With
/// `Stash` they are applied again afterwards, unless the work paused in an operation or left
/// changes of its own: then the copy stays pending for Recovery. With `Discard` the copy is only
/// kept. A cancellation that arrives while the changes are saved puts them back; one that arrives
/// after `work` has completed stops nothing. When `work` fails, its error is returned and the changes
/// are put back, unless the branch moved, an operation is unfinished or a file changed: then the copy
/// stays pending and the error is a [`ChangesKeptInRecovery`].
///
/// `checkout_recovery` marks the work as a checkout. Conflicts, or a staged state that could not
/// be restored, then become part of the result instead of an error; the stash application stays
/// open and can return to `context.head`'s branch. After a complete reapplication the automatic
/// stash entry is dropped, because the recovery reference already keeps the commit. Without it, a
/// failed reapplication is `OPERATION_FAILED`.
pub async fn with_local_changes<T, Work, WorkFuture>(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    input: LocalChangesInput<'_>,
    work: Work,
    checkout_recovery: Option<CheckoutRecovery<'_, T>>,
) -> Result<T>
where
    Work: FnOnce() -> WorkFuture,
    WorkFuture: Future<Output = Result<T>>,
{
    let LocalChangesInput {
        policy,
        expected,
        title,
        cancel,
    } = input;
    let title = cut_title(title);
    check_cancelled(cancel)?;
    if policy == RepositoryLocalChangesPolicy::Keep {
        return work().await;
    }
    let changes = working_changes(runner, context, true).await?;
    let preview = preview_of(context, &changes).await?;
    if expected != Some(preview.snapshot.as_str()) {
        return Err(changed_after_preview());
    }
    if let Some(pending) = preview.pending_operation {
        return Err(Error::operation_failed(format!(
            "Finish or abort the {} first.",
            pending.as_str()
        )));
    }
    if preview.paths.is_empty() && preview.untracked_paths.is_empty() {
        return work().await;
    }
    let mut copies = load(runner, context).await?;
    if copies.iter().any(|copy| copy.pending) {
        return Err(Error::operation_failed(
            "Resolve the pending saved changes in Recovery first.",
        ));
    }
    if copies.len() >= RECOVERY_COPY_LIMIT {
        return Err(Error::operation_failed(
            "Dismiss old recovery entries before saving more changes.",
        ));
    }
    refuse_unsaved_hidden_edits(runner, context.cwd).await?;
    let untracked: Vec<&str> = preview.untracked_paths.iter().map(String::as_str).collect();
    if let Some(refusal) = unsaved_obstacles(context.cwd, &changes, NewFiles::Include, &untracked).await? {
        return Err(Error::operation_failed(refusal));
    }
    let mut saved = RepositoryRecoveryCopy {
        id: uuid::Uuid::new_v4().to_string(),
        commit_id: None,
        title: title.to_owned(),
        created_at: now_iso(),
        pending: true,
    };
    let previous = newest_stash(runner, context.cwd).await?;
    // The session's position can be older than a commit made outside the application.
    let head = read_head(runner, context.cwd).await?;
    let changed = [&preview.paths[..], &preview.untracked_paths].concat();
    let exact = ExactFiles::read(runner, context.cwd, &changed).await?;
    copies.push(saved.clone());
    save(context, &copies).await?;
    // Do not interrupt the saving step. Cancellation after it leaves a named, recoverable stash.
    runner
        .run(
            &git_args![
                "stash",
                "push",
                "--include-untracked",
                "--message",
                format!("Git Workbench recovery {}: {title}", saved.id),
            ],
            options(context.cwd),
        )
        .await?;
    // Git also succeeds when there is nothing left to save, and then the newest stash is one the
    // user made. Only a stash that is new and carries this copy's ID is the saved work.
    let newest = newest_stash(runner, context.cwd).await?;
    let made = if newest.is_some() && newest != previous {
        find_saved_stash(&read_stash_list(runner, context.cwd).await?, &saved.id)
    } else {
        None
    };
    let Some(commit_id) = made else {
        copies.pop();
        save(context, &copies).await?;
        return Err(changed_after_preview());
    };
    saved.commit_id = Some(commit_id.clone());
    if !saved.is_valid() {
        return Err(Error::internal("The saved recovery copy could not be recorded."));
    }
    if let Some(last) = copies.last_mut() {
        *last = saved.clone();
    }
    runner
        .run(
            &git_args!["update-ref", recovery_ref(&saved.id), commit_id.as_str()],
            options(context.cwd),
        )
        .await?;
    save(context, &copies).await?;
    let kept = exact.keep(runner, context.cwd, &saved.id, &commit_id).await;
    if let Err(stopped) = kept.and_then(|()| check_cancelled(cancel)) {
        // Nothing has begun, so the changes go back to where they were.
        return Err(if put_back(runner, context, &saved, &commit_id, &head).await {
            stopped
        } else if !stopped.is_cancelled() {
            Error::other(ChangesKeptInRecovery(stopped))
        } else {
            Error::operation_failed(
                "The operation was cancelled before it began. The local changes had been saved by then and are kept \
                 in Recovery.",
            )
        });
    }
    let result = match work().await {
        Ok(result) => result,
        Err(error) if put_back(runner, context, &saved, &commit_id, &head).await => return Err(error),
        Err(error) => return Err(Error::other(ChangesKeptInRecovery(error))),
    };
    if policy == RepositoryLocalChangesPolicy::Discard {
        save(context, &with_pending(&copies, false, |copy| copy.id == saved.id)).await?;
        return Ok(result);
    }
    let Some(checkout_recovery) = checkout_recovery else {
        // A no-commit/squash merge deliberately pauses, and leaves intentional staged changes. Keep
        // the saved copy pending until they have been reviewed and committed, instead of applying
        // over their index.
        if accepts_saved_changes(runner, context).await? {
            reapply(runner, context, &saved, false).await?;
        }
        return Ok(result);
    };
    // The checkout has completed, whatever becomes of the saved changes.
    let outcome = match accepts_saved_changes(runner, context).await {
        Ok(true) => reapply(runner, context, &saved, true).await,
        Ok(false) => Ok(Some(CheckoutRecoveryOutcome::NotReapplied(
            "Files changed during the checkout, so the saved changes are kept in Recovery.".to_owned(),
        ))),
        Err(error) => Err(error),
    };
    let outcome = outcome.unwrap_or_else(|error| {
        Some(CheckoutRecoveryOutcome::NotReapplied(error.as_expected().map_or_else(
            || "The saved changes could not be put back and are kept in Recovery.".to_owned(),
            |expected| expected.message.clone(),
        )))
    });
    if let Some(outcome) = outcome {
        return Ok(checkout_recovery(result, outcome));
    }
    // Drop only this exact automatic stash, and only after the first application succeeds. Failed
    // cleanup does not undo a successful checkout; the named recovery ref remains.
    let _ = drop_stash(runner, context.cwd, &commit_id).await;
    Ok(result)
}

/// Whether saved changes can be applied now: no operation waits, and nothing tracked is changed.
async fn accepts_saved_changes(runner: &dyn GitRun, context: RecoveryContext<'_>) -> Result<bool> {
    Ok(detect_pending_operation(context.git_dir).await?.is_none()
        && working_changes(runner, context, false).await?.accepts_stash())
}

/// Puts the changes back where they were saved, if everything else is as it was. `false` leaves
/// them in Recovery.
async fn put_back(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    saved: &RepositoryRecoveryCopy,
    commit_id: &str,
    before: &RepositoryHead,
) -> bool {
    let unmoved = read_head(runner, context.cwd).await.is_ok_and(|head| head == *before);
    let back = unmoved
        && accepts_saved_changes(runner, context).await.unwrap_or(false)
        && reapply(runner, context, saved, false).await.is_ok();
    if back {
        let _ = drop_stash(runner, context.cwd, commit_id).await;
    }
    back
}

/// Preserve tracked work without moving HEAD, index entries, or working files before a discard of
/// `paths`.
///
/// Returns the ID of the copy. Fails with `OPERATION_FAILED` when there is nothing Git can save or
/// when 100 copies are already kept. The caller must not discard anything unless this succeeds, and
/// gives the copy back to [`forget_discard_recovery`] when it then discards nothing.
pub async fn save_discard_recovery(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    title: &str,
    paths: &[String],
) -> Result<String> {
    let title = cut_title(title);
    let mut copies = load(runner, context).await?;
    if copies.len() >= RECOVERY_COPY_LIMIT {
        return Err(Error::operation_failed(
            "Dismiss old recovery entries before discarding more changes.",
        ));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let exact = ExactFiles::read(runner, context.cwd, paths).await?;
    let commit_id = runner
        .run(
            &git_args!["stash", "create", format!("Git Workbench recovery {id}: {title}")],
            options(context.cwd),
        )
        .await?
        .text()
        .trim()
        .to_owned();
    if !is_object_id(&commit_id) {
        return Err(Error::operation_failed(
            "Git could not save a recovery copy; no changes were discarded.",
        ));
    }
    runner
        .run(
            &git_args!["update-ref", recovery_ref(&id), commit_id.as_str()],
            options(context.cwd),
        )
        .await?;
    exact.keep(runner, context.cwd, &id, &commit_id).await?;
    copies.push(RepositoryRecoveryCopy {
        id: id.clone(),
        commit_id: Some(commit_id),
        title: title.to_owned(),
        created_at: now_iso(),
        pending: false,
    });
    save(context, &copies).await?;
    Ok(id)
}

/// Removes a copy that [`save_discard_recovery`] made for a discard that then changed nothing: the
/// files are all still there. A copy that cannot be removed stays listed and can be dismissed.
pub async fn forget_discard_recovery(runner: &dyn GitRun, context: RecoveryContext<'_>, id: &str) -> Result<()> {
    let mut copies = load(runner, context).await?;
    if let Some(position) = copies.iter().position(|copy| copy.id == id) {
        let copy = copies.remove(position);
        forget_references(runner, context.cwd, &copy).await?;
        save(context, &copies).await?;
    }
    Ok(())
}

/// Removes what keeps the contents of a copy alive.
async fn forget_references(runner: &dyn GitRun, cwd: &Path, copy: &RepositoryRecoveryCopy) -> Result<()> {
    if let Some(commit_id) = &copy.commit_id {
        let reference = recovery_ref(&copy.id);
        if reference_exists(runner, cwd, &reference).await? {
            runner
                .run(
                    &git_args!["update-ref", "-d", reference, commit_id.as_str()],
                    options(cwd),
                )
                .await?;
        }
    }
    exact_files::forget(runner, cwd, &copy.id).await
}

/// Applies a saved copy, index included. `Ok(None)` means it is completely back and no longer
/// pending. Only a `checkout` reports an unfinished application as an outcome; its record and the
/// pending mark then stay.
async fn reapply(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    copy: &RepositoryRecoveryCopy,
    checkout: bool,
) -> Result<Option<CheckoutRecoveryOutcome>> {
    let Some(commit_id) = copy.commit_id.as_deref() else {
        return Err(Error::operation_failed(
            "No completed stash was found for this entry. Inspect Git stashes before dismissing it.",
        ));
    };
    match apply_recorded(runner, context, commit_id, checkout).await {
        Ok(true) => {}
        Ok(false) => return Ok(Some(CheckoutRecoveryOutcome::IndexNotRestored)),
        Err(error) => {
            if checkout && error.is_git_command() && read_stash_application(context.git_dir).await?.is_some() {
                let changes = working_changes(runner, context, false).await?;
                if changes.counts.conflicted > 0 {
                    return Ok(Some(CheckoutRecoveryOutcome::Conflicted));
                }
            }
            let output = match (error.git_command(), error.as_expected()) {
                (Some(command), _) => display_output(&command.stdout, &command.stderr),
                (None, Some(expected)) => return Err(Error::operation_failed(expected.message.clone())),
                (None, None) => String::new(),
            };
            return Err(Error::operation_failed(format!(
                "Saved changes need attention in Recovery. The recovery copy is retained. {}",
                truncate_utf16(&output, 240)
            )));
        }
    }
    write_exact_files(runner, context, copy, commit_id).await?;
    let copies = load(runner, context).await?;
    save(context, &with_pending(&copies, false, |item| item.id == copy.id)).await?;
    Ok(None)
}

/// The last step of an application that is complete otherwise.
async fn write_exact_files(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    copy: &RepositoryRecoveryCopy,
    commit_id: &str,
) -> Result<()> {
    let written = exact_files::write_back(runner, context.cwd, &copy.id, commit_id).await;
    written.map_err(|error| {
        let message = format!(
            "The saved changes are back, but not every file could be given its former line endings. The recovery copy \
             is retained. {}",
            error.cause().unwrap_or_default()
        );
        Error::operation_failed(message.trim_end())
    })
}

/// Records the application, runs it and, when it is complete, removes the record. `Ok(false)`:
/// the contents are applied without the saved index, and the record stays.
async fn apply_recorded(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    commit_id: &str,
    checkout: bool,
) -> Result<bool> {
    let origin = match (checkout, context.head) {
        (
            true,
            RepositoryHead {
                state: HeadState::Branch,
                name: Some(branch),
                commit: Some(commit),
            },
        ) if !branch.is_empty() && !commit.is_empty() => Some(StashCheckoutOrigin {
            branch: branch.clone(),
            commit: commit.clone(),
        }),
        _ => None,
    };
    begin_stash_application(runner, context.cwd, context.git_dir, commit_id, origin).await?;
    let applied = runner
        .run(&git_args!["stash", "apply", "--index", commit_id], options(context.cwd))
        .await;
    if let Err(error) = applied {
        // Git can reject the saved index patch before attempting a three-way content merge.
        // Retry without index restoration only for that refusal and an untouched tracked tree.
        let refused_index = error.git_command().is_some_and(|command| {
            const REFUSAL: &str = "conflicts in index";
            command.stdout_text().contains(REFUSAL) || command.stderr.contains(REFUSAL)
        });
        if !working_changes(runner, context, false).await?.accepts_stash() {
            return Err(error);
        }
        if !checkout || !refused_index {
            // Git refused before it changed a file, so there is nothing to finish or abort.
            forget_refused_stash_application(context.git_dir, context.cwd).await;
            return Err(error);
        }
        runner
            .run(&git_args!["stash", "apply", commit_id], options(context.cwd))
            .await?;
        return Ok(false);
    }
    finish_stash_application(context.git_dir).await?;
    Ok(true)
}

/// Performs one way out of the state the user reviewed.
///
/// `request.snapshot` must be the current state's (`STALE_SNAPSHOT` otherwise), and what the action
/// requires is checked before its first change. Two actions can still fail part of the way, with
/// everything retained: saved changes that conflict when they are applied leave the stash
/// application open, and a return to the original branch can stop after the checkout and be
/// repeated. A Git command that fails is returned as [`Error::Git`]; the caller shows its output.
///
/// A text says what the completed action left to be done: changes saved before the operation that
/// could not be applied again and are kept, branches that were not moved along, or files.
pub async fn recover(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    request: &RepositoryRecoveryRequest,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    use RepositoryCommitPendingOperation as Pending;
    use RepositoryRecoveryAction as Action;

    check_cancelled(Some(cancel))?;
    let state = read_recovery(runner, context).await?;
    if state.snapshot != request.snapshot {
        return Err(Error::stale_snapshot(
            "The recovery state changed. Review it again before continuing.",
        ));
    }
    match request.action {
        Action::DismissRebaseBackup => {
            let id = request.copy_id.as_deref().filter(|id| !id.is_empty());
            let (None, Some(id)) = (state.pending_operation, id) else {
                return Err(Error::operation_failed(
                    "Finish or abort the operation before dismissing a history backup.",
                ));
            };
            dismiss_rebase_backup(runner, context.cwd, context.git_dir, id).await?;
            return Ok(None);
        }
        Action::Continue | Action::Skip | Action::Abort | Action::AbortCheckout => {
            return leave_operation(runner, context, &state, request.action, cancel).await;
        }
        Action::Apply | Action::Finish | Action::Drop => {}
    }
    let Some(copy) = state
        .copies
        .iter()
        .find(|copy| request.copy_id.as_deref() == Some(copy.id.as_str()))
    else {
        return Err(Error::operation_failed("That saved recovery entry no longer exists."));
    };
    if request.action == Action::Finish
        && state.pending_operation == Some(Pending::Stash)
        && state.conflicted_count == 0
        && read_stash_application(context.git_dir)
            .await?
            .is_some_and(|application| copy.commit_id.as_ref() == Some(&application.source))
    {
        finish_stash_application(context.git_dir).await?;
        save(context, &with_pending(&state.copies, false, |item| item.id == copy.id)).await?;
        return Ok(None);
    }
    if state.pending_operation.is_some() {
        return Err(Error::operation_failed(
            "Finish or abort the Git operation before handling saved changes.",
        ));
    }
    match request.action {
        Action::Apply => {
            let changes = working_changes(runner, context, true).await?;
            if changes.counts.conflicted > 0 {
                return Err(Error::operation_failed(
                    "Resolve and stage conflicted files, then mark the saved changes resolved.",
                ));
            }
            if changes.has_changed_files() || !changes.accepts_stash() {
                return Err(Error::operation_failed(
                    "Commit or save current changes before applying a recovery copy.",
                ));
            }
            if let Some(commit_id) = &copy.commit_id {
                refuse_stash_over_edits(runner, context.cwd, commit_id).await?;
            }
            save(context, &with_pending(&state.copies, true, |item| item.id == copy.id)).await?;
            reapply(runner, context, copy, false).await?;
        }
        Action::Finish => {
            if working_changes(runner, context, true).await?.counts.conflicted > 0 {
                return Err(Error::operation_failed(
                    "Resolve and stage the remaining conflicted files first.",
                ));
            }
            save(context, &with_pending(&state.copies, false, |item| item.id == copy.id)).await?;
        }
        _ => {
            if copy.pending {
                return Err(Error::operation_failed(
                    "Handle the pending saved changes before dismissing their entry.",
                ));
            }
            // Dismissing the application entry never drops a potentially user-reordered Git stash.
            // The reference goes first: a dismissal that stops in between leaves an entry that is
            // still listed and can be dismissed again, never a reference that nothing lists.
            forget_references(runner, context.cwd, copy).await?;
            let remaining: Vec<_> = state.copies.iter().filter(|item| item.id != copy.id).cloned().collect();
            save(context, &remaining).await?;
        }
    }
    Ok(None)
}

/// Continues, skips or aborts the operation in progress. `state` has just been read and matches
/// what the user reviewed.
async fn leave_operation(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    state: &RepositoryRecoveryState,
    action: RepositoryRecoveryAction,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    use RepositoryCommitPendingOperation as Pending;
    use RepositoryRecoveryAction as Action;

    let Some(pending_operation) = state.pending_operation else {
        return Err(Error::operation_failed("No Git operation is waiting for recovery."));
    };
    if action == Action::AbortCheckout
        && (pending_operation != Pending::Stash || state.checkout_return_branch.is_none())
    {
        return Err(Error::operation_failed(
            "There is no interrupted checkout to return from.",
        ));
    }
    if action == Action::Skip
        && !matches!(
            pending_operation,
            Pending::Rebase | Pending::CherryPick | Pending::Revert
        )
    {
        return Err(Error::operation_failed(format!(
            "Git does not support skipping a {} from Recovery.",
            pending_operation.as_str()
        )));
    }
    if action == Action::Continue && state.conflicted_count > 0 {
        return Err(Error::operation_failed(
            "Resolve and stage all conflicted files before continuing.",
        ));
    }
    if action == Action::Continue && state.rebase_edit == RebaseEditState::NeedsAmend {
        return Err(Error::operation_failed(
            "Amend the paused interactive-rebase commit in Local Changes before continuing.",
        ));
    }
    if pending_operation == Pending::Rebase && action != Action::Abort {
        check_dependent_branches(runner, context).await?;
    }
    if pending_operation == Pending::Stash {
        let application = read_stash_application(context.git_dir).await?;
        match action {
            Action::AbortCheckout => return_from_stash_checkout(runner, context.cwd, context.git_dir).await?,
            Action::Abort => abort_stash_application(runner, context.cwd, context.git_dir, false).await?,
            _ => finish_stash_application(context.git_dir).await?,
        }
        // Do not reapply the recovery copy which was just resolved or aborted.
        let source = application.map(|application| application.source);
        if action == Action::AbortCheckout {
            let returned = state.copies.iter().find(|copy| copy.commit_id == source);
            if let (Some(copy), Some(commit_id)) = (returned, &source) {
                write_exact_files(runner, context, copy, commit_id).await?;
            }
        }
        let copies = with_pending(&state.copies, false, |copy| {
            source.is_some() && copy.commit_id == source
        });
        save(context, &copies).await?;
        return Ok(None);
    }
    // Git's single --no-commit conflict can retain a todo without CHERRY_PICK_HEAD. Replaying
    // --continue would try the same change again over the user's staged resolution.
    let no_commit_resolved =
        action == Action::Continue && read_single_no_commit_operation(context.git_dir).await == Some(pending_operation);
    let args = if no_commit_resolved {
        git_args![pending_operation.as_str(), "--quit"]
    } else if pending_operation == Pending::Squash {
        if action == Action::Abort {
            git_args!["reset", "--no-recurse-submodules", "--merge", "HEAD"]
        } else {
            git_args!["commit", "--no-edit"]
        }
    } else {
        git_args![pending_operation.as_str(), format!("--{}", action.as_str())]
    };
    let kept = match pending_operation {
        // Leaving a rebase resets hard, which also replaces edits the user was never shown, and so
        // does a merge of several branches that Git cannot do again.
        Pending::Rebase => keep_hidden_edits(runner, context.cwd, context.git_dir, Threat::Reset).await?,
        _ if action == Action::Continue => KeptEdits::default(),
        // Leaving the others resets every conflicted file, also one that Git had left alone with an
        // edit from before because the other side only deleted it.
        _ => {
            let stopped = stopped_at(context.git_dir, pending_operation).await;
            keep_edits_from_before(runner, context.cwd, context.git_dir, stopped).await?
        }
    };
    let replayed = match (pending_operation, action) {
        (Pending::Rebase, Action::Abort) => replayed_commits(context).await,
        _ => Vec::new(),
    };
    // These commands reuse the message Git prepared. An editor would wait for input nobody can give.
    let result = runner
        .run(
            &args,
            options(context.cwd)
                .cancel(Some(cancel.clone()))
                .env("GIT_EDITOR", ":")
                .env("GIT_SEQUENCE_EDITOR", ":"),
        )
        .await;
    let put_back = kept.put_back(runner).await;
    let mut notes = Vec::new();
    if let Err(error) = put_back.explain(result) {
        if pending_operation != Pending::Rebase || action == Action::Abort || !error.is_git_command() {
            return Err(error);
        }
        match finish_without_dependent_branches(runner, context.cwd, context.git_dir).await {
            Some(note) => notes.push(note),
            None => return Err(error),
        }
    }
    let settled = async {
        if pending_operation == Pending::Squash && action == Action::Abort {
            remove_if_present(&context.git_dir.join("SQUASH_MSG")).await?;
        }
        if detect_pending_operation(context.git_dir).await?.is_none() {
            notes.extend(written_by_rebase(runner, context, &replayed).await);
            let pending = state.copies.iter().find(|copy| copy.pending);
            if let Some(pending) = pending.filter(|_| !no_commit_resolved) {
                // The operation is over, whatever becomes of the saved changes.
                match reapply(runner, context, pending, false).await {
                    Ok(_) => {}
                    Err(error) => match error.as_expected() {
                        Some(refusal) => {
                            notes.push(format!("The saved changes were not applied again. {}", refusal.message));
                        }
                        None => return Err(error),
                    },
                }
            }
            cleanup_interactive_rebase_artifacts(context.git_dir).await?;
        }
        Ok((!notes.is_empty()).then(|| notes.join(" ")))
    }
    .await;
    // The operation is left either way; nothing else would tell where the edits are.
    match put_back.left {
        Some(left) => Err(Error::operation_failed(left)),
        None => settled,
    }
}

/// The commits whose files a rebase wrote last: the one it goes on from, and the one it applied when
/// it stopped.
async fn replayed_commits(context: RecoveryContext<'_>) -> Vec<String> {
    let mut commits = Vec::from_iter(context.head.commit.clone());
    for name in ["rebase-merge/onto", "rebase-apply/onto"] {
        commits.extend(read_git_dir_text(context.git_dir, name).await);
    }
    let done = read_git_dir_text(context.git_dir, "rebase-merge/done").await;
    let step = done.iter().flat_map(|done| done.lines()).rfind(|line| !line.is_empty());
    commits.extend(step.and_then(|step| step.split(' ').nth(1)).map(str::to_owned));
    commits.retain(|commit| is_object_id(commit));
    commits
}

/// What to say about new files that an aborted rebase leaves. When Git is stopped while it writes
/// files, they are not in its index yet, so the abort does not know them. They are only named,
/// because a file of the same name may be the user's.
async fn written_by_rebase(runner: &dyn GitRun, context: RecoveryContext<'_>, commits: &[String]) -> Option<String> {
    let untracked = git_args!["ls-files", "--others", "--exclude-standard", "-z"];
    if commits.is_empty() {
        return None;
    }
    let paths = |text: String| {
        text.split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut files = paths(runner.run(&untracked, options(context.cwd)).await.ok()?.text());
    if files.is_empty() {
        return None;
    }
    let mut written = HashSet::new();
    for commit in commits {
        let listing = git_args!["ls-tree", "-r", "--name-only", "-z", commit.as_str()];
        let listed = runner.run(&listing, options(context.cwd)).await;
        written.extend(listed.map(|result| paths(result.text())).unwrap_or_default());
    }
    files.retain(|path| written.contains(path));
    (!files.is_empty()).then(|| {
        format!(
            "Git may have written {} before the rebase stopped, and the abort does not remove new files. Delete them if \
             you do not need them.",
            shown_paths(&files)
        )
    })
}

/// When Git stopped a merge, pick or revert: it writes this file once, as its last step. `None` when
/// there is no such file, between two picks of a series for example.
async fn stopped_at(git_dir: &Path, operation: RepositoryCommitPendingOperation) -> Option<SystemTime> {
    use RepositoryCommitPendingOperation as Pending;
    let state = match operation {
        Pending::Merge => "MERGE_HEAD",
        Pending::Squash => "SQUASH_MSG",
        Pending::CherryPick => "CHERRY_PICK_HEAD",
        Pending::Revert => "REVERT_HEAD",
        Pending::Rebase | Pending::Stash => return None,
    };
    tokio::fs::symlink_metadata(git_dir.join(state))
        .await
        .and_then(|details| details.modified())
        .ok()
}

/// Refuses to go on with a rebase that would move a dependent branch (`--update-refs`) which has
/// changed, was removed, or is in use in another worktree since the rebase recorded it.
async fn check_dependent_branches(runner: &dyn GitRun, context: RecoveryContext<'_>) -> Result<()> {
    let path = context.git_dir.join("rebase-merge/update-refs");
    let details = match tokio::fs::symlink_metadata(&path).await {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !details.is_file() || details.len() > ANCHOR_SIZE_LIMIT {
        return Err(Error::operation_failed(
            "The dependent branch state could not be read safely.",
        ));
    }
    let text = String::from_utf8_lossy(&tokio::fs::read(&path).await?).into_owned();
    // Three lines per branch: its name, the commit it pointed at, and the commit it will point at.
    let lines: Vec<&str> = text.trim().split('\n').collect();
    let mut references: Vec<(&str, &str)> = Vec::new();
    for entry in lines.chunks(3) {
        let (reference, before) = (entry[0], entry.get(1).copied().unwrap_or_default());
        if !reference.starts_with("refs/heads/") || before.is_empty() {
            continue;
        }
        match references.iter_mut().find(|(name, _)| *name == reference) {
            Some(known) => known.1 = before,
            None => references.push((reference, before)),
        }
    }
    if references.is_empty() {
        return Ok(());
    }
    let mut args = git_args![
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00%(if)%(worktreepath)%(then)checked-out%(end)",
    ];
    args.extend(references.iter().map(|(name, _)| (*name).to_owned()));
    let current = runner.run(&args, options(context.cwd)).await?.text();
    let mut found = HashSet::new();
    for line in current.trim().split('\n') {
        let mut fields = line.split('\0');
        let name = fields.next().unwrap_or_default();
        let commit = fields.next();
        let checked_out = fields.next().is_some_and(|value| !value.is_empty());
        let Some((_, before)) = references.iter().find(|(reference, _)| *reference == name) else {
            continue;
        };
        found.insert(name);
        if checked_out || commit != Some(*before) {
            return Err(Error::stale_snapshot(format!(
                "Dependent branch '{}' changed or was checked out in another worktree. Restore its reviewed state or abort this rebase.",
                name.strip_prefix("refs/heads/").unwrap_or(name)
            )));
        }
    }
    if found.len() != references.len() {
        return Err(Error::stale_snapshot(
            "A dependent branch was removed. Restore it or abort this rebase.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
