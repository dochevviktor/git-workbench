//! Branches, remote-tracking branches and tags: the listing the sidebar and the reference dialogs
//! show, and the actions that create, rename, delete, retarget, publish or check one out.
//!
//! A listing carries a compare-and-swap token over HEAD, the local branches and the tags. An action
//! reads the listing again and runs only against the state the user reviewed. The renderer never
//! supplies revision syntax: every name an action uses is one the same read reported, a full
//! object ID, or a new name that Git's own `check-ref-format` accepted.
//!
//! An action changes references and, for a checkout, the working tree the way Git itself does with
//! local changes present: they are carried along or the checkout is refused. Saving, reapplying or
//! discarding them around a checkout ([`RepositoryLocalChangesPolicy`]) wraps
//! [`apply_reference_action`] from outside; nothing in this module touches the stash.

mod actions;
mod read;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::dto::{OperationProgress, RepositoryHead};
use crate::error::Error;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_object_id, is_reference_name, is_repository_id, is_snapshot, items_between, len_between, max_items,
    max_len, Validate, Validation,
};
use crate::process::ChunkCallback;
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::repositories::signing::RepositorySigningMode;

pub use actions::apply_reference_action;
pub(super) use read::read_head;
pub use read::{parse_tracking, read_pull_request_branch, read_reference_context};

pub use super::recovery::RepositoryLocalChangesPolicy;

const REFERENCE_READ_TIMEOUT_MS: u64 = 15_000;
/// The longest full reference name the contract carries, in code points.
const FULL_NAME_LIMIT: usize = 32_768;
const REMOTE_NAME_LIMIT: usize = 4_096;
const TAG_MESSAGE_LIMIT: usize = 65_536;

/// The references changed between the read the user reviewed and the action. The facade recognises
/// it and answers `STALE_SNAPSHOT` with this message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The repository references changed after they were read. Refresh and try again.")]
pub struct StaleReferenceSnapshotError;

impl From<StaleReferenceSnapshotError> for Error {
    fn from(error: StaleReferenceSnapshotError) -> Self {
        Error::other(error)
    }
}

/// `repositoryBranchSchema`: one local branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBranch {
    pub name: String,
    pub full_name: String,
    pub target: String,
    pub is_head: bool,
    /// The upstream as Git abbreviates it, such as `origin/main`.
    pub upstream: Option<String>,
    /// Exact configured refs; display-name prefix matching is ambiguous.
    pub upstream_full_name: Option<String>,
    /// The remote's name, or `.` when the upstream is another local branch.
    pub upstream_remote: Option<String>,
    /// The branch name on that remote, without `refs/heads/`.
    pub upstream_branch: Option<String>,
    /// The configured upstream no longer exists locally, so the branch is stale.
    pub upstream_gone: bool,
    /// Commits this branch has that its upstream does not, and the other way round.
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    /// The linked worktree that has this branch checked out, when it is not the one in this tab.
    pub worktree_path: Option<String>,
    /// The tip is reachable from HEAD, so deleting the branch loses no commits from it.
    pub merged: bool,
}

/// `repositoryTagSchema`. A lightweight tag has no tagger, no date and an empty message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryTag {
    pub name: String,
    pub full_name: String,
    /// The object the tag resolves to, after peeling an annotated tag object.
    pub target: String,
    pub annotated: bool,
    /// What the reference itself points at: the tag object of an annotated tag.
    pub object_id: String,
    pub tagger: Option<String>,
    pub tagged_at: Option<String>,
    pub message: String,
}

/// `repositoryReferenceContextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryReferenceContext {
    pub repository_id: String,
    pub head: RepositoryHead,
    pub branches: Vec<RepositoryBranch>,
    pub tags: Vec<RepositoryTag>,
    pub remotes: Vec<String>,
    /// Short remote-tracking branch names, for choosing an upstream.
    pub remote_branches: Vec<String>,
    /// Tracked files differ from HEAD or the index, so a checkout may be refused.
    pub dirty: bool,
    pub untracked_count: u32,
    pub conflicted_count: u32,
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
    /// A reference list was longer than this read returns, so the lists above are incomplete.
    pub truncated: bool,
    /// Compare-and-swap token over HEAD, the local branches, the tags, and the worktree checkouts.
    pub snapshot: String,
}

