//! Linked worktrees: the list of a repository's worktrees with the state of each, and the
//! lifecycle actions the Worktrees dialog offers.
//!
//! These actions create and delete whole directories, so every one of them starts by reading the
//! layout again and comparing it with the one the user reviewed. The snapshot covers the
//! registrations and, for each worktree, its status and the identity of every changed or untracked
//! file: a forced removal is only valid for exactly the files that were on disk when it was
//! confirmed. Local files include those `git status` leaves out: ignored ones, and edits in files
//! marked assume-unchanged or skip-worktree. In a worktree with too many files to look at each
//! one, the snapshot is coarser (see [`Inspection`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::working_tree::is_revision_path;
use crate::dto::{RepositoryWorkingTree, WorkingTreeState};
use crate::git::{GitRun, RunOptions};
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_object_id, is_reference_name, is_repository_id, is_repository_path, is_snapshot, max_len, Validate,
    Validation,
};
use crate::text::{contract_len, truncate_utf16};
use crate::{git_args, Error, Result};

mod actions;
mod inspection;

pub use actions::apply_worktree_action;
use inspection::{inspect, Inspection};

const READ_TIMEOUT_MS: u64 = 15_000;
const READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// The most worktrees a context lists. Later registrations are not shown, but every check before
/// an action knows them.
pub const WORKTREE_LIMIT: usize = 1_000;

const MESSAGE_LIMIT: usize = 512;
const REASON_LIMIT: usize = 512;
const OUTPUT_LIMIT: usize = 65_536;
const PATH_LIMIT: usize = 32_768;
const BLOCKED_PATH_LIMIT: usize = 200;
/// The most changed paths a context lists of one worktree.
const LISTED_PATH_LIMIT: usize = 50;

/// `repositoryWorktreeIdSchema`: `worktree-` and 64 lower-case hexadecimal digits.
pub fn is_worktree_id(value: &str) -> bool {
    value.strip_prefix("worktree-").is_some_and(is_snapshot)
}

/// `repositoryWorktreeSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorktree {
    pub id: String,
    /// The path as Git registers it (with native separators on Windows).
    pub path: String,
    /// `None` for a detached `HEAD` and for a bare repository.
    #[serde(deserialize_with = "strict::nullable")]
    pub branch_name: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub branch_full_name: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub head: Option<String>,
    /// The worktree the asking tab shows.
    pub is_current: bool,
    /// The repository's own working tree (or the bare repository), which Git lists first.
    pub is_main: bool,
    /// Whether `path` is a directory at present.
    pub exists: bool,
    pub locked: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub lock_reason: Option<String>,
    pub prunable: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub prune_reason: Option<String>,
    pub working_tree: RepositoryWorkingTree,
    /// What a removal would discard. Only for a worktree with changes that can be removed.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub changes: Option<RepositoryWorktreeChanges>,
}

/// `repositoryWorktreeChangesSchema`: the first changed paths of a worktree, hidden edits before
/// the others. A folder that Git reports as one entry is one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorktreeChanges {
    pub paths: Vec<RepositoryWorktreeChange>,
    /// Whether `paths` holds every change.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorktreeChange {
    pub path: String,
    /// An edit that Git was told to ignore, so no status shows it.
    pub hidden: bool,
}

impl RepositoryWorktreeChanges {
    fn of(inspection: &Inspection) -> Option<Self> {
        if inspection.working_tree.state != WorkingTreeState::Dirty {
            return None;
        }
        let paths: Vec<RepositoryWorktreeChange> = inspection
            .changes
            .iter()
            .take(LISTED_PATH_LIMIT)
            .map(|path| RepositoryWorktreeChange {
                path: path.clone(),
                hidden: inspection.hidden.contains(path),
            })
            .collect();
        Some(Self {
            complete: inspection.total == Some(paths.len()),
            paths,
        })
    }
}

/// `repositoryWorktreeContextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorktreeContext {
    pub repository_id: String,
    pub worktrees: Vec<RepositoryWorktree>,
    /// Whether the repository has more worktrees than are listed. The current one always is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    /// Compare-and-swap token over the registrations and the local files of every worktree.
    pub snapshot: String,
}

