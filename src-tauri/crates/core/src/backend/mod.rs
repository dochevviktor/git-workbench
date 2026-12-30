//! The backend object: every store and service of one running application, and the session core
//! that decides which window may address which repository.
//!
//! A window opens repositories into *sessions*. Every request names a window (the [`Caller`](crate::ipc::Caller)) and
//! a repository identifier, and reaches a repository only through a session of that window. The
//! session core owns the sessions, the saved tabs and workspaces behind them, repository trust,
//! the per-repository mutation queue, the operation registry, the watchers and the repository
//! manager. The feature slices (`slices::e1` … `slices::e6`) build on it; the section *The seam*
//! below is their manual.
//!
//! # Locking
//!
//! The rules are few and there is no lock order to remember, because no two locks of the backend
//! are ever held across an `.await`, a Git process, file I/O or a call into the shell.
//!
//! | What | Guarded by | Held across an await |
//! |---|---|---|
//! | Sessions, generations, restorations, workspace bindings, watch and manager tables | `state`, one `std::sync::Mutex` | never |
//! | The listeners of one repository watcher | a mutex of their own, taken inside `state` or alone | never |
//! | The mutation queue's barriers | a mutex of their own, taken alone | never |
//! | Extensions and ports | a mutex each, taken alone; hooks run after it is released | never |
//! | Saved documents (tabs, recents, manager, workspaces, preferences, trust) | the store's own async mutex | only inside the store |
//! | `workspace:edit` | `workspace_edits`, an async mutex | yes: it *is* the queue of workspace edits |
//!
//! Everything the original did between two `await`s is one critical section of `state` here, so
//! its invariants hold on a multi-threaded runtime as they held on one thread. What the original
//! protected across an `await` it protected with counters, and so does this module: an *owner
//! generation* advances whenever a window's sessions are restored or disposed, a *session
//! generation* whenever a repository is opened or closed in a window. A request notes the
//! generations before it waits and compares them afterwards, and a result that belongs to an
//! earlier life of the tab or the window is refused or dropped, never written back.
//!
//! Events are emitted and extension hooks are called after `state` is released.
//!
//! # What is ordered and what runs concurrently
//!
//! Kept in order on purpose:
//!
//! - Mutations of one repository, and of repositories whose common directories contain one
//!   another (a submodule and its parent), run strictly one after the other in request order
//!   ([`Backend::with_repository_mutation`]). A queued mutation of a cancelled operation gives up
//!   its place without letting a later one overtake the work still ahead.
//! - One operation per repository at a time, across all windows ([`Backend::start_operation`]).
//! - The steps of opening, initializing, closing and recovering a tab run in the original order:
//!   the saved documents are written before the session appears, and the session disappears
//!   before its watcher is released.
//! - The restoration of a window's saved tabs runs once; every request that arrives meanwhile
//!   waits for the same restoration.
//! - Workspace edits run one at a time.
//!
//! Concurrent, where the original ran one after the other only because it had one thread:
//!
//! - Requests of different windows, and reads of different repositories in one window, never
//!   wait for each other. The only shared bound is the [`ReadCoordinator`]'s process limit.
//! - Restoring a window discovers its saved tabs concurrently and keeps them in saved order.
//! - Discovering a repository asks its three independent `rev-parse` questions at once, and its
//!   `HEAD` and status at once.
//! - The repository manager scans its source directories concurrently and lists them in order.
//!
//! # The seam
//!
//! A slice receives `&Arc<Backend>` in its `register` function and gets everything from it:
//!
//! - **Sessions.** [`Backend::session`] (topology and `HEAD` checked),
//!   [`Backend::session_without_head`], [`Backend::worktree_session`] (refuses a bare repository),
//!   [`Backend::operation_session`] (cached, refuses a busy repository) and
//!   [`Backend::cached_session`]. Each takes the [`Caller`](crate::ipc::Caller) or an [`OwnerId`] and fails with the
//!   original's errors. A [`Session`] carries the paths.
//! - **Git.** [`Backend::runner`] is the default: trust-gated, and identical reads are shared and
//!   bounded. [`Backend::uncoordinated_runner`] is the same gate without sharing, for commands
//!   whose output must not be reused. [`Backend::authorized`] opens the gate for a trusted
//!   repository, [`Backend::application_action`] opens it for work that is the application's own
//!   (a new destination, global settings). The scopes do not follow `tokio::spawn`; wrap spawned
//!   work in [`inherit_scopes`].
//! - **Mutations.** [`Backend::with_repository_mutation`].
//! - **Operations.** [`Backend::start_operation`]; events reach the owning window by themselves.
//! - **State and lifecycle.** [`Backend::extension`] with the [`Extension`] hooks.
//! - **Git credentials.** [`Backend::git_credentials`], for the slice that owns the accounts.
//! - **Events and the shell.** [`Backend::emit`], [`Backend::emit_to_main_windows`],
//!   [`Backend::emit_to_all_windows`], [`Backend::settings_changed`], [`Backend::shell`].

