//! Opening, restoring and closing repositories in windows, and everything a request needs to know
//! about the repository it names.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use futures::future::{join_all, try_join_all};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::discovery::{map_git_failure, REPOSITORY_READ_OUTPUT_LIMIT, REPOSITORY_READ_TIMEOUT_MS};
use super::mutation::{inherit_scopes, MutationTrust};
use super::state::{AsOwner, Restore, Session, Sessions, SharedFailure};
use super::Backend;
use crate::clock::iso_timestamp;
use crate::dto::RepositorySummary;
use crate::error::{Error, ErrorCode, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::{check, is_manager_repository_id, is_repository_id, is_source_directory_id};
use crate::ipc::{OwnerId, Validate, Validation};
use crate::stores::named_workspaces::{Workspace, WorkspaceEdit, DEFAULT_WORKSPACE_ID};
use crate::stores::recent::{recent_path_status, RecentPathStatus, RecentRecord};
use crate::stores::support::{basename, path_key, with_suffix};
use crate::stores::tabs::{
    RepositoryTabOrientation, RepositoryTabPreferences, RepositoryTabRecord, RepositoryTabStore,
    RepositoryTabStoreOptions,
};

const WINDOW_CLOSED: &str = "The repository window was closed.";
const NOT_OPEN_IN_WINDOW: &str = "That repository is not open in this window.";

fn window_closed() -> Error {
    Error::not_open(WINDOW_CLOSED)
}

/// `recentRepositorySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentRepository {
    pub id: String,
    pub name: String,
    pub path: String,
    pub last_opened_at: String,
    pub status: RecentPathStatus,
    /// Whether the asking window has the repository open.
    pub open: bool,
}

/// One entry of `workspacesSchema`: a named workspace and whether a window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceEntry {
    #[serde(flatten)]
    pub workspace: Workspace,
    pub open: bool,
}

/// `workspacesSchema`: the named workspaces as one window sees them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspaces {
    pub revision: u64,
    /// The workspace of the asking window.
    pub active_id: String,
    pub entries: Vec<WorkspaceEntry>,
}

/// A saved tab that could not be restored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRecoveryTab {
    pub id: String,
    pub path: String,
    pub name: String,
    pub reason: String,
}

/// A settings document that was set aside because it could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRecoverySetting {
    /// The name of the document it was.
    pub name: String,
    /// Where the unreadable copy is kept.
    pub path: String,
}

/// `workspaceRecoverySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRecovery {
    pub tabs: Vec<WorkspaceRecoveryTab>,
    pub settings: Vec<WorkspaceRecoverySetting>,
}

/// `repositoryLocationSchema`: a directory named by an identifier the backend issued to the
/// window. The renderer never supplies the path itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryLocation {
    Open { id: String },
    Recent { id: String },
    ManagerRepository { id: String },
    SourceDirectory { id: String },
    Worktree { repository_id: String, worktree_id: String },
}