/// `repositoryWorktreeActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryWorktreeAction {
    /// A new worktree on an existing local branch, or on a new local branch that tracks a
    /// remote-tracking one.
    Create {
        path: String,
        source_full_name: String,
        /// Required when creating a local branch from a remote-tracking branch, and refused
        /// otherwise.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        branch_name: Option<String>,
    },
    CreateDetached {
        path: String,
        commit_id: String,
    },
    Lock {
        worktree_id: String,
        /// May be empty.
        reason: String,
    },
    Unlock {
        worktree_id: String,
    },
    Remove {
        worktree_id: String,
        /// Explicitly permits deleting a dirty or locked linked worktree.
        force: bool,
    },
    Prune {},
}

impl RepositoryWorktreeAction {
    pub fn kind(&self) -> RepositoryWorktreeActionKind {
        match self {
            Self::Create { .. } => RepositoryWorktreeActionKind::Create,
            Self::CreateDetached { .. } => RepositoryWorktreeActionKind::CreateDetached,
            Self::Lock { .. } => RepositoryWorktreeActionKind::Lock,
            Self::Unlock { .. } => RepositoryWorktreeActionKind::Unlock,
            Self::Remove { .. } => RepositoryWorktreeActionKind::Remove,
            Self::Prune {} => RepositoryWorktreeActionKind::Prune,
        }
    }
}

/// `repositoryWorktreeSourceSchema`.
fn is_worktree_source(value: &str) -> bool {
    contract_len(value) <= PATH_LIMIT
        && (value.starts_with("refs/heads/") || value.starts_with("refs/remotes/"))
        && !value
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

impl Validate for RepositoryWorktreeAction {
    fn validate(&self) -> Validation {
        match self {
            Self::Create {
                path,
                source_full_name,
                branch_name,
            } => {
                check(is_repository_path(path), "worktree path")?;
                check(is_worktree_source(source_full_name), "worktree source")?;
                check(
                    branch_name.as_deref().is_none_or(is_reference_name),
                    "worktree branch name",
                )?;
                check(
                    branch_name.is_some() || !source_full_name.starts_with("refs/remotes/"),
                    "a local branch name is required for a remote worktree",
                )
            }
            Self::CreateDetached { path, commit_id } => {
                check(is_repository_path(path), "worktree path")?;
                check(is_object_id(commit_id), "worktree commit")
            }
            Self::Lock { worktree_id, reason } => {
                check(is_worktree_id(worktree_id), "worktree id")?;
                max_len(reason, REASON_LIMIT, "worktree lock reason")
            }
            Self::Unlock { worktree_id } | Self::Remove { worktree_id, .. } => {
                check(is_worktree_id(worktree_id), "worktree id")
            }
            Self::Prune {} => Ok(()),
        }
    }
}

/// `repositoryWorktreeActionKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryWorktreeActionKind {
    Create,
    CreateDetached,
    Lock,
    Unlock,
    Remove,
    Prune,
}

/// `repositoryWorktreeFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryWorktreeFailureReason {
    Current,
    Main,
    Dirty,
    Locked,
    Exists,
    CheckedOut,
    NotFound,
    InvalidPath,
    Stale,
    Other,
}

/// `repositoryWorktreeActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryWorktreeActionRequest {
    pub id: String,
    pub action: RepositoryWorktreeAction,
    pub snapshot: String,
}

impl Validate for RepositoryWorktreeActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()?;
        check(is_snapshot(&self.snapshot), "worktree snapshot")
    }
}

/// `repositoryWorktreeActionResultSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryWorktreeActionResult {
    Applied {
        repository_id: String,
        kind: RepositoryWorktreeActionKind,
        message: String,
        output: String,
        #[serde(deserialize_with = "strict::nullable")]
        worktree_id: Option<String>,
        /// The worktree the action created, changed or removed, as Git registers it; `None` for a
        /// prune.
        #[serde(deserialize_with = "strict::nullable")]
        path: Option<String>,
    },
    Blocked {
        repository_id: String,
        kind: RepositoryWorktreeActionKind,
        reason: RepositoryWorktreeFailureReason,
        message: String,
        output: String,
        #[serde(deserialize_with = "strict::nullable")]
        worktree_id: Option<String>,
        /// The first paths in the way: local changes, or what Git named.
        paths: Vec<String>,
    },
}

