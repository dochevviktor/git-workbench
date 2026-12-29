//! The few things that need the platform's own toolkit: the clipboard, editing commands in the
//! web view, its console, and noticing that its process died.
//!
//! Linux uses the GTK and WebKitGTK objects Tauri already owns. The macOS and Windows branches
//! are written against documented APIs but could not be built or run where this was developed.

use git_workbench_core::{Error, Result};
use tauri::{AppHandle, WebviewWindow};

/// `action` of the `edit:command` channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditAction {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

fn window_gone(error: tauri::Error) -> Error {
    Error::internal(format!("The window could not be reached: {error}"))
}

/// The names under which text is on the clipboard as its exact UTF-8 bytes, the best one first.
///
/// GTK's own text calls rewrite line ends: what they offer as `text/plain` gets a carriage return
/// before every line feed, and what they read loses every carriage return. A copied patch of a
/// file with CRLF lines would no longer be that patch, so the bytes are set and read here.
#[cfg(target_os = "linux")]
pub(crate) const TEXT_TARGETS: [&str; 3] = ["UTF8_STRING", "text/plain;charset=utf-8", "text/plain"];

/// Names of older X11 programs, whose text has an encoding of its own. GTK converts it, and keeps
/// the line ends.
#[cfg(target_os = "linux")]
const LEGACY_TEXT_TARGETS: [&str; 3] = ["TEXT", "STRING", "COMPOUND_TEXT"];

/// Asks the clipboard something on the main thread and waits for its answer.
#[cfg(target_os = "linux")]
async fn ask_clipboard<T: Send + 'static>(
    app: &AppHandle,
    ask: impl FnOnce(&gtk::Clipboard, tokio::sync::oneshot::Sender<T>) + Send + 'static,
) -> Result<T> {
    let (answer, answered) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || ask(&gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD), answer))
        .map_err(window_gone)?;
    answered
        .await
        .map_err(|_| Error::internal("The clipboard did not answer."))
}

/// The text of a clipboard entry that is UTF-8. Some X11 programs end it with a NUL.
#[cfg(any(target_os = "linux", test))]
fn exact_text(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    String::from_utf8(bytes[..end].to_vec()).ok()
}

/// The clipboard's text under one name, or `None` when it is not offered as UTF-8 under that name.
#[cfg(target_os = "linux")]
pub async fn read_clipboard_target(app: &AppHandle, target: &'static str) -> Result<Option<String>> {
    ask_clipboard(app, move |clipboard, answer| {
        clipboard.request_contents(&gtk::gdk::Atom::intern(target), move |_, contents| {
            // A negative length means that there is nothing under this name.
            let text = (contents.length() >= 0).then(|| exact_text(&contents.data())).flatten();
            let _ = answer.send(text);
        });
    })
    .await
}

/// The clipboard's text, or an empty string when it holds none.
#[cfg(target_os = "linux")]
pub async fn read_clipboard_text(app: &AppHandle) -> Result<String> {
    // Not `text/plain`: without a charset its encoding is a guess, which is left to GTK.
    for target in &TEXT_TARGETS[..2] {
        if let Some(text) = read_clipboard_target(app, target).await? {
            return Ok(text);
        }
    }
    ask_clipboard(app, |clipboard, answer| {
        clipboard.request_text(move |_, text| {
            let _ = answer.send(text.unwrap_or_default().to_owned());
        });
    })
    .await
}

