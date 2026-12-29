//! Test control for the end-to-end suite. Compiled only with the cargo feature `e2e`.
//!
//! A build with this feature is a test double of the desktop, not the application:
//!
//! - native dialogs are never shown. A file picker or a message box is answered from a script the
//!   test sent, and what was asked is recorded. Without a matching script a picker is cancelled
//!   and a message box is declined;
//! - nothing is handed to the system. "Open in the browser" and "reveal in the file manager" are
//!   recorded and answered as if they had worked;
//! - the key that seals stored credentials is kept in memory. The system's credential store is
//!   never constructed (`services.rs`);
//! - backend HTTP is confined to loopback (`http.rs`);
//! - the keyboard focus of a window is emulated (`focus.rs`), because the headless compositor of
//!   the suite has no keyboard to give it;
//! - the right and middle mouse buttons are worked here (`pointer.rs`), because the WebDriver
//!   server of WebKitGTK cannot release them.
//!
//! The test reaches all of it through one connection (`channel.rs`) that the application opens
//! itself, to a loopback listener of the test, named in the environment together with a random
//! token. No port is opened by the application, no IPC channel and no Tauri command is added, and
//! the capability file is the same: a window has no way to this module.
//!
//! The feature cannot be built in release mode (below), so a bundle cannot contain it; a build
//! that has it says so on standard error before anything else ([`announce`]). Whether a binary
//! has it can be checked from outside: only such a binary contains the text of [`MARKER`].
//!
//! ```text
//! grep -a -c git-workbench-e2e-control <binary>      # 0 for anything that may be shipped
//! ```

#[cfg(not(debug_assertions))]
compile_error!(
    "the `e2e` feature is the end-to-end test control channel; it cannot be built in release mode or bundled"
);

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use git_workbench_core::hosting::secrets::{KeyProvider, MemoryKeyProvider};
use git_workbench_core::http::SharedHttp;
use git_workbench_core::ipc::OwnerId;
use git_workbench_core::shell::{OpenDialog, SaveDialog};
use git_workbench_core::Result;

use crate::app::ShellApp;
use crate::shell::Message;

mod channel;
mod commands;
mod doubles;
mod focus;
mod pointer;
mod requests;
pub use doubles::ClipboardAccess;
pub mod gate;
mod http;

/// The text only a build with this feature contains. It starts the notice on standard error and
/// the greeting of the control connection.
pub const MARKER: &str = "git-workbench-e2e-control";

/// `127.0.0.1:<port>` of the test's listener.
const CONTROL_VARIABLE: &str = "GIT_WORKBENCH_E2E_CONTROL";
/// The token the application presents to that listener.
const TOKEN_VARIABLE: &str = "GIT_WORKBENCH_E2E_TOKEN";
/// Optional: the key of the memory-backed credential encryption (base64 of 32 bytes), so that a
/// second launch on the same profile can read what the first one stored.
const SECRET_KEY_VARIABLE: &str = "GIT_WORKBENCH_E2E_SECRET_KEY";
/// Optional: how the credential store fails from the start (`unreachable`, `denied`,
/// `invalid-key`). The first window asks for the store before a command of the test could arrive.
const SECRET_FAILURE_VARIABLE: &str = "GIT_WORKBENCH_E2E_SECRET_FAILURE";

/// Where the test listens and what proves to it that this is the process it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub address: std::net::SocketAddr,
    pub token: String,
}

/// Reads the endpoint from the two variables. Only a loopback address is ever dialled.
pub(crate) fn endpoint(
    address: Option<String>,
    token: Option<String>,
) -> std::result::Result<Option<Endpoint>, String> {
    let (address, token) = match (address, token) {
        (None, None) => return Ok(None),
        (Some(address), Some(token)) => (address, token),
        _ => {
            return Err(format!(
                "{CONTROL_VARIABLE} and {TOKEN_VARIABLE} are set together or not at all"
            ))
        }
    };
    let address: std::net::SocketAddr = address
        .parse()
        .map_err(|_| format!("{CONTROL_VARIABLE} is not an address and a port"))?;
    if !address.ip().is_loopback() {
        return Err(format!("{CONTROL_VARIABLE} is not a loopback address"));
    }
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{TOKEN_VARIABLE} is not a token"));
    }
    Ok(Some(Endpoint { address, token }))
}