impl RepositoryWorktreeActionResult {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn kind(&self) -> RepositoryWorktreeActionKind {
        match self {
            Self::Applied { kind, .. } | Self::Blocked { kind, .. } => *kind,
        }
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

    pub fn worktree_id(&self) -> Option<&str> {
        match self {
            Self::Applied { worktree_id, .. } | Self::Blocked { worktree_id, .. } => worktree_id.as_deref(),
        }
    }

    /// The path of an applied action.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Applied { path, .. } => path.as_deref(),
            Self::Blocked { .. } => None,
        }
    }

    /// Why the action was refused.
    pub fn reason(&self) -> Option<RepositoryWorktreeFailureReason> {
        match self {
            Self::Applied { .. } => None,
            Self::Blocked { reason, .. } => Some(*reason),
        }
    }

    fn within_contract(&self) -> bool {
        let (repository_id, own_fields) = match self {
            Self::Applied {
                repository_id, path, ..
            } => (repository_id, path.as_deref().is_none_or(is_repository_path)),
            Self::Blocked {
                repository_id, paths, ..
            } => (
                repository_id,
                paths.len() <= BLOCKED_PATH_LIMIT && paths.iter().all(|path| is_revision_path(path)),
            ),
        };
        own_fields
            && is_repository_id(repository_id)
            && (1..=MESSAGE_LIMIT).contains(&contract_len(self.message()))
            && contract_len(self.output()) <= OUTPUT_LIMIT
            && self.worktree_id().is_none_or(is_worktree_id)
    }
}

/// Which repository to read, and which of its worktrees the asking tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeContextInput {
    pub repository_id: String,
    /// Where Git runs: the tab's working tree, or the common directory of a bare repository.
    pub cwd: PathBuf,
    /// The absolute Git directory all worktrees share. Worktree IDs are derived from it.
    pub common_dir: PathBuf,
    /// `None` for a bare repository.
    pub current_worktree_path: Option<PathBuf>,
}

/// Receives the arguments of the command that changes the repository, just before it runs.
pub type WorktreeCommandCallback = Arc<dyn Fn(&[String]) + Send + Sync>;

/// One action against the layout identified by `snapshot`.
#[derive(Clone)]
pub struct WorktreeActionInput {
    pub context: WorktreeContextInput,
    pub action: RepositoryWorktreeAction,
    /// The `snapshot` of the context the user acted on.
    pub snapshot: String,
    /// Stops the command that changes the repository. The checks before it are not cancellable.
    pub cancel: Option<CancellationToken>,
    pub on_command: Option<WorktreeCommandCallback>,
}

impl WorktreeActionInput {
    /// An action without an observer that cannot be cancelled.
    pub fn new(context: WorktreeContextInput, action: RepositoryWorktreeAction, snapshot: impl Into<String>) -> Self {
        Self {
            context,
            action,
            snapshot: snapshot.into(),
            cancel: None,
            on_command: None,
        }
    }
}

/// The layout is not the one the user reviewed. The facade reports it as `STALE_SNAPSHOT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The worktree layout changed after it was read. Refresh and try again.")]
pub struct StaleWorktreeSnapshotError;

/// One record of `git worktree list --porcelain -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawWorktree {
    path: Vec<u8>,
    head: Option<String>,
    branch_full_name: Option<String>,
    bare: bool,
    locked: bool,
    lock_reason: Option<String>,
    prunable: bool,
    prune_reason: Option<String>,
}

/// One worktree Git knows, listed in the context or not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Registration {
    id: String,
    path: PathBuf,
    /// The path in the form the contract carries.
    text: String,
    /// The text form names exactly this directory. It does not when the path is not valid Unicode
    /// (the text holds replacement characters) or not absolute (it would be looked up from this
    /// process's directory, and Git could read it as an option). Such a worktree is listed, but
    /// its text form is never opened, inspected or handed to Git.
    addressable: bool,
    is_main: bool,
    branch_full_name: Option<String>,
    head: Option<String>,
    locked: bool,
}

/// A context, every registration (the context's worktrees first, in the same order), and what the
/// inspection of each listed worktree found.
#[derive(Debug, Clone)]
struct WorktreeLayout {
    context: RepositoryWorktreeContext,
    registrations: Vec<Registration>,
    inspections: Vec<Inspection>,
}

