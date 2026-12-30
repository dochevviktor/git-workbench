//! Merge and rebase, history operations, interactive rebase and recovery: what is read before
//! one of them, and the operation that carries it out.

use std::sync::Arc;

use super::{recovery_context, reference_context};
use crate::backend::{map_git_failure, Backend, MutationTrust};
use crate::dto::{FailureReason, OperationKind, OperationSource, RepositoryHead, RepositoryOperation};
use crate::error::{Error, Result};
use crate::ipc::{Caller, OwnerId};
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::history_operation::{
    read_history_operation_preview, run_history_operation, HistoryOperationInput, HistoryOperationRequestError,
    RepositoryHistoryOperationKind, RepositoryHistoryOperationPreview, RepositoryHistoryOperationPreviewRequest,
    RepositoryHistoryOperationRequest, StaleHistoryOperationError,
};
use crate::repositories::interactive_rebase::{
    conflicts_were_reused, has_conflicts, read_interactive_rebase_plan, run_interactive_rebase,
    InteractiveRebaseContext, InteractiveRebaseRequestError, RepositoryInteractiveRebasePlan,
    RepositoryInteractiveRebasePlanRequest, RepositoryInteractiveRebaseRequest, StaleInteractiveRebasePlanError,
    REUSED_RESOLUTIONS,
};
use crate::repositories::merge_rebase::{
    read_merge_rebase_preview, run_merge_rebase, MergeRebaseKind, MergeRebaseRequestError,
    RepositoryMergeRebasePreview, RepositoryMergeRebasePreviewRequest, RepositoryMergeRebaseRequest,
};
use crate::repositories::network::display_output;
use crate::repositories::recovery::{
    preview_local_changes, read_recovery, recover, RepositoryLocalChangesPreview, RepositoryRecoveryAction,
    RepositoryRecoveryRequest, RepositoryRecoveryState,
};
use crate::repositories::reference::StaleReferenceSnapshotError;
use crate::text::truncate_utf16;

/// The first seven digits of a commit, as a title names it.
fn abbreviated(commit_id: &str) -> &str {
    commit_id.get(..7).unwrap_or(commit_id)
}

/// A reference as a title names it: without the namespace of branches, remotes or tags.
fn short_source(full_name: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|namespace| full_name.strip_prefix(namespace))
        .unwrap_or(full_name)
}

/// What a stash or a discard would take away, with the token a later request names.
pub(super) async fn local_changes(
    backend: &Backend,
    owner_id: OwnerId,
    id: &str,
) -> Result<RepositoryLocalChangesPreview> {
    let session = backend.worktree_session(owner_id, id).await?;
    preview_local_changes(backend.runner().as_ref(), recovery_context(&session, id)?).await
}

pub(super) async fn recovery(backend: &Backend, owner_id: OwnerId, id: &str) -> Result<RepositoryRecoveryState> {
    let session = backend.worktree_session(owner_id, id).await?;
    read_recovery(backend.runner().as_ref(), recovery_context(&session, id)?).await
}