/// `repositoryReferenceStartPointSchema`: where a new branch or tag starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryReferenceStartPoint {
    Commit {
        commit_id: String,
    },
    /// Named rather than resolved, so Git can set up tracking from a remote-tracking branch.
    Reference {
        full_name: String,
    },
}

impl Validate for RepositoryReferenceStartPoint {
    fn validate(&self) -> Validation {
        match self {
            Self::Commit { commit_id } => check(is_object_id(commit_id), "start point commit"),
            Self::Reference { full_name } => len_between(full_name, 1, FULL_NAME_LIMIT, "start point reference"),
        }
    }
}

/// `repositoryReferenceTrackingSchema`: `Auto` leaves the choice to Git's configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryReferenceTracking {
    Auto,
    Track,
    NoTrack,
}

/// `repositoryReferenceActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryReferenceAction {
    DeleteReferences {
        full_names: Vec<String>,
        force: bool,
    },
    CreateBranch {
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        local_changes: Option<RepositoryLocalChangesPolicy>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
        name: String,
        start_point: RepositoryReferenceStartPoint,
        checkout: bool,
        tracking: RepositoryReferenceTracking,
    },
    RenameBranch {
        full_name: String,
        name: String,
    },
    DeleteBranch {
        full_name: String,
        /// `git branch -D`: set only by a confirmation that names the branch and its unmerged state.
        force: bool,
        /// Delete only this branch's configured remote upstream, after explicit review.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        delete_upstream: Option<bool>,
    },
    SetUpstream {
        full_name: String,
        /// `None` unsets the upstream.
        #[serde(deserialize_with = "strict::nullable")]
        upstream: Option<String>,
    },
    CheckoutBranch {
        full_name: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        local_changes: Option<RepositoryLocalChangesPolicy>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    CheckoutRemoteBranch {
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        local_changes: Option<RepositoryLocalChangesPolicy>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
        full_name: String,
        name: String,
    },
    CheckoutCommit {
        commit_id: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        local_changes: Option<RepositoryLocalChangesPolicy>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    /// Always creates an annotated tag, including one with an empty annotation.
    CreateTag {
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        signing: Option<RepositorySigningMode>,
        name: String,
        start_point: RepositoryReferenceStartPoint,
        message: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        push_remote: Option<String>,
    },
    DeleteTag {
        full_name: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        remote_names: Option<Vec<String>>,
    },
    PushTag {
        full_name: String,
        remote: String,
    },
}

impl RepositoryReferenceAction {
    pub fn kind(&self) -> RepositoryReferenceActionKind {
        use RepositoryReferenceActionKind as Kind;
        match self {
            Self::DeleteReferences { .. } => Kind::DeleteReferences,
            Self::CreateBranch { .. } => Kind::CreateBranch,
            Self::RenameBranch { .. } => Kind::RenameBranch,
            Self::DeleteBranch { .. } => Kind::DeleteBranch,
            Self::SetUpstream { .. } => Kind::SetUpstream,
            Self::CheckoutBranch { .. } => Kind::CheckoutBranch,
            Self::CheckoutRemoteBranch { .. } => Kind::CheckoutRemoteBranch,
            Self::CheckoutCommit { .. } => Kind::CheckoutCommit,
            Self::CreateTag { .. } => Kind::CreateTag,
            Self::DeleteTag { .. } => Kind::DeleteTag,
            Self::PushTag { .. } => Kind::PushTag,
        }
    }

    /// Whether the action moves HEAD and writes the working tree.
    pub fn checks_out(&self) -> bool {
        matches!(
            self,
            Self::CheckoutBranch { .. }
                | Self::CheckoutRemoteBranch { .. }
                | Self::CheckoutCommit { .. }
                | Self::CreateBranch { checkout: true, .. }
        )
    }

    /// What the user chose for local changes; `Keep` when nothing was chosen or it cannot apply.
    pub fn local_changes(&self) -> RepositoryLocalChangesPolicy {
        match self {
            Self::CreateBranch { local_changes, .. }
            | Self::CheckoutBranch { local_changes, .. }
            | Self::CheckoutRemoteBranch { local_changes, .. }
            | Self::CheckoutCommit { local_changes, .. } => local_changes.unwrap_or(RepositoryLocalChangesPolicy::Keep),
            _ => RepositoryLocalChangesPolicy::Keep,
        }
    }

    /// The token of the local-changes preview the user reviewed.
    pub fn changes_snapshot(&self) -> Option<&str> {
        match self {
            Self::CreateBranch { changes_snapshot, .. }
            | Self::CheckoutBranch { changes_snapshot, .. }
            | Self::CheckoutRemoteBranch { changes_snapshot, .. }
            | Self::CheckoutCommit { changes_snapshot, .. } => changes_snapshot.as_deref(),
            _ => None,
        }
    }

    /// The new name the user typed, for the actions that create one.
    fn new_name(&self) -> Option<&str> {
        match self {
            Self::CreateBranch { name, .. }
            | Self::RenameBranch { name, .. }
            | Self::CheckoutRemoteBranch { name, .. }
            | Self::CreateTag { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The existing reference the action names.
    fn full_name(&self) -> Option<&str> {
        match self {
            Self::RenameBranch { full_name, .. }
            | Self::DeleteBranch { full_name, .. }
            | Self::SetUpstream { full_name, .. }
            | Self::CheckoutBranch { full_name, .. }
            | Self::CheckoutRemoteBranch { full_name, .. }
            | Self::DeleteTag { full_name, .. }
            | Self::PushTag { full_name, .. } => Some(full_name),
            _ => None,
        }
    }
}

impl Validate for RepositoryReferenceAction {
    fn validate(&self) -> Validation {
        if let Some(name) = self.new_name() {
            check(is_reference_name(name), "reference name")?;
        }
        if let Some(full_name) = self.full_name() {
            len_between(full_name, 1, FULL_NAME_LIMIT, "reference")?;
        }
        if let Some(snapshot) = self.changes_snapshot() {
            check(is_snapshot(snapshot), "local changes snapshot")?;
        }
        match self {
            Self::DeleteReferences { full_names, .. } => {
                items_between(full_names, 1, 100, "references")?;
                full_names
                    .iter()
                    .try_for_each(|name| len_between(name, 1, FULL_NAME_LIMIT, "reference"))
            }
            Self::CreateBranch { start_point, .. } => start_point.validate(),
            Self::SetUpstream {
                upstream: Some(upstream),
                ..
            } => len_between(upstream, 1, FULL_NAME_LIMIT, "upstream"),
            Self::CheckoutCommit { commit_id, .. } => check(is_object_id(commit_id), "commit"),
            Self::CreateTag {
                start_point,
                message,
                push_remote,
                ..
            } => {
                start_point.validate()?;
                max_len(message, TAG_MESSAGE_LIMIT, "tag message")?;
                push_remote
                    .iter()
                    .try_for_each(|remote| len_between(remote, 1, REMOTE_NAME_LIMIT, "remote"))
            }
            Self::DeleteTag {
                remote_names: Some(remotes),
                ..
            } => {
                max_items(remotes, 1_000, "remotes")?;
                remotes
                    .iter()
                    .try_for_each(|remote| len_between(remote, 1, REMOTE_NAME_LIMIT, "remote"))
            }
            Self::PushTag { remote, .. } => len_between(remote, 1, REMOTE_NAME_LIMIT, "remote"),
            _ => Ok(()),
        }
    }
}

/// `repositoryReferenceActionKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryReferenceActionKind {
    DeleteReferences,
    CreateBranch,
    RenameBranch,
    DeleteBranch,
    SetUpstream,
    CheckoutBranch,
    CheckoutRemoteBranch,
    CheckoutCommit,
    CreateTag,
    DeleteTag,
    PushTag,
}

/// `repositoryReferenceActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryReferenceActionRequest {
    pub id: String,
    pub action: RepositoryReferenceAction,
    pub snapshot: String,
}

impl Validate for RepositoryReferenceActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()?;
        check(is_snapshot(&self.snapshot), "reference snapshot")
    }
}