mod credentials;
mod discovery;
mod extensions;
mod git_source;
mod ipc;
mod manager;
mod mutation;
mod operations;
mod preferences;
mod sessions;
mod slices;
mod state;
mod watching;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use serde::Serialize;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{watch, OnceCell};

pub use credentials::AccountCredentials;
pub use discovery::{map_git_failure, REPOSITORY_READ_OUTPUT_LIMIT, REPOSITORY_READ_TIMEOUT_MS};
pub use extensions::{
    BackgroundFetch, CommitDetailsTab, Extension, InspectionRequest, InspectorReads, InspectorTheme, WorktreeLocator,
    NOT_CONNECTED_MESSAGE,
};
pub use git_source::GitSource;
pub use ipc::register;
pub use manager::{
    ManagedRepositoryStatus, OverviewReference, OverviewRemote, RepositoryManagerFolder, RepositoryManagerOverview,
    RepositoryManagerRepository, RepositoryManagerScan, RepositoryManagerSnapshot, RepositoryManagerSource, ScanState,
    SourceDirectoryStatus,
};
pub use mutation::{inherit_scopes, operation_cancellation, MutationTrust};
pub use operations::AutomaticFetch;
pub use preferences::{ProductivityPreferences, ProductivityStore};
pub use sessions::{
    RecentRepository, RepositoryLocation, WorkspaceEntry, WorkspaceRecovery, WorkspaceRecoverySetting,
    WorkspaceRecoveryTab, Workspaces,
};
pub use state::{AsOwner, Session};

use crate::clock::Clock;
use crate::dto::OperationStatus;
use crate::error::{Error, ErrorCode, Result};
use crate::git::instance_store::GitInstanceStore;
use crate::git::read_coordinator::ReadCoordinator;
use crate::git::repository_runner::RepositoryGitRunner;
use crate::git::trust_store::RepositoryTrustStore;
use crate::git::{git_capabilities, Environment, GitCapabilities, GitRun, MINIMUM_GIT_VERSION};
use crate::hosting::secrets::KeyProvider;
use crate::http::SharedHttp;
use crate::ipc::channels::{EVENT_REPOSITORY_OPERATION_CHANGED, EVENT_SETTINGS_CHANGED, EVENT_WORKSPACE_CHANGED};
use crate::ipc::{FailureLog, OwnerId};
use crate::operations::registry::Subscription;
use crate::operations::OperationRegistry;
use crate::shell::SharedShell;
use crate::stores::manager::{RepositoryManagerStore, RepositoryManagerStoreOptions};
use crate::stores::named_workspaces::{NamedWorkspaces, SavedWorkspaces};
use crate::stores::recent::{RecentRepositoryStore, RecentRepositoryStoreOptions};
use crate::stores::remote_fetch_preferences::RemoteFetchPreferenceStore;
use crate::stores::support::with_suffix;
use crate::stores::tabs::{RepositoryTabStore, RepositoryTabStoreOptions};
use crate::watch::background_fetch_scheduler::{BackgroundFetchScheduler, BackgroundFetchSchedulerOptions};
use crate::watch::directory_watcher::WatchHub;
use crate::watch::source_scanner::SourceScanOptions;
use extensions::{Extensions, Ports};
use mutation::MutationQueues;
use state::State;

/// The files of one profile. The names are the ones the application has always used, so an
/// existing profile directory is read as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilePaths {
    /// The recently opened repositories. Several other documents are named after this file.
    pub storage: PathBuf,
    /// The repository manager: source directories, folders and aliases.
    pub manager: PathBuf,
    /// The tabs of the default workspace. The tabs of the workspace `id` are in `<workspace>.<id>`.
    pub workspace: PathBuf,
    /// The named workspaces.
    pub named_workspaces: PathBuf,
    pub productivity: PathBuf,
    pub trust: PathBuf,
    /// The automatic-fetch preferences.
    pub background_fetch: PathBuf,
    pub ai: PathBuf,
    pub external_tools: PathBuf,
    pub custom_commands: PathBuf,
    pub git_instance: PathBuf,
    pub hosting_credentials: PathBuf,
    pub hosting_preferences: PathBuf,
    pub window_state: PathBuf,
}

