//! The facade slice for remotes, network operations, push previews, fast-forward and clone.
//!
//! Six request channels and one port:
//!
//! - `repository:list-remotes` and `repository:apply-remote-action` ([`remotes`]);
//! - `repository:preview-push` ([`remotes`]), whose reviews are kept in [`PushReviews`];
//! - `repository:start-network-operation` ([`network`]): fetch, pull, push, the deletion of a
//!   remote branch and fast-forward, each as an operation inside the repository's mutation queue;
//! - `repository:clone` and `repository:test-connection` ([`clone`]), which are operations without
//!   an open repository behind them;
//! - the background fetch port ([`Backend::provide_background_fetch`]): the scheduler's fetch of
//!   one remote is the same network operation, marked as started in the background.

mod clone;
mod network;
mod remotes;

use std::sync::Arc;

use crate::backend::{Backend, Extension};
use crate::dto::OperationSource;
use crate::ipc::{channels, Caller, OwnerId, RepositorySession, Router};
use crate::repositories::network::RepositoryNetworkRequestEnvelope;
use crate::repositories::push_preview::{PushPreviewStore, RepositoryPushPreviewRequest};
use crate::repositories::remote::RepositoryRemoteActionRequest;

/// The force pushes the windows have reviewed and not yet confirmed.
///
/// A review belongs to the window and the repository tab it was made for. It is forgotten when
/// that tab closes, when the window's document is loaded again (the token lived in the document),
/// when the window is gone and at shutdown.
pub(crate) struct PushReviews {
    store: PushPreviewStore,
}

impl PushReviews {
    pub(crate) fn store(&self) -> &PushPreviewStore {
        &self.store
    }
}

impl Extension for PushReviews {
    fn create(backend: &Arc<Backend>) -> Self {
        Self {
            store: PushPreviewStore::with_clock(Arc::clone(backend.clock())),
        }
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.store.release(Some(owner_id), Some(repository_id));
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.store.release(Some(owner_id), None);
    }

    fn document_loading(&self, owner_id: OwnerId) {
        self.store.release(Some(owner_id), None);
    }

    fn shutdown(&self) {
        self.store.release(None, None);
    }
}

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    // Created now, so that its lifecycle hooks exist before the first review is made.
    let _ = backend.extension::<PushReviews>();
    backend.provide_background_fetch(Arc::new(network::ScheduledFetch));

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_CLONE,
        move |caller: Caller, request: clone::RepositoryCloneRequest| {
            let backend = Arc::clone(&shared);
            async move { clone::clone_repository(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_TEST_CONNECTION,
        move |caller: Caller, request: clone::RepositoryConnectionRequest| {
            let backend = Arc::clone(&shared);
            async move { clone::test_connection(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_LIST_REMOTES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { remotes::list_remotes(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_APPLY_REMOTE_ACTION,
        move |caller: Caller, request: RepositoryRemoteActionRequest| {
            let backend = Arc::clone(&shared);
            async move { remotes::apply_action(&backend, caller.owner_id, request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_NETWORK_OPERATION,
        move |caller: Caller, request: RepositoryNetworkRequestEnvelope| {
            let backend = Arc::clone(&shared);
            async move { network::start(&backend, caller.owner_id, request, OperationSource::User).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_PREVIEW_PUSH,
        move |caller: Caller, request: RepositoryPushPreviewRequest| {
            let backend = Arc::clone(&shared);
            async move { remotes::preview_push(&backend, caller.owner_id, request).await }
        },
    );
}

#[cfg(test)]
mod tests;
