//! What a feature slice keeps in the backend and what the backend asks of the slices.
//!
//! Two mechanisms, both owned by [`Backend`]:
//!
//! - An **extension** is a slice's own per-backend state (previews, cancellable reads, a hosting
//!   or AI service). It is created once, found again by its type, and told when a repository
//!   closes, a window goes away or the backend shuts down, so nothing a window owned outlives it.
//! - A **port** is a question the session core has to ask a slice, because the answer needs Git
//!   semantics the core does not have: the reads behind an inspector window, the path of a linked
//!   worktree, the fetch the scheduler starts. Each port is provided at most once.

use std::any::{Any, TypeId};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Backend;
use crate::dto::RepositoryOperation;
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::repositories::file_history::RepositoryHistoryScope;
use crate::watch::background_fetch_scheduler::BackgroundFetchTarget;

/// What a part of the application that is not connected answers.
pub const NOT_CONNECTED_MESSAGE: &str = "This part of the application is not available yet.";

/// State a slice keeps for the lifetime of the backend.
///
/// [`Backend::extension`] creates the one instance of a type at its first use and returns the
/// same instance from then on. A slice that wants [`main_window_opened`](Self::main_window_opened)
/// for every window asks for its extension while it registers its handlers, before any window
/// exists.
///
/// Every hook has an empty default, so a slice implements only what it owns. Hooks are called
/// outside every lock of the backend, in the order the extensions were created, and must not
/// block: they cancel, release and forget. A hook that panics is contained; the others still run.
///
/// The backend owns its extensions. An extension that needs the backend later keeps
/// `Arc::downgrade(backend)`, never the `Arc` itself.
pub trait Extension: Send + Sync + 'static {
    /// Builds the extension of `backend`. Called once, at the first [`Backend::extension`].
    fn create(backend: &Arc<Backend>) -> Self
    where
        Self: Sized;

    /// The repository is being closed in the window, by the user or because its working tree was
    /// removed. Called twice per close: when the close is requested, before anything is checked
    /// (so also for a tab that turns out not to be open), and again when the tab is gone and no
    /// request of the window can reach the repository any more. Releasing twice must be harmless.
    fn repository_closed(&self, _owner_id: OwnerId, _repository_id: &str) {}

    /// The window is gone. Called once, after its sessions were removed: no request of the window
    /// can obtain a session any more, so nothing this hook releases comes back.
    fn window_disposed(&self, _owner_id: OwnerId) {}

    /// The window's document started loading, at first load and on every reload: requests the
    /// previous document left running have no receiver any more.
    fn document_loading(&self, _owner_id: OwnerId) {}

    /// A main window was created and bound to its workspace.
    fn main_window_opened(&self, _owner_id: OwnerId) {}

    /// The backend is shutting down. Called first, before watchers and readers stop.
    fn shutdown(&self) {}

    /// Completes when the work this extension started has ended. Awaited after shutdown, together
    /// with the operations and the Git processes.
    fn settled(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

struct Entry {
    type_id: TypeId,
    value: Arc<dyn Any + Send + Sync>,
    hooks: Arc<dyn Extension>,
}

#[derive(Default)]
pub(super) struct Extensions {
    entries: Mutex<Vec<Entry>>,
}

impl Extensions {
    fn find<T: Extension>(&self) -> Option<Arc<T>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|entry| entry.type_id == TypeId::of::<T>())
            .and_then(|entry| Arc::clone(&entry.value).downcast::<T>().ok())
    }

    /// The extension of type `T`, created by `create` when this is its first use. Returns whether
    /// it was created by this call.
    pub(super) fn get_or_create<T: Extension>(&self, create: impl FnOnce() -> T) -> (Arc<T>, bool) {
        if let Some(existing) = self.find::<T>() {
            return (existing, false);
        }
        // Built outside the lock: the constructor may itself ask for another extension.
        let created = Arc::new(create());
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = entries
            .iter()
            .find(|entry| entry.type_id == TypeId::of::<T>())
            .and_then(|entry| Arc::clone(&entry.value).downcast::<T>().ok())
        {
            return (existing, false);
        }
        entries.push(Entry {
            type_id: TypeId::of::<T>(),
            value: Arc::clone(&created) as Arc<dyn Any + Send + Sync>,
            hooks: Arc::clone(&created) as Arc<dyn Extension>,
        });
        (created, true)
    }

    fn hooks(&self) -> Vec<Arc<dyn Extension>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| Arc::clone(&entry.hooks))
            .collect()
    }

    /// Calls `hook` on every extension. One that panics does not keep the others from running.
    pub(super) fn each(&self, hook: impl Fn(&dyn Extension)) {
        for extension in self.hooks() {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| hook(extension.as_ref())));
        }
    }

    pub(super) fn settled(&self) -> BoxFuture<'static, ()> {
        let pending: Vec<_> = self.hooks().iter().map(|extension| extension.settled()).collect();
        Box::pin(async move {
            futures::future::join_all(pending).await;
        })
    }
}

