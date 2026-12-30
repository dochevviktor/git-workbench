//! What the backend needs from the desktop shell.
//!
//! Handlers that open a native dialog, hand a URL to the system, touch the clipboard or notify a
//! window do it through this trait. The shell crate implements it with real windows; tests use
//! [`crate::testing::FakeShell`]. The backend never holds a window handle.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::Result;
use crate::ipc::OwnerId;

/// One entry of a file dialog's type filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    /// Extensions without the dot, such as `patch`. `*` matches every file.
    pub extensions: Vec<String>,
}

impl FileFilter {
    pub fn new(name: &str, extensions: &[&str]) -> Self {
        Self {
            name: name.to_owned(),
            extensions: extensions.iter().map(|extension| (*extension).to_owned()).collect(),
        }
    }
}

/// A request to choose existing files or directories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenDialog {
    pub title: Option<String>,
    pub default_path: Option<PathBuf>,
    pub filters: Vec<FileFilter>,
    /// Choose directories instead of files.
    pub directories: bool,
    pub multiple: bool,
    /// Let the user create a directory from the dialog.
    pub create_directories: bool,
}

/// A request to choose where a new file is written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SaveDialog {
    pub title: Option<String>,
    /// The suggested file name, with the directory to start in if there is one.
    pub default_path: Option<PathBuf>,
    pub filters: Vec<FileFilter>,
}

#[async_trait]
pub trait Shell: Send + Sync + 'static {
    /// Delivers one contract event to one window. A window that has closed is ignored.
    fn emit(&self, owner_id: OwnerId, channel: &'static str, payload: Value);

    /// The main (repository) windows that are open, for events every one of them receives.
    fn main_windows(&self) -> Vec<OwnerId>;

    /// Shows a dialog attached to the window. An empty result means the user cancelled.
    async fn pick_paths(&self, owner_id: OwnerId, dialog: OpenDialog) -> Result<Vec<PathBuf>>;

    /// `None` means the user cancelled.
    async fn pick_save_path(&self, owner_id: OwnerId, dialog: SaveDialog) -> Result<Option<PathBuf>>;

    /// Opens an `http:` or `https:` URL in the user's browser. Implementations refuse every other
    /// scheme; callers still validate what they pass.
    async fn open_external(&self, url: &str) -> Result<()>;

    /// Opens a directory in the system file manager.
    async fn open_path(&self, path: &Path) -> Result<()>;

    async fn read_clipboard_text(&self) -> Result<String>;

    async fn write_clipboard_text(&self, text: &str) -> Result<()>;
}

pub type SharedShell = Arc<dyn Shell>;

/// Emits `channel` to every open main window.
pub fn emit_to_main_windows(shell: &dyn Shell, channel: &'static str, payload: &Value) {
    for owner_id in shell.main_windows() {
        shell.emit(owner_id, channel, payload.clone());
    }
}
