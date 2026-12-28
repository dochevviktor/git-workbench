//! Backend HTTP in a test build never leaves the machine.
//!
//! [`Confined`] wraps the production transport. While the test has set a route, every request is
//! sent to that loopback server instead of its own host, with the path and query it had and the
//! origin it was meant for in the header [`ORIGIN_HEADER`]; the fake server answers as GitHub, a
//! GitLab instance or an AI endpoint would. Without a route a request to a loopback address goes
//! through as it is, and a request to any other host is refused and recorded.

use std::net::IpAddr;
use std::sync::Mutex;

use async_trait::async_trait;
use git_workbench_core::http::{HttpError, HttpRequest, HttpResponse, HttpTransport, SharedHttp};
use tauri::Url;

use crate::app::lock;

/// Carries the origin a redirected request was meant for, such as `https://api.github.com`.
pub const ORIGIN_HEADER: &str = "x-git-workbench-e2e-origin";

const MAX_REFUSED: usize = 1000;

#[derive(Default)]
struct RouteState {
    /// `http://127.0.0.1:<port>` of the test's fake server.
    server: Option<Url>,
    refused: Vec<String>,
}

/// Where requests go, as the test set it.
#[derive(Default)]
pub struct Route {
    state: Mutex<RouteState>,
}

fn is_loopback(url: &Url) -> bool {
    // A name would have to be resolved, and what it resolves to is not this module's to say.
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
}

/// What to do with a request.
#[derive(Debug, PartialEq, Eq)]
enum Destination {
    /// Send it as it is: it already goes to the fake server or to another loopback address.
    Direct,
    /// Send it to the fake server at this address, naming the origin it was meant for.
    Routed {
        url: String,
        origin: String,
    },
    Refused,
}

impl Route {
    /// Sets or clears the fake server. Only `http://<loopback address>:<port>` is accepted.
    pub fn set(&self, server: Option<&str>) -> Result<(), String> {
        let server = match server {
            None => None,
            Some(text) => {
                let url = Url::parse(text).map_err(|_| "the route is not a URL")?;
                if url.scheme() != "http" || !is_loopback(&url) || url.port().is_none() {
                    return Err("the route must be http://<loopback address>:<port>".to_owned());
                }
                if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
                    return Err("the route is an origin, without a path".to_owned());
                }
                Some(url)
            }
        };
        lock(&self.state).server = server;
        Ok(())
    }

    /// The requests that were refused, as `METHOD origin` without path, query or credentials.
    pub fn refused(&self) -> Vec<String> {
        lock(&self.state).refused.clone()
    }

    pub fn reset(&self) {
        *lock(&self.state) = RouteState::default();
    }

    fn destination(&self, request: &HttpRequest) -> Destination {
        let Ok(url) = Url::parse(&request.url) else {
            // Not a request the production transport would send either; let it say so.
            return Destination::Direct;
        };
        let origin = url.origin().ascii_serialization();
        let mut state = lock(&self.state);
        match &state.server {
            Some(server) if server.origin() == url.origin() => Destination::Direct,
            Some(server) => {
                let mut routed = server.clone();
                routed.set_path(url.path());
                routed.set_query(url.query());
                Destination::Routed {
                    url: routed.into(),
                    origin,
                }
            }
            None if is_loopback(&url) => Destination::Direct,
            None => {
                if state.refused.len() < MAX_REFUSED {
                    let method = format!("{:?}", request.method).to_uppercase();
                    state.refused.push(format!("{method} {origin}"));
                }
                Destination::Refused
            }
        }
    }
}

pub struct Confined {
    production: SharedHttp,
    route: &'static Route,
}

impl Confined {
    pub fn new(production: SharedHttp, route: &'static Route) -> Self {
        Self { production, route }
    }
}