fn is_worktree_id(value: &str) -> bool {
    value.strip_prefix("worktree-").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl Validate for RepositoryLocation {
    fn validate(&self) -> Validation {
        match self {
            Self::Open { id } | Self::Recent { id } => check(is_repository_id(id), "repository id"),
            Self::ManagerRepository { id } => check(is_manager_repository_id(id), "manager repository id"),
            Self::SourceDirectory { id } => check(is_source_directory_id(id), "source directory id"),
            Self::Worktree {
                repository_id,
                worktree_id,
            } => {
                check(is_repository_id(repository_id), "repository id")?;
                check(is_worktree_id(worktree_id), "worktree id")
            }
        }
    }
}

impl Backend {
    // ----- Workspaces -----

    /// The saved tabs of the workspace the window shows.
    pub(super) fn tab_store_for(&self, owner_id: OwnerId) -> Result<Arc<RepositoryTabStore>> {
        let mut state = self.state();
        if state.closed_workspace_owners.contains(&owner_id) {
            return Err(Error::not_open("The workspace window closed."));
        }
        let id = state.workspace_of(owner_id).unwrap_or(DEFAULT_WORKSPACE_ID).to_owned();
        if id == DEFAULT_WORKSPACE_ID {
            return Ok(Arc::clone(&self.tab_store));
        }
        let store = state.workspace_tabs.entry(id.clone()).or_insert_with(|| {
            Arc::new(RepositoryTabStore::new(RepositoryTabStoreOptions {
                file_path: with_suffix(&self.paths.workspace, &format!(".{id}")),
                max_tabs: Some(self.max_open_tabs),
            }))
        });
        Ok(Arc::clone(store))
    }

    /// Makes the window show the workspace. A main window keeps one workspace for its whole life.
    pub fn bind_workspace(&self, owner_id: OwnerId, id: &str) -> Result<()> {
        let mut state = self.state();
        if state.sessions.contains_key(&owner_id) || state.workspace_of(owner_id).is_some() {
            return Err(Error::invalid_request("This window already owns a workspace."));
        }
        state.workspace_owners.push((owner_id, id.to_owned()));
        state.closed_workspace_owners.remove(&owner_id);
        Ok(())
    }

    /// The window that shows the workspace, when one does.
    pub fn workspace_owner(&self, id: &str) -> Option<OwnerId> {
        self.state()
            .workspace_owners
            .iter()
            .find(|(_, workspace)| workspace == id)
            .map(|(owner_id, _)| *owner_id)
    }

    /// The named workspaces as the window sees them.
    pub async fn workspaces(&self, owner: impl AsOwner) -> Result<Workspaces> {
        let owner_id = owner.owner_id();
        let saved = self.named_workspaces.read().await?;
        let state = self.state();
        Ok(Workspaces {
            revision: saved.revision,
            active_id: state.workspace_of(owner_id).unwrap_or(DEFAULT_WORKSPACE_ID).to_owned(),
            entries: saved
                .entries
                .into_iter()
                .map(|workspace| WorkspaceEntry {
                    open: state.workspace_owners.iter().any(|(_, id)| *id == workspace.id),
                    workspace,
                })
                .collect(),
        })
    }

    /// Applies one edit to the named workspaces and tells every main window. Edits run one at a
    /// time, in the order they were requested.
    pub async fn edit_workspace(&self, owner: impl AsOwner, request: WorkspaceEdit) -> Result<Workspaces> {
        let owner_id = owner.owner_id();
        let _turn = self.workspace_edits.lock().await;
        if let WorkspaceEdit::Color { repository_id, .. } = &request {
            self.operation_session(owner_id, repository_id)?;
        }
        let (active_id, open_ids) = {
            let state = self.state();
            let active_id = state.workspace_of(owner_id).unwrap_or(DEFAULT_WORKSPACE_ID).to_owned();
            let open_ids: HashSet<String> = state.workspace_owners.iter().map(|(_, id)| id.clone()).collect();
            (active_id, open_ids)
        };
        self.named_workspaces.edit(request, &active_id, &open_ids).await?;
        let workspaces = self.workspaces(owner_id).await?;
        self.workspaces_changed();
        Ok(workspaces)
    }

    /// Gives an inspector window a session of its own for a repository the source window has
    /// open. No tab is saved, nothing is watched and nothing is fetched for it.
    pub async fn attach_inspection_session(
        &self,
        owner: impl AsOwner,
        source: impl AsOwner,
        repository_id: &str,
    ) -> Result<()> {
        let (owner_id, source_owner_id) = (owner.owner_id(), source.owner_id());
        let generation = self.state().owner_generation(owner_id).unwrap_or(0);
        let summary = self
            .refresh_open_repository(source_owner_id, repository_id, false)
            .await?;
        let mut state = self.state();
        if state.owner_generation(owner_id).unwrap_or(0) != generation
            || state.session(source_owner_id, repository_id).is_none()
        {
            return Err(Error::not_open("The source repository window was closed."));
        }
        if state.sessions.contains_key(&owner_id) {
            return Err(Error::invalid_request("That inspector already has a repository."));
        }
        let mut sessions = Sessions::default();
        sessions.set(summary);
        state.sessions.insert(owner_id, sessions);
        state.inspectors.insert(owner_id);
        Ok(())
    }

    // ----- Restoring a window -----

    /// Makes sure the window's saved tabs were restored. The first request of a window starts the
    /// restoration; every request that arrives before it has ended waits for the same one.
    pub async fn ensure_sessions(&self, owner: impl AsOwner) -> Result<()> {
        let owner_id = owner.owner_id();
        let mut outcome = {
            let mut state = self.state();
            if state.sessions.contains_key(&owner_id) {
                return Ok(());
            }
            match state.restores.get(&owner_id) {
                Some(restore) => restore.outcome.clone(),
                None => {
                    let Some(backend) = self.this.upgrade() else {
                        return Err(window_closed());
                    };
                    let generation = state.owner_generation(owner_id).unwrap_or(0) + 1;
                    state.owner_generations.insert(owner_id, generation);
                    let token = state.token();
                    let (sender, receiver) = watch::channel(None);
                    state.restores.insert(
                        owner_id,
                        Restore {
                            token,
                            outcome: receiver.clone(),
                        },
                    );
                    // On a task of its own: the restoration belongs to the window, not to the
                    // request that happened to arrive first, and it runs under no request's
                    // authorization.
                    self.runtime.spawn(async move {
                        let result = backend.restore_sessions(owner_id, generation).await;
                        {
                            let mut state = backend.state();
                            if state
                                .restores
                                .get(&owner_id)
                                .is_some_and(|restore| restore.token == token)
                            {
                                state.restores.remove(&owner_id);
                            }
                        }
                        let _ = sender.send(Some(result.map_err(|error| SharedFailure::of(&error))));
                    });
                    receiver
                }
            }
        };
        let ended = outcome
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::internal("The restoration of the window's tabs was abandoned."))?;
        match ended.clone() {
            Some(Err(failure)) => Err(failure.into_error()),
            _ => Ok(()),
        }
    }

    async fn restore_sessions(&self, owner_id: OwnerId, generation: u64) -> Result<()> {
        let records = self.tab_store_for(owner_id)?.list_tabs().await?;
        // A tab that cannot be discovered stays saved, so its path remains recoverable.
        let discovered = join_all(records.iter().map(|record| self.discover(&record.path, None))).await;
        let mut restored = Sessions::default();
        for summary in discovered.into_iter().flatten() {
            if restored.len() >= self.max_open_tabs {
                break;
            }
            restored.set(summary);
        }
        let summaries = {
            let mut state = self.state();
            if state.owner_generation(owner_id) != Some(generation) {
                return Ok(());
            }
            let summaries = restored.values().to_vec();
            state.sessions.insert(owner_id, restored);
            for summary in &summaries {
                self.watch_repository(&mut state, owner_id, summary);
            }
            summaries
        };
        for summary in summaries {
            self.spawn_background_fetch_refresh(owner_id, summary);
        }
        Ok(())
    }

    /// Reads the repository's remotes and schedules its automatic fetches, without making the
    /// caller wait for it.
    pub(super) fn spawn_background_fetch_refresh(&self, owner_id: OwnerId, summary: RepositorySummary) {
        let Some(backend) = self.this.upgrade() else {
            return;
        };
        self.runtime.spawn(inherit_scopes(async move {
            backend.refresh_background_fetch(owner_id, &summary).await;
        }));
    }

    // ----- What a request may know about a repository -----

    /// Whether the window has sessions: its saved tabs were restored and it was not disposed.
    pub fn has_window(&self, owner: impl AsOwner) -> bool {
        self.state().sessions.contains_key(&owner.owner_id())
    }

    /// The life of the window number. It advances when the window's tabs are restored and when
    /// the window is disposed; a request that waits compares it before and after.
    pub fn owner_generation(&self, owner: impl AsOwner) -> Option<u64> {
        self.state().owner_generation(owner.owner_id())
    }

    /// The life of the repository's tab in the window. It advances when the tab is opened and
    /// when it is closed.
    pub fn session_generation(&self, owner: impl AsOwner, repository_id: &str) -> u64 {
        self.state().session_generation(owner.owner_id(), repository_id)
    }

    /// The repositories the window has open, in tab order, as they were last seen.
    pub fn list_open_cached(&self, owner: impl AsOwner) -> Vec<RepositorySummary> {
        self.state()
            .sessions
            .get(&owner.owner_id())
            .map(|sessions| sessions.values().to_vec())
            .unwrap_or_default()
    }

    /// The repository as the window's tab last saw it, without asking Git. For requests that only
    /// need the paths of an open repository.
    pub fn cached_session(&self, owner: impl AsOwner, repository_id: &str) -> Result<Session> {
        let owner_id = owner.owner_id();
        self.state()
            .session(owner_id, repository_id)
            .cloned()
            .map(|summary| Session { owner_id, summary })
            .ok_or_else(|| Error::not_open(NOT_OPEN_IN_WINDOW))
    }

    /// The cached session of a repository that no operation is running for. For requests that
    /// start an operation, or that must not run next to one.
    pub fn operation_session(&self, owner: impl AsOwner, repository_id: &str) -> Result<Session> {
        let session = self.cached_session(owner, repository_id)?;
        if self.operations.is_busy_for_repository(repository_id) {
            return Err(Error::operation_failed(
                "An operation is already running for this repository.",
            ));
        }
        Ok(session)
    }

    /// The repository as it is now: its directories are checked against what was opened, and its
    /// `HEAD` is read again. This is the lookup of every read and every mutation.
    ///
    /// Fails with `REPOSITORY_NOT_OPEN` when the tab is not open, when the directory has become a
    /// different repository, and when the tab or the window was closed while Git was being asked.
    pub async fn session(&self, owner: impl AsOwner, repository_id: &str) -> Result<Session> {
        let owner_id = owner.owner_id();
        let summary = self.refresh_open_repository(owner_id, repository_id, true).await?;
        Ok(Session { owner_id, summary })
    }

    /// Like [`Backend::session`], but with the `HEAD` the tab last saw. For requests that do not
    /// depend on the current branch.
    pub async fn session_without_head(&self, owner: impl AsOwner, repository_id: &str) -> Result<Session> {
        let owner_id = owner.owner_id();
        let summary = self.refresh_open_repository(owner_id, repository_id, false).await?;
        Ok(Session { owner_id, summary })
    }

    /// Like [`Backend::session`], for a request that needs a working tree: a bare repository is
    /// refused with `UNAVAILABLE`.
    pub async fn worktree_session(&self, owner: impl AsOwner, repository_id: &str) -> Result<Session> {
        let session = self.session(owner, repository_id).await?;
        session.require_worktree()?;
        Ok(session)
    }

    pub(super) async fn refresh_open_repository(
        &self,
        owner_id: OwnerId,
        id: &str,
        refresh_head: bool,
    ) -> Result<RepositorySummary> {
        self.require_git().await?;
        self.ensure_sessions(owner_id).await?;
        let (cached, generation, owner_generation) = {
            let state = self.state();
            let cached = state
                .session(owner_id, id)
                .cloned()
                .ok_or_else(|| Error::not_open("That repository tab is not open in this window."))?;
            (
                cached,
                state.session_generation(owner_id, id),
                state.owner_generation(owner_id),
            )
        };
        let refreshed = async {
            let key = self.topology_key(&cached).await?;
            let known = self.state().topology_keys.get(id).cloned();
            if known.as_deref() != Some(key.as_str()) {
                return self.discover(&cached.path, None).await;
            }
            let trusted = self.trust.is_trusted(&cached.common_dir).await;
            let head = if refresh_head {
                self.discover_head(&cached.path).await?
            } else {
                cached.head.clone()
            };
            Ok(RepositorySummary {
                trusted: Some(trusted),
                head,
                ..cached.clone()
            })
        };
        let summary = refreshed
            .await
            .map_err(|error| map_git_failure(error, "Git could not refresh the selected repository."))?;
        if summary.id != id {
            return Err(Error::not_open("That repository is no longer open in this window."));
        }
        let state = self.state();
        if state.session_generation(owner_id, id) != generation
            || state.owner_generation(owner_id) != owner_generation
            || state.session(owner_id, id).is_none()
        {
            return Err(Error::not_open(
                "That repository tab was closed while it was being read.",
            ));
        }
        Ok(summary)
    }

    // ----- Opening and closing -----

    async fn remember(&self, summary: &RepositorySummary) -> Result<()> {
        self.manager_store.remember(&summary.path).await?;
        self.recent_store
            .add(RecentRecord {
                id: summary.id.clone(),
                name: summary.name.clone(),
                path: summary.path.clone(),
                last_opened_at: iso_timestamp((self.clock)()),
            })
            .await
    }

    /// Makes the repository a session of the window and starts watching it, unless the window was
    /// closed since `generation` was noted.
    fn add_session(&self, owner_id: OwnerId, generation: Option<u64>, summary: &RepositorySummary) -> Result<()> {
        let mut state = self.state();
        if state.owner_generation(owner_id) != generation {
            return Err(window_closed());
        }
        if state.session(owner_id, &summary.id).is_none() {
            state.advance_session_generation(owner_id, &summary.id);
        }
        state.sessions.entry(owner_id).or_default().set(summary.clone());
        self.watch_repository(&mut state, owner_id, summary);
        Ok(())
    }

    /// The window's generation, for a request that is about to add a tab to it.
    fn window_generation(&self, owner_id: OwnerId) -> Result<Option<u64>> {
        let state = self.state();
        if !state.sessions.contains_key(&owner_id) {
            return Err(window_closed());
        }
        Ok(state.owner_generation(owner_id))
    }

    fn check_capacity(&self, owner_id: OwnerId, id: &str) -> Result<()> {
        let state = self.state();
        let sessions = state.sessions.get(&owner_id);
        if !sessions.is_some_and(|sessions| sessions.has(id)) && sessions.map_or(0, Sessions::len) >= self.max_open_tabs
        {
            return Err(Error::operation_failed(
                "Close a repository tab before opening another one.",
            ));
        }
        Ok(())
    }

    async fn save_tab(&self, owner_id: OwnerId, summary: &RepositorySummary) -> Result<()> {
        self.remember(summary).await?;
        self.tab_store_for(owner_id)?
            .add_tab(RepositoryTabRecord {
                id: summary.id.clone(),
                path: summary.path.clone(),
            })
            .await?;
        self.tab_store_for(owner_id)?
            .set_active_repository_id(Some(&summary.id))
            .await
    }

    /// Opens the repository at `input_path` as a tab of the window, or selects the tab it already
    /// has. `display_name` names the tab when the user has given the repository no alias.
    pub async fn open(
        &self,
        owner: impl AsOwner,
        input_path: &str,
        display_name: Option<&str>,
    ) -> Result<RepositorySummary> {
        let owner_id = owner.owner_id();
        self.require_git().await?;
        self.ensure_sessions(owner_id).await?;
        let generation = self.window_generation(owner_id)?;
        let directory = self.canonical_directory(input_path).await?;
        let summary = self.discover(&directory, display_name).await?;
        if self.state().owner_generation(owner_id) != generation {
            return Err(window_closed());
        }
        self.check_capacity(owner_id, &summary.id)?;
        self.save_tab(owner_id, &summary).await?;
        self.add_session(owner_id, generation, &summary)?;
        self.spawn_background_fetch_refresh(owner_id, summary.clone());
        Ok(summary)
    }

    /// Creates a repository in the directory and opens it. A directory the application turned
    /// into a repository itself is trusted; one that already was a repository keeps its trust.
    pub async fn initialize(&self, owner: impl AsOwner, input_path: &str, bare: bool) -> Result<RepositorySummary> {
        let owner_id = owner.owner_id();
        self.require_git().await?;
        self.ensure_sessions(owner_id).await?;
        let generation = self.window_generation(owner_id)?;
        let directory = self.canonical_directory(input_path).await?;
        {
            let state = self.state();
            let open = state.sessions.get(&owner_id).map(Sessions::values).unwrap_or_default();
            if open.len() >= self.max_open_tabs && !open.iter().any(|entry| entry.path == directory) {
                return Err(Error::operation_failed(
                    "Close a repository tab before initializing another one.",
                ));
            }
        }
        let marker = Path::new(&directory).join(if bare { "HEAD" } else { ".git" });
        let existing = match tokio::fs::symlink_metadata(&marker).await {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let mut args = git_args!["init", "--quiet"];
        if bare {
            args.push("--bare".to_owned());
        }
        self.application_action(|| {
            self.reads.run(
                &args,
                RunOptions::new(&directory)
                    .timeout_ms(REPOSITORY_READ_TIMEOUT_MS)
                    .max_output_bytes(REPOSITORY_READ_OUTPUT_LIMIT),
            )
        })
        .await
        .map_err(|error| map_git_failure(error, "Git could not initialize the selected directory."))?;
        let mut summary = self.discover(&directory, None).await?;
        if !existing {
            self.trust.set(&summary.common_dir, true).await?;
        }
        summary.trusted = Some(self.trust.is_trusted(&summary.common_dir).await);
        summary.working_tree = self.inspect_working_tree(summary.worktree_path.as_deref()).await;
        self.check_capacity(owner_id, &summary.id)?;
        self.save_tab(owner_id, &summary).await?;
        self.add_session(owner_id, generation, &summary)?;
        self.spawn_background_fetch_refresh(owner_id, summary.clone());
        Ok(summary)
    }

    /// The recently opened repositories, newest first, with the names the user gave them.
    pub async fn list_recent(&self, owner: impl AsOwner) -> Result<Vec<RecentRepository>> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        let entries = self.recent_store.list().await?;
        let configuration = self.manager_store.configuration().await?;
        let statuses = join_all(entries.iter().map(|entry| recent_path_status(&entry.path))).await;
        let state = self.state();
        Ok(entries
            .into_iter()
            .zip(statuses)
            .map(|(entry, status)| {
                let alias = configuration
                    .repositories
                    .iter()
                    .find(|repository| repository.path == entry.path)
                    .map(|repository| repository.name.clone())
                    .filter(|name| !name.is_empty());
                RecentRepository {
                    open: state.session(owner_id, &entry.id).is_some(),
                    name: alias.unwrap_or(entry.name),
                    id: entry.id,
                    path: entry.path,
                    last_opened_at: entry.last_opened_at,
                    status,
                }
            })
            .collect())
    }

    /// The window's tabs with their current `HEAD`, change count and reference version.
    pub async fn list_open(&self, owner: impl AsOwner) -> Result<Vec<RepositorySummary>> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        let (owner_generation, current) = {
            let state = self.state();
            let Some(sessions) = state.sessions.get(&owner_id) else {
                return Ok(Vec::new());
            };
            let current: Vec<(RepositorySummary, u64)> = sessions
                .values()
                .iter()
                .map(|summary| (summary.clone(), state.session_generation(owner_id, &summary.id)))
                .collect();
            (state.owner_generation(owner_id), current)
        };
        let refreshed = try_join_all(current.into_iter().map(|(summary, generation)| async move {
            Ok::<_, Error>((self.refresh_summary(summary).await?, generation))
        }))
        .await?;
        let mut state = self.state();
        if state.owner_generation(owner_id) != owner_generation {
            return Ok(Vec::new());
        }
        // A tab that was closed, or closed and opened again, while Git was being asked keeps
        // what it has now.
        let current: Vec<RepositorySummary> = refreshed
            .into_iter()
            .filter(|(summary, generation)| {
                state
                    .session(owner_id, &summary.id)
                    .is_some_and(|session| session.path == summary.path)
                    && state.session_generation(owner_id, &summary.id) == *generation
            })
            .map(|(summary, _)| summary)
            .collect();
        let Some(sessions) = state.sessions.get_mut(&owner_id) else {
            return Ok(Vec::new());
        };
        for summary in current {
            sessions.set(summary);
        }
        Ok(sessions.values().to_vec())
    }

    /// Closes the tab. The saved tab goes first, then the session, then its watcher.
    pub async fn close(&self, owner: impl AsOwner, id: &str) -> Result<()> {
        let owner_id = owner.owner_id();
        self.extensions
            .each(|extension| extension.repository_closed(owner_id, id));
        self.ensure_sessions(owner_id).await?;
        let ids = {
            let state = self.state();
            match state.sessions.get(&owner_id) {
                Some(sessions) if sessions.has(id) => sessions.ids(),
                _ => return Err(Error::not_open(NOT_OPEN_IN_WINDOW)),
            }
        };
        let preferences = self.tab_store_for(owner_id)?.get_preferences().await?;
        self.tab_store_for(owner_id)?.remove_tab(id).await?;
        if preferences.active_repository_id.as_deref() == Some(id) {
            // The tab before the closed one becomes active, or the one after it.
            let index = ids.iter().position(|entry| entry == id);
            let next = index.and_then(|index| {
                index
                    .checked_sub(1)
                    .and_then(|before| ids.get(before))
                    .or(ids.get(index + 1))
            });
            self.tab_store_for(owner_id)?
                .set_active_repository_id(next.map(String::as_str))
                .await?;
        }
        self.forget_session(owner_id, id);
        Ok(())
    }

    /// Removes the session and everything that exists because of it. The saved tab is not
    /// touched.
    fn forget_session(&self, owner_id: OwnerId, id: &str) {
        let _runtime = self.runtime.enter();
        for operation_id in self.background_fetch.remove(owner_id, id) {
            self.operations.cancel(owner_id, &operation_id);
        }
        let watcher = {
            let mut state = self.state();
            if let Some(sessions) = state.sessions.get_mut(&owner_id) {
                sessions.remove(id);
            }
            state.advance_session_generation(owner_id, id);
            self.release_watch(&mut state, owner_id, id)
        };
        self.reads.invalidate();
        if let Some(watcher) = watcher {
            self.dispose_watcher(watcher);
        }
        self.extensions
            .each(|extension| extension.repository_closed(owner_id, id));
    }

    /// Closes every tab, in every window, whose working tree is `path` (or lies below it when
    /// `descendants` is set) and, when `common_dir` is given, belongs to that repository. For
    /// operations that remove a working tree.
    pub async fn close_removed_repository_tabs(&self, path: &str, common_dir: Option<&str>, descendants: bool) {
        let target = path_key(path).into_owned();
        let below = format!("{target}{}", std::path::MAIN_SEPARATOR);
        let removals: Vec<(OwnerId, String)> = {
            let state = self.state();
            let mut owners: Vec<_> = state.sessions.iter().collect();
            owners.sort_unstable_by_key(|(owner_id, _)| **owner_id);
            owners
                .into_iter()
                .flat_map(|(owner_id, sessions)| sessions.values().iter().map(move |summary| (*owner_id, summary)))
                .filter(|(_, summary)| {
                    summary.worktree_path.as_deref().is_some_and(|worktree_path| {
                        let key = path_key(worktree_path);
                        key == target.as_str() || (descendants && key.starts_with(&below))
                    }) && common_dir.is_none_or(|common_dir| summary.common_dir == common_dir)
                })
                .map(|(owner_id, summary)| (owner_id, summary.id.clone()))
                .collect()
        };
        for (owner_id, id) in removals {
            if self.close(owner_id, &id).await.is_err() {
                // The saved tab could not be updated; the session must not outlive its directory.
                self.forget_session(owner_id, &id);
            }
        }
    }

    // ----- Tabs -----

    pub async fn tab_preferences(&self, owner: impl AsOwner) -> Result<RepositoryTabPreferences> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        self.tab_store_for(owner_id)?.get_preferences().await
    }

    /// Puts the window's tabs in the order of `ids`, which must name exactly the open tabs.
    pub async fn reorder_tabs(&self, owner: impl AsOwner, ids: &[String]) -> Result<Vec<RepositorySummary>> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        let generation = {
            let state = self.state();
            let Some(current) = state.sessions.get(&owner_id) else {
                return Err(window_closed());
            };
            let distinct: HashSet<&String> = ids.iter().collect();
            if ids.len() != current.len() || distinct.len() != ids.len() || ids.iter().any(|id| !current.has(id)) {
                return Err(Error::invalid_request("The tab order changed. Refresh and try again."));
            }
            state.owner_generation(owner_id)
        };
        self.tab_store_for(owner_id)?.reorder(ids).await?;
        {
            let mut state = self.state();
            if state.owner_generation(owner_id) != generation {
                return Err(window_closed());
            }
            if let Some(current) = state.sessions.get_mut(&owner_id) {
                // A tab opened meanwhile keeps its place after the reordered ones; one closed
                // meanwhile stays closed.
                let mut ordered = current.ordered_by(ids.iter().map(String::as_str));
                for summary in current.values() {
                    if !ordered.has(&summary.id) {
                        ordered.set(summary.clone());
                    }
                }
                *current = ordered;
            }
        }
        self.list_open(owner_id).await
    }

    /// Shows the repository list (vertical) or hides it (horizontal).
    pub async fn set_tab_orientation(
        &self,
        owner: impl AsOwner,
        orientation: RepositoryTabOrientation,
    ) -> Result<RepositoryTabPreferences> {
        let owner_id = owner.owner_id();
        self.tab_store_for(owner_id)?.set_tab_orientation(orientation).await?;
        self.tab_store_for(owner_id)?.get_preferences().await
    }

    pub async fn select_tab(&self, owner: impl AsOwner, id: &str) -> Result<RepositoryTabPreferences> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        if self.state().session(owner_id, id).is_none() {
            return Err(Error::not_open("That repository tab is not open in this window."));
        }
        self.tab_store_for(owner_id)?.set_active_repository_id(Some(id)).await?;
        self.tab_store_for(owner_id)?.get_preferences().await
    }

    pub async fn remove_recent(&self, id: &str) -> Result<()> {
        self.recent_store.remove(id).await
    }

    // ----- Trust -----

    /// Trusts the repository or revokes its trust, for every window and every linked worktree. A
    /// revocation waits for the writes that are running and keeps queued ones from starting.
    pub async fn set_trust(&self, owner: impl AsOwner, id: &str, trusted: bool) -> Result<()> {
        let owner_id = owner.owner_id();
        if self.state().session(owner_id, id).is_none() {
            return Err(Error::not_open("Open this repository before changing its trust."));
        }
        let summary = self.refresh_open_repository(owner_id, id, false).await?;
        let related: Vec<String> = {
            let state = self.state();
            state
                .sessions
                .values()
                .flat_map(|sessions| sessions.values())
                .filter(|repository| repository.common_dir == summary.common_dir)
                .map(|repository| repository.id.clone())
                .collect()
        };
        if related.iter().any(|id| self.operations.is_busy_for_repository(id)) {
            return Err(Error::operation_failed(
                "Wait for repository operations to finish before changing trust.",
            ));
        }
        self.with_repository_mutation(&summary.common_dir, MutationTrust::NotRequired, || {
            self.trust.set(&summary.common_dir, trusted)
        })
        .await?;
        self.reads.invalidate();
        let mut updated: Vec<(OwnerId, RepositorySummary)> = {
            let mut state = self.state();
            state
                .sessions
                .iter_mut()
                .flat_map(|(owner_id, sessions)| {
                    sessions
                        .values_mut()
                        .iter_mut()
                        .map(move |repository| (*owner_id, repository))
                })
                .filter(|(_, repository)| repository.common_dir == summary.common_dir)
                .map(|(owner_id, repository)| {
                    repository.trusted = Some(trusted);
                    (owner_id, repository.clone())
                })
                .collect()
        };
        updated.sort_by_key(|(owner_id, _)| *owner_id);
        join_all(
            updated
                .iter()
                .map(|(owner_id, repository)| self.refresh_background_fetch(*owner_id, repository)),
        )
        .await;
        Ok(())
    }

    // ----- Recovery -----

    /// The saved tabs that are not open, and the settings documents that were set aside.
    pub async fn workspace_recovery(&self, owner: impl AsOwner) -> Result<WorkspaceRecovery> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        // Loading a document is what sets an unreadable one aside, so it is listed below.
        tokio::try_join!(self.recent_store.list(), self.manager_store.configuration())?;
        let _ = self.git_instances.read().await;
        let _ = self.fetch_preferences.is_globally_enabled().await;
        let mut tabs = Vec::new();
        for tab in self.tab_store_for(owner_id)?.list_tabs().await? {
            let open = self.state().session(owner_id, &tab.id).is_some();
            if !open || recent_path_status(&tab.path).await != RecentPathStatus::Available {
                tabs.push(WorkspaceRecoveryTab {
                    name: basename(&tab.path).to_owned(),
                    id: tab.id,
                    path: tab.path,
                    reason: "The saved repository could not be opened. Retry, locate its new folder, or remove the saved tab."
                        .to_owned(),
                });
            }
        }
        let mut settings = Vec::new();
        for file in self.paths.settings_files() {
            let (Some(directory), Some(file_name)) = (file.parent(), file.file_name()) else {
                continue;
            };
            let file_name = file_name.to_string_lossy().into_owned();
            let (corrupt, invalid) = (format!("{file_name}.corrupt-"), format!("{file_name}.invalid-"));
            let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
                continue;
            };
            let mut names = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            // The operating system lists a directory in no particular order.
            names.sort();
            settings.extend(
                names
                    .into_iter()
                    .filter(|name| name.starts_with(&corrupt) || name.starts_with(&invalid))
                    .map(|name| WorkspaceRecoverySetting {
                        name: file_name.clone(),
                        path: directory.join(name).to_string_lossy().into_owned(),
                    }),
            );
        }
        settings.truncate(100);
        Ok(WorkspaceRecovery { tabs, settings })
    }

    /// Opens a saved tab at the folder the user located, or forgets it when `path` is `None`.
    pub async fn recover_tab(
        &self,
        owner: impl AsOwner,
        id: &str,
        path: Option<&str>,
    ) -> Result<Option<RepositorySummary>> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        let generation = self.state().owner_generation(owner_id);
        let saved_tab = self
            .tab_store_for(owner_id)?
            .list_tabs()
            .await?
            .into_iter()
            .find(|tab| tab.id == id);
        let previous = match &saved_tab {
            Some(tab) => Some((tab.id.clone(), tab.path.clone())),
            None => self
                .recent_store
                .list()
                .await?
                .into_iter()
                .find(|entry| entry.id == id)
                .map(|entry| (entry.id, entry.path)),
        };
        let Some((previous_id, previous_path)) = previous else {
            return Err(Error::invalid_request("That saved tab is no longer listed."));
        };
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            self.forget_session(owner_id, id);
            self.tab_store_for(owner_id)?.forget(id).await?;
            return Ok(None);
        };
        self.require_git().await?;
        let directory = self.canonical_directory(path).await?;
        let alias = self
            .manager_store
            .configuration()
            .await?
            .repositories
            .into_iter()
            .find(|entry| entry.path == previous_path)
            .map(|entry| entry.name)
            .filter(|name| !name.is_empty());
        let summary = self.discover(&directory, alias.as_deref()).await?;
        if self.state().owner_generation(owner_id) != generation {
            return Err(window_closed());
        }
        let record = RepositoryTabRecord {
            id: summary.id.clone(),
            path: summary.path.clone(),
        };
        if summary.id != previous_id {
            if saved_tab.is_some() {
                self.tab_store_for(owner_id)?.replace(&previous_id, record).await?;
            } else {
                self.tab_store_for(owner_id)?.add_tab(record).await?;
            }
            self.forget_session(owner_id, &previous_id);
            self.recent_store.remove(&previous_id).await?;
            self.manager_store.relocate(&previous_path, &summary.path).await?;
        } else if saved_tab.is_none() {
            self.tab_store_for(owner_id)?.add_tab(record).await?;
        }
        self.remember(&summary).await?;
        self.tab_store_for(owner_id)?
            .set_active_repository_id(Some(&summary.id))
            .await?;
        self.add_session(owner_id, generation, &summary)?;
        let order = self.tab_store_for(owner_id)?.list_tabs().await?;
        {
            let mut state = self.state();
            if state.owner_generation(owner_id) == generation {
                if let Some(sessions) = state.sessions.get_mut(&owner_id) {
                    *sessions = sessions.ordered_by(order.iter().map(|tab| tab.id.as_str()));
                }
            }
        }
        self.spawn_background_fetch_refresh(owner_id, summary.clone());
        Ok(Some(summary))
    }

    // ----- Locations -----

    /// The directory behind an identifier the backend issued to the window. It must still be a
    /// directory.
    pub async fn resolve_location(
        self: &Arc<Self>,
        owner: impl AsOwner,
        location: &RepositoryLocation,
    ) -> Result<String> {
        let owner_id = owner.owner_id();
        self.ensure_sessions(owner_id).await?;
        let path = match location {
            RepositoryLocation::Open { id } => Some(
                self.state()
                    .session(owner_id, id)
                    .map(|summary| summary.path.clone())
                    .ok_or_else(|| Error::not_open(NOT_OPEN_IN_WINDOW))?,
            ),
            RepositoryLocation::Recent { id } => self
                .recent_store
                .list()
                .await?
                .into_iter()
                .find(|entry| entry.id == *id)
                .map(|entry| entry.path),
            RepositoryLocation::ManagerRepository { id } => self
                .state()
                .manager_repository_paths
                .get(&owner_id)
                .and_then(|paths| paths.get(id).cloned()),
            RepositoryLocation::SourceDirectory { id } => Some(
                self.manager_store
                    .list()
                    .await?
                    .into_iter()
                    .find(|source| source.id == *id)
                    .map(|source| source.path)
                    .ok_or_else(|| {
                        Error::expected(
                            ErrorCode::SourceDirectoryNotFound,
                            "That source directory is no longer configured.",
                        )
                    })?,
            ),
            RepositoryLocation::Worktree {
                repository_id,
                worktree_id,
            } => {
                if self.state().session(owner_id, repository_id).is_none() {
                    return Err(Error::not_open(
                        "Open the repository tab before opening one of its worktrees.",
                    ));
                }
                let locator = self.ports.worktree_locator()?;
                locator
                    .worktree_path(self, owner_id, repository_id, worktree_id)
                    .await?
            }
        };
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            return Err(Error::expected(
                ErrorCode::PathNotFound,
                "That repository is no longer listed.",
            ));
        };
        match tokio::fs::metadata(&path).await {
            Ok(details) if details.is_dir() => Ok(path),
            Ok(_) => Err(Error::expected(
                ErrorCode::NotADirectory,
                "That location is no longer a directory.",
            )),
            Err(_) => Err(Error::expected(
                ErrorCode::PathNotFound,
                "That directory no longer exists.",
            )),
        }
    }
}
