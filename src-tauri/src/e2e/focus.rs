//! Keyboard focus for the windows of a test run.
//!
//! The headless compositor of the suite has a seat without a keyboard, so no window ever receives
//! the keyboard focus from it. A web view that is not focused answers `document.hasFocus()` with
//! `false`, matches no `:focus`, and draws no caret: the application would be tested in a state a
//! user never sees. Playwright solves the same problem for its browsers with focus emulation; this
//! is that, for the windows of the shell. One window at a time is told by its toolkit that it has
//! the focus, exactly as the compositor would tell it, and the one that had it is told it lost it.
//!
//! Which window: the one the test brings to the front; otherwise a window that never had the focus
//! (a new window takes it, as on a desktop); otherwise the one that had it last. Only a window that
//! is shown can have it, so the test driver asks again while it waits for windows.

use std::sync::mpsc;
use std::time::Duration;

use tauri::{AppHandle, Manager, WebviewWindow};

/// The window that gets the focus when the test names none: the newest that never had it, or the
/// one that had it most recently. `focused` is the order in which windows received the focus,
/// `open` the open windows, oldest first.
pub fn successor(focused: &[String], open: &[String]) -> Option<String> {
    open.iter()
        .rev()
        .find(|label| !focused.contains(label))
        .or_else(|| focused.iter().rev().find(|label| open.contains(label)))
        .cloned()
}

/// Moves the emulated focus to `target`, or to the [`successor`], among the windows that are
/// shown (`open`, oldest first). Answers the label that has the focus afterwards; `None` when no
/// window could take it. Asking again without a target changes nothing once a window has it.
pub fn emulate(app: &AppHandle, history: &mut Vec<String>, open: &[String], target: Option<&str>) -> Option<String> {
    let label = match target {
        Some(label) => open.iter().find(|open| open.as_str() == label).cloned(),
        None => successor(history, open),
    }?;
    let previous = history.last().cloned();
    if target.is_none() && previous.as_deref() == Some(label.as_str()) {
        return Some(label);
    }
    if !send(app, app.get_webview_window(&label)?, true) {
        return None;
    }
    if let Some(previous) = previous.filter(|previous| *previous != label) {
        if let Some(window) = app.get_webview_window(&previous) {
            send(app, window, false);
        }
    }
    history.retain(|known| *known != label && open.contains(known));
    history.push(label.clone());
    Some(label)
}

/// Tells the window's toolkit that the window gained or lost the keyboard focus, and waits for it.
/// Answers whether the window was in a state to be told.
fn send(app: &AppHandle, window: WebviewWindow, focused: bool) -> bool {
    let (done, delivered) = mpsc::channel();
    let posted = app.run_on_main_thread(move || {
        let _ = done.send(deliver(&window, focused));
    });
    posted.is_ok() && delivered.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn deliver(window: &WebviewWindow, focused: bool) -> bool {
    use gtk::glib::translate::{ToGlibPtr, ToGlibPtrMut};
    use gtk::prelude::*;

    let Ok(toplevel) = window.gtk_window() else {
        return false;
    };
    // The toolkit ignores a focus change of a window that is not shown.
    let Some(surface) = toplevel.window().filter(|_| toplevel.is_visible()) else {
        return false;
    };
    if focused {
        // The web view is what has the focus inside the window.
        let _ = window.with_webview(|webview| webview.inner().grab_focus());
    }
    let mut event = gtk::gdk::Event::new(gtk::gdk::EventType::FocusChange);
    // SAFETY: an event created with the type `FocusChange` is a `GdkEventFocus`, and it is not
    // shared yet. The event takes its own reference to the window, which it releases when it is
    // freed.
    unsafe {
        let raw: *mut gtk::gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
        let raw = raw.cast::<gtk::gdk::ffi::GdkEventFocus>();
        (*raw).window = surface.to_glib_full();
        (*raw).send_event = 1;
        (*raw).in_ = i16::from(focused);
    }
    // The toplevel's own handler marks the window active and hands the focus to its focus widget,
    // as for an event that came from the display.
    toplevel.event(&event);
    true
}

#[cfg(not(target_os = "linux"))]
fn deliver(window: &WebviewWindow, focused: bool) -> bool {
    // On Windows and macOS a test run has a real window station: ask the system.
    !focused || window.set_focus().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_new_window_takes_the_focus_and_a_closed_one_gives_it_back() {
        // Nothing had the focus: the newest window gets it.
        assert_eq!(successor(&[], &labels(&["main-1"])), Some("main-1".into()));
        assert_eq!(
            successor(&[], &labels(&["main-1", "inspector-2"])),
            Some("inspector-2".into())
        );
        // A window that opened since takes it from the one that has it.
        assert_eq!(
            successor(&labels(&["main-1"]), &labels(&["main-1", "inspector-2"])),
            Some("inspector-2".into())
        );
        // No new window: it stays where it was last.
        assert_eq!(
            successor(&labels(&["main-1", "inspector-2"]), &labels(&["main-1", "inspector-2"])),
            Some("inspector-2".into())
        );
        // The focused window closed: the one before it has the focus again.
        assert_eq!(
            successor(&labels(&["main-1", "inspector-2"]), &labels(&["main-1"])),
            Some("main-1".into())
        );
        assert_eq!(successor(&labels(&["main-1"]), &[]), None);
    }
}
