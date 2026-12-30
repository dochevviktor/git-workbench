//! Submodules: listing them with the three commits that describe each one, changing them, and
//! comparing two of those commits.
//!
//! A submodule is not a text file. The parent records a commit ID (a gitlink); the child is a
//! repository of its own that can stand on another commit and have uncommitted work. Reads keep
//! the two apart, down through nested submodules, each in the repository that owns its gitlink.
//!
//! `.gitmodules` is content of the repository and is not trusted. A path from it is used only
//! when it is relative, normalized and never enters a `.git` directory, and only while every
//! existing directory on the way is a real directory. A URL from it never becomes an argument of
//! a command: Git reads it itself, and refuses transports such as `ext::` that run a program.
//! A value that Git could take for an option is refused before any command runs.

mod actions;
mod comparison;
mod overwritten;
mod programs;
mod read;
mod unregistered;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::dto::OperationProgress;
use crate::error::{Error, Result};
use crate::git::RunOptions;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_repository_id, is_snapshot, len_between, Validate, Validation};
use crate::repositories::remote::is_remote_url;
use crate::repositories::working_tree::is_revision_path;
use crate::text::truncate_utf16;

pub use actions::{apply_submodule_action, apply_to_submodule_context};
pub use comparison::read_submodule_comparison;
pub use read::read_submodule_context;

pub(super) use actions::has_entries;
pub(super) use read::read_child_head;

const READ_TIMEOUT_MS: u64 = 15_000;
const READ_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// The layout changed between the read the user reviewed and the action. The facade recognises it
/// and answers `STALE_SNAPSHOT` with this message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The submodule layout changed after it was read. Refresh and try again.")]
pub struct StaleSubmoduleSnapshotError;

impl From<StaleSubmoduleSnapshotError> for Error {
    fn from(error: StaleSubmoduleSnapshotError) -> Self {
        Error::other(error)
    }
}

/// An action names a submodule its own context does not hold. [`apply_submodule_action`] turns it
/// into a blocked result, so it does not reach a caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SubmoduleActionError(pub String);

impl From<SubmoduleActionError> for Error {
    fn from(error: SubmoduleActionError) -> Self {
        Error::other(error)
    }
}

/// `repositorySubmoduleStateSchema`: the one state shown for a submodule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySubmoduleState {
    Clean,
    Dirty,
    Changed,
    Detached,
    Uninitialized,
    Missing,
    MissingCommit,
    Conflicted,
    Unknown,
}

/// `repositorySubmoduleParentStatusSchema`: how the owning repository's status lists the gitlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySubmoduleParentStatus {
    Clean,
    Modified,
    Staged,
    StagedAndModified,
    Unmerged,
    Untracked,
    Unknown,
}

/// The first column of `git submodule status`, derived from the commits actually read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepositorySubmoduleStatusCode {
    #[serde(rename = " ")]
    Current,
    #[serde(rename = "+")]
    Changed,
    #[serde(rename = "-")]
    Uninitialized,
    #[serde(rename = "U")]
    Unmerged,
    /// Accepted by the contract; no read produces it.
    #[serde(rename = "?")]
    Unknown,
}

/// `repositorySubmoduleRevisionsSchema`: the three commits that explain a submodule change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleRevisions {
    /// The gitlink recorded by the owning repository's commit.
    pub head: Option<String>,
    /// The gitlink in the owning repository's index. `None` also while it is unmerged.
    pub index: Option<String>,
    /// The commit checked out in the child.
    pub working: Option<String>,
}

