//! The application's lifetime: which windows exist, what a launch or a second launch opens, how a
//! window changes workspace, and how the process ends.
//!
//! This is the part of the Electron main process that was neither a window nor a request
//! handler. Everything it needs from the services goes through [`ShellBackend`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use git_workbench_core::ipc::{channels, Caller, OwnerId};
use git_workbench_core::shell::Shell;
use git_workbench_core::{Error, ErrorCode, Result};
use tauri::{AppHandle, Manager, Url, WebviewWindow};
use tokio::sync::oneshot;

use crate::arguments::{repository_paths, MAX_LAUNCH_PATHS};
use crate::backend::{InspectorRequest, ShellBackend, DEFAULT_WORKSPACE_ID};
use crate::channels::{app_info, AppInfo};
use crate::platform;
use crate::profile::Platform;
use crate::profile::Profile;
use crate::registry::{LoadAction, LoadState, WindowEntry, WindowRegistry, WindowRole};
use crate::shell::{DesktopShell, Message, MessageButtons};
use crate::windows::WindowTracker;
use crate::zoom::{ZoomCommand, ZoomLevels};

/// How long a request's answer gets to reach its window before that window is closed or
/// reloaded on the request's behalf.
const RESPONSE_GRACE: Duration = Duration::from_millis(30);

/// The longest the process waits for the backend when it is ended without having been asked to
/// quit first.
const FORCED_EXIT_LIMIT: Duration = Duration::from_secs(5);

/// Writes a failure the user is not shown to standard error, as the Electron shell did.
pub fn log_failure(what: &str, error: &dyn std::fmt::Display) {
    eprintln!("{what}: {error}");
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitState {
    Running,
    /// Quitting was asked for and the backend is finishing its work.
    Draining,
    /// Nothing is running any more: the process may exit.
    Drained,
}

/// What a `workspace:open` request leads to once its checks have passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSwitch {
    /// Nothing to do: the requesting window is gone, or it already shows the workspace.
    Stay,
    /// Show the workspace, in the window that has it open or else in a new one.
    Show { existing: Option<OwnerId> },
}

/// The checks of a workspace switch, in the order the Electron shell made them. On success the
/// workspace has been recorded as the one shown last.
pub async fn plan_workspace_switch(
    backend: &dyn ShellBackend,
    registry: &WindowRegistry,
    owner_id: OwnerId,
    workspace_id: &str,
    new_window: bool,
) -> Result<WorkspaceSwitch> {
    if !registry.contains(owner_id) {
        return Ok(WorkspaceSwitch::Stay);
    }
    let saved = backend.known_workspaces().await?;
    if !saved.ids.iter().any(|id| id == workspace_id) {
        return Err(Error::invalid_request("That workspace no longer exists."));
    }
    let active = registry.workspace_of(owner_id);
    if active.as_deref().unwrap_or(DEFAULT_WORKSPACE_ID) == workspace_id {
        return Ok(WorkspaceSwitch::Stay);
    }
    if !new_window && backend.has_running_operation(owner_id)? {
        return Err(Error::operation_failed(
            "Wait for running operations, or open the workspace in a new window.",
        ));
    }
    backend.activate_workspace(workspace_id).await?;
    Ok(WorkspaceSwitch::Show {
        existing: registry.workspace_owner(workspace_id),
    })
}

/// The workspace the first window of a launch shows.
///
/// A backend that is not connected yet answers `UNAVAILABLE`; the window then shows the default
/// workspace, so the application still starts. Any other failure stops the launch, as before.
pub async fn startup_workspace(backend: &dyn ShellBackend) -> Result<String> {
    match backend.known_workspaces().await {
        Ok(saved) => Ok(saved.last_active_id),
        Err(error)
            if error
                .as_expected()
                .is_some_and(|expected| expected.code == ErrorCode::Unavailable) =>
        {
            Ok(DEFAULT_WORKSPACE_ID.to_owned())
        }
        Err(error) => Err(error),
    }
}

