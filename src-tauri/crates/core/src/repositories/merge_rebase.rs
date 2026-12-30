//! Merges a chosen reference into the current branch, or rebases the current branch on it.
//!
//! The request names what the user reviewed: the token of the reference listing, the commit the
//! source pointed at, and, when local changes are to be stashed, the token of that preview. All of
//! it is read again before Git changes anything, so a branch that moved in the meantime is refused
//! rather than integrated unseen.
//!
//! One Git command does the work and no editor can open. Conflicts are a failed operation that
//! leaves Git's sequencer in place: Recovery continues, skips or aborts it from there. They are
//! never reported as a completed merge or rebase.
//!
//! How the command ended is read from the repository, never from Git's wording: hooks print into
//! the same output. A merge that did not finish and left no state Recovery could abort is rolled
//! back, because committing what it staged would silently lose the merged parent.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::dto::{FailureReason, HeadState};
use crate::error::GitError;
use crate::git::{GitRun, RunOptions};
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_snapshot, len_between, Validate, Validation};
use crate::operations::{OperationHandle, OperationOutcome};
use crate::repositories::files_in_the_way::{refuse_overwriting_ignored, Incoming};
use crate::repositories::history_operation::{keep_hidden_edits, Threat};
use crate::repositories::integration_preview::{
    preview_integration, IntegrationKind, IntegrationPreviewInput, IntegrationPreviewState,
    RepositoryIntegrationPreview,
};
use crate::repositories::interactive_rebase::{
    conflicts_were_reused, finish_without_dependent_branches, REUSED_RESOLUTIONS,
};
use crate::repositories::network::display_output;
use crate::repositories::pending_operation::{detect_pending_operation, RepositoryCommitPendingOperation};
use crate::repositories::recovery::{
    with_local_changes, ChangesKeptInRecovery, LocalChangesInput, RecoveryContext, RepositoryLocalChangesPolicy,
};
use crate::repositories::reference::{
    read_reference_context, ReferenceContextInput, ReferencePurpose, RepositoryReferenceContext,
    StaleReferenceSnapshotError,
};
use crate::repositories::staging::shown_paths;
use crate::repositories::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeCounts, RepositoryWorkingChanges,
};
use crate::{git_args, Error, Result};

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;

const MERGE_REBASE_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const MERGE_REBASE_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// Rolling back rewrites the files the merge wrote.
const ROLLBACK_TIMEOUT_MS: u64 = 120_000;
const READ_TIMEOUT_MS: u64 = 15_000;
const READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// The longest full reference name the contract carries, in code points.
const SOURCE_NAME_LIMIT: usize = 32_768;

/// How a merge ends. An absent mode in a request means [`RepositoryMergeMode::Default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryMergeMode {
    /// Fast-forward when possible, whatever `merge.ff` says; otherwise a merge commit.
    #[default]
    Default,
    /// Always a merge commit.
    NoFf,
    /// Stage the combined change and pause; the commit then has one parent.
    Squash,
    /// Fast-forward when possible; otherwise stage the merge and pause before its commit.
    NoCommit,
}

/// Which of the two operations a preview or an action is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeRebaseKind {
    Merge,
    Rebase,
}

