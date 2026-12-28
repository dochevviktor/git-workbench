//! Outbound HTTP for hosting providers and AI endpoints.
//!
//! Requests never follow a redirect: a token sent to one origin must not travel to another, so a
//! redirect is an error the caller reports. Every request has a deadline that covers the whole
//! exchange, a response-size limit, and can be cancelled. Services depend on [`HttpTransport`], so
//! tests script responses with [`crate::testing::FakeHttp`] and never touch the network.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

#[derive(Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// Deadline for the whole exchange, including reading the response body.
    pub timeout: Duration,
    /// Largest body accepted from a successful (2xx) response.
    pub max_body_bytes: usize,
    /// Largest body read from an unsuccessful response; `0` discards it unread.
    pub max_error_body_bytes: usize,
    pub cancel: Option<CancellationToken>,
}

impl HttpRequest {
    pub fn new(method: HttpMethod, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout: Duration::from_secs(10),
            max_body_bytes: 1024 * 1024,
            max_error_body_bytes: 0,
            cancel: None,
        }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Get, url)
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self::new(HttpMethod::Post, url)
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Sends `value` as JSON with the matching content type.
    pub fn json(self, value: &impl serde::Serialize) -> serde_json::Result<Self> {
        Ok(self
            .header("content-type", "application/json")
            .body(serde_json::to_vec(value)?))
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    pub fn max_error_body_bytes(mut self, bytes: usize) -> Self {
        self.max_error_body_bytes = bytes;
        self
    }

    pub fn cancel(mut self, token: Option<CancellationToken>) -> Self {
        self.cancel = token;
        self
    }

    /// The value of a request header, compared without regard to case.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Never prints header values or the body: either may hold a credential.
impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &crate::git::redact_url_credentials(&self.url))
            .field(
                "headers",
                &self.headers.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            )
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Header names in lower case, in the order received.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_ascii_lowercase(), value.to_owned()));
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn with_json(self, value: &serde_json::Value) -> Self {
        self.with_header("content-type", "application/json")
            .with_body(value.to_string())
    }

    /// A 2xx status, like `Response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The first value of a header, like `Headers.get` for a header sent once.
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn has_header(&self, name: &str) -> bool {
        self.header(name).is_some()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_slice(&self.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    #[error("The request was cancelled.")]
    Cancelled,
    #[error("The request timed out.")]
    Timeout,
    #[error("The server answered with a redirect.")]
    Redirect,
    #[error("The response is too large.")]
    BodyTooLarge,
    #[error("The request is not valid: {0}")]
    InvalidRequest(String),
    /// Connection, TLS or protocol failure. The detail is for logs, never for the user.
    #[error("The request failed: {0}")]
    Network(String),
}

#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError>;
}

pub type SharedHttp = Arc<dyn HttpTransport>;

