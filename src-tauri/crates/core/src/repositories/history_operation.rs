//! Cherry-pick, revert and reset, started from one commit in the history.
//!
//! Each operation is reviewed before it runs. [`read_history_operation_preview`] only reads, and
//! returns a token over the branch, the references, the local changes and the selected commit;
//! [`run_history_operation`] reads the same state again and changes nothing unless the token still
//! matches. Before a hard reset discards tracked changes they are saved as a Recovery copy, and a
//! reset whose copy cannot be saved does not run.
//!
//! A pick or revert that stops on conflicts leaves Git's own operation in progress for Recovery. How
//! an operation ended is read from the repository, not from Git's words: hooks can print anything.
//! When Git stops at a point where it left changes but no operation to abort, they are rolled back.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dto::{FailureReason, HeadState, RepositoryHead};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, int_between, is_object_id, is_repository_id, is_snapshot, Validate, Validation};
use crate::operations::{OperationHandle, OperationOutcome};
use crate::text::{contract_len, truncate_utf16, utf16_len};

use super::files_in_the_way::{refuse_overwriting_ignored, Incoming};
use super::integration_preview::{
    preview_integration, IntegrationKind, IntegrationPreviewInput, RepositoryIntegrationPreview,
};
use super::interactive_rebase::{conflicts_were_reused, REUSED_RESOLUTIONS};
use super::network::display_output;
use super::pending_operation::{detect_pending_operation, RepositoryCommitPendingOperation};
use super::recovery::{
    preview_local_changes, read_recovery, save_discard_recovery, with_local_changes, ChangesKeptInRecovery,
    LocalChangesInput, RecoveryContext, RepositoryLocalChangesPolicy, RepositoryLocalChangesPreview,
};
use super::reference::{read_reference_context, ReferenceContextInput, ReferencePurpose, RepositoryReferenceContext};
use super::staging::shown_path;
use super::working_tree::{read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChanges};

mod hidden_edits;

pub(super) use hidden_edits::{
    abandoned_edits, keep_edits_from_before, keep_hidden_edits, native, read_hidden_edits, shown_hidden_edits,
    HiddenEdit, KeptEdits, Threat, HIDDEN_LISTING_LIMIT,
};

const HISTORY_OPERATION_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const HISTORY_OPERATION_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// A rollback runs after a cancellation or timeout and cannot be cancelled itself.
const ROLL_BACK_TIMEOUT_MS: u64 = 60_000;
const HISTORY_READ_TIMEOUT_MS: u64 = 15_000;
const HISTORY_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// The longest message of an operation record.
const MESSAGE_LIMIT: usize = 512;
const PARENT_LIMIT: usize = 128;
const PATH_COUNT_LIMIT: usize = 10_000;

const FINISH_CONFLICTS: &str = "Resolve and stage the existing conflicted files first.";
const NEEDS_BRANCH: &str = "Check out a branch with a commit before changing its history.";
const PICKS_ITSELF: &str = "The current commit cannot be cherry-picked onto itself.";

/// `repositoryHistoryOperationKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryHistoryOperationKind {
    CherryPick,
    Revert,
    Reset,
}

impl RepositoryHistoryOperationKind {
    /// The contract's spelling, which is also the Git command.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Reset => "reset",
        }
    }
}

/// `repositoryHistoryResetModeSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryHistoryResetMode {
    /// Moves the branch only.
    Soft,
    /// Moves the branch and resets the index.
    Mixed,
    /// Moves the branch and resets the index and the tracked files.
    Hard,
}

impl RepositoryHistoryResetMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Mixed => "mixed",
            Self::Hard => "hard",
        }
    }
}

/// `repositoryHistoryOperationPreviewRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryHistoryOperationPreviewRequest {
    CherryPick {
        id: String,
        commit_id: String,
        /// The parent of a merge the change is taken from, counted from 1.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        mainline_parent: Option<u32>,
    },
    Revert {
        id: String,
        commit_id: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        mainline_parent: Option<u32>,
    },
    Reset {
        id: String,
        target_commit_id: String,
        mode: RepositoryHistoryResetMode,
    },
}

impl RepositoryHistoryOperationPreviewRequest {
    /// The repository ID.
    pub fn id(&self) -> &str {
        match self {
            Self::CherryPick { id, .. } | Self::Revert { id, .. } | Self::Reset { id, .. } => id,
        }
    }

    pub fn kind(&self) -> RepositoryHistoryOperationKind {
        match self {
            Self::CherryPick { .. } => RepositoryHistoryOperationKind::CherryPick,
            Self::Revert { .. } => RepositoryHistoryOperationKind::Revert,
            Self::Reset { .. } => RepositoryHistoryOperationKind::Reset,
        }
    }

    /// The selected commit.
    pub fn target(&self) -> &str {
        match self {
            Self::CherryPick { commit_id, .. } | Self::Revert { commit_id, .. } => commit_id,
            Self::Reset { target_commit_id, .. } => target_commit_id,
        }
    }

    pub fn mode(&self) -> Option<RepositoryHistoryResetMode> {
        match self {
            Self::Reset { mode, .. } => Some(*mode),
            _ => None,
        }
    }
}

fn valid_mainline(parent: Option<u32>) -> Validation {
    match parent {
        Some(parent) => int_between(i64::from(parent), 1, PARENT_LIMIT as i64, "mainline parent"),
        None => Ok(()),
    }
}

impl Validate for RepositoryHistoryOperationPreviewRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(self.id()), "repository id")?;
        check(is_object_id(self.target()), "target commit")?;
        match self {
            Self::CherryPick { mainline_parent, .. } | Self::Revert { mainline_parent, .. } => {
                valid_mainline(*mainline_parent)
            }
            Self::Reset { .. } => Ok(()),
        }
    }
}

/// `repositoryHistoryOperationChangesSchema`: the local changes the operation would meet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryOperationChanges {
    /// The token an action sends back as `changesSnapshot`.
    pub snapshot: String,
    pub paths: Vec<String>,
    pub untracked_paths: Vec<String>,
    /// Untracked nested repositories and changed submodules. Git leaves their folders as they are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
    pub conflicted_count: u32,
}