/// `repositoryMergeRebaseActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryMergeRebaseAction {
    Merge {
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        mode: Option<RepositoryMergeMode>,
        source_full_name: String,
        /// The commit the reviewed preview was computed for.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        source_commit_id: Option<String>,
        /// The `snapshot` of the reference listing the user acted on.
        snapshot: String,
        /// Save local changes first and reapply them afterwards; without it they are a refusal.
        autostash: bool,
        /// The `snapshot` of the local-changes preview; required with `autostash`.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
    Rebase {
        source_full_name: String,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        source_commit_id: Option<String>,
        snapshot: String,
        autostash: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
}

impl RepositoryMergeRebaseAction {
    pub fn kind(&self) -> MergeRebaseKind {
        match self {
            Self::Merge { .. } => MergeRebaseKind::Merge,
            Self::Rebase { .. } => MergeRebaseKind::Rebase,
        }
    }

    pub fn source_full_name(&self) -> &str {
        match self {
            Self::Merge { source_full_name, .. } | Self::Rebase { source_full_name, .. } => source_full_name,
        }
    }

    pub fn source_commit_id(&self) -> Option<&str> {
        match self {
            Self::Merge { source_commit_id, .. } | Self::Rebase { source_commit_id, .. } => source_commit_id.as_deref(),
        }
    }

    pub fn snapshot(&self) -> &str {
        match self {
            Self::Merge { snapshot, .. } | Self::Rebase { snapshot, .. } => snapshot,
        }
    }

    pub fn autostash(&self) -> bool {
        match self {
            Self::Merge { autostash, .. } | Self::Rebase { autostash, .. } => *autostash,
        }
    }

    pub fn changes_snapshot(&self) -> Option<&str> {
        match self {
            Self::Merge { changes_snapshot, .. } | Self::Rebase { changes_snapshot, .. } => changes_snapshot.as_deref(),
        }
    }
}

/// `repositoryMergeSourceSchema`: a full branch, tag or remote-tracking name.
fn validate_source(value: &str) -> Validation {
    len_between(value, 1, SOURCE_NAME_LIMIT, "merge source")?;
    check(
        ["refs/heads/", "refs/tags/", "refs/remotes/"]
            .iter()
            .any(|prefix| value.starts_with(prefix)),
        "Choose a branch, tag, or remote-tracking branch from the repository.",
    )?;
    check(
        !value.chars().any(|character| character.is_ascii_control()),
        "A reference cannot contain control characters.",
    )
}

impl Validate for RepositoryMergeRebaseAction {
    fn validate(&self) -> Validation {
        validate_source(self.source_full_name())?;
        if let Some(commit) = self.source_commit_id() {
            check(is_object_id(commit), "source commit")?;
        }
        check(is_snapshot(self.snapshot()), "reference snapshot")?;
        if let Some(snapshot) = self.changes_snapshot() {
            check(is_snapshot(snapshot), "local changes snapshot")?;
        }
        check(
            !self.autostash() || self.changes_snapshot().is_some(),
            "Stashing local changes requires a working-tree snapshot.",
        )
    }
}

/// `repositoryMergeRebaseRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryMergeRebaseRequest {
    pub id: String,
    pub action: RepositoryMergeRebaseAction,
}

impl Validate for RepositoryMergeRebaseRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()
    }
}

/// `repositoryMergeRebasePreviewRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryMergeRebasePreviewRequest {
    pub id: String,
    pub kind: MergeRebaseKind,
    pub source_full_name: String,
}

impl Validate for RepositoryMergeRebasePreviewRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        validate_source(&self.source_full_name)
    }
}

/// `repositoryMergeRebasePreviewSchema`: the predicted outcome, and the two values that tie a
/// following request to what was predicted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryMergeRebasePreview {
    pub state: IntegrationPreviewState,
    pub message: String,
    pub source_commit_id: String,
    pub snapshot: String,
}

/// The request cannot be carried out as it stands. The facade recognises it with
/// `error.downcast_ref::<MergeRebaseRequestError>()` and answers `OPERATION_FAILED` with this
/// message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct MergeRebaseRequestError {
    pub message: String,
}

impl MergeRebaseRequestError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<MergeRebaseRequestError> for Error {
    fn from(error: MergeRebaseRequestError) -> Self {
        Error::other(error)
    }
}

/// Carries a failed outcome out of [`with_local_changes`] as an error, which puts the saved changes
/// back if nothing happened and otherwise keeps them for Recovery.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct MergeRebaseStopped {
    message: String,
    output: String,
    reason: FailureReason,
}

struct MergeRebasePlan<'a> {
    args: Vec<String>,
    source_commit: &'a str,
    source_label: &'a str,
    current_label: &'a str,
    title: String,
    /// The command as the activity list shows it, each argument quoted.
    command: String,
}

