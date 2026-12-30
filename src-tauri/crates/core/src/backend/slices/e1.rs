//! The facade slice for history, diffs, working changes, revision contents, file history, blame
//! and the reads of the inspector windows.
//!
//! Reads that a window can cancel (a named diff, a history page, a file history, a blame) run
//! their Git commands with a cancellation of their own; see [`reads`]. All others share identical
//! Git commands that are in flight.

mod export;
mod inspector;
mod reads;

use std::future::Future;
use std::sync::Arc;

use crate::backend::{map_git_failure, Backend, Session};
use crate::error::{Error, Result};
use crate::git::GitRun;
use crate::ipc::{channels, Caller, OwnerId, Router};
use crate::repositories::diff::{
    read_repository_diff, ReadRepositoryDiffInput, RepositoryDiff, RepositoryDiffCancel, RepositoryDiffRequest,
};
use crate::repositories::file_history::{
    read_blame, read_file_history, FileHistoryNotFoundError, FileHistoryPathError, ReadBlameInput,
    ReadFileHistoryInput, RepositoryBlame, RepositoryBlameRequest, RepositoryFileHistory, RepositoryFileHistoryRequest,
};
use crate::repositories::history::{
    read_repository_history, ReadHistoryInput, RepositoryHistoryPage, RepositoryHistoryRequest,
};
use crate::repositories::raw_changes::RevisionNotFoundError;
use crate::repositories::revision::{
    read_commit_changes, read_revision_blob, read_revision_tree, ReadRevisionBlobInput, ReadRevisionInput,
    ReadRevisionTreeInput, RepositoryCommitChangesRequest, RepositoryRevisionBlobRequest,
    RepositoryRevisionTreeRequest, RevisionPathError,
};
use crate::repositories::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChanges, RepositoryWorkingChangesRequest,
};
use reads::{ReadKind, Reads};

/// The failure of a read of committed content. A missing commit or path is the user's to know.
fn revision_failure(error: Error, fallback: &str) -> Error {
    if error.downcast_ref::<RevisionNotFoundError>().is_some() {
        return Error::operation_failed("That commit is no longer available in this repository.");
    }
    if let Some(RevisionPathError(message)) = error.downcast_ref::<RevisionPathError>() {
        return Error::operation_failed(message.clone());
    }
    map_git_failure(error, fallback)
}

/// The failure of a file history or a blame.
fn file_history_failure(error: Error, fallback: &str) -> Error {
    if error.downcast_ref::<FileHistoryNotFoundError>().is_some() {
        return Error::operation_failed("That historical revision is no longer available.");
    }
    if let Some(FileHistoryPathError(message)) = error.downcast_ref::<FileHistoryPathError>() {
        return Error::operation_failed(message.clone());
    }
    map_git_failure(error, fallback)
}

fn reads(backend: &Arc<Backend>) -> Arc<Reads> {
    backend.extension::<Reads>()
}

/// Finds the repository of a request, reads it, and withholds an answer that was completed after
/// the tab closed: the tab may have been opened again meanwhile.
async fn read_of_tab<T, Fut>(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
    work: impl FnOnce(Session) -> Fut,
) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    let generation = backend.session_generation(owner_id, repository_id);
    let session = backend.session_without_head(owner_id, repository_id).await?;
    let answer = work(session).await?;
    same_tab(backend, owner_id, repository_id, generation)?;
    Ok(answer)
}

fn same_tab(backend: &Backend, owner_id: OwnerId, repository_id: &str, generation: u64) -> Result<()> {
    if backend.session_generation(owner_id, repository_id) == generation {
        return Ok(());
    }
    Err(Error::not_open(
        "That repository tab was closed while it was being read.",
    ))
}

async fn read_history_page(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryHistoryRequest,
) -> Result<RepositoryHistoryPage> {
    let read = reads(backend).begin(
        ReadKind::Investigation,
        owner_id,
        &request.id,
        request.read_id.as_deref(),
    )?;
    read.within_limit(async {
        let generation = backend.session_generation(owner_id, &request.id);
        let session = backend.session(owner_id, &request.id).await?;
        let input = ReadHistoryInput {
            repository_id: request.id.clone(),
            cwd: session.cwd().to_path_buf(),
            head: session.summary.head.clone(),
            offset: request.offset as usize,
            limit: request.limit as usize,
            filter: request.filter,
            anchor: request.anchor,
            mode: request.mode,
            sort_order: request.sort_order,
        };
        let page = read_repository_history(&read.runner(backend), input).await?;
        same_tab(backend, owner_id, &request.id, generation)?;
        Ok(page)
    })
    .await
    .map_err(|error| map_git_failure(error, "Git could not read the selected repository history."))
}

async fn read_file_history_of(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryFileHistoryRequest,
) -> Result<RepositoryFileHistory> {
    let read = reads(backend).begin(
        ReadKind::Investigation,
        owner_id,
        &request.id,
        request.read_id.as_deref(),
    )?;
    let runner = read.runner(backend);
    read.within_limit(read_of_tab(backend, owner_id, &request.id, |session| {
        let input = ReadFileHistoryInput {
            repository_id: request.id.clone(),
            cwd: session.cwd().to_path_buf(),
            commit_id: request.commit_id.clone(),
            path: request.path.clone(),
            scope: request.scope,
        };
        read_file_history(&runner, input)
    }))
    .await
    .map_err(|error| file_history_failure(error, "Git could not read the selected file history."))
}

