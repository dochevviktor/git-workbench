//! The commands of the control connection.
//!
//! | command | parameters | answer |
//! | --- | --- | --- |
//! | `app.info` | | process id, executable, arguments, profile directory, `app:get-info` |
//! | `app.quit` | | starts the drained quit of the application menu |
//! | `app.open-paths` | `paths` | opens repositories as the system asks it to on macOS (Finder, the Dock) |
//! | `reset` | | forgets every script, record, gate, route and failure |
//! | `windows.list` | | every window: label, role, title, state, bounds, zoom, URL |
//! | `window.command` | `window?`, `action` | minimize, unminimize, maximize, unmaximize, focus, close, destroy, show, hide, reload |
//! | `window.commanded` | | what the renderer told its windows to do and they did: window and action |
//! | `window.emulate-focus` | `window?` | gives one window the keyboard focus (`focus.rs`); answers its label |
//! | `pointer.button` | `window?`, `action`, `button`, `x`, `y`, `modifiers?` | presses or releases the right or middle button in the web view (`pointer.rs`) |
//! | `window.set-bounds` | `window?`, `x?`, `y?`, `width?`, `height?` | logical pixels |
//! | `window.lift-minimum-size` | `window?` | lets the window become smaller than a user could make it |
//! | `window.set-zoom` | `window?`, `factor` | the web view's zoom, not remembered |
//! | `window.set-theme` | `theme` (`light`, `dark`, null) | the theme of every window, as the system setting would |
//! | `window.set-animations` | `enabled` | the desktop's setting for animations: without them a page prefers reduced motion |
//! | `window.evaluate` | `window?`, `expression` | the value of an expression in the page, for a page WebDriver has lost (it gives up on a window whose web process died) |
//! | `window.watch-requests` | `window?` | records what the document asks the web view to load (`requests.rs`) |
//! | `window.requests` | `window?` | the addresses asked for since the last call |
//! | `screen.work-areas` | | the work area of every display |
//! | `dialogs.script` | `rules` | adds rules that answer native dialogs |
//! | `ipc.failures` | | every request of the renderer that was answered with an error: channel and error |
//! | `dialogs.asked` | | every dialog asked so far |
//! | `opened.list` | | every link and folder handed to the system |
//! | `failures.set` | `openExternal?`, `openPath?`, `clipboardRead?`, `clipboardWrite?` | what fails from now on |
//! | `clipboard.read` / `clipboard.write` | / `text` | the clipboard of the display the test runs on |
//! | `clipboard.offered` | | the clipboard's text under each name other programs ask for |
//! | `clipboard.uses` | | how often the application read and wrote it |
//! | `secrets.state` | | the memory-backed key store |
//! | `secrets.set-failure` | `failure` (`unreachable`, `denied`, `invalid-key`, null) | |
//! | `secrets.forget` | | removes the key, as deleting it from the system store would |
//! | `http.route` | `server` (`http://127.0.0.1:<port>`, null) | where backend HTTP goes |
//! | `http.refused` | | requests refused because they named another host |
//! | `gate.install` | `id`, `rules` | see `gate.rs` |
//! | `gate.pause`, `gate.release`, `gate.dispose` | `id` | |
//! | `gate.entered` | `id` | requests held since the gate was paused |
//!
//! `window` is a window label; it may be left out while there is one window.

use std::sync::Arc;

use git_workbench_core::hosting::secrets::KeyStoreError;
use git_workbench_core::ipc::InspectorKind;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{LogicalPosition, LogicalSize, Manager, Theme, WebviewWindow};

use super::doubles::{DialogRule, Failures};
use super::gate::GateRule;
use super::{control, MARKER};
use crate::app::ShellApp;
use crate::registry::{WindowEntry, WindowRole};

fn parameters<T: DeserializeOwned>(params: Value) -> Result<T, String> {
    // Leaving the parameters out is the same as sending none.
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|error| format!("invalid parameters: {error}"))
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

fn inspector_name(kind: InspectorKind) -> &'static str {
    match kind {
        InspectorKind::CommitDetails => "commit-details",
        InspectorKind::FileHistory => "file-history",
        InspectorKind::Blame => "blame",
    }
}