/// `repositoryHistoryOperationPreviewSchema`: a fresh, read-only plan for one selected commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryOperationPreview {
    /// Whether a pick or revert would conflict. Absent for a reset, on an unborn branch and while
    /// another operation is in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<RepositoryIntegrationPreview>,
    pub repository_id: String,
    pub kind: RepositoryHistoryOperationKind,
    pub current_head: RepositoryHead,
    pub current_branch: Option<String>,
    pub target_commit_id: String,
    pub target_subject: String,
    pub target_parents: Vec<String>,
    pub mode: Option<RepositoryHistoryResetMode>,
    pub working_changes: RepositoryHistoryOperationChanges,
    /// The token an action sends back as `snapshot`.
    pub snapshot: String,
    pub can_start: bool,
    pub message: String,
}

/// `repositoryHistoryOperationActionSchema`: the reviewed operation to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryHistoryOperationAction {
    CherryPick {
        commit_id: String,
        snapshot: String,
        /// `false` leaves the result staged for the user to commit.
        commit_changes: bool,
        /// Record the source commit in the message (`-x`).
        append_origin: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        mainline_parent: Option<u32>,
        /// Save the local changes first and apply them again afterwards.
        autostash: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Revert {
        commit_id: String,
        snapshot: String,
        commit_changes: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        mainline_parent: Option<u32>,
        autostash: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Reset {
        target_commit_id: String,
        mode: RepositoryHistoryResetMode,
        snapshot: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
        /// Hard reset is destructive to tracked local files and must be confirmed explicitly.
        confirm_discard: bool,
    },
}

impl RepositoryHistoryOperationAction {
    pub fn kind(&self) -> RepositoryHistoryOperationKind {
        match self {
            Self::CherryPick { .. } => RepositoryHistoryOperationKind::CherryPick,
            Self::Revert { .. } => RepositoryHistoryOperationKind::Revert,
            Self::Reset { .. } => RepositoryHistoryOperationKind::Reset,
        }
    }

    /// The selected commit.
    pub fn target(&self) -> &str {
        match self {
            Self::CherryPick { commit_id, .. } | Self::Revert { commit_id, .. } => commit_id,
            Self::Reset { target_commit_id, .. } => target_commit_id,
        }
    }

    pub fn mode(&self) -> Option<RepositoryHistoryResetMode> {
        match self {
            Self::Reset { mode, .. } => Some(*mode),
            _ => None,
        }
    }

    /// The token of the reviewed preview.
    pub fn snapshot(&self) -> &str {
        match self {
            Self::CherryPick { snapshot, .. } | Self::Revert { snapshot, .. } | Self::Reset { snapshot, .. } => {
                snapshot
            }
        }
    }

    /// The token of the reviewed local changes.
    pub fn changes_snapshot(&self) -> Option<&str> {
        match self {
            Self::CherryPick { changes_snapshot, .. }
            | Self::Revert { changes_snapshot, .. }
            | Self::Reset { changes_snapshot, .. } => changes_snapshot.as_deref(),
        }
    }
}

impl Validate for RepositoryHistoryOperationAction {
    fn validate(&self) -> Validation {
        check(is_object_id(self.target()), "target commit")?;
        check(is_snapshot(self.snapshot()), "operation snapshot")?;
        check(self.changes_snapshot().is_none_or(is_snapshot), "changes snapshot")?;
        match self {
            Self::CherryPick {
                mainline_parent,
                autostash,
                changes_snapshot,
                ..
            }
            | Self::Revert {
                mainline_parent,
                autostash,
                changes_snapshot,
                ..
            } => {
                valid_mainline(*mainline_parent)?;
                check(
                    !autostash || changes_snapshot.is_some(),
                    "Stashing local changes requires a working-tree snapshot.",
                )
            }
            Self::Reset { .. } => Ok(()),
        }
    }
}

/// The payload of `repository:start-history-operation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryHistoryOperationRequest {
    pub id: String,
    pub action: RepositoryHistoryOperationAction,
}

impl Validate for RepositoryHistoryOperationRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()
    }
}

/// The worktree to work in and its `HEAD` as just read.
pub type HistoryOperationContext = ReferenceContextInput;

/// One accepted operation. Cancelling `handle` stops Git.
#[derive(Clone)]
pub struct HistoryOperationInput {
    pub context: HistoryOperationContext,
    pub action: RepositoryHistoryOperationAction,
    pub handle: OperationHandle,
}

/// The operation is refused, and nothing was changed. The facade reports the message as
/// `OPERATION_FAILED`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HistoryOperationRequestError {
    pub message: String,
}

impl HistoryOperationRequestError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<HistoryOperationRequestError> for Error {
    fn from(error: HistoryOperationRequestError) -> Self {
        Error::other(error)
    }
}

/// What the user reviewed is no longer the state of the repository, and nothing was changed. The
/// facade reports it as `STALE_SNAPSHOT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The repository changed after the history operation was reviewed. Refresh and try again.")]
pub struct StaleHistoryOperationError;

impl From<StaleHistoryOperationError> for Error {
    fn from(error: StaleHistoryOperationError) -> Self {
        Error::other(error)
    }
}

fn refused<T>(message: impl Into<String>) -> Result<T> {
    Err(HistoryOperationRequestError::new(message).into())
}

struct TargetCommit {
    id: String,
    parents: Vec<String>,
    subject: String,
}

impl TargetCommit {
    /// The first seven digits of the ID.
    fn short_id(&self) -> &str {
        &self.id[..7]
    }

    /// How messages name the commit.
    fn label(&self) -> &str {
        if self.subject.is_empty() {
            self.short_id()
        } else {
            &self.subject
        }
    }
}

struct ReviewedState {
    reference: RepositoryReferenceContext,
    changes: RepositoryLocalChangesPreview,
    target: TargetCommit,
    snapshot: String,
}