/// `repositorySubmoduleSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmodule {
    /// `submodule-` and a SHA-256 over the repository ID and the path.
    pub id: String,
    /// Relative to the opened repository.
    pub path: String,
    pub name: String,
    /// As recorded in `.gitmodules`, with credentials redacted. Empty when none is recorded.
    pub url: String,
    pub branch: Option<String>,
    pub nested: bool,
    /// The repository that owns the gitlink, relative to the opened one. Empty at the top level.
    pub owner_path: String,
    /// Relative to the owning repository.
    pub relative_path: String,
    pub initialized: bool,
    pub detached: bool,
    pub state: RepositorySubmoduleState,
    pub parent_status: RepositorySubmoduleParentStatus,
    pub status_code: RepositorySubmoduleStatusCode,
    /// `None` when the child is not initialized or its status could not be read.
    pub dirty_file_count: Option<u32>,
    pub revisions: RepositorySubmoduleRevisions,
    /// The owning index differs from its commit.
    pub index_changed: bool,
    /// The child's `HEAD` differs from the owning index.
    pub working_changed: bool,
    /// Relative to the child, at most 10,000. Edits that `git status` hides come first.
    pub dirty_paths: Vec<String>,
    /// Relative to the child. Removal deletes these too, so it reviews them.
    pub ignored_paths: Vec<String>,
}

/// `repositorySubmoduleContextSchema`: every submodule, parents before their children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleContext {
    pub repository_id: String,
    pub submodules: Vec<RepositorySubmodule>,
    /// Changes whenever the layout, a commit, or a file listed as dirty or ignored changes.
    pub snapshot: String,
    /// The list is incomplete: more than 1,000 submodules, nested more than 16 levels deep, or one
    /// with a path longer than the contract allows.
    pub truncated: bool,
}

/// `repositorySubmoduleActionKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySubmoduleActionKind {
    Add,
    Init,
    Update,
    Sync,
    Remove,
}

/// `repositorySubmoduleActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositorySubmoduleAction {
    Add {
        path: String,
        url: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        branch: Option<String>,
        recursive: bool,
    },
    Init {
        submodule_id: String,
        recursive: bool,
    },
    Update {
        submodule_id: String,
        recursive: bool,
    },
    Sync {
        submodule_id: String,
        recursive: bool,
    },
    Remove {
        submodule_id: String,
        force: bool,
    },
}

impl RepositorySubmoduleAction {
    pub fn kind(&self) -> RepositorySubmoduleActionKind {
        match self {
            Self::Add { .. } => RepositorySubmoduleActionKind::Add,
            Self::Init { .. } => RepositorySubmoduleActionKind::Init,
            Self::Update { .. } => RepositorySubmoduleActionKind::Update,
            Self::Sync { .. } => RepositorySubmoduleActionKind::Sync,
            Self::Remove { .. } => RepositorySubmoduleActionKind::Remove,
        }
    }

    /// The submodule the action works on; `None` for `Add`.
    pub fn submodule_id(&self) -> Option<&str> {
        match self {
            Self::Add { .. } => None,
            Self::Init { submodule_id, .. }
            | Self::Update { submodule_id, .. }
            | Self::Sync { submodule_id, .. }
            | Self::Remove { submodule_id, .. } => Some(submodule_id),
        }
    }
}

/// `repositorySubmoduleIdSchema`.
pub fn is_submodule_id(value: &str) -> bool {
    value.strip_prefix("submodule-").is_some_and(is_snapshot)
}

impl Validate for RepositorySubmoduleAction {
    fn validate(&self) -> Validation {
        match self {
            Self::Add { path, url, branch, .. } => {
                check(!path.is_empty() && is_revision_path(path), "submodule path")?;
                check(is_remote_url(url), "submodule url")?;
                match branch {
                    Some(branch) => len_between(branch, 1, 4_096, "submodule branch"),
                    None => Ok(()),
                }
            }
            Self::Init { submodule_id, .. }
            | Self::Update { submodule_id, .. }
            | Self::Sync { submodule_id, .. }
            | Self::Remove { submodule_id, .. } => check(is_submodule_id(submodule_id), "submodule id"),
        }
    }
}

/// `repositorySubmoduleActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleActionRequest {
    pub id: String,
    pub action: RepositorySubmoduleAction,
    pub snapshot: String,
}

