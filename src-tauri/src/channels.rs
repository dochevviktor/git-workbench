//! The contract channels the shell answers itself: everything that is about a window, the
//! clipboard or the application as a program rather than about repositories.
//!
//! Every other channel is registered by the backend into the same router (see `connect.rs`). The
//! router panics at startup when a channel is registered twice, so the two lists cannot overlap
//! unnoticed.

use std::future::Future;
use std::sync::Arc;

use git_workbench_core::ipc::validate::{max_len, Validate, Validation};
use git_workbench_core::ipc::{channels, Caller, InspectorKind, Router};
use git_workbench_core::shell::Shell;
use git_workbench_core::stores::named_workspaces::WorkspaceOpen;
use git_workbench_core::{Error, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::WebviewWindow;

use crate::app::ShellApp;
use crate::backend::{BlameRequest, CommitDetailsRequest, FileHistoryRequest, InspectorRequest};
use crate::platform::{self, EditAction};
use crate::profile::Platform;
use crate::windows::WindowState;
use crate::zoom::ZoomCommand;

/// The channels registered here, in contract order.
pub const SHELL_CHANNELS: [&str; 12] = [
    channels::WORKSPACE_OPEN,
    channels::APP_GET_INFO,
    channels::WINDOW_GET_STATE,
    channels::WINDOW_COMMAND,
    channels::EDIT_COMMAND,
    channels::CLIPBOARD_WRITE_TEXT,
    channels::REPOSITORY_OPEN_COMMIT_DETAILS,
    channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
    channels::REPOSITORY_OPEN_FILE_HISTORY,
    channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT,
    channels::REPOSITORY_OPEN_BLAME,
    channels::REPOSITORY_GET_BLAME_CONTEXT,
];

/// The longest text `clipboard:write-text` accepts, in Unicode code points, as the renderer's
/// schema counts (`z.string().max`).
const MAX_CLIPBOARD_TEXT: usize = 1_048_576;

/// The application's name as the user sees it.
pub const APPLICATION_NAME: &str = "Git Workbench";

/// `appInfoSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppInfo {
    pub name: &'static str,
    pub version: String,
    pub platform: &'static str,
    pub mode: &'static str,
    pub versions: Versions,
}

/// What the application runs on: the desktop runtime and the engine that draws its windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Versions {
    pub shell: Component,
    pub webview: Component,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Component {
    pub name: &'static str,
    pub version: String,
}

/// A name or version as the contract bounds it: one to sixty-four characters.
fn bounded(text: &str) -> String {
    let text: String = text.trim().chars().take(64).collect();
    if text.is_empty() {
        "unknown".to_owned()
    } else {
        text
    }
}

pub fn app_info(version: &str, development: bool, platform: Platform, webview: (&'static str, &str)) -> AppInfo {
    AppInfo {
        name: APPLICATION_NAME,
        version: version.to_owned(),
        platform: platform.contract_name(),
        mode: if development { "development" } else { "production" },
        versions: Versions {
            shell: Component {
                name: "Tauri",
                version: bounded(tauri::VERSION),
            },
            webview: Component {
                name: webview.0,
                version: bounded(webview.1),
            },
        },
    }
}

/// `windowCommandSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowCommand {
    pub action: WindowAction,
}

impl Validate for WindowCommand {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "e2e", derive(Serialize))]
pub enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
    ToggleFullScreen,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    Reload,
    ToggleDeveloperTools,
    Quit,
}

/// `editCommandSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditCommand {
    pub action: EditAction,
}

impl Validate for EditCommand {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

/// `clipboardTextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardText {
    pub text: String,
}

impl Validate for ClipboardText {
    fn validate(&self) -> Validation {
        max_len(&self.text, MAX_CLIPBOARD_TEXT, "clipboard text")
    }
}

fn window_failed(error: tauri::Error) -> Error {
    Error::internal(format!("The window did not carry out the command: {error}"))
}

/// Reloading and the developer tools belong to development builds only.
fn require_development(shell: &ShellApp) -> Result<()> {
    if shell.development {
        Ok(())
    } else {
        Err(Error::forbidden(
            "That command is only available in development builds.",
        ))
    }
}

#[cfg(debug_assertions)]
fn toggle_developer_tools(window: &WebviewWindow) -> Result<()> {
    if window.is_devtools_open() {
        window.close_devtools();
    } else {
        window.open_devtools();
    }
    Ok(())
}

/// The web view's inspector is compiled into debug builds only.
#[cfg(not(debug_assertions))]
fn toggle_developer_tools(_window: &WebviewWindow) -> Result<()> {
    Err(Error::unavailable("The developer tools are not part of this build."))
}