async fn read_blame_of(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryBlameRequest,
) -> Result<RepositoryBlame> {
    let read = reads(backend).begin(
        ReadKind::Investigation,
        owner_id,
        &request.id,
        request.read_id.as_deref(),
    )?;
    let runner = read.runner(backend);
    read.within_limit(read_of_tab(backend, owner_id, &request.id, |session| {
        let input = ReadBlameInput {
            repository_id: request.id.clone(),
            cwd: session.cwd().to_path_buf(),
            commit_id: request.commit_id.clone(),
            path: request.path.clone(),
            scope: None,
        };
        read_blame(&runner, input)
    }))
    .await
    .map_err(|error| file_history_failure(error, "Git could not read blame for the selected file."))
}

async fn read_diff(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryDiffRequest,
) -> Result<RepositoryDiff> {
    // Only a named diff is entered in the table and carries a cancellation.
    let read = match request.options.as_ref().and_then(|options| options.read_id.as_deref()) {
        Some(read_id) => Some(reads(backend).begin(ReadKind::Diff, owner_id, &request.id, Some(read_id))?),
        None => None,
    };
    // Every command of a named diff ends with it, also those that only prepare it.
    let runner: Arc<dyn GitRun> = match &read {
        Some(read) => Arc::new(read.runner(backend)),
        None => backend.runner(),
    };
    read_of_tab(backend, owner_id, &request.id, |session| {
        let input = ReadRepositoryDiffInput {
            repository_id: request.id.clone(),
            cwd: session.cwd().to_path_buf(),
            target: request.target.clone(),
            whitespace: request.whitespace,
            options: request.options.clone(),
            cancel: read.as_ref().map(|read| read.token()),
        };
        read_repository_diff(runner.as_ref(), input)
    })
    .await
    .map_err(|error| revision_failure(error, "Git could not read the selected diff."))
}

async fn read_changes(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryWorkingChangesRequest,
) -> Result<RepositoryWorkingChanges> {
    read_of_tab(backend, owner_id, &request.id, |session| {
        let request = &request;
        async move {
            let input = ReadWorkingChangesInput::new(request.id.clone(), session.require_worktree()?)
                .untracked(request.include_untracked)
                .ignored(request.include_ignored);
            read_working_changes(backend.runner().as_ref(), input).await
        }
    })
    .await
    .map_err(|error| map_git_failure(error, "Git could not read the working tree changes."))
}

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    let _ = reads(backend);
    backend.provide_inspector_reads(Arc::new(inspector::SliceInspectorReads));

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_HISTORY,
        move |caller: Caller, request: RepositoryHistoryRequest| {
            let backend = Arc::clone(&shared);
            async move { read_history_page(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_FILE_HISTORY,
        move |caller: Caller, request: RepositoryFileHistoryRequest| {
            let backend = Arc::clone(&shared);
            async move { read_file_history_of(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_BLAME,
        move |caller: Caller, request: RepositoryBlameRequest| {
            let backend = Arc::clone(&shared);
            async move { read_blame_of(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_DIFF,
        move |caller: Caller, request: RepositoryDiffRequest| {
            let backend = Arc::clone(&shared);
            async move { read_diff(&backend, caller.owner_id, request).await }
        },
    );

    for (channel, kind) in [
        (channels::REPOSITORY_CANCEL_DIFF, ReadKind::Diff),
        (channels::REPOSITORY_CANCEL_INVESTIGATION, ReadKind::Investigation),
    ] {
        let shared = Arc::clone(backend);
        router.register(channel, move |caller: Caller, request: RepositoryDiffCancel| {
            reads(&shared).cancel(kind, caller.owner_id, &request.id, &request.read_id);
            async { Ok(()) }
        });
    }

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_WORKING_CHANGES,
        move |caller: Caller, request: RepositoryWorkingChangesRequest| {
            let backend = Arc::clone(&shared);
            async move { read_changes(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_COMMIT_CHANGES,
        move |caller: Caller, request: RepositoryCommitChangesRequest| {
            let backend = Arc::clone(&shared);
            async move {
                read_of_tab(&backend, caller.owner_id, &request.id, |session| {
                    let input = ReadRevisionInput {
                        repository_id: request.id.clone(),
                        cwd: session.cwd().to_path_buf(),
                        commit_id: request.commit_id.clone(),
                    };
                    let runner = backend.runner();
                    async move { read_commit_changes(runner.as_ref(), input).await }
                })
                .await
                .map_err(|error| revision_failure(error, "Git could not read the selected commit changes."))
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_REVISION_TREE,
        move |caller: Caller, request: RepositoryRevisionTreeRequest| {
            let backend = Arc::clone(&shared);
            async move {
                read_of_tab(&backend, caller.owner_id, &request.id, |session| {
                    let input = ReadRevisionTreeInput {
                        repository_id: request.id.clone(),
                        cwd: session.cwd().to_path_buf(),
                        commit_id: request.commit_id.clone(),
                        path: request.path.clone(),
                        offset: request.offset,
                    };
                    let runner = backend.runner();
                    async move { read_revision_tree(runner.as_ref(), input).await }
                })
                .await
                .map_err(|error| revision_failure(error, "Git could not read the selected revision tree."))
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_REVISION_BLOB,
        move |caller: Caller, request: RepositoryRevisionBlobRequest| {
            let backend = Arc::clone(&shared);
            async move {
                read_of_tab(&backend, caller.owner_id, &request.id, |session| {
                    let input = ReadRevisionBlobInput {
                        repository_id: request.id.clone(),
                        cwd: session.cwd().to_path_buf(),
                        commit_id: request.commit_id.clone(),
                        path: request.path.clone(),
                    };
                    let runner = backend.runner();
                    async move { read_revision_blob(runner.as_ref(), input).await }
                })
                .await
                .map_err(|error| revision_failure(error, "Git could not read the selected revision file."))
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_SAVE_REVISION_FILE,
        move |caller: Caller, request| export::save_revision_file(Arc::clone(&shared), caller.owner_id, request),
    );
}

#[cfg(test)]
mod tests;
