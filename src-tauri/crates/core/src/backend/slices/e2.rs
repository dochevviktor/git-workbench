//! The facade slice for staging, commits, conflicts, stashes and partial stashes.
//!
//! Every channel does what its handler in `register.ts` and its method of the old
//! `RepositoryService` did, in the same order: the window's session, the checks before the queue,
//! the mutation queue or an operation, the service, and the service's errors as the failures a
//! window is shown. The slice keeps no state of its own.

mod stash_action;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::backend::{map_git_failure, operation_cancellation, Backend, MutationTrust, Session};
use crate::dto::{FailureReason, OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::{Error, GitError, Result};
use crate::ipc::{channels, Caller, OwnerId, RepositorySession, Router};
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::commit::{
    commit_changes, read_amend_changes, read_commit_context, AmendUnavailableError, CommitCommandObserver,
    CommitContextInput, CommitOutcome, RepositoryAmendChanges, RepositoryCommitContext, RepositoryCommitRequest,
    RepositoryCommitResult, StaleCommitSnapshotError,
};
use crate::repositories::conflict::{
    read_conflict_state, resolve_conflict, ConflictContext, RepositoryConflictRequest, RepositoryConflictState,
    RepositoryResolveConflictRequest, StaleConflictSnapshotError,
};
use crate::repositories::partial_stash::{RepositoryStashAction, RepositoryStashActionRequest};
use crate::repositories::pending_operation::ConflictRequestError;
use crate::repositories::recovery::RecoveryContext;
use crate::repositories::revision::RevisionPathError;
use crate::repositories::staging::{
    apply_working_change, preview_discard, ApplyWorkingChangeInput, PreviewDiscardInput, RepositoryDiscardPreview,
    RepositoryDiscardPreviewRequest, RepositoryWorkingChangeActionRequest, RepositoryWorkingChangeActionResult,
    StaleWorkingSnapshotError, WorkingChangeActionError,
};
use crate::repositories::stash::{
    read_stash_details, read_stashes, ReadStashDetailsInput, RepositoryStashDetails, RepositoryStashDetailsRequest,
    RepositoryStashEntry, StashNotFoundError,
};
use crate::repositories::working_tree::{read_working_changes, ReadWorkingChangesInput};
use stash_action::{quoted, run_stash_action};

/// The failure of a change to the working tree or the index, of its preview, or of a stash that
/// is made from them. What the staging services say themselves is shown as they say it.
fn working_change_failure(error: Error, fallback: &str) -> Error {
    if error.downcast_ref::<StaleWorkingSnapshotError>().is_some() {
        return Error::stale_snapshot(error.to_string());
    }
    if let Some(RevisionPathError(message)) = error.downcast_ref::<RevisionPathError>() {
        return Error::stale_snapshot(message.clone());
    }
    if let Some(WorkingChangeActionError(message)) = error.downcast_ref::<WorkingChangeActionError>() {
        return Error::operation_failed(message.clone());
    }
    map_git_failure(error, fallback)
}

/// The failure of a read or a resolution of conflicts.
fn conflict_failure(error: Error, fallback: &str) -> Error {
    if error.downcast_ref::<StaleConflictSnapshotError>().is_some() {
        return Error::stale_snapshot(error.to_string());
    }
    if let Some(request) = error.downcast_ref::<ConflictRequestError>() {
        return Error::operation_failed(request.message.clone());
    }
    map_git_failure(error, fallback)
}

async fn preview_working_discard(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryDiscardPreviewRequest,
) -> Result<RepositoryDiscardPreview> {
    let session = backend.session_without_head(owner_id, &request.id).await?;
    let input = PreviewDiscardInput {
        cwd: session.require_worktree()?.to_path_buf(),
        repository_id: request.id,
        targets: request.targets,
        selection: request.selection,
    };
    preview_discard(backend.runner().as_ref(), &input)
        .await
        .map_err(|error| working_change_failure(error, "Git could not preview the selected changes."))
}

/// Stages, unstages or discards, and answers with the changes as they are afterwards.
async fn change_working_tree(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryWorkingChangeActionRequest,
) -> Result<RepositoryWorkingChangeActionResult> {
    let cached = backend.session(owner_id, &request.id).await?;
    cached.require_worktree()?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.session(owner_id, &request.id).await?;
            let cwd = session.require_worktree()?.to_path_buf();
            let runner = backend.runner();
            let input = ApplyWorkingChangeInput {
                repository_id: request.id.clone(),
                cwd: cwd.clone(),
                action: request.action,
                targets: request.targets.clone(),
                snapshot: request.snapshot.clone(),
                selection: request.selection.clone(),
            };
            apply_working_change(runner.as_ref(), &input)
                .await
                .map_err(|error| working_change_failure(error, "Git could not update the working tree changes."))?;
            let read = ReadWorkingChangesInput::new(request.id.as_str(), cwd)
                .untracked(true)
                .ignored(true);
            let changes = match read_working_changes(runner.as_ref(), read).await {
                Ok(changes) => Some(changes),
                // The action is done. The window reads the changes again and shows why it cannot.
                Err(error) => {
                    backend.log_failure("After a change to the working tree, reading the changes failed", &error);
                    None
                }
            };
            Ok(RepositoryWorkingChangeActionResult {
                repository_id: request.id.clone(),
                action: request.action,
                targets: request.targets.clone(),
                selection: request.selection.clone(),
                changes,
            })
        })
        .await
}

