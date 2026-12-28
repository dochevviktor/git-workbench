//! The OpenAI adapter, and what every AI provider shares: the generation interface, the bounded
//! reading of a JSON answer, and the result that crosses IPC.
//!
//! A provider receives exactly the instructions and the material the user approved in the preview
//! and returns plain text. Whatever an endpoint or a transport reports beyond that (response
//! bodies, status text, network diagnostics) never leaves this module: every failure becomes one
//! of a few fixed messages, because any of that detail may contain the credential or the diff.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::http::{HttpError, HttpRequest, HttpResponse, HttpTransport, SharedHttp};
use crate::ipc::validate::is_ecmascript_whitespace;
use crate::text::utf16_len;

/// Largest response body accepted from an AI endpoint.
pub const AI_RESPONSE_LIMIT: usize = 512 * 1024;

/// Longest generated text that crosses IPC, in UTF-16 code units (`aiResultSchema`).
pub const AI_RESULT_LIMIT: usize = 32_768;

/// Deadline of one generation request, the same limit the AI service puts on sending a preview.
/// The transport needs a deadline of its own; this one never ends a request the service would
/// still wait for.
pub const AI_GENERATION_TIMEOUT: Duration = Duration::from_secs(120);

const ENDPOINT: &str = "https://api.openai.com/v1/responses";

/// Generates text from reviewed instructions and material.
///
/// `key` is the provider credential, empty for providers that have none. A failure is always an
/// expected `UNAVAILABLE` error with a fixed message; cancelling `cancel` ends the request, but
/// cannot recall data already sent.
#[async_trait]
pub trait AiProvider: Send + Sync {
    async fn generate(
        &self,
        key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String>;
}

/// Generated text as it crosses IPC (`aiResultSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiResult {
    pub text: String,
}

impl AiResult {
    /// Accepts text of 1 to 32,768 UTF-16 code units. Anything else is an internal error: the
    /// caller decides which fixed message the user sees.
    pub fn new(text: impl Into<String>) -> Result<Self> {
        let text = text.into();
        if text.is_empty() || utf16_len(&text) > AI_RESULT_LIMIT {
            return Err(Error::internal("The AI result is empty or exceeds the text limit."));
        }
        Ok(Self { text })
    }
}

/// Removes leading and trailing white space as JavaScript's `trim` defines it, which differs from
/// Rust's definition in U+FEFF and U+0085. An answer of white space only must count as empty on
/// both sides of the contract.
pub(crate) fn trim_ecmascript(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// A property that is a string or is absent. The outer `None` means the property holds anything
/// else, `null` included: an optional property is not a nullable one.
pub(crate) fn optional_string<'a>(object: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match object.get(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text)),
        Some(_) => None,
    }
}

/// Sends one request to an AI endpoint with the response bound and the cancellation every
/// provider uses. The transport never follows a redirect and discards the body of an unsuccessful
/// response unread. The transport's failure stays recognisable for [`was_aborted`].
pub(crate) async fn send(
    transport: &dyn HttpTransport,
    request: HttpRequest,
    cancel: &CancellationToken,
) -> Result<HttpResponse> {
    transport
        .send(request.max_body_bytes(AI_RESPONSE_LIMIT).cancel(Some(cancel.clone())))
        .await
        .map_err(Error::other)
}

/// Whether a failed request ended because it was cancelled or ran out of time, as opposed to the
/// endpoint being unreachable or answering with something unusable.
pub(crate) fn was_aborted(error: &Error, cancel: &CancellationToken) -> bool {
    cancel.is_cancelled()
        || matches!(
            error.downcast_ref::<HttpError>(),
            Some(HttpError::Cancelled | HttpError::Timeout)
        )
}

/// Parses the JSON body of an AI response.
///
/// The transport already refuses a body over the limit it was given. The length is checked again
/// here so the bound holds for any transport.
pub fn read_ai_response(response: &HttpResponse) -> Result<Value> {
    if response.body.len() > AI_RESPONSE_LIMIT {
        return Err(Error::internal("Response limit"));
    }
    Ok(serde_json::from_str(&String::from_utf8_lossy(&response.body))?)
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    instructions: &'a str,
    input: &'a str,
    store: bool,
    tools: [Value; 0],
    max_output_tokens: u32,
}

/// The text of a completed response: every `output_text` part of every assistant message, one
/// per line. `None` when the response is incomplete or has another shape.
fn response_text(response: &Value) -> Option<String> {
    let response = response.as_object()?;
    if response.get("status")?.as_str()? != "completed" {
        return None;
    }
    let output = response.get("output")?.as_array()?;
    if output.len() > 100 {
        return None;
    }
    let mut parts = Vec::new();
    for item in output {
        let item = item.as_object()?;
        let kind = item.get("type")?.as_str()?;
        let role = optional_string(item, "role")?;
        let content = match item.get("content") {
            None => &[][..],
            Some(content) => content.as_array()?,
        };
        for part in content {
            let part = part.as_object()?;
            let part_kind = part.get("type")?.as_str()?;
            let text = optional_string(part, "text")?;
            if kind == "message" && role == Some("assistant") && part_kind == "output_text" {
                parts.push(text.unwrap_or_default());
            }
        }
    }
    Some(parts.join("\n"))
}

