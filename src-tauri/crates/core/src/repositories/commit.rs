//! Creating and amending commits: the one place where staged work becomes history.
//!
//! [`read_commit_context`] reads everything the commit composer shows, together with a token over
//! the state a commit depends on. [`commit_changes`] reads the same context again immediately before
//! it runs Git and refuses to commit when the token no longer matches, so a commit never contains a
//! different set of changes, or continues a different operation, than the user reviewed.
//!
//! A refusal the user can act on (nothing staged, a failing hook, a cancelled signature) is a
//! [`RepositoryCommitResult::Failed`], not an error. A commit that has been made is followed by the
//! bookkeeping of the operation it completes: the record of an amended rebase step, the journal of a
//! stash application and the sequencer state of a single `--no-commit` cherry-pick or revert. None of
//! that can turn a commit that exists into an error, because a user who is told that a commit failed
//! commits again. What goes wrong there is returned beside the result, see [`CommitOutcome`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use super::pending_operation::{
    detect_pending_operation, optional_output, pending_operation_label, read_git_dir_text, read_rebase_edit_state,
    read_single_no_commit_operation, RebaseEditState, RepositoryCommitPendingOperation,
};
use super::person::{contract_date, RepositoryHistoryPerson, RAW_DATES};
use super::raw_changes::{parse_raw_changes, resolve_amend_base, RepositoryCommitChange};
use super::signing::RepositorySigningMode;
use super::stash_application::finish_stash_application;
use super::working_tree::{read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChange};
use crate::dto::{HeadState, RepositoryHead};
use crate::error::{Error, Result};
use crate::git::{redact_url_credentials, GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_offset_datetime, is_repository_id, is_snapshot, max_len,
    Validate, Validation,
};
use crate::text::{contract_len, truncate_utf16, utf16_len};

const COMMIT_READ_TIMEOUT_MS: u64 = 10_000;
const COMMIT_READ_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Hooks, filters, and signing programs run inside `git commit`, so it gets its own longer bound.
const COMMIT_RUN_TIMEOUT_MS: u64 = 120_000;
const PUBLISHED_CHECK_TIMEOUT_MS: u64 = 5_000;
const RECENT_MESSAGE_LIMIT: usize = 20;
const RECENT_MESSAGE_SCAN_LIMIT: usize = 100;
const TEMPLATE_BYTE_LIMIT: u64 = 64 * 1024;
const OUTPUT_DISPLAY_LIMIT: usize = 64 * 1024;
const AMEND_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const AMEND_CHANGE_LIMIT: usize = 10_000;
const COMMIT_HOOK_NAMES: [&str; 4] = ["pre-commit", "prepare-commit-msg", "commit-msg", "post-commit"];

const SUBJECT_LIMIT: usize = 16_384;
const BODY_LIMIT: usize = 262_144;
const IDENTITY_LIMIT: usize = 4_096;
const PATH_LIMIT: usize = 32_768;

/// How the identity Git would use for a new commit was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryCommitIdentitySource {
    /// `user.name` and `user.email` are both set.
    Configured,
    /// Git guesses at least one of them from the environment or the machine.
    Implicit,
    /// Git has no identity it would accept.
    Missing,
}

/// `repositoryCommitIdentitySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitIdentity {
    pub name: String,
    pub email: String,
    pub source: RepositoryCommitIdentitySource,
}

/// `repositoryCommitMessageSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitMessage {
    pub subject: String,
    pub body: String,
}

/// `repositoryCommitAmendTargetSchema`: the commit an amend would replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitAmendTarget {
    pub commit_id: String,
    pub subject: String,
    pub body: String,
    pub author: RepositoryHistoryPerson,
    pub parent_count: u32,
    /// `None` when Git could not answer within the bounded check.
    #[serde(deserialize_with = "strict::nullable")]
    pub published: Option<bool>,
    /// At most ten remote-tracking references that contain the commit.
    pub published_refs: Vec<String>,
}

/// `repositoryCommitContextSchema`: everything the commit composer shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitContext {
    pub repository_id: String,
    pub head: RepositoryHead,
    pub identity: RepositoryCommitIdentity,
    #[serde(deserialize_with = "strict::nullable")]
    pub amend: Option<RepositoryCommitAmendTarget>,
    #[serde(deserialize_with = "strict::nullable")]
    pub amend_blocked_reason: Option<String>,
    /// `commit.template` contents with comment lines removed, when configured and readable.
    #[serde(deserialize_with = "strict::nullable")]
    pub template: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub pending_operation: Option<RepositoryCommitPendingOperation>,
    /// An interactive rebase Edit pause has a distinct amend/continue transition.
    pub rebase_edit: RebaseEditState,
    /// A message Git prepared for the pending operation, such as `MERGE_MSG`.
    #[serde(deserialize_with = "strict::nullable")]
    pub pending_message: Option<String>,
    pub recent_messages: Vec<RepositoryCommitMessage>,
    pub staged_count: u32,
    pub conflicted_count: u32,
    /// Effective Git default; explicit per-operation choices override it.
    pub signing: bool,
    pub hooks: Vec<String>,
    /// Compare-and-swap token over `HEAD`, the pending operation, and the staged entries.
    pub snapshot: String,
}

/// `repositoryAmendChangesSchema`: everything an amended commit would contain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryAmendChanges {
    pub repository_id: String,
    pub commit_id: String,
    /// `None` when `HEAD` is a root commit, so the comparison uses the empty tree.
    #[serde(deserialize_with = "strict::nullable")]
    pub parent_id: Option<String>,
    pub changes: Vec<RepositoryCommitChange>,
    /// Paths that are also staged in the index right now, so the view can separate them.
    pub staged_paths: Vec<String>,
    pub truncated: bool,
}