impl Validate for RepositorySubmoduleActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()?;
        check(is_snapshot(&self.snapshot), "submodule snapshot")
    }
}

/// `repositoryOpenSubmoduleRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryOpenSubmoduleRequest {
    pub id: String,
    pub submodule_id: String,
}

impl Validate for RepositoryOpenSubmoduleRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_submodule_id(&self.submodule_id), "submodule id")
    }
}

/// Which change of a gitlink to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySubmoduleComparisonArea {
    /// The owning commit against the owning index.
    Staged,
    /// The owning index against the child's `HEAD`.
    Unstaged,
}

/// `repositorySubmoduleComparisonRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleComparisonRequest {
    pub id: String,
    pub submodule_id: String,
    pub area: RepositorySubmoduleComparisonArea,
}

impl Validate for RepositorySubmoduleComparisonRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_submodule_id(&self.submodule_id), "submodule id")
    }
}

/// `repositorySubmoduleCommitSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleCommit {
    pub id: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author: String,
    /// The author date in strict ISO 8601, with the author's own offset. The epoch when Git finds no
    /// date in the commit.
    pub date: String,
}

/// `repositorySubmoduleComparisonSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySubmoduleComparison {
    pub before: Option<String>,
    pub after: Option<String>,
    /// At most 100 commits between the two, and always the two themselves where the child has
    /// them.
    pub commits: Vec<RepositorySubmoduleCommit>,
    /// Commits only in `after`. `None` unless the child has both commits.
    pub ahead: Option<u64>,
    /// Commits only in `before`. `None` unless the child has both commits.
    pub behind: Option<u64>,
    pub truncated: bool,
}

/// `repositorySubmoduleFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySubmoduleFailureReason {
    Dirty,
    Conflict,
    Missing,
    NotFound,
    InvalidPath,
    Exists,
    Stale,
    Other,
}

/// `repositorySubmoduleActionResultSchema`. Both variants carry the layout as it is afterwards.
///
/// `Applied` means the change is in the repository, even if Git then reported a failure; the
/// message says when it did, and when there was nothing to change. `Blocked` does not promise that
/// nothing changed: a failed clone or a partial recursive update stays, and `message` and
/// `context` tell what the state is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositorySubmoduleActionResult {
    Applied {
        repository_id: String,
        kind: RepositorySubmoduleActionKind,
        message: String,
        output: String,
        context: RepositorySubmoduleContext,
    },
    Blocked {
        repository_id: String,
        kind: RepositorySubmoduleActionKind,
        reason: RepositorySubmoduleFailureReason,
        message: String,
        output: String,
        paths: Vec<String>,
        context: RepositorySubmoduleContext,
    },
}

impl RepositorySubmoduleActionResult {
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

    pub fn context(&self) -> &RepositorySubmoduleContext {
        match self {
            Self::Applied { context, .. } | Self::Blocked { context, .. } => context,
        }
    }

    /// Why the action was refused or failed; `None` when it was applied.
    pub fn reason(&self) -> Option<RepositorySubmoduleFailureReason> {
        match self {
            Self::Applied { .. } => None,
            Self::Blocked { reason, .. } => Some(*reason),
        }
    }
}

/// Which repository to read.
#[derive(Debug, Clone)]
pub struct ReadSubmoduleContextInput {
    pub repository_id: String,
    /// The repository's working tree, an absolute path.
    pub cwd: PathBuf,
}

impl ReadSubmoduleContextInput {
    pub fn new(repository_id: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            repository_id: repository_id.into(),
            cwd: cwd.into(),
        }
    }
}