/// Reads Git's worktree registrations and a bounded status summary for each path.
///
/// A worktree whose status cannot be read is listed with the state `unknown`, one whose directory
/// is missing and a bare repository with `unavailable`. Untracked and ignored files and edits in
/// files marked assume-unchanged or skip-worktree count as changes, because a removal would delete
/// them. A `dirty` worktree without a count has more changes than can be listed.
pub async fn read_worktree_context(
    runner: &dyn GitRun,
    input: &WorktreeContextInput,
) -> Result<RepositoryWorktreeContext> {
    Ok(read_layout(runner, input).await?.context)
}

/// The path Git registers the worktree `id` under, or `None` when it registers none. Looks at the
/// registrations only, not at the directories.
pub async fn read_registered_path(
    runner: &dyn GitRun,
    input: &WorktreeContextInput,
    id: &str,
) -> Result<Option<String>> {
    let registrations = read_registrations(runner, input).await?;
    Ok(registrations
        .into_iter()
        .find(|worktree| worktree.id == id)
        .map(|worktree| worktree.text))
}

async fn read_layout(runner: &dyn GitRun, input: &WorktreeContextInput) -> Result<WorktreeLayout> {
    let listing = read_listing(runner, &input.cwd).await?;
    let current_path = match &input.current_worktree_path {
        Some(path) => Some(canonical_or_original(path).await),
        None => None,
    };
    let mut raw = parse_worktree_list(&listing);
    let incomplete = raw.len() > WORKTREE_LIMIT;
    if let Some(current) = &current_path {
        for index in WORKTREE_LIMIT..raw.len() {
            if canonical_or_original(&native_path(&raw[index].path)).await == *current {
                let current = raw.remove(index);
                raw.insert(WORKTREE_LIMIT - 1, current);
                break;
            }
        }
    }
    let registrations = register(&input.common_dir, &raw);
    let mut worktrees = Vec::new();
    let mut inspections = Vec::new();
    for (item, registration) in raw.into_iter().zip(&registrations).take(WORKTREE_LIMIT) {
        let path = &registration.path;
        let exists = registration.addressable && directory_exists(path).await;
        let is_current = match &current_path {
            Some(current) => canonical_or_original(path).await == *current,
            None => false,
        };
        let inspection = if item.bare || !exists {
            Inspection::unavailable()
        } else {
            inspect(runner, path).await
        };
        worktrees.push(RepositoryWorktree {
            id: registration.id.clone(),
            path: registration.text.clone(),
            branch_name: item
                .branch_full_name
                .as_deref()
                .and_then(|name| name.strip_prefix("refs/heads/"))
                .map(str::to_owned),
            branch_full_name: item.branch_full_name,
            head: item.head,
            is_current,
            is_main: registration.is_main,
            exists,
            locked: item.locked,
            lock_reason: item.lock_reason,
            prunable: item.prunable,
            prune_reason: item.prune_reason,
            working_tree: inspection.working_tree.clone(),
            changes: RepositoryWorktreeChanges::of(&inspection).filter(|_| !is_current && !registration.is_main),
        });
        inspections.push(inspection);
    }
    let fingerprints: Vec<&str> = inspections.iter().map(|item| item.fingerprint.as_str()).collect();
    let snapshot = hex::encode(
        Sha256::new()
            .chain_update(serde_json::to_vec(&worktrees)?)
            .chain_update(serde_json::to_vec(&fingerprints)?)
            // The registrations after the last listed one decide some checks too.
            .chain_update(&listing)
            .finalize(),
    );
    let context = RepositoryWorktreeContext {
        repository_id: input.repository_id.clone(),
        worktrees,
        incomplete,
        snapshot,
    };
    if !context_within_contract(&context) {
        return Err(Error::internal("A worktree context is outside the IPC contract."));
    }
    Ok(WorktreeLayout {
        context,
        registrations,
        inspections,
    })
}