/// `repositoryCommitRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitRequest {
    pub id: String,
    /// Absent and [`RepositorySigningMode::Inherit`] both leave the decision to Git's configuration.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub signing: Option<RepositorySigningMode>,
    pub subject: String,
    pub body: String,
    pub amend: bool,
    pub snapshot: String,
    /// Passing `--no-verify` is always an explicit second action by the user.
    pub skip_hooks: bool,
}

impl Validate for RepositoryCommitRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        max_len(&self.subject, SUBJECT_LIMIT, "commit subject")?;
        max_len(&self.body, BODY_LIMIT, "commit body")?;
        check(is_snapshot(&self.snapshot), "commit snapshot")
    }
}

/// `repositoryCommitFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryCommitFailureReason {
    Signing,
    Hook,
    Identity,
    EmptyMessage,
    NothingStaged,
    Conflicts,
    Other,
}

/// `repositoryCommitResultSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryCommitResult {
    Committed {
        repository_id: String,
        commit_id: String,
        amended: bool,
        /// The first line of the message handed to Git, cut to the contract's bound. A hook may have
        /// changed the commit's own.
        subject: String,
        /// Git and hook output as inert text. Empty for a signed commit.
        output: String,
    },
    Failed {
        repository_id: String,
        reason: RepositoryCommitFailureReason,
        message: String,
        /// Git and hook output as inert text. Empty when a signature was requested.
        output: String,
        can_skip_hooks: bool,
    },
}

/// The worktree a commit is made in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitContextInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    /// This worktree's Git directory; `MERGE_HEAD` and friends are per-worktree state.
    pub git_dir: PathBuf,
    pub head: RepositoryHead,
}

/// Receives the arguments of the `git commit` that is about to run (without the message, which goes
/// through standard input).
pub type CommitCommandObserver<'a> = &'a (dyn Fn(&[String]) + Send + Sync);

/// What [`commit_changes`] did.
#[derive(Debug)]
pub struct CommitOutcome {
    /// The answer for the renderer.
    pub result: RepositoryCommitResult,
    /// What the user should know beside the result.
    pub notes: Vec<String>,
    /// What went wrong after Git had made the commit, for the log. The notes tell the user what is
    /// left behind.
    pub follow_up_failures: Vec<CommitFollowUpFailure>,
}

impl From<RepositoryCommitResult> for CommitOutcome {
    fn from(result: RepositoryCommitResult) -> Self {
        Self {
            result,
            notes: Vec::new(),
            follow_up_failures: Vec::new(),
        }
    }
}

/// One step after a commit that could not be done.
#[derive(Debug)]
pub struct CommitFollowUpFailure {
    pub step: CommitFollowUpStep,
    pub error: Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitFollowUpStep {
    /// Reading the new commit's ID.
    ReadCommitId,
    /// Recording which rebase step was amended.
    RecordAmend,
    /// Removing the journal of the stash application.
    FinishStashApplication,
    /// Ending the sequencer of a single `--no-commit` cherry-pick or revert.
    EndSequencer,
}

impl std::fmt::Display for CommitFollowUpStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            CommitFollowUpStep::ReadCommitId => "reading its ID",
            CommitFollowUpStep::RecordAmend => "recording the amended rebase step",
            CommitFollowUpStep::FinishStashApplication => "removing the stash-application journal",
            CommitFollowUpStep::EndSequencer => "ending the cherry-pick or revert",
        })
    }
}

impl CommitFollowUpStep {
    /// What the user finds when the step could not be done, and what helps.
    fn advice(self) -> &'static str {
        match self {
            CommitFollowUpStep::ReadCommitId => "",
            CommitFollowUpStep::RecordAmend => {
                "The rebase could not note that its commit was amended. If it still asks for that, amend once more."
            }
            CommitFollowUpStep::FinishStashApplication => {
                "The stash is still shown as being applied, because its record could not be removed. Choose Continue \
                 stash."
            }
            CommitFollowUpStep::EndSequencer => {
                "The operation it completes is still shown as unfinished, because Git could not end it. Choose \
                 Continue."
            }
        }
    }
}

/// `HEAD` has no commit. The facade reports it as `UNAVAILABLE` with the same message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This branch has no commit to amend.")]
pub struct AmendUnavailableError;

impl From<AmendUnavailableError> for Error {
    fn from(error: AmendUnavailableError) -> Self {
        Error::other(error)
    }
}

/// The token of a commit request no longer matches. The facade reports it as `STALE_SNAPSHOT` with
/// the same message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The repository changed after the commit details were read. Refresh and try again.")]
pub struct StaleCommitSnapshotError;

impl From<StaleCommitSnapshotError> for Error {
    fn from(error: StaleCommitSnapshotError) -> Self {
        Error::other(error)
    }
}