/// Carries out a `window:command` for the window `caller`. The native menu of macOS uses it too.
pub fn window_command(shell: &Arc<ShellApp>, caller: Caller, action: WindowAction) -> Result<()> {
    let window = shell.request_window(caller)?;
    match action {
        WindowAction::Minimize => window.minimize().map_err(window_failed)?,
        WindowAction::ToggleMaximize => {
            if window.is_maximized().map_err(window_failed)? {
                window.unmaximize().map_err(window_failed)?;
            } else {
                window.maximize().map_err(window_failed)?;
            }
        }
        // The request is answered before the window that sent it goes away.
        WindowAction::Close => shell.close_after_response(caller.owner_id),
        WindowAction::ToggleFullScreen => {
            let full_screen = window.is_fullscreen().map_err(window_failed)?;
            window.set_fullscreen(!full_screen).map_err(window_failed)?;
        }
        WindowAction::ZoomIn => shell.zoom(caller, ZoomCommand::In),
        WindowAction::ZoomOut => shell.zoom(caller, ZoomCommand::Out),
        WindowAction::ResetZoom => shell.zoom(caller, ZoomCommand::Reset),
        WindowAction::Reload => {
            require_development(shell)?;
            shell.reload_after_response(caller.owner_id);
        }
        WindowAction::ToggleDeveloperTools => {
            require_development(shell)?;
            toggle_developer_tools(&window)?;
        }
        WindowAction::Quit => shell.quit_after_response(),
    }
    #[cfg(feature = "e2e")]
    crate::e2e::window_commanded(window.label(), action);
    Ok(())
}

/// The context an inspector window was opened with, for the window itself and no other.
fn inspector_context(shell: &ShellApp, caller: Caller, kind: InspectorKind, refusal: &'static str) -> Result<Value> {
    shell
        .registry
        .inspector_context(caller.owner_id, kind)
        .ok_or_else(|| Error::forbidden(refusal))
}

