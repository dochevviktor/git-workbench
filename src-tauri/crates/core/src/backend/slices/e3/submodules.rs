//! Submodules: the list, the comparison of a changed gitlink, the lifecycle actions as
//! operations, and a child opened as a tab of its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::command_observer;
use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{
    FailureReason, OperationKind, OperationResult, OperationSource, RepositoryOperation, RepositorySummary,
};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::submodule::{
    apply_to_submodule_context, read_submodule_comparison, read_submodule_context, ApplySubmoduleActionInput,
    ReadSubmoduleContextInput, RepositorySubmoduleAction, RepositorySubmoduleActionRequest,
    RepositorySubmoduleActionResult, RepositorySubmoduleComparison, RepositorySubmoduleComparisonRequest,
    RepositorySubmoduleContext, RepositorySubmoduleFailureReason, StaleSubmoduleSnapshotError,
};

const NOT_REGISTERED: &str = "That submodule is no longer registered.";

/// The child's directory: its path, which the service keeps relative and inside the working
/// tree, below the working tree of the opened repository.
fn child_directory(worktree: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(worktree.to_path_buf(), |directory, part| directory.join(part))
}

/// `getSubmodules`: every submodule of the tab's working tree, parents before their children.
/// The children are repositories of their own, so the read needs the repository to be trusted.
pub(super) async fn submodule_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositorySubmoduleContext> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    read_context(backend, &session).await
}

async fn read_context(backend: &Arc<Backend>, session: &Session) -> Result<RepositorySubmoduleContext> {
    let input = ReadSubmoduleContextInput::new(session.id(), session.require_worktree()?);
    backend
        .authorized(session.common_dir(), || async {
            read_submodule_context(backend.runner().as_ref(), &input).await
        })
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the repository submodules."))
}

/// `getSubmoduleComparison`: the commits between the two sides of a staged or unstaged gitlink.
pub(super) async fn submodule_comparison(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &RepositorySubmoduleComparisonRequest,
) -> Result<RepositorySubmoduleComparison> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let worktree = session.require_worktree()?;
    let context = read_context(backend, &session).await?;
    let submodule = context
        .submodules
        .iter()
        .find(|submodule| submodule.id == request.submodule_id)
        .ok_or_else(|| Error::invalid_request(NOT_REGISTERED))?;
    backend
        .authorized(session.common_dir(), || async {
            read_submodule_comparison(backend.runner().as_ref(), worktree, submodule, request.area).await
        })
        .await
        .map_err(|error| map_git_failure(error, "Git could not compare the two commits of that submodule."))
}

fn operation_title(action: &RepositorySubmoduleAction) -> String {
    match action {
        RepositorySubmoduleAction::Add { path, .. } => format!("Add submodule '{path}'"),
        RepositorySubmoduleAction::Remove { .. } => "Remove submodule".to_owned(),
        RepositorySubmoduleAction::Init { .. } => "Init submodule".to_owned(),
        RepositorySubmoduleAction::Update { .. } => "Update submodule".to_owned(),
        RepositorySubmoduleAction::Sync { .. } => "Sync submodule".to_owned(),
    }
}

fn kind_name(action: &RepositorySubmoduleAction) -> &'static str {
    match action {
        RepositorySubmoduleAction::Add { .. } => "add",
        RepositorySubmoduleAction::Init { .. } => "init",
        RepositorySubmoduleAction::Update { .. } => "update",
        RepositorySubmoduleAction::Sync { .. } => "sync",
        RepositorySubmoduleAction::Remove { .. } => "remove",
    }
}

/// The reason the Activity list shows for a refused or failed action.
fn failure_reason(value: &RepositorySubmoduleActionResult) -> Option<FailureReason> {
    use RepositorySubmoduleFailureReason as Reason;
    value.reason().map(|reason| match reason {
        Reason::Dirty => FailureReason::LocalChanges,
        Reason::Conflict => FailureReason::Conflict,
        Reason::Missing | Reason::NotFound => FailureReason::NotFound,
        _ => FailureReason::Other,
    })
}

