//! The facade slice for merge and rebase, history operations, interactive rebase, recovery and
//! patches.
//!
//! Every channel does what its handler in `register.ts` and its method of the old
//! `RepositoryService` did, in the same order: the window's session, the checks before the queue,
//! the mutation queue or an operation, the service, and the service's errors as the failures a
//! window is shown. What a service reports of work that was completed before it failed or was
//! cancelled is passed on as the service reports it.
//!
//! The slice keeps one piece of state, the patch previews: see [`Patches`].

mod operations;
mod patches;

use std::future::Future;
use std::sync::Arc;

use crate::backend::{Backend, Extension, Session};
use crate::error::{Error, Result};
use crate::ipc::{channels, Caller, OwnerId, RepositorySession, Router};
use crate::repositories::history_operation::{
    RepositoryHistoryOperationPreviewRequest, RepositoryHistoryOperationRequest,
};
use crate::repositories::interactive_rebase::{
    RepositoryInteractiveRebasePlanRequest, RepositoryInteractiveRebaseRequest,
};
use crate::repositories::merge_rebase::{RepositoryMergeRebasePreviewRequest, RepositoryMergeRebaseRequest};
use crate::repositories::patch::{
    PatchPreviews, RepositoryPatchApplyRequest, RepositoryPatchExportRequest, RepositoryPatchImportRequest,
};
use crate::repositories::recovery::{RecoveryContext, RepositoryRecoveryRequest};
use crate::repositories::reference::ReferenceContextInput;

/// The patches the windows have reviewed and not yet applied.
///
/// A preview belongs to the window and the repository it was prepared for. Nothing of a window
/// outlives its tab, its document or the window itself, and nothing outlives the backend.
pub(crate) struct Patches {
    previews: PatchPreviews,
}

impl Extension for Patches {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self {
            previews: PatchPreviews::new(),
        }
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.previews.release(owner_id, Some(repository_id), None);
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.previews.release(owner_id, None, None);
    }

    /// The document that held the tokens is gone, so its previews cannot be applied any more.
    fn document_loading(&self, owner_id: OwnerId) {
        self.previews.release(owner_id, None, None);
    }

    fn shutdown(&self) {
        self.previews.clear();
    }
}

fn patches(backend: &Arc<Backend>) -> Arc<Patches> {
    backend.extension::<Patches>()
}

/// What a request answers when its tab was closed before the answer was complete.
fn closed_meanwhile() -> Error {
    Error::not_open("That repository tab was closed while it was being read.")
}

/// Completes a read for a tab and withholds its answer when the tab was closed meanwhile: the tab
/// may have been opened again, and the answer is not that tab's.
async fn for_tab<T>(
    backend: &Backend,
    owner_id: OwnerId,
    repository_id: &str,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    let generation = backend.session_generation(owner_id, repository_id);
    let answer = read.await?;
    if backend.session_generation(owner_id, repository_id) != generation {
        return Err(closed_meanwhile());
    }
    Ok(answer)
}

/// The working tree the recovery service works on, with `HEAD` as the session last read it.
fn recovery_context<'a>(session: &'a Session, id: &'a str) -> Result<RecoveryContext<'a>> {
    Ok(RecoveryContext {
        id,
        cwd: session.require_worktree()?,
        git_dir: session.git_dir(),
        head: &session.summary.head,
    })
}

/// The working tree a merge, a rebase or a history operation is previewed or carried out in.
fn reference_context(session: &Session, id: &str) -> Result<ReferenceContextInput> {
    let worktree = session.require_worktree()?.to_path_buf();
    Ok(ReferenceContextInput {
        repository_id: id.to_owned(),
        cwd: worktree.clone(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree,
        head: session.summary.head.clone(),
    })
}

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    let _ = patches(backend);

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_PREVIEW_LOCAL_CHANGES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move {
                let read = operations::local_changes(&backend, caller.owner_id, &request.id);
                for_tab(&backend, caller.owner_id, &request.id, read).await
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_RECOVERY,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move {
                let read = operations::recovery(&backend, caller.owner_id, &request.id);
                for_tab(&backend, caller.owner_id, &request.id, read).await
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_RECOVER,
        move |caller: Caller, request: RepositoryRecoveryRequest| {
            let backend = Arc::clone(&shared);
            async move { operations::start_recovery(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_COPY_PATCH,
        move |caller: Caller, request: RepositoryPatchExportRequest| {
            let backend = Arc::clone(&shared);
            async move { patches::copy_patch(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_PREVIEW_PATCH,
        move |caller: Caller, request: RepositoryPatchImportRequest| {
            let backend = Arc::clone(&shared);
            async move { patches::preview_patch(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_APPLY_PATCH,
        move |caller: Caller, request: RepositoryPatchApplyRequest| {
            let backend = Arc::clone(&shared);
            async move { patches::start_apply_patch(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_RELEASE_PATCH,
        move |caller: Caller, request: RepositoryPatchApplyRequest| {
            let backend = Arc::clone(&shared);
            async move {
                patches::release_patch(&backend, caller.owner_id, &request);
                Ok(())
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_SAVE_PATCH,
        move |caller: Caller, request: RepositoryPatchExportRequest| {
            let backend = Arc::clone(&shared);
            async move { patches::save_patch(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_MERGE_REBASE,
        move |caller: Caller, request: RepositoryMergeRebaseRequest| {
            let backend = Arc::clone(&shared);
            async move { operations::start_merge_rebase(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_MERGE_REBASE_PREVIEW,
        move |caller: Caller, request: RepositoryMergeRebasePreviewRequest| {
            let backend = Arc::clone(&shared);
            async move {
                let read = operations::merge_rebase_preview(&backend, caller.owner_id, &request);
                for_tab(&backend, caller.owner_id, &request.id, read).await
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_HISTORY_OPERATION_PREVIEW,
        move |caller: Caller, request: RepositoryHistoryOperationPreviewRequest| {
            let backend = Arc::clone(&shared);
            async move {
                let read = operations::history_operation_preview(&backend, caller.owner_id, &request);
                for_tab(&backend, caller.owner_id, request.id(), read).await
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_HISTORY_OPERATION,
        move |caller: Caller, request: RepositoryHistoryOperationRequest| {
            let backend = Arc::clone(&shared);
            async move { operations::start_history_operation(&backend, caller, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_INTERACTIVE_REBASE_PLAN,
        move |caller: Caller, request: RepositoryInteractiveRebasePlanRequest| {
            let backend = Arc::clone(&shared);
            async move {
                let read = operations::interactive_rebase_plan(&backend, caller.owner_id, &request);
                for_tab(&backend, caller.owner_id, &request.id, read).await
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_INTERACTIVE_REBASE,
        move |caller: Caller, request: RepositoryInteractiveRebaseRequest| {
            let backend = Arc::clone(&shared);
            async move { operations::start_interactive_rebase(&backend, caller, request) }
        },
    );
}

#[cfg(test)]
mod tests;