/// Reads everything the commit composer needs in one bounded pass: the identity Git would use, the
/// commit an amend would replace, a configured template, pending merge state, recent messages, and a
/// compare-and-swap token over `HEAD` and the staged entries.
pub async fn read_commit_context(runner: &dyn GitRun, input: &CommitContextInput) -> Result<RepositoryCommitContext> {
    let cwd = input.cwd.as_path();
    let changes = read_working_changes(runner, ReadWorkingChangesInput::new(&input.repository_id, cwd)).await?;
    let (pending, pending_message) = read_pending_operation(&input.git_dir).await?;
    let rebase_edit = if pending == Some(RepositoryCommitPendingOperation::Rebase) {
        read_rebase_edit_state(runner, cwd, &input.git_dir, input.head.commit.as_deref()).await?
    } else {
        RebaseEditState::None
    };
    let (identity, amend, template, recent_messages, signing, hooks) = tokio::try_join!(
        read_identity(runner, cwd),
        read_amend_target(runner, cwd, &input.head),
        read_template(runner, cwd),
        read_recent_messages(runner, cwd, &input.head),
        read_signing_configured(runner, cwd),
        read_commit_hooks(runner, cwd),
    )?;

    let (amend, amend_blocked_reason) = match pending {
        Some(operation) if rebase_edit != RebaseEditState::NeedsAmend => (
            None,
            Some(format!(
                "{} is in progress, so the previous commit cannot be amended.",
                pending_operation_label(operation)
            )),
        ),
        _ => match amend {
            Ok(target) => (Some(target), None),
            Err(blocked_reason) => (None, Some(blocked_reason.to_owned())),
        },
    };
    let context = RepositoryCommitContext {
        repository_id: input.repository_id.clone(),
        head: input.head.clone(),
        identity,
        amend,
        amend_blocked_reason,
        template,
        pending_operation: pending,
        rebase_edit,
        pending_message,
        recent_messages,
        staged_count: changes.counts.staged,
        conflicted_count: changes.counts.conflicted,
        signing,
        hooks,
        snapshot: commit_snapshot(&input.head, pending, &changes.staged)?,
    };
    check_context(&context)?;
    Ok(context)
}

/// Lists everything an amended commit would contain: the current index compared with `HEAD`'s
/// parent. This is a read; ticking Amend never moves a commit's changes into the index.
///
/// Fails with [`AmendUnavailableError`] when `HEAD` has no commit.
pub async fn read_amend_changes(runner: &dyn GitRun, input: &CommitContextInput) -> Result<RepositoryAmendChanges> {
    let Some(amend_base) = resolve_amend_base(runner, &input.cwd).await? else {
        return Err(AmendUnavailableError.into());
    };
    let args = git_args![
        "diff-index",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--raw",
        "-M",
        "-C",
        "-z",
        amend_base.base.as_str(),
        "--",
    ];
    let (raw, staged) = tokio::try_join!(
        runner.run(
            &args,
            RunOptions::new(&input.cwd)
                .timeout_ms(COMMIT_READ_TIMEOUT_MS)
                .max_output_bytes(AMEND_READ_OUTPUT_LIMIT),
        ),
        read_working_changes(runner, ReadWorkingChangesInput::new(&input.repository_id, &input.cwd)),
    )?;

    let mut changes = parse_raw_changes(&raw.stdout)?;
    let truncated = changes.len() > AMEND_CHANGE_LIMIT;
    changes.truncate(AMEND_CHANGE_LIMIT);
    within(is_repository_id(&input.repository_id), "repository id")?;
    within(
        changes.iter().all(|change| {
            contract_len(&change.path) <= PATH_LIMIT
                && change
                    .previous_path
                    .as_deref()
                    .is_none_or(|path| contract_len(path) <= PATH_LIMIT)
        }),
        "changed path",
    )?;
    Ok(RepositoryAmendChanges {
        repository_id: input.repository_id.clone(),
        commit_id: amend_base.commit_id,
        parent_id: amend_base.parent_id,
        changes,
        staged_paths: staged
            .staged
            .into_iter()
            .map(|change| change.path)
            .take(AMEND_CHANGE_LIMIT)
            .collect(),
        truncated,
    })
}