/// Reads a safe target and a compare-and-swap token without changing repository state.
///
/// An operation that cannot start is still a preview, with `can_start` false and the reason in
/// `message`. Fails with [`HistoryOperationRequestError`] when the commit does not exist.
pub async fn read_history_operation_preview(
    runner: &dyn GitRun,
    request: &RepositoryHistoryOperationPreviewRequest,
    context: &HistoryOperationContext,
) -> Result<RepositoryHistoryOperationPreview> {
    let kind = request.kind();
    let mode = request.mode();
    let cwd = context.cwd.as_path();
    let ReviewedState {
        reference,
        changes,
        target,
        snapshot,
    } = read_reviewed_state(runner, context, kind, request.target(), mode).await?;
    let mut message = preview_message(kind, &reference, &changes, &target, &context.head);
    let mut obstructed = false;
    if mode == Some(RepositoryHistoryResetMode::Hard) {
        let obstacles = hard_reset_obstacles(runner, cwd, &target.id).await?;
        if !obstacles.is_empty() {
            let named = obstacles[..obstacles.len().min(3)].join(", ");
            obstructed = true;
            message = truncate_utf16(
                &format!("Hard reset would overwrite untracked or ignored files: {named}. Move or save them first."),
                512,
            )
            .to_owned();
        } else if let Some(refusal) = hidden_edits_refusal(runner, cwd, &target.id).await {
            obstructed = true;
            message = refusal;
        }
    }
    let simulated = match request {
        RepositoryHistoryOperationPreviewRequest::CherryPick { mainline_parent, .. } => {
            Some((IntegrationKind::CherryPick, *mainline_parent))
        }
        RepositoryHistoryOperationPreviewRequest::Revert { mainline_parent, .. } => {
            Some((IntegrationKind::Revert, *mainline_parent))
        }
        RepositoryHistoryOperationPreviewRequest::Reset { .. } => None,
    };
    let integration = match (simulated, reference.head.commit.as_deref()) {
        (Some((kind, mainline)), Some(head)) if reference.pending_operation.is_none() => {
            let parent = (mainline.unwrap_or(1) as usize)
                .checked_sub(1)
                .and_then(|index| target.parents.get(index));
            let input = IntegrationPreviewInput {
                kind,
                head,
                target: &target.id,
                parent: parent.map(String::as_str),
            };
            Some(preview_integration(runner, cwd, input).await)
        }
        _ => None,
    };

    let can_start = can_start(kind, &reference, &target, &context.head) && !obstructed;
    conforming(RepositoryHistoryOperationPreview {
        integration,
        repository_id: request.id().to_owned(),
        kind,
        current_branch: if reference.head.state == HeadState::Branch {
            reference.head.name.clone()
        } else {
            None
        },
        current_head: reference.head,
        target_commit_id: target.id,
        target_subject: target.subject,
        target_parents: target.parents,
        mode,
        working_changes: RepositoryHistoryOperationChanges {
            snapshot: changes.snapshot,
            paths: changes.paths,
            untracked_paths: changes.untracked_paths,
            left_out: changes.left_out,
            pending_operation: changes.pending_operation,
            conflicted_count: reference.conflicted_count,
        },
        snapshot,
        can_start,
        message,
    })
}

/// Refuses a preview the renderer's schema would refuse.
fn conforming(preview: RepositoryHistoryOperationPreview) -> Result<RepositoryHistoryOperationPreview> {
    let changes = &preview.working_changes;
    let listed =
        |paths: &[String]| paths.len() <= PATH_COUNT_LIMIT && paths.iter().all(|path| contract_len(path) <= 32_768);
    let acceptable = is_repository_id(&preview.repository_id)
        && preview.current_head.commit.as_deref().is_none_or(is_object_id)
        && preview
            .current_branch
            .as_deref()
            .is_none_or(|name| contract_len(name) <= 4_096)
        && contract_len(&preview.target_subject) <= 16_384
        && preview.target_parents.len() <= PARENT_LIMIT
        && listed(&changes.paths)
        && listed(&changes.untracked_paths)
        && listed(&changes.left_out)
        && changes.conflicted_count <= 100_000
        && (1..=512).contains(&contract_len(&preview.message));
    if acceptable {
        Ok(preview)
    } else {
        Err(Error::internal(
            "A history operation preview is outside the IPC contract.",
        ))
    }
}

/// Executes one reviewed cherry-pick, revert, or reset inside the repository mutation queue.
///
/// Everything is read and checked again before the first change. `Err` with
/// [`StaleHistoryOperationError`] or [`HistoryOperationRequestError`] means nothing was changed.
/// An outcome that Git or the user's local changes decided is `Ok` with a failure reason; after
/// [`FailureReason::Conflict`] Git's operation is still in progress. Errors of saving the local
/// changes (see [`with_local_changes`]) or the Recovery copy are returned unchanged. Once Git has
/// run, a failure to reapply the saved changes does not replace its outcome: a completed operation
/// stays succeeded, and the message adds that the changes are kept in Recovery.
pub async fn run_history_operation(runner: &dyn GitRun, input: &HistoryOperationInput) -> Result<OperationOutcome> {
    let HistoryOperationInput {
        context,
        action,
        handle,
    } = input;
    let reviewed = read_reviewed_state(runner, context, action.kind(), action.target(), action.mode()).await?;
    if reviewed.snapshot != action.snapshot() {
        return Err(StaleHistoryOperationError.into());
    }
    ensure_runnable(action.kind(), &reviewed.reference, &reviewed.target, &context.head)?;

    let pick = match action {
        RepositoryHistoryOperationAction::Reset {
            mode,
            confirm_discard,
            changes_snapshot,
            ..
        } => {
            let reset = Reset {
                mode: *mode,
                confirm_discard: *confirm_discard,
                changes_snapshot: changes_snapshot.as_deref(),
            };
            return run_reset(runner, context, handle, reset, &reviewed).await;
        }
        RepositoryHistoryOperationAction::CherryPick {
            commit_changes,
            append_origin,
            mainline_parent,
            autostash,
            changes_snapshot,
            ..
        } => Pick {
            command: PickCommand::CherryPick,
            commit_changes: *commit_changes,
            append_origin: *append_origin,
            mainline_parent: *mainline_parent,
            autostash: *autostash,
            changes_snapshot: changes_snapshot.as_deref(),
        },
        RepositoryHistoryOperationAction::Revert {
            commit_changes,
            mainline_parent,
            autostash,
            changes_snapshot,
            ..
        } => Pick {
            command: PickCommand::Revert,
            commit_changes: *commit_changes,
            append_origin: false,
            mainline_parent: *mainline_parent,
            autostash: *autostash,
            changes_snapshot: changes_snapshot.as_deref(),
        },
    };

    let target = &reviewed.target;
    match pick.mainline_parent {
        Some(_) if target.parents.len() < 2 => {
            return refused("Mainline parent selection is only valid for a merge commit.");
        }
        Some(parent) if parent as usize > target.parents.len() => {
            return refused("Choose an existing parent of the selected merge commit.");
        }
        None if target.parents.len() > 1 => {
            return refused("The selected commit is a merge. Choose which parent is the mainline before continuing.");
        }
        _ => {}
    }

    let has_changes = !reviewed.changes.paths.is_empty() || !reviewed.changes.untracked_paths.is_empty();
    if has_changes && !pick.autostash {
        return Ok(OperationOutcome::failed(
            "Local changes would be overwritten. Choose Stash and reapply, or commit them first.",
            "",
        )
        .reason(FailureReason::LocalChanges));
    }
    if pick.autostash && pick.changes_snapshot != Some(reviewed.changes.snapshot.as_str()) {
        return Err(StaleHistoryOperationError.into());
    }
    let parent = pick.mainline_parent.unwrap_or(1) as usize - 1;
    let (parent, commit) = (target.parents.get(parent).map(String::as_str), Some(target.id.as_str()));
    let (from, to) = match pick.command {
        PickCommand::CherryPick => (parent, commit),
        PickCommand::Revert => (commit, parent),
    };
    let what = format!("the {}", pick.command.git_name());
    if let Some(refusal) =
        refuse_overwriting_ignored(runner, &context.cwd, Incoming::Change { from, to }, &what).await?
    {
        return Ok(OperationOutcome::failed(refusal, "").reason(FailureReason::LocalChanges));
    }

    let title = format!("{} '{}'", pick.command.name(), target.label());
    let local_changes = LocalChangesInput {
        policy: if pick.autostash {
            RepositoryLocalChangesPolicy::Stash
        } else {
            RepositoryLocalChangesPolicy::Keep
        },
        expected: pick.changes_snapshot,
        title: &title,
        cancel: Some(&handle.cancel),
    };
    // A conflict is an outcome, not an error: Git's operation stays in progress, and that is what
    // keeps the saved changes pending until Recovery has continued or aborted it.
    let mut ended = None;
    let slot = &mut ended;
    let result = with_local_changes(
        runner,
        recovery_context(context),
        local_changes,
        || async {
            let outcome = run_cherry_or_revert(runner, context, handle, &pick, target).await?;
            *slot = Some(outcome.clone());
            Ok(outcome)
        },
        None,
    )
    .await;
    match (result, ended) {
        (Err(error), Some(outcome)) => Ok(kept_in_recovery(outcome, &error)),
        (Ok(outcome), _) if has_changes && !(outcome.succeeded && pick.commit_changes) => {
            Ok(with_saved_changes_note(runner, context, outcome).await)
        }
        (Err(error), None) => Err(ChangesKeptInRecovery::explain(
            error,
            &format!("The {}", pick.command.pending().as_str()),
        )),
        (result, _) => result,
    }
}