#[async_trait]
impl HttpTransport for Confined {
    async fn send(&self, mut request: HttpRequest) -> Result<HttpResponse, HttpError> {
        match self.route.destination(&request) {
            Destination::Direct => {}
            Destination::Routed { url, origin } => {
                request.url = url;
                request.headers.push((ORIGIN_HEADER.to_owned(), origin));
            }
            Destination::Refused => {
                return Err(HttpError::Network(
                    "the end-to-end test build refuses requests to hosts other than loopback".to_owned(),
                ));
            }
        }
        self.production.send(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(route: &Route, url: &str) -> Destination {
        route.destination(&HttpRequest::get(url))
    }

    #[test]
    fn without_a_route_only_loopback_is_reached() {
        let route = Route::default();
        assert_eq!(destination(&route, "http://127.0.0.1:8080/api"), Destination::Direct);
        assert_eq!(destination(&route, "http://[::1]:8080/api"), Destination::Direct);
        for url in [
            "https://api.github.com/user?token=secret",
            "https://user:password@gitlab.example/api/v4/user",
            "http://192.0.2.7/",
            // A name is never trusted to mean this machine.
            "http://localhost:11434/api/tags",
        ] {
            assert_eq!(destination(&route, url), Destination::Refused, "{url}");
        }
        assert_eq!(
            route.refused(),
            [
                "GET https://api.github.com",
                "GET https://gitlab.example",
                "GET http://192.0.2.7",
                "GET http://localhost:11434"
            ]
        );
        route.reset();
        assert!(route.refused().is_empty());
    }

    #[test]
    fn a_route_takes_every_request_and_names_the_origin_it_was_meant_for() {
        let route = Route::default();
        route.set(Some("http://127.0.0.1:4010")).unwrap();
        assert_eq!(
            destination(&route, "https://api.github.com/repos/a/b/pulls?state=open&page=2"),
            Destination::Routed {
                url: "http://127.0.0.1:4010/repos/a/b/pulls?state=open&page=2".to_owned(),
                origin: "https://api.github.com".to_owned(),
            }
        );
        assert_eq!(
            destination(&route, "http://localhost:11434/api/tags"),
            Destination::Routed {
                url: "http://127.0.0.1:4010/api/tags".to_owned(),
                origin: "http://localhost:11434".to_owned(),
            }
        );
        // Another loopback server is routed too; the fake server itself is addressed directly.
        assert!(matches!(
            destination(&route, "http://127.0.0.1:9/x"),
            Destination::Routed { .. }
        ));
        assert_eq!(destination(&route, "http://127.0.0.1:4010/x"), Destination::Direct);
        assert!(route.refused().is_empty());

        route.set(None).unwrap();
        assert_eq!(destination(&route, "https://api.github.com/user"), Destination::Refused);
    }

    #[test]
    fn a_route_is_a_loopback_origin() {
        let route = Route::default();
        for server in [
            "https://127.0.0.1:4010",
            "http://192.0.2.7:4010",
            "http://example.com:4010",
            "http://localhost:4010",
            "http://127.0.0.1",
            "http://127.0.0.1:4010/path",
            "http://127.0.0.1:4010/?query",
            "127.0.0.1:4010",
        ] {
            assert!(route.set(Some(server)).is_err(), "{server}");
        }
        route.set(Some("http://[::1]:4010")).unwrap();
    }

    struct Echo;

    #[async_trait]
    impl HttpTransport for Echo {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
            let origin = request.header_value(ORIGIN_HEADER).unwrap_or("-").to_owned();
            Ok(HttpResponse::new(200).with_body(format!("{} {origin}", request.url)))
        }
    }

    #[tokio::test]
    async fn the_confined_transport_redirects_or_refuses_before_the_real_one_is_used() {
        let route: &'static Route = Box::leak(Box::default());
        let transport = Confined::new(std::sync::Arc::new(Echo), route);
        assert!(matches!(
            transport.send(HttpRequest::get("https://api.github.com/user")).await,
            Err(HttpError::Network(_))
        ));
        route.set(Some("http://127.0.0.1:4010")).unwrap();
        let answer = transport
            .send(HttpRequest::post("https://api.github.com/user"))
            .await
            .unwrap();
        assert_eq!(answer.text(), "http://127.0.0.1:4010/user https://api.github.com");
    }
}