/// Creates or amends one commit. The context is read again immediately before the mutation, so the
/// request's token is a compare-and-swap guard rather than a promise that nothing has changed.
///
/// `input` names the worktree; the request's `id` is not read here. Fails with
/// [`StaleCommitSnapshotError`] when the token does not match, and with the runner's cancellation
/// error when `cancel` fires before Git has made the commit. `on_command` is called once, just
/// before `git commit` starts, and not at all when the commit is refused beforehand.
///
/// Once the commit exists there is no error any more, also when Git was stopped or failed later: the result is
/// [`RepositoryCommitResult::Committed`] and failures of later steps are listed beside it. The one
/// exception is a commit whose ID cannot be read, which the result type cannot express as
/// committed; it is a `Failed` whose message says that the commit was created.
pub async fn commit_changes(
    runner: &dyn GitRun,
    input: &CommitContextInput,
    request: &RepositoryCommitRequest,
    cancel: Option<CancellationToken>,
    on_command: Option<CommitCommandObserver<'_>>,
) -> Result<CommitOutcome> {
    let context = read_commit_context(runner, input).await?;
    if context.snapshot != request.snapshot {
        return Err(StaleCommitSnapshotError.into());
    }

    let failed = |reason, message: String, output: String, can_skip_hooks| RepositoryCommitResult::Failed {
        repository_id: input.repository_id.clone(),
        reason,
        message,
        output,
        can_skip_hooks,
    };
    let message = build_commit_message(&request.subject, &request.body);
    if let Some((reason, refusal)) = refuse_commit(&context, request.amend, &message) {
        return Ok(failed(reason, refusal, String::new(), false).into());
    }

    let gpg = request.signing == Some(RepositorySigningMode::Gpg);
    let unsigned = request.signing == Some(RepositorySigningMode::Unsigned);
    let mut args = Vec::new();
    if gpg {
        args.extend(git_args!["-c", "gpg.format=openpgp"]);
    }
    args.extend(git_args!["commit", "--cleanup=whitespace", "--file=-"]);
    if gpg {
        args.push("--gpg-sign".to_owned());
    }
    if unsigned {
        args.push("--no-gpg-sign".to_owned());
    }
    // What a signing program prints can name keys and prompts, so output is withheld whenever one ran.
    let signing = gpg || (!unsigned && context.signing);
    if request.amend {
        args.push("--amend".to_owned());
    }
    if request.skip_hooks {
        args.push("--no-verify".to_owned());
    }
    if let Some(on_command) = on_command {
        on_command(&args);
    }

    let options = RunOptions::new(&input.cwd)
        .timeout_ms(COMMIT_RUN_TIMEOUT_MS)
        .max_output_bytes(COMMIT_READ_OUTPUT_LIMIT)
        .stdin(message.as_bytes())
        .cancel(cancel);
    let mut notes = Vec::new();
    let output = match runner.run(&args, options).await {
        Ok(result) => display_output(&result.text(), &result.stderr),
        Err(error) if error.is_git_executable() => return Err(error),
        Err(error) => {
            let made = made_commit(runner, &input.cwd, input.head.commit.as_deref(), request.amend).await;
            match (made, error.git_command()) {
                (Ok(true), command) => {
                    notes.push(problem_after_commit(&error));
                    command.map_or_else(String::new, |command| {
                        display_output(&command.stdout_text(), &command.stderr)
                    })
                }
                (_, Some(command)) => {
                    let output = display_output(&command.stdout_text(), &command.stderr);
                    let reason = if SIGNING_FAILURE.is_match(&output) {
                        RepositoryCommitFailureReason::Signing
                    } else {
                        classify_failure(&output, command.exit_code, &context, request.skip_hooks)
                    };
                    let mut message = failure_message(reason, &context).to_owned();
                    if let (RepositoryCommitFailureReason::Other, Some(cause)) = (reason, error.cause()) {
                        message = format!("Git could not complete the commit. {cause}");
                    }
                    return Ok(failed(
                        reason,
                        message,
                        if signing { String::new() } else { output },
                        reason == RepositoryCommitFailureReason::Hook && !request.skip_hooks,
                    )
                    .into());
                }
                (made, None) => {
                    let message = if !error.is_timeout() && !error.is_output_limit() && !error.is_cancelled() {
                        return Err(error);
                    } else if made.is_err() {
                        "Git was stopped before it reported the result. Refresh the repository to see whether the \
                         commit was created."
                    } else if error.is_cancelled() {
                        return Err(error);
                    } else if error.is_timeout() {
                        "Git took too long and was stopped, so nothing was committed. A hook or a signing program may \
                         be waiting for an answer."
                    } else {
                        "Git or a hook printed more than can be read and was stopped, so nothing was committed."
                    };
                    let reason = RepositoryCommitFailureReason::Other;
                    return Ok(failed(reason, message.to_owned(), String::new(), false).into());
                }
            }
        }
    };
    let output = if signing { String::new() } else { output };

    // The commit exists. From here on nothing may be reported as if it did not.
    let mut follow_up_failures = Vec::new();
    let mut note = |step, outcome: Result<()>| {
        if let Err(error) = outcome {
            follow_up_failures.push(CommitFollowUpFailure { step, error });
        }
    };
    let commit_id = match read_head_commit_id(runner, &input.cwd).await {
        Ok(commit_id) => Some(commit_id),
        // Nothing depends on the first attempt, so a passing failure to start Git is not the answer.
        Err(_) => match read_head_commit_id(runner, &input.cwd).await {
            Ok(commit_id) => Some(commit_id),
            Err(error) => {
                note(CommitFollowUpStep::ReadCommitId, Err(error));
                None
            }
        },
    };
    if let Some(commit_id) = &commit_id {
        if request.amend && context.rebase_edit == RebaseEditState::NeedsAmend {
            note(
                CommitFollowUpStep::RecordAmend,
                record_amended_rebase_step(&input.git_dir, commit_id).await,
            );
        }
    }
    if context.pending_operation == Some(RepositoryCommitPendingOperation::Stash) {
        note(
            CommitFollowUpStep::FinishStashApplication,
            finish_stash_application(&input.git_dir).await,
        );
    }
    // Git keeps the sequencer of a `--no-commit` pick or revert after the commit that completes it.
    if let Some(operation) = read_single_no_commit_operation(&input.git_dir).await {
        if context.pending_operation == Some(operation) {
            let quit = runner
                .run(
                    &git_args![operation.as_str(), "--quit"],
                    RunOptions::new(&input.cwd)
                        .timeout_ms(COMMIT_READ_TIMEOUT_MS)
                        .max_output_bytes(COMMIT_READ_OUTPUT_LIMIT),
                )
                .await;
            note(CommitFollowUpStep::EndSequencer, quit.map(drop));
        }
    }
    let result = match commit_id {
        Some(commit_id) => RepositoryCommitResult::Committed {
            repository_id: input.repository_id.clone(),
            commit_id,
            amended: request.amend,
            subject: truncate_utf16(message.split('\n').next().unwrap_or_default(), SUBJECT_LIMIT).to_owned(),
            output,
        },
        None => failed(
            RepositoryCommitFailureReason::Other,
            "The commit was created, but Git did not report its ID. Refresh the repository before committing again."
                .to_owned(),
            output,
            false,
        ),
    };
    let advice = follow_up_failures.iter().map(|failure| failure.step.advice());
    notes.extend(advice.filter(|advice| !advice.is_empty()).map(str::to_owned));
    Ok(CommitOutcome {
        result,
        notes,
        follow_up_failures,
    })
}