/// The real transport. TLS uses the operating system's trust store, so a self-hosted server with
/// an organisation's own certificate authority works as it does in the browser.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new(user_agent: &str) -> Result<Self, HttpError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| HttpError::Network(error.to_string()))?;
        Ok(Self { client })
    }

    async fn exchange(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let method = match request.method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Delete => reqwest::Method::DELETE,
        };
        let url = reqwest::Url::parse(&request.url).map_err(|error| HttpError::InvalidRequest(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(HttpError::InvalidRequest(
                "Only http and https are supported.".to_owned(),
            ));
        }
        let mut builder = self.client.request(method, url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }
        let mut response = builder.send().await.map_err(|error| {
            if error.is_builder() || error.is_request() && error.is_body() {
                HttpError::InvalidRequest(error.to_string())
            } else {
                HttpError::Network(error.without_url().to_string())
            }
        })?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            return Err(HttpError::Redirect);
        }
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let successful = (200..300).contains(&status);
        let limit = if successful {
            request.max_body_bytes
        } else {
            request.max_error_body_bytes
        };
        let mut body = Vec::new();
        if successful || limit > 0 {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| HttpError::Network(error.without_url().to_string()))?
            {
                if body.len() + chunk.len() > limit {
                    if successful {
                        return Err(HttpError::BodyTooLarge);
                    }
                    // An oversized error body is cut short: it only ever feeds a diagnostic.
                    body.extend_from_slice(&chunk[..limit - body.len()]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
        }
        Ok(HttpResponse { status, headers, body })
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let cancel = request.cancel.clone().unwrap_or_default();
        if cancel.is_cancelled() {
            return Err(HttpError::Cancelled);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HttpError::Cancelled),
            outcome = tokio::time::timeout(request.timeout, self.exchange(&request)) => {
                outcome.unwrap_or(Err(HttpError::Timeout))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Serves one canned response per connection on a loopback port and returns the requests seen.
    async fn serve(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0_u8; 16 * 1024];
                let mut request = Vec::new();
                loop {
                    let read = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let Some(end) = text.find("\r\n\r\n") else {
                        if read == 0 {
                            break;
                        }
                        continue;
                    };
                    let length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::to_owned)
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length || read == 0 {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&request).into_owned());
                if response == "<hang>" {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                } else {
                    stream.write_all(response.as_bytes()).await.unwrap();
                    let _ = stream.shutdown().await;
                }
            }
            seen
        });
        (address, server)
    }

    fn response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn sends_headers_and_body_and_reads_a_bounded_response() {
        let (address, server) = serve(vec![response(
            "200 OK",
            "X-RateLimit-Remaining: 59\r\nLink: <x>; rel=\"next\"\r\n",
            "{\"login\":\"octo\"}",
        )])
        .await;
        let transport = ReqwestTransport::new("git-workbench-test").unwrap();
        let request = HttpRequest::post(format!("{address}/user"))
            .header("Authorization", "Bearer secret-token")
            .json(&serde_json::json!({ "scope": "repo" }))
            .unwrap();
        assert!(!format!("{request:?}").contains("secret-token"));
        let answer = transport.send(request).await.unwrap();
        assert!(answer.ok());
        assert_eq!(answer.header("x-ratelimit-remaining"), Some("59"));
        assert!(answer.has_header("LINK"));
        assert_eq!(answer.json::<serde_json::Value>().unwrap()["login"], "octo");
        let seen = server.await.unwrap();
        let sent = seen[0].to_ascii_lowercase();
        assert!(sent.starts_with("post /user http/1.1"));
        assert!(sent.contains("authorization: bearer secret-token"));
        assert!(sent.contains("user-agent: git-workbench-test"));
        assert!(sent.ends_with("{\"scope\":\"repo\"}"));
    }

    #[tokio::test]
    async fn a_redirect_is_an_error_and_is_never_followed() {
        let (address, server) = serve(vec![response(
            "302 Found",
            "Location: http://127.0.0.1:9/elsewhere\r\n",
            "",
        )])
        .await;
        let transport = ReqwestTransport::new("git-workbench-test").unwrap();
        let outcome = transport
            .send(HttpRequest::get(format!("{address}/user")).header("Authorization", "token x"))
            .await;
        assert_eq!(outcome.unwrap_err(), HttpError::Redirect);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused_and_an_error_body_is_optional() {
        let (address, server) = serve(vec![
            response("200 OK", "", &"x".repeat(2048)),
            response("403 Forbidden", "Retry-After: 30\r\n", "rate limited"),
            response("500 Internal Server Error", "", "a long diagnostic"),
        ])
        .await;
        let transport = ReqwestTransport::new("git-workbench-test").unwrap();
        let too_large = transport
            .send(HttpRequest::get(format!("{address}/a")).max_body_bytes(1024))
            .await;
        assert_eq!(too_large.unwrap_err(), HttpError::BodyTooLarge);
        let refused = transport.send(HttpRequest::get(format!("{address}/b"))).await.unwrap();
        assert_eq!(
            (refused.status, refused.header("retry-after"), refused.body.len()),
            (403, Some("30"), 0)
        );
        let failed = transport
            .send(HttpRequest::get(format!("{address}/c")).max_error_body_bytes(6))
            .await
            .unwrap();
        assert_eq!((failed.status, failed.text().as_str()), (500, "a long"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_server_times_out_and_a_cancelled_request_stops() {
        let (address, _server) = serve(vec!["<hang>".to_owned(), "<hang>".to_owned()]).await;
        let transport = ReqwestTransport::new("git-workbench-test").unwrap();
        let timed_out = transport
            .send(HttpRequest::get(format!("{address}/slow")).timeout(Duration::from_millis(200)))
            .await;
        assert_eq!(timed_out.unwrap_err(), HttpError::Timeout);

        let cancel = CancellationToken::new();
        let pending = transport.send(HttpRequest::get(format!("{address}/slow")).cancel(Some(cancel.clone())));
        let stop = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        };
        let (outcome, ()) = tokio::join!(pending, stop);
        assert_eq!(outcome.unwrap_err(), HttpError::Cancelled);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let never_sent = transport
            .send(HttpRequest::get(format!("{address}/x")).cancel(Some(cancelled)))
            .await;
        assert_eq!(never_sent.unwrap_err(), HttpError::Cancelled);
    }

    #[tokio::test]
    async fn only_web_addresses_are_requested() {
        let transport = ReqwestTransport::new("git-workbench-test").unwrap();
        for url in ["file:///etc/passwd", "ftp://example.test/x", "not a url"] {
            let outcome = transport.send(HttpRequest::get(url)).await;
            assert!(matches!(outcome, Err(HttpError::InvalidRequest(_))), "{url}");
        }
    }
}