/// Revalidates the selected source and current branch, then runs one ordinary merge or rebase. A
/// conflict is deliberately returned as a failed operation while Git's sequencer remains visible
/// to Recovery; it is never treated as a completed mutation.
///
/// Runs inside the common-repository mutation queue. `context.head` is `HEAD` as just read.
///
/// `Err`: [`StaleReferenceSnapshotError`] when a reference moved, [`MergeRebaseRequestError`] when
/// the request makes no sense here, the errors of [`with_local_changes`], and failures of Git that
/// are not a verdict on the merge (a process that cannot start, output beyond its budget).
/// Conflicts, refusals because of local changes, cancellation, a timeout and every other non-zero
/// exit of the merge or rebase are a failed outcome with its reason. A completed merge or rebase
/// whose saved changes could not be put back is a success whose message says so.
pub async fn run_merge_rebase(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    action: &RepositoryMergeRebaseAction,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let context = read_reference_context(runner, input, ReferencePurpose::Display).await?;
    if context.snapshot != action.snapshot() {
        return Err(StaleReferenceSnapshotError.into());
    }
    if let Some(pending) = context.pending_operation {
        return Err(MergeRebaseRequestError::new(format!(
            "Finish or abort the {} before starting another operation.",
            pending.as_str()
        ))
        .into());
    }
    let (HeadState::Branch, Some(current_label), Some(current_commit)) =
        (context.head.state, &context.head.name, &context.head.commit)
    else {
        return Err(
            MergeRebaseRequestError::new("Check out a branch with a commit before merging or rebasing.").into(),
        );
    };

    let source_commit = resolve_source_commit(runner, &input.cwd, &context, action.source_full_name()).await?;
    if action
        .source_commit_id()
        .is_some_and(|reviewed| reviewed != source_commit)
    {
        return Err(StaleReferenceSnapshotError.into());
    }
    let source_label = display_reference(action.source_full_name());
    if action.source_full_name() == format!("refs/heads/{current_label}") {
        return Err(MergeRebaseRequestError::new(format!("'{source_label}' is already the current branch.")).into());
    }
    if action.kind() == MergeRebaseKind::Rebase && source_commit == *current_commit {
        return Err(
            MergeRebaseRequestError::new(format!("'{source_label}' already contains '{current_label}'.")).into(),
        );
    }

    let plan = create_plan(action, &source_commit, source_label, current_label);
    let changes = read_changes(runner, input).await?;
    let has_changes = changes.has_changed_files();
    if changes.counts.conflicted > 0 {
        return Ok(
            OperationOutcome::failed("Resolve the existing conflicted files before merging or rebasing.", "")
                .reason(FailureReason::Conflict),
        );
    }
    if has_changes && !action.autostash() {
        return Ok(OperationOutcome::failed(
            "Local changes would be overwritten. Choose Stash and reapply, or commit them first.",
            "",
        )
        .reason(FailureReason::LocalChanges));
    }
    let (incoming, what) = match action.kind() {
        MergeRebaseKind::Merge => (Incoming::Merge(&source_commit), "the merge"),
        MergeRebaseKind::Rebase => (Incoming::Rebase(&source_commit), "the rebase"),
    };
    if let Some(refusal) = refuse_overwriting_ignored(runner, &input.cwd, incoming, what).await? {
        return Ok(OperationOutcome::failed(refusal, "").reason(FailureReason::LocalChanges));
    }

    // Set once Git has done the work, so a later error is known to come from putting the saved
    // changes back.
    let completed: OnceLock<OperationOutcome> = OnceLock::new();
    let result = with_local_changes(
        runner,
        RecoveryContext {
            id: &input.repository_id,
            cwd: &input.cwd,
            git_dir: &input.git_dir,
            head: &input.head,
        },
        LocalChangesInput {
            policy: if action.autostash() {
                RepositoryLocalChangesPolicy::Stash
            } else {
                RepositoryLocalChangesPolicy::Keep
            },
            expected: action.changes_snapshot(),
            title: &plan.title,
            cancel: Some(&handle.cancel),
        },
        || async {
            let outcome = run_plan(runner, input, action, &plan, handle).await?;
            if action.autostash() && has_changes && !outcome.succeeded {
                return Err(Error::other(MergeRebaseStopped {
                    message: outcome.message,
                    output: outcome.output,
                    reason: outcome.failure_reason.unwrap_or(FailureReason::Other),
                }));
            }
            if outcome.succeeded {
                let _ = completed.set(outcome.clone());
            }
            Ok(outcome)
        },
        None,
    )
    .await;
    let error = match result {
        Ok(outcome) => return Ok(outcome),
        Err(error) => error,
    };
    let (cause, kept) = ChangesKeptInRecovery::cause(&error);
    if let Some(stopped) = cause.downcast_ref::<MergeRebaseStopped>() {
        let mut message = stopped.message.clone();
        if kept {
            message.push_str(" The saved changes are available in Recovery.");
        }
        return Ok(OperationOutcome::failed(message, &stopped.output).reason(stopped.reason));
    }
    match completed.into_inner() {
        Some(done) => Ok(not_reapplied(done, &error)),
        None => {
            let what = match action.kind() {
                MergeRebaseKind::Merge => "The merge",
                MergeRebaseKind::Rebase => "The rebase",
            };
            Err(ChangesKeptInRecovery::explain(error, what))
        }
    }
}