/// What a stopped action says of itself. Git is ended in the middle of a clone or a checkout, or
/// between the submodules of a recursive update, and takes nothing back. The clone of a submodule
/// that was not registered yet has been removed; `nothing_added` says that nothing is at its path.
fn stopped(action: &RepositorySubmoduleAction, error: &Error, nothing_added: bool) -> Option<OperationOutcome> {
    let (how, reason) = if error.is_cancelled() {
        ("was cancelled", FailureReason::Cancelled)
    } else if error.is_timeout() {
        ("took too long and was stopped", FailureReason::Timeout)
    } else {
        return None;
    };
    let (what, next) = match action {
        RepositorySubmoduleAction::Add { .. } => (
            "Adding the submodule",
            "If it is listed, update it to finish. Otherwise look at its folder before adding it again.",
        ),
        RepositorySubmoduleAction::Init { .. } => ("Initializing the submodule", "Update the submodule to finish it."),
        RepositorySubmoduleAction::Update { .. } => ("Updating the submodule", "Update it again to finish it."),
        RepositorySubmoduleAction::Sync { .. } => ("Synchronizing the submodule", "Synchronize it again to finish it."),
        RepositorySubmoduleAction::Remove { .. } => (
            "Removing the submodule",
            "Look at Local Changes before removing it again.",
        ),
    };
    let message = if nothing_added {
        format!("{what} {how}. Nothing was added.")
    } else {
        format!("{what} {how}. Part of the work may remain. {next}")
    };
    Some(OperationOutcome::failed(message, "").reason(reason))
}

fn submodule_failure(error: Error) -> Error {
    if let Some(stale) = error.downcast_ref::<StaleSubmoduleSnapshotError>() {
        return Error::stale_snapshot(stale.to_string());
    }
    map_git_failure(error, "Git could not update the repository submodule.")
}

/// `startSubmoduleOperation`: one lifecycle action as an operation of the window.
pub(super) fn start_submodule_operation(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositorySubmoduleActionRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Submodule,
        source: OperationSource::User,
        title: operation_title(&request.action),
        command: format!("git submodule {}", kind_name(&request.action)),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(owner_id, &request.id).await?;
            let worktree = session.require_worktree()?;
            let applied = async {
                let (progress, output) = (handle.clone(), handle.clone());
                let input = ApplySubmoduleActionInput {
                    repository: ReadSubmoduleContextInput::new(request.id.clone(), worktree),
                    action: request.action.clone(),
                    snapshot: request.snapshot.clone(),
                    cancel: Some(handle.cancel.clone()),
                    on_command: Some(command_observer(&handle)),
                    on_progress: Some(Arc::new(move |value| progress.set_progress(Some(value)))),
                    on_output: Some(Arc::new(move |line| output.append_output(line))),
                };
                let runner = work.runner();
                let current = read_submodule_context(runner.as_ref(), &input.repository).await?;
                // The child's path is taken before the removal: afterwards nothing names it.
                let removed = match &request.action {
                    RepositorySubmoduleAction::Remove { submodule_id, .. } => current
                        .submodules
                        .iter()
                        .find(|submodule| submodule.id == *submodule_id)
                        .map(|submodule| child_directory(worktree, &submodule.path)),
                    _ => None,
                };
                let value = apply_to_submodule_context(runner.as_ref(), &input, current).await?;
                if let Some(directory) = removed.filter(|_| value.is_applied()) {
                    // The child and everything nested in it is gone: no tab may keep reading there.
                    work.close_removed_repository_tabs(&directory.to_string_lossy(), None, true)
                        .await;
                }
                Ok(value)
            };
            let value = match applied.await {
                Ok(value) => value,
                Err(error) => {
                    let nothing_added = match &request.action {
                        RepositorySubmoduleAction::Add { path, .. } => {
                            let directory = child_directory(worktree, path);
                            tokio::fs::symlink_metadata(directory).await.is_err()
                        }
                        _ => false,
                    };
                    return match stopped(&request.action, &error, nothing_added) {
                        Some(outcome) => Ok(outcome),
                        None => Err(submodule_failure(error)),
                    };
                }
            };
            let outcome = if value.is_applied() {
                OperationOutcome::succeeded(value.message(), value.output())
            } else {
                OperationOutcome::failed(value.message(), value.output())
            };
            let outcome = match failure_reason(&value) {
                Some(reason) => outcome.reason(reason),
                None => outcome,
            };
            Ok(outcome.result(OperationResult::new("submodule", &value)?))
        })
        .await
    })
}

/// `openSubmodule`: the child as a tab of the calling window, named after its parent.
pub(super) async fn open_submodule(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
    submodule_id: &str,
) -> Result<RepositorySummary> {
    let parent = backend.worktree_session(owner_id, repository_id).await?;
    let context = read_context(backend, &parent).await?;
    let submodule = context
        .submodules
        .iter()
        .find(|submodule| submodule.id == submodule_id)
        .ok_or_else(|| Error::invalid_request(NOT_REGISTERED))?;
    if !submodule.initialized {
        return Err(Error::unavailable(format!(
            "The submodule '{}' is not initialized. Update it before opening the child repository.",
            submodule.path
        )));
    }
    let directory = child_directory(parent.require_worktree()?, &submodule.path);
    let name = format!("{}: {}", parent.summary.name, submodule.name);
    backend.open(owner_id, &directory.to_string_lossy(), Some(&name)).await
}
