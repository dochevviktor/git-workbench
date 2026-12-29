//! Linked worktrees: the list, the lifecycle actions as operations, and the path behind a
//! worktree a window asks to open.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use super::command_observer;
use crate::backend::{map_git_failure, Backend, MutationTrust, Session, WorktreeLocator};
use crate::dto::{FailureReason, OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::worktree::{
    apply_worktree_action, read_registered_path, read_worktree_context, RepositoryWorktreeAction,
    RepositoryWorktreeActionKind, RepositoryWorktreeActionRequest, RepositoryWorktreeActionResult,
    RepositoryWorktreeContext, RepositoryWorktreeFailureReason, StaleWorktreeSnapshotError, WorktreeActionInput,
    WorktreeContextInput,
};

fn context_input(session: &Session) -> WorktreeContextInput {
    WorktreeContextInput {
        repository_id: session.id().to_owned(),
        cwd: session.cwd().to_path_buf(),
        common_dir: session.common_dir().to_path_buf(),
        current_worktree_path: session.worktree_path().map(Path::to_path_buf),
    }
}

/// `getWorktrees`: every worktree the repository of the tab has registered.
pub(super) async fn worktree_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositoryWorktreeContext> {
    let session = backend.session_without_head(owner_id, repository_id).await?;
    read_worktree_context(backend.runner().as_ref(), &context_input(&session))
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the linked worktrees."))
}

/// The worktree branch of `resolveLocation`: an identifier selects among the worktrees Git has
/// registered for the open repository, and names nothing else.
pub(super) struct RegisteredWorktrees;

#[async_trait]
impl WorktreeLocator for RegisteredWorktrees {
    async fn worktree_path(
        &self,
        backend: &Arc<Backend>,
        owner_id: OwnerId,
        repository_id: &str,
        worktree_id: &str,
    ) -> Result<Option<String>> {
        let context = worktree_context(backend, owner_id, repository_id).await?;
        Ok(context
            .worktrees
            .into_iter()
            .find(|worktree| worktree.id == worktree_id)
            .map(|worktree| worktree.path))
    }
}

fn kind_name(kind: RepositoryWorktreeActionKind) -> &'static str {
    use RepositoryWorktreeActionKind as Kind;
    match kind {
        Kind::Create => "create",
        Kind::CreateDetached => "create-detached",
        Kind::Lock => "lock",
        Kind::Unlock => "unlock",
        Kind::Remove => "remove",
        Kind::Prune => "prune",
    }
}

fn operation_title(kind: RepositoryWorktreeActionKind) -> &'static str {
    use RepositoryWorktreeActionKind as Kind;
    match kind {
        Kind::Create | Kind::CreateDetached => "Create worktree",
        Kind::Remove => "Remove worktree",
        Kind::Prune => "Prune worktrees",
        Kind::Lock => "Lock worktree",
        Kind::Unlock => "Unlock worktree",
    }
}

/// The reason the Activity list shows for a refused action.
fn failure_reason(value: &RepositoryWorktreeActionResult) -> Option<FailureReason> {
    value.reason().map(|reason| match reason {
        RepositoryWorktreeFailureReason::Dirty => FailureReason::LocalChanges,
        _ => FailureReason::Other,
    })
}

fn worktree_failure(error: Error) -> Error {
    if let Some(stale) = error.downcast_ref::<StaleWorktreeSnapshotError>() {
        return Error::stale_snapshot(stale.to_string());
    }
    map_git_failure(error, "Git could not update the linked worktrees.")
}

/// `startWorktreeOperation`: one lifecycle action as an operation of the window.
pub(super) fn start_worktree_operation(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryWorktreeActionRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let kind = request.action.kind();
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Worktree,
        source: OperationSource::User,
        title: operation_title(kind).to_owned(),
        command: format!("git worktree {}", kind_name(kind)),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.session_without_head(owner_id, &request.id).await?;
            let input = WorktreeActionInput {
                context: context_input(&session),
                action: request.action.clone(),
                snapshot: request.snapshot.clone(),
                cancel: Some(handle.cancel.clone()),
                on_command: Some(command_observer(&handle)),
            };
            // The path is read before the removal: afterwards nothing names it.
            let registered = async || match &request.action {
                RepositoryWorktreeAction::Remove { worktree_id, .. } => {
                    read_registered_path(work.runner().as_ref(), &context_input(&session), worktree_id).await
                }
                _ => Ok(None),
            };
            let removing = registered().await.unwrap_or_default();
            let value = apply_worktree_action(work.runner().as_ref(), input).await;
            if let Some(path) = removing {
                // Git forgets the worktree also when it could not delete all of its files, or was
                // stopped after that. What is left is no repository: no tab of any window may keep
                // reading in it.
                if matches!(registered().await, Ok(None)) {
                    work.close_removed_repository_tabs(&path, Some(&session.summary.common_dir), false)
                        .await;
                }
            }
            let value = value.map_err(worktree_failure)?;
            let outcome = if value.is_applied() {
                OperationOutcome::succeeded(value.message(), value.output())
            } else {
                OperationOutcome::failed(value.message(), value.output())
            };
            let outcome = match failure_reason(&value) {
                Some(reason) => outcome.reason(reason),
                None => outcome,
            };
            Ok(outcome.result(OperationResult::new("worktree", &value)?))
        })
        .await
    })
}
