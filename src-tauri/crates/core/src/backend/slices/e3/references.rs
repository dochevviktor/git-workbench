//! Branches and tags: the list a window shows, and the one action a window applies to it.
//!
//! An action runs as an operation. Around a checkout stand the choice the user made for local
//! changes (kept, saved and applied again, or discarded with a recovery copy) and, when the
//! preference asks for it, the update of the submodules afterwards.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::command_observer;
use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{FailureReason, HeadState, OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::{Error, GitError, Result};
use crate::git::GitRun;
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome};
use crate::process::ChunkCallback;
use crate::repositories::recovery::{
    with_local_changes, ChangesKeptInRecovery, CheckoutRecovery, CheckoutRecoveryOutcome, LocalChangesInput,
    RecoveryContext, RepositoryLocalChangesPolicy,
};
use crate::repositories::reference::{
    apply_reference_action, read_reference_context, CommandCallback, ProgressCallback, ReferenceActionInput,
    ReferenceContextInput, ReferencePurpose, RepositoryReferenceAction, RepositoryReferenceActionKind,
    RepositoryReferenceActionRequest, RepositoryReferenceActionResult, RepositoryReferenceContext,
    StaleReferenceSnapshotError,
};
use crate::repositories::submodule::{
    apply_submodule_action, read_submodule_context, ApplySubmoduleActionInput, ReadSubmoduleContextInput,
    RepositorySubmoduleAction, RepositorySubmoduleActionResult,
};
use crate::text::truncate_utf16;

/// The longest message a reference result carries, in UTF-16 code units.
const MESSAGE_LIMIT: usize = 512;

/// What a running operation is told while a reference action works. Without it the action runs
/// silently and cannot be cancelled.
#[derive(Clone, Default)]
pub(super) struct Observers {
    cancel: Option<CancellationToken>,
    on_command: Option<CommandCallback>,
    on_progress: Option<ProgressCallback>,
    on_output: Option<ChunkCallback>,
}

impl Observers {
    fn of(handle: &OperationHandle) -> Self {
        let (progress, output) = (handle.clone(), handle.clone());
        Self {
            cancel: Some(handle.cancel.clone()),
            on_command: Some(command_observer(handle)),
            on_progress: Some(Arc::new(move |value| progress.set_progress(Some(value)))),
            on_output: Some(Arc::new(move |text| output.append_output(text))),
        }
    }
}

/// The action's kind as the contract spells it.
fn kind_name(kind: RepositoryReferenceActionKind) -> &'static str {
    use RepositoryReferenceActionKind as Kind;
    match kind {
        Kind::DeleteReferences => "delete-references",
        Kind::CreateBranch => "create-branch",
        Kind::RenameBranch => "rename-branch",
        Kind::DeleteBranch => "delete-branch",
        Kind::SetUpstream => "set-upstream",
        Kind::CheckoutBranch => "checkout-branch",
        Kind::CheckoutRemoteBranch => "checkout-remote-branch",
        Kind::CheckoutCommit => "checkout-commit",
        Kind::CreateTag => "create-tag",
        Kind::DeleteTag => "delete-tag",
        Kind::PushTag => "push-tag",
    }
}

/// A reference as the window names it, without the namespace it is in.
fn short_name(full_name: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| full_name.strip_prefix(prefix))
        .unwrap_or(full_name)
}

