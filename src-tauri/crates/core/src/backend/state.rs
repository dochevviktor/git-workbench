//! The in-memory tables of the session core and the small types they are built from.
//!
//! Everything here sits behind the one `state` mutex of [`Backend`](super::Backend); see the
//! locking rules at the top of the parent module.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::manager::RepositoryManagerScan;
use crate::dto::RepositorySummary;
use crate::error::{Error, Result};
use crate::ipc::{Caller, OwnerId};
use crate::stores::tabs::RepositoryTabStore;
use crate::watch::directory_watcher::DirectoryWatcher;

/// Anything that names the window a request belongs to: the `Caller` a handler receives, or the
/// window's number itself.
pub trait AsOwner {
    fn owner_id(&self) -> OwnerId;
}

impl AsOwner for OwnerId {
    fn owner_id(&self) -> OwnerId {
        *self
    }
}

impl AsOwner for Caller {
    fn owner_id(&self) -> OwnerId {
        self.owner_id
    }
}

impl AsOwner for &Caller {
    fn owner_id(&self) -> OwnerId {
        self.owner_id
    }
}

/// One open repository as one window addresses it: the snapshot a request works on.
///
/// A session is a value, not a handle. It is taken at the start of a request and stays what it
/// was when the tab is closed meanwhile; the checks that the tab is still open are made by the
/// lookup that returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub owner_id: OwnerId,
    pub summary: RepositorySummary,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.summary.id
    }

    /// The working tree, or `None` for a bare repository.
    pub fn worktree_path(&self) -> Option<&Path> {
        self.summary.worktree_path.as_deref().map(Path::new)
    }

    /// This worktree's own Git directory.
    pub fn git_dir(&self) -> &Path {
        Path::new(&self.summary.git_dir)
    }

    /// The Git directory every linked worktree shares. Trust and the mutation queue are keyed by
    /// it.
    pub fn common_dir(&self) -> &Path {
        Path::new(&self.summary.common_dir)
    }

    /// The key of this repository's mutation queue and of its trust: the common directory as text.
    pub fn mutation_key(&self) -> &str {
        &self.summary.common_dir
    }

    /// Where Git commands for this repository run: the working tree, or the common directory of a
    /// bare repository.
    pub fn cwd(&self) -> &Path {
        self.worktree_path().unwrap_or_else(|| self.common_dir())
    }

    /// The working tree, or the failure every working-tree feature reports for a bare repository.
    pub fn require_worktree(&self) -> Result<&Path> {
        self.worktree_path()
            .ok_or_else(|| Error::unavailable("This repository has no working tree."))
    }

    pub fn trusted(&self) -> bool {
        self.summary.trusted == Some(true)
    }
}

/// The repositories one window has open, in tab order.
#[derive(Debug, Clone, Default)]
pub(super) struct Sessions {
    entries: Vec<RepositorySummary>,
}

impl Sessions {
    pub(super) fn get(&self, id: &str) -> Option<&RepositorySummary> {
        self.entries.iter().find(|summary| summary.id == id)
    }

    pub(super) fn has(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    /// Replaces the repository where it stands, or appends it as the last tab.
    pub(super) fn set(&mut self, summary: RepositorySummary) {
        match self.entries.iter_mut().find(|entry| entry.id == summary.id) {
            Some(entry) => *entry = summary,
            None => self.entries.push(summary),
        }
    }

    pub(super) fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|summary| summary.id != id);
        self.entries.len() != before
    }

    pub(super) fn values(&self) -> &[RepositorySummary] {
        &self.entries
    }

    pub(super) fn values_mut(&mut self) -> &mut [RepositorySummary] {
        &mut self.entries
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.entries.iter().map(|summary| summary.id.clone()).collect()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The same repositories in the order of `ids`; an id that is not open is skipped.
    pub(super) fn ordered_by<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            entries: ids.into_iter().filter_map(|id| self.get(id).cloned()).collect(),
        }
    }
}

/// The restoration of one window's saved tabs, shared by every request that arrives meanwhile.
#[derive(Clone)]
pub(super) struct Restore {
    /// Tells this restoration from a later one of the same window.
    pub(super) token: u64,
    /// `None` until the restoration has ended.
    pub(super) outcome: watch::Receiver<Option<std::result::Result<(), SharedFailure>>>,
}

