//! Native windows: how they are created, what they refuse, and what is tracked while they exist.
//!
//! Every window shows the one application document and nothing else. A main window draws its own
//! title bar; an inspector is an ordinary framed window that belongs to the main window that
//! opened it. Both start hidden and are shown when their document has loaded.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use git_workbench_core::ipc::{channels, InspectorKind, OwnerId, WindowKind};
use git_workbench_core::shell::Shell;
use git_workbench_core::stores::window_state::{has_usable_display, SavedWindowState, WindowBounds, WindowStateStore};
use git_workbench_core::{Error, Result};
use serde::Serialize;
use tauri::webview::{Color, NewWindowResponse, PageLoadEvent, PermissionResponse};
use tauri::{AppHandle, LogicalPosition, LogicalSize, Theme, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri::{WindowEvent, Wry};

use crate::app::{lock, log_failure, ShellApp};
use crate::platform;
use crate::registry::WindowEntry;
use crate::security::{document_fragment, is_trusted_document};
use crate::window_state::{current_bounds, placement, store_for_workspace, work_areas, SAVE_DELAY};

/// What is behind the document until it paints: the application's dark and light surfaces.
const DARK_BACKGROUND: Color = Color(0x1e, 0x1f, 0x22, 0xff);
const LIGHT_BACKGROUND: Color = Color(0xff, 0xff, 0xff, 0xff);

/// Runs in every document before its own scripts. The application draws all of its context menus;
/// the engine's own menu (reload, back, inspect) must never appear where the application has none.
///
/// It refuses the event as its last listener: the application opens its menus for text fields and
/// selected text only for an event that nothing before has refused.
const DOCUMENT_GUARD: &str = "{
    const refuse = (event) => event.preventDefault();
    window.addEventListener('contextmenu', () => {
        window.removeEventListener('contextmenu', refuse);
        window.addEventListener('contextmenu', refuse);
    }, { capture: true });
}";

type Builder<'a> = WebviewWindowBuilder<'a, Wry, AppHandle>;

/// `windowStateSchema` of the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    pub maximized: bool,
    pub focused: bool,
    pub full_screen: bool,
}

impl WindowState {
    pub fn of(window: &WebviewWindow) -> Self {
        Self {
            maximized: window.is_maximized().unwrap_or(false),
            focused: window.is_focused().unwrap_or(false),
            full_screen: window.is_fullscreen().unwrap_or(false),
        }
    }
}

/// How a window is put on screen once its document has loaded for the first time.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FirstShow {
    Main {
        maximized: bool,
        /// The bounds to apply after showing when no display could constrain the window at
        /// creation.
        fallback: Option<WindowBounds>,
    },
    Inspector {
        /// The size to apply after showing, in the same situation.
        fallback: Option<(f64, f64)>,
    },
}

/// What the shell remembers about one open window.
pub struct WindowTracker {
    /// Where a main window's state is saved. Inspectors have none.
    store: Option<WindowStateStore>,
    /// The state to save: the bounds the window had when it was last neither maximized nor full
    /// screen, and whether it is maximized.
    saved: Mutex<SavedWindowState>,
    first_show: FirstShow,
    /// Counts moves and resizes, so that only the last one of a burst is acted on.
    changes: AtomicU64,
    /// The state the document was told last.
    published: Mutex<Option<WindowState>>,
    load_failed: AtomicBool,
}

impl WindowTracker {
    fn new(store: Option<WindowStateStore>, saved: SavedWindowState, first_show: FirstShow) -> Self {
        Self {
            store,
            saved: Mutex::new(saved),
            first_show,
            changes: AtomicU64::new(0),
            published: Mutex::new(None),
            load_failed: AtomicBool::new(false),
        }
    }

    /// Writes the window's state. A minimized window is skipped, a full-screen one keeps what was
    /// known before, and a maximized one keeps its normal bounds.
    fn save(&self, window: &WebviewWindow) {
        let Some(store) = &self.store else {
            return;
        };
        if window.is_minimized().unwrap_or(false) {
            return;
        }
        let state = {
            let mut saved = lock(&self.saved);
            if window.is_visible().unwrap_or(false) && !window.is_fullscreen().unwrap_or(false) {
                let maximized = window.is_maximized().unwrap_or(false);
                if !maximized {
                    if let Some(bounds) = current_bounds(window) {
                        saved.bounds = bounds;
                    }
                }
                saved.maximized = maximized;
            }
            *saved
        };
        if let Err(error) = store.write(&state) {
            log_failure("Unable to save window bounds", &error);
        }
    }

