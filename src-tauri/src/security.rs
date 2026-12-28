//! Which document may talk to the shell.
//!
//! Every window shows one fixed document: the application's own `index.html`, served from the
//! binary (or from the development server in a development build). A request is honoured only
//! while the window still shows exactly that document, a navigation anywhere else is refused, and
//! the same test decides whether an event may be delivered.

use git_workbench_core::ipc::{Caller, InspectorKind, WindowKind};
use git_workbench_core::{Error, Result};
use tauri::Url;

use crate::profile::Platform;

/// The message a caller that is not an application window receives, as in the Electron shell.
pub const UNAUTHORIZED_MESSAGE: &str = "This window cannot make that request.";

/// Turns on the sandbox of the processes that run the page (Linux).
///
/// WebKitGTK's 4.1 API, which the web view uses, leaves its bubblewrap and seccomp sandbox off
/// unless the embedder asks for it, and the web view library creates its web context without
/// asking. WebKit also reads `WEBKIT_FORCE_SANDBOX` every time it starts a web process, so the
/// application sets it for itself before the first one exists. On Windows and macOS the system's
/// web view sandboxes its own content processes.
///
/// Call it first, before any other thread exists. Git inherits the variable and ignores it;
/// custom commands and external tools get a selected environment without it.
///
/// WebKit's own, deliberately named way out (`WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1`) keeps
/// working, for a system where bubblewrap cannot run: a container without user namespaces, for
/// one. Nothing on the command line turns the sandbox off.
pub fn enforce_web_process_sandbox() {
    #[cfg(target_os = "linux")]
    std::env::set_var("WEBKIT_FORCE_SANDBOX", "1");
}

/// The URL of the application document.
///
/// A development build loads the development server. Otherwise the document comes from Tauri's
/// asset protocol, whose origin is `tauri://localhost` except on Windows, where WebView2 needs an
/// HTTP-like origin and it is `http://tauri.localhost`.
pub fn application_url(development_url: Option<&Url>, platform: Platform) -> Url {
    if let Some(url) = development_url {
        return url.clone();
    }
    let origin = match platform {
        Platform::Windows => "http://tauri.localhost/",
        Platform::Linux | Platform::MacOs => "tauri://localhost/",
    };
    Url::parse(origin).expect("the application origin is a valid URL")
}

/// The part of the document URL after `#` that selects an inspector page. Main windows have none.
pub fn document_fragment(kind: WindowKind) -> Option<&'static str> {
    match kind {
        WindowKind::Main => None,
        WindowKind::Inspector(InspectorKind::CommitDetails) => Some("commit-details"),
        WindowKind::Inspector(InspectorKind::FileHistory) => Some("file-history"),
        WindowKind::Inspector(InspectorKind::Blame) => Some("blame"),
    }
}

/// Whether `actual` is the application document `expected`: the same scheme, credentials, host,
/// port, path and query. Only the fragment may differ, because it selects the page inside the
/// one document.
pub fn is_trusted_document(actual: &Url, expected: &Url) -> bool {
    // `tauri://localhost` and `tauri://localhost/` name the same document.
    let path = |url: &Url| {
        if url.path().is_empty() {
            "/".to_owned()
        } else {
            url.path().to_owned()
        }
    };
    actual.scheme() == expected.scheme()
        && actual.username() == expected.username()
        && actual.password() == expected.password()
        && actual.host() == expected.host()
        && actual.port_or_known_default() == expected.port_or_known_default()
        && path(actual) == path(expected)
        && actual.query() == expected.query()
}

/// Decides whether a request may run, and as whom.
///
/// `registered` is the registry's answer for the label of the web view the request arrived on,
/// and `document` is the URL that web view shows right now. A web view the shell did not create,
/// one whose window has closed, and one that shows anything but the application document all get
/// `None`, which the caller turns into the `FORBIDDEN` envelope.
pub fn authorize(registered: Option<Caller>, document: Option<&Url>, application: &Url) -> Option<Caller> {
    let caller = registered?;
    document
        .is_some_and(|url| is_trusted_document(url, application))
        .then_some(caller)
}

