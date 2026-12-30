//! Bisect: its state, and its steps as operations.

use std::sync::Arc;

use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::Result;
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::bisect::{
    apply_bisect_action, read_bisect_context, BisectContextInput, RepositoryBisectActionRequest,
    RepositoryBisectContext,
};

fn input(session: &Session) -> Result<BisectContextInput> {
    Ok(BisectContextInput {
        repository_id: session.id().to_owned(),
        cwd: session.require_worktree()?.to_path_buf(),
        git_dir: session.git_dir().to_path_buf(),
    })
}

/// `getBisect`.
pub(super) async fn bisect_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositoryBisectContext> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    read_bisect_context(backend.runner().as_ref(), &input(&session)?)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the bisect state."))
}

fn message(value: &RepositoryBisectContext) -> String {
    match &value.first_bad {
        Some(commit) => format!("First bad commit: {commit}"),
        None if !value.candidates.is_empty() => "Skipped commits prevent a unique result.".to_owned(),
        None if value.active => "Bisect state updated.".to_owned(),
        None => "Bisect stopped; original checkout restored.".to_owned(),
    }
}

/// `startBisectOperation`.
pub(super) fn start_bisect_operation(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryBisectActionRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Bisect,
        source: OperationSource::User,
        title: format!("Bisect: {}", request.action.as_str()),
        command: format!("git bisect {}", request.action.as_str()),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(owner_id, &request.id).await?;
            let value = apply_bisect_action(
                work.runner().as_ref(),
                &input(&session)?,
                &request,
                Some(handle.cancel.clone()),
            )
            .await
            .map_err(|error| map_git_failure(error, "Git could not complete the bisect step."))?;
            Ok(OperationOutcome::succeeded(message(&value), "").result(OperationResult::new("bisect", &value)?))
        })
        .await
    })
}
