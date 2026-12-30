//! The backend's view of the desktop: events, native dialogs, the system browser and file manager,
//! and the clipboard.
//!
//! Everything here runs in Rust on the backend's behalf. None of it is reachable from a window
//! except through a contract channel whose handler decides to use it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use git_workbench_core::ipc::OwnerId;
use git_workbench_core::shell::{FileFilter, OpenDialog, SaveDialog, Shell};
use git_workbench_core::{Error, Result};
use serde_json::Value;
use tauri::{AppHandle, Emitter, EventTarget, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder, FilePath, MessageDialogButtons, MessageDialogKind};
use tokio::sync::oneshot;

use crate::registry::WindowRegistry;
use crate::security::external_url;

/// A native message box with one or two buttons.
pub struct Message<'a> {
    pub title: &'a str,
    pub message: &'a str,
    pub detail: &'a str,
    /// The button that confirms, and the one that declines when the box asks a question.
    pub buttons: MessageButtons<'a>,
}

pub enum MessageButtons<'a> {
    Acknowledge,
    Choice { confirm: &'a str, decline: &'a str },
}

pub struct DesktopShell {
    app: AppHandle,
    registry: Arc<WindowRegistry>,
}

impl DesktopShell {
    pub fn new(app: AppHandle, registry: Arc<WindowRegistry>) -> Self {
        Self { app, registry }
    }

    /// The native window of a registered window.
    pub fn window(&self, owner_id: OwnerId) -> Option<WebviewWindow> {
        let label = self.registry.label_of(owner_id)?;
        self.app.get_webview_window(&label)
    }

    /// Shows an error box attached to the window. The answer is `true` when the confirming button
    /// was chosen. A window that is gone answers `false` without showing anything.
    pub async fn show_error(&self, owner_id: OwnerId, message: Message<'_>) -> bool {
        let Some(window) = self.window(owner_id) else {
            return false;
        };
        #[cfg(feature = "e2e")]
        if let Some(answer) = crate::e2e::message_box(owner_id, &message) {
            return answer;
        }
        let buttons = match message.buttons {
            MessageButtons::Acknowledge => MessageDialogButtons::Ok,
            MessageButtons::Choice { confirm, decline } => {
                MessageDialogButtons::OkCancelCustom(confirm.to_owned(), decline.to_owned())
            }
        };
        let (answer, chosen) = oneshot::channel();
        self.app
            .dialog()
            .message(if message.detail.is_empty() {
                message.message.to_owned()
            } else {
                format!("{}\n\n{}", message.message, message.detail)
            })
            .title(message.title)
            .kind(MessageDialogKind::Error)
            .parent(&window)
            .buttons(buttons)
            .show(move |confirmed| {
                let _ = answer.send(confirmed);
            });
        chosen.await.unwrap_or(false)
    }

    fn file_dialog(
        &self,
        window: &WebviewWindow,
        title: Option<String>,
        filters: &[FileFilter],
    ) -> FileDialogBuilder<tauri::Wry> {
        let mut builder = self.app.dialog().file().set_parent(window);
        if let Some(title) = title {
            builder = builder.set_title(title);
        }
        // A lone "every file" filter is the same as no filter, and the native dialogs would turn
        // `*` into the pattern `*.*`, which hides files without an extension.
        let unfiltered = filters
            .iter()
            .all(|filter| filter.extensions.iter().any(|extension| extension == "*"));
        if !unfiltered {
            for filter in filters {
                let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
                builder = builder.add_filter(&filter.name, &extensions);
            }
        }
        builder
    }
}

/// Starts a dialog that opens something in the directory `default_path`, or with that file named.
fn open_at(builder: FileDialogBuilder<tauri::Wry>, default_path: Option<PathBuf>) -> FileDialogBuilder<tauri::Wry> {
    match default_path {
        Some(path) if path.is_dir() => builder.set_directory(path),
        path => suggest(builder, path),
    }
}

/// Starts a dialog with the file `path` suggested. Nothing is looked up: a bare name is not a
/// place, also when the directory this process runs in has a folder of that name.
fn suggest(mut builder: FileDialogBuilder<tauri::Wry>, path: Option<PathBuf>) -> FileDialogBuilder<tauri::Wry> {
    let (directory, name) = path.as_deref().map(directory_and_name).unwrap_or_default();
    if let Some(directory) = directory {
        builder = builder.set_directory(directory);
    }
    if let Some(name) = name {
        builder = builder.set_file_name(name);
    }
    builder
}

fn directory_and_name(path: &Path) -> (Option<&Path>, Option<String>) {
    (
        path.parent().filter(|parent| !parent.as_os_str().is_empty()),
        path.file_name().map(|name| name.to_string_lossy().into_owned()),
    )
}

fn chosen_path(path: FilePath) -> Result<PathBuf> {
    path.into_path()
        .map_err(|error| Error::internal(format!("The dialog returned something that is not a path: {error}")))
}

fn dismissed(_: oneshot::error::RecvError) -> Error {
    Error::internal("The dialog closed without an answer.")
}