/// `repositoryReferenceFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryReferenceFailureReason {
    Exists,
    InvalidName,
    NotMerged,
    LocalChanges,
    CheckedOut,
    NotFound,
    CurrentBranch,
    PendingOperation,
    Identity,
    Other,
}

/// `repositoryReferenceActionResultSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryReferenceActionResult {
    Applied {
        repository_id: String,
        kind: RepositoryReferenceActionKind,
        /// A short sentence naming exactly what changed, for the status line.
        message: String,
        /// Git's own output, kept as bounded inert text.
        output: String,
        head: RepositoryHead,
        /// The checkout completed, but saved changes require manual resolution. Set only by the
        /// local-changes handling around the action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requires_recovery: Option<bool>,
    },
    Blocked {
        repository_id: String,
        kind: RepositoryReferenceActionKind,
        reason: RepositoryReferenceFailureReason,
        message: String,
        output: String,
        /// The same action would succeed with an explicit force, which the user must choose.
        can_force: bool,
        /// Working-tree paths Git named as the obstacle, so the message can be exact.
        paths: Vec<String>,
    },
}

impl RepositoryReferenceActionResult {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Applied { message, .. } | Self::Blocked { message, .. } => message,
        }
    }

    pub fn output(&self) -> &str {
        match self {
            Self::Applied { output, .. } | Self::Blocked { output, .. } => output,
        }
    }
}