/// Whether a `git commit` that did not end as it should has made its commit all the same: `HEAD` is
/// another commit than `before`, and that one is its parent, or was replaced when it was amended.
async fn made_commit(runner: &dyn GitRun, cwd: &Path, before: Option<&str>, amend: bool) -> Result<bool> {
    let args = git_args!["rev-list", "--parents", "--max-count=1", "HEAD"];
    let Some(line) = optional_output(runner, cwd, &args).await? else {
        return match before {
            None => Ok(false),
            Some(_) => Err(Error::internal("Git did not report the current commit.")),
        };
    };
    let mut ids = line.split(' ');
    let head = ids.next().filter(|id| is_object_id(id));
    let head = head.ok_or_else(|| Error::internal("Git did not report the current commit."))?;
    Ok(match before {
        None => true,
        Some(before) => head != before && ids.any(|parent| parent == before) != amend,
    })
}

/// How `git commit` ended after it had made the commit.
fn problem_after_commit(error: &Error) -> String {
    if error.is_cancelled() {
        "It existed already when Git was stopped.".to_owned()
    } else if error.is_timeout() {
        "Git took too long to finish after that and was stopped.".to_owned()
    } else if error.is_output_limit() {
        "After that, Git or a hook printed more than can be read and was stopped.".to_owned()
    } else {
        format!(
            "Git reported a problem after that. {}",
            error.cause().unwrap_or_default()
        )
        .trim_end()
        .to_owned()
    }
}

/// Joins the composer fields the way Git reads a message file: subject, blank line, then the body.
pub fn build_commit_message(subject: &str, body: &str) -> String {
    let subject = normalize_line_endings(subject).replace('\n', " ");
    let subject = trim(&subject);
    let body = normalize_line_endings(body);
    let body = body.trim_start_matches('\n').trim_end_matches(is_ecmascript_whitespace);
    match (subject.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{body}\n"),
        (false, true) => format!("{subject}\n"),
        (false, false) => format!("{subject}\n\n{body}\n"),
    }
}

/// Remembers which rebase step was amended into which commit, so that the pause reads as ready to
/// continue even when the amended commit is identical to the original in content and message.
async fn record_amended_rebase_step(git_dir: &Path, commit_id: &str) -> Result<()> {
    let Some(stopped) = read_git_dir_text(git_dir, "rebase-merge/stopped-sha").await else {
        return Ok(());
    };
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(git_dir.join("rebase-merge/git-workbench-amended")).await?;
    file.write_all(format!("{stopped}\n{commit_id}\n").as_bytes()).await?;
    file.flush().await?;
    Ok(())
}

fn refuse_commit(
    context: &RepositoryCommitContext,
    amend: bool,
    message: &str,
) -> Option<(RepositoryCommitFailureReason, String)> {
    if trim(message).is_empty() {
        return Some((
            RepositoryCommitFailureReason::EmptyMessage,
            "Enter a commit message before committing.".to_owned(),
        ));
    }
    if context.conflicted_count > 0 {
        return Some((
            RepositoryCommitFailureReason::Conflicts,
            if context.conflicted_count == 1 {
                "Resolve the conflicted file and stage it before committing.".to_owned()
            } else {
                format!(
                    "Resolve the {} conflicted files and stage them before committing.",
                    context.conflicted_count
                )
            },
        ));
    }
    if amend && context.amend.is_none() {
        return Some((
            RepositoryCommitFailureReason::Other,
            context
                .amend_blocked_reason
                .clone()
                .unwrap_or_else(|| "There is no commit to amend in this repository.".to_owned()),
        ));
    }
    if !amend && context.staged_count == 0 && context.pending_operation.is_none() {
        return Some((
            RepositoryCommitFailureReason::NothingStaged,
            "Stage at least one change before committing.".to_owned(),
        ));
    }
    None
}

fn pattern(value: &str) -> Regex {
    Regex::new(value).expect("a valid built-in pattern")
}

static SIGNING_FAILURE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)gpg failed|failed to sign|signing failed"));

fn classify_failure(
    output: &str,
    exit_code: Option<i32>,
    context: &RepositoryCommitContext,
    skip_hooks: bool,
) -> RepositoryCommitFailureReason {
    static IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?i)please tell me who you are|unable to auto-detect email|empty ident name|no name was given")
    });
    static EMPTY_MESSAGE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)aborting commit due to empty commit message|empty commit message"));
    static CONFLICTS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)unmerged files|unmerged paths|needs merge"));
    static NOTHING_STAGED: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)nothing to commit|no changes added to commit|nothing added to commit"));
    static HOOK: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?-u:\b)hook(?-u:\b)"));
    // A hook that refuses, cannot be run or is killed ends `git commit` with status 1, whatever its
    // own status is. Git's own failures have another one, but for a tree that cannot be written.
    let may_be_hook = !skip_hooks && exit_code == Some(1) && !output.contains("Error building trees");

    if IDENTITY.is_match(output) {
        RepositoryCommitFailureReason::Identity
    } else if EMPTY_MESSAGE.is_match(output) {
        RepositoryCommitFailureReason::EmptyMessage
    } else if CONFLICTS.is_match(output) {
        RepositoryCommitFailureReason::Conflicts
    } else if NOTHING_STAGED.is_match(output) {
        RepositoryCommitFailureReason::NothingStaged
    } else if may_be_hook && (!context.hooks.is_empty() || HOOK.is_match(output)) {
        RepositoryCommitFailureReason::Hook
    } else {
        RepositoryCommitFailureReason::Other
    }
}