/// The only links the shell hands to the system browser: absolute `http:` and `https:` URLs.
pub fn external_url(candidate: &str) -> Result<Url> {
    Url::parse(candidate)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or_else(|| Error::invalid_request("Only web links can be opened."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn the_application_url_depends_on_the_build_and_the_platform() {
        assert_eq!(application_url(None, Platform::Linux).as_str(), "tauri://localhost/");
        assert_eq!(application_url(None, Platform::MacOs).as_str(), "tauri://localhost/");
        assert_eq!(
            application_url(None, Platform::Windows).as_str(),
            "http://tauri.localhost/"
        );
        let development = url("http://127.0.0.1:5173");
        assert_eq!(
            application_url(Some(&development), Platform::Windows).as_str(),
            "http://127.0.0.1:5173/"
        );
    }

    #[test]
    fn only_the_fragment_of_the_application_document_may_differ() {
        let application = url("tauri://localhost/");
        for trusted in [
            "tauri://localhost/",
            "tauri://localhost",
            "tauri://localhost/#commit-details",
            "tauri://localhost#blame",
        ] {
            assert!(is_trusted_document(&url(trusted), &application), "{trusted}");
        }
        for other in [
            "tauri://localhost/index.html",
            "tauri://localhost/other",
            "tauri://localhost/?page=1",
            "tauri://localhost:8080/",
            "tauri://user@localhost/",
            "tauri://example/",
            "http://localhost/",
            "https://tauri.localhost/",
            "file:///usr/share/index.html",
            "about:blank",
            "data:text/html,<p>x</p>",
        ] {
            assert!(!is_trusted_document(&url(other), &application), "{other}");
        }
    }

    #[test]
    fn a_development_or_windows_origin_is_matched_the_same_way() {
        let development = url("http://127.0.0.1:5173/");
        assert!(is_trusted_document(
            &url("http://127.0.0.1:5173/#file-history"),
            &development
        ));
        assert!(!is_trusted_document(&url("http://127.0.0.1:5174/"), &development));
        assert!(!is_trusted_document(&url("http://localhost:5173/"), &development));
        assert!(!is_trusted_document(&url("https://127.0.0.1:5173/"), &development));
        assert!(!is_trusted_document(
            &url("http://127.0.0.1:5173/src/index.tsx"),
            &development
        ));
        let windows = url("http://tauri.localhost/");
        assert!(is_trusted_document(&url("http://tauri.localhost:80/#blame"), &windows));
        assert!(!is_trusted_document(&url("http://ipc.localhost/"), &windows));
    }

    #[test]
    fn a_request_needs_a_registered_window_that_shows_the_application_document() {
        let application = url("tauri://localhost/");
        let caller = Caller::main(3);
        let inspector = Caller {
            owner_id: 4,
            kind: WindowKind::Inspector(InspectorKind::Blame),
        };
        assert_eq!(
            authorize(Some(caller), Some(&url("tauri://localhost/")), &application),
            Some(caller)
        );
        assert_eq!(
            authorize(Some(inspector), Some(&url("tauri://localhost/#blame")), &application),
            Some(inspector)
        );
        // Not a window the shell registered, or one that has closed.
        assert_eq!(authorize(None, Some(&url("tauri://localhost/")), &application), None);
        // The right window showing something else.
        assert_eq!(
            authorize(Some(caller), Some(&url("tauri://localhost/other")), &application),
            None
        );
        assert_eq!(
            authorize(Some(caller), Some(&url("https://example.com/")), &application),
            None
        );
        // The document could not be determined.
        assert_eq!(authorize(Some(caller), None, &application), None);
    }

    #[test]
    fn inspectors_are_pages_of_the_same_document() {
        assert_eq!(document_fragment(WindowKind::Main), None);
        assert_eq!(
            document_fragment(WindowKind::Inspector(InspectorKind::CommitDetails)),
            Some("commit-details")
        );
        assert_eq!(
            document_fragment(WindowKind::Inspector(InspectorKind::FileHistory)),
            Some("file-history")
        );
        assert_eq!(
            document_fragment(WindowKind::Inspector(InspectorKind::Blame)),
            Some("blame")
        );
    }

    #[test]
    fn only_web_links_leave_the_application() {
        assert_eq!(
            external_url("https://example.com/a?b=c#d").unwrap().as_str(),
            "https://example.com/a?b=c#d"
        );
        assert!(external_url("http://example.com").is_ok());
        for refused in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://host/repo",
            "mailto:user@example.com",
            "vscode://file/x",
            "/usr/bin/true",
            "example.com",
            "https:",
            "",
        ] {
            let error = external_url(refused).unwrap_err();
            assert_eq!(
                error.as_expected().map(|expected| expected.code),
                Some(git_workbench_core::ErrorCode::InvalidRequest),
                "{refused}"
            );
        }
    }
}
