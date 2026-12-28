//! Lean Branching: its state, and its three steps as operations.

use std::sync::Arc;

use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{OperationKind, OperationSource, RepositoryOperation};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::operations::OperationDescriptor;
use crate::repositories::lean_branching::{
    read_lean_context, run_lean_action, LeanInput, RepositoryLeanAction, RepositoryLeanContext, RepositoryLeanRead,
};
use crate::repositories::reference::StaleReferenceSnapshotError;

fn input(session: &Session) -> Result<LeanInput> {
    let worktree = session.require_worktree()?;
    Ok(LeanInput {
        repository_id: session.id().to_owned(),
        cwd: worktree.to_path_buf(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree.to_path_buf(),
    })
}

/// `getLean`.
pub(super) async fn lean_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &RepositoryLeanRead,
) -> Result<RepositoryLeanContext> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    read_lean_context(backend.runner().as_ref(), &input(&session)?, request.base.as_deref())
        .await
        .map_err(|error| map_git_failure(error, "Git could not read Lean Branching state."))
}

fn lean_failure(error: Error) -> Error {
    if let Some(stale) = error.downcast_ref::<StaleReferenceSnapshotError>() {
        return Error::stale_snapshot(stale.to_string());
    }
    map_git_failure(
        error,
        "Git could not complete Lean Branching. Check Activity and Recovery before retrying.",
    )
}

/// `startLean`. The service shows each command it runs, so none is shown before the first.
pub(super) fn start_lean(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryLeanAction,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::LeanBranching,
        source: OperationSource::User,
        title: format!("Lean Branching: {}", request.kind.as_str()),
        command: String::new(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(owner_id, &request.id).await?;
            run_lean_action(work.runner().as_ref(), &input(&session)?, &request, &handle)
                .await
                .map_err(lean_failure)
        })
        .await
    })
}