fn failure_message(reason: RepositoryCommitFailureReason, context: &RepositoryCommitContext) -> &'static str {
    match reason {
        RepositoryCommitFailureReason::Signing => {
            "Signing failed or was cancelled. Check the configured key and native GPG agent before retrying."
        }
        RepositoryCommitFailureReason::Hook => "A commit hook stopped the commit. Its output is shown below.",
        RepositoryCommitFailureReason::Identity => {
            "Git needs an author identity. Configure user.name and user.email for this repository."
        }
        RepositoryCommitFailureReason::EmptyMessage => "Git rejected the commit message as empty.",
        RepositoryCommitFailureReason::NothingStaged => "Git found nothing staged to commit.",
        RepositoryCommitFailureReason::Conflicts => "Git cannot commit while the repository has unmerged files.",
        RepositoryCommitFailureReason::Other if context.signing => {
            "Git could not complete the signed commit. Check the configured key and native GPG agent, then retry."
        }
        RepositoryCommitFailureReason::Other => "Git could not complete the commit.",
    }
}

async fn read_identity(runner: &dyn GitRun, cwd: &Path) -> Result<RepositoryCommitIdentity> {
    let (name_args, email_args) = (
        git_args!["config", "--get", "user.name"],
        git_args!["config", "--get", "user.email"],
    );
    let (name, email) = tokio::try_join!(
        optional_output(runner, cwd, &name_args),
        optional_output(runner, cwd, &email_args),
    )?;
    let (name, email) = match (name, email) {
        (Some(name), Some(email)) => {
            return Ok(RepositoryCommitIdentity {
                name,
                email,
                source: RepositoryCommitIdentitySource::Configured,
            });
        }
        partial => partial,
    };
    let ident = optional_output(runner, cwd, &git_args!["var", "GIT_COMMITTER_IDENT"]).await?;
    Ok(match ident.as_deref().and_then(parse_ident) {
        Some((guessed_name, guessed_email)) => RepositoryCommitIdentity {
            name: name.unwrap_or(guessed_name),
            email: email.unwrap_or(guessed_email),
            source: RepositoryCommitIdentitySource::Implicit,
        },
        None => RepositoryCommitIdentity {
            name: name.unwrap_or_default(),
            email: email.unwrap_or_default(),
            source: RepositoryCommitIdentitySource::Missing,
        },
    })
}

/// The name and address of `Name <address> <seconds> <zone>`.
fn parse_ident(value: &str) -> Option<(String, String)> {
    let (name, rest) = trim(value).split_once('<')?;
    let (email, _) = rest.split_once('>')?;
    Some((
        name.trim_end_matches(is_ecmascript_whitespace).to_owned(),
        email.to_owned(),
    ))
}

/// The commit an amend would replace, or why there is none.
async fn read_amend_target(
    runner: &dyn GitRun,
    cwd: &Path,
    head: &RepositoryHead,
) -> Result<std::result::Result<RepositoryCommitAmendTarget, &'static str>> {
    const UNREADABLE: &str = "The current commit could not be read.";
    const TOO_LONG: &str =
        "The message of the current commit is too long to be edited here, so amend it with git commit --amend.";
    let commit = match head.commit.as_deref() {
        Some(commit) if head.state != HeadState::Unborn && !commit.is_empty() => commit,
        _ => return Ok(Err("This branch has no commits yet, so there is nothing to amend.")),
    };
    let args = git_args![
        "log",
        "--max-count=1",
        "--no-decorate",
        "--no-color",
        // Seconds and offset: for some dates Git's ISO form is no date, or ends the whole command.
        RAW_DATES,
        "--format=%H%x00%P%x00%an%x00%ae%x00%ad%x00%s%x00%b",
        commit,
        "--",
    ];
    // A new commit can be made whatever the current one looks like.
    let raw = match optional_output(runner, cwd, &args).await {
        Err(error) if error.is_output_limit() => return Ok(Err(TOO_LONG)),
        raw => raw?,
    };
    let Some(raw) = raw else {
        return Ok(Err(UNREADABLE));
    };
    let mut fields = raw.split('\0');
    let mut field = || fields.next().unwrap_or_default();
    let (commit_id, parents, author_name, author_email, author_date) = (field(), field(), field(), field(), field());
    let (subject, body) = (field(), field());
    if !is_object_id(commit_id) {
        return Ok(Err(UNREADABLE));
    }
    let body = body.trim_end_matches('\n');
    if contract_len(subject) > SUBJECT_LIMIT || contract_len(body) > BODY_LIMIT {
        return Ok(Err(TOO_LONG));
    }

    let (published, published_refs) = read_published_refs(runner, cwd, commit_id).await;
    Ok(Ok(RepositoryCommitAmendTarget {
        commit_id: commit_id.to_owned(),
        subject: subject.to_owned(),
        body: body.to_owned(),
        author: RepositoryHistoryPerson {
            // Shown only as well.
            name: author_name.chars().take(IDENTITY_LIMIT).collect(),
            email: author_email.chars().take(IDENTITY_LIMIT).collect(),
            // Shown only, never written back: amending leaves the commit's own author date to Git.
            date: contract_date(author_date),
        },
        // The contract carries up to 128; the number only tells a merge from an ordinary commit.
        parent_count: parents.split(' ').filter(|parent| !parent.is_empty()).count().min(128) as u32,
        published,
        published_refs,
    }))
}

