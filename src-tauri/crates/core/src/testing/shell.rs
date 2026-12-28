//! A scripted desktop shell for tests.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::shell::{OpenDialog, SaveDialog, Shell};

/// Records what the backend asked the shell to do and answers dialogs from queued replies.
///
/// A dialog with no queued reply is cancelled, like a user who closes it.
#[derive(Default)]
pub struct FakeShell {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    main_windows: Vec<OwnerId>,
    events: Vec<(OwnerId, &'static str, Value)>,
    open_replies: VecDeque<Vec<PathBuf>>,
    save_replies: VecDeque<Option<PathBuf>>,
    open_dialogs: Vec<(OwnerId, OpenDialog)>,
    save_dialogs: Vec<(OwnerId, SaveDialog)>,
    opened_urls: Vec<String>,
    opened_paths: Vec<PathBuf>,
    clipboard: String,
}

impl FakeShell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_main_windows(owners: &[OwnerId]) -> Self {
        let shell = Self::default();
        shell.state().main_windows = owners.to_vec();
        shell
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_main_windows(&self, owners: &[OwnerId]) {
        self.state().main_windows = owners.to_vec();
    }

    /// Queues the answer to the next open dialog.
    pub fn reply_open(&self, paths: Vec<PathBuf>) {
        self.state().open_replies.push_back(paths);
    }

    /// Queues the answer to the next save dialog.
    pub fn reply_save(&self, path: Option<PathBuf>) {
        self.state().save_replies.push_back(path);
    }

    pub fn set_clipboard(&self, text: &str) {
        self.state().clipboard = text.to_owned();
    }

    pub fn clipboard(&self) -> String {
        self.state().clipboard.clone()
    }

    /// Every event emitted so far, oldest first.
    pub fn events(&self) -> Vec<(OwnerId, &'static str, Value)> {
        self.state().events.clone()
    }

    /// The payloads of one channel's events for one window.
    pub fn events_for(&self, owner_id: OwnerId, channel: &str) -> Vec<Value> {
        self.state()
            .events
            .iter()
            .filter(|(owner, name, _)| *owner == owner_id && *name == channel)
            .map(|(_, _, payload)| payload.clone())
            .collect()
    }

    pub fn clear_events(&self) {
        self.state().events.clear();
    }

    pub fn open_dialogs(&self) -> Vec<(OwnerId, OpenDialog)> {
        self.state().open_dialogs.clone()
    }

    pub fn save_dialogs(&self) -> Vec<(OwnerId, SaveDialog)> {
        self.state().save_dialogs.clone()
    }

    pub fn opened_urls(&self) -> Vec<String> {
        self.state().opened_urls.clone()
    }

    pub fn opened_paths(&self) -> Vec<PathBuf> {
        self.state().opened_paths.clone()
    }
}

#[async_trait]
impl Shell for FakeShell {
    fn emit(&self, owner_id: OwnerId, channel: &'static str, payload: Value) {
        self.state().events.push((owner_id, channel, payload));
    }

    fn main_windows(&self) -> Vec<OwnerId> {
        self.state().main_windows.clone()
    }

    async fn pick_paths(&self, owner_id: OwnerId, dialog: OpenDialog) -> Result<Vec<PathBuf>> {
        let mut state = self.state();
        state.open_dialogs.push((owner_id, dialog));
        Ok(state.open_replies.pop_front().unwrap_or_default())
    }

    async fn pick_save_path(&self, owner_id: OwnerId, dialog: SaveDialog) -> Result<Option<PathBuf>> {
        let mut state = self.state();
        state.save_dialogs.push((owner_id, dialog));
        Ok(state.save_replies.pop_front().flatten())
    }

    async fn open_external(&self, url: &str) -> Result<()> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(Error::invalid_request("Only web addresses can be opened."));
        }
        self.state().opened_urls.push(url.to_owned());
        Ok(())
    }

    async fn open_path(&self, path: &Path) -> Result<()> {
        self.state().opened_paths.push(path.to_owned());
        Ok(())
    }

    async fn read_clipboard_text(&self) -> Result<String> {
        Ok(self.state().clipboard.clone())
    }

    async fn write_clipboard_text(&self, text: &str) -> Result<()> {
        self.state().clipboard = text.to_owned();
        Ok(())
    }
}
