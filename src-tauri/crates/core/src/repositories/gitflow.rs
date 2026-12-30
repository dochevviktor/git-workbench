//! Git-flow: the configured branch model of a repository, its topics in progress, and the actions
//! that initialize it and start or finish a feature, a release or a hotfix.
//!
//! The model is the `gitflow.*` configuration other Git-flow tools use, but every step is a plain
//! Git command; no `git flow` extension is ever invoked. A context carries a compare-and-swap token
//! over the configuration, the local branches, the working tree and the saved finish. An action
//! reads the context again and runs only against the state the user reviewed.
//!
//! Finishing a topic is a sequence: merge into the first destination, tag it, merge into the
//! second, check out the last destination, delete the topic. It can stop at any of these, so its
//! plan and progress are kept in [`super::gitflow_journal`], written before the first step and after
//! every completed one. Continuing decides from the repository itself whether the step in question
//! already happened, never from an exit status alone.

mod actions;
mod read;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::dto::RepositoryHead;
use crate::error::Error;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_reference_name, is_repository_id, is_snapshot, max_len, Validate, Validation};
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::repositories::reference::CommandCallback;

pub use super::gitflow_journal::{RepositoryGitFlowBranch, RepositoryGitFlowConfig, RepositoryGitFlowType};
pub use actions::apply_git_flow_action;
pub use read::read_git_flow_context;

const READ_TIMEOUT_MS: u64 = 15_000;
const MESSAGE_LIMIT: usize = 512;
const TAG_MESSAGE_LIMIT: usize = 65_536;
/// The longest full reference name the contract carries, in code points.
const FULL_NAME_LIMIT: usize = 32_768;
/// How every branch's full name begins.
const BRANCH_NAMESPACE: &str = "refs/heads/";

/// The state changed between the read the user reviewed and the action. The facade recognises it
/// and answers `STALE_SNAPSHOT` with this message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The Git-flow configuration or branches changed after they were read. Refresh and try again.")]
pub struct GitFlowSnapshotError;

impl From<GitFlowSnapshotError> for Error {
    fn from(error: GitFlowSnapshotError) -> Self {
        Error::other(error)
    }
}

/// A finish that cannot go on as saved. [`apply_git_flow_action`] turns it into a blocked result
/// with this message, so no caller sees it as an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct GitFlowRequestError(pub String);

impl From<GitFlowRequestError> for Error {
    fn from(error: GitFlowRequestError) -> Self {
        Error::other(error)
    }
}

/// The worktree a context is read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFlowContextInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    /// The worktree's own Git directory: pending operations and the saved finish are per worktree.
    pub git_dir: PathBuf,
    pub worktree_path: PathBuf,
}

/// One action and what it runs with.
#[derive(Clone)]
pub struct GitFlowActionInput {
    pub context: GitFlowContextInput,
    pub action: RepositoryGitFlowAction,
    /// Stops the Git command that is running. What was completed until then stays, and a finish
    /// can be continued from its journal.
    pub cancel: Option<CancellationToken>,
    /// Receives the arguments of each command that belongs to the action, before it runs.
    pub on_command: Option<CommandCallback>,
}

impl GitFlowActionInput {
    /// An action without observers that cannot be cancelled.
    pub fn new(context: GitFlowContextInput, action: RepositoryGitFlowAction) -> Self {
        Self {
            context,
            action,
            cancel: None,
            on_command: None,
        }
    }
}

/// Whether the repository has a usable Git-flow configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryGitFlowStatus {
    Unconfigured,
    Configured,
    Invalid,
}

/// `repositoryGitFlowLocalBranchSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowLocalBranch {
    pub name: String,
    pub target: String,
    pub is_head: bool,
    /// The other worktree that has this branch checked out.
    pub worktree_path: Option<String>,
}

/// `repositoryGitFlowPendingFinishSchema`: the finish the journal describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowPendingFinish {
    #[serde(rename = "type")]
    pub topic: RepositoryGitFlowType,
    pub name: String,
    pub source_full_name: String,
    /// What continuing does next.
    pub step: String,
}

/// `repositoryGitFlowCapabilitiesSchema`: what can be done now, and why not where it cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowCapabilities {
    pub can_initialize: bool,
    pub initialize_reason: Option<String>,
    pub can_start: bool,
    pub start_reason: Option<String>,
    pub can_finish: bool,
    pub finish_reason: Option<String>,
}

/// `repositoryGitFlowStoredConfigSchema`: the values a configuration already has. Initializing keeps
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RepositoryGitFlowStoredConfig {
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub production_branch: Option<String>,
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub develop_branch: Option<String>,
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub feature_prefix: Option<String>,
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub release_prefix: Option<String>,
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub hotfix_prefix: Option<String>,
    #[serde(deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
    pub tag_prefix: Option<String>,
}