/// Whether a remote-tracking reference contains the commit, and up to ten that do. An old Git, a
/// slow history walk, or a missing object leaves this unknown (`None`) rather than "private".
async fn read_published_refs(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> (Option<bool>, Vec<String>) {
    let args = git_args![
        "for-each-ref",
        "--format=%(refname)",
        "--count=10",
        format!("--contains={commit_id}"),
        "refs/remotes",
    ];
    let options = RunOptions::new(cwd)
        .timeout_ms(PUBLISHED_CHECK_TIMEOUT_MS)
        .max_output_bytes(COMMIT_READ_OUTPUT_LIMIT);
    match runner.run(&args, options).await {
        Ok(result) => {
            let refs: Vec<String> = result
                .text()
                .split('\n')
                .map(trim)
                .filter(|line| !line.is_empty())
                .take(10)
                .map(str::to_owned)
                .collect();
            (Some(!refs.is_empty()), refs)
        }
        Err(_) => (None, Vec::new()),
    }
}

async fn read_template(runner: &dyn GitRun, cwd: &Path) -> Result<Option<String>> {
    // `--path` expands a leading `~`, so the renderer never resolves a filesystem path.
    let args = git_args!["config", "--path", "--get", "commit.template"];
    let Some(configured) = optional_output(runner, cwd, &args).await? else {
        return Ok(None);
    };
    // A template that cannot be used is no reason to keep the composer closed.
    Ok(read_template_file(runner, cwd, &cwd.join(configured))
        .await
        .unwrap_or_default())
}

async fn read_template_file(runner: &dyn GitRun, cwd: &Path, path: &Path) -> Result<Option<String>> {
    let details = tokio::fs::metadata(path).await?;
    if !details.is_file() || details.len() > TEMPLATE_BYTE_LIMIT {
        return Ok(None);
    }
    let contents = tokio::fs::read(path).await?;
    let comment_prefix = read_comment_prefix(runner, cwd).await?;
    let contents = normalize_line_endings(&String::from_utf8_lossy(&contents));
    let kept: Vec<&str> = contents
        .split('\n')
        .filter(|line| !line.starts_with(&comment_prefix))
        .collect();
    let kept = kept.join("\n");
    let kept = trim(&kept);
    Ok((!kept.is_empty()).then(|| kept.to_owned()))
}

async fn read_comment_prefix(runner: &dyn GitRun, cwd: &Path) -> Result<String> {
    let configured = match optional_output(runner, cwd, &git_args!["config", "--get", "core.commentString"]).await? {
        Some(configured) => Some(configured),
        None => optional_output(runner, cwd, &git_args!["config", "--get", "core.commentChar"]).await?,
    };
    Ok(configured
        .filter(|configured| configured != "auto")
        .unwrap_or_else(|| "#".to_owned()))
}

/// Up to twenty different messages of the last hundred commits, newest first.
///
/// These are offered for reuse, so they are complete or absent: a message beyond the contract's
/// bounds is left out. When a hundred commits hold more text than one read accepts, fewer commits
/// are read; the composer opens without old messages rather than not at all.
async fn read_recent_messages(
    runner: &dyn GitRun,
    cwd: &Path,
    head: &RepositoryHead,
) -> Result<Vec<RepositoryCommitMessage>> {
    let Some(commit) = head.commit.as_deref().filter(|commit| !commit.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut commits = RECENT_MESSAGE_SCAN_LIMIT;
    while commits > 0 {
        let args = git_args![
            "log",
            format!("--max-count={commits}"),
            "--no-decorate",
            "--no-color",
            "-z",
            "--format=%s%x00%b",
            commit,
            "--",
        ];
        match optional_output(runner, cwd, &args).await {
            Ok(raw) => return Ok(parse_recent_messages(&raw.unwrap_or_default())),
            Err(error) if error.is_output_limit() => commits /= 2,
            Err(error) => return Err(error),
        }
    }
    Ok(Vec::new())
}

/// Reads NUL-terminated subject and body pairs. Every commit prints exactly two fields, empty ones
/// included, and Git ends a message at a NUL, so nothing in a message can shift the pairs.
fn parse_recent_messages(raw: &str) -> Vec<RepositoryCommitMessage> {
    let mut messages = Vec::new();
    let mut seen = HashSet::new();
    let mut fields = raw.split('\0');
    while let (Some(subject), Some(body)) = (fields.next(), fields.next()) {
        let (subject, body) = (trim(subject), body.trim_end_matches('\n'));
        if subject.is_empty() || contract_len(subject) > SUBJECT_LIMIT || contract_len(body) > BODY_LIMIT {
            continue;
        }
        if !seen.insert((subject, body)) {
            continue;
        }
        messages.push(RepositoryCommitMessage {
            subject: subject.to_owned(),
            body: body.to_owned(),
        });
        if messages.len() >= RECENT_MESSAGE_LIMIT {
            break;
        }
    }
    messages
}

async fn read_signing_configured(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    let args = git_args!["config", "--bool", "--get", "commit.gpgsign"];
    Ok(optional_output(runner, cwd, &args).await?.as_deref() == Some("true"))
}

/// The commit hooks Git would run here, in the order Git runs them.
async fn read_commit_hooks(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<String>> {
    // `rev-parse --git-path` resolves `core.hooksPath` and linked-worktree layouts for us.
    let args = git_args!["rev-parse", "--git-path", "hooks"];
    let Some(configured) = optional_output(runner, cwd, &args).await? else {
        return Ok(Vec::new());
    };
    let directory = cwd.join(configured);
    let mut present = Vec::new();
    for hook in COMMIT_HOOK_NAMES {
        if is_executable_file(directory.join(hook)).await {
            present.push(hook.to_owned());
        }
    }
    Ok(present)
}

async fn is_executable_file(path: PathBuf) -> bool {
    match tokio::fs::metadata(&path).await {
        Ok(details) if details.is_file() => {}
        _ => return false,
    }
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || rustix::fs::access(&path, rustix::fs::Access::EXEC_OK).is_ok())
            .await
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The operation in progress and the message Git prepared for the commit that completes it.
async fn read_pending_operation(git_dir: &Path) -> Result<(Option<RepositoryCommitPendingOperation>, Option<String>)> {
    let operation = detect_pending_operation(git_dir).await?;
    // A stash application has no prepared message; any that is present belongs to something else.
    if operation.is_none() || operation == Some(RepositoryCommitPendingOperation::Stash) {
        return Ok((operation, None));
    }
    for name in ["MERGE_MSG", "CHERRY_PICK_MSG", "REVERT_MSG", "SQUASH_MSG"] {
        if let Some(message) = read_git_dir_text(git_dir, name).await {
            return Ok((operation, Some(message)));
        }
    }
    Ok((operation, None))
}

async fn read_head_commit_id(runner: &dyn GitRun, cwd: &Path) -> Result<String> {
    optional_output(runner, cwd, &git_args!["rev-parse", "--verify", "HEAD"])
        .await?
        .filter(|commit_id| is_object_id(commit_id))
        .ok_or_else(|| Error::internal("Git did not report the new commit."))
}

/// Hashes the state a composed commit depends on. Staging, an external commit, or a new merge state
/// all change the token, so a stale composer cannot commit a different set of changes than it showed.
fn commit_snapshot(
    head: &RepositoryHead,
    pending: Option<RepositoryCommitPendingOperation>,
    staged: &[RepositoryWorkingChange],
) -> Result<String> {
    #[derive(Serialize)]
    struct State<'a> {
        head: &'a RepositoryHead,
        pending: Option<RepositoryCommitPendingOperation>,
        staged: Vec<Staged<'a>>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Staged<'a> {
        path: &'a str,
        previous_path: Option<&'a str>,
        status: super::working_tree::RepositoryWorkingChangeStatus,
        index_status: char,
        old_object_id: Option<&'a str>,
        new_object_id: Option<&'a str>,
        old_mode: Option<&'a str>,
        new_mode: Option<&'a str>,
    }
    let state = State {
        head,
        pending,
        staged: staged
            .iter()
            .map(|change| Staged {
                path: &change.path,
                previous_path: change.previous_path.as_deref(),
                status: change.status,
                index_status: change.index_status,
                old_object_id: change.old_object_id.as_deref(),
                new_object_id: change.new_object_id.as_deref(),
                old_mode: change.old_mode.as_deref(),
                new_mode: change.new_mode.as_deref(),
            })
            .collect(),
    };
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&state)?)))
}