/// Tells the user where their own changes are while a no-commit result waits to be committed, or an
/// operation to be continued. They are not mixed into it, so they are missing from the working tree.
async fn with_saved_changes_note(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    mut outcome: OperationOutcome,
) -> OperationOutcome {
    let Ok(recovery) = read_recovery(runner, recovery_context(context)).await else {
        return outcome;
    };
    if recovery.copies.iter().any(|copy| copy.pending) {
        // Git keeps a no-commit revert in progress, and Recovery reapplies the changes when it
        // ends it. It keeps nothing of a no-commit cherry-pick.
        let note = match recovery.pending_operation {
            Some(pending) => format!(
                " Your saved changes are kept in Recovery and will be reapplied when the {} is continued or aborted there.",
                pending.as_str()
            ),
            None => " Your saved changes are kept in Recovery. Apply them there after the commit.".to_owned(),
        };
        outcome.message = with_note(&outcome.message, &note);
    }
    outcome
}

/// The outcome of an operation after which the saved local changes were not applied again.
fn kept_in_recovery(mut outcome: OperationOutcome, error: &Error) -> OperationOutcome {
    outcome.message = with_note(
        &outcome.message,
        " The saved changes could not be reapplied and are kept in Recovery.",
    );
    if let Some(expected) = error.as_expected() {
        if !outcome.output.is_empty() {
            outcome.output.push('\n');
        }
        outcome.output.push_str(&expected.message);
    }
    outcome
}

/// Appends a note that must survive the limit of an operation's message, whatever the length of
/// the commit subject before it.
fn with_note(message: &str, note: &str) -> String {
    let room = MESSAGE_LIMIT.saturating_sub(utf16_len(note));
    if utf16_len(message) <= room {
        format!("{message}{note}")
    } else {
        format!("{}…{note}", truncate_utf16(message, room.saturating_sub(1)))
    }
}

async fn read_reviewed_state(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    kind: RepositoryHistoryOperationKind,
    target_id: &str,
    mode: Option<RepositoryHistoryResetMode>,
) -> Result<ReviewedState> {
    let reference = read_reference_context(runner, context, ReferencePurpose::Display).await?;
    let changes = preview_local_changes(runner, recovery_context(context)).await?;
    let target = read_target_commit(runner, &context.cwd, target_id).await?;
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&(
        &reference.snapshot,
        &changes.snapshot,
        kind,
        &target.id,
        mode,
    ))?));
    Ok(ReviewedState {
        reference,
        changes,
        target,
        snapshot,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickCommand {
    CherryPick,
    Revert,
}

impl PickCommand {
    fn git_name(self) -> &'static str {
        match self {
            PickCommand::CherryPick => "cherry-pick",
            PickCommand::Revert => "revert",
        }
    }

    fn name(self) -> &'static str {
        match self {
            PickCommand::CherryPick => "Cherry-pick",
            PickCommand::Revert => "Revert",
        }
    }

    fn pending(self) -> RepositoryCommitPendingOperation {
        match self {
            PickCommand::CherryPick => RepositoryCommitPendingOperation::CherryPick,
            PickCommand::Revert => RepositoryCommitPendingOperation::Revert,
        }
    }
}

/// The options a cherry-pick and a revert have in common.
struct Pick<'a> {
    command: PickCommand,
    commit_changes: bool,
    append_origin: bool,
    mainline_parent: Option<u32>,
    autostash: bool,
    changes_snapshot: Option<&'a str>,
}