#[cfg(target_os = "linux")]
pub async fn write_clipboard_text(app: &AppHandle, text: String) -> Result<()> {
    let set = ask_clipboard(app, move |clipboard, answer| {
        let offered: Vec<gtk::TargetEntry> = TEXT_TARGETS
            .iter()
            .chain(&LEGACY_TEXT_TARGETS)
            .zip(0..)
            .map(|(target, index)| gtk::TargetEntry::new(target, gtk::TargetFlags::empty(), index))
            .collect();
        let set = clipboard.set_with_data(&offered, move |_, contents, index| {
            if (index as usize) < TEXT_TARGETS.len() {
                contents.set(&contents.target(), 8, text.as_bytes());
            } else {
                contents.set_text(&text);
            }
        });
        // Hand the text to a clipboard manager, so that it outlives the application.
        // SAFETY: the clipboard is a live GTK object, used on the thread GTK runs on; without a
        // list of names every one that is offered is stored.
        unsafe {
            use gtk::glib::translate::ToGlibPtr;
            gtk::ffi::gtk_clipboard_set_can_store(clipboard.to_glib_none().0, std::ptr::null(), 0);
        }
        clipboard.store();
        let _ = answer.send(set);
    })
    .await?;
    if !set {
        return Err(Error::internal("The clipboard could not be written."));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn read_clipboard_text(_app: &AppHandle) -> Result<String> {
    let text = tokio::task::spawn_blocking(|| match arboard::Clipboard::new()?.get_text() {
        Ok(text) => Ok(text),
        // Something other than text, or nothing at all.
        Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
        Err(error) => Err(error),
    })
    .await
    .map_err(|error| Error::internal(format!("The clipboard task failed: {error}")))?;
    text.map_err(|error| Error::internal(format!("The clipboard could not be read: {error}")))
}

#[cfg(not(target_os = "linux"))]
pub async fn write_clipboard_text(_app: &AppHandle, text: String) -> Result<()> {
    let written = tokio::task::spawn_blocking(move || arboard::Clipboard::new()?.set_text(text))
        .await
        .map_err(|error| Error::internal(format!("The clipboard task failed: {error}")))?;
    written.map_err(|error| Error::internal(format!("The clipboard could not be written: {error}")))
}

/// Applies a standard editing command to whatever has the focus in the window's document.
#[cfg(target_os = "linux")]
pub async fn edit(_app: &AppHandle, window: &WebviewWindow, action: EditAction) -> Result<()> {
    // WebKit's own editing commands: they act on the focused element with the real clipboard.
    let command = match action {
        EditAction::Undo => "Undo",
        EditAction::Redo => "Redo",
        EditAction::Cut => "Cut",
        EditAction::Copy => "Copy",
        EditAction::Paste => "Paste",
        EditAction::SelectAll => "SelectAll",
    };
    window
        .with_webview(move |webview| {
            use webkit2gtk::WebViewExt;
            webview.inner().execute_editing_command(command);
        })
        .map_err(window_gone)
}

/// Applies a standard editing command to whatever has the focus in the window's document.
///
/// WKWebView and WebView2 expose no editing commands through Tauri, so the document's own
/// `execCommand` is used. Pasting inserts the clipboard's text, read here and never by the page.
#[cfg(not(target_os = "linux"))]
pub async fn edit(app: &AppHandle, window: &WebviewWindow, action: EditAction) -> Result<()> {
    let script = match action {
        EditAction::Undo => "document.execCommand('undo')".to_owned(),
        EditAction::Redo => "document.execCommand('redo')".to_owned(),
        EditAction::Cut => "document.execCommand('cut')".to_owned(),
        EditAction::Copy => "document.execCommand('copy')".to_owned(),
        EditAction::SelectAll => "document.execCommand('selectAll')".to_owned(),
        EditAction::Paste => {
            let text = serde_json::to_string(&read_clipboard_text(app).await?)?;
            format!("document.execCommand('insertText', false, {text})")
        }
    };
    window.eval(script).map_err(window_gone)
}

/// Writes the document's console messages to standard output, as `--enable-logging` did.
#[cfg(target_os = "linux")]
pub fn log_console(window: &WebviewWindow) {
    let _ = window.with_webview(|webview| {
        use webkit2gtk::{SettingsExt, WebViewExt};
        if let Some(settings) = webview.inner().settings() {
            settings.set_enable_write_console_messages_to_stdout(true);
        }
    });
}

/// Console output is only available through the platform's own developer tools here.
#[cfg(not(target_os = "linux"))]
pub fn log_console(_window: &WebviewWindow) {}

/// Calls `crashed` whenever the process that renders the window's document dies on its own.
#[cfg(target_os = "linux")]
pub fn watch_web_process(window: &WebviewWindow, crashed: impl Fn() + Send + 'static) {
    let _ = window.with_webview(move |webview| {
        use webkit2gtk::{WebProcessTerminationReason, WebViewExt};
        webview.inner().connect_web_process_terminated(move |_, reason| {
            // Ended on request is the counterpart of a clean exit; everything else is a crash.
            if reason != WebProcessTerminationReason::TerminatedByApi {
                crashed();
            }
        });
    });
}

/// macOS reports this for the whole application (see `on_web_content_process_terminate` in
/// `lib.rs`); Tauri offers nothing for WebView2.
#[cfg(not(target_os = "linux"))]
pub fn watch_web_process(_window: &WebviewWindow, _crashed: impl Fn() + Send + 'static) {}

/// Calls `failed` when a document of the window cannot be loaded. Loads that were stopped on
/// purpose, such as a refused navigation, do not count.
#[cfg(target_os = "linux")]
pub fn watch_load_failure(window: &WebviewWindow, failed: impl Fn() + Send + 'static) {
    let _ = window.with_webview(move |webview| {
        use webkit2gtk::WebViewExt;
        webview.inner().connect_load_failed(move |_, _, _, error| {
            if !error.matches(webkit2gtk::NetworkError::Cancelled) {
                failed();
            }
            // Not handled here: the engine goes on as it would have.
            false
        });
    });
}

/// Tauri reports no failed load for WKWebView or WebView2. A release build serves the document
/// from inside the executable, so only a development build without its server can get here.
#[cfg(not(target_os = "linux"))]
pub fn watch_load_failure(_window: &WebviewWindow, _failed: impl Fn() + Send + 'static) {}

/// The name and version of the engine that draws the windows.
pub fn webview_engine() -> (&'static str, String) {
    let name = if cfg!(target_os = "macos") {
        "WKWebView"
    } else if cfg!(windows) {
        "WebView2"
    } else {
        "WebKitGTK"
    };
    let version = tauri::webview_version()
        .ok()
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    (name, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_text_keeps_its_line_ends() {
        assert_eq!(exact_text(b"-before\r\n+after\r\n").unwrap(), "-before\r\n+after\r\n");
        assert_eq!(exact_text("café\0".as_bytes()).unwrap(), "café");
        assert_eq!(exact_text(b"").unwrap(), "");
        // Not UTF-8: left to the toolkit's own conversion.
        assert_eq!(exact_text(b"caf\xe9"), None);
    }

    #[test]
    fn edit_actions_use_the_contract_names() {
        let parse = |name: &str| serde_json::from_value::<EditAction>(serde_json::Value::from(name)).ok();
        assert_eq!(parse("undo"), Some(EditAction::Undo));
        assert_eq!(parse("redo"), Some(EditAction::Redo));
        assert_eq!(parse("cut"), Some(EditAction::Cut));
        assert_eq!(parse("copy"), Some(EditAction::Copy));
        assert_eq!(parse("paste"), Some(EditAction::Paste));
        assert_eq!(parse("select-all"), Some(EditAction::SelectAll));
        assert_eq!(parse("selectAll"), None);
        assert_eq!(parse("delete"), None);
    }
}