#[async_trait]
impl Shell for DesktopShell {
    fn emit(&self, owner_id: OwnerId, channel: &'static str, payload: Value) {
        // Nothing is sent to a window that is gone or that shows anything but the application.
        // The registry knows both without asking the window, so emitting never waits for the
        // main thread.
        let Some(label) = self.registry.event_target(owner_id) else {
            return;
        };
        // Addressed to this one window: no other window's listeners match the target.
        let _ = self.app.emit_to(EventTarget::webview_window(label), channel, payload);
    }

    fn main_windows(&self) -> Vec<OwnerId> {
        self.registry.main_windows()
    }

    async fn pick_paths(&self, owner_id: OwnerId, dialog: OpenDialog) -> Result<Vec<PathBuf>> {
        // A window that closed has nothing to attach a dialog to; that counts as cancelling.
        let Some(window) = self.window(owner_id) else {
            return Ok(Vec::new());
        };
        #[cfg(feature = "e2e")]
        if let Some(answer) = crate::e2e::open_dialog(owner_id, &dialog) {
            return answer;
        }
        let mut builder = open_at(
            self.file_dialog(&window, dialog.title, &dialog.filters),
            dialog.default_path,
        );
        if dialog.create_directories {
            builder = builder.set_can_create_directories(true);
        }
        let (answer, chosen) = oneshot::channel::<Vec<FilePath>>();
        let one = |answer: oneshot::Sender<Vec<FilePath>>| {
            move |path: Option<FilePath>| {
                let _ = answer.send(path.into_iter().collect());
            }
        };
        let many = |answer: oneshot::Sender<Vec<FilePath>>| {
            move |paths: Option<Vec<FilePath>>| {
                let _ = answer.send(paths.unwrap_or_default());
            }
        };
        match (dialog.directories, dialog.multiple) {
            (true, true) => builder.pick_folders(many(answer)),
            (true, false) => builder.pick_folder(one(answer)),
            (false, true) => builder.pick_files(many(answer)),
            (false, false) => builder.pick_file(one(answer)),
        }
        let paths = chosen.await.map_err(dismissed)?;
        if !self.registry.contains(owner_id) {
            return Ok(Vec::new());
        }
        paths.into_iter().map(chosen_path).collect()
    }

    async fn pick_save_path(&self, owner_id: OwnerId, dialog: SaveDialog) -> Result<Option<PathBuf>> {
        let Some(window) = self.window(owner_id) else {
            return Ok(None);
        };
        #[cfg(feature = "e2e")]
        if let Some(answer) = crate::e2e::save_dialog(owner_id, &dialog) {
            return answer;
        }
        let builder = suggest(
            self.file_dialog(&window, dialog.title, &dialog.filters),
            dialog.default_path,
        );
        let (answer, chosen) = oneshot::channel();
        builder.save_file(move |path| {
            let _ = answer.send(path);
        });
        let path = chosen.await.map_err(dismissed)?;
        if !self.registry.contains(owner_id) {
            return Ok(None);
        }
        path.map(chosen_path).transpose()
    }

    async fn open_external(&self, url: &str) -> Result<()> {
        // Checked here as well as by callers: nothing but a web link ever reaches the system.
        let url = external_url(url)?;
        #[cfg(feature = "e2e")]
        if let Some(answer) = crate::e2e::open_external(url.as_str()) {
            return answer;
        }
        let opened = tokio::task::spawn_blocking(move || open::that_detached(url.as_str())).await;
        match opened {
            Ok(Ok(())) => Ok(()),
            _ => Err(Error::unavailable("The system browser could not be opened.")),
        }
    }

    async fn open_path(&self, path: &Path) -> Result<()> {
        #[cfg(feature = "e2e")]
        if let Some(answer) = crate::e2e::open_path(path) {
            return answer;
        }
        let directory = path.to_path_buf();
        let opened = tokio::task::spawn_blocking(move || {
            if !directory.is_absolute() || !directory.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "The path is not an existing directory.",
                ));
            }
            open::that_detached(&directory)
        })
        .await;
        match opened {
            Ok(Ok(())) => Ok(()),
            _ => Err(Error::operation_failed("The folder could not be opened.")),
        }
    }

    async fn read_clipboard_text(&self) -> Result<String> {
        #[cfg(feature = "e2e")]
        crate::e2e::clipboard_access(crate::e2e::ClipboardAccess::Read)?;
        crate::platform::read_clipboard_text(&self.app).await
    }

    async fn write_clipboard_text(&self, text: &str) -> Result<()> {
        #[cfg(feature = "e2e")]
        crate::e2e::clipboard_access(crate::e2e::ClipboardAccess::Write)?;
        crate::platform::write_clipboard_text(&self.app, text.to_owned()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_dialog_suggests_the_name_whatever_folders_exist() {
        // Tests run in the folder of the package, which has a folder `src`.
        assert!(Path::new("src").is_dir());
        assert_eq!(directory_and_name(Path::new("src")), (None, Some("src".to_owned())));
        let folder = std::env::current_dir().unwrap();
        assert_eq!(
            directory_and_name(&folder.join("src")),
            (Some(folder.as_path()), Some("src".to_owned()))
        );
    }
}