/// Keeps Git and hook output as bounded inert text: no escape sequences, no unbounded growth.
fn display_output(stdout: &str, stderr: &str) -> String {
    static ESCAPES: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\[[0-9;?]*[ -/]*[@-~]"));
    // Newlines, carriage returns and tabs stay; other control characters are dropped.
    static CONTROLS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]"));
    const TRUNCATED: &str = "\n… output truncated.";

    let combined: Vec<&str> = [stdout, stderr]
        .into_iter()
        .map(trim)
        .filter(|part| !part.is_empty())
        .collect();
    let plain = redact_url_credentials(&combined.join("\n"));
    let plain = ESCAPES.replace_all(&plain, "");
    let plain = CONTROLS.replace_all(&plain, "");
    if utf16_len(&plain) > OUTPUT_DISPLAY_LIMIT {
        let kept = truncate_utf16(&plain, OUTPUT_DISPLAY_LIMIT - utf16_len(TRUNCATED));
        format!("{kept}{TRUNCATED}")
    } else {
        plain.into_owned()
    }
}

fn normalize_line_endings(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

fn within(condition: bool, what: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(Error::internal(format!(
            "The commit details hold a value the contract does not allow: {what}."
        )))
    }
}

/// The bounds of `repositoryCommitContextSchema` that Git's data could exceed. The renderer would
/// refuse the whole response, so it fails here, where the reason can be logged.
fn check_context(context: &RepositoryCommitContext) -> Result<()> {
    within(is_repository_id(&context.repository_id), "repository id")?;
    within(context.head.commit.as_deref().is_none_or(is_object_id), "HEAD")?;
    within(
        contract_len(&context.identity.name) <= IDENTITY_LIMIT
            && contract_len(&context.identity.email) <= IDENTITY_LIMIT,
        "identity",
    )?;
    if let Some(amend) = &context.amend {
        within(
            contract_len(&amend.subject) <= SUBJECT_LIMIT && contract_len(&amend.body) <= BODY_LIMIT,
            "message of the current commit",
        )?;
        within(
            contract_len(&amend.author.name) <= IDENTITY_LIMIT && contract_len(&amend.author.email) <= IDENTITY_LIMIT,
            "author of the current commit",
        )?;
        within(
            is_offset_datetime(&amend.author.date),
            "author date of the current commit",
        )?;
        within(amend.parent_count <= 128, "parents of the current commit")?;
        within(
            amend.published_refs.iter().all(|name| contract_len(name) <= PATH_LIMIT),
            "remote-tracking reference",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