/// The outcome of completed work whose saved changes could not be put back. The merge or rebase the
/// operation is named after was done, so it succeeded; the message says where the saved changes are.
fn not_reapplied(done: OperationOutcome, error: &Error) -> OperationOutcome {
    let cause = match (error.as_expected(), error.git_command()) {
        (Some(expected), _) => expected.message.clone(),
        (None, Some(command)) => display_output(&command.stdout, &command.stderr),
        // Anything else is an internal detail, which must not be shown.
        (None, None) => String::new(),
    };
    OperationOutcome::succeeded(
        format!(
            "{} The saved changes could not be fully reapplied and are kept in Recovery.",
            done.message
        ),
        joined(&[&done.output, &cause], "\n"),
    )
}

fn joined(parts: &[&str], separator: &str) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(separator)
}

async fn read_changes(runner: &dyn GitRun, input: &ReferenceContextInput) -> Result<RepositoryWorkingChanges> {
    read_working_changes(
        runner,
        ReadWorkingChangesInput {
            repository_id: input.repository_id.clone(),
            cwd: input.cwd.clone(),
            include_untracked: true,
            include_ignored: false,
            cancel: None,
        },
    )
    .await
}

/// Where the worktree stands, read right before and right after the command.
struct Position {
    head: String,
    counts: RepositoryWorkingChangeCounts,
    /// The files that are changed but not staged, untracked ones included.
    unstaged: Vec<String>,
}

async fn read_position(runner: &dyn GitRun, input: &ReferenceContextInput) -> Result<Position> {
    let head = read_line(runner, &input.cwd, &git_args!["rev-parse", "--verify", "HEAD"]).await?;
    let changes = read_changes(runner, input).await?;
    let unstaged = changes.unstaged.into_iter().chain(changes.untracked);
    Ok(Position {
        head,
        counts: changes.counts,
        unstaged: unstaged.map(|change| change.path).collect(),
    })
}

async fn read_line(runner: &dyn GitRun, cwd: &Path, args: &[String]) -> Result<String> {
    let options = RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(READ_OUTPUT_LIMIT);
    Ok(runner.run(args, options).await?.text().trim().to_owned())
}