/// The limit message of an inspector request: the Electron shell worded it per kind.
pub fn inspector_limit_message(request: &InspectorRequest) -> &'static str {
    match request {
        InspectorRequest::CommitDetails(_) => "Close a commit details window before opening another one.",
        InspectorRequest::FileHistory(_) | InspectorRequest::Blame(_) => {
            "Close an inspection window before opening another one."
        }
    }
}

/// What a [`ShellApp`] is made of.
pub struct ShellParts {
    pub app: AppHandle,
    pub profile: Profile,
    pub application_url: Url,
    /// `--enable-logging`: the documents' console goes to standard output.
    pub log_console: bool,
    pub backend: Arc<dyn ShellBackend>,
    pub registry: Arc<WindowRegistry>,
    pub desktop: Arc<DesktopShell>,
    /// The repositories this launch named.
    pub launch_paths: Vec<PathBuf>,
}

pub struct ShellApp {
    pub(crate) app: AppHandle,
    pub(crate) profile: Profile,
    pub(crate) application_url: Url,
    /// A development build: it loads the development server and may reload and inspect itself.
    pub(crate) development: bool,
    pub(crate) log_console: bool,
    /// What `app:get-info` answers. It cannot change while the application runs.
    pub(crate) info: AppInfo,
    pub(crate) backend: Arc<dyn ShellBackend>,
    pub(crate) registry: Arc<WindowRegistry>,
    pub(crate) desktop: Arc<DesktopShell>,
    pub(crate) zoom: ZoomLevels,
    pub(crate) trackers: Mutex<HashMap<OwnerId, Arc<WindowTracker>>>,
    /// Repositories to open as soon as a main window has loaded.
    launch_paths: Mutex<Vec<PathBuf>>,
    /// One launch request is handled at a time, in the order they arrive.
    open_queue: tokio::sync::Mutex<()>,
    /// Keeps two requests for "a main window" from each opening one.
    window_queue: tokio::sync::Mutex<()>,
    /// `workspace:edit` and `workspace:open` run one at a time, across all windows.
    pub(crate) workspace_queue: tokio::sync::Mutex<()>,
    quit: Mutex<QuitState>,
    /// Windows whose crash prompt is showing.
    recovering: Mutex<HashSet<OwnerId>>,
    /// Requests that wait for a window's first document. Dropping the sender means it never came.
    first_loads: Mutex<HashMap<OwnerId, oneshot::Sender<()>>>,
}

