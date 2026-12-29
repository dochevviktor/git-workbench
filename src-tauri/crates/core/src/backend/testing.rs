//! A whole backend for tests: a temporary profile, a recording shell, a scripted HTTP transport,
//! an in-memory key provider, the isolated Git of the fixtures, and a router with every handler
//! of the build registered.
//!
//! ```ignore
//! let app = TestBackend::new();
//! let repository = TempRepo::with_commit().await;
//! let summary = app.open_trusted(1, &repository).await;
//! let page: Value = app.call(1, channels::REPOSITORY_GET_HISTORY, json!({ "id": summary.id })).await?;
//! ```
//!
//! Requests go through the router as a window would send them, so the input validation, the
//! inspector restrictions and the contract samples are all exercised.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::{Backend, BackendOptions, GitSource, ProfilePaths};
use crate::clock::Clock;
use crate::dto::{OperationStatus, RepositoryOperation, RepositorySummary};
use crate::error::BackendError;
use crate::git::GitRun;
use crate::hosting::secrets::{KeyProvider, MemoryKeyProvider};
use crate::ipc::channels;
use crate::ipc::{Caller, Envelope, OwnerId, Router};
use crate::shell::SharedShell;
use crate::testing::{contract, isolated_environment, temporary_directory, test_runner, FakeHttp, FakeShell, TempRepo};
use crate::watch::source_scanner::SourceScanOptions;

/// How long [`TestBackend::finished`] and [`TestBackend::eventually`] wait before they fail the
/// test.
const PATIENCE: Duration = Duration::from_secs(30);

/// Where a test backend keeps its profile.
enum Profile {
    Temporary(TempDir),
    Existing(PathBuf),
}

impl Profile {
    fn path(&self) -> &Path {
        match self {
            Profile::Temporary(directory) => directory.path(),
            Profile::Existing(path) => path,
        }
    }
}

/// The options of a [`TestBackend`]. Everything has a default that stays inside the test.
pub struct TestBackendBuilder {
    profile: Option<PathBuf>,
    runner: Option<Arc<dyn GitRun>>,
    key_provider: Option<Arc<dyn KeyProvider>>,
    clock: Option<Clock>,
    max_open_tabs: Option<usize>,
    max_recent_entries: Option<usize>,
    max_source_directories: Option<usize>,
    source_scan_options: Option<SourceScanOptions>,
    background_fetch_interval_ms: Option<u64>,
    main_windows: Vec<OwnerId>,
    shell: Option<Box<dyn FnOnce(Arc<FakeShell>) -> SharedShell>>,
    session_core_only: bool,
}

impl TestBackendBuilder {
    /// Leaves the feature slices out: only the session core's channels are registered, no slice
    /// state exists and no slice provides a port. For the tests of the seam itself, which stand
    /// in for the slices.
    pub fn session_core_only(mut self) -> Self {
        self.session_core_only = true;
        self
    }

    /// Puts another shell in front of the recording one: for a test that needs the shell to
    /// refuse something. `wrap` receives the recording shell to delegate to.
    pub fn shell_with(mut self, wrap: impl FnOnce(Arc<FakeShell>) -> SharedShell + 'static) -> Self {
        self.shell = Some(Box::new(wrap));
        self
    }

    /// Uses an existing profile directory instead of a new temporary one: for a test that
    /// prepares settings files, or that starts the application a second time.
    pub fn profile(mut self, directory: impl Into<PathBuf>) -> Self {
        self.profile = Some(directory.into());
        self
    }

    /// Replaces Git: a runner that records, delays or stands in for the installed Git.
    pub fn runner(mut self, runner: Arc<dyn GitRun>) -> Self {
        self.runner = Some(runner);
        self
    }

    pub fn key_provider(mut self, key_provider: Arc<dyn KeyProvider>) -> Self {
        self.key_provider = Some(key_provider);
        self
    }

    pub fn clock(mut self, clock: Clock) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn max_open_tabs(mut self, tabs: usize) -> Self {
        self.max_open_tabs = Some(tabs);
        self
    }

    pub fn max_recent_entries(mut self, entries: usize) -> Self {
        self.max_recent_entries = Some(entries);
        self
    }

    pub fn max_source_directories(mut self, directories: usize) -> Self {
        self.max_source_directories = Some(directories);
        self
    }

    pub fn source_scan_options(mut self, options: SourceScanOptions) -> Self {
        self.source_scan_options = Some(options);
        self
    }

    pub fn background_fetch_interval_ms(mut self, interval_ms: u64) -> Self {
        self.background_fetch_interval_ms = Some(interval_ms);
        self
    }