/// Runs the one Git command and describes how it ended.
async fn run_plan(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    action: &RepositoryMergeRebaseAction,
    plan: &MergeRebasePlan<'_>,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let before = read_position(runner, input).await?;
    handle.set_command(&plan.command);
    // Merge uses --no-edit and rebase must not open an arbitrary editor while the job is owned by
    // the application. The runner also applies this policy to all Git work.
    let options = RunOptions::new(&input.cwd)
        .timeout_ms(MERGE_REBASE_TIMEOUT_MS)
        .max_output_bytes(MERGE_REBASE_OUTPUT_LIMIT)
        .cancel(Some(handle.cancel.clone()))
        .env("GIT_EDITOR", ":")
        .env("GIT_SEQUENCE_EDITOR", ":");
    // A merge that Git refuses is taken back with a hard reset, which also replaces edits in files
    // the merge has nothing to do with. A rebase does such merges with `rebase.rebaseMerges`.
    let threat = match action.kind() {
        MergeRebaseKind::Merge => Threat::Merge,
        MergeRebaseKind::Rebase => Threat::Reset,
    };
    let kept = keep_hidden_edits(runner, &input.cwd, &input.git_dir, threat).await?;
    let result = runner.run(&plan.args, options).await;
    let result = match kept.put_back(runner).await.explain(result) {
        Ok(result) => result,
        Err(error) => return command_failure(runner, input, action, plan, &before, error).await,
    };
    // The work is done. Failing to read what it left must not report it as failed.
    let after = read_position(runner, input).await.ok();
    let pending = detect_pending_operation(&input.git_dir).await.unwrap_or(None);
    let message = completed_message(action, plan, &before, after.as_ref(), pending);
    Ok(OperationOutcome::succeeded(
        message,
        display_output(&result.stdout, &result.stderr),
    ))
}

/// What a command that exited with success did, judged by the repository before and after it.
fn completed_message(
    action: &RepositoryMergeRebaseAction,
    plan: &MergeRebasePlan<'_>,
    before: &Position,
    after: Option<&Position>,
    pending: Option<RepositoryCommitPendingOperation>,
) -> String {
    let MergeRebasePlan {
        source_label,
        current_label,
        ..
    } = plan;
    let head_stayed = after.is_some_and(|after| after.head == before.head);
    let nothing_staged = after.is_some_and(|after| after.counts.staged == before.counts.staged);
    let up_to_date = || format!("'{current_label}' is already up to date with '{source_label}'.");
    let RepositoryMergeRebaseAction::Merge { mode, .. } = action else {
        return if head_stayed {
            up_to_date()
        } else {
            format!("Rebased '{current_label}' on '{source_label}'.")
        };
    };
    match mode.unwrap_or_default() {
        RepositoryMergeMode::Squash if pending == Some(RepositoryCommitPendingOperation::Squash) => {
            if nothing_staged {
                // Both sides made the same changes. Git still prepared a message for a commit.
                "The selected source has no squash changes to apply. Abort the pending squash in Recovery.".to_owned()
            } else {
                "Squash changes are staged. Review the generated message and choose Squash in Local Changes.".to_owned()
            }
        }
        RepositoryMergeMode::NoCommit if pending == Some(RepositoryCommitPendingOperation::Merge) => {
            "Merge changes are staged. Review the generated message and Commit in Local Changes.".to_owned()
        }
        _ if head_stayed && nothing_staged && pending.is_none() => up_to_date(),
        RepositoryMergeMode::Squash => "The selected source has no squash changes to apply.".to_owned(),
        RepositoryMergeMode::NoCommit => "Fast-forward completed.".to_owned(),
        RepositoryMergeMode::Default | RepositoryMergeMode::NoFf => {
            format!("Merged '{source_label}' into '{current_label}'.")
        }
    }
}

/// Predicts the merge or rebase without changing anything. The returned `snapshot` and
/// `source_commit_id` go into the request that follows.
pub async fn read_merge_rebase_preview(
    runner: &dyn GitRun,
    context: &ReferenceContextInput,
    request: &RepositoryMergeRebasePreviewRequest,
) -> Result<RepositoryMergeRebasePreview> {
    let reference = read_reference_context(runner, context, ReferencePurpose::Display).await?;
    let source_commit_id = resolve_source_commit(runner, &context.cwd, &reference, &request.source_full_name).await?;
    let prediction = match &reference.head.commit {
        Some(head) if reference.pending_operation.is_none() => {
            preview_integration(
                runner,
                &context.cwd,
                IntegrationPreviewInput {
                    kind: match request.kind {
                        MergeRebaseKind::Merge => IntegrationKind::Merge,
                        MergeRebaseKind::Rebase => IntegrationKind::Rebase,
                    },
                    head,
                    target: &source_commit_id,
                    parent: None,
                },
            )
            .await
        }
        _ => RepositoryIntegrationPreview {
            state: IntegrationPreviewState::Unknown,
            message: "Finish the current Git operation before starting another.".to_owned(),
        },
    };
    Ok(RepositoryMergeRebasePreview {
        state: prediction.state,
        message: prediction.message,
        source_commit_id,
        snapshot: reference.snapshot,
    })
}