impl ShellApp {
    pub fn new(parts: ShellParts) -> Arc<Self> {
        let zoom = ZoomLevels::load(parts.profile.directory().join("window-zoom.json"));
        let development = tauri::is_dev();
        let (engine, engine_version) = platform::webview_engine();
        let info = app_info(
            &parts.app.package_info().version.to_string(),
            development,
            Platform::current(),
            (engine, &engine_version),
        );
        Arc::new(Self {
            app: parts.app,
            profile: parts.profile,
            application_url: parts.application_url,
            development,
            log_console: parts.log_console,
            info,
            backend: parts.backend,
            registry: parts.registry,
            desktop: parts.desktop,
            zoom,
            trackers: Mutex::new(HashMap::new()),
            launch_paths: Mutex::new(parts.launch_paths),
            open_queue: tokio::sync::Mutex::new(()),
            window_queue: tokio::sync::Mutex::new(()),
            workspace_queue: tokio::sync::Mutex::new(()),
            quit: Mutex::new(QuitState::Running),
            recovering: Mutex::new(HashSet::new()),
            first_loads: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_quitting(&self) -> bool {
        *lock(&self.quit) != QuitState::Running
    }

    /// The native window of a registered window.
    pub fn window(&self, owner_id: OwnerId) -> Option<WebviewWindow> {
        self.desktop.window(owner_id)
    }

    /// The window that has the focus, as the caller of what a native menu asks for.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn focused_caller(&self) -> Option<Caller> {
        self.registry
            .entries()
            .into_iter()
            .find(|entry| {
                self.app
                    .get_webview_window(&entry.label)
                    .is_some_and(|window| window.is_focused().unwrap_or(false))
            })
            .map(|entry| entry.caller())
    }

    /// The window a request came from. It is registered, or the request would not have run; it
    /// can only be missing when it closed while the request was being handled.
    pub fn request_window(&self, caller: Caller) -> Result<WebviewWindow> {
        self.window(caller.owner_id)
            .ok_or_else(|| Error::internal("Missing IPC window"))
    }

    // Main windows -------------------------------------------------------------------------

    /// The current main window, opened first if there is none. `None` while quitting.
    pub async fn ensure_main_window(self: &Arc<Self>) -> Result<Option<OwnerId>> {
        let _turn = self.window_queue.lock().await;
        if self.is_quitting() {
            return Ok(None);
        }
        if let Some(current) = self.registry.current_main() {
            return Ok(Some(current));
        }
        let workspace_id = startup_workspace(self.backend.as_ref()).await?;
        if self.is_quitting() {
            return Ok(None);
        }
        self.open_main_window(&workspace_id).map(Some)
    }

    /// Brings the current main window to the front.
    pub fn focus_main_window(&self) {
        let Some(window) = self.registry.current_main().and_then(|owner_id| self.window(owner_id)) else {
            return;
        };
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        let _ = window.show();
        let _ = window.set_focus();
    }

    /// A main window got the focus: launches and activation go to it from now on, its workspace is
    /// the one the next start opens, and what it shows is looked at once more.
    pub(crate) fn main_window_focused(self: &Arc<Self>, owner_id: OwnerId) {
        self.registry.set_current_main(owner_id);
        self.remember_current_workspace();
        self.backend.main_window_focused(owner_id);
    }

    fn remember_current_workspace(self: &Arc<Self>) {
        if self.is_quitting() {
            return;
        }
        let Some(workspace_id) = self
            .registry
            .current_main()
            .and_then(|owner_id| self.registry.workspace_of(owner_id))
        else {
            return;
        };
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            // Best effort: the workspace may have been removed meanwhile.
            let _ = shell.backend.activate_workspace(&workspace_id).await;
        });
    }

    // Launch requests ----------------------------------------------------------------------

