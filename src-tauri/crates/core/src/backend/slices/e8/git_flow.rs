//! Git-flow: its configuration and state, and its actions as operations.

use std::sync::Arc;

use crate::backend::slices::e3::command_observer;
use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{FailureReason, OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::gitflow::{
    apply_git_flow_action, read_git_flow_context, GitFlowActionInput, GitFlowContextInput, GitFlowSnapshotError,
    RepositoryGitFlowAction, RepositoryGitFlowActionRequest, RepositoryGitFlowContext, RepositoryGitFlowFailureReason,
    RepositoryGitFlowType,
};

fn input(session: &Session) -> Result<GitFlowContextInput> {
    let worktree = session.require_worktree()?;
    Ok(GitFlowContextInput {
        repository_id: session.id().to_owned(),
        cwd: worktree.to_path_buf(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree.to_path_buf(),
    })
}

/// `getGitFlow`.
pub(super) async fn git_flow_context(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositoryGitFlowContext> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    read_git_flow_context(backend.runner().as_ref(), &input(&session)?)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the Git-flow configuration."))
}

fn type_name(topic: RepositoryGitFlowType) -> &'static str {
    match topic {
        RepositoryGitFlowType::Feature => "feature",
        RepositoryGitFlowType::Release => "release",
        RepositoryGitFlowType::Hotfix => "hotfix",
    }
}

/// The title of the operation, and the subcommand it shows until the first command runs.
fn title_and_kind(action: &RepositoryGitFlowAction) -> (String, &'static str) {
    use RepositoryGitFlowAction as Action;
    match action {
        Action::Initialize { .. } => ("Initialize Git-flow".to_owned(), "initialize"),
        Action::Start { topic, name, .. } => (format!("Start {} '{name}'", type_name(*topic)), "start"),
        Action::Finish { topic, name, .. } => (format!("Finish {} '{name}'", type_name(*topic)), "finish"),
        Action::Continue { .. } => ("Continue Git-flow finish".to_owned(), "continue"),
        Action::Stop { .. } => ("Stop Git-flow finish".to_owned(), "stop"),
    }
}

fn failure_reason(reason: RepositoryGitFlowFailureReason) -> FailureReason {
    match reason {
        RepositoryGitFlowFailureReason::Dirty => FailureReason::LocalChanges,
        RepositoryGitFlowFailureReason::Conflict => FailureReason::Conflict,
        _ => FailureReason::Other,
    }
}

fn git_flow_failure(error: Error) -> Error {
    if let Some(stale) = error.downcast_ref::<GitFlowSnapshotError>() {
        return Error::stale_snapshot(stale.to_string());
    }
    map_git_failure(error, "Git could not complete the Git-flow action.")
}

/// `startGitFlowOperation`. A refused action is a failed operation that carries its result.
pub(super) fn start_git_flow_operation(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryGitFlowActionRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let (title, kind) = title_and_kind(&request.action);
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::GitFlow,
        source: OperationSource::User,
        title,
        command: format!("git flow {kind}"),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(owner_id, &request.id).await?;
            let input = GitFlowActionInput {
                context: input(&session)?,
                action: request.action.clone(),
                cancel: Some(handle.cancel.clone()),
                on_command: Some(command_observer(&handle)),
            };
            let value = apply_git_flow_action(work.runner().as_ref(), &input)
                .await
                .map_err(git_flow_failure)?;
            let outcome = if value.is_applied() {
                OperationOutcome::succeeded(value.message(), value.output())
            } else {
                OperationOutcome::failed(value.message(), value.output())
            };
            let outcome = match value.reason() {
                Some(reason) => outcome.reason(failure_reason(reason)),
                None => outcome,
            };
            Ok(outcome.result(OperationResult::new("git-flow", &value)?))
        })
        .await
    })
}