async fn run_cherry_or_revert(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    handle: &OperationHandle,
    pick: &Pick<'_>,
    target: &TargetCommit,
) -> Result<OperationOutcome> {
    if pick.command == PickCommand::CherryPick && Some(target.id.as_str()) == context.head.commit.as_deref() {
        return Ok(OperationOutcome::failed(PICKS_ITSELF, "").reason(FailureReason::Other));
    }

    let mut args = git_args![
        pick.command.git_name(),
        if pick.commit_changes {
            "--no-edit"
        } else {
            "--no-commit"
        }
    ];
    if pick.append_origin {
        args.push("-x".to_owned());
    }
    if let Some(parent) = pick.mainline_parent {
        args.push("-m".to_owned());
        args.push(parent.to_string());
    }
    // Revision-set form keeps Git's sequencer/opts for interrupted --no-commit operations.
    args.push(if pick.commit_changes {
        target.id.clone()
    } else {
        format!("{}^!", target.id)
    });
    handle.set_command(&display_command(&args));

    let options = operation_options(context, handle)
        .env("GIT_EDITOR", ":")
        .env("GIT_SEQUENCE_EDITOR", ":");
    let name = pick.command.name();
    let kept = keep_hidden_edits(runner, &context.cwd, &context.git_dir, Threat::Merge).await?;
    let outcome = match runner.run(&args, options).await {
        Ok(result) => {
            let ending = Ending::read(runner, context).await.ok();
            let message = if ending.as_ref().is_some_and(|ending| !ending.moved && ending.is_clean()) {
                // An empty no-commit revert leaves REVERT_HEAD behind, with nothing to commit.
                quit_operation(runner, context, pick.command, ending.as_ref()).await;
                nothing_changed(pick.command, target, context)
            } else if pick.commit_changes {
                format!("{name}ed '{}'.", target.label())
            } else {
                format!("{name} changes are staged. Review them in Local Changes, then commit.")
            };
            Ok(OperationOutcome::succeeded(
                message,
                display_output(&result.stdout, &result.stderr),
            ))
        }
        Err(error) => pick_failure(runner, context, pick, target, error).await,
    };
    let put_back = kept.put_back(runner).await;
    match outcome {
        Ok(mut outcome) => {
            put_back.report(&mut outcome);
            Ok(outcome)
        }
        Err(error) => Err(put_back.left.map_or(error, Error::operation_failed)),
    }
}

/// The repository after Git ended. The tracked files had no changes when the operation started, so
/// every change found now is the operation's.
struct Ending {
    /// `HEAD` is another commit than before.
    moved: bool,
    pending: Option<RepositoryCommitPendingOperation>,
    changes: RepositoryWorkingChanges,
}

impl Ending {
    /// Reads without the operation's cancellation, which may be why Git ended.
    async fn read(runner: &dyn GitRun, context: &HistoryOperationContext) -> Result<Self> {
        let head = read_head(runner, &context.cwd).await?;
        let pending = detect_pending_operation(&context.git_dir).await?;
        let input = ReadWorkingChangesInput::new(context.repository_id.as_str(), &context.cwd).untracked(true);
        Ok(Self {
            moved: Some(head.as_str()) != context.head.commit.as_deref(),
            pending,
            changes: read_working_changes(runner, input).await?,
        })
    }

    fn is_clean(&self) -> bool {
        !self.changes.has_changed_files() && self.changes.staged.is_empty()
    }
}

async fn read_head(runner: &dyn GitRun, cwd: &Path) -> Result<String> {
    let result = runner
        .run(
            &git_args!["rev-parse", "--verify", "HEAD^{commit}"],
            read_options(cwd).max_output_bytes(256),
        )
        .await?;
    Ok(result.line())
}

fn nothing_changed(command: PickCommand, target: &TargetCommit, context: &HistoryOperationContext) -> String {
    with_note(
        &format!(
            "The {} changed nothing: every change of '{}'",
            command.git_name(),
            target.label()
        ),
        &format!(
            " is already {} '{}'.",
            match command {
                PickCommand::CherryPick => "on",
                PickCommand::Revert => "undone on",
            },
            context.head.name.as_deref().unwrap_or("HEAD")
        ),
    )
}

/// Forgets an operation of Git that has nothing left to do. Only its state files are removed.
async fn quit_operation(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    command: PickCommand,
    ending: Option<&Ending>,
) {
    if ending.is_some_and(|ending| ending.pending == Some(command.pending())) {
        let args = git_args![command.git_name(), "--quit"];
        // When this fails the operation is still shown, and Recovery can end it.
        let _ = runner.run(&args, read_options(&context.cwd)).await;
    }
}

/// Removes what a stopped pick or revert had applied, when Git left no operation Recovery could
/// abort. Returns whether everything is gone.
///
/// `reset --merge` keeps files with unstaged edits and untracked files, and refuses when it cannot.
/// It does discard staged work, so nothing runs when a path is staged that the commit does not
/// change: somebody else staged it while the operation ran.
async fn roll_back(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    pick: &Pick<'_>,
    target: &TargetCommit,
    ending: &Ending,
) -> Result<bool> {
    let Some(head) = context.head.commit.as_deref() else {
        return Ok(false);
    };
    if ending.changes.truncated {
        return Ok(false);
    }
    let mut args = git_args![
        "diff-tree",
        "-r",
        "--root",
        "--no-commit-id",
        "--name-only",
        "--no-renames",
        "-z"
    ];
    let parent = (pick.mainline_parent.unwrap_or(1) as usize).saturating_sub(1);
    args.extend(target.parents.get(parent).cloned());
    args.push(target.id.clone());
    let changed = runner.run(&args, read_options(&context.cwd)).await?.text();
    let changed: HashSet<&str> = changed.split('\0').filter(|path| !path.is_empty()).collect();
    let own = |path: &str| changed.contains(path);
    if !ending
        .changes
        .staged
        .iter()
        .all(|change| own(&change.path) && change.previous_path.as_deref().is_none_or(own))
    {
        return Ok(false);
    }
    let options = RunOptions::new(&context.cwd)
        .timeout_ms(ROLL_BACK_TIMEOUT_MS)
        .max_output_bytes(HISTORY_OPERATION_OUTPUT_LIMIT);
    runner
        .run(&git_args!["reset", "--no-recurse-submodules", "--merge", head], options)
        .await?;
    Ok(Ending::read(runner, context).await?.changes.staged.is_empty())
}

struct Reset<'a> {
    mode: RepositoryHistoryResetMode,
    confirm_discard: bool,
    changes_snapshot: Option<&'a str>,
}

