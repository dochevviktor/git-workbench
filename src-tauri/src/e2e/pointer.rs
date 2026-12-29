//! The mouse buttons the WebDriver server of WebKitGTK cannot work.
//!
//! WebKitWebDriver 2.54 reports the release of the right or middle button to the page as a release
//! of the left one (`mouseup` with button 0, then a `click` nobody made), and from then on believes
//! that the button is still held: every later event of that session carries it in `buttons`, and
//! the page gets no `pointerdown` for the left button any more. Nothing in the WebDriver protocol
//! takes that back. So the test driver presses and releases those two buttons here instead: the
//! event is handed to the toolkit the way the display hands over the user's mouse, and the web
//! view cannot tell the difference. The left button, moves, the wheel and the keyboard stay with
//! WebDriver.

use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tauri::WebviewWindow;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Press,
    Release,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
}

/// One press or release, at a point of the page in its CSS pixels, as WebDriver takes it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ButtonEvent {
    #[serde(default)]
    pub window: Option<String>,
    pub action: Action,
    pub button: Button,
    pub x: f64,
    pub y: f64,
    /// The keyboard modifiers held meanwhile.
    #[serde(default)]
    pub modifiers: Vec<Modifier>,
}

/// Milliseconds on a clock of this process, as the display stamps its events.
fn timestamp() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    // Wraps after 49 days, as the display's clock does.
    (START.get_or_init(Instant::now).elapsed().as_millis() % (1 << 32)) as u32
}

/// Hands the event to the web view of the window and waits until it was taken.
pub fn send(window: &WebviewWindow, event: &ButtonEvent) -> Result<(), String> {
    if !(event.x.is_finite() && event.y.is_finite()) {
        return Err("the point is not a pair of numbers".to_owned());
    }
    let (done, delivered) = mpsc::channel();
    let event = event.clone();
    window
        .with_webview(move |webview| {
            let _ = done.send(deliver(&webview, &event));
        })
        .map_err(|error| error.to_string())?;
    delivered
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "the window did not take the event".to_owned())?
}

#[cfg(target_os = "linux")]
fn deliver(webview: &tauri::webview::PlatformWebview, event: &ButtonEvent) -> Result<(), String> {
    use gtk::gdk;
    use gtk::glib::translate::{ToGlibPtr, ToGlibPtrMut};
    use gtk::prelude::*;
    use webkit2gtk::WebViewExt;

    let view = webview.inner();
    // The toolkit's pixels are those of the page only while the page is not zoomed.
    let zoom = view.zoom_level();
    let (x, y) = (event.x * zoom, event.y * zoom);
    let surface = view.window().ok_or("the web view is not shown yet")?;
    let pointer = surface
        .display()
        .default_seat()
        .and_then(|seat| seat.pointer())
        .ok_or("the display has no pointer")?;
    let (button, held) = match event.button {
        Button::Middle => (2, gdk::ModifierType::BUTTON2_MASK),
        Button::Right => (3, gdk::ModifierType::BUTTON3_MASK),
    };
    let mut state = gdk::ModifierType::empty();
    for modifier in &event.modifiers {
        state |= match modifier {
            Modifier::Shift => gdk::ModifierType::SHIFT_MASK,
            Modifier::Control => gdk::ModifierType::CONTROL_MASK,
            Modifier::Alt => gdk::ModifierType::MOD1_MASK,
            Modifier::Meta => gdk::ModifierType::META_MASK,
        };
    }
    // The state of an event is the one before it: a release still has its button held.
    if event.action == Action::Release {
        state |= held;
    }
    let (_, origin_x, origin_y) = surface.origin();
    let mut native = gdk::Event::new(match event.action {
        Action::Press => gdk::EventType::ButtonPress,
        Action::Release => gdk::EventType::ButtonRelease,
    });
    // SAFETY: an event created with a button type is a `GdkEventButton`, zeroed and not shared
    // yet. It takes its own reference to the window, which it releases when it is freed. The
    // device is set below through the binding, which keeps the reference count right.
    unsafe {
        let raw: *mut gdk::ffi::GdkEvent = native.to_glib_none_mut().0;
        let raw = raw.cast::<gdk::ffi::GdkEventButton>();
        (*raw).window = surface.to_glib_full();
        (*raw).send_event = 1;
        (*raw).time = timestamp();
        (*raw).x = x;
        (*raw).y = y;
        (*raw).state = state.bits();
        (*raw).button = button;
        (*raw).x_root = x + f64::from(origin_x);
        (*raw).y_root = y + f64::from(origin_y);
    }
    native.set_device(Some(&pointer));
    native.set_source_device(Some(&pointer));
    // The same door every event of the display comes through.
    gtk::main_do_event(&mut native);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn deliver(_webview: &tauri::webview::PlatformWebview, _event: &ButtonEvent) -> Result<(), String> {
    Err("not implemented on this system: its WebDriver server works every button itself".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_button_event_names_its_button_and_refuses_what_it_does_not_know() {
        let parse = |text: &str| serde_json::from_str::<ButtonEvent>(text);
        let event = parse(r#"{"action":"press","button":"right","x":10.5,"y":20,"modifiers":["Shift","Control"]}"#)
            .expect("a press of the right button");
        assert_eq!((event.action, event.button), (Action::Press, Button::Right));
        assert_eq!(event.modifiers, vec![Modifier::Shift, Modifier::Control]);
        assert!(event.window.is_none());
        // The left button belongs to WebDriver: two sources of it would disagree about its state.
        assert!(parse(r#"{"action":"press","button":"left","x":1,"y":1}"#).is_err());
        assert!(parse(r#"{"action":"click","button":"right","x":1,"y":1}"#).is_err());
        assert!(parse(r#"{"action":"press","button":"right","x":1,"y":1,"force":true}"#).is_err());
    }

    #[test]
    fn timestamps_do_not_go_back() {
        let first = timestamp();
        assert!(timestamp() >= first);
    }
}