    /// Saves at once and drops whatever save was scheduled.
    pub fn save_now(&self, window: &WebviewWindow) {
        self.changes.fetch_add(1, Ordering::SeqCst);
        self.save(window);
    }

    /// Tells the document its window's state when that differs from what it was told last.
    fn publish(&self, shell: &ShellApp, owner_id: OwnerId, window: &WebviewWindow) {
        let state = WindowState::of(window);
        {
            let mut published = lock(&self.published);
            if *published == Some(state) {
                return;
            }
            *published = Some(state);
        }
        match serde_json::to_value(state) {
            Ok(payload) => shell
                .desktop
                .emit(owner_id, channels::EVENT_WINDOW_STATE_CHANGED, payload),
            Err(error) => log_failure("Unable to publish the window state", &error),
        }
    }

    fn show_first(&self, window: &WebviewWindow) {
        if window.is_visible().unwrap_or(false) {
            return;
        }
        match self.first_show {
            FirstShow::Main { maximized, fallback } => {
                if maximized {
                    let _ = window.maximize();
                }
                let _ = window.show();
                // A display too small to count can clamp the geometry given at creation. Once
                // shown, apply the same bounded fallback; real displays keep their placement.
                if let Some(bounds) = fallback.filter(|_| !maximized) {
                    let _ = window.set_size(LogicalSize::new(f64::from(bounds.width), f64::from(bounds.height)));
                    let _ = window.set_position(LogicalPosition::new(f64::from(bounds.x), f64::from(bounds.y)));
                }
            }
            FirstShow::Inspector { fallback } => {
                let _ = window.show();
                if let Some((width, height)) = fallback {
                    let _ = window.set_size(LogicalSize::new(width, height));
                }
            }
        }
    }
}

/// The title and size of an inspector window: `(title, width, height, minimum width, minimum height)`.
pub fn inspector_geometry(kind: InspectorKind) -> (&'static str, f64, f64, f64, f64) {
    match kind {
        InspectorKind::CommitDetails => ("Commit Details — Git Workbench", 1000.0, 600.0, 640.0, 360.0),
        InspectorKind::FileHistory => ("File History — Git Workbench", 1020.0, 720.0, 720.0, 440.0),
        InspectorKind::Blame => ("Blame — Git Workbench", 1020.0, 720.0, 720.0, 440.0),
    }
}

