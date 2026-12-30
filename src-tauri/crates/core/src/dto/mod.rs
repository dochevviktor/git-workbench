//! Data that crosses IPC and is shared by several services.
//!
//! Every type mirrors a zod schema in `src/common/ipc/`. The renderer validates each response
//! against that schema, so field names, `null` versus absent, and enum spellings must agree exactly:
//! an optional field (`.optional()`) is skipped when `None`, a nullable one (`.nullable()`) is sent
//! as `null`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `repositoryHeadSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHead {
    pub state: HeadState,
    pub name: Option<String>,
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HeadState {
    Branch,
    Detached,
    Unborn,
    Unknown,
}

impl RepositoryHead {
    pub fn unknown() -> Self {
        Self {
            state: HeadState::Unknown,
            name: None,
            commit: None,
        }
    }

    /// Classifies `HEAD` from its symbolic branch name and the commit it resolves to.
    pub fn from_parts(branch: Option<String>, commit: Option<String>) -> Self {
        match (branch, commit) {
            (Some(name), Some(commit)) => Self {
                state: HeadState::Branch,
                name: Some(name),
                commit: Some(commit),
            },
            (Some(name), None) => Self {
                state: HeadState::Unborn,
                name: Some(name),
                commit: None,
            },
            (None, Some(commit)) => Self {
                state: HeadState::Detached,
                name: None,
                commit: Some(commit),
            },
            (None, None) => Self::unknown(),
        }
    }
}

/// `repositoryWorkingTreeSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingTree {
    pub state: WorkingTreeState,
    pub changed_file_count: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkingTreeState {
    Clean,
    Dirty,
    Unavailable,
    Unknown,
}

impl RepositoryWorkingTree {
    pub fn unknown() -> Self {
        Self {
            state: WorkingTreeState::Unknown,
            changed_file_count: None,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            state: WorkingTreeState::Unavailable,
            changed_file_count: None,
        }
    }

    /// The contract caps the count at 100,000.
    pub fn counted(changed: usize) -> Self {
        Self {
            state: if changed == 0 {
                WorkingTreeState::Clean
            } else {
                WorkingTreeState::Dirty
            },
            changed_file_count: Some(changed.min(100_000) as u32),
        }
    }
}

/// `repositorySummarySchema`: one open repository as a window sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    pub id: String,
    pub name: String,
    /// The working tree, or the repository directory itself when it is bare.
    pub path: String,
    pub worktree_path: Option<String>,
    pub git_dir: String,
    /// Shared by every linked worktree. Trust and the mutation queue are keyed by it.
    pub common_dir: String,
    pub bare: bool,
    pub head: RepositoryHead,
    pub working_tree: RepositoryWorkingTree,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_version: Option<String>,
}

/// `repositoryOperationKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationKind {
    ResolveConflict,
    LeanBranching,
    Patch,
    ExternalTool,
    CustomCommand,
    Clone,
    Connection,
    Fetch,
    Pull,
    Push,
    DeleteRemoteBranch,
    Commit,
    Reference,
    FastForward,
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Reset,
    Recovery,
    Stash,
    Worktree,
    Submodule,
    Lfs,
    GitFlow,
    Bisect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// Whether the user started the operation or automatic scheduling did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationSource {
    #[default]
    User,
    Background,
}

/// `repositoryOperationFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureReason {
    Authentication,
    Network,
    Rejected,
    Lease,
    NoUpstream,
    NotFastForward,
    NotFound,
    LocalChanges,
    Conflict,
    Cancelled,
    Timeout,
    Other,
}

/// `repositoryOperationProgressSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationProgress {
    /// Git's own phase name, such as `Receiving objects`.
    pub phase: String,
    pub percent: Option<u8>,
}

/// The structured terminal result of an operation: `{ kind, value }`.
///
/// The value is kept as JSON so the registry does not depend on every domain's result type. Build
/// it with [`OperationResult::new`] from the typed result the contract names for that kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationResult {
    pub kind: String,
    pub value: Value,
}

impl OperationResult {
    /// `kind` is one of the contract's result kinds: `external-merge`, `clone`, `commit`,
    /// `reference`, `worktree`, `submodule`, `git-flow`, `bisect`, `lfs`, `lfs-locks`.
    pub fn new(kind: &str, value: &impl Serialize) -> crate::Result<Self> {
        Ok(Self {
            kind: kind.to_owned(),
            value: serde_json::to_value(value)?,
        })
    }
}

