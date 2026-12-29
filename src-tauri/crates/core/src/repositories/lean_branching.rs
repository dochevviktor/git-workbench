//! Lean Branching: short-lived topic branches off one base branch, in three steps.
//!
//! - *Start* creates and checks out a topic branch at the base, or at the base's upstream when that
//!   is ahead.
//! - *Sync* rebases the current branch on its own upstream and then on the base, or on the base's
//!   upstream when that is ahead. It works from the remote-tracking references as they are: it
//!   neither fetches nor pushes.
//! - *Finish* checks out the base and merges the topic branch into it: a fast-forward for a single
//!   commit, a merge commit for several. The topic branch is kept.
//!
//! Every step needs a clean worktree on a branch with nothing pending, and says why when it cannot
//! run. The state a user reviews has a token that also covers the upstream commits, so a fetch in
//! between is noticed. The merge, the rebase, the checkout and their recovery belong to the
//! services that own them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::merge_rebase::{quoted_command, run_merge_rebase, RepositoryMergeMode, RepositoryMergeRebaseAction};
use super::recovery::{read_recovery, RecoveryContext};
use super::reference::{
    apply_reference_action, read_reference_context, CommandCallback, ReferenceActionInput, ReferenceContextInput,
    ReferencePurpose, RepositoryBranch, RepositoryReferenceAction, RepositoryReferenceContext,
    RepositoryReferenceStartPoint, RepositoryReferenceTracking, StaleReferenceSnapshotError,
};
use crate::dto::{FailureReason, HeadState, RepositoryHead};
use crate::error::GitError;
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_repository_id, is_snapshot, len_between, Validate, Validation,
};
use crate::operations::{OperationHandle, OperationOutcome};
use crate::text::contract_len;
use crate::{git_args, Error, Result};

#[cfg(test)]
mod tests;

const READ_TIMEOUT_MS: u64 = 15_000;
const READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

const BRANCH_COUNT_LIMIT: usize = 10_000;
const NAME_LIMIT: usize = 32_768;

/// The worktree a Lean Branching call works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    /// This worktree's own Git directory.
    pub git_dir: PathBuf,
    /// The worktree this tab shows, so a branch checked out here is not reported as another's.
    pub worktree_path: PathBuf,
}

/// `leanBranchNameSchema`.
fn validate_branch_name(value: &str) -> Validation {
    len_between(value, 1, 1_024, "branch name")?;
    check(
        !value.starts_with('-')
            && !value
                .chars()
                .any(|character| character.is_ascii_control() || is_ecmascript_whitespace(character)),
        "branch name",
    )
}

/// `repositoryLeanReadSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLeanRead {
    pub id: String,
    /// The base branch; without one it is `main`, `master`, `develop` or the current branch.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub base: Option<String>,
}

impl Validate for RepositoryLeanRead {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.base.as_deref().map_or(Ok(()), validate_branch_name)
    }
}

/// The three steps of Lean Branching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryLeanActionKind {
    Start,
    Sync,
    Finish,
}

impl RepositoryLeanActionKind {
    /// The contract's spelling, which the operation's title shows.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Sync => "sync",
            Self::Finish => "finish",
        }
    }
}

/// `repositoryLeanActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLeanAction {
    pub id: String,
    pub kind: RepositoryLeanActionKind,
    pub base: String,
    /// The new branch, for *Start* only.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    /// The `snapshot` of the context the user acted on.
    pub snapshot: String,
}

impl Validate for RepositoryLeanAction {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        validate_branch_name(&self.base)?;
        self.name.as_deref().map_or(Ok(()), validate_branch_name)?;
        check(is_snapshot(&self.snapshot), "snapshot")?;
        check(
            (self.kind == RepositoryLeanActionKind::Start) == self.name.is_some(),
            "Only Start requires a new branch name.",
        )
    }
}

/// `repositoryLeanContextSchema`. Each `reason` says why that step cannot run, or is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLeanContext {
    pub repository_id: String,
    pub branches: Vec<String>,
    pub current: Option<String>,
    pub base: Option<String>,
    pub base_target: Option<String>,
    /// Where a new branch starts: the base, or its upstream when that is ahead.
    pub start_target: Option<String>,
    /// The full name of the current branch's upstream.
    pub upstream: Option<String>,
    /// Commits on the current branch since the base; 0 when it does not contain the base.
    pub commit_count: u64,
    pub start_reason: Option<String>,
    pub sync_reason: Option<String>,
    pub finish_reason: Option<String>,
    /// Compare-and-swap token over the references, the upstream commits and Recovery.
    pub snapshot: String,
}