impl ProfilePaths {
    /// The files of the profile directory the application keeps under the user's data directory.
    pub fn from_directory(directory: impl AsRef<Path>) -> Self {
        let directory = directory.as_ref();
        Self::from_documents(
            directory.join("recent-repositories.json"),
            directory.join("repository-manager.json"),
            directory.join("repository-workspace.json"),
        )
    }

    /// The files that belong to one recent-repositories document when nothing else is given: the
    /// manager and the workspace are stored next to it under its own name.
    pub fn from_storage(storage: impl Into<PathBuf>) -> Self {
        let storage = storage.into();
        let (manager, workspace) = (with_suffix(&storage, ".manager"), with_suffix(&storage, ".workspace"));
        Self::from_documents(storage, manager, workspace)
    }

    /// The files that follow from the three documents the user's repositories are saved in.
    pub fn from_documents(storage: PathBuf, manager: PathBuf, workspace: PathBuf) -> Self {
        let directory = storage.parent().map(Path::to_path_buf).unwrap_or_default();
        Self {
            manager,
            named_workspaces: with_suffix(&workspace, ".names"),
            workspace,
            productivity: with_suffix(&storage, ".productivity"),
            trust: with_suffix(&storage, ".trust"),
            background_fetch: with_suffix(&storage, ".background-fetch"),
            ai: with_suffix(&storage, ".ai"),
            external_tools: with_suffix(&storage, ".external-tools"),
            custom_commands: with_suffix(&storage, ".custom-commands"),
            git_instance: directory.join("git-instance.json"),
            hosting_credentials: directory.join("hosting-credentials.json"),
            hosting_preferences: directory.join("hosting-preferences.json"),
            window_state: directory.join("window-state.json"),
            storage,
        }
    }

    /// The directory the user is shown when asked to look at the settings files.
    pub fn directory(&self) -> PathBuf {
        self.storage.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// The documents whose unreadable copies are offered for recovery.
    pub(crate) fn settings_files(&self) -> [&Path; 9] {
        [
            &self.storage,
            &self.manager,
            &self.workspace,
            &self.named_workspaces,
            &self.background_fetch,
            &self.productivity,
            &self.ai,
            &self.git_instance,
            &self.window_state,
        ]
    }
}

/// Everything a backend is built from. Nothing has a default that reaches outside the process:
/// the profile, the shell, the HTTP transport, Git and the key provider are all given.
pub struct BackendOptions {
    pub shell: SharedShell,
    pub http: SharedHttp,
    pub paths: ProfilePaths,
    pub git: GitSource,
    /// Encrypts the secrets the hosting and AI services keep.
    pub key_provider: Arc<dyn KeyProvider>,
    pub clock: Clock,
    /// How many recent repositories are remembered; 20 when `None`.
    pub max_recent_entries: Option<usize>,
    /// How many source directories the manager accepts; 10 when `None`.
    pub max_source_directories: Option<usize>,
    /// How many tabs a window may have open; 20 at most and when `None`.
    pub max_open_tabs: Option<usize>,
    pub source_scan_options: SourceScanOptions,
    /// The pause between two automatic fetches of one repository; 20 minutes when `None`.
    pub background_fetch_interval_ms: Option<u64>,
    /// How many Git reads run at once; the coordinator's default when `None`.
    pub read_concurrency: Option<usize>,
    /// The environment a selected Git executable is examined in, and the one that names the user's
    /// own Git configuration for the global settings; the process's when `None`. The test harness
    /// passes an isolated one, so no test reads or writes the developer's configuration.
    pub git_instance_environment: Option<Environment>,
    /// The credential source the Git runner was built on, when it has one. The hosting slice
    /// connects its accounts to it; a new, unused one when the runner asks nobody.
    pub git_credentials: Arc<AccountCredentials>,
    /// Receives what the user is not told; see [`Backend::log_failure`]. Nothing when `None`.
    pub failure_log: Option<FailureLog>,
}

impl BackendOptions {
    pub fn new(
        shell: SharedShell,
        http: SharedHttp,
        paths: ProfilePaths,
        git: GitSource,
        key_provider: Arc<dyn KeyProvider>,
    ) -> Self {
        Self {
            shell,
            http,
            paths,
            git,
            key_provider,
            clock: crate::clock::system_clock(),
            max_recent_entries: None,
            max_source_directories: None,
            max_open_tabs: None,
            source_scan_options: SourceScanOptions::default(),
            background_fetch_interval_ms: None,
            read_concurrency: None,
            git_instance_environment: None,
            git_credentials: AccountCredentials::new(),
            failure_log: None,
        }
    }
}

/// `status` of `gitInfoSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GitStatus {
    Available,
    Missing,
    Unsupported,
    Error,
}