async fn read_listing(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<u8>> {
    let args = git_args!["worktree", "list", "--porcelain", "-z"];
    Ok(runner.run(&args, read_options(cwd)).await?.stdout)
}

/// Every registration, without looking at any of the directories.
async fn read_registrations(runner: &dyn GitRun, input: &WorktreeContextInput) -> Result<Vec<Registration>> {
    let listing = read_listing(runner, &input.cwd).await?;
    Ok(register(&input.common_dir, &parse_worktree_list(&listing)))
}

fn register(common_dir: &Path, raw: &[RawWorktree]) -> Vec<Registration> {
    raw.iter()
        .enumerate()
        .map(|(index, item)| {
            let path = native_path(&item.path);
            let text = path.to_string_lossy().into_owned();
            Registration {
                id: worktree_id(common_dir, &text),
                addressable: std::str::from_utf8(&item.path).is_ok() && path.is_absolute(),
                path,
                text,
                is_main: index == 0,
                branch_full_name: item.branch_full_name.clone(),
                head: item.head.clone(),
                locked: item.locked,
            }
        })
        .collect()
}

/// The bounds of the response schema that the types and the parser do not already guarantee.
fn context_within_contract(context: &RepositoryWorktreeContext) -> bool {
    is_repository_id(&context.repository_id)
        && context.worktrees.iter().all(|worktree| {
            is_repository_path(&worktree.path)
                && worktree
                    .branch_full_name
                    .as_deref()
                    .is_none_or(|name| contract_len(name) <= PATH_LIMIT)
        })
}

/// Parses the NUL-delimited porcelain list. Paths stay bytes; unknown attributes are ignored.
fn parse_worktree_list(output: &[u8]) -> Vec<RawWorktree> {
    let mut records: Vec<RawWorktree> = Vec::new();
    let mut current: Option<RawWorktree> = None;
    let mut finish = |current: &mut Option<RawWorktree>| {
        if let Some(record) = current.take().filter(|record| !record.path.is_empty()) {
            records.push(record);
        }
    };
    for field in output.split(|byte| *byte == 0) {
        if field.is_empty() {
            finish(&mut current);
            continue;
        }
        let (key, value) = match field.iter().position(|byte| *byte == b' ') {
            Some(separator) => (&field[..separator], &field[separator + 1..]),
            None => (field, &field[field.len()..]),
        };
        if key == b"worktree" {
            finish(&mut current);
            current = Some(RawWorktree {
                path: value.to_vec(),
                head: None,
                branch_full_name: None,
                bare: false,
                locked: false,
                lock_reason: None,
                prunable: false,
                prune_reason: None,
            });
            continue;
        }
        let Some(record) = &mut current else { continue };
        let text = String::from_utf8_lossy(value);
        match key {
            b"HEAD" => record.head = Some(text.into_owned()).filter(|head| is_object_id(head)),
            b"branch" => {
                record.branch_full_name = Some(text.into_owned()).filter(|name| name.starts_with("refs/heads/"));
            }
            b"bare" => record.bare = true,
            b"locked" => {
                record.locked = true;
                record.lock_reason = bounded_reason(&text);
            }
            b"prunable" => {
                record.prunable = true;
                record.prune_reason = bounded_reason(&text);
            }
            _ => {}
        }
    }
    finish(&mut current);
    records
}

fn bounded_reason(value: &str) -> Option<String> {
    Some(truncate_utf16(value, REASON_LIMIT).to_owned()).filter(|reason| !reason.is_empty())
}

#[cfg(unix)]
fn native_path(raw: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(raw))
}

/// Git for Windows emits forward slashes; native actions and session paths use backslashes.
#[cfg(not(unix))]
fn native_path(raw: &[u8]) -> PathBuf {
    super::signing::lexically_normal(Path::new(&*String::from_utf8_lossy(raw)))
}

fn read_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(READ_OUTPUT_LIMIT)
}

/// Whether the path is a directory, or a link to one.
async fn directory_exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|info| info.is_dir())
}

async fn canonical_or_original(path: &Path) -> PathBuf {
    crate::process::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_owned())
}

fn worktree_id(common_dir: &Path, path: &str) -> String {
    let digest = Sha256::new()
        .chain_update(common_dir.to_string_lossy().as_bytes())
        .chain_update([0])
        .chain_update(path)
        .finalize();
    format!("worktree-{}", hex::encode(digest))
}

#[cfg(test)]
mod tests;