/// The title of the operation: the kind in words and what it names. The branch an action leads to
/// is named as well as the one it starts from.
fn operation_title(action: &RepositoryReferenceAction) -> String {
    use RepositoryReferenceAction as Action;
    let kind = kind_name(action.kind()).replace('-', " ");
    match action {
        Action::RenameBranch { full_name, name } => format!("{kind} '{}' to '{name}'", short_name(full_name)),
        Action::CheckoutRemoteBranch { full_name, name, .. } => {
            format!("{kind} '{}' as '{name}'", short_name(full_name))
        }
        Action::DeleteBranch { full_name, .. }
        | Action::SetUpstream { full_name, .. }
        | Action::CheckoutBranch { full_name, .. }
        | Action::DeleteTag { full_name, .. }
        | Action::PushTag { full_name, .. } => format!("{kind} '{}'", short_name(full_name)),
        Action::CreateBranch { name, .. } | Action::CreateTag { name, .. } => format!("{kind} '{name}'"),
        Action::CheckoutCommit { commit_id, .. } => format!("{kind} '{}'", truncate_utf16(commit_id, 7)),
        Action::DeleteReferences { full_names, .. } => {
            let tags = full_names.first().is_some_and(|name| name.starts_with("refs/tags/"));
            let noun = match (tags, full_names.len()) {
                (true, 1) => "tag",
                (true, _) => "tags",
                (false, 1) => "branch",
                (false, _) => "branches",
            };
            format!("delete {} {noun}", full_names.len())
        }
    }
}

fn context_input(session: &Session) -> Result<ReferenceContextInput> {
    let worktree = session.require_worktree()?.to_path_buf();
    Ok(ReferenceContextInput {
        repository_id: session.id().to_owned(),
        cwd: worktree.clone(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree,
        head: session.summary.head.clone(),
    })
}

/// `getReferenceContext`: the branches, tags and remotes of the tab's working tree.
pub(super) async fn reference_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositoryReferenceContext> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    let input = context_input(&session)?;
    read_reference_context(backend.runner().as_ref(), &input, ReferencePurpose::Display)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the branches and tags."))
}

fn reference_failure(error: Error) -> Error {
    if let Some(stale) = error.downcast_ref::<StaleReferenceSnapshotError>() {
        return Error::stale_snapshot(stale.to_string());
    }
    map_git_failure(error, "Git could not update the repository references.")
}

/// The result with another message, cut to what the contract allows.
fn with_message(result: RepositoryReferenceActionResult, message: String) -> RepositoryReferenceActionResult {
    let message = truncate_utf16(&message, MESSAGE_LIMIT).to_owned();
    match result {
        RepositoryReferenceActionResult::Applied {
            repository_id,
            kind,
            output,
            head,
            requires_recovery,
            ..
        } => RepositoryReferenceActionResult::Applied {
            repository_id,
            kind,
            message,
            output,
            head,
            requires_recovery,
        },
        RepositoryReferenceActionResult::Blocked {
            repository_id,
            kind,
            reason,
            output,
            can_force,
            paths,
            ..
        } => RepositoryReferenceActionResult::Blocked {
            repository_id,
            kind,
            reason,
            message,
            output,
            can_force,
            paths,
        },
    }
}

/// Why the update of the submodules after a checkout did not go through all of them.
enum SubmoduleUpdate {
    Completed,
    /// A submodule was not updated; the text is the service's.
    Stopped(String),
}

/// Updates every submodule of the top level, each with the ones nested in it. The layout each
/// update returns is the reviewed layout of the next.
async fn update_submodules(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    observers: &Observers,
) -> Result<SubmoduleUpdate> {
    let repository = ReadSubmoduleContextInput::new(input.repository_id.clone(), input.cwd.clone());
    let topology = read_submodule_context(runner, &repository).await?;
    let targets: Vec<String> = topology
        .submodules
        .iter()
        .filter(|submodule| !submodule.nested)
        .map(|submodule| submodule.id.clone())
        .collect();
    let mut snapshot = topology.snapshot;
    for submodule_id in targets {
        let update = ApplySubmoduleActionInput {
            repository: repository.clone(),
            action: RepositorySubmoduleAction::Update {
                submodule_id,
                recursive: true,
            },
            snapshot,
            cancel: observers.cancel.clone(),
            on_command: observers.on_command.clone(),
            on_progress: observers.on_progress.clone(),
            on_output: observers.on_output.clone(),
        };
        match apply_submodule_action(runner, &update).await? {
            RepositorySubmoduleActionResult::Applied { context, .. } => snapshot = context.snapshot,
            RepositorySubmoduleActionResult::Blocked { message, .. } => return Ok(SubmoduleUpdate::Stopped(message)),
        }
    }
    Ok(SubmoduleUpdate::Completed)
}