/// Everything the test can script or read.
pub(crate) struct Control {
    endpoint: Mutex<Option<Endpoint>>,
    pub doubles: doubles::Doubles,
    pub gates: gate::Gates,
    pub route: http::Route,
    pub keys: Arc<MemoryKeyProvider>,
    /// The windows that had the emulated keyboard focus, the current one last.
    pub focus: Mutex<Vec<String>>,
    /// The requests of the renderer that were answered with an error: channel and error.
    pub failures: Mutex<Vec<serde_json::Value>>,
    /// The commands of the renderer its windows carried out: window and action.
    pub window_commands: Mutex<Vec<serde_json::Value>>,
    /// The windows whose requests are recorded, and the requests not yet read: window and address.
    pub watched: Mutex<HashSet<String>>,
    pub requests: Mutex<Vec<(String, String)>>,
}

impl Control {
    fn new(endpoint: Option<Endpoint>, key: Option<String>) -> Self {
        Self {
            endpoint: Mutex::new(endpoint),
            doubles: doubles::Doubles::default(),
            gates: gate::Gates::default(),
            route: http::Route::default(),
            keys: Arc::new(key.map_or_else(MemoryKeyProvider::new, MemoryKeyProvider::with_key)),
            focus: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            window_commands: Mutex::new(Vec::new()),
            watched: Mutex::new(HashSet::new()),
            requests: Mutex::new(Vec::new()),
        }
    }
}

static CONTROL: OnceLock<Control> = OnceLock::new();

/// The control state. Before [`announce`] ran (unit tests, a helper run) it is one without a
/// connection.
pub(crate) fn control() -> &'static Control {
    CONTROL.get_or_init(|| Control::new(None, None))
}

fn refuse_to_start(reason: &str) -> ! {
    eprintln!("{MARKER}: {reason}");
    std::process::exit(70);
}

/// Says that this is a test build and takes the control variables out of the environment, so
/// that no program the application starts (Git, a hook, a terminal) inherits them. Called first
/// in `run_with`, while the process has one thread.
pub fn announce() {
    eprintln!(
        "{MARKER}: this build contains the end-to-end test control channel. Native dialogs, opening \
         things with the system and the system credential store are replaced by test doubles. It is \
         not the application and must not be distributed."
    );
    let take = |name: &str| {
        let value = std::env::var(name).ok();
        std::env::remove_var(name);
        value
    };
    let endpoint = match endpoint(take(CONTROL_VARIABLE), take(TOKEN_VARIABLE)) {
        Ok(endpoint) => endpoint,
        Err(reason) => refuse_to_start(&reason),
    };
    let key = take(SECRET_KEY_VARIABLE);
    let failure = match take(SECRET_FAILURE_VARIABLE).as_deref().map(commands::key_store_error) {
        Some(None) => refuse_to_start(&format!("{SECRET_FAILURE_VARIABLE} names no failure")),
        failure => failure.flatten(),
    };
    let control = Control::new(endpoint, key);
    control.keys.fail_with(failure);
    if CONTROL.set(control).is_err() {
        refuse_to_start("the control state was created before the application started");
    }
}

/// Connects to the test, when the environment named one. Called once the shell exists; a second
/// launch that handed over to a running instance has exited before this point.
pub fn start(shell: &Arc<ShellApp>) {
    let endpoint = crate::app::lock(&control().endpoint).take();
    match endpoint {
        Some(endpoint) => channel::start(endpoint, Arc::clone(shell)),
        None => eprintln!("{MARKER}: no controller is named in the environment; every dialog is cancelled"),
    }
}

// The doubles the shell calls instead of the desktop. Each answers `Some`: in a test build the
// real thing is never reached. (They return an `Option` so that the shell's own code after the
// call stays reachable for the compiler.)

/// A message box: the scripted answer, or declined.
pub fn message_box(owner_id: OwnerId, message: &Message<'_>) -> Option<bool> {
    Some(control().doubles.message_box(owner_id, message))
}

/// A file or folder picker: the scripted paths, or cancelled.
pub fn open_dialog(owner_id: OwnerId, dialog: &OpenDialog) -> Option<Result<Vec<PathBuf>>> {
    Some(control().doubles.open_dialog(owner_id, dialog))
}

/// A save dialog: the scripted path, or cancelled.
pub fn save_dialog(owner_id: OwnerId, dialog: &SaveDialog) -> Option<Result<Option<PathBuf>>> {
    Some(control().doubles.save_dialog(owner_id, dialog))
}

/// A link for the system browser, already checked by the shell: recorded, not opened.
pub fn open_external(url: &str) -> Option<Result<()>> {
    Some(control().doubles.open_external(url))
}