async fn conflicts(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryConflictRequest,
) -> Result<RepositoryConflictState> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let context = ConflictContext {
        repository_id: &request.id,
        cwd: session.require_worktree()?,
        git_dir: session.git_dir(),
    };
    read_conflict_state(backend.runner().as_ref(), &context, request.path.as_deref())
        .await
        .map_err(|error| conflict_failure(error, "Git could not inspect the conflicted files."))
}

/// Writes and stages one resolution. A request of its own is refused while an operation runs for
/// the repository; inside `repository:start-conflict-resolution` it is that operation's work.
async fn stage_resolution(
    backend: &Backend,
    owner_id: OwnerId,
    request: &RepositoryResolveConflictRequest,
) -> Result<RepositoryConflictState> {
    let cached = backend.worktree_session(owner_id, &request.id).await?;
    if operation_cancellation().is_none() && backend.operations().is_busy_for_repository(&request.id) {
        return Err(Error::operation_failed(
            "Wait for the current Git operation to finish before staging a conflict resolution.",
        ));
    }
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.worktree_session(owner_id, &request.id).await?;
            let context = ConflictContext {
                repository_id: &request.id,
                cwd: session.require_worktree()?,
                git_dir: session.git_dir(),
            };
            resolve_conflict(backend.runner().as_ref(), &context, request, operation_cancellation())
                .await
                .map_err(|error| conflict_failure(error, "Git could not stage the conflict resolution."))
        })
        .await
}

fn start_conflict_resolution(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryResolveConflictRequest,
) -> Result<RepositoryOperation> {
    backend.operation_session(caller, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::ResolveConflict,
        source: OperationSource::User,
        title: format!("Resolve {}", request.path),
        command: "Stage conflict resolution".to_owned(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |_handle| async move {
        stage_resolution(&work, caller.owner_id, &request).await?;
        Ok(OperationOutcome::succeeded(
            format!("Resolved and staged {}.", request.path),
            "",
        ))
    })
}

/// What a commit is made in, or read for.
fn commit_input(session: &Session, repository_id: &str) -> Result<CommitContextInput> {
    Ok(CommitContextInput {
        repository_id: repository_id.to_owned(),
        cwd: session.require_worktree()?.to_path_buf(),
        git_dir: session.git_dir().to_path_buf(),
        head: session.summary.head.clone(),
    })
}

async fn commit_context(backend: &Backend, owner_id: OwnerId, id: &str) -> Result<RepositoryCommitContext> {
    let session = backend.worktree_session(owner_id, id).await?;
    read_commit_context(backend.runner().as_ref(), &commit_input(&session, id)?)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the commit details."))
}

async fn amend_changes(backend: &Backend, owner_id: OwnerId, id: &str) -> Result<RepositoryAmendChanges> {
    let session = backend.worktree_session(owner_id, id).await?;
    read_amend_changes(backend.runner().as_ref(), &commit_input(&session, id)?)
        .await
        .map_err(|error| {
            if error.downcast_ref::<AmendUnavailableError>().is_some() {
                return Error::unavailable(error.to_string());
            }
            map_git_failure(error, "Git could not read the amended commit changes.")
        })
}

/// Creates or amends a commit when the repository's turn has come.
async fn commit(
    backend: &Backend,
    owner_id: OwnerId,
    request: &RepositoryCommitRequest,
    cancel: Option<CancellationToken>,
    on_command: Option<CommitCommandObserver<'_>>,
) -> Result<CommitOutcome> {
    let cached = backend.worktree_session(owner_id, &request.id).await?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.worktree_session(owner_id, &request.id).await?;
            let committed = async {
                if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    return Err(GitError::Cancelled.into());
                }
                let input = commit_input(&session, &request.id)?;
                commit_changes(backend.runner().as_ref(), &input, request, cancel.clone(), on_command).await
            };
            match committed.await {
                // The commit is made, so this is no failure of it.
                Ok(outcome) => {
                    for failure in &outcome.follow_up_failures {
                        backend.log_failure(&format!("After a commit, {} failed", failure.step), &failure.error);
                    }
                    Ok(outcome)
                }
                Err(error) if error.downcast_ref::<StaleCommitSnapshotError>().is_some() => {
                    Err(Error::stale_snapshot(error.to_string()))
                }
                Err(error) => Err(map_git_failure(error, "Git could not complete the commit.")),
            }
        })
        .await
}