/// The frame of a main window. The document draws the title bar, menu bar and window controls;
/// macOS keeps its own traffic-light buttons, inset into that title bar.
#[cfg(target_os = "macos")]
fn main_chrome(builder: Builder<'_>) -> Builder<'_> {
    builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(LogicalPosition::new(12.0, 10.0))
}

/// The frame of a main window. The document draws the title bar, menu bar and window controls, so
/// the window has no native frame. It keeps its shadow, and with it the system's resize border
/// and snapping on Windows.
#[cfg(not(target_os = "macos"))]
fn main_chrome(builder: Builder<'_>) -> Builder<'_> {
    builder.decorations(false).shadow(true)
}

fn window_failed(error: tauri::Error) -> Error {
    Error::internal(format!("The window could not be created: {error}"))
}

impl ShellApp {
    /// Opens a main window for `workspace_id` and makes it the current one.
    pub(crate) fn open_main_window(self: &Arc<Self>, workspace_id: &str) -> Result<OwnerId> {
        let entry = self.registry.add_main(workspace_id)?;
        self.backend.main_window_opened(entry.owner_id, workspace_id);
        match self.build_main_window(&entry, workspace_id) {
            Ok(()) => Ok(entry.owner_id),
            Err(error) => {
                self.cleanup_window(entry.owner_id);
                Err(error)
            }
        }
    }

    fn build_main_window(self: &Arc<Self>, entry: &WindowEntry, workspace_id: &str) -> Result<()> {
        let store = store_for_workspace(self.profile.directory(), workspace_id);
        let placed = placement(store.read().as_ref(), &work_areas(&self.app));
        let bounds = placed.restored.bounds;
        let tracker = Arc::new(WindowTracker::new(
            Some(store),
            placed.restored,
            FirstShow::Main {
                maximized: placed.restored.maximized,
                fallback: (!placed.positioned).then_some(bounds),
            },
        ));
        let mut builder = self
            .guarded_builder(entry, WebviewUrl::App("index.html".into()), &tracker)
            .title("Git Workbench")
            .inner_size(f64::from(bounds.width), f64::from(bounds.height))
            .min_inner_size(placed.minimum_width, placed.minimum_height);
        if placed.positioned {
            builder = builder.position(f64::from(bounds.x), f64::from(bounds.y));
        }
        let window = main_chrome(builder).build().map_err(window_failed)?;
        self.adopt(entry, &window, tracker);
        Ok(())
    }

    /// Creates the native window of a registered inspector, as a child of the window that opened
    /// it. Only the fixed application document is loaded; the fragment selects the page.
    pub(crate) fn build_inspector_window(self: &Arc<Self>, entry: &WindowEntry, parent: OwnerId) -> Result<()> {
        let WindowKind::Inspector(kind) = entry.kind() else {
            return Err(Error::internal("Only an inspector has an inspector window."));
        };
        let parent = self
            .window(parent)
            .ok_or_else(|| Error::internal("The source window was closed."))?;
        let fragment = document_fragment(entry.kind()).unwrap_or_default();
        let (title, width, height, minimum_width, minimum_height) = inspector_geometry(kind);
        let tracker = Arc::new(WindowTracker::new(
            None,
            SavedWindowState {
                bounds: WindowBounds {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                maximized: false,
            },
            FirstShow::Inspector {
                fallback: (!has_usable_display(&work_areas(&self.app))).then_some((width, height)),
            },
        ));
        let window = self
            .guarded_builder(entry, WebviewUrl::App(format!("#{fragment}").into()), &tracker)
            .title(title)
            .inner_size(width, height)
            .min_inner_size(minimum_width, minimum_height)
            .parent(&parent)
            .map_err(window_failed)?
            .build()
            .map_err(window_failed)?;
        self.adopt(entry, &window, tracker);
        Ok(())
    }

    /// A hidden window that can only ever show the application document: it does not navigate
    /// away, open other windows, download, or get any device or browser permission, and its web
    /// view keeps its data inside the profile.
    fn guarded_builder(
        self: &Arc<Self>,
        entry: &WindowEntry,
        url: WebviewUrl,
        tracker: &Arc<WindowTracker>,
    ) -> Builder<'_> {
        let owner_id = entry.owner_id;
        let application_url = self.application_url.clone();
        let shell = Arc::clone(self);
        let tracker = Arc::clone(tracker);
        let builder = WebviewWindowBuilder::new(&self.app, &entry.label, url)
            .visible(false)
            .background_color(DARK_BACKGROUND)
            .zoom_hotkeys_enabled(false)
            // The application uses HTML drag and drop; the web view's own file-drop handling
            // would replace it on Windows.
            .disable_drag_drop_handler()
            .devtools(self.development)
            .initialization_script(DOCUMENT_GUARD)
            .data_directory(self.profile.webview_data_directory())
            .on_navigation(move |url| is_trusted_document(url, &application_url))
            .on_new_window(|_url, _features| NewWindowResponse::Deny)
            .on_permission_request(|_webview, _kind| PermissionResponse::Deny)
            .on_download(|_webview, _event| false)
            .on_page_load(move |window, payload| match payload.event() {
                PageLoadEvent::Started => shell.document_loading(owner_id, payload.url()),
                PageLoadEvent::Finished => shell.document_loaded(owner_id, &window, &tracker, payload.url()),
            });
        self.isolate_browsing_data(builder)
    }

    /// WKWebView has no data directory; a profile other than the default one gets its own data
    /// store by identifier instead.
    #[cfg(target_os = "macos")]
    fn isolate_browsing_data<'a>(&self, builder: Builder<'a>) -> Builder<'a> {
        match self.profile.webview_profile_identifier() {
            Some(identifier) => builder.profile_identifier(identifier),
            None => builder,
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn isolate_browsing_data<'a>(&self, builder: Builder<'a>) -> Builder<'a> {
        builder
    }

    /// Starts tracking a window that was just created.
    fn adopt(self: &Arc<Self>, entry: &WindowEntry, window: &WebviewWindow, tracker: Arc<WindowTracker>) {
        let owner_id = entry.owner_id;
        lock(&self.trackers).insert(owner_id, Arc::clone(&tracker));
        if window.theme().is_ok_and(|theme| theme == Theme::Light) {
            let _ = window.set_background_color(Some(LIGHT_BACKGROUND));
        }
        let _ = window.set_zoom(self.zoom.factor(entry.kind()));
        if self.log_console {
            platform::log_console(window);
        }
        let shell = Arc::clone(self);
        platform::watch_web_process(window, move || shell.renderer_crashed(owner_id));
        let shell = Arc::clone(self);
        let failed = Arc::clone(&tracker);
        platform::watch_load_failure(window, move || shell.load_failed(owner_id, &failed));
        let shell = Arc::clone(self);
        window.on_window_event(move |event| shell.window_event(owner_id, &tracker, event));
    }

    fn document_loading(&self, owner_id: OwnerId, url: &Url) {
        self.registry
            .set_application_document(owner_id, is_trusted_document(url, &self.application_url));
        self.backend.document_loading(owner_id);
    }

    fn document_loaded(
        self: &Arc<Self>,
        owner_id: OwnerId,
        window: &WebviewWindow,
        tracker: &WindowTracker,
        url: &Url,
    ) {
        self.registry
            .set_application_document(owner_id, is_trusted_document(url, &self.application_url));
        if tracker.load_failed.load(Ordering::SeqCst) {
            return;
        }
        let Some(entry) = self.registry.entry(owner_id) else {
            return;
        };
        // The level belongs to the window, but an engine may reset it with a new document.
        let _ = window.set_zoom(self.zoom.factor(entry.kind()));
        let Some(actions) = self.registry.mark_loaded(owner_id) else {
            return;
        };
        tracker.show_first(window);
        self.run_load_actions(window, actions);
        if entry.kind() == WindowKind::Main {
            self.main_window_loaded();
        }
        self.first_load_finished(owner_id);
    }

    /// The first document of a window could not be loaded. The application cannot run without
    /// it, so a main window ends the process with status 1; an inspector's request fails.
    fn load_failed(self: &Arc<Self>, owner_id: OwnerId, tracker: &WindowTracker) {
        if self.registry.is_loaded(owner_id) {
            return;
        }
        tracker.load_failed.store(true, Ordering::SeqCst);
        match self.registry.entry(owner_id).map(|entry| entry.kind()) {
            Some(WindowKind::Main) => {
                log_failure("Unable to load the application window", &"the document did not load");
                self.app.exit(1);
            }
            Some(WindowKind::Inspector(_)) => self.first_load_abandoned(owner_id),
            None => {}
        }
    }

    fn window_event(self: &Arc<Self>, owner_id: OwnerId, tracker: &Arc<WindowTracker>, event: &WindowEvent) {
        match event {
            WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
                if let Some(window) = self.window(owner_id) {
                    tracker.publish(self, owner_id, &window);
                }
                self.settle_later(owner_id, tracker);
            }
            WindowEvent::Focused(focused) => {
                if let Some(window) = self.window(owner_id) {
                    tracker.publish(self, owner_id, &window);
                }
                if *focused && self.registry.workspace_of(owner_id).is_some() {
                    self.main_window_focused(owner_id);
                }
            }
            WindowEvent::CloseRequested { .. } => {
                if let Some(window) = self.window(owner_id) {
                    tracker.save_now(&window);
                }
            }
            WindowEvent::Destroyed => self.cleanup_window(owner_id),
            _ => {}
        }
    }

    /// Once the window has stopped moving and resizing, saves its state and tells the document
    /// about a maximized or full-screen change the system reported late.
    fn settle_later(self: &Arc<Self>, owner_id: OwnerId, tracker: &Arc<WindowTracker>) {
        let turn = tracker.changes.fetch_add(1, Ordering::SeqCst) + 1;
        let tracker = Arc::clone(tracker);
        let shell = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(SAVE_DELAY).await;
            if tracker.changes.load(Ordering::SeqCst) != turn {
                return;
            }
            let app = shell.app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(window) = shell.window(owner_id) {
                    tracker.save(&window);
                    tracker.publish(&shell, owner_id, &window);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_state_uses_the_contract_names() {
        let state = WindowState {
            maximized: true,
            focused: false,
            full_screen: true,
        };
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!({ "maximized": true, "focused": false, "fullScreen": true })
        );
    }

    #[test]
    fn inspectors_keep_their_titles_and_sizes() {
        assert_eq!(
            inspector_geometry(InspectorKind::CommitDetails),
            ("Commit Details — Git Workbench", 1000.0, 600.0, 640.0, 360.0)
        );
        assert_eq!(
            inspector_geometry(InspectorKind::FileHistory),
            ("File History — Git Workbench", 1020.0, 720.0, 720.0, 440.0)
        );
        assert_eq!(
            inspector_geometry(InspectorKind::Blame),
            ("Blame — Git Workbench", 1020.0, 720.0, 720.0, 440.0)
        );
    }
}