/// A folder for the file manager: recorded, not opened.
pub fn open_path(path: &Path) -> Option<Result<()>> {
    Some(control().doubles.open_path(path))
}

/// Counts a use of the clipboard and fails it when the test asked for that. The clipboard itself
/// is the real one of the display the test runs on.
pub fn clipboard_access(access: ClipboardAccess) -> Result<()> {
    control().doubles.clipboard_access(access)
}

/// Keeps what a request of the renderer was refused with, for the evidence of a failed test: a
/// page that shows "The request is not supported." does not say which request it was.
pub fn answered(channel: &str, envelope: &git_workbench_core::ipc::Envelope) {
    /// More than a test can want to read; a renderer that retries does not fill the memory.
    const KEPT: usize = 1000;
    if let git_workbench_core::ipc::Envelope::Failure { error, .. } = envelope {
        let mut failures = crate::app::lock(&control().failures);
        if failures.len() < KEPT {
            failures.push(serde_json::json!({ "channel": channel, "error": error }));
        }
    }
}

/// Keeps what a window was told to do. A Wayland compositor does not tell a window that it was
/// minimized, so its state cannot be asked for.
pub fn window_commanded(label: &str, action: crate::channels::WindowAction) {
    crate::app::lock(&control().window_commands).push(serde_json::json!({ "window": label, "action": action }));
}

/// Where a test build keeps the key that seals credentials: in memory. The backend builds the real
/// sealing code on it.
pub fn key_provider() -> Arc<dyn KeyProvider> {
    Arc::clone(&control().keys) as _
}

/// The HTTP transport of a test build: `production`, confined to loopback.
pub fn confined_http(production: SharedHttp) -> SharedHttp {
    Arc::new(http::Confined::new(production, &control().route))
}

#[cfg(test)]
mod tests {
    use git_workbench_core::hosting::secrets::{KeyringEncryption, SecretEncryption};

    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn the_endpoint_is_a_loopback_address_with_a_token() {
        assert_eq!(endpoint(None, None), Ok(None));
        assert_eq!(
            endpoint(Some("127.0.0.1:4100".into()), Some(TOKEN.into())),
            Ok(Some(Endpoint {
                address: "127.0.0.1:4100".parse().unwrap(),
                token: TOKEN.into()
            }))
        );
        assert!(endpoint(Some("[::1]:4100".into()), Some(TOKEN.into()))
            .unwrap()
            .is_some());
        for (address, token) in [
            (Some("127.0.0.1:4100"), None),
            (None, Some(TOKEN)),
            // Never another machine, and never a name that would have to be resolved.
            (Some("192.0.2.7:4100"), Some(TOKEN)),
            (Some("0.0.0.0:4100"), Some(TOKEN)),
            (Some("localhost:4100"), Some(TOKEN)),
            (Some("127.0.0.1"), Some(TOKEN)),
            (Some("127.0.0.1:4100"), Some("short")),
            (Some("127.0.0.1:4100"), Some("0123456789abcdef0123456789abcdeg")),
        ] {
            assert!(
                endpoint(address.map(str::to_owned), token.map(str::to_owned)).is_err(),
                "{address:?} {token:?}"
            );
        }
    }

    #[test]
    fn the_marker_is_what_the_absence_check_looks_for() {
        // `scripts/e2e.ts` and the release check search binaries for this exact text.
        assert_eq!(MARKER, "git-workbench-e2e-control");
        for name in [
            CONTROL_VARIABLE,
            TOKEN_VARIABLE,
            SECRET_KEY_VARIABLE,
            SECRET_FAILURE_VARIABLE,
        ] {
            assert!(name.starts_with("GIT_WORKBENCH_E2E_"));
        }
    }

    #[tokio::test]
    async fn the_test_credential_encryption_seals_with_a_key_in_memory() {
        let control = Control::new(None, None);
        let encryption = KeyringEncryption::new(Arc::clone(&control.keys) as _);
        assert!(encryption.available().await);
        let sealed = encryption.encrypt("token").await.unwrap();
        assert_eq!(encryption.decrypt(&sealed).await.unwrap(), "token");
        assert_eq!(control.keys.store_count(), 1);

        // A second launch given the same key reads what the first one sealed.
        let again = Control::new(None, control.keys.key());
        let encryption = KeyringEncryption::new(Arc::clone(&again.keys) as _);
        assert_eq!(encryption.decrypt(&sealed).await.unwrap(), "token");
    }
}