async fn run_reset(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    handle: &OperationHandle,
    reset: Reset<'_>,
    reviewed: &ReviewedState,
) -> Result<OperationOutcome> {
    let target = &reviewed.target;
    if reset
        .changes_snapshot
        .is_some_and(|snapshot| snapshot != reviewed.changes.snapshot)
    {
        return Err(StaleHistoryOperationError.into());
    }

    let hard = reset.mode == RepositoryHistoryResetMode::Hard;
    let discards = hard && !reviewed.changes.paths.is_empty();
    if hard && !hard_reset_obstacles(runner, &context.cwd, &target.id).await?.is_empty() {
        return refused("Hard reset would overwrite untracked or ignored files. Move or save them before resetting.");
    }
    if hard {
        if let Some(refusal) = hidden_edits_refusal(runner, &context.cwd, &target.id).await {
            return refused(refusal);
        }
    }
    if discards && !reset.confirm_discard {
        return Ok(OperationOutcome::failed(
            "Confirm Hard reset to save a Recovery copy and discard tracked local changes.",
            "",
        )
        .reason(FailureReason::LocalChanges));
    }
    // Nothing may be discarded unless the copy exists: a failure here ends the operation.
    if discards {
        let title = format!("Before hard reset to {}", target.short_id());
        save_discard_recovery(runner, recovery_context(context), &title, &reviewed.changes.paths).await?;
    }

    // A submodule is in no Recovery copy, because its folder stays. What was staged for it does not.
    let submodules = if hard && !reviewed.changes.left_out.is_empty() {
        staged_submodules(runner, &context.cwd).await?
    } else {
        Vec::new()
    };

    let mode = reset.mode.as_str();
    let args = git_args![
        "reset",
        "--no-recurse-submodules",
        format!("--{mode}"),
        target.id.as_str()
    ];
    handle.set_command(&display_command(&args));
    let stays = !discards && context.head.commit.as_deref() == Some(target.id.as_str());
    let staged = if stays {
        staged_paths(runner, &context.cwd).await.ok()
    } else {
        None
    };
    let mut result = runner.run(&args, operation_options(context, handle)).await;
    let mut interrupted = None;
    if let Err(error) = &result {
        let reason = if error.is_cancelled() {
            Some(("The reset was cancelled", FailureReason::Cancelled))
        } else {
            error
                .is_timeout()
                .then_some(("Git took too long to reset", FailureReason::Timeout))
        };
        if let Some((what, reason)) = reason {
            if reset_changed_nothing(runner, context, reviewed).await {
                return Ok(OperationOutcome::failed(format!("{what}. Nothing was changed."), "").reason(reason));
            }
            // Git replaces the files first, then the index, and moves the branch last. What was
            // replaced cannot be brought back for certain, but the reset can be done to its end.
            let options = RunOptions::new(&context.cwd)
                .timeout_ms(HISTORY_OPERATION_TIMEOUT_MS)
                .max_output_bytes(HISTORY_OPERATION_OUTPUT_LIMIT);
            result = runner.run(&args, options).await;
            if result.is_err() {
                return Ok(half_done(what, reason, discards));
            }
            interrupted = Some(what);
        }
    }
    let result = match result {
        Ok(result) => result,
        Err(error) => return reset_failure(error),
    };
    let unchanged = staged.is_some()
        && staged == staged_paths(runner, &context.cwd).await.ok()
        && read_head(runner, &context.cwd)
            .await
            .is_ok_and(|head| head == target.id);
    let branch = context.head.name.as_deref().unwrap_or("HEAD");
    let message = if unchanged {
        with_note(
            &format!("'{branch}' is already at '{}'", target.label()),
            ". Nothing was changed.",
        )
    } else {
        let mut notes = String::new();
        if let Some(what) = interrupted {
            notes.push_str(&format!(
                " {what} after Git had begun to change the repository, so it was completed."
            ));
        }
        if discards {
            notes.push_str(" A Recovery copy preserves the discarded tracked changes.");
        }
        notes.push_str(&unstaged_submodules_note(&submodules));
        with_note(&format!("Reset '{branch}' ({mode}) to '{}'.", target.label()), &notes)
    };
    let mut output = display_output(&result.stdout, &result.stderr);
    for (path, commit) in &submodules {
        output.push_str(&format!("\n{path}: {commit} was staged"));
    }
    Ok(OperationOutcome::succeeded(message, output.trim_start()))
}

/// The outcome of an interrupted reset that could not be done to its end either.
fn half_done(what: &str, reason: FailureReason, discards: bool) -> OperationOutcome {
    let copy = if discards {
        " A Recovery copy preserves the changes that were there before."
    } else {
        ""
    };
    OperationOutcome::failed(
        format!(
            "{what} after Git had begun to change the repository, and it could not be completed. Reset again.{copy}"
        ),
        "",
    )
    .reason(reason)
}

/// Whether the repository is as it was reviewed, although Git had begun to reset it.
async fn reset_changed_nothing(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    reviewed: &ReviewedState,
) -> bool {
    let (head, changes, written) = tokio::join!(
        read_head(runner, &context.cwd),
        preview_local_changes(runner, recovery_context(context)),
        // No such file was there before. One can be ignored, and is not among the changes then.
        hard_reset_obstacles(runner, &context.cwd, &reviewed.target.id),
    );
    head.ok() == context.head.commit
        && changes.is_ok_and(|changes| changes.snapshot == reviewed.changes.snapshot)
        && written.is_ok_and(|files| files.is_empty())
}

/// The submodules with a staged commit, and that commit.
async fn staged_submodules(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<(String, String)>> {
    let args = git_args![
        "diff-index",
        "--cached",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "-z",
        "HEAD",
        "--"
    ];
    let listing = runner.run(&args, read_options(cwd)).await?.text();
    let mut fields = listing.split('\0');
    let mut submodules = Vec::new();
    // `:<mode> <mode> <object> <object> <status>`, then the path.
    while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
        let mut parts = change.split(' ').skip(1);
        if let (Some("160000"), _, Some(commit)) = (parts.next(), parts.next(), parts.next()) {
            submodules.push((path.to_owned(), commit.to_owned()));
        }
    }
    Ok(submodules)
}

fn unstaged_submodules_note(submodules: &[(String, String)]) -> String {
    let mut named = submodules
        .iter()
        .take(3)
        .map(|(path, commit)| format!("{} for {}", truncate_utf16(commit, 7), shown_path(path)))
        .collect::<Vec<_>>()
        .join(", ");
    match submodules.len() {
        0 => return String::new(),
        1..=3 => {}
        count => named.push_str(&format!(" and {} more", count - 3)),
    }
    format!(" No longer staged: {named}. The folders of submodules stay as they are.")
}