    /// Opens repositories named by a launch: this one's command line, a second launch, or the
    /// system. Before a main window has loaded they wait; a path that cannot be opened is
    /// reported in a dialog and the rest are still tried.
    pub fn open_requested_paths(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let _turn = shell.open_queue.lock().await;
            let owner_id = match shell.ensure_main_window().await {
                Ok(Some(owner_id)) => owner_id,
                Ok(None) => return,
                Err(error) => return log_failure("Unable to handle repository launch", &error),
            };
            let paths: Vec<PathBuf> = paths.into_iter().take(MAX_LAUNCH_PATHS).collect();
            if !shell.registry.is_loaded(owner_id) {
                lock(&shell.launch_paths).extend(paths);
                return;
            }
            for path in paths {
                if !shell.registry.contains(owner_id) {
                    break;
                }
                shell.open_launch_path(owner_id, &path).await;
            }
        });
    }

    async fn open_launch_path(&self, owner_id: OwnerId, path: &Path) {
        match self.backend.open_repository(owner_id, path).await {
            Ok(repository) => match serde_json::to_value(repository) {
                Ok(payload) => self
                    .desktop
                    .emit(owner_id, channels::EVENT_REPOSITORY_ACTIVATED, payload),
                Err(error) => log_failure("Unable to publish the opened repository", &error),
            },
            Err(error) => {
                let detail = error.as_expected().map_or_else(
                    || "Check that the selected directory contains an accessible Git repository.".to_owned(),
                    |expected| expected.message.clone(),
                );
                if !error.is_expected() {
                    log_failure("Unable to open a launch repository", &error);
                }
                self.desktop
                    .show_error(
                        owner_id,
                        Message {
                            title: "Open Repository",
                            message: "The requested repository could not be opened.",
                            detail: &detail,
                            buttons: MessageButtons::Acknowledge,
                        },
                    )
                    .await;
            }
        }
    }

    /// A main window finished loading: the launches that were waiting for one can run.
    pub(crate) fn main_window_loaded(self: &Arc<Self>) {
        let waiting: Vec<PathBuf> = {
            let mut paths = lock(&self.launch_paths);
            let count = paths.len().min(MAX_LAUNCH_PATHS);
            paths.drain(..count).collect()
        };
        if !waiting.is_empty() {
            self.open_requested_paths(waiting);
        }
    }

    /// Another launch of the application handed over its command line and working directory.
    /// Its repositories open here and this instance comes to the front.
    pub fn second_instance(self: &Arc<Self>, argv: &[String], cwd: &str) {
        self.open_requested_paths(repository_paths(argv, cwd));
        self.focus_main_window();
    }

    /// The system asked for the application while it has no window (macOS Dock), or to show it.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn activate(self: &Arc<Self>) {
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            match shell.ensure_main_window().await {
                Ok(_) => shell.focus_main_window(),
                Err(error) => log_failure("Unable to restore the workspace window", &error),
            }
        });
    }

    // Workspaces ---------------------------------------------------------------------------

    /// `workspace:open`: shows the workspace `workspace_id` in place of the requesting window, or
    /// beside it when `new_window` is set. The caller holds the workspace queue.
    pub async fn open_workspace(
        self: &Arc<Self>,
        owner_id: OwnerId,
        workspace_id: &str,
        new_window: bool,
    ) -> Result<()> {
        let plan = plan_workspace_switch(
            self.backend.as_ref(),
            &self.registry,
            owner_id,
            workspace_id,
            new_window,
        )
        .await?;
        let WorkspaceSwitch::Show { existing } = plan else {
            return Ok(());
        };
        let target = match existing {
            Some(target) => target,
            None => self.open_main_window(workspace_id)?,
        };
        if !self.registry.contains(target) {
            return Err(Error::unavailable("The workspace window closed. Try again."));
        }
        self.registry.set_current_main(target);
        if self.registry.after_load(target, LoadAction::Focus) == LoadState::Loaded {
            self.focus_main_window();
        }
        // The window being replaced closes only once its successor is on screen, so that one
        // main window is always open, and only after this request has been answered.
        if !new_window && self.registry.after_load(target, LoadAction::Close(owner_id)) == LoadState::Loaded {
            self.close_after_response(owner_id);
        }
        Ok(())
    }

    pub(crate) fn close_after_response(self: &Arc<Self>, owner_id: OwnerId) {
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(RESPONSE_GRACE).await;
            if let Some(window) = shell.window(owner_id) {
                let _ = window.close();
            }
        });
    }

    pub(crate) fn reload_after_response(self: &Arc<Self>, owner_id: OwnerId) {
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(RESPONSE_GRACE).await;
            if let Some(window) = shell.window(owner_id) {
                let _ = window.reload();
            }
        });
    }

    /// What was queued for a window's first load.
    pub(crate) fn run_load_actions(&self, window: &WebviewWindow, actions: Vec<LoadAction>) {
        for action in actions {
            match action {
                LoadAction::Focus => {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                LoadAction::Close(source) => {
                    if let Some(source) = self.window(source) {
                        let _ = source.close();
                    }
                }
            }
        }
    }

    // Inspectors ---------------------------------------------------------------------------

    /// Opens a read-only inspector window for `parent`: checks the limit and the request, gives
    /// the new window its repository session, creates it, and answers once its document has
    /// loaded.
    pub async fn open_inspector(self: &Arc<Self>, parent: OwnerId, request: InspectorRequest) -> Result<()> {
        let place = self
            .registry
            .begin_inspector(parent, inspector_limit_message(&request))?;
        let context = self.backend.inspector_context(parent, &request).await?;
        let entry = place.register(request.kind(), context)?;
        let opened = self.attach_and_show_inspector(&entry, parent, &request).await;
        if opened.is_err() {
            // Releases the session if it was attached and unregisters the window that never was.
            lock(&self.first_loads).remove(&entry.owner_id);
            if let Some(window) = self.app.get_webview_window(&entry.label) {
                let _ = window.destroy();
            }
            self.cleanup_window(entry.owner_id);
        }
        opened
    }

    async fn attach_and_show_inspector(
        self: &Arc<Self>,
        entry: &WindowEntry,
        parent: OwnerId,
        request: &InspectorRequest,
    ) -> Result<()> {
        self.backend
            .attach_inspection_session(entry.owner_id, parent, request.repository_id())
            .await?;
        if !self.registry.contains(parent) || !self.registry.contains(entry.owner_id) {
            return Err(Error::internal("The source window was closed."));
        }
        let (loaded, first_load) = oneshot::channel();
        lock(&self.first_loads).insert(entry.owner_id, loaded);
        self.build_inspector_window(entry, parent)?;
        first_load
            .await
            .map_err(|_| Error::internal("The inspector window closed before its document loaded."))
    }

    /// A window's first document has loaded: whoever waited for it goes on.
    pub(crate) fn first_load_finished(&self, owner_id: OwnerId) {
        if let Some(loaded) = lock(&self.first_loads).remove(&owner_id) {
            let _ = loaded.send(());
        }
    }

    /// A window's first document will never load: whoever waited for it fails.
    pub(crate) fn first_load_abandoned(&self, owner_id: OwnerId) {
        lock(&self.first_loads).remove(&owner_id);
    }

    // Closing ------------------------------------------------------------------------------

    /// Forgets a window that is gone. Order matters and follows the Electron shell: unregister
    /// first, so that nothing below can deliver an event to it or re-enter; then close the
    /// inspectors it opened; then let the backend release what it owned.
    pub fn cleanup_window(self: &Arc<Self>, owner_id: OwnerId) {
        let Some(removed) = self.registry.remove(owner_id) else {
            return;
        };
        lock(&self.trackers).remove(&owner_id);
        lock(&self.recovering).remove(&owner_id);
        self.first_load_abandoned(owner_id);
        for inspector in &removed.inspectors {
            match self.app.get_webview_window(&inspector.label) {
                Some(window) => {
                    let _ = window.close();
                }
                // Still opening: there is no native window whose closing would clean it up.
                None => self.cleanup_window(inspector.owner_id),
            }
        }
        self.backend.window_closed(owner_id);
        match removed.entry.role {
            WindowRole::Inspector { parent, .. } => {
                if let Some(parent) = self.window(parent) {
                    let _ = parent.set_focus();
                }
            }
            WindowRole::Main { .. } => self.remember_current_workspace(),
        }
    }

    // Zoom ---------------------------------------------------------------------------------

    /// Applies a zoom command to every window of the caller's kind, which share one level.
    pub fn zoom(&self, caller: Caller, command: ZoomCommand) {
        let (factor, written) = self.zoom.apply(caller.kind, command);
        if let Err(error) = written {
            log_failure("Unable to save the zoom level", &error);
        }
        for entry in self.registry.entries() {
            if entry.kind() == caller.kind {
                if let Some(window) = self.app.get_webview_window(&entry.label) {
                    let _ = window.set_zoom(factor);
                }
            }
        }
    }

    // Crash recovery -----------------------------------------------------------------------

    /// The process that renders a window died. The user chooses between reloading, which restores
    /// the saved workspace and drafts, and closing the window. Nothing is replayed.
    pub fn renderer_crashed(self: &Arc<Self>, owner_id: OwnerId) {
        if !self.registry.contains(owner_id) || !lock(&self.recovering).insert(owner_id) {
            return;
        }
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let reload = shell
                .desktop
                .show_error(
                    owner_id,
                    Message {
                        title: "Restore Git Workbench",
                        message: "This window stopped responding.",
                        detail: "Reload to restore your saved workspace and drafts. Check Activity and Recovery \
                                 before repeating a Git operation; work already started may have finished.",
                        buttons: MessageButtons::Choice {
                            confirm: "Reload Window",
                            decline: "Close Window",
                        },
                    },
                )
                .await;
            lock(&shell.recovering).remove(&owner_id);
            if let Some(window) = shell.window(owner_id) {
                let _ = if reload { window.reload() } else { window.close() };
            }
        });
    }

    // Quitting -----------------------------------------------------------------------------

    /// Starts quitting: the backend finishes or stops its work, then every window is closed and
    /// the process exits. Asking again while that is under way does nothing.
    pub fn request_quit(self: &Arc<Self>) {
        {
            let mut state = lock(&self.quit);
            if *state != QuitState::Running {
                return;
            }
            *state = QuitState::Draining;
        }
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            shell.backend.drain().await;
            *lock(&shell.quit) = QuitState::Drained;
            shell.close_all_windows();
            shell.app.exit(0);
        });
    }

    /// `window:command` `quit`: lets the request be answered, then quits.
    pub(crate) fn quit_after_response(self: &Arc<Self>) {
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(RESPONSE_GRACE).await;
            shell.request_quit();
        });
    }

    fn close_all_windows(self: &Arc<Self>) {
        for entry in self.registry.entries() {
            let window = self.app.get_webview_window(&entry.label);
            let tracker = lock(&self.trackers).get(&entry.owner_id).cloned();
            if let (Some(window), Some(tracker)) = (&window, tracker) {
                tracker.save_now(window);
            }
            self.cleanup_window(entry.owner_id);
            if let Some(window) = window {
                let _ = window.destroy();
            }
        }
    }

    /// Decides an exit request. An explicit exit code is the application's own decision (the
    /// drained quit, or a failed start) and goes ahead. Otherwise the last window closed: the
    /// process stays until the backend has drained, and on macOS it stays until the user quits.
    pub fn allow_exit(self: &Arc<Self>, code: Option<i32>) -> bool {
        if code.is_some() || *lock(&self.quit) == QuitState::Drained {
            return true;
        }
        if !cfg!(target_os = "macos") {
            self.request_quit();
        }
        false
    }

    /// The process is exiting. Runs on the main thread, last.
    pub fn exiting(&self) {
        let drained = *lock(&self.quit) == QuitState::Drained;
        if !drained {
            // Ended without a quit request, for instance by the session. Give running work a
            // bounded chance to settle instead of cutting it off.
            *lock(&self.quit) = QuitState::Draining;
            let backend = Arc::clone(&self.backend);
            tauri::async_runtime::block_on(async move {
                let _ = tokio::time::timeout(FORCED_EXIT_LIMIT, backend.drain()).await;
            });
        }
        self.backend.dispose();
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use git_workbench_core::dto::RepositorySummary;
    use serde_json::Value;

    use super::*;
    use crate::backend::{
        BlameRequest, CommitDetailsRequest, FileHistoryRequest, KnownWorkspaces, PendingBackend, Theme,
    };
    use crate::backend::{CommitDetailsTab, PENDING_MESSAGE};

    const OTHER: &str = "123e4567-e89b-12d3-a456-426614174000";

    /// A backend with two workspaces that records what the shell asks of it.
    #[derive(Default)]
    struct Recording {
        running: bool,
        read_failure: Option<(ErrorCode, &'static str)>,
        calls: Mutex<Vec<String>>,
    }

    impl Recording {
        fn calls(&self) -> Vec<String> {
            lock(&self.calls).clone()
        }

        fn record(&self, call: impl Into<String>) {
            lock(&self.calls).push(call.into());
        }
    }

    #[async_trait]
    impl ShellBackend for Recording {
        fn main_window_opened(&self, _owner_id: OwnerId, _workspace_id: &str) {}

        fn document_loading(&self, _owner_id: OwnerId) {}

        fn main_window_focused(&self, _owner_id: OwnerId) {}

        fn window_closed(&self, _owner_id: OwnerId) {}

        async fn known_workspaces(&self) -> Result<KnownWorkspaces> {
            self.record("saved");
            match self.read_failure {
                Some((code, message)) => Err(Error::expected(code, message)),
                None => Ok(KnownWorkspaces {
                    last_active_id: OTHER.to_owned(),
                    ids: vec![DEFAULT_WORKSPACE_ID.to_owned(), OTHER.to_owned()],
                }),
            }
        }

        async fn activate_workspace(&self, workspace_id: &str) -> Result<()> {
            self.record(format!("activate {workspace_id}"));
            Ok(())
        }

        fn has_running_operation(&self, owner_id: OwnerId) -> Result<bool> {
            self.record(format!("running {owner_id}"));
            Ok(self.running)
        }

        async fn open_repository(&self, _owner_id: OwnerId, _path: &Path) -> Result<RepositorySummary> {
            Err(Error::internal("not used"))
        }

        async fn inspector_context(&self, _source_owner_id: OwnerId, _request: &InspectorRequest) -> Result<Value> {
            Err(Error::internal("not used"))
        }

        async fn attach_inspection_session(
            &self,
            _inspector: OwnerId,
            _source: OwnerId,
            _repository: &str,
        ) -> Result<()> {
            Err(Error::internal("not used"))
        }

        async fn drain(&self) {}

        fn dispose(&self) {}
    }

    fn expected(error: &Error) -> (ErrorCode, &str) {
        let expected = error.as_expected().expect("an expected error");
        (expected.code, expected.message.as_str())
    }

    #[tokio::test]
    async fn switching_to_another_workspace_records_it_and_finds_its_window() {
        let backend = Recording::default();
        let registry = WindowRegistry::new();
        let work = registry.add_main(DEFAULT_WORKSPACE_ID).unwrap();

        let plan = plan_workspace_switch(&backend, &registry, work.owner_id, OTHER, false).await;
        assert_eq!(plan.unwrap(), WorkspaceSwitch::Show { existing: None });
        assert_eq!(backend.calls(), ["saved", "running 1", &format!("activate {OTHER}")]);

        // Once a window shows the workspace, a switch goes to that window.
        let other = registry.add_main(OTHER).unwrap();
        let plan = plan_workspace_switch(&backend, &registry, work.owner_id, OTHER, true).await;
        assert_eq!(
            plan.unwrap(),
            WorkspaceSwitch::Show {
                existing: Some(other.owner_id)
            }
        );
    }

    #[tokio::test]
    async fn a_switch_that_changes_nothing_asks_for_nothing_more() {
        let backend = Recording::default();
        let registry = WindowRegistry::new();
        let work = registry.add_main(DEFAULT_WORKSPACE_ID).unwrap();
        // The window already shows it.
        let same = plan_workspace_switch(&backend, &registry, work.owner_id, DEFAULT_WORKSPACE_ID, false).await;
        assert_eq!(same.unwrap(), WorkspaceSwitch::Stay);
        assert_eq!(backend.calls(), ["saved"]);
        // The requesting window closed before its turn came.
        registry.remove(work.owner_id);
        let gone = plan_workspace_switch(&backend, &registry, work.owner_id, OTHER, false).await;
        assert_eq!(gone.unwrap(), WorkspaceSwitch::Stay);
        assert_eq!(backend.calls(), ["saved"]);
    }

    #[tokio::test]
    async fn a_missing_workspace_and_running_work_refuse_the_switch() {
        let registry = WindowRegistry::new();
        let work = registry.add_main(DEFAULT_WORKSPACE_ID).unwrap();

        let backend = Recording::default();
        let missing = "123e4567-e89b-12d3-a456-426614174999";
        let error = plan_workspace_switch(&backend, &registry, work.owner_id, missing, false)
            .await
            .unwrap_err();
        assert_eq!(
            expected(&error),
            (ErrorCode::InvalidRequest, "That workspace no longer exists.")
        );
        assert_eq!(backend.calls(), ["saved"]);

        let busy = Recording {
            running: true,
            ..Recording::default()
        };
        let error = plan_workspace_switch(&busy, &registry, work.owner_id, OTHER, false)
            .await
            .unwrap_err();
        assert_eq!(
            expected(&error),
            (
                ErrorCode::OperationFailed,
                "Wait for running operations, or open the workspace in a new window."
            )
        );
        assert_eq!(busy.calls(), ["saved", "running 1"], "nothing was recorded as shown");

        // A new window leaves the busy one alone, so running work does not matter.
        let beside = plan_workspace_switch(&busy, &registry, work.owner_id, OTHER, true).await;
        assert_eq!(beside.unwrap(), WorkspaceSwitch::Show { existing: None });
        assert_eq!(busy.calls()[2..], ["saved", &format!("activate {OTHER}")]);
    }

    #[tokio::test]
    async fn a_switch_passes_backend_failures_on() {
        let registry = WindowRegistry::new();
        let work = registry.add_main(DEFAULT_WORKSPACE_ID).unwrap();
        let error = plan_workspace_switch(&PendingBackend, &registry, work.owner_id, OTHER, false)
            .await
            .unwrap_err();
        assert_eq!(expected(&error), (ErrorCode::Unavailable, PENDING_MESSAGE));
    }

    #[tokio::test]
    async fn the_first_window_shows_the_last_workspace_or_the_default_one() {
        assert_eq!(startup_workspace(&Recording::default()).await.unwrap(), OTHER);
        // Not connected yet: the application still starts.
        assert_eq!(startup_workspace(&PendingBackend).await.unwrap(), DEFAULT_WORKSPACE_ID);
        // A profile that cannot be read stops the launch, as it did before.
        let damaged = Recording {
            read_failure: Some((ErrorCode::OperationFailed, "The workspaces could not be read.")),
            ..Recording::default()
        };
        let error = startup_workspace(&damaged).await.unwrap_err();
        assert_eq!(
            expected(&error),
            (ErrorCode::OperationFailed, "The workspaces could not be read.")
        );
    }

    #[test]
    fn the_inspector_limit_is_worded_per_kind() {
        let id = format!("repo-{}", "a".repeat(64));
        let commit_id = "b".repeat(40);
        let details = InspectorRequest::CommitDetails(CommitDetailsRequest {
            id: id.clone(),
            commit_id: commit_id.clone(),
            tab: CommitDetailsTab::Commit,
            path: None,
            theme: Theme::System,
        });
        let history = InspectorRequest::FileHistory(FileHistoryRequest {
            id: id.clone(),
            commit_id: commit_id.clone(),
            path: "a".into(),
            scope: None,
            read_id: None,
            theme: Theme::System,
        });
        let blame = InspectorRequest::Blame(BlameRequest {
            id,
            commit_id,
            path: "a".into(),
            read_id: None,
            theme: Theme::System,
        });
        assert_eq!(
            inspector_limit_message(&details),
            "Close a commit details window before opening another one."
        );
        for request in [history, blame] {
            assert_eq!(
                inspector_limit_message(&request),
                "Close an inspection window before opening another one."
            );
        }
    }
}