/// A refused checkout, as the error that tells [`with_local_changes`] that it did not happen.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message())]
struct NotCheckedOut(RepositoryReferenceActionResult);

/// The result of a checkout that was refused or stopped after the local changes had been saved: they
/// are back, or the message says where they are.
fn not_checked_out(error: Error) -> Result<RepositoryReferenceActionResult> {
    let (cause, kept) = ChangesKeptInRecovery::cause(&error);
    match cause.downcast_ref::<NotCheckedOut>() {
        Some(NotCheckedOut(result)) if kept => Err(Error::operation_failed(format!(
            "{} Saved changes are available in Recovery.",
            result.message()
        ))),
        Some(NotCheckedOut(result)) => Ok(result.clone()),
        None => Err(ChangesKeptInRecovery::explain(error, "The checkout")),
    }
}

/// The action itself, and after an applied checkout the update of the submodules when the user
/// asked for one. This is the work the local changes are moved out of the way for.
async fn apply_with_submodules(
    backend: &Arc<Backend>,
    runner: &dyn GitRun,
    input: ReferenceActionInput,
    policy: RepositoryLocalChangesPolicy,
    observers: &Observers,
) -> Result<RepositoryReferenceActionResult> {
    let mut result = apply_reference_action(runner, &input).await?;
    if policy != RepositoryLocalChangesPolicy::Keep && !result.is_applied() {
        return Err(Error::other(NotCheckedOut(result)));
    }
    let update_wanted = result.is_applied()
        && input.action.checks_out()
        && backend
            .productivity_preferences()
            .read()
            .await
            .map(|preferences| preferences.update_submodules_on_checkout)
            .unwrap_or(false);
    if update_wanted {
        // The checkout has already succeeded. It stays when an update refuses or fails.
        match update_submodules(runner, &input.context, observers).await {
            Ok(SubmoduleUpdate::Completed) => {}
            Ok(SubmoduleUpdate::Stopped(reason)) => {
                let message = format!("{} Submodule update stopped: {reason}", result.message());
                result = with_message(result, message);
            }
            Err(error) => {
                let what = if error.is_cancelled() {
                    "The update of the submodules was cancelled, so some may still be at another commit. Update them \
                     to finish it."
                } else {
                    "Submodule update did not finish. Inspect Submodules and Activity before continuing."
                };
                let message = format!("{} {what}", result.message());
                result = with_message(result, message);
            }
        }
    }
    Ok(result)
}

/// A completed checkout whose saved changes are not simply back: the result says what is left to
/// do and sends the window to Local Changes.
fn needing_recovery(
    result: RepositoryReferenceActionResult,
    outcome: CheckoutRecoveryOutcome,
    from_branch: bool,
) -> RepositoryReferenceActionResult {
    let RepositoryReferenceActionResult::Applied {
        repository_id,
        kind,
        message,
        output,
        head,
        ..
    } = result
    else {
        return result;
    };
    let unfinished = match &outcome {
        CheckoutRecoveryOutcome::Conflicted => "Resolve the saved changes in Local Changes.",
        CheckoutRecoveryOutcome::IndexNotRestored => {
            "The saved index could not be restored. Review the changes before continuing."
        }
        CheckoutRecoveryOutcome::NotReapplied(_) => "",
    };
    let return_to = if from_branch {
        " to return to the original branch"
    } else {
        ""
    };
    let message = match &outcome {
        CheckoutRecoveryOutcome::NotReapplied(reason) => format!("{message} {reason}"),
        _ => format!("{message} {unfinished} You can abort{return_to}. The stash is retained."),
    };
    RepositoryReferenceActionResult::Applied {
        repository_id,
        kind,
        message: truncate_utf16(&message, MESSAGE_LIMIT).to_owned(),
        output,
        head,
        requires_recovery: Some(true),
    }
}