/// The NUL-separated paths whose index entry differs from `HEAD`, intent-to-add entries included.
async fn staged_paths(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<u8>> {
    let args = git_args![
        "diff-index",
        "--cached",
        "--name-only",
        "--ita-visible-in-index",
        "-z",
        "HEAD",
        "--"
    ];
    Ok(runner.run(&args, read_options(cwd)).await?.stdout)
}

/// Why a hard reset to `target` cannot run because of edits Git was told to ignore: they are in
/// neither the confirmation nor the Recovery copy. `None` when there is no such edit in its way.
async fn hidden_edits_refusal(runner: &dyn GitRun, cwd: &Path, target: &str) -> Option<String> {
    match hidden_edits_in_the_way(runner, cwd, target).await {
        Ok(edits) if edits.is_empty() => None,
        Ok(edits) => Some(with_note(
            &format!("Git is set to ignore changes to {}", shown_hidden_edits(&edits)),
            ", so a hard reset could overwrite them without a Recovery copy. Clear that setting with \
                 git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them.",
        )),
        Err(_) => Some(
            "The files Git is set to ignore changes to could not be checked for edits, \
             so a hard reset could overwrite them without a Recovery copy."
                .to_owned(),
        ),
    }
}

async fn hidden_edits_in_the_way(runner: &dyn GitRun, cwd: &Path, target: &str) -> Result<Vec<HiddenEdit>> {
    let mut edits = read_hidden_edits(runner, cwd, read_options(cwd)).await?;
    // Git leaves a skip-worktree file alone unless its index entry changes. An assume-unchanged
    // file is replaced exactly when the entry stays the same; otherwise Git refuses the reset.
    if edits.iter().any(|edit| edit.skip_worktree) {
        let args = git_args![
            "diff-index",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            target,
            "--"
        ];
        let changed = runner.run(&args, read_options(cwd)).await?.text();
        let changed: HashSet<&str> = changed.split('\0').collect();
        edits.retain(|edit| !edit.skip_worktree || changed.contains(edit.path.as_str()));
    }
    Ok(edits)
}

/// Whether the repository says that its file system ignores case.
async fn ignores_case(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    let args = git_args!["config", "--type=bool", "--get", "core.ignorecase"];
    match runner.run(&args, read_options(cwd).max_output_bytes(256)).await {
        Ok(result) => Ok(result.line() == "true"),
        // Exit status 1: the setting is absent.
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The untracked and ignored files a hard reset to `target` would overwrite or remove: Git
/// replaces them without a word when the commit has a file, or a directory, of that name. Names
/// that differ only in case are the same file where the repository says so.
async fn hard_reset_obstacles(runner: &dyn GitRun, cwd: &Path, target: &str) -> Result<Vec<String>> {
    let others = git_args!["ls-files", "--others", "-z", "--"];
    let listing = git_args!["ls-tree", "-r", "--name-only", "-z", target];
    let (untracked, tree, ignores_case) = tokio::try_join!(
        runner.run(&others, read_options(cwd)),
        runner.run(&listing, read_options(cwd)),
        ignores_case(runner, cwd),
    )?;
    // Git compares names with their ASCII letters folded, but the file system that ignores case also
    // takes `Ä` and `ä` for the same file.
    let folded = |text: String| if ignores_case { text.to_lowercase() } else { text };
    let (untracked, tree) = (untracked.text(), folded(tree.text()));
    let destinations: HashSet<&str> = tree.split('\0').filter(|path| !path.is_empty()).collect();
    let directories: HashSet<&str> = destinations.iter().flat_map(|path| ancestors(path)).collect();
    Ok(untracked
        .split('\0')
        .filter(|path| !path.is_empty())
        .filter(|path| {
            // An untracked nested repository is listed with a trailing slash.
            let path = folded(path.strip_suffix('/').unwrap_or(path).to_owned());
            destinations.contains(path.as_str())
                || directories.contains(path.as_str())
                || ancestors(&path).any(|parent| destinations.contains(parent))
        })
        .map(str::to_owned)
        .collect())
}

/// Every directory above a `/`-separated path, outermost first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(index, _)| &path[..index])
}

/// Resolves the selected commit. The result is a full ID as Git printed it, so no later command
/// line contains text from the request.
async fn read_target_commit(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<TargetCommit> {
    let unavailable = |error: Error| {
        if error.is_git_command() {
            HistoryOperationRequestError::new("That commit is no longer available in this repository.").into()
        } else {
            error
        }
    };
    let resolved = runner
        .run(
            &git_args!["rev-parse", "--verify", "--quiet", format!("{commit_id}^{{commit}}")],
            read_options(cwd).max_output_bytes(256),
        )
        .await
        .map_err(unavailable)?
        .text()
        .trim()
        .to_owned();
    if !is_object_id(&resolved) {
        return Err(Error::internal("Git returned an invalid commit ID."));
    }
    let raw = runner
        .run(
            &git_args![
                "show",
                "-s",
                "--no-decorate",
                "--no-color",
                "--format=%H%x00%P%x00%s",
                resolved
            ],
            read_options(cwd),
        )
        .await
        .map_err(unavailable)?
        .line();
    let mut fields = raw.split('\0');
    let id = fields.next().unwrap_or_default();
    if !is_object_id(id) {
        return Err(Error::internal("Git returned incomplete commit metadata."));
    }
    let parents: Vec<String> = fields
        .next()
        .unwrap_or_default()
        .split(' ')
        .filter(|parent| !parent.is_empty())
        .map(str::to_owned)
        .collect();
    if !parents.iter().all(|parent| is_object_id(parent)) {
        return Err(Error::internal("Git returned invalid commit parents."));
    }
    Ok(TargetCommit {
        id: id.to_owned(),
        parents,
        subject: fields.next().unwrap_or_default().to_owned(),
    })
}

fn read_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(HISTORY_READ_TIMEOUT_MS)
        .max_output_bytes(HISTORY_READ_OUTPUT_LIMIT)
}

fn operation_options(context: &HistoryOperationContext, handle: &OperationHandle) -> RunOptions {
    RunOptions::new(&context.cwd)
        .timeout_ms(HISTORY_OPERATION_TIMEOUT_MS)
        .max_output_bytes(HISTORY_OPERATION_OUTPUT_LIMIT)
        .cancel(Some(handle.cancel.clone()))
}

fn recovery_context(context: &HistoryOperationContext) -> RecoveryContext<'_> {
    RecoveryContext {
        id: &context.repository_id,
        cwd: &context.cwd,
        git_dir: &context.git_dir,
        head: &context.head,
    }
}

/// Why the operation cannot start in this state, in the order the reasons have to be dealt with.
fn refusal(
    kind: RepositoryHistoryOperationKind,
    reference: &RepositoryReferenceContext,
    target: &TargetCommit,
    head: &RepositoryHead,
) -> Option<String> {
    if let Some(pending) = reference.pending_operation {
        return Some(format!(
            "Finish or abort the {} in progress before starting this operation.",
            pending.as_str()
        ));
    }
    if reference.conflicted_count > 0 {
        return Some(FINISH_CONFLICTS.to_owned());
    }
    let present = |value: &Option<String>| value.as_deref().is_some_and(|value| !value.is_empty());
    if head.state != HeadState::Branch || !present(&head.name) || !present(&head.commit) {
        return Some(NEEDS_BRANCH.to_owned());
    }
    if kind == RepositoryHistoryOperationKind::CherryPick && head.commit.as_deref() == Some(target.id.as_str()) {
        return Some(PICKS_ITSELF.to_owned());
    }
    None
}

fn can_start(
    kind: RepositoryHistoryOperationKind,
    reference: &RepositoryReferenceContext,
    target: &TargetCommit,
    head: &RepositoryHead,
) -> bool {
    refusal(kind, reference, target, head).is_none()
}

fn preview_message(
    kind: RepositoryHistoryOperationKind,
    reference: &RepositoryReferenceContext,
    changes: &RepositoryLocalChangesPreview,
    target: &TargetCommit,
    head: &RepositoryHead,
) -> String {
    refusal(kind, reference, target, head).unwrap_or_else(|| {
        if changes.paths.is_empty() && changes.untracked_paths.is_empty() {
            "Ready to review and start.".to_owned()
        } else {
            "Local changes are present. Choose Stash and reapply, or review the reset mode carefully.".to_owned()
        }
    })
}

fn ensure_runnable(
    kind: RepositoryHistoryOperationKind,
    reference: &RepositoryReferenceContext,
    target: &TargetCommit,
    head: &RepositoryHead,
) -> Result<()> {
    match refusal(kind, reference, target, head) {
        Some(message) => refused(message),
        None => Ok(()),
    }
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("the pattern is valid")
}

static BLOCKED_BY_LOCAL_CHANGES: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)local changes|would be overwritten|please commit your changes"));
static RESET_BLOCKED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)local changes|would be overwritten|unmerged"));