    /// The main windows the shell reports. Window `1` when this is not called.
    pub fn main_windows(mut self, owners: &[OwnerId]) -> Self {
        self.main_windows = owners.to_vec();
        self
    }

    /// Builds the backend and its router. Must be called inside a Tokio runtime.
    pub fn build(self) -> TestBackend {
        let profile = match self.profile {
            Some(path) => Profile::Existing(path),
            None => Profile::Temporary(temporary_directory("git-workbench-profile-")),
        };
        let shell = Arc::new(FakeShell::with_main_windows(&self.main_windows));
        let http = Arc::new(FakeHttp::new());
        let runner: Arc<dyn GitRun> = match self.runner {
            Some(runner) => runner,
            None => test_runner(),
        };
        let key_provider: Arc<dyn KeyProvider> = match self.key_provider {
            Some(key_provider) => key_provider,
            None => Arc::new(MemoryKeyProvider::new()),
        };
        let backend_shell: SharedShell = match self.shell {
            Some(wrap) => wrap(Arc::clone(&shell)),
            None => shell.clone(),
        };
        let mut options = BackendOptions::new(
            backend_shell,
            http.clone(),
            ProfilePaths::from_directory(profile.path()),
            GitSource::Runner(runner),
            key_provider,
        );
        if let Some(clock) = self.clock {
            options.clock = clock;
        }
        options.max_open_tabs = self.max_open_tabs;
        options.max_recent_entries = self.max_recent_entries;
        options.max_source_directories = self.max_source_directories;
        if let Some(source_scan_options) = self.source_scan_options {
            options.source_scan_options = source_scan_options;
        }
        options.background_fetch_interval_ms = self.background_fetch_interval_ms;
        options.git_instance_environment = Some(isolated_environment());
        let logged = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&logged);
        options.failure_log = Some(Arc::new(move |what, error| {
            log.lock().unwrap().push(format!("{what}: {error}"));
        }));
        let backend = Backend::new(options);
        let mut router = Router::new().with_contract_samples();
        if self.session_core_only {
            super::ipc::register_session_core(&mut router, &backend);
        } else {
            super::register(&mut router, &backend);
        }
        TestBackend {
            backend,
            router,
            shell,
            http,
            logged,
            profile,
            session_core_only: self.session_core_only,
        }
    }
}

/// A backend with everything around it replaced by test doubles. Dropping it shuts the backend
/// down; [`TestBackend::shutdown`] also waits until nothing of it is running.
pub struct TestBackend {
    pub backend: Arc<Backend>,
    pub router: Router,
    pub shell: Arc<FakeShell>,
    pub http: Arc<FakeHttp>,
    /// What the backend wrote to the log, a line each.
    pub logged: Arc<Mutex<Vec<String>>>,
    profile: Profile,
    session_core_only: bool,
}

impl TestBackend {
    /// A backend on a new temporary profile with main window `1`. Must be called inside a Tokio
    /// runtime.
    pub fn new() -> Self {
        Self::builder().build()
    }

    pub fn builder() -> TestBackendBuilder {
        TestBackendBuilder {
            profile: None,
            runner: None,
            key_provider: None,
            clock: None,
            max_open_tabs: None,
            max_recent_entries: None,
            max_source_directories: None,
            source_scan_options: None,
            background_fetch_interval_ms: None,
            main_windows: vec![1],
            shell: None,
            session_core_only: false,
        }
    }

    /// The profile directory.
    pub fn profile(&self) -> &Path {
        self.profile.path()
    }

    /// The files of the profile.
    pub fn paths(&self) -> ProfilePaths {
        ProfilePaths::from_directory(self.profile.path())
    }

    /// Sends a request as main window `owner_id` and returns the envelope a window would get.
    pub async fn dispatch(&self, owner_id: OwnerId, channel: &str, payload: Value) -> Envelope {
        self.call_as(Caller::main(owner_id), channel, payload).await
    }

    /// Sends a request as `caller`, which may be an inspector window.
    pub async fn call_as(&self, caller: Caller, channel: &str, payload: Value) -> Envelope {
        self.router.dispatch(caller, channel, payload).await
    }

    /// Sends a request as main window `owner_id` and returns its typed result, or the failure the
    /// window would be shown. Pass `Value::Null` for a channel without input.
    ///
    /// # Panics
    ///
    /// When the answer does not have the shape of `T`: that is a defect of the handler or of the
    /// test, not an outcome to assert on.
    pub async fn call<T: DeserializeOwned>(
        &self,
        owner_id: OwnerId,
        channel: &str,
        payload: Value,
    ) -> std::result::Result<T, BackendError> {
        match self.dispatch(owner_id, channel, payload).await {
            Envelope::Success { value, .. } => Ok(serde_json::from_value(value.clone())
                .unwrap_or_else(|error| panic!("{channel} answered {value}, which is not the expected type: {error}"))),
            Envelope::Failure { error, .. } => Err(error),
        }
    }