/// `gitInfoSchema`: the Git the application runs and what it can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    pub status: GitStatus,
    pub version: Option<String>,
    pub executable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<GitCapabilities>,
}

/// The workspaces the shell restores windows for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownWorkspaces {
    pub last_active_id: String,
    pub ids: Vec<String>,
}

/// One running application's backend. Shared in an `Arc`; see the module documentation.
pub struct Backend {
    this: Weak<Backend>,
    /// The runtime the backend was built in. Watchers, timers and background work run on it, also
    /// when the shell calls from a thread that is not part of it.
    runtime: Handle,
    shell: SharedShell,
    http: SharedHttp,
    clock: Clock,
    key_provider: Arc<dyn KeyProvider>,
    paths: ProfilePaths,
    trust: Arc<RepositoryTrustStore>,
    gate: Arc<RepositoryGitRunner>,
    reads: Arc<ReadCoordinator>,
    recent_store: RecentRepositoryStore,
    manager_store: RepositoryManagerStore,
    tab_store: Arc<RepositoryTabStore>,
    named_workspaces: NamedWorkspaces,
    productivity: ProductivityStore,
    fetch_preferences: RemoteFetchPreferenceStore,
    git_instances: GitInstanceStore,
    operations: OperationRegistry,
    background_fetch: BackgroundFetchScheduler,
    watch_hub: WatchHub,
    source_scan_options: SourceScanOptions,
    max_open_tabs: usize,
    state: Mutex<State>,
    mutations: Arc<MutationQueues>,
    extensions: Extensions,
    ports: Ports,
    git_credentials: Arc<AccountCredentials>,
    failure_log: Option<FailureLog>,
    /// `BackendOptions::git_instance_environment`, kept for [`Backend::user_environment`].
    user_environment: Option<Environment>,
    git_info: OnceCell<GitInfo>,
    automatic_fetch_enabled: AtomicBool,
    invalidation_revision: AtomicU64,
    disposed: AtomicBool,
    /// How many disposed watchers still hold native watches.
    watcher_shutdowns: watch::Sender<usize>,
    operation_subscription: Mutex<Option<Subscription>>,
    /// The queue of workspace edits.
    workspace_edits: tokio::sync::Mutex<()>,
}