/// Carries out one recovery action. A Git command that failed ends the operation with what Git
/// said; every other failure is the operation's error.
pub(super) fn start_recovery(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryRecoveryRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Recovery,
        source: OperationSource::User,
        title: "Recover repository".to_owned(),
        command: format!("Git recovery: {}", request.action.as_str()),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let context = recovery_context(&session, &request.id)?;
            match recover(work.runner().as_ref(), context, &request, &handle.cancel).await {
                Ok(None) => Ok(OperationOutcome::succeeded(
                    "Recovery action completed. Saved Git stashes are retained.",
                    "",
                )),
                Ok(Some(note)) => Ok(OperationOutcome::succeeded(
                    format!("Recovery action completed. {note}"),
                    "",
                )),
                Err(error) => {
                    let Some(command) = error.git_command() else {
                        return Err(error);
                    };
                    let output = display_output(&command.stdout, &command.stderr);
                    // Git went on to the next commit of a rebase or a series.
                    let goes_on = matches!(
                        request.action,
                        RepositoryRecoveryAction::Continue | RepositoryRecoveryAction::Skip
                    );
                    if goes_on && conflicts_were_reused(work.runner().as_ref(), context.cwd).await {
                        return Ok(OperationOutcome::failed(
                            format!(
                                "The next commit stopped. {REUSED_RESOLUTIONS} Review them in Local Changes, then \
                                 continue, skip, or abort from Recovery."
                            ),
                            output,
                        )
                        .reason(FailureReason::Conflict));
                    }
                    if goes_on
                        && has_conflicts(work.runner().as_ref(), context.cwd)
                            .await
                            .unwrap_or(false)
                    {
                        return Ok(OperationOutcome::failed(
                            "The next commit stopped with conflicts. Resolve and stage the files, then continue, skip, \
                             or abort from Recovery.",
                            output,
                        )
                        .reason(FailureReason::Conflict));
                    }
                    let message = match truncate_utf16(&output, 400) {
                        "" => "Git could not finish this recovery action.",
                        shown => shown,
                    };
                    Ok(OperationOutcome::failed(message, output.as_str()).reason(FailureReason::Other))
                }
            }
        })
        .await
    })
}

/// The failure of a merge or a rebase that did not start.
fn merge_rebase_failure(error: Error) -> Error {
    if error.downcast_ref::<StaleReferenceSnapshotError>().is_some() {
        return Error::stale_snapshot("The branch changed before the merge or rebase could start. Review it again.");
    }
    if let Some(refused) = error.downcast_ref::<MergeRebaseRequestError>() {
        return Error::operation_failed(refused.message.clone());
    }
    map_git_failure(error, "Git could not start the merge or rebase.")
}

/// Predicts a merge or a rebase.
pub(super) async fn merge_rebase_preview(
    backend: &Backend,
    owner_id: OwnerId,
    request: &RepositoryMergeRebasePreviewRequest,
) -> Result<RepositoryMergeRebasePreview> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let context = reference_context(&session, &request.id)?;
    read_merge_rebase_preview(backend.runner().as_ref(), &context, request)
        .await
        .map_err(|error| match error.downcast_ref::<MergeRebaseRequestError>() {
            Some(refused) => Error::operation_failed(refused.message.clone()),
            None => map_git_failure(error, "Git could not prepare the merge or rebase."),
        })
}

/// The title of a rebase of `head` on `source`.
fn rebase_title(head: &RepositoryHead, source: &str) -> String {
    let branch = head.name.as_deref().unwrap_or("current branch");
    format!("Rebase '{branch}' on '{source}'")
}

fn reset_title(head: &RepositoryHead, mode: &str) -> String {
    format!("Reset '{}' ({mode})", head.name.as_deref().unwrap_or("HEAD"))
}

pub(super) fn start_merge_rebase(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryMergeRebaseRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    let source = short_source(request.action.source_full_name());
    let (kind, title, command) = match request.action.kind() {
        MergeRebaseKind::Merge => (OperationKind::Merge, format!("Merge '{source}'"), "git merge"),
        MergeRebaseKind::Rebase => (
            OperationKind::Rebase,
            rebase_title(&cached.summary.head, source),
            "git rebase",
        ),
    };
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind,
        source: OperationSource::User,
        title,
        command: command.to_owned(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let context = reference_context(&session, &request.id)?;
            if request.action.kind() == MergeRebaseKind::Rebase {
                // Another branch may have been checked out outside the application.
                handle.set_title(&rebase_title(
                    &context.head,
                    short_source(request.action.source_full_name()),
                ));
            }
            run_merge_rebase(work.runner().as_ref(), &context, &request.action, &handle)
                .await
                .map_err(merge_rebase_failure)
        })
        .await
    })
}

/// The failure of a history operation or of its preview, when nothing was changed.
fn history_operation_failure(error: Error, fallback: &str) -> Error {
    if let Some(refused) = error.downcast_ref::<HistoryOperationRequestError>() {
        return Error::operation_failed(refused.message.clone());
    }
    map_git_failure(error, fallback)
}