/// No tools, URL input, conversation, response persistence, redirects or automatic retries.
pub struct OpenAiProvider {
    transport: SharedHttp,
}

impl OpenAiProvider {
    pub fn new(transport: SharedHttp) -> Self {
        Self { transport }
    }

    async fn respond(
        &self,
        key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let body = serde_json::to_vec(&ResponsesRequest {
            model,
            instructions,
            input: material,
            store: false,
            tools: [],
            max_output_tokens: 4096,
        })?;
        let request = HttpRequest::post(ENDPOINT)
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", "application/json")
            .body(body)
            .timeout(AI_GENERATION_TIMEOUT);
        let response = send(self.transport.as_ref(), request, cancel).await?;
        if !response.ok() {
            return Err(Error::unavailable(match response.status {
                401 | 403 => "OpenAI denied access. Replace the API key and check project permissions.",
                429 => "OpenAI quota or rate limit reached. Check billing or wait before sending again.",
                400 | 404 => "OpenAI rejected the model or request. Configure a text model available to your project.",
                _ => "OpenAI could not complete the request. No automatic retry was made.",
            }));
        }
        let text = response_text(&read_ai_response(&response)?)
            .ok_or_else(|| Error::internal("OpenAI returned an incomplete or unsupported response."))?;
        // A malicious/erroneous service response must never echo the configured credential into IPC.
        Ok(AiResult::new(trim_ecmascript(&text).replace(key, "[redacted]"))?.text)
    }
}