fn route<Input, Output, Handle, Fut>(router: &mut Router, shell: &Arc<ShellApp>, channel: &'static str, handle: Handle)
where
    Input: DeserializeOwned + Validate + Send + 'static,
    Output: Serialize + 'static,
    Handle: Fn(Arc<ShellApp>, Caller, Input) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Output>> + Send + 'static,
{
    let shell = Arc::clone(shell);
    router.register(channel, move |caller, input| handle(Arc::clone(&shell), caller, input));
}

/// Registers the handlers of [`SHELL_CHANNELS`].
pub fn register(router: &mut Router, shell: &Arc<ShellApp>) {
    route(
        router,
        shell,
        channels::APP_GET_INFO,
        |shell, _caller, (): ()| async move { Ok(shell.info.clone()) },
    );
    route(
        router,
        shell,
        channels::WINDOW_GET_STATE,
        |shell, caller, (): ()| async move { Ok(WindowState::of(&shell.request_window(caller)?)) },
    );
    route(
        router,
        shell,
        channels::WINDOW_COMMAND,
        |shell, caller, command: WindowCommand| async move { window_command(&shell, caller, command.action) },
    );
    route(
        router,
        shell,
        channels::EDIT_COMMAND,
        |shell, caller, command: EditCommand| async move {
            let window = shell.request_window(caller)?;
            platform::edit(&shell.app, &window, command.action).await
        },
    );
    route(
        router,
        shell,
        channels::CLIPBOARD_WRITE_TEXT,
        |shell, _caller, request: ClipboardText| async move { shell.desktop.write_clipboard_text(&request.text).await },
    );
    // The command holds the workspace queue for this channel (see `ipc.rs`).
    route(
        router,
        shell,
        channels::WORKSPACE_OPEN,
        |shell, caller, request: WorkspaceOpen| async move {
            shell
                .open_workspace(caller.owner_id, &request.id, request.new_window)
                .await
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_OPEN_COMMIT_DETAILS,
        |shell, caller, request: CommitDetailsRequest| async move {
            shell
                .open_inspector(caller.owner_id, InspectorRequest::CommitDetails(request))
                .await
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_OPEN_FILE_HISTORY,
        |shell, caller, request: FileHistoryRequest| async move {
            shell
                .open_inspector(caller.owner_id, InspectorRequest::FileHistory(request))
                .await
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_OPEN_BLAME,
        |shell, caller, request: BlameRequest| async move {
            shell
                .open_inspector(caller.owner_id, InspectorRequest::Blame(request))
                .await
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
        |shell, caller, (): ()| async move {
            inspector_context(
                &shell,
                caller,
                InspectorKind::CommitDetails,
                "This window is not a commit inspector.",
            )
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT,
        |shell, caller, (): ()| async move {
            inspector_context(
                &shell,
                caller,
                InspectorKind::FileHistory,
                "This window is not a file-history inspector.",
            )
        },
    );
    route(
        router,
        shell,
        channels::REPOSITORY_GET_BLAME_CONTEXT,
        |shell, caller, (): ()| async move {
            inspector_context(
                &shell,
                caller,
                InspectorKind::Blame,
                "This window is not a blame inspector.",
            )
        },
    );
    debug_assert!(
        SHELL_CHANNELS.iter().all(|channel| router.has(channel)),
        "every channel the shell lists has its handler"
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_shell_channels_are_contract_channels_named_once() {
        for (index, channel) in SHELL_CHANNELS.iter().enumerate() {
            assert!(channels::REQUESTS.contains(channel), "{channel}");
            assert!(!SHELL_CHANNELS[..index].contains(channel), "{channel} is listed twice");
        }
    }

    #[test]
    fn the_application_reports_what_it_runs_on() {
        let info = app_info("1.0.0", false, Platform::Linux, ("WebKitGTK", "2.54.3"));
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            json!({
                "name": "Git Workbench",
                "version": "1.0.0",
                "platform": "linux",
                "mode": "production",
                "versions": {
                    "shell": { "name": "Tauri", "version": tauri::VERSION },
                    "webview": { "name": "WebKitGTK", "version": "2.54.3" },
                },
            })
        );
        let development = app_info("1.0.0", true, Platform::Windows, ("WebView2", ""));
        assert_eq!((development.mode, development.platform), ("development", "win32"));
        // The contract wants one to sixty-four characters, whatever the system answers.
        assert_eq!(development.versions.webview.version, "unknown");
        let long = app_info("1.0.0", true, Platform::MacOs, ("WKWebView", &"9".repeat(200)));
        assert_eq!(long.versions.webview.version.len(), 64);
        assert_eq!(long.platform, "darwin");
    }

    #[test]
    fn window_commands_use_the_contract_names_and_nothing_else() {
        let parse = |value: Value| {
            serde_json::from_value::<WindowCommand>(value)
                .ok()
                .map(|command| command.action)
        };
        let actions = [
            ("minimize", WindowAction::Minimize),
            ("toggle-maximize", WindowAction::ToggleMaximize),
            ("close", WindowAction::Close),
            ("toggle-full-screen", WindowAction::ToggleFullScreen),
            ("zoom-in", WindowAction::ZoomIn),
            ("zoom-out", WindowAction::ZoomOut),
            ("reset-zoom", WindowAction::ResetZoom),
            ("reload", WindowAction::Reload),
            ("toggle-developer-tools", WindowAction::ToggleDeveloperTools),
            ("quit", WindowAction::Quit),
        ];
        for (name, action) in actions {
            assert_eq!(parse(json!({ "action": name })), Some(action), "{name}");
        }
        assert_eq!(parse(json!({ "action": "maximize" })), None);
        assert_eq!(parse(json!({ "action": "close", "force": true })), None);
        assert_eq!(parse(json!({})), None);
    }

    #[test]
    fn edit_commands_and_clipboard_text_are_strict() {
        let edit = |value: Value| {
            serde_json::from_value::<EditCommand>(value)
                .ok()
                .map(|command| command.action)
        };
        assert_eq!(edit(json!({ "action": "select-all" })), Some(EditAction::SelectAll));
        assert_eq!(edit(json!({ "action": "paste", "text": "x" })), None);

        let text = |value: Value| {
            let request: ClipboardText = serde_json::from_value(value).ok()?;
            request.validate().ok()?;
            Some(request.text)
        };
        assert_eq!(text(json!({ "text": "" })).as_deref(), Some(""));
        assert!(text(json!({ "text": "a".repeat(MAX_CLIPBOARD_TEXT) })).is_some());
        assert_eq!(text(json!({ "text": "a".repeat(MAX_CLIPBOARD_TEXT + 1) })), None);
        // The limit counts code points, as the renderer's schema does: an emoji is one, not two.
        assert!(text(json!({ "text": "😀".repeat(MAX_CLIPBOARD_TEXT / 2 + 1) })).is_some());
        assert_eq!(text(json!({ "text": "😀".repeat(MAX_CLIPBOARD_TEXT + 1) })), None);
        assert_eq!(text(json!({ "text": 1 })), None);
        assert_eq!(text(json!({ "text": "a", "html": "<b>a</b>" })), None);
    }
}