/// Receives the arguments of a command about to run, credentials already redacted.
pub type CommandCallback = Arc<dyn Fn(&[String]) + Send + Sync>;
pub type ProgressCallback = Arc<dyn Fn(OperationProgress) + Send + Sync>;
/// Receives one line of Git's output with its line ending, credentials already redacted.
pub type OutputCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// One action on the layout the user reviewed.
#[derive(Clone)]
pub struct ApplySubmoduleActionInput {
    pub repository: ReadSubmoduleContextInput,
    pub action: RepositorySubmoduleAction,
    /// [`RepositorySubmoduleContext::snapshot`] of the reviewed layout.
    pub snapshot: String,
    /// Stops the Git command that changes something. The reads around it are not cancellable.
    pub cancel: Option<CancellationToken>,
    pub on_command: Option<CommandCallback>,
    pub on_progress: Option<ProgressCallback>,
    pub on_output: Option<OutputCallback>,
}

impl ApplySubmoduleActionInput {
    /// An action without observers that cannot be cancelled.
    pub fn new(
        repository: ReadSubmoduleContextInput,
        action: RepositorySubmoduleAction,
        snapshot: impl Into<String>,
    ) -> Self {
        Self {
            repository,
            action,
            snapshot: snapshot.into(),
            cancel: None,
            on_command: None,
            on_progress: None,
            on_output: None,
        }
    }
}

/// A relative, normalized, `/`-separated path that never enters a `.git` directory.
///
/// Every component is examined, whatever characters precede it. A path may contain a line break,
/// and one that hides `..` behind it still leaves the repository.
fn is_safe_submodule_path(value: &str) -> bool {
    let drive = {
        let bytes = value.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    !drive
        && !value.contains(['\0', '\\'])
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !part.eq_ignore_ascii_case(".git"))
}

/// `cwd` extended by a safe submodule path; `cwd` itself for the empty path.
fn resolve(cwd: &Path, relative: &str) -> PathBuf {
    let mut path = cwd.to_owned();
    path.extend(relative.split('/').filter(|part| !part.is_empty()));
    path
}

/// Every existing ancestor must be a real directory, including the selected leaf. A path that
/// does not exist yet is safe: there is nothing in it to follow.
async fn safe_directory_path(cwd: &Path, path: &str) -> Result<bool> {
    if !is_safe_submodule_path(path) {
        return Ok(false);
    }
    let mut current = cwd.to_owned();
    for part in path.split('/') {
        current.push(part);
        match tokio::fs::symlink_metadata(&current).await {
            Ok(details) if details.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

fn submodule_id(repository_id: &str, path: &str) -> String {
    let digest = Sha256::digest(format!("{repository_id}\0{path}"));
    format!("submodule-{}", hex::encode(digest))
}

fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
}

/// Brings an entry within the bounds of `repositorySubmoduleSchema` that depend on what the
/// repository contains.
///
/// A name, URL or branch that is too long is cut, for display only: the entry becomes `unknown`,
/// and every action on it is refused. A path is never cut, because a shorter one is another path.
/// One too long in the lists of changed and ignored files is left out of them, and the entry is
/// `unknown` too. `None` when the submodule's own path is too long, so that it cannot be listed.
fn fit_contract(mut submodule: RepositorySubmodule) -> Option<RepositorySubmodule> {
    if ![&submodule.path, &submodule.owner_path, &submodule.relative_path]
        .into_iter()
        .all(|path| is_revision_path(path))
    {
        return None;
    }
    let mut fits = true;
    let mut cut = |text: &mut String, limit: usize| {
        let length = truncate_utf16(text, limit).len();
        if length < text.len() {
            text.truncate(length);
            fits = false;
        }
    };
    cut(&mut submodule.name, 4_096);
    cut(&mut submodule.url, 32_768);
    if let Some(branch) = &mut submodule.branch {
        cut(branch, 4_096);
    }
    for paths in [&mut submodule.dirty_paths, &mut submodule.ignored_paths] {
        let listed = paths.len();
        paths.retain(|path| is_revision_path(path));
        fits &= paths.len() == listed;
    }
    if !fits {
        submodule.state = RepositorySubmoduleState::Unknown;
        submodule.dirty_file_count = None;
    }
    Some(submodule)
}

#[cfg(test)]
mod tests;