    /// Opens the repository in main window `owner_id` through `repository:open`.
    ///
    /// # Panics
    ///
    /// When the repository cannot be opened.
    pub async fn open(&self, owner_id: OwnerId, repository: &TempRepo) -> RepositorySummary {
        self.open_path(owner_id, &repository.path).await
    }

    /// Opens the directory in main window `owner_id` through `repository:open`.
    pub async fn open_path(&self, owner_id: OwnerId, path: &Path) -> RepositorySummary {
        let payload = json!({ "path": path.to_string_lossy() });
        match self.call(owner_id, channels::REPOSITORY_OPEN, payload).await {
            Ok(summary) => summary,
            Err(error) => panic!("{} could not be opened: {error:?}", path.display()),
        }
    }

    /// Opens the repository and trusts it, as a user does who wants to work in it.
    pub async fn open_trusted(&self, owner_id: OwnerId, repository: &TempRepo) -> RepositorySummary {
        let summary = self.open(owner_id, repository).await;
        self.trust(owner_id, &summary.id).await;
        RepositorySummary {
            trusted: Some(true),
            ..summary
        }
    }

    /// Trusts an open repository through `repository:set-trust`.
    pub async fn trust(&self, owner_id: OwnerId, repository_id: &str) {
        let payload = json!({ "id": repository_id, "trusted": true });
        if let Err(error) = self
            .call::<Value>(owner_id, channels::REPOSITORY_SET_TRUST, payload)
            .await
        {
            panic!("the repository could not be trusted: {error:?}");
        }
    }

    /// Waits until the operation has ended and returns its final record.
    ///
    /// # Panics
    ///
    /// When the window has no such operation, or it does not end in time.
    pub async fn finished(&self, owner_id: OwnerId, operation_id: &str) -> RepositoryOperation {
        let find = || {
            self.backend
                .list_operations(owner_id)
                .into_iter()
                .find(|operation| operation.id == operation_id)
        };
        let ended = self
            .eventually(|| find().filter(|operation| operation.status != OperationStatus::Running))
            .await;
        ended.unwrap_or_else(|| panic!("operation {operation_id} did not end: {:?}", find()))
    }

    /// Polls `probe` until it returns a value, for state that changes on another task. `None`
    /// when it never did.
    pub async fn eventually<T>(&self, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            if let Some(value) = probe() {
                return Some(value);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The payloads of the events of one channel that were delivered to the window, oldest first.
    pub fn events(&self, owner_id: OwnerId, channel: &str) -> Vec<Value> {
        let events = self.shell.events_for(owner_id, channel);
        // Recorded here as well as at the end: a test may clear the shell's record in between.
        for payload in &events {
            contract::event_sample(channel, payload);
        }
        events
    }

    /// Shuts the backend down and waits until its operations, Git processes and watchers are
    /// gone. Returns the profile directory, which stays until the returned guard is dropped.
    pub async fn shutdown(self) -> ProfileGuard {
        self.backend.dispose();
        self.backend.settled().await;
        ProfileGuard {
            profile: self.take_profile(),
        }
    }

    /// Shuts this backend down and starts a new one on the same profile, as a restart of the
    /// application does. The window list of the shell starts over.
    pub async fn restart(self) -> Self {
        let main_windows = crate::shell::Shell::main_windows(self.shell.as_ref());
        let session_core_only = self.session_core_only;
        let guard = self.shutdown().await;
        let path = guard.path().to_path_buf();
        let mut builder = Self::builder().profile(path).main_windows(&main_windows);
        if session_core_only {
            builder = builder.session_core_only();
        }
        let mut restarted = builder.build();
        restarted.profile = guard.profile;
        restarted
    }

    fn take_profile(mut self) -> Profile {
        std::mem::replace(&mut self.profile, Profile::Existing(PathBuf::new()))
    }
}

impl Default for TestBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestBackend {
    fn drop(&mut self) {
        // Every event the backend emitted is an instance of its contract schema.
        for (_, channel, payload) in self.shell.events() {
            contract::event_sample(channel, &payload);
        }
        self.backend.dispose();
    }
}

/// Keeps a profile directory after its backend was shut down.
pub struct ProfileGuard {
    profile: Profile,
}

impl ProfileGuard {
    pub fn path(&self) -> &Path {
        self.profile.path()
    }
}