pub(super) async fn history_operation_preview(
    backend: &Backend,
    owner_id: OwnerId,
    request: &RepositoryHistoryOperationPreviewRequest,
) -> Result<RepositoryHistoryOperationPreview> {
    let session = backend.worktree_session(owner_id, request.id()).await?;
    let context = reference_context(&session, request.id())?;
    read_history_operation_preview(backend.runner().as_ref(), request, &context)
        .await
        .map_err(|error| history_operation_failure(error, "Git could not prepare that history operation."))
}

/// Cherry-picks, reverts or resets.
pub(super) fn start_history_operation(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryHistoryOperationRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    let action = &request.action;
    let (kind, title) = match action.kind() {
        RepositoryHistoryOperationKind::Reset => {
            let mode = action.mode().map_or("", |mode| mode.as_str());
            (OperationKind::Reset, reset_title(&cached.summary.head, mode))
        }
        RepositoryHistoryOperationKind::CherryPick => (
            OperationKind::CherryPick,
            format!("Cherry-pick '{}'", abbreviated(action.target())),
        ),
        RepositoryHistoryOperationKind::Revert => (
            OperationKind::Revert,
            format!("Revert '{}'", abbreviated(action.target())),
        ),
    };
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind,
        source: OperationSource::User,
        title,
        command: format!("git {}", action.kind().as_str()),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let input = HistoryOperationInput {
                context: reference_context(&session, &request.id)?,
                action: request.action.clone(),
                handle: handle.clone(),
            };
            if let Some(mode) = request.action.mode() {
                handle.set_title(&reset_title(&input.context.head, mode.as_str()));
            }
            run_history_operation(work.runner().as_ref(), &input)
                .await
                .map_err(|error| {
                    if error.downcast_ref::<StaleHistoryOperationError>().is_some() {
                        return Error::stale_snapshot(error.to_string());
                    }
                    history_operation_failure(error, "Git could not complete that history operation.")
                })
        })
        .await
    })
}

/// The failure of an interactive rebase or of its plan, when the plan itself was refused.
fn interactive_rebase_failure(error: Error, fallback: &str) -> Error {
    if let Some(refused) = error.downcast_ref::<InteractiveRebaseRequestError>() {
        return Error::operation_failed(refused.message.clone());
    }
    if error.downcast_ref::<StaleInteractiveRebasePlanError>().is_some() {
        return Error::stale_snapshot(error.to_string());
    }
    map_git_failure(error, fallback)
}

pub(super) async fn interactive_rebase_plan(
    backend: &Backend,
    owner_id: OwnerId,
    request: &RepositoryInteractiveRebasePlanRequest,
) -> Result<RepositoryInteractiveRebasePlan> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let context = InteractiveRebaseContext {
        repository_id: &request.id,
        cwd: session.require_worktree()?,
        git_dir: session.git_dir(),
    };
    read_interactive_rebase_plan(backend.runner().as_ref(), context, request)
        .await
        .map_err(|error| interactive_rebase_failure(error, "Git could not read the interactive rebase plan."))
}

pub(super) fn start_interactive_rebase(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryInteractiveRebaseRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    // An empty base is the root, as it was for the original's test of truth.
    let title = match request.onto_commit_id.as_deref().filter(|base| !base.is_empty()) {
        Some(base) => format!("Interactive rebase to {}", abbreviated(base)),
        None => "Interactive rebase from root".to_owned(),
    };
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Rebase,
        source: OperationSource::User,
        title,
        command: "git rebase --interactive".to_owned(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let context = InteractiveRebaseContext {
                repository_id: &request.id,
                cwd: session.require_worktree()?,
                git_dir: session.git_dir(),
            };
            run_interactive_rebase(work.runner().as_ref(), context, &request, &handle)
                .await
                .map_err(|error| interactive_rebase_failure(error, "Git could not start the interactive rebase."))
        })
        .await
    })
}