#[async_trait]
impl AiProvider for OpenAiProvider {
    async fn generate(
        &self,
        key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        self.respond(key, model, instructions, material, cancel)
            .await
            .map_err(|error| {
                if error.is_expected() {
                    error
                } else if was_aborted(&error, cancel) {
                    Error::unavailable(
                        "The AI request was cancelled or timed out. Cancellation cannot recall data already sent.",
                    )
                } else {
                    Error::unavailable(
                        "OpenAI is unavailable or returned an incomplete, invalid or oversized response.",
                    )
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::http::HttpMethod;
    use crate::testing::FakeHttp;

    const UNAVAILABLE: &str = "OpenAI is unavailable or returned an incomplete, invalid or oversized response.";
    const ABORTED: &str = "The AI request was cancelled or timed out. Cancellation cannot recall data already sent.";

    fn response(text: &str) -> Value {
        json!({
            "status": "completed",
            "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text }] }],
        })
    }

    fn fixture() -> (Arc<FakeHttp>, OpenAiProvider) {
        let transport = Arc::new(FakeHttp::new());
        (transport.clone(), OpenAiProvider::new(transport))
    }

    async fn generate(provider: &OpenAiProvider, key: &str) -> Result<String> {
        provider
            .generate(key, "model", "p", "d", &CancellationToken::new())
            .await
    }

    fn unavailable(outcome: Result<String>) -> String {
        let error = outcome.unwrap_err();
        let expected = error.as_expected().expect("a failure the user can act on");
        assert_eq!(expected.code, crate::ErrorCode::Unavailable);
        expected.message.clone()
    }

    #[tokio::test]
    async fn sends_only_the_reviewed_input_without_tools_or_storage_and_redacts_the_key() {
        let (transport, provider) = fixture();
        transport.reply_json(200, response("key-secret result"));
        let cancel = CancellationToken::new();
        let text = provider
            .generate("key-secret", "model", "instructions", "diff", &cancel)
            .await
            .unwrap();
        assert_eq!(text, "[redacted] result");
        crate::testing::contract::sample("aiResultSchema", &AiResult::new(text).unwrap());

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.url, "https://api.openai.com/v1/responses");
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.header_value("Authorization"), Some("Bearer key-secret"));
        assert_eq!(request.header_value("Content-Type"), Some("application/json"));
        assert_eq!(request.headers.len(), 2);
        let body = request.body.as_deref().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(body).unwrap(),
            json!({
                "model": "model",
                "instructions": "instructions",
                "input": "diff",
                "store": false,
                "tools": [],
                "max_output_tokens": 4096,
            })
        );
        assert_eq!(
            std::str::from_utf8(body).unwrap(),
            r#"{"model":"model","instructions":"instructions","input":"diff","store":false,"tools":[],"max_output_tokens":4096}"#
        );
        // The response is bounded, an error body is never read, and the request can be cancelled.
        assert_eq!(request.max_body_bytes, 512 * 1024);
        assert_eq!(request.max_error_body_bytes, 0);
        assert_eq!(request.timeout, Duration::from_secs(120));
        cancel.cancel();
        assert!(request.cancel.as_ref().unwrap().is_cancelled());
    }

    #[tokio::test]
    async fn joins_every_assistant_text_part_and_ignores_other_output() {
        let (transport, provider) = fixture();
        transport.reply_json(
            200,
            json!({
                "status": "completed",
                "id": "ignored",
                "output": [
                    { "type": "reasoning", "content": [{ "type": "output_text", "text": "hidden reasoning" }] },
                    { "type": "message", "role": "user", "content": [{ "type": "output_text", "text": "echoed input" }] },
                    { "type": "message", "role": "assistant" },
                    { "type": "message", "role": "assistant", "content": [
                        { "type": "output_text", "text": "  First" },
                        { "type": "refusal", "text": "not text" },
                        { "type": "output_text" },
                        { "type": "output_text", "text": "Second\n" },
                    ] },
                    { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Third \u{feff}" }] },
                ],
            }),
        );
        assert_eq!(generate(&provider, "key").await.unwrap(), "First\n\nSecond\n\nThird");
    }

    #[tokio::test]
    async fn sanitizes_http_failures_and_never_retries() {
        for (status, message) in [
            (
                401,
                "OpenAI denied access. Replace the API key and check project permissions.",
            ),
            (
                403,
                "OpenAI denied access. Replace the API key and check project permissions.",
            ),
            (
                429,
                "OpenAI quota or rate limit reached. Check billing or wait before sending again.",
            ),
            (
                400,
                "OpenAI rejected the model or request. Configure a text model available to your project.",
            ),
            (
                404,
                "OpenAI rejected the model or request. Configure a text model available to your project.",
            ),
            (
                500,
                "OpenAI could not complete the request. No automatic retry was made.",
            ),
            (
                302,
                "OpenAI could not complete the request. No automatic retry was made.",
            ),
        ] {
            let (transport, provider) = fixture();
            for _ in 0..2 {
                transport.reply(HttpResponse::new(status).with_body("secret provider body"));
                let error = generate(&provider, "secret-key").await.unwrap_err();
                assert!(!error.to_string().contains("secret"), "HTTP {status}");
                assert!(!format!("{error:?}").contains("secret"), "HTTP {status}");
                assert_eq!(unavailable(Err(error)), message, "HTTP {status}");
            }
            assert_eq!(transport.request_count(), 2, "HTTP {status}");
        }
    }

    #[tokio::test]
    async fn a_redirect_reported_by_the_transport_is_a_failure_and_is_not_retried() {
        let (transport, provider) = fixture();
        transport.fail(HttpError::Redirect);
        assert_eq!(unavailable(generate(&provider, "secret-key").await), UNAVAILABLE);
        assert_eq!(transport.request_count(), 1);
    }

    #[tokio::test]
    async fn rejects_incomplete_or_unsupported_results() {
        for body in [
            json!({ "status": "incomplete", "output": [] }),
            response(""),
            response(&"x".repeat(33_000)),
            json!({ "output_text": "invalid" }),
        ] {
            let (transport, provider) = fixture();
            transport.reply_json(200, body.clone());
            let message = unavailable(generate(&provider, "secret").await);
            assert!(message.contains("invalid or oversized"), "{body}");
            assert_eq!(message, UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn rejects_shapes_the_response_schema_refuses() {
        let message = |role: Value, text: Value| {
            json!({
                "status": "completed",
                "output": [{ "type": "message", "role": role, "content": [{ "type": "output_text", "text": text }] }],
            })
        };
        let mut too_many = response("text");
        let item = too_many["output"][0].clone();
        too_many["output"] = Value::Array(vec![item; 101]);
        for body in [
            json!([]),
            json!("completed"),
            json!({ "status": "completed" }),
            json!({ "status": "completed", "output": {} }),
            json!({ "status": "completed", "output": [null] }),
            json!({ "status": "completed", "output": [{ "role": "assistant" }] }),
            json!({ "status": "completed", "output": [{ "type": "message", "role": "assistant", "content": null }] }),
            json!({ "status": "completed", "output": [{ "type": "message", "role": "assistant", "content": [{}] }] }),
            message(Value::Null, json!("text")),
            message(json!("assistant"), Value::Null),
            message(json!("assistant"), json!(1)),
            // Only white space, by the renderer's definition of it.
            message(json!("assistant"), json!(" \u{feff}\n")),
            too_many,
        ] {
            let (transport, provider) = fixture();
            transport.reply_json(200, body.clone());
            assert_eq!(unavailable(generate(&provider, "secret").await), UNAVAILABLE, "{body}");
        }

        let mut at_the_limit = response("text");
        let item = json!({ "type": "reasoning" });
        at_the_limit["output"].as_array_mut().unwrap().extend(vec![item; 99]);
        let (transport, provider) = fixture();
        transport.reply_json(200, at_the_limit);
        assert_eq!(generate(&provider, "secret").await.unwrap(), "text");
    }

    #[tokio::test]
    async fn bounds_response_bytes_and_hides_transport_failures() {
        // The transport enforces the limit it is given.
        let (transport, provider) = fixture();
        transport.reply(HttpResponse::new(200).with_body("x".repeat(524_289)));
        let message = unavailable(generate(&provider, "secret-key").await);
        assert!(message.contains("unavailable"));

        // A transport that ignores the limit does not lift it.
        let (transport, provider) = fixture();
        let mut oversized = response("text").to_string();
        oversized.push_str(&" ".repeat(AI_RESPONSE_LIMIT));
        transport.respond_with(move |_| Some(Ok(HttpResponse::new(200).with_body(oversized.clone()))));
        assert_eq!(unavailable(generate(&provider, "secret-key").await), UNAVAILABLE);

        let (transport, provider) = fixture();
        transport.fail(HttpError::Network("secret-key in diagnostic".to_owned()));
        let error = generate(&provider, "secret-key").await.unwrap_err();
        assert!(!format!("{error:?}").contains("secret-key"));
        let message = unavailable(Err(error));
        assert!(message.contains("unavailable"));
        assert!(!message.contains("secret-key"));
    }

    #[tokio::test]
    async fn accepts_a_response_of_exactly_the_byte_limit() {
        let (transport, provider) = fixture();
        let mut body = response("text").to_string();
        body.push_str(&" ".repeat(AI_RESPONSE_LIMIT - body.len()));
        assert_eq!(body.len(), 512 * 1024);
        transport.reply(HttpResponse::new(200).with_body(body));
        assert_eq!(generate(&provider, "secret-key").await.unwrap(), "text");
    }

    #[tokio::test]
    async fn reports_cancellation_and_deadlines_apart_from_an_unavailable_service() {
        let (transport, provider) = fixture();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let outcome = provider.generate("secret-key", "model", "p", "d", &cancelled).await;
        assert_eq!(unavailable(outcome), ABORTED);
        assert_eq!(transport.request_count(), 0);

        for failure in [HttpError::Cancelled, HttpError::Timeout] {
            let (transport, provider) = fixture();
            transport.fail(failure);
            assert_eq!(unavailable(generate(&provider, "secret-key").await), ABORTED);
        }

        // A request cancelled while the answer was in flight reports the cancellation, whatever
        // the transport made of it.
        let (transport, provider) = fixture();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        transport.respond_with(move |_| {
            stop.cancel();
            Some(Err(HttpError::Network("connection reset".to_owned())))
        });
        let outcome = provider.generate("secret-key", "model", "p", "d", &cancel).await;
        assert_eq!(unavailable(outcome), ABORTED);
    }

    #[test]
    fn a_result_holds_one_to_32768_utf16_code_units() {
        assert!(AiResult::new("").is_err());
        assert_eq!(AiResult::new("x").unwrap().text, "x");
        assert!(AiResult::new("x".repeat(32_768)).is_ok());
        assert!(AiResult::new("x".repeat(32_769)).is_err());
        // One astral character is two code units.
        assert!(AiResult::new("😀".repeat(16_384)).is_ok());
        assert!(AiResult::new("😀".repeat(16_385)).is_err());
        assert_eq!(
            serde_json::to_value(AiResult::new("Draft").unwrap()).unwrap(),
            json!({ "text": "Draft" })
        );
        assert!(serde_json::from_value::<AiResult>(json!({ "text": "Draft", "key": "secret" })).is_err());
    }

    #[test]
    fn reads_json_the_way_the_endpoint_sent_it() {
        let read = |body: &[u8]| read_ai_response(&HttpResponse::new(200).with_body(body.to_vec()));
        assert_eq!(read(br#" {"a": 1, "a": 2} "#).unwrap(), json!({ "a": 2 }));
        // Invalid UTF-8 inside a string is replaced, not fatal.
        assert_eq!(read(b"\"a\xffb\"").unwrap(), json!("a\u{fffd}b"));
        assert!(read(b"").is_err());
        assert!(read(b"private malformed JSON").is_err());
        assert!(read(b"{} trailing").is_err());
    }

    #[test]
    fn trims_what_javascript_trims() {
        assert_eq!(trim_ecmascript("\u{feff} \t\r\ntext\u{a0}\u{2028}\u{3000}"), "text");
        // U+0085 is white space to Rust and not to JavaScript.
        assert_eq!(trim_ecmascript("\u{85}text\u{85}"), "\u{85}text\u{85}");
        assert_eq!(trim_ecmascript(" \u{feff} "), "");
    }
}