/// Which worktree to read, and the HEAD its caller already knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceContextInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    /// This worktree's Git directory; a pending merge or rebase is per-worktree state.
    pub git_dir: PathBuf,
    /// The worktree this tab shows, so a branch checked out here is not reported as another's.
    pub worktree_path: PathBuf,
    pub head: RepositoryHead,
}

/// What a [`read_reference_context`] result is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferencePurpose {
    /// Everything the sidebar and the dialogs show.
    Display,
    /// Validating a checkout: identities only. Ahead and behind counts read as level, no branch
    /// reads as merged, and annotated tags carry no tagger, date or message. The snapshot is the
    /// same as for [`ReferencePurpose::Display`].
    Checkout,
}

pub type ProgressCallback = Arc<dyn Fn(OperationProgress) + Send + Sync>;
/// Receives each Git command's arguments before it runs.
pub type CommandCallback = Arc<dyn Fn(&[String]) + Send + Sync>;

/// One reference action against the state identified by `snapshot`.
#[derive(Clone)]
pub struct ReferenceActionInput {
    pub context: ReferenceContextInput,
    pub action: RepositoryReferenceAction,
    /// The `snapshot` of the listing the user acted on.
    pub snapshot: String,
    /// Receives complete, redacted output lines, each with its line ending.
    pub on_output: Option<ChunkCallback>,
    pub on_progress: Option<ProgressCallback>,
    pub on_command: Option<CommandCallback>,
    pub cancel: Option<CancellationToken>,
}

impl ReferenceActionInput {
    /// An action without observers that cannot be cancelled.
    pub fn new(context: ReferenceContextInput, action: RepositoryReferenceAction, snapshot: impl Into<String>) -> Self {
        Self {
            context,
            action,
            snapshot: snapshot.into(),
            on_output: None,
            on_progress: None,
            on_command: None,
            cancel: None,
        }
    }
}
