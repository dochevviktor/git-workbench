//! What a window's document asked the web view to load.
//!
//! WebDriver has no request events. A test that proves that a document fetched nothing (a hostile
//! picture, for one) watches the window from here: the web view itself reports every resource it
//! starts to load, before the network is involved and whether or not the load succeeds.

use tauri::WebviewWindow;

use super::control;

/// Starts to record the requests of `window`. Asking again changes nothing.
#[cfg(target_os = "linux")]
pub fn watch(window: &WebviewWindow) -> Result<(), String> {
    use webkit2gtk::{URIRequestExt, WebViewExt};

    /// More than a test can want to read; a page that loads without end does not fill the memory.
    const KEPT: usize = 10_000;
    let label = window.label().to_owned();
    if !crate::app::lock(&control().watched).insert(label.clone()) {
        return Ok(());
    }
    let (done, connected) = std::sync::mpsc::channel();
    window
        .with_webview(move |webview| {
            webview
                .inner()
                .connect_resource_load_started(move |_webview, _resource, request| {
                    let mut requests = crate::app::lock(&control().requests);
                    if requests.len() < KEPT {
                        let url = request.uri().map(String::from).unwrap_or_default();
                        requests.push((label.clone(), url));
                    }
                });
            let _ = done.send(());
        })
        .map_err(|error| error.to_string())?;
    // The caller goes on once a request can no longer be missed.
    connected
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "the window did not answer".to_owned())
}

#[cfg(not(target_os = "linux"))]
pub fn watch(_window: &WebviewWindow) -> Result<(), String> {
    Err("requests are watched on Linux only".to_owned())
}

/// The addresses `label` asked for since the last call, in order.
pub fn take(label: &str) -> Vec<String> {
    let mut requests = crate::app::lock(&control().requests);
    let (mine, others): (Vec<_>, Vec<_>) = requests.drain(..).partition(|(window, _)| window == label);
    *requests = others;
    mine.into_iter().map(|(_, url)| url).collect()
}