/// `repositoryGitFlowContextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowContext {
    pub repository_id: String,
    pub status: RepositoryGitFlowStatus,
    pub configured: bool,
    /// Present only when `status` is configured. Its tag prefix is then always present, and empty
    /// when none is configured.
    pub config: Option<RepositoryGitFlowConfig>,
    /// The values of an incomplete configuration that initializing again completes.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub stored: Option<RepositoryGitFlowStoredConfig>,
    pub head: RepositoryHead,
    pub local_branches: Vec<RepositoryGitFlowLocalBranch>,
    /// The topics in progress.
    pub branches: Vec<RepositoryGitFlowBranch>,
    /// No staged, unstaged, untracked or conflicted path.
    pub clean: bool,
    pub untracked_count: u32,
    pub conflicted_count: u32,
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
    pub capabilities: RepositoryGitFlowCapabilities,
    pub pending_finish: Option<RepositoryGitFlowPendingFinish>,
    pub message: String,
    /// What the lists above leave out, when they do; `message` says it as well.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub omitted: Option<String>,
    /// Compare-and-swap token over everything above and the saved finish.
    pub snapshot: String,
}

/// `repositoryGitFlowActionKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryGitFlowActionKind {
    Initialize,
    Start,
    Finish,
    Continue,
    Stop,
}

/// `repositoryGitFlowActionSchema`. Every action names the context it was decided on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryGitFlowAction {
    /// Runs the remaining steps of the saved finish.
    Continue { snapshot: String },
    /// Forgets the saved finish. Branches, tags and a pending merge stay as they are.
    Stop { snapshot: String },
    Initialize {
        config: RepositoryGitFlowConfig,
        snapshot: String,
    },
    Start {
        #[serde(rename = "type")]
        topic: RepositoryGitFlowType,
        name: String,
        snapshot: String,
    },
    Finish {
        #[serde(rename = "type")]
        topic: RepositoryGitFlowType,
        name: String,
        snapshot: String,
        no_fast_forward: bool,
        /// Whether a release or hotfix also goes into the develop branch. A feature always does.
        merge_into_develop: bool,
        /// The annotation of the release or hotfix tag; a default is used when it is blank.
        tag_message: String,
        keep_branch: bool,
    },
}

impl RepositoryGitFlowAction {
    pub fn kind(&self) -> RepositoryGitFlowActionKind {
        match self {
            Self::Continue { .. } => RepositoryGitFlowActionKind::Continue,
            Self::Stop { .. } => RepositoryGitFlowActionKind::Stop,
            Self::Initialize { .. } => RepositoryGitFlowActionKind::Initialize,
            Self::Start { .. } => RepositoryGitFlowActionKind::Start,
            Self::Finish { .. } => RepositoryGitFlowActionKind::Finish,
        }
    }

    /// The token of the context the user reviewed.
    pub fn snapshot(&self) -> &str {
        match self {
            Self::Continue { snapshot }
            | Self::Stop { snapshot }
            | Self::Initialize { snapshot, .. }
            | Self::Start { snapshot, .. }
            | Self::Finish { snapshot, .. } => snapshot,
        }
    }
}

impl Validate for RepositoryGitFlowAction {
    fn validate(&self) -> Validation {
        check(is_snapshot(self.snapshot()), "Git-flow snapshot")?;
        match self {
            Self::Continue { .. } | Self::Stop { .. } => Ok(()),
            Self::Initialize { config, .. } => check(config.is_valid(), "Git-flow configuration"),
            Self::Start { name, .. } => check(is_reference_name(name), "topic name"),
            Self::Finish { name, tag_message, .. } => {
                check(is_reference_name(name), "topic name")?;
                max_len(tag_message, TAG_MESSAGE_LIMIT, "tag message")
            }
        }
    }
}

/// `repositoryGitFlowActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowActionRequest {
    pub id: String,
    pub action: RepositoryGitFlowAction,
}

impl Validate for RepositoryGitFlowActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()
    }
}

/// `repositoryGitFlowFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryGitFlowFailureReason {
    AlreadyConfigured,
    InvalidConfig,
    Unconfigured,
    Dirty,
    PendingOperation,
    Detached,
    MissingBase,
    BranchExists,
    BranchNotFound,
    NotCurrent,
    TagExists,
    ActiveHotfix,
    Conflict,
    Identity,
    InvalidName,
    Other,
}

/// `repositoryGitFlowActionResultSchema`. A blocked action may have completed some of its steps:
/// `created_branch`, `deleted_branch` and `tag` name what this action itself changed, and `context`
/// is the state it left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryGitFlowActionResult {
    Applied {
        repository_id: String,
        kind: RepositoryGitFlowActionKind,
        message: String,
        output: String,
        context: RepositoryGitFlowContext,
        created_branch: Option<String>,
        deleted_branch: Option<String>,
        tag: Option<String>,
    },
    Blocked {
        repository_id: String,
        kind: RepositoryGitFlowActionKind,
        reason: RepositoryGitFlowFailureReason,
        message: String,
        output: String,
        context: RepositoryGitFlowContext,
        /// Always empty; the contract reserves it.
        paths: Vec<String>,
        created_branch: Option<String>,
        deleted_branch: Option<String>,
        tag: Option<String>,
    },
}

impl RepositoryGitFlowActionResult {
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

    pub fn context(&self) -> &RepositoryGitFlowContext {
        match self {
            Self::Applied { context, .. } | Self::Blocked { context, .. } => context,
        }
    }

    /// Why the action was blocked; `None` when it was applied.
    pub fn reason(&self) -> Option<RepositoryGitFlowFailureReason> {
        match self {
            Self::Applied { .. } => None,
            Self::Blocked { reason, .. } => Some(*reason),
        }
    }
}