fn create_plan<'a>(
    action: &RepositoryMergeRebaseAction,
    source_commit: &'a str,
    source_label: &'a str,
    current_label: &'a str,
) -> MergeRebasePlan<'a> {
    let (args, title) = match action {
        RepositoryMergeRebaseAction::Merge { mode, .. } => {
            let mode_args: &[&str] = match mode.unwrap_or_default() {
                RepositoryMergeMode::Default => &["--ff"],
                RepositoryMergeMode::NoFf => &["--no-ff"],
                RepositoryMergeMode::Squash => &["--squash"],
                RepositoryMergeMode::NoCommit => &["--ff", "--no-commit"],
            };
            let mut args = git_args!["merge", "--no-edit", "--no-autostash"];
            args.extend(mode_args.iter().map(|&argument| argument.to_owned()));
            args.extend(git_args![
                "-m",
                format!("Merge branch '{source_label}'"),
                "--",
                source_commit
            ]);
            (args, format!("Merge '{source_label}' into '{current_label}'"))
        }
        RepositoryMergeRebaseAction::Rebase { .. } => (
            git_args!["rebase", "--no-autostash", source_commit],
            format!("Rebase '{current_label}' on '{source_label}'"),
        ),
    };
    MergeRebasePlan {
        command: quoted_command(&args),
        args,
        source_commit,
        source_label,
        current_label,
        title,
    }
}

