//! Watching open repositories and source directories, and telling windows what changed.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use super::state::{RepositoryWatch, State};
use super::Backend;
use crate::dto::RepositorySummary;
use crate::ipc::channels::EVENT_REPOSITORY_INVALIDATED;
use crate::ipc::OwnerId;
use crate::watch::directory_watcher::{DirectoryWatcher, RepositoryInvalidation, WatchMode, WatchRoot, WatchRootKind};

impl Backend {
    /// The next revision of the invalidation stream. Every event carries its own, so a window
    /// can tell a newer event from an older one whatever it is about.
    fn next_revision(&self) -> u64 {
        self.invalidation_revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn publish_invalidation(&self, owner_id: OwnerId, event: &RepositoryInvalidation) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(payload) = serde_json::to_value(event) {
            self.shell.emit(owner_id, EVENT_REPOSITORY_INVALIDATED, payload);
        }
    }

    /// Tells one window that what it shows of an open repository is out of date, as a change on
    /// disk would.
    pub fn publish_repository_invalidation(&self, owner_id: OwnerId, repository_id: &str) {
        self.publish_invalidation(
            owner_id,
            &RepositoryInvalidation::Repository {
                id: repository_id.to_owned(),
                revision: self.next_revision(),
                watching: WatchMode::Active,
            },
        );
    }

    /// Makes `owner_id` a listener of the repository's watcher, starting the watcher when this is
    /// the first window that has the repository open. Nothing new is watched after shutdown.
    pub(super) fn watch_repository(&self, state: &mut State, owner_id: OwnerId, summary: &RepositorySummary) {
        if let Some(existing) = state.watches.get(&summary.id) {
            let mut owners = existing.owners.lock().unwrap_or_else(PoisonError::into_inner);
            if !owners.contains(&owner_id) {
                owners.push(owner_id);
            }
            return;
        }
        if state.disposed {
            return;
        }
        let owners = Arc::new(Mutex::new(vec![owner_id]));
        let mut roots = vec![WatchRoot::new(&summary.git_dir, WatchRootKind::Git)];
        if summary.common_dir != summary.git_dir {
            roots.push(WatchRoot::new(&summary.common_dir, WatchRootKind::Git));
        }
        if let Some(worktree_path) = &summary.worktree_path {
            roots.push(WatchRoot::new(worktree_path, WatchRootKind::Worktree));
        }
        let (backend, listeners, id) = (self.this.clone(), Arc::clone(&owners), summary.id.clone());
        let _runtime = self.runtime.enter();
        let watcher = DirectoryWatcher::new(&self.watch_hub, roots, move |watching| {
            let Some(backend) = backend.upgrade() else {
                return;
            };
            backend.reads.invalidate();
            let owners = listeners.lock().unwrap_or_else(PoisonError::into_inner).clone();
            for owner_id in owners {
                backend.publish_invalidation(
                    owner_id,
                    &RepositoryInvalidation::Repository {
                        id: id.clone(),
                        revision: backend.next_revision(),
                        watching,
                    },
                );
            }
        });
        state
            .watches
            .insert(summary.id.clone(), RepositoryWatch { watcher, owners });
    }

    /// The user turned to the window: looks once at everything it shows, also at what the operating
    /// system did not report.
    pub fn refresh_window(&self, owner_id: OwnerId) {
        let state = self.state();
        for watch in state.watches.values() {
            let owners = watch.owners.lock().unwrap_or_else(PoisonError::into_inner);
            if owners.contains(&owner_id) {
                watch.watcher.refresh();
            }
        }
        if state.manager_owners.contains(&owner_id) {
            state.source_watches.values().for_each(DirectoryWatcher::refresh);
        }
    }

    /// Removes `owner_id` from the repository's watcher. Returns the watcher when no window is
    /// left; the caller stops it with [`Backend::dispose_watcher`] after releasing the state.
    #[must_use]
    pub(super) fn release_watch(&self, state: &mut State, owner_id: OwnerId, id: &str) -> Option<DirectoryWatcher> {
        let entry = state.watches.get(id)?;
        let unused = {
            let mut owners = entry.owners.lock().unwrap_or_else(PoisonError::into_inner);
            owners.retain(|owner| *owner != owner_id);
            owners.is_empty()
        };
        if unused {
            state.watches.remove(id).map(|entry| entry.watcher)
        } else {
            None
        }
    }

    /// Stops a watcher and keeps track of it until the operating system has let go of everything
    /// it watched, so [`Backend::settled`] can wait for that.
    pub(super) fn dispose_watcher(&self, watcher: DirectoryWatcher) {
        watcher.dispose();
        let stopped = watcher.settled();
        self.watcher_shutdowns.send_modify(|pending| *pending += 1);
        let shutdowns = self.watcher_shutdowns.clone();
        self.runtime.spawn(async move {
            stopped.await;
            drop(watcher);
            shutdowns.send_modify(|pending| *pending -= 1);
        });
    }

    /// Watches a source directory of the repository manager until no window lists the manager.
    pub(super) fn watch_source_directory(&self, state: &mut State, id: &str, path: &str) {
        if state.disposed || state.source_watches.contains_key(id) {
            return;
        }
        let backend = self.this.clone();
        let _runtime = self.runtime.enter();
        let watcher = DirectoryWatcher::new(
            &self.watch_hub,
            vec![WatchRoot::new(path, WatchRootKind::Source)],
            move |_| {
                if let Some(backend) = backend.upgrade() {
                    backend.invalidate_manager();
                }
            },
        );
        state.source_watches.insert(id.to_owned(), watcher);
    }

    /// Tells every window that lists the repository manager that the list is out of date. A
    /// window whose scan is running scans once more when that scan has ended.
    pub(super) fn invalidate_manager(&self) {
        let owners = {
            let mut state = self.state();
            let owners = state.manager_owners.clone();
            for owner_id in &owners {
                let scanning = state
                    .manager_scans
                    .get(owner_id)
                    .is_some_and(|job| job.state.is_scanning());
                if scanning {
                    state.manager_rescan_pending.insert(*owner_id);
                }
            }
            owners
        };
        for owner_id in owners {
            self.publish_invalidation(
                owner_id,
                &RepositoryInvalidation::Manager {
                    revision: self.next_revision(),
                },
            );
        }
    }
}