impl Backend {
    /// Builds the backend. Must be called inside a Tokio runtime; that runtime runs the backend's
    /// watchers, timers and background work from then on.
    ///
    /// Nothing is read and no process is started here: stores load at their first use and Git is
    /// first run by the first request that needs it.
    pub fn new(options: BackendOptions) -> Arc<Self> {
        let BackendOptions {
            shell,
            http,
            paths,
            git,
            key_provider,
            clock,
            max_recent_entries,
            max_source_directories,
            max_open_tabs,
            source_scan_options,
            background_fetch_interval_ms,
            read_concurrency,
            git_instance_environment,
            git_credentials,
            failure_log,
        } = options;
        let max_open_tabs = max_open_tabs.unwrap_or(20).clamp(1, 20);
        let trust = Arc::new(RepositoryTrustStore::new(&paths.trust));
        let git = git.into_runner(paths.git_instance.clone());
        let gate = Arc::new(RepositoryGitRunner::new(git, Arc::clone(&trust)));
        let gated: Arc<dyn GitRun> = gate.clone();
        let reads = Arc::new(match read_concurrency {
            Some(concurrency) => ReadCoordinator::with_concurrency(gated, concurrency),
            None => ReadCoordinator::new(gated),
        });
        let mut git_instances = GitInstanceStore::new(&paths.git_instance);
        let user_environment = git_instance_environment.clone();
        if let Some(environment) = git_instance_environment {
            git_instances = git_instances.with_environment(environment);
        }
        let operations = OperationRegistry::with_failure_log(Arc::clone(&clock), failure_log.clone());

        Arc::new_cyclic(|this: &Weak<Backend>| {
            let starter = this.clone();
            let canceller = this.clone();
            let background_fetch = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
                interval_ms: background_fetch_interval_ms,
                start: Arc::new(move |target| {
                    let backend = starter.clone();
                    Box::pin(async move {
                        let backend = backend
                            .upgrade()
                            .ok_or_else(|| Error::unavailable(NOT_CONNECTED_MESSAGE))?;
                        let port = backend.ports.background_fetch()?;
                        port.start(&backend, target).await
                    })
                }),
                cancel: Some(Arc::new(move |target, operation_id| {
                    if let Some(backend) = canceller.upgrade() {
                        backend.operations.cancel(target.owner_id, operation_id);
                    }
                })),
            });
            let listener = this.clone();
            let subscription = operations.subscribe(Arc::new(move |owner_id, operation| {
                let Some(backend) = listener.upgrade() else {
                    return;
                };
                backend.background_fetch.operation_changed(owner_id, operation);
                if let Ok(payload) = serde_json::to_value(operation) {
                    backend
                        .shell
                        .emit(owner_id, EVENT_REPOSITORY_OPERATION_CHANGED, payload);
                }
            }));
            Backend {
                this: this.clone(),
                runtime: Handle::current(),
                shell,
                http,
                clock,
                key_provider,
                trust,
                gate,
                reads,
                recent_store: RecentRepositoryStore::new(RecentRepositoryStoreOptions {
                    file_path: paths.storage.clone(),
                    max_entries: Some(max_recent_entries.unwrap_or(20)),
                }),
                manager_store: RepositoryManagerStore::new(RepositoryManagerStoreOptions {
                    file_path: paths.manager.clone(),
                    max_source_directories: Some(max_source_directories.unwrap_or(10)),
                }),
                tab_store: Arc::new(RepositoryTabStore::new(RepositoryTabStoreOptions {
                    file_path: paths.workspace.clone(),
                    max_tabs: Some(max_open_tabs),
                })),
                named_workspaces: NamedWorkspaces::new(&paths.named_workspaces),
                productivity: ProductivityStore::new(&paths.productivity),
                fetch_preferences: RemoteFetchPreferenceStore::new(&paths.background_fetch),
                git_instances,
                operations,
                background_fetch,
                watch_hub: WatchHub::new(),
                source_scan_options,
                max_open_tabs,
                state: Mutex::new(State::default()),
                mutations: Arc::new(MutationQueues::new()),
                extensions: Extensions::default(),
                ports: Ports::default(),
                git_credentials,
                failure_log,
                user_environment,
                git_info: OnceCell::new(),
                automatic_fetch_enabled: AtomicBool::new(true),
                invalidation_revision: AtomicU64::new(0),
                disposed: AtomicBool::new(false),
                watcher_shutdowns: watch::Sender::new(0),
                operation_subscription: Mutex::new(Some(subscription)),
                workspace_edits: tokio::sync::Mutex::new(()),
                paths,
            }
        })
    }

    /// The session tables. Never held across an `.await`; see the module documentation.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ----- What the backend is made of -----

    pub fn shell(&self) -> &SharedShell {
        &self.shell
    }

    pub fn http(&self) -> &SharedHttp {
        &self.http
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn key_provider(&self) -> &Arc<dyn KeyProvider> {
        &self.key_provider
    }

    pub fn paths(&self) -> &ProfilePaths {
        &self.paths
    }

    /// The runner for repository work: gated by trust, with identical concurrent reads shared and
    /// the number of Git processes bounded. This is the runner to pass to the ported services.
    pub fn runner(&self) -> Arc<dyn GitRun> {
        self.reads.clone()
    }

    /// The trust gate without read coordination: every call starts its own process, and nothing
    /// it returns is shared with another caller.
    pub fn uncoordinated_runner(&self) -> Arc<dyn GitRun> {
        self.gate.clone()
    }

    /// Drops the reads that are being shared, so the next identical read asks Git again. Called
    /// by the backend around every mutation and on every change a watcher reports.
    pub fn invalidate_reads(&self) {
        self.reads.invalidate();
    }

    /// Runs `work` with the trust gate open for the repository whose common directory is
    /// `common_dir`, after checking that it is trusted (`REPOSITORY_UNTRUSTED` otherwise). Inside,
    /// Git commands of the current task are unrestricted.
    pub async fn authorized<T, Work, Fut>(&self, common_dir: impl AsRef<Path>, work: Work) -> Result<T>
    where
        Work: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.gate.authorized(common_dir, work).await
    }

    /// Runs `work` with the trust gate open and no trust check: for what the application does on
    /// its own behalf, such as creating a repository at a new destination.
    pub async fn application_action<T, Work, Fut>(&self, work: Work) -> T
    where
        Work: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        self.gate.application_action(work).await
    }

    /// Runs `work` when every earlier mutation of the repository has ended, and drops shared
    /// reads before and after it. `key` is the repository's common Git directory
    /// ([`Session::mutation_key`]); repositories nested in one another share the queue.
    ///
    /// Inside [`Backend::start_operation`] a queued mutation fails with a cancelled Git error as
    /// soon as the operation is cancelled.
    pub async fn with_repository_mutation<T, Work, Fut>(&self, key: &str, trust: MutationTrust, work: Work) -> Result<T>
    where
        Work: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.mutations.run(&self.gate, &self.reads, key, trust, work).await
    }

    pub fn trust(&self) -> &Arc<RepositoryTrustStore> {
        &self.trust
    }

    /// Notes a failure the user is not told of, in the log of the application. `what` names the step
    /// and nothing of the repository: paths, names and what Git said belong to `error`, which a
    /// release build leaves out.
    pub fn log_failure(&self, what: &str, error: &Error) {
        if let Some(log) = &self.failure_log {
            log(what, error);
        }
    }

    pub fn operations(&self) -> &OperationRegistry {
        &self.operations
    }

    pub fn fetch_preferences(&self) -> &RemoteFetchPreferenceStore {
        &self.fetch_preferences
    }

    pub fn productivity_preferences(&self) -> &ProductivityStore {
        &self.productivity
    }

    pub fn named_workspaces(&self) -> &NamedWorkspaces {
        &self.named_workspaces
    }

    pub fn git_instances(&self) -> &GitInstanceStore {
        &self.git_instances
    }

    /// How many tabs a window may have open.
    pub fn max_open_tabs(&self) -> usize {
        self.max_open_tabs
    }

    // ----- Git itself -----

    /// The Git the application runs. Asked once; the answer stands until the application ends.
    pub async fn git_info(&self) -> GitInfo {
        self.git_info
            .get_or_init(|| async {
                match self.reads.version().await {
                    Ok(version) => {
                        let capabilities = git_capabilities(&version.version);
                        GitInfo {
                            status: if capabilities.supported {
                                GitStatus::Available
                            } else {
                                GitStatus::Unsupported
                            },
                            version: Some(version.version),
                            executable: Some(version.executable),
                            minimum_version: Some(MINIMUM_GIT_VERSION.to_owned()),
                            capabilities: Some(capabilities),
                        }
                    }
                    Err(error) => GitInfo {
                        status: if error.is_git_executable() {
                            GitStatus::Missing
                        } else {
                            GitStatus::Error
                        },
                        version: None,
                        executable: None,
                        minimum_version: None,
                        capabilities: None,
                    },
                }
            })
            .await
            .clone()
    }

    /// Fails with `GIT_UNAVAILABLE` unless a supported Git is installed.
    pub async fn require_git(&self) -> Result<()> {
        match self.git_info().await.status {
            GitStatus::Available => Ok(()),
            GitStatus::Unsupported => Err(Error::expected(
                ErrorCode::GitUnavailable,
                format!(
                    "Git {MINIMUM_GIT_VERSION} or newer is required. Select a supported Git instance in Preferences."
                ),
            )),
            GitStatus::Missing | GitStatus::Error => Err(Error::expected(
                ErrorCode::GitUnavailable,
                "Git is not available on this computer.",
            )),
        }
    }

    // ----- Events -----

    /// Delivers one contract event to one window.
    pub fn emit(&self, owner: impl AsOwner, channel: &'static str, payload: Value) {
        self.shell.emit(owner.owner_id(), channel, payload);
    }

    /// Delivers one contract event to every main window.
    pub fn emit_to_main_windows(&self, channel: &'static str, payload: &Value) {
        crate::shell::emit_to_main_windows(self.shell.as_ref(), channel, payload);
    }

    /// Delivers one contract event to every window, inspector windows included.
    pub fn emit_to_all_windows(&self, channel: &'static str, payload: &Value) {
        let mut owners = self.shell.main_windows();
        let mut seen: HashSet<OwnerId> = owners.iter().copied().collect();
        let mut inspectors: Vec<OwnerId> = self.state().inspectors.iter().copied().collect();
        inspectors.sort_unstable();
        owners.extend(inspectors.into_iter().filter(|owner_id| seen.insert(*owner_id)));
        for owner_id in owners {
            self.shell.emit(owner_id, channel, payload.clone());
        }
    }

    /// Tells every window that application settings were saved. Every handler that saves
    /// preferences, tools, commands, AI or Git settings ends with this.
    pub fn settings_changed(&self) {
        self.emit_to_all_windows(EVENT_SETTINGS_CHANGED, &Value::Null);
    }

    /// Tells every main window that the named workspaces changed.
    pub fn workspaces_changed(&self) {
        self.emit_to_main_windows(EVENT_WORKSPACE_CHANGED, &Value::Null);
    }

    // ----- Slice state and ports -----

    /// The slice state of type `T` of this backend, created at its first use.
    pub fn extension<T: Extension>(self: &Arc<Self>) -> Arc<T> {
        let (extension, created) = self.extensions.get_or_create(|| T::create(self));
        if created && self.disposed.load(Ordering::SeqCst) {
            extension.shutdown();
        }
        extension
    }

    /// Provides the reads behind the inspector windows. For the history slice.
    ///
    /// # Panics
    ///
    /// When the port was already provided: two slices answering the same question is a
    /// programming error that must fail at startup.
    pub fn provide_inspector_reads(&self, reads: Arc<dyn InspectorReads>) {
        self.ports.provide_inspector_reads(reads);
    }

    /// Provides the path of a linked worktree of an open repository. For the worktree slice.
    ///
    /// # Panics
    ///
    /// When the port was already provided.
    pub fn provide_worktree_locator(&self, locator: Arc<dyn WorktreeLocator>) {
        self.ports.provide_worktree_locator(locator);
    }

    /// Provides the fetch the scheduler starts for a remote. For the network slice.
    ///
    /// # Panics
    ///
    /// When the port was already provided.
    pub fn provide_background_fetch(&self, fetch: Arc<dyn BackgroundFetch>) {
        self.ports.provide_background_fetch(fetch);
    }

    /// The credential source of the Git runner. The hosting slice connects its accounts here, so
    /// Git's credential requests reach them.
    pub fn git_credentials(&self) -> &Arc<AccountCredentials> {
        &self.git_credentials
    }

    /// The environment that names the user's own Git configuration (`GIT_CONFIG_GLOBAL`, `HOME`,
    /// `XDG_CONFIG_HOME`): the one the backend was built with, else the process's. The global
    /// settings read and write through it and through nothing else.
    pub fn user_environment(&self) -> Environment {
        self.user_environment.clone().unwrap_or_else(Environment::from_process)
    }

    // ----- What the shell tells the backend -----

    /// A main window was created for the workspace. A window keeps its workspace for its whole
    /// life; a second binding is refused and changes nothing.
    ///
    /// Like every notification of the shell, this may be called from any thread; the slices' hooks
    /// run inside the backend's runtime and may start tasks.
    pub fn main_window_opened(&self, owner_id: OwnerId, workspace_id: &str) -> Result<()> {
        let _runtime = self.runtime.enter();
        let bound = self.bind_workspace(owner_id, workspace_id);
        self.extensions.each(|extension| extension.main_window_opened(owner_id));
        bound
    }

    /// The window's document started loading: at first load and on every reload.
    pub fn document_loading(&self, owner_id: OwnerId) {
        let _runtime = self.runtime.enter();
        self.extensions.each(|extension| extension.document_loading(owner_id));
    }

    /// The workspaces saved in the profile.
    pub async fn known_workspaces(&self) -> Result<KnownWorkspaces> {
        let SavedWorkspaces {
            last_active_id,
            entries,
            ..
        } = self.named_workspaces.read().await?;
        Ok(KnownWorkspaces {
            last_active_id,
            ids: entries.into_iter().map(|entry| entry.id).collect(),
        })
    }

    /// Records the workspace as the one to restore first.
    pub async fn activate_workspace(&self, id: &str) -> Result<()> {
        self.named_workspaces.activate(id).await
    }

    /// Whether the window has work that closing it would cancel.
    pub fn has_running_operation(&self, owner_id: OwnerId) -> bool {
        self.operations
            .list(owner_id)
            .iter()
            .any(|operation| operation.status == OperationStatus::Running)
    }

    /// Makes the read an inspector window will make first and returns the context the window
    /// starts from. `source` is the window that asks for the inspector.
    pub async fn inspector_context(
        self: &Arc<Self>,
        source: impl AsOwner,
        request: &InspectionRequest,
    ) -> Result<Value> {
        let reads = self.ports.inspector_reads()?;
        reads.context(self, source.owner_id(), request).await
    }

    /// The window is gone: everything it owned is cancelled, released and forgotten. Does not
    /// block and may be called from any thread.
    pub fn dispose_window(&self, owner_id: OwnerId) {
        let _runtime = self.runtime.enter();
        let (watchers, scan) = {
            let mut state = self.state();
            // A request of the window that is still on its way must not restore the saved tabs
            // into a window that no longer exists.
            if state.workspace_of(owner_id).is_some() || state.inspectors.remove(&owner_id) {
                state.closed_workspace_owners.insert(owner_id);
            }
            state.workspace_owners.retain(|(owner, _)| *owner != owner_id);
            let scan = state.manager_scans.remove(&owner_id);
            state.manager_owners.retain(|owner| *owner != owner_id);
            state.manager_rescan_pending.remove(&owner_id);
            let watched: Vec<String> = state.watches.keys().cloned().collect();
            let mut watchers: Vec<_> = watched
                .iter()
                .filter_map(|id| self.release_watch(&mut state, owner_id, id))
                .collect();
            if state.manager_owners.is_empty() {
                watchers.extend(state.source_watches.drain().map(|(_, watcher)| watcher));
            }
            *state.owner_generations.entry(owner_id).or_insert(0) += 1;
            state.restores.remove(&owner_id);
            state.sessions.remove(&owner_id);
            state.manager_repository_paths.remove(&owner_id);
            (watchers, scan)
        };
        if let Some(scan) = scan {
            scan.cancel.cancel();
        }
        self.extensions.each(|extension| extension.window_disposed(owner_id));
        for watcher in watchers {
            self.dispose_watcher(watcher);
        }
        self.background_fetch.remove_owner(owner_id);
        self.operations.dispose_owner(owner_id);
    }

    /// Shuts the backend down: everything running is cancelled and nothing new is accepted. Does
    /// not block, may be called from any thread, and does nothing the second time. Await
    /// [`Backend::settled`] afterwards to know that processes and watches are gone.
    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _runtime = self.runtime.enter();
        self.extensions.each(|extension| extension.shutdown());
        let (watchers, scans) = {
            let mut state = self.state();
            state.disposed = true;
            let mut watchers: Vec<_> = state.watches.drain().map(|(_, entry)| entry.watcher).collect();
            watchers.extend(state.source_watches.drain().map(|(_, watcher)| watcher));
            let scans: Vec<_> = state.manager_scans.drain().map(|(_, job)| job.cancel).collect();
            state.manager_owners.clear();
            state.manager_rescan_pending.clear();
            state.owner_generations.clear();
            state.restores.clear();
            state.sessions.clear();
            state.session_generations.clear();
            state.manager_repository_paths.clear();
            state.topology_keys.clear();
            (watchers, scans)
        };
        for watcher in watchers {
            self.dispose_watcher(watcher);
        }
        for scan in scans {
            scan.cancel();
        }
        self.reads.dispose();
        self.mutations.clear();
        self.background_fetch.dispose();
        let subscription = self
            .operation_subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(subscription) = subscription {
            subscription.release();
        }
        self.operations.dispose();
        self.ports.clear();
        self.git_credentials.disconnect();
    }

    /// Completes when the operations have ended, the Git processes have exited, the slices' own
    /// work has ended and every disposed watcher has let go of the directories it watched.
    pub async fn settled(&self) {
        tokio::join!(
            self.operations.settled(),
            self.reads.settled(),
            self.extensions.settled()
        );
        let mut shutdowns = self.watcher_shutdowns.subscribe();
        let _ = shutdowns.wait_for(|pending| *pending == 0).await;
    }

    /// Shuts down and waits until nothing of the backend is running and the saved workspaces are
    /// on disk. For the shell's exit path.
    pub async fn drain(&self) {
        self.dispose();
        self.settled().await;
        // Waits for a save of the named workspaces that is still being written.
        let _ = self.named_workspaces.read().await;
    }
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Backend")
            .field("profile", &self.paths.directory())
            .finish_non_exhaustive()
    }
}