/// `applyReferenceAction`: one action against the list the window reviewed, in the repository's
/// mutation queue.
pub(super) async fn apply_action(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &RepositoryReferenceActionRequest,
    observers: &Observers,
) -> Result<RepositoryReferenceActionResult> {
    // The queue is found without reading HEAD twice. The fresh read is made inside it.
    let cached = backend.session_without_head(owner_id, &request.id).await?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.worktree_session(owner_id, &request.id).await?;
            let context = context_input(&session)?;
            apply_in_queue(backend, &session, context, request, observers)
                .await
                .map_err(reference_failure)
        })
        .await
}

async fn apply_in_queue(
    backend: &Arc<Backend>,
    session: &Session,
    context: ReferenceContextInput,
    request: &RepositoryReferenceActionRequest,
    observers: &Observers,
) -> Result<RepositoryReferenceActionResult> {
    if observers.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(GitError::Cancelled.into());
    }
    let action = &request.action;
    let policy = action.local_changes();
    if policy != RepositoryLocalChangesPolicy::Keep
        && matches!(action, RepositoryReferenceAction::CreateBranch { checkout: false, .. })
    {
        return Err(Error::invalid_request(
            "Local changes can only be handled when checking out the new branch.",
        ));
    }
    let runner = backend.runner();
    let runner = runner.as_ref();
    // The reference list must be the reviewed one before any local change is saved.
    if policy != RepositoryLocalChangesPolicy::Keep {
        let current = read_reference_context(runner, &context, ReferencePurpose::Checkout).await?;
        if current.snapshot != request.snapshot {
            return Err(StaleReferenceSnapshotError.into());
        }
    }
    let recovery = RecoveryContext {
        id: &request.id,
        cwd: &context.cwd,
        git_dir: session.git_dir(),
        head: &session.summary.head,
    };
    let local_changes = LocalChangesInput {
        policy,
        expected: action.changes_snapshot(),
        title: kind_name(action.kind()),
        cancel: observers.cancel.as_ref(),
    };
    let input = ReferenceActionInput {
        context: context.clone(),
        action: action.clone(),
        snapshot: request.snapshot.clone(),
        on_output: observers.on_output.clone(),
        on_progress: observers.on_progress.clone(),
        on_command: observers.on_command.clone(),
        cancel: observers.cancel.clone(),
    };
    let from_branch = session.summary.head.state == HeadState::Branch;
    let unfinished: CheckoutRecovery<'_, RepositoryReferenceActionResult> =
        Box::new(move |result, outcome| needing_recovery(result, outcome, from_branch));
    with_local_changes(
        runner,
        recovery,
        local_changes,
        || apply_with_submodules(backend, runner, input, policy, observers),
        Some(unfinished),
    )
    .await
    .or_else(not_checked_out)
}

/// `startReferenceAction`: the action as an operation of the window.
pub(super) fn start_reference_action(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryReferenceActionRequest,
) -> Result<RepositoryOperation> {
    backend.operation_session(owner_id, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Reference,
        source: OperationSource::User,
        title: operation_title(&request.action),
        command: String::new(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        let value = apply_action(&work, owner_id, &request, &Observers::of(&handle)).await?;
        let outcome = if value.is_applied() {
            OperationOutcome::succeeded(value.message(), value.output())
        } else if handle.is_cancelled() {
            // The message says what became of the action.
            OperationOutcome::failed(value.message(), value.output()).reason(FailureReason::Cancelled)
        } else {
            OperationOutcome::failed(value.message(), value.output())
        };
        Ok(outcome.result(OperationResult::new("reference", &value)?))
    })
}