fn window_of(shell: &ShellApp, label: Option<&str>) -> Result<(WindowEntry, WebviewWindow), String> {
    let entries = shell.registry.entries();
    let entry = match label {
        Some(label) => entries.into_iter().find(|entry| entry.label == label),
        None if entries.len() == 1 => entries.into_iter().next(),
        None => return Err(format!("name the window: there are {}", entries.len())),
    };
    let entry = entry.ok_or("no window has this label")?;
    let window = shell
        .app
        .get_webview_window(&entry.label)
        .ok_or("the window is closing")?;
    Ok((entry, window))
}

/// One window as the system reports it now. Sizes and positions are in logical pixels.
fn describe(shell: &ShellApp, entry: &WindowEntry) -> Value {
    let (kind, inspector, workspace_id, parent) = match &entry.role {
        WindowRole::Main { workspace_id } => ("main", None, Some(workspace_id.clone()), None),
        WindowRole::Inspector { kind, parent, .. } => ("inspector", Some(inspector_name(*kind)), None, Some(*parent)),
    };
    let mut described = json!({
        "label": entry.label,
        "ownerId": entry.owner_id,
        "kind": kind,
        "inspector": inspector,
        "workspaceId": workspace_id,
        "parent": parent,
        "loaded": shell.registry.is_loaded(entry.owner_id),
        "zoomFactor": shell.zoom.factor(entry.kind()),
        "open": false,
    });
    let Some(window) = shell.app.get_webview_window(&entry.label) else {
        return described;
    };
    let scale = window.scale_factor().unwrap_or(1.0);
    let size = |size: tauri::Result<tauri::PhysicalSize<u32>>| {
        size.ok().map(|size| {
            let size = size.to_logical::<f64>(scale);
            json!({ "width": size.width.round(), "height": size.height.round() })
        })
    };
    let state = json!({
        "open": true,
        "title": window.title().ok(),
        "visible": window.is_visible().ok(),
        "focused": window.is_focused().ok(),
        "maximized": window.is_maximized().ok(),
        "minimized": window.is_minimized().ok(),
        "fullscreen": window.is_fullscreen().ok(),
        "decorated": window.is_decorated().ok(),
        "scaleFactor": scale,
        "position": window.outer_position().ok().map(|position| {
            let position = position.to_logical::<f64>(scale);
            json!({ "x": position.x.round(), "y": position.y.round() })
        }),
        "innerSize": size(window.inner_size()),
        "outerSize": size(window.outer_size()),
        "url": window.url().ok().map(String::from),
    });
    if let (Some(described), Value::Object(state)) = (described.as_object_mut(), state) {
        described.extend(state);
    }
    described
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowCommand {
    #[serde(default)]
    window: Option<String>,
    action: WindowAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum WindowAction {
    Minimize,
    Unminimize,
    Maximize,
    Unmaximize,
    Focus,
    /// Asks the window to close, as the window manager's close button does.
    Close,
    /// Closes it without asking.
    Destroy,
    Show,
    Hide,
    Reload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bounds {
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    width: Option<f64>,
    #[serde(default)]
    height: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Zoom {
    #[serde(default)]
    window: Option<String>,
    factor: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeChoice {
    theme: Option<ThemeName>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expression {
    #[serde(default)]
    window: Option<String>,
    expression: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Animations {
    enabled: bool,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum ThemeName {
    Light,
    Dark,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    rules: Vec<DialogRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Paths {
    paths: Vec<std::path::PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFailure {
    failure: Option<String>,
}

/// A failure of the credential store by the name a test gives it.
pub(super) fn key_store_error(name: &str) -> Option<KeyStoreError> {
    match name {
        "unreachable" => Some(KeyStoreError::Unreachable),
        "denied" => Some(KeyStoreError::Denied),
        "invalid-key" => Some(KeyStoreError::InvalidKey),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteChoice {
    server: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Gate {
    id: String,
    rules: Vec<GateRule>,
}

fn window_command(shell: &ShellApp, command: WindowCommand) -> Result<Value, String> {
    let (_, window) = window_of(shell, command.window.as_deref())?;
    match command.action {
        WindowAction::Minimize => window.minimize(),
        // A Wayland window cannot bring itself back, and gets no frames to draw until it is. Shown
        // anew it is an ordinary window again.
        WindowAction::Unminimize => window
            .unminimize()
            .and_then(|()| window.hide())
            .and_then(|()| window.show()),
        WindowAction::Maximize => window.maximize(),
        WindowAction::Unmaximize => window.unmaximize(),
        WindowAction::Focus => {
            emulate_focus(shell, Some(window.label()));
            window.set_focus()
        }
        WindowAction::Close => window.close(),
        WindowAction::Destroy => window.destroy(),
        WindowAction::Show => window.show(),
        WindowAction::Hide => window.hide(),
        WindowAction::Reload => window.reload(),
    }
    .map_err(failed)?;
    Ok(Value::Null)
}

fn emulate_focus(shell: &ShellApp, target: Option<&str>) -> Option<String> {
    // Only a window that is shown can have the focus.
    let shown = |label: &String| {
        shell
            .app
            .get_webview_window(label)
            .is_some_and(|window| window.is_visible().unwrap_or(false))
    };
    let open: Vec<String> = shell
        .registry
        .entries()
        .into_iter()
        .map(|entry| entry.label)
        .filter(shown)
        .collect();
    let mut history = crate::app::lock(&control().focus);
    super::focus::emulate(&shell.app, &mut history, &open, target)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowTarget {
    #[serde(default)]
    window: Option<String>,
}

fn set_bounds(shell: &ShellApp, bounds: &Bounds) -> Result<Value, String> {
    let (_, window) = window_of(shell, bounds.window.as_deref())?;
    match (bounds.width, bounds.height) {
        (Some(width), Some(height)) if width >= 1.0 && height >= 1.0 => {
            window.set_size(LogicalSize::new(width, height)).map_err(failed)?
        }
        (None, None) => {}
        _ => return Err("a size is a width and a height of at least 1".to_owned()),
    }
    match (bounds.x, bounds.y) {
        (Some(x), Some(y)) => window.set_position(LogicalPosition::new(x, y)).map_err(failed)?,
        (None, None) => {}
        _ => return Err("a position is an x and a y".to_owned()),
    }
    Ok(Value::Null)
}

/// The setting of the desktop that turns animations off, for this process alone.
#[cfg(target_os = "linux")]
fn set_animations(shell: &ShellApp, enabled: bool) -> Result<(), String> {
    use gtk::prelude::GtkSettingsExt;
    shell
        .app
        .run_on_main_thread(move || {
            if let Some(settings) = gtk::Settings::default() {
                settings.set_gtk_enable_animations(enabled);
            }
        })
        .map_err(failed)
}

#[cfg(not(target_os = "linux"))]
fn set_animations(_shell: &ShellApp, _enabled: bool) -> Result<(), String> {
    Err("the setting for animations is changed on Linux only".to_owned())
}

/// Asks the web view itself for the value of an expression, without WebDriver.
fn evaluate(shell: &ShellApp, request: &Expression) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        value: Value,
        error: Option<String>,
    }
    let (_, window) = window_of(shell, request.window.as_deref())?;
    let (done, answered) = std::sync::mpsc::channel();
    window
        .eval_with_callback(
            format!(
                "(() => {{ try {{ return {{ value: ({}) }}; }} catch (error) {{ return {{ error: String(error) }}; }} }})()",
                request.expression
            ),
            move |answer| {
                let _ = done.send(answer);
            },
        )
        .map_err(failed)?;
    let answer = answered
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "the page did not answer".to_owned())?;
    let answer: Answer = serde_json::from_str(&answer).map_err(|_| "the page did not run the expression".to_owned())?;
    match answer.error {
        Some(error) => Err(error),
        None => Ok(answer.value),
    }
}

/// Runs one command. Nothing here waits for the renderer but `window.evaluate`.
pub fn run(shell: &Arc<ShellApp>, command: &str, params: Value) -> Result<Value, String> {
    let control = control();
    match command {
        "app.info" => {
            parameters::<Nothing>(params)?;
            Ok(json!({
                "marker": MARKER,
                "pid": std::process::id(),
                "executable": std::env::current_exe().ok().map(|path| path.to_string_lossy().into_owned()),
                "arguments": std::env::args_os().map(|argument| argument.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                "profileDirectory": shell.profile.directory().to_string_lossy(),
                "development": shell.development,
                "quitting": shell.is_quitting(),
                "info": serde_json::to_value(&shell.info).map_err(failed)?,
            }))
        }
        "app.quit" => {
            parameters::<Nothing>(params)?;
            shell.request_quit();
            Ok(Value::Null)
        }
        // The two calls of `RunEvent::Opened` in `lib.rs`, which only macOS sends.
        "app.open-paths" => {
            let request: Paths = parameters(params)?;
            shell.open_requested_paths(request.paths);
            shell.focus_main_window();
            Ok(Value::Null)
        }
        "reset" => {
            parameters::<Nothing>(params)?;
            control.doubles.reset();
            control.gates.reset();
            control.route.reset();
            control.keys.fail_with(None);
            crate::app::lock(&control.focus).clear();
            crate::app::lock(&control.failures).clear();
            crate::app::lock(&control.window_commands).clear();
            Ok(Value::Null)
        }

        "windows.list" => {
            parameters::<Nothing>(params)?;
            Ok(shell
                .registry
                .entries()
                .iter()
                .map(|entry| describe(shell, entry))
                .collect())
        }
        "window.command" => window_command(shell, parameters(params)?),
        "window.commanded" => {
            parameters::<Nothing>(params)?;
            Ok(Value::Array(crate::app::lock(&control.window_commands).clone()))
        }
        "window.emulate-focus" => {
            let target: WindowTarget = parameters(params)?;
            Ok(json!(emulate_focus(shell, target.window.as_deref())))
        }
        "pointer.button" => {
            let event: super::pointer::ButtonEvent = parameters(params)?;
            let (_, window) = window_of(shell, event.window.as_deref())?;
            super::pointer::send(&window, &event)?;
            Ok(Value::Null)
        }
        "window.set-bounds" => set_bounds(shell, &parameters(params)?),
        // A narrow viewport is tested at sizes below the minimum of the window, as Playwright's
        // emulated viewport allowed under Electron.
        "window.lift-minimum-size" => {
            let target: WindowTarget = parameters(params)?;
            let (_, window) = window_of(shell, target.window.as_deref())?;
            window.set_min_size(None::<LogicalSize<f64>>).map_err(failed)?;
            Ok(Value::Null)
        }
        "window.set-zoom" => {
            let zoom: Zoom = parameters(params)?;
            if !(0.1..=10.0).contains(&zoom.factor) {
                return Err("the zoom factor is between 0.1 and 10".to_owned());
            }
            let (_, window) = window_of(shell, zoom.window.as_deref())?;
            window.set_zoom(zoom.factor).map_err(failed)?;
            Ok(Value::Null)
        }
        "window.set-theme" => {
            let choice: ThemeChoice = parameters(params)?;
            shell.app.set_theme(choice.theme.map(|theme| match theme {
                ThemeName::Light => Theme::Light,
                ThemeName::Dark => Theme::Dark,
            }));
            Ok(Value::Null)
        }
        "window.set-animations" => {
            let choice: Animations = parameters(params)?;
            set_animations(shell, choice.enabled)?;
            Ok(Value::Null)
        }
        "window.evaluate" => evaluate(shell, &parameters(params)?),
        "window.watch-requests" => {
            let target: WindowTarget = parameters(params)?;
            let (_, window) = window_of(shell, target.window.as_deref())?;
            super::requests::watch(&window)?;
            Ok(Value::Null)
        }
        "window.requests" => {
            let target: WindowTarget = parameters(params)?;
            let (entry, _) = window_of(shell, target.window.as_deref())?;
            Ok(json!(super::requests::take(&entry.label)))
        }
        "screen.work-areas" => {
            parameters::<Nothing>(params)?;
            serde_json::to_value(crate::window_state::work_areas(&shell.app)).map_err(failed)
        }

        "dialogs.script" => {
            let script: Script = parameters(params)?;
            control.doubles.add_rules(script.rules)?;
            Ok(Value::Null)
        }
        "ipc.failures" => {
            parameters::<Nothing>(params)?;
            Ok(Value::Array(crate::app::lock(&control.failures).clone()))
        }
        "dialogs.asked" => {
            parameters::<Nothing>(params)?;
            serde_json::to_value(control.doubles.asked()).map_err(failed)
        }
        "opened.list" => {
            parameters::<Nothing>(params)?;
            serde_json::to_value(control.doubles.opened()).map_err(failed)
        }
        "failures.set" => {
            let failures: Failures = parameters(params)?;
            control.doubles.set_failures(failures);
            Ok(Value::Null)
        }

        "clipboard.read" => {
            parameters::<Nothing>(params)?;
            tauri::async_runtime::block_on(crate::platform::read_clipboard_text(&shell.app))
                .map(Value::String)
                .map_err(failed)
        }
        // What another program receives: it asks for the text under one of these names.
        "clipboard.offered" => {
            parameters::<Nothing>(params)?;
            let mut offered = serde_json::Map::new();
            for target in crate::platform::TEXT_TARGETS {
                let text = tauri::async_runtime::block_on(crate::platform::read_clipboard_target(&shell.app, target))
                    .map_err(failed)?;
                offered.insert(target.to_owned(), json!(text));
            }
            Ok(Value::Object(offered))
        }
        "clipboard.write" => {
            let text: Text = parameters(params)?;
            tauri::async_runtime::block_on(crate::platform::write_clipboard_text(&shell.app, text.text))
                .map_err(failed)?;
            Ok(Value::Null)
        }
        "clipboard.uses" => {
            parameters::<Nothing>(params)?;
            let (reads, writes) = control.doubles.clipboard_uses();
            Ok(json!({ "reads": reads, "writes": writes }))
        }

        "secrets.state" => {
            parameters::<Nothing>(params)?;
            Ok(json!({
                "store": "memory",
                "hasKey": control.keys.key().is_some(),
                "loads": control.keys.load_count(),
                "stores": control.keys.store_count(),
            }))
        }
        "secrets.set-failure" => {
            let failure = match parameters::<KeyFailure>(params)?.failure {
                None => None,
                Some(name) => Some(key_store_error(&name).ok_or("no such failure of the credential store")?),
            };
            control.keys.fail_with(failure);
            Ok(Value::Null)
        }
        "secrets.forget" => {
            parameters::<Nothing>(params)?;
            control.keys.forget();
            Ok(Value::Null)
        }

        "http.route" => {
            let choice: RouteChoice = parameters(params)?;
            control.route.set(choice.server.as_deref())?;
            Ok(Value::Null)
        }
        "http.refused" => {
            parameters::<Nothing>(params)?;
            Ok(json!(control.route.refused()))
        }

        "gate.install" => {
            let gate: Gate = parameters(params)?;
            control.gates.install(gate.id, gate.rules)?;
            Ok(Value::Null)
        }
        "gate.pause" => {
            control.gates.pause(&parameters::<Id>(params)?.id)?;
            Ok(Value::Null)
        }
        "gate.release" => {
            control.gates.release(&parameters::<Id>(params)?.id);
            Ok(Value::Null)
        }
        "gate.dispose" => {
            control.gates.dispose(&parameters::<Id>(params)?.id);
            Ok(Value::Null)
        }
        "gate.entered" => Ok(json!(control.gates.entered(&parameters::<Id>(params)?.id))),

        other => Err(format!("unknown command: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_are_strict_and_may_be_left_out() {
        assert!(parameters::<Nothing>(Value::Null).is_ok());
        assert!(parameters::<Nothing>(json!({})).is_ok());
        assert!(parameters::<Nothing>(json!({ "window": "main" })).is_err());
        assert!(parameters::<Id>(json!({})).is_err());

        let command: WindowCommand = parameters(json!({ "action": "unmaximize" })).unwrap();
        assert!(matches!(command.action, WindowAction::Unmaximize) && command.window.is_none());
        assert!(parameters::<WindowCommand>(json!({ "action": "explode" })).is_err());
        assert!(parameters::<ThemeChoice>(json!({ "theme": null }))
            .unwrap()
            .theme
            .is_none());
        assert!(parameters::<KeyFailure>(json!({ "failure": null }))
            .unwrap()
            .failure
            .is_none());
        assert_eq!(key_store_error("invalid-key"), Some(KeyStoreError::InvalidKey));
        assert_eq!(key_store_error("broken"), None);
        assert!(parameters::<RouteChoice>(json!({ "server": null }))
            .unwrap()
            .server
            .is_none());
    }

    #[test]
    fn inspectors_are_named_as_the_contract_names_them() {
        assert_eq!(inspector_name(InspectorKind::CommitDetails), "commit-details");
        assert_eq!(inspector_name(InspectorKind::FileHistory), "file-history");
        assert_eq!(inspector_name(InspectorKind::Blame), "blame");
    }
}