/// Describes how a pick or revert that did not finish has left the repository, and removes what it
/// left when Recovery could not.
async fn pick_failure(
    runner: &dyn GitRun,
    context: &HistoryOperationContext,
    pick: &Pick<'_>,
    target: &TargetCommit,
    error: Error,
) -> Result<OperationOutcome> {
    let command = pick.command;
    let kind = command.git_name();
    let ending = Ending::read(runner, context).await.ok();
    let conflicted = ending
        .as_ref()
        .is_some_and(|ending| ending.changes.counts.conflicted > 0);
    let untouched = ending.as_ref().is_some_and(|ending| !ending.moved && ending.is_clean());
    let pending = ending.as_ref().is_some_and(|ending| ending.pending.is_some());
    let note = match &ending {
        None => "",
        Some(ending) if ending.moved => {
            // Git was stopped between making the commit and forgetting the operation.
            if !conflicted {
                quit_operation(runner, context, command, Some(ending)).await;
            }
            " The commit had already been made."
        }
        Some(_) if pending => " It is still in progress. Continue or abort it from Recovery.",
        Some(_) if untouched => "",
        Some(ending) if ending.changes.counts.staged > 0 && !conflicted => {
            if roll_back(runner, context, pick, target, ending).await.unwrap_or(false) {
                " What it had already applied was rolled back."
            } else {
                " Its partial changes are still staged. Review them in Local Changes."
            }
        }
        Some(_) => " Some of its changes are left in the working files. Review them in Local Changes.",
    };

    if error.is_cancelled() {
        // The record cuts a long message; the output has all of it.
        return Ok(OperationOutcome::failed(
            format!("The {kind} was cancelled. Refresh the repository to see what Git changed.{note}"),
            note.trim_start(),
        )
        .reason(FailureReason::Cancelled));
    }
    if error.is_timeout() {
        return Ok(OperationOutcome::failed(
            format!("Git stopped responding during {kind}. Refresh the repository to see what it changed.{note}"),
            "",
        )
        .reason(FailureReason::Timeout));
    }
    let Some(failure) = error.git_command() else {
        return Err(error);
    };
    let output = display_output(&failure.stdout, &failure.stderr);
    if pending && !conflicted && conflicts_were_reused(runner, &context.cwd).await {
        return Ok(OperationOutcome::failed(
            format!(
                "{} stopped. {REUSED_RESOLUTIONS} Review them in Local Changes, then continue or abort from Recovery.",
                command.name()
            ),
            output,
        )
        .reason(FailureReason::Conflict));
    }
    Ok(if conflicted {
        OperationOutcome::failed(
            format!(
                "{} stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.",
                command.name()
            ),
            output,
        )
        .reason(FailureReason::Conflict)
    } else if untouched && pending {
        OperationOutcome::failed(
            with_note(
                &nothing_changed(command, target, context),
                " Skip or abort it from Recovery.",
            ),
            output,
        )
        .reason(FailureReason::Other)
    } else if untouched && BLOCKED_BY_LOCAL_CHANGES.is_match(&output) {
        OperationOutcome::failed(
            "Local changes would be overwritten. Commit, stage, or stash them first.",
            output,
        )
        .reason(FailureReason::LocalChanges)
    } else if untouched {
        OperationOutcome::failed(
            format!("The {kind} changed nothing. Git's output is shown below."),
            output,
        )
        .reason(FailureReason::Other)
    } else {
        OperationOutcome::failed(
            format!("Git could not complete the {kind}. Its output is shown below.{note}"),
            output,
        )
        .reason(FailureReason::Other)
    })
}

fn reset_failure(error: Error) -> Result<OperationOutcome> {
    let Some(failure) = error.git_command() else {
        return Err(error);
    };
    let output = display_output(&failure.stdout, &failure.stderr);
    let reason = if RESET_BLOCKED.is_match(&output) {
        FailureReason::LocalChanges
    } else {
        FailureReason::Other
    };
    Ok(OperationOutcome::failed("Git could not complete the reset. Its output is shown below.", output).reason(reason))
}

/// The command as the activity list shows it. Every argument is a fixed option or a full ID.
fn display_command(args: &[String]) -> String {
    let mut command = "git".to_owned();
    for argument in args {
        command.push_str(" \"");
        command.push_str(argument);
        command.push('"');
    }
    command
}

#[cfg(test)]
mod tests;