/// The context together with what it was derived from.
struct LeanState {
    value: RepositoryLeanContext,
    refs: RepositoryReferenceContext,
    base: Option<RepositoryBranch>,
    current: Option<RepositoryBranch>,
    upstreams: Upstreams,
}

/// The commit of each configured upstream, `None` for one that no longer exists, in reading order.
struct Upstreams(Vec<(String, Option<String>)>);

impl Upstreams {
    /// `None`: not configured. `Some(None)`: configured but missing.
    fn of(&self, branch: Option<&RepositoryBranch>) -> Option<Option<&str>> {
        self.get(branch?.upstream_full_name.as_deref()?)
    }

    fn get(&self, full_name: &str) -> Option<Option<&str>> {
        self.0
            .iter()
            .find(|(name, _)| name == full_name)
            .map(|(_, commit)| commit.as_deref())
    }
}

async fn read(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<String> {
    let result = runner
        .run(
            &args,
            RunOptions::new(cwd)
                .timeout_ms(READ_TIMEOUT_MS)
                .max_output_bytes(READ_OUTPUT_LIMIT),
        )
        .await?;
    Ok(result.text().trim().to_owned())
}

/// Like [`read`], where exit status 1 is Git's "no". Every other failure stays an error.
async fn read_optional(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Option<String>> {
    match read(runner, cwd, args).await {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The worktree as reference actions take it, with `HEAD` read now.
async fn reference_input(runner: &dyn GitRun, input: &LeanInput) -> Result<ReferenceContextInput> {
    let name = read_optional(
        runner,
        &input.cwd,
        git_args!["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .await?;
    let commit = read_optional(
        runner,
        &input.cwd,
        git_args!["rev-parse", "--verify", "--quiet", "HEAD"],
    )
    .await?;
    Ok(ReferenceContextInput {
        repository_id: input.repository_id.clone(),
        cwd: input.cwd.clone(),
        git_dir: input.git_dir.clone(),
        worktree_path: input.worktree_path.clone(),
        head: RepositoryHead::from_parts(name, commit),
    })
}

async fn references(runner: &dyn GitRun, input: &LeanInput) -> Result<RepositoryReferenceContext> {
    let context = reference_input(runner, input).await?;
    read_reference_context(runner, &context, ReferencePurpose::Display).await
}

async fn is_ancestor(runner: &dyn GitRun, cwd: &Path, older: &str, newer: &str) -> Result<bool> {
    let answer = read_optional(runner, cwd, git_args!["merge-base", "--is-ancestor", older, newer]).await?;
    Ok(answer.is_some())
}

async fn read_state(runner: &dyn GitRun, input: &LeanInput, base: Option<&str>) -> Result<LeanState> {
    let cwd = input.cwd.as_path();
    let refs = references(runner, input).await?;
    let named = |name: &str| refs.branches.iter().find(|branch| branch.name == name);
    let current = refs.branches.iter().find(|branch| branch.is_head).cloned();
    let base = match base {
        Some(base) => named(base).cloned(),
        None => ["main", "master", "develop"]
            .into_iter()
            .find_map(named)
            .or(current.as_ref())
            .cloned(),
    };

    let mut upstreams = Upstreams(Vec::new());
    for branch in [&base, &current].into_iter().flatten() {
        if let Some(upstream) = &branch.upstream_full_name {
            if upstreams.get(upstream).is_none() {
                let commit = read_optional(
                    runner,
                    cwd,
                    git_args!["rev-parse", "--verify", "--quiet", format!("{upstream}^{{commit}}")],
                )
                .await?;
                upstreams.0.push((upstream.clone(), commit));
            }
        }
    }
    let recovery = read_recovery(
        runner,
        RecoveryContext {
            id: &input.repository_id,
            cwd,
            git_dir: &input.git_dir,
            head: &refs.head,
        },
    )
    .await?;

    let reason = if refs.head.state != HeadState::Branch || current.is_none() {
        Some("Check out a branch with a commit first.")
    } else if refs.pending_operation.is_some() || recovery.copies.iter().any(|copy| copy.pending) {
        Some("Finish or abort the pending operation in Recovery first.")
    } else if refs.dirty || refs.untracked_count > 0 || refs.conflicted_count > 0 {
        Some("Commit or stash local changes, including untracked files, first.")
    } else if base.is_none() {
        Some("Select an existing local base branch.")
    } else {
        None
    };

    let mut start_target = base.as_ref().map(|branch| branch.target.clone());
    let mut base_reason = None;
    let base_upstream = upstreams.of(base.as_ref());
    match (&base, base_upstream) {
        (_, Some(None)) => {
            base_reason = Some("The base upstream is missing. Fetch or repair its tracking configuration first.");
        }
        (Some(base), Some(Some(upstream))) if base.target != upstream => {
            if is_ancestor(runner, cwd, &base.target, upstream).await? {
                start_target = Some(upstream.to_owned());
            } else if !is_ancestor(runner, cwd, upstream, &base.target).await? {
                base_reason = Some("The base and its upstream have diverged. Reconcile them first.");
            }
        }
        _ => {}
    }
    let current_upstream = upstreams.of(current.as_ref());
    let mut includes_base = false;
    let mut commit_count = 0;
    if let (Some(base), Some(current)) = (&base, &current) {
        includes_base = is_ancestor(runner, cwd, &base.target, &current.target).await?;
        if includes_base {
            let count = read(
                runner,
                cwd,
                git_args!["rev-list", "--count", format!("{}..{}", base.target, current.target)],
            )
            .await?;
            commit_count = count
                .parse()
                .map_err(|_| Error::internal("Git returned an invalid commit count."))?;
        }
    }

    let on_base = base.as_ref().map(|branch| &branch.name) == current.as_ref().map(|branch| &branch.name);
    let sync_reason = reason.or(if on_base { None } else { base_reason }).or_else(|| {
        (current_upstream == Some(None)).then_some("The current upstream is missing. Fetch or repair tracking first.")
    });
    let finish_reason = reason.or(base_reason).or_else(|| {
        if on_base {
            Some("The base branch cannot be finished into itself.")
        } else if base.as_ref().is_some_and(|branch| branch.worktree_path.is_some()) {
            Some("The base is checked out in another worktree.")
        } else if base_upstream
            .flatten()
            .is_some_and(|upstream| base.as_ref().is_none_or(|branch| branch.target != upstream))
        {
            Some("Synchronize the base with its upstream before finishing.")
        } else if !includes_base {
            Some("Sync this branch with the base before finishing.")
        } else if commit_count == 0 {
            Some("This branch has no commits to finish.")
        } else {
            None
        }
    });

    let upstream_commits: Map<String, Value> = upstreams
        .0
        .iter()
        .map(|(name, commit)| (name.clone(), json!(commit)))
        .collect();
    let token = json!([
        refs.snapshot,
        base.as_ref().map(|branch| &branch.name),
        upstream_commits,
        reason,
        recovery.snapshot
    ]);
    let value = conforming(RepositoryLeanContext {
        repository_id: input.repository_id.clone(),
        branches: refs.branches.iter().map(|branch| branch.name.clone()).collect(),
        current: current.as_ref().map(|branch| branch.name.clone()),
        base: base.as_ref().map(|branch| branch.name.clone()),
        base_target: base.as_ref().map(|branch| branch.target.clone()),
        start_target,
        upstream: current.as_ref().and_then(|branch| branch.upstream_full_name.clone()),
        commit_count,
        start_reason: reason.or(base_reason).map(str::to_owned),
        sync_reason: sync_reason.map(str::to_owned),
        finish_reason: finish_reason.map(str::to_owned),
        snapshot: hex::encode(Sha256::digest(token.to_string())),
    })?;
    Ok(LeanState {
        value,
        refs,
        base,
        current,
        upstreams,
    })
}

/// Refuses a context the renderer's schema would reject, here where the cause is known.
fn conforming(context: RepositoryLeanContext) -> Result<RepositoryLeanContext> {
    let within = |value: &Option<String>| value.as_deref().is_none_or(|value| contract_len(value) <= NAME_LIMIT);
    let identified = |value: &Option<String>| value.as_deref().is_none_or(is_object_id);
    let acceptable = is_repository_id(&context.repository_id)
        && context.branches.len() <= BRANCH_COUNT_LIMIT
        && context
            .branches
            .iter()
            .all(|name| (1..=NAME_LIMIT).contains(&contract_len(name)))
        && within(&context.current)
        && within(&context.base)
        && within(&context.upstream)
        && identified(&context.base_target)
        && identified(&context.start_target);
    if acceptable {
        Ok(context)
    } else {
        Err(Error::internal("A Lean Branching context is outside the IPC contract."))
    }
}

/// What the Lean Branching dialog shows: the branches, the chosen base, and why each step can or
/// cannot run. Read only. `base` is a local branch name; without one it is the first of `main`,
/// `master` and `develop` that exists, else the current branch.
pub async fn read_lean_context(
    runner: &dyn GitRun,
    input: &LeanInput,
    base: Option<&str>,
) -> Result<RepositoryLeanContext> {
    Ok(read_state(runner, input, base).await?.value)
}

fn check_cancelled(handle: &OperationHandle) -> Result<()> {
    if handle.is_cancelled() {
        return Err(GitError::Cancelled.into());
    }
    Ok(())
}

/// Runs a rebase the way Sync promises it: only this branch moves, commits are replayed one by one,
/// and configuration that would rewrite dependent branches, fold fixups or keep merges is off.
struct ReplayRunner<'a> {
    inner: &'a dyn GitRun,
    handle: &'a OperationHandle,
}

#[async_trait]
impl GitRun for ReplayRunner<'_> {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.first().map(String::as_str) != Some("rebase") {
            return self.inner.run(args, options).await;
        }
        let mut command = git_args!["-c", "rebase.updateRefs=false", "-c", "rebase.autoSquash=false"];
        command.extend_from_slice(args);
        command.push("--no-rebase-merges".to_owned());
        self.handle.set_command(&quoted_command(&command));
        self.inner.run(&command, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// How Sync and Finish bring one reference into the current branch.
enum Integration {
    Rebase,
    Merge(RepositoryMergeMode),
}

/// One running Lean Branching action.
struct LeanRun<'a> {
    runner: &'a dyn GitRun,
    input: &'a LeanInput,
    handle: &'a OperationHandle,
}

impl LeanRun<'_> {
    /// A checkout through the reference service, against the listing `refs`.
    async fn reference_action(
        &self,
        refs: &RepositoryReferenceContext,
        action: RepositoryReferenceAction,
    ) -> Result<OperationOutcome> {
        let handle = self.handle.clone();
        let on_command: CommandCallback = Arc::new(move |args| handle.set_command(&quoted_command(args)));
        let context = ReferenceContextInput {
            repository_id: self.input.repository_id.clone(),
            cwd: self.input.cwd.clone(),
            git_dir: self.input.git_dir.clone(),
            worktree_path: self.input.worktree_path.clone(),
            head: refs.head.clone(),
        };
        let request = ReferenceActionInput {
            on_command: Some(on_command),
            cancel: Some(self.handle.cancel.clone()),
            ..ReferenceActionInput::new(context, action, refs.snapshot.as_str())
        };
        let result = apply_reference_action(self.runner, &request).await?;
        Ok(if result.is_applied() {
            OperationOutcome::succeeded(result.message(), result.output())
        } else {
            OperationOutcome::failed(result.message(), result.output())
        })
    }

    async fn integrate(&self, source: &str, integration: Integration) -> Result<OperationOutcome> {
        check_cancelled(self.handle)?;
        let context = reference_input(self.runner, self.input).await?;
        let refs = read_reference_context(self.runner, &context, ReferencePurpose::Display).await?;
        let source_full_name = source.to_owned();
        let action = match integration {
            Integration::Merge(mode) => RepositoryMergeRebaseAction::Merge {
                mode: Some(mode),
                source_full_name,
                source_commit_id: None,
                snapshot: refs.snapshot,
                autostash: false,
                changes_snapshot: None,
            },
            Integration::Rebase => RepositoryMergeRebaseAction::Rebase {
                source_full_name,
                source_commit_id: None,
                snapshot: refs.snapshot,
                autostash: false,
                changes_snapshot: None,
            },
        };
        let replay = ReplayRunner {
            inner: self.runner,
            handle: self.handle,
        };
        run_merge_rebase(&replay, &context, &action, self.handle).await
    }

    async fn sync(
        &self,
        before: &LeanState,
        base: &RepositoryBranch,
        current: &RepositoryBranch,
    ) -> Result<OperationOutcome> {
        let cwd = self.input.cwd.as_path();
        let mut targets: Vec<&str> = current.upstream_full_name.as_deref().into_iter().collect();
        if current.name != base.name {
            let target = if before.value.start_target.as_deref() == Some(base.target.as_str()) {
                Some(base.full_name.as_str())
            } else {
                base.upstream_full_name.as_deref()
            };
            targets.extend(target.filter(|target| !targets.contains(target)));
        }
        for target in targets {
            let commit = read(
                self.runner,
                cwd,
                git_args!["rev-parse", "--verify", format!("{target}^{{commit}}")],
            )
            .await?;
            let expected = if target == base.full_name {
                Some(base.target.as_str())
            } else {
                before.upstreams.get(target).flatten()
            };
            if expected != Some(commit.as_str()) {
                return Err(StaleReferenceSnapshotError.into());
            }
            let head = read(self.runner, cwd, git_args!["rev-parse", "--verify", "HEAD"]).await?;
            if is_ancestor(self.runner, cwd, &commit, &head).await? {
                continue;
            }
            let result = self.integrate(target, Integration::Rebase).await?;
            self.handle.append_output(&result.output);
            if !result.succeeded {
                return Ok(result);
            }
        }
        Ok(OperationOutcome::succeeded(
            "Branch synchronized. Remote refs were not changed; review any push separately.",
            "",
        ))
    }

    async fn finish(
        &self,
        before: &LeanState,
        base: &RepositoryBranch,
        current: &RepositoryBranch,
    ) -> Result<OperationOutcome> {
        let checkout = self
            .reference_action(
                &before.refs,
                RepositoryReferenceAction::CheckoutBranch {
                    full_name: base.full_name.clone(),
                    local_changes: None,
                    changes_snapshot: None,
                },
            )
            .await?;
        if !checkout.succeeded {
            return Ok(checkout);
        }
        let after = references(self.runner, self.input).await?;
        let topic = after
            .branches
            .iter()
            .find(|branch| branch.full_name == current.full_name);
        if after.head.name.as_deref() != Some(base.name.as_str())
            || after.head.commit.as_deref() != Some(base.target.as_str())
            || topic.map(|branch| &branch.target) != Some(&current.target)
        {
            return Err(StaleReferenceSnapshotError.into());
        }
        let mode = if before.value.commit_count == 1 {
            RepositoryMergeMode::Default
        } else {
            RepositoryMergeMode::NoFf
        };
        let mut result = self.integrate(&current.full_name, Integration::Merge(mode)).await?;
        if result.succeeded {
            result.message = "Branch finished into the base. The topic branch was retained.".to_owned();
        }
        Ok(result)
    }
}

/// Performs one step, after reading the state again and comparing its token with the reviewed one.
///
/// Called under the common-directory mutation queue. The reference, merge/rebase and recovery
/// services own replay and recovery: a Sync that stops on conflicts leaves an ordinary rebase for
/// Recovery, and Sync can be run again after it.
///
/// `Err`: [`StaleReferenceSnapshotError`] when anything reviewed moved, a cancellation noticed
/// between commands, and failures to read the repository. A step that cannot run is a failed
/// outcome with its reason.
pub async fn run_lean_action(
    runner: &dyn GitRun,
    input: &LeanInput,
    action: &RepositoryLeanAction,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let before = read_state(runner, input, Some(&action.base)).await?;
    check_cancelled(handle)?;
    if action.snapshot != before.value.snapshot {
        return Err(StaleReferenceSnapshotError.into());
    }
    let reason = match action.kind {
        RepositoryLeanActionKind::Start => &before.value.start_reason,
        RepositoryLeanActionKind::Sync => &before.value.sync_reason,
        RepositoryLeanActionKind::Finish => &before.value.finish_reason,
    };
    if let Some(reason) = reason {
        return Ok(OperationOutcome::failed(reason, "").reason(FailureReason::Other));
    }
    let (Some(base), Some(current), Some(start_target)) = (&before.base, &before.current, &before.value.start_target)
    else {
        return Err(Error::internal(
            "A Lean Branching step was allowed without a base or a current branch.",
        ));
    };
    let run = LeanRun { runner, input, handle };
    match action.kind {
        RepositoryLeanActionKind::Start => {
            let Some(name) = action.name.clone() else {
                return Err(Error::internal("Only Start requires a new branch name."));
            };
            run.reference_action(
                &before.refs,
                RepositoryReferenceAction::CreateBranch {
                    local_changes: None,
                    changes_snapshot: None,
                    name,
                    start_point: RepositoryReferenceStartPoint::Commit {
                        commit_id: start_target.clone(),
                    },
                    checkout: true,
                    tracking: RepositoryReferenceTracking::NoTrack,
                },
            )
            .await
        }
        RepositoryLeanActionKind::Sync => run.sync(&before, base, current).await,
        RepositoryLeanActionKind::Finish => run.finish(&before, base, current).await,
    }
}