/// Accepts a commit as an operation: the answer is the running operation, and the commit's result
/// is the operation's.
fn start_commit(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryCommitRequest,
) -> Result<RepositoryOperation> {
    backend.operation_session(caller, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Commit,
        source: OperationSource::User,
        title: if request.amend { "Amend commit" } else { "Commit" }.to_owned(),
        command: format!("git commit{}", if request.amend { " --amend" } else { "" }),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        let show_command = |args: &[String]| {
            let shown: Vec<String> = std::iter::once("git".to_owned())
                .chain(args.iter().map(|argument| quoted(argument)))
                .collect();
            handle.set_command(&shown.join(" "));
        };
        let CommitOutcome { result, notes, .. } = commit(
            &work,
            caller.owner_id,
            &request,
            Some(handle.cancel.clone()),
            Some(&show_command),
        )
        .await?;
        let with_notes = |message: String| [&[message], notes.as_slice()].concat().join(" ");
        let outcome = match &result {
            RepositoryCommitResult::Committed { commit_id, output, .. } => {
                let created = format!("Created commit {}.", commit_id.get(..7).unwrap_or(commit_id));
                OperationOutcome::succeeded(with_notes(created), output.clone())
            }
            RepositoryCommitResult::Failed { message, output, .. } => {
                let outcome = OperationOutcome::failed(with_notes(message.clone()), output.clone());
                if handle.is_cancelled() {
                    // The message says what is known of the commit. A plain cancellation would not.
                    outcome.reason(FailureReason::Cancelled)
                } else {
                    outcome
                }
            }
        };
        Ok(outcome.result(OperationResult::new("commit", &result)?))
    })
}

async fn stashes(backend: &Backend, owner_id: OwnerId, id: &str) -> Result<Vec<RepositoryStashEntry>> {
    let session = backend.worktree_session(owner_id, id).await?;
    read_stashes(backend.runner().as_ref(), session.require_worktree()?)
        .await
        .map(|(stashes, _)| stashes)
        .map_err(|error| map_git_failure(error, "Git could not read the saved stashes."))
}

async fn stash_details(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryStashDetailsRequest,
) -> Result<RepositoryStashDetails> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let input = ReadStashDetailsInput {
        cwd: session.require_worktree()?.to_path_buf(),
        repository_id: request.id,
        stash_id: request.stash_id,
    };
    read_stash_details(backend.runner().as_ref(), input)
        .await
        .map_err(|error| {
            if error.downcast_ref::<StashNotFoundError>().is_some() {
                return Error::operation_failed(error.to_string());
            }
            map_git_failure(error, "Git could not inspect the selected stash.")
        })
}

fn start_stash_operation(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryStashActionRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    let (title, command) = match &request.request {
        RepositoryStashAction::SaveSelection { .. } => ("Save selected changes as stash", "git stash store"),
        RepositoryStashAction::Save { paths, .. } if !paths.is_empty() => {
            ("Save selected changes as stash", "git stash save")
        }
        RepositoryStashAction::Save { .. } => ("Save changes as stash", "git stash save"),
        RepositoryStashAction::Apply { .. } => ("Apply stash", "git stash apply"),
        RepositoryStashAction::Pop { .. } => ("Pop stash", "git stash pop"),
        RepositoryStashAction::Drop { .. } => ("Drop stash", "git stash drop"),
        RepositoryStashAction::Rename { .. } => ("Rename stash", "git stash rename"),
    };
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Stash,
        source: OperationSource::User,
        title: title.to_owned(),
        command: command.to_owned(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let context = RecoveryContext {
                id: &request.id,
                cwd: session.require_worktree()?,
                git_dir: session.git_dir(),
                head: &session.summary.head,
            };
            run_stash_action(work.runner().as_ref(), context, &request.request, &handle)
                .await
                .map_err(|error| working_change_failure(error, "Git could not update the saved stashes."))
        })
        .await
    })
}

/// Registers this slice's request channels. It keeps no state in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_PREVIEW_DISCARD,
        move |caller: Caller, request: RepositoryDiscardPreviewRequest| {
            let backend = Arc::clone(&shared);
            async move { preview_working_discard(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_CONFLICTS,
        move |caller: Caller, request: RepositoryConflictRequest| {
            let backend = Arc::clone(&shared);
            async move { conflicts(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_RESOLVE_CONFLICT,
        move |caller: Caller, request: RepositoryResolveConflictRequest| {
            let backend = Arc::clone(&shared);
            async move { stage_resolution(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_CONFLICT_RESOLUTION,
        move |caller: Caller, request: RepositoryResolveConflictRequest| {
            let backend = Arc::clone(&shared);
            async move { start_conflict_resolution(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_APPLY_WORKING_CHANGE,
        move |caller: Caller, request: RepositoryWorkingChangeActionRequest| {
            let backend = Arc::clone(&shared);
            async move { change_working_tree(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_COMMIT_CONTEXT,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { commit_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_COMMIT,
        move |caller: Caller, request: RepositoryCommitRequest| {
            let backend = Arc::clone(&shared);
            async move { start_commit(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_AMEND_CHANGES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { amend_changes(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_LIST_STASHES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { stashes(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_STASH_DETAILS,
        move |caller: Caller, request: RepositoryStashDetailsRequest| {
            let backend = Arc::clone(&shared);
            async move { stash_details(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_STASH_OPERATION,
        move |caller: Caller, request: RepositoryStashActionRequest| {
            let backend = Arc::clone(&shared);
            async move { start_stash_operation(&backend, caller, request) }
        },
    );
}

#[cfg(test)]
mod tests;