/// `git` followed by each argument in JSON quotes, for the operation's displayed command. The
/// operation record redacts and bounds it.
pub(super) fn quoted_command(args: &[String]) -> String {
    std::iter::once("git".to_owned())
        .chain(
            args.iter()
                .map(|argument| serde_json::Value::from(argument.as_str()).to_string()),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// The commit of a source the listing contains. A remote-tracking branch is listed by name only, so
/// Git resolves it; the name has been matched against the listing before it becomes an argument.
async fn resolve_source_commit(
    runner: &dyn GitRun,
    cwd: &Path,
    context: &RepositoryReferenceContext,
    source_full_name: &str,
) -> Result<String> {
    let branch = context
        .branches
        .iter()
        .find(|branch| branch.full_name == source_full_name)
        .map(|branch| &branch.target);
    let tag = || {
        context
            .tags
            .iter()
            .find(|tag| tag.full_name == source_full_name)
            .map(|tag| &tag.target)
    };
    if let Some(target) = branch.or_else(tag) {
        return source_commit(target);
    }
    let listed = source_full_name
        .strip_prefix("refs/remotes/")
        .is_some_and(|name| !name.is_empty() && context.remote_branches.iter().any(|remote| remote == name));
    if !listed {
        return Err(
            MergeRebaseRequestError::new("That source branch is no longer in the refreshed reference list.").into(),
        );
    }
    let result = runner
        .run(
            &git_args!["rev-parse", "--verify", format!("{source_full_name}^{{commit}}")],
            RunOptions::new(cwd)
                .timeout_ms(READ_TIMEOUT_MS)
                .max_output_bytes(READ_OUTPUT_LIMIT),
        )
        .await;
    match result {
        Ok(result) => source_commit(result.text().trim()),
        Err(error) if error.is_git_command() => {
            Err(MergeRebaseRequestError::new("That source branch no longer resolves to a commit.").into())
        }
        Err(error) => Err(error),
    }
}

/// The one value from the repository that a merge or rebase takes as an argument of its own. Only a
/// full object ID gets that far, so no reference, whatever its name, can be read as an option.
fn source_commit(value: &str) -> Result<String> {
    if is_object_id(value) {
        Ok(value.to_owned())
    } else {
        Err(Error::internal("Git returned an invalid source commit."))
    }
}

/// What a merge or rebase that did not finish means to the user. A process that never started says
/// nothing about the merge and stays an error.
///
/// Only the repository tells whether the command stopped on conflicts: a hook can print the word.
async fn command_failure(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    action: &RepositoryMergeRebaseAction,
    plan: &MergeRebasePlan<'_>,
    before: &Position,
    error: Error,
) -> Result<OperationOutcome> {
    let (message, summary, reason, output) = match &error {
        Error::Git(GitError::Cancelled) => (
            "The merge or rebase was cancelled. Refresh the repository to see what Git changed.",
            "The merge was cancelled.",
            FailureReason::Cancelled,
            String::new(),
        ),
        Error::Git(GitError::Timeout) => (
            "Git stopped responding. Refresh the repository to see what it had already changed.",
            "Git stopped responding.",
            FailureReason::Timeout,
            String::new(),
        ),
        Error::Git(GitError::OutputLimit(_)) => (
            "Git was stopped because it printed too much output. Refresh the repository to see what it had already changed.",
            "Git was stopped because it printed too much output.",
            FailureReason::Other,
            String::new(),
        ),
        Error::Git(GitError::Command(command)) => (
            "Git could not complete the merge or rebase. Its output is shown below.",
            "Git could not complete the merge. Its output is shown below.",
            FailureReason::Other,
            display_output(&command.stdout, &command.stderr),
        ),
        _ => return Err(error),
    };
    let after = read_position(runner, input).await.ok();
    let conflicted = after.as_ref().is_some_and(|after| after.counts.conflicted > 0);
    if error.is_git_command() && conflicted {
        let message = match action.kind() {
            MergeRebaseKind::Merge => {
                "Merge stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery."
            }
            MergeRebaseKind::Rebase => {
                "Rebase stopped with conflicts. Resolve and stage the files, then continue, skip, or abort from Recovery."
            }
        };
        return Ok(OperationOutcome::failed(message, output).reason(FailureReason::Conflict));
    }
    let waits = matches!(detect_pending_operation(&input.git_dir).await, Ok(Some(_)));
    if error.is_git_command() && waits {
        if action.kind() == MergeRebaseKind::Rebase {
            if let Some(note) = finish_without_dependent_branches(runner, &input.cwd, &input.git_dir).await {
                let message = format!("Rebased '{}' on '{}'. {note}", plan.current_label, plan.source_label);
                return Ok(OperationOutcome::succeeded(message, output));
            }
        }
        if conflicts_were_reused(runner, &input.cwd).await {
            let what = match action.kind() {
                MergeRebaseKind::Merge => "Merge",
                MergeRebaseKind::Rebase => "Rebase",
            };
            let message = format!(
                "{what} stopped. {REUSED_RESOLUTIONS} Review them in Local Changes, then continue or abort from Recovery."
            );
            return Ok(OperationOutcome::failed(message, output).reason(FailureReason::Conflict));
        }
    }
    // A rebase records its state before it touches anything, so Recovery can always abort it.
    let left = match (action.kind(), &after) {
        (MergeRebaseKind::Merge, Some(after)) => settle_merge(runner, input, plan, before, after).await,
        _ => None,
    };
    let Some(left) = left else {
        return Ok(OperationOutcome::failed(message, output).reason(reason));
    };
    // The record cuts a long message; the output has all of it.
    let output = joined(&[&output, &left.state, &left.output], "\n");
    Ok(OperationOutcome::failed(format!("{summary} {}", left.state), output).reason(reason))
}

/// What a merge that did not finish left behind, or that nothing of it is left.
struct Settled {
    state: String,
    /// Git's own words when it refused to roll back.
    output: String,
}

/// Rolls back a merge that ended without `MERGE_HEAD` after it had staged the other branch's
/// changes. Git writes `MERGE_HEAD` only after the `pre-merge-commit` hook, and a fast-forward moves
/// the branch only after it wrote the index, so a merge can stop in between. An ordinary commit of
/// that index would hold the merged content without the merged parent.
///
/// `None` when there is nothing to settle: the branch moved, nothing is left, or Recovery can abort
/// the merge. A squash is rolled back too although Recovery could, because it was not completed.
///
/// The rollback is `git reset --merge`, what `git merge --abort` runs. It keeps unstaged edits of
/// files the merge did not touch and all untracked files, and refuses as a whole when a merged file
/// was edited since. But it discards what is staged. That is safe because the index held no changes
/// before the command (local changes were refused or saved), and because it is exactly the merge
/// result now; both are checked here rather than assumed, as other programs can stage files at any
/// time. Unmerged files are never rolled back: Git would overwrite edits in them.
async fn settle_merge(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    plan: &MergeRebasePlan<'_>,
    before: &Position,
    after: &Position,
) -> Option<Settled> {
    let pending = detect_pending_operation(&input.git_dir).await.unwrap_or(None);
    if after.head != before.head || !matches!(pending, None | Some(RepositoryCommitPendingOperation::Squash)) {
        return None;
    }
    let source = plan.source_label;
    if after.counts.staged == before.counts.staged && after.counts.conflicted == before.counts.conflicted {
        let known: HashSet<&String> = before.unstaged.iter().collect();
        let written: Vec<String> = after
            .unstaged
            .iter()
            .filter(|path| !known.contains(path))
            .cloned()
            .collect();
        return (!written.is_empty()).then(|| Settled {
            state: format!(
                "It stopped while Git was writing files. What it wrote from '{source}' is left in the working folder: {}. Discard this in Local Changes before you merge again.",
                shown_paths(&written)
            ),
            output: written.join("\n"),
        });
    }
    let kept = |why: &str, output: String| {
        Some(Settled {
            state: format!(
                "{why} Changes from '{source}' may still be staged, and committing them would not record a merge."
            ),
            output,
        })
    };
    if before.counts.staged > 0 || before.counts.conflicted > 0 {
        return kept(
            "Changes were already staged before the merge, so it was not rolled back.",
            String::new(),
        );
    }
    if after.counts.conflicted > 0 {
        return kept(
            "Files are in conflict, so the merge was not rolled back.",
            String::new(),
        );
    }
    if !index_is_merge_result(runner, &input.cwd, &before.head, plan.source_commit).await {
        return kept(
            "The staged changes are not only those of the merge, so it was not rolled back.",
            String::new(),
        );
    }
    // Not cancellable: it must run although, or because, the operation was cancelled.
    let options = RunOptions::new(&input.cwd)
        .timeout_ms(ROLLBACK_TIMEOUT_MS)
        .max_output_bytes(MERGE_REBASE_OUTPUT_LIMIT);
    let reset = runner
        .run(&git_args!["reset", "--merge", before.head.as_str()], options)
        .await;
    // `git reset` also rewrites the branch, to the commit it is already at. A hook or a lock that
    // refuses this fails the command after the files and the index are back, so look at those.
    let restored = read_position(runner, input)
        .await
        .is_ok_and(|now| now.head == before.head && now.counts.staged == 0 && now.counts.conflicted == 0);
    if restored {
        return Some(Settled {
            state: "The changes it had staged were rolled back.".to_owned(),
            output: String::new(),
        });
    }
    let refusal = reset.err().and_then(|error| {
        let command = error.git_command()?;
        Some(display_output(&command.stdout, &command.stderr))
    });
    kept("The merge could not be rolled back.", refusal.unwrap_or_default())
}

/// Whether the index holds the clean merge of the two commits and nothing else.
async fn index_is_merge_result(runner: &dyn GitRun, cwd: &Path, head: &str, source: &str) -> bool {
    let merge_tree = git_args!["merge-tree", "--write-tree", "--no-messages", head, source];
    let (Ok(index), Ok(merged)) = (
        read_line(runner, cwd, &git_args!["write-tree"]).await,
        read_line(runner, cwd, &merge_tree).await,
    ) else {
        return false;
    };
    is_object_id(&index) && index == merged
}

/// A full reference name without its namespace.
fn display_reference(full_name: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| full_name.strip_prefix(prefix))
        .unwrap_or(full_name)
}