/// `repositoryOperationSchema`: one long-running Git operation.
///
/// It outlives the request that started it. The renderer receives the accepted record immediately
/// and follows the rest through `repository:operation-changed` events or a later list, so an IPC
/// timeout never decides the outcome of a fetch or a push.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryOperation {
    pub id: String,
    pub repository_id: String,
    pub kind: OperationKind,
    #[serde(default)]
    pub source: OperationSource,
    pub title: String,
    pub status: OperationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_requested: Option<bool>,
    /// Monotonically increasing; late IPC replies cannot overwrite newer events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<OperationResult>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub progress: Option<OperationProgress>,
    /// The Git command as it was run, with any URL credentials removed.
    pub command: String,
    /// Git's output, redacted and kept as bounded inert text.
    pub output: String,
    pub message: String,
    pub failure_reason: Option<FailureReason>,
    /// A rejected push that a lease-checked force would complete; never applied automatically.
    pub can_force_with_lease: bool,
    /// It runs beside other operations of the repository, which do not wait for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares_repository: Option<bool>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_summary_serializes_as_the_contract_expects() {
        let summary = RepositorySummary {
            trusted: Some(true),
            id: format!("repo-{}", "a".repeat(64)),
            name: "sample".into(),
            path: "/work/sample".into(),
            worktree_path: Some("/work/sample".into()),
            git_dir: "/work/sample/.git".into(),
            common_dir: "/work/sample/.git".into(),
            bare: false,
            head: RepositoryHead::from_parts(Some("main".into()), None),
            working_tree: RepositoryWorkingTree::counted(3),
            reference_version: None,
        };
        let value = serde_json::to_value(&summary).unwrap();
        assert_eq!(value["worktreePath"], "/work/sample");
        assert_eq!(
            value["head"],
            json!({ "state": "unborn", "name": "main", "commit": null })
        );
        assert_eq!(value["workingTree"], json!({ "state": "dirty", "changedFileCount": 3 }));
        assert!(
            value.get("referenceVersion").is_none(),
            "an optional field is absent, not null"
        );
        crate::testing::contract::sample("repositorySummarySchema", &summary);
        assert_eq!(serde_json::from_value::<RepositorySummary>(value).unwrap(), summary);
    }

    #[test]
    fn an_operation_satisfies_the_contract() {
        let mut operation = RepositoryOperation {
            id: format!("op-{}", "1".repeat(32)),
            repository_id: format!("repo-{}", "a".repeat(64)),
            kind: OperationKind::Push,
            source: OperationSource::User,
            title: "Push main".into(),
            status: OperationStatus::Running,
            cancel_requested: None,
            revision: Some(0),
            result: None,
            started_at: crate::clock::now_iso(),
            finished_at: None,
            progress: Some(OperationProgress {
                phase: "Writing objects".into(),
                percent: Some(50),
            }),
            command: "git push origin main".into(),
            output: String::new(),
            message: "Running…".into(),
            failure_reason: None,
            can_force_with_lease: false,
            shares_repository: None,
        };
        crate::testing::contract::sample("repositoryOperationSchema", &operation);
        operation.status = OperationStatus::Failed;
        operation.finished_at = Some(crate::clock::now_iso());
        operation.progress = None;
        operation.failure_reason = Some(FailureReason::NotFastForward);
        operation.can_force_with_lease = true;
        operation.cancel_requested = Some(true);
        let value = crate::testing::contract::sample("repositoryOperationSchema", &operation);
        assert_eq!(value["failureReason"], "not-fast-forward");
        assert!(value.get("result").is_none());
    }

    #[test]
    fn enums_use_the_contract_spellings() {
        assert_eq!(
            serde_json::to_value(OperationKind::DeleteRemoteBranch).unwrap(),
            "delete-remote-branch"
        );
        assert_eq!(serde_json::to_value(OperationKind::GitFlow).unwrap(), "git-flow");
        assert_eq!(serde_json::to_value(OperationKind::CherryPick).unwrap(), "cherry-pick");
        assert_eq!(
            serde_json::to_value(FailureReason::NotFastForward).unwrap(),
            "not-fast-forward"
        );
        assert_eq!(serde_json::to_value(FailureReason::NoUpstream).unwrap(), "no-upstream");
        assert_eq!(
            serde_json::to_value(WorkingTreeState::Unavailable).unwrap(),
            "unavailable"
        );
        assert_eq!(serde_json::to_value(OperationSource::Background).unwrap(), "background");
    }

    #[test]
    fn working_tree_counts_are_capped() {
        assert_eq!(RepositoryWorkingTree::counted(0).state, WorkingTreeState::Clean);
        assert_eq!(
            RepositoryWorkingTree::counted(250_000).changed_file_count,
            Some(100_000)
        );
    }
}