/// `theme` of the inspector requests: what the opening window is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InspectorTheme {
    System,
    Light,
    Dark,
}

/// `tab` of `repositoryCommitDetailsRequestSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitDetailsTab {
    Commit,
    Changes,
    Tree,
}

/// A request to open an inspector window, already validated by the shell that received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectionRequest {
    /// `repositoryCommitDetailsRequestSchema`.
    CommitDetails {
        id: String,
        commit_id: String,
        tab: CommitDetailsTab,
        /// The file to select, when the window opens on one.
        path: Option<String>,
        theme: InspectorTheme,
    },
    /// `repositoryFileHistoryOpenRequestSchema`.
    FileHistory {
        id: String,
        commit_id: String,
        path: String,
        scope: Option<RepositoryHistoryScope>,
        /// Lets the opening window cancel the validating read.
        read_id: Option<String>,
        theme: InspectorTheme,
    },
    /// `repositoryBlameOpenRequestSchema`.
    Blame {
        id: String,
        commit_id: String,
        path: String,
        read_id: Option<String>,
        theme: InspectorTheme,
    },
}

impl InspectionRequest {
    /// The repository the inspector reads, as the opening window knows it.
    pub fn repository_id(&self) -> &str {
        match self {
            Self::CommitDetails { id, .. } | Self::FileHistory { id, .. } | Self::Blame { id, .. } => id,
        }
    }
}

/// The reads that decide whether an inspector window can open, and what it starts from.
#[async_trait]
pub trait InspectorReads: Send + Sync + 'static {
    /// Makes the read the inspector will make first and returns the context its window starts
    /// from, as `repositoryCommitDetailsContextSchema`, `repositoryFileHistoryContextSchema` or
    /// `repositoryBlameContextSchema` describes it. A request that cannot succeed fails here.
    async fn context(
        &self,
        backend: &Arc<Backend>,
        source_owner_id: OwnerId,
        request: &InspectionRequest,
    ) -> Result<Value>;
}

/// Finds the directory of a linked worktree of an open repository.
#[async_trait]
pub trait WorktreeLocator: Send + Sync + 'static {
    /// The path of the worktree `worktree_id` of the repository, or `None` when the repository
    /// no longer lists it.
    async fn worktree_path(
        &self,
        backend: &Arc<Backend>,
        owner_id: OwnerId,
        repository_id: &str,
        worktree_id: &str,
    ) -> Result<Option<String>>;
}

/// Starts the automatic fetch of one remote of an open repository.
#[async_trait]
pub trait BackgroundFetch: Send + Sync + 'static {
    /// Plans and starts a fetch of `target.remote` with pruning and tags, marked as started in
    /// the background, and returns the accepted operation. A failure postpones the remote to the
    /// next interval.
    async fn start(&self, backend: &Arc<Backend>, target: BackgroundFetchTarget) -> Result<RepositoryOperation>;
}

type Slot<T> = Mutex<Option<Arc<T>>>;

#[derive(Default)]
pub(super) struct Ports {
    inspector_reads: Slot<dyn InspectorReads>,
    worktree_locator: Slot<dyn WorktreeLocator>,
    background_fetch: Slot<dyn BackgroundFetch>,
}

fn provide<T: ?Sized>(slot: &Slot<T>, name: &str, value: Arc<T>) {
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(slot.is_none(), "{name} is provided twice");
    *slot = Some(value);
}

fn provided<T: ?Sized>(slot: &Slot<T>) -> Result<Arc<T>> {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or_else(|| Error::unavailable(NOT_CONNECTED_MESSAGE))
}

impl Ports {
    pub(super) fn provide_inspector_reads(&self, value: Arc<dyn InspectorReads>) {
        provide(&self.inspector_reads, "The inspector reads port", value);
    }

    pub(super) fn provide_worktree_locator(&self, value: Arc<dyn WorktreeLocator>) {
        provide(&self.worktree_locator, "The worktree locator port", value);
    }

    pub(super) fn provide_background_fetch(&self, value: Arc<dyn BackgroundFetch>) {
        provide(&self.background_fetch, "The background fetch port", value);
    }

    pub(super) fn inspector_reads(&self) -> Result<Arc<dyn InspectorReads>> {
        provided(&self.inspector_reads)
    }

    pub(super) fn worktree_locator(&self) -> Result<Arc<dyn WorktreeLocator>> {
        provided(&self.worktree_locator)
    }

    pub(super) fn background_fetch(&self) -> Result<Arc<dyn BackgroundFetch>> {
        provided(&self.background_fetch)
    }

    /// Lets go of the slices' implementations, which may hold the backend.
    pub(super) fn clear(&self) {
        *self.inspector_reads.lock().unwrap_or_else(PoisonError::into_inner) = None;
        *self.worktree_locator.lock().unwrap_or_else(PoisonError::into_inner) = None;
        *self.background_fetch.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}