/// A failure several waiters receive. Expected and Git failures keep their identity; anything
/// else keeps its text, which only ever reaches the log.
#[derive(Debug, Clone)]
pub(super) enum SharedFailure {
    Expected(crate::error::BackendError),
    Git(crate::error::GitError),
    Internal(String),
}

impl SharedFailure {
    pub(super) fn of(error: &Error) -> Self {
        match error {
            Error::Expected(expected) => Self::Expected(expected.clone()),
            Error::Git(git) => Self::Git(git.clone()),
            other => Self::Internal(other.to_string()),
        }
    }

    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Expected(expected) => Error::Expected(expected),
            Self::Git(git) => Error::Git(git),
            Self::Internal(message) => Error::Internal(message),
        }
    }
}

/// One watched repository. Every window that has it open is told about its changes.
pub(super) struct RepositoryWatch {
    pub(super) watcher: DirectoryWatcher,
    /// Shared with the watcher's callback, in the order the windows opened the repository.
    pub(super) owners: Arc<Mutex<Vec<OwnerId>>>,
}

/// One window's repository-manager scan.
pub(super) struct ScanJob {
    /// Tells this job from the one that replaces it.
    pub(super) token: u64,
    pub(super) state: RepositoryManagerScan,
    pub(super) cancel: CancellationToken,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) sessions: HashMap<OwnerId, Sessions>,
    /// Counts how often a repository was opened or closed in a window, so a read that began
    /// before a close never answers for the tab that was opened afterwards.
    pub(super) session_generations: HashMap<(OwnerId, String), u64>,
    /// Counts the lives of a window number: restoration and disposal both advance it.
    pub(super) owner_generations: HashMap<OwnerId, u64>,
    pub(super) restores: HashMap<OwnerId, Restore>,
    /// Main window → workspace, in the order the windows were bound.
    pub(super) workspace_owners: Vec<(OwnerId, String)>,
    pub(super) closed_workspace_owners: HashSet<OwnerId>,
    pub(super) workspace_tabs: HashMap<String, Arc<RepositoryTabStore>>,
    /// Windows whose session was attached for inspection: they receive the events every window
    /// receives, although the shell does not list them as main windows.
    pub(super) inspectors: HashSet<OwnerId>,
    /// The manager repository identifiers issued to each window, with the paths they stand for.
    pub(super) manager_repository_paths: HashMap<OwnerId, Arc<HashMap<String, String>>>,
    pub(super) topology_keys: HashMap<String, String>,
    pub(super) watches: HashMap<String, RepositoryWatch>,
    pub(super) source_watches: HashMap<String, DirectoryWatcher>,
    /// Windows that have listed the repository manager, in the order they first did.
    pub(super) manager_owners: Vec<OwnerId>,
    pub(super) manager_rescan_pending: HashSet<OwnerId>,
    pub(super) manager_scans: HashMap<OwnerId, ScanJob>,
    pub(super) next_token: u64,
    pub(super) disposed: bool,
}

impl State {
    pub(super) fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    pub(super) fn owner_generation(&self, owner_id: OwnerId) -> Option<u64> {
        self.owner_generations.get(&owner_id).copied()
    }

    pub(super) fn session_generation(&self, owner_id: OwnerId, id: &str) -> u64 {
        self.session_generations
            .get(&(owner_id, id.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn advance_session_generation(&mut self, owner_id: OwnerId, id: &str) {
        *self.session_generations.entry((owner_id, id.to_owned())).or_insert(0) += 1;
    }

    pub(super) fn session(&self, owner_id: OwnerId, id: &str) -> Option<&RepositorySummary> {
        self.sessions.get(&owner_id).and_then(|sessions| sessions.get(id))
    }

    pub(super) fn workspace_of(&self, owner_id: OwnerId) -> Option<&str> {
        self.workspace_owners
            .iter()
            .find(|(owner, _)| *owner == owner_id)
            .map(|(_, workspace)| workspace.as_str())
    }
}
