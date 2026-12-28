use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::http::{HttpError, HttpMethod, HttpResponse, HttpTransport};
use crate::testing::FakeHttp;

const NOT_LOADED: &str = "Ollama models could not be loaded. Start the local server on port 11434 and try again.";
const DISCOVERY_ABORTED: &str = "Ollama model discovery was cancelled or timed out.";
const UNAVAILABLE: &str = "Ollama is unavailable or returned an invalid response. Start the local server on port 11434 and install the selected model first.";
const GENERATION_ABORTED: &str = "The local AI request was cancelled or timed out.";

fn fixture() -> (Arc<FakeHttp>, OllamaProvider) {
    let transport = Arc::new(FakeHttp::new());
    (transport.clone(), OllamaProvider::new(transport))
}

fn unavailable<T: std::fmt::Debug>(outcome: Result<T>) -> String {
    let error = outcome.unwrap_err();
    let expected = error.as_expected().expect("a failure the user can act on");
    assert_eq!(expected.code, crate::ErrorCode::Unavailable);
    expected.message.clone()
}

async fn list(body: Value) -> Result<Vec<String>> {
    let (transport, provider) = fixture();
    transport.reply_json(200, body);
    provider.list_models(&CancellationToken::new()).await
}

async fn generate(provider: &OllamaProvider, model: &str, material: &str) -> Result<String> {
    provider
        .generate("", model, "", material, &CancellationToken::new())
        .await
}

#[test]
fn a_model_name_follows_the_contract_pattern_underscores_included() {
    for name in [
        "a",
        "7",
        "alpha:7b",
        "zeta:latest",
        "library/llama3.2:3b-instruct-fp16",
        "hf.co/owner/Model-GGUF:Q4_K_M",
        "llama3:8b-instruct-q4_K_M",
        "my_model",
        "a_",
        &format!("a{}", "_".repeat(127)),
        &"a".repeat(128),
    ] {
        assert!(is_ai_model(name), "{name}");
    }
    for name in [
        "",
        "_model",
        "-model",
        ".model",
        ":model",
        "/model",
        "invalid name",
        "model\n",
        "model\t",
        "modèle",
        "model@sha256",
        "model+1",
        "model\\tag",
        "модель",
        &"a".repeat(129),
    ] {
        assert!(!is_ai_model(name), "{name:?}");
    }
}

#[tokio::test]
async fn uses_only_the_fixed_loopback_catalogue_and_returns_sorted_distinct_local_names() {
    let (transport, provider) = fixture();
    transport.reply_json(
        200,
        json!({
            "models": [
                { "name": "zeta:latest", "model": "zeta:latest", "details": { "family": "llama" } },
                { "name": "alpha:7b" },
                { "name": "zeta:latest" },
                { "name": "remote-cloud:latest" },
                { "name": "remote:cloud" },
                { "name": "remote:CLOUD:latest" },
                { "name": "alias", "model": "remote-cloud:latest" },
                { "name": "alias-with-host", "remote_host": "https://remote.example" },
                { "name": "alias-with-model", "remote_model": "remote" },
            ],
        }),
    );
    let cancel = CancellationToken::new();
    let models = provider.list_models(&cancel).await.unwrap();
    assert_eq!(models, ["alpha:7b", "zeta:latest"]);
    crate::testing::contract::sample("aiModelsSchema", &AiModels::new(models).unwrap());

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.url, "http://127.0.0.1:11434/api/tags");
    assert_eq!(request.method, HttpMethod::Get);
    assert!(request.headers.is_empty());
    assert!(request.body.is_none());
    assert_eq!(request.timeout, Duration::from_secs(10));
    cancel.cancel();
    assert!(request.cancel.as_ref().unwrap().is_cancelled());
}

#[tokio::test]
async fn accepts_a_reachable_server_with_no_installed_models() {
    let models = list(json!({ "models": [] })).await.unwrap();
    assert!(models.is_empty());
    crate::testing::contract::sample("aiModelsSchema", &AiModels::new(models).unwrap());
}

#[tokio::test]
async fn lists_models_whose_names_contain_underscores() {
    let models = list(json!({
        "models": [
            { "name": "llama3:8b-instruct-q4_K_M", "model": "llama3:8b-instruct-q4_K_M" },
            { "name": "hf.co/owner/Model_GGUF:Q5_K_S" },
            { "name": "my_model:latest" },
            { "name": "plain:latest", "model": "plain_alias:latest" },
            // An underscore is not a way around the cloud filter.
            { "name": "my_model-cloud" },
            { "name": "remote_alias", "remote_host": "https://remote.example" },
        ],
    }))
    .await
    .unwrap();
    assert_eq!(
        models,
        [
            "hf.co/owner/Model_GGUF:Q5_K_S",
            "llama3:8b-instruct-q4_K_M",
            "my_model:latest",
            "plain:latest",
        ]
    );
    // The provider's own result passes the validation the service applies before IPC, and the
    // renderer's schema.
    let catalogue = AiModels::new(models.clone()).unwrap();
    assert_eq!(catalogue.models, models);
    crate::testing::contract::sample("aiModelsSchema", &catalogue);
}

#[tokio::test]
async fn skips_a_malformed_entry_and_returns_the_others() {
    let models = list(json!({
        "models": [
            { "name": "first:latest" },
            { "model": "missing-name" },
            { "name": "second:latest", "model": "second:latest", "size": 42 },
            { "name": "third:latest" },
        ],
    }))
    .await
    .unwrap();
    assert_eq!(models, ["first:latest", "second:latest", "third:latest"]);
}

#[tokio::test]
async fn judges_every_catalogue_entry_on_its_own() {
    let models = list(json!({
        "models": [
            null,
            "local:latest",
            7,
            [],
            {},
            { "name": null },
            { "name": 7 },
            { "name": "" },
            { "name": "invalid name" },
            { "name": "_leading-underscore" },
            { "name": "a".repeat(129) },
            { "name": "bad-model-field", "model": "invalid name" },
            { "name": "null-model-field", "model": null },
            { "name": "numeric-model-field", "model": 7 },
            { "name": "boolean-host", "remote_host": true },
            { "name": "null-host", "remote_host": null },
            { "name": "null-remote-model", "remote_model": null },
            { "name": "long-host", "remote_host": "h".repeat(4097) },
            { "name": "long-remote-model", "remote_model": "m".repeat(4097) },
            { "name": "kept:latest" },
            { "name": "also-kept", "remote_host": "", "remote_model": "" },
        ],
    }))
    .await
    .unwrap();
    assert_eq!(models, ["also-kept", "kept:latest"]);
}

#[tokio::test]
async fn a_catalogue_of_only_malformed_entries_lists_no_models() {
    for entry in [
        json!({ "model": "missing-name" }),
        json!({ "name": "invalid name" }),
        json!({ "name": "a".repeat(129) }),
        json!({ "name": "local", "remote_host": true }),
    ] {
        let models = list(json!({ "models": [entry.clone()] })).await.unwrap();
        assert!(models.is_empty(), "{entry}");
    }
}

#[tokio::test]
async fn rejects_malformed_and_excessive_catalogues_without_exposing_response_data() {
    for body in [
        json!({}),
        json!({ "models": null }),
        json!({ "models": {} }),
        json!({ "models": "private response data" }),
        json!([{ "name": "local" }]),
        json!("private response data"),
        json!(null),
        json!({ "models": vec![json!({ "name": "local" }); AI_MODELS_LIMIT + 1] }),
        // The bound is on the catalogue the server sent, not on what is left of it.
        json!({ "models": vec![json!({ "name": "invalid name" }); AI_MODELS_LIMIT + 1] }),
    ] {
        let label = body.to_string().chars().take(60).collect::<String>();
        let error = list(body).await.unwrap_err();
        assert!(!format!("{error:?}").contains("private"), "{label}");
        assert_eq!(unavailable::<()>(Err(error)), NOT_LOADED, "{label}");
    }
}

#[tokio::test]
async fn accepts_a_catalogue_of_exactly_the_entry_limit() {
    let entries: Vec<Value> = (0..AI_MODELS_LIMIT)
        .map(|index| json!({ "name": format!("model-{index:04}") }))
        .collect();
    let models = list(json!({ "models": entries })).await.unwrap();
    assert_eq!(models.len(), AI_MODELS_LIMIT);
    assert_eq!(models[0], "model-0000");
    assert_eq!(models[AI_MODELS_LIMIT - 1], "model-0999");
    assert!(AiModels::new(models).is_ok());
}

#[tokio::test]
async fn bounds_response_bytes() {
    // The transport is told the limit and refuses what exceeds it.
    let (transport, provider) = fixture();
    transport.reply(HttpResponse::new(200).with_body(vec![0_u8; 512 * 1024 + 1]));
    let outcome = provider.list_models(&CancellationToken::new()).await;
    assert!(unavailable(outcome).contains("Ollama models could not be loaded"));
    assert_eq!(transport.requests()[0].max_body_bytes, 512 * 1024);

    // A transport that ignores the limit does not lift it.
    let (transport, provider) = fixture();
    let mut oversized = json!({ "models": [{ "name": "local" }] }).to_string();
    oversized.push_str(&" ".repeat(512 * 1024));
    transport.respond_with(move |_| Some(Ok(HttpResponse::new(200).with_body(oversized.clone()))));
    let outcome = provider.list_models(&CancellationToken::new()).await;
    assert_eq!(unavailable(outcome), NOT_LOADED);
}

#[tokio::test]
async fn discards_an_unsuccessful_http_response() {
    for status in [302, 404, 500] {
        let (transport, provider) = fixture();
        transport.reply(HttpResponse::new(status).with_body("private server diagnostics"));
        let error = provider.list_models(&CancellationToken::new()).await.unwrap_err();
        assert!(!format!("{error:?}").contains("private"), "HTTP {status}");
        assert!(
            unavailable::<()>(Err(error)).contains("Ollama models could not be loaded"),
            "HTTP {status}"
        );
        // The body of an unsuccessful response is never read.
        assert_eq!(transport.requests()[0].max_error_body_bytes, 0);
        assert_eq!(transport.request_count(), 1);
    }
    // The real transport reports a redirect as a failure of its own instead of a status.
    let (transport, provider) = fixture();
    transport.fail(HttpError::Redirect);
    assert_eq!(
        unavailable(provider.list_models(&CancellationToken::new()).await),
        NOT_LOADED
    );
}

#[tokio::test]
async fn sanitizes_malformed_json_and_transport_errors() {
    let (transport, provider) = fixture();
    transport.reply(HttpResponse::new(200).with_body("private malformed JSON"));
    transport.fail(HttpError::Network("private network details".to_owned()));
    for _ in 0..2 {
        let error = provider.list_models(&CancellationToken::new()).await.unwrap_err();
        assert!(!format!("{error:?}").contains("private"));
        assert_eq!(unavailable::<()>(Err(error)), NOT_LOADED);
    }
    assert_eq!(transport.request_count(), 2);
}

#[tokio::test]
async fn reports_a_cancelled_or_timed_out_discovery_as_such() {
    let (transport, provider) = fixture();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(unavailable(provider.list_models(&cancelled).await), DISCOVERY_ABORTED);
    assert_eq!(transport.request_count(), 0);

    for failure in [HttpError::Cancelled, HttpError::Timeout] {
        let (transport, provider) = fixture();
        transport.fail(failure);
        assert_eq!(
            unavailable(provider.list_models(&CancellationToken::new()).await),
            DISCOVERY_ABORTED
        );
    }

    // Cancelled while the answer was in flight: the transport's own account does not matter.
    let (transport, provider) = fixture();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    transport.respond_with(move |_| {
        stop.cancel();
        Some(Err(HttpError::Network("private abort details".to_owned())))
    });
    assert_eq!(unavailable(provider.list_models(&cancel).await), DISCOVERY_ABORTED);
}

/// A server that accepts the connection and never answers. Like the real transport, it gives up
/// at the request's deadline or when the request is cancelled.
struct Stalled;

#[async_trait]
impl HttpTransport for Stalled {
    async fn send(&self, request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
        let cancel = request.cancel.clone().unwrap_or_default();
        tokio::select! {
            () = cancel.cancelled() => Err(HttpError::Cancelled),
            () = tokio::time::sleep(request.timeout) => Err(HttpError::Timeout),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_a_stalled_catalogue_request_after_ten_seconds() {
    let provider = OllamaProvider::new(Arc::new(Stalled));
    let started = tokio::time::Instant::now();
    let outcome = provider.list_models(&CancellationToken::new()).await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    let message = unavailable(outcome);
    assert!(message.contains("cancelled or timed out"));
    assert_eq!(message, DISCOVERY_ABORTED);

    // Cancelling ends the wait at once.
    let cancel = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancel.cancel();
    };
    let (outcome, ()) = tokio::join!(provider.list_models(&cancel), stop);
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(unavailable(outcome), DISCOVERY_ABORTED);
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_a_stalled_generation_at_its_deadline() {
    let provider = OllamaProvider::new(Arc::new(Stalled));
    let started = tokio::time::Instant::now();
    let outcome = generate(&provider, "local", "diff").await;
    assert_eq!(started.elapsed(), Duration::from_secs(120));
    assert_eq!(unavailable(outcome), GENERATION_ABORTED);
}

#[test]
fn one_function_maps_every_discovery_failure() {
    let active = CancellationToken::new();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let message = |error: Error, cancel: &CancellationToken| {
        let mapped = model_discovery_error(error, cancel);
        let expected = mapped.as_expected().expect("always an expected failure");
        assert_eq!(expected.code, crate::ErrorCode::Unavailable);
        expected.message.clone()
    };

    assert_eq!(message(Error::internal("private detail"), &active), NOT_LOADED);
    assert_eq!(
        message(std::io::Error::other("private detail").into(), &active),
        NOT_LOADED
    );
    assert_eq!(
        message(Error::other(HttpError::Network("private detail".to_owned())), &active),
        NOT_LOADED
    );
    assert_eq!(message(Error::other(HttpError::BodyTooLarge), &active), NOT_LOADED);
    assert_eq!(message(Error::other(HttpError::Redirect), &active), NOT_LOADED);
    assert_eq!(message(Error::other(HttpError::Timeout), &active), DISCOVERY_ABORTED);
    assert_eq!(message(Error::other(HttpError::Cancelled), &active), DISCOVERY_ABORTED);
    assert_eq!(
        message(Error::internal("private detail"), &cancelled),
        DISCOVERY_ABORTED
    );
    // A result that fails the validation before IPC is a discovery failure like any other.
    assert_eq!(
        message(AiModels::new(vec!["invalid name".to_owned()]).unwrap_err(), &active),
        NOT_LOADED
    );
    // A failure that is already written for the user is not rewritten, cancelled or not.
    for cancel in [&active, &cancelled] {
        assert_eq!(
            message(Error::unavailable("The AI request was cancelled or timed out."), cancel),
            "The AI request was cancelled or timed out."
        );
        let invalid = model_discovery_error(Error::invalid_request("Not a provider."), cancel);
        assert_eq!(invalid.as_expected().unwrap().code, crate::ErrorCode::InvalidRequest);
    }
}

#[test]
fn a_catalogue_for_ipc_holds_valid_names_within_the_limit() {
    assert_eq!(AiModels::new(Vec::new()).unwrap().models, Vec::<String>::new());
    assert!(AiModels::new(vec!["local:latest".to_owned(), "q4_K_M".to_owned()]).is_ok());
    assert!(AiModels::new(vec!["invalid name".to_owned()]).is_err());
    assert!(AiModels::new(vec!["local".to_owned(), String::new()]).is_err());
    assert!(AiModels::new(vec!["local".to_owned(); AI_MODELS_LIMIT]).is_ok());
    assert!(AiModels::new(vec!["local".to_owned(); AI_MODELS_LIMIT + 1]).is_err());
    assert_eq!(
        serde_json::to_value(AiModels::new(vec!["local:latest".to_owned()]).unwrap()).unwrap(),
        json!({ "models": ["local:latest"] })
    );
    assert!(serde_json::from_value::<AiModels>(json!({ "models": ["local"], "credential": "secret" })).is_err());
}

#[tokio::test]
async fn an_adapter_that_only_generates_cannot_list_models() {
    struct GenerationOnly;
    #[async_trait]
    impl AiProvider for GenerationOnly {
        async fn generate(&self, _: &str, _: &str, _: &str, _: &str, _: &CancellationToken) -> Result<String> {
            Ok("Local output".to_owned())
        }
    }
    impl LocalAiProvider for GenerationOnly {}

    let local: Arc<dyn LocalAiProvider> = Arc::new(GenerationOnly);
    let cancel = CancellationToken::new();
    let message = unavailable(local.list_models(&cancel).await);
    assert!(message.contains("cannot list models"));
    assert_eq!(message, "This Ollama adapter cannot list models.");
    // The mapping leaves that explanation as it is.
    let mapped = model_discovery_error(local.list_models(&cancel).await.unwrap_err(), &cancel);
    assert_eq!(mapped.to_string(), "This Ollama adapter cannot list models.");
    assert_eq!(
        local.generate("", "model", "", "", &cancel).await.unwrap(),
        "Local output"
    );
}

#[tokio::test]
async fn checks_local_metadata_before_sending_material_and_requests_no_tools_streaming_or_retained_model() {
    let (transport, provider) = fixture();
    transport.reply_json(200, json!({ "details": { "family": "llama" } }));
    transport.reply_json(
        200,
        json!({ "done": true, "message": { "role": "assistant", "content": "Local draft" } }),
    );
    let cancel = CancellationToken::new();
    let text = provider
        .generate("", "local-model", "Instructions", "private diff", &cancel)
        .await
        .unwrap();
    assert_eq!(text, "Local draft");
    crate::testing::contract::sample("aiResultSchema", &AiResult::new(text).unwrap());

    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    let show = &requests[0];
    assert_eq!(show.url, "http://127.0.0.1:11434/api/show");
    assert_eq!(show.method, HttpMethod::Post);
    let show_body = std::str::from_utf8(show.body.as_deref().unwrap()).unwrap();
    assert!(!show_body.contains("private diff"));
    assert_eq!(show_body, r#"{"model":"local-model"}"#);

    let chat = &requests[1];
    assert_eq!(chat.url, "http://127.0.0.1:11434/api/chat");
    assert_eq!(chat.method, HttpMethod::Post);
    assert_eq!(chat.header_value("Content-Type"), Some("application/json"));
    assert_eq!(chat.headers.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(chat.body.as_deref().unwrap()).unwrap(),
        json!({
            "model": "local-model",
            "stream": false,
            "think": false,
            "keep_alive": 0,
            "messages": [
                { "role": "system", "content": "Instructions" },
                { "role": "user", "content": "private diff" },
            ],
            "tools": [],
            "options": { "num_predict": 4096 },
        })
    );
    assert_eq!(
        std::str::from_utf8(chat.body.as_deref().unwrap()).unwrap(),
        concat!(
            r#"{"model":"local-model","stream":false,"think":false,"keep_alive":0,"#,
            r#""messages":[{"role":"system","content":"Instructions"},{"role":"user","content":"private diff"}],"#,
            r#""tools":[],"options":{"num_predict":4096}}"#
        )
    );
    for request in &requests {
        assert_eq!(request.max_body_bytes, 512 * 1024);
        assert_eq!(request.max_error_body_bytes, 0);
        assert_eq!(request.timeout, Duration::from_secs(120));
        assert!(!request.cancel.as_ref().unwrap().is_cancelled());
    }
}

#[tokio::test]
async fn refuses_cloud_metadata_before_transmitting_the_diff() {
    for metadata in [
        json!({ "remote_model": "model" }),
        json!({ "remote_host": "https://remote.test" }),
    ] {
        let (transport, provider) = fixture();
        transport.reply_json(200, metadata.clone());
        let message = unavailable(generate(&provider, "alias", "secret diff").await);
        assert!(message.contains("locally installed"), "{metadata}");
        assert_eq!(
            message,
            "Choose a locally installed Ollama model. Cloud models are not supported by the local adapter."
        );
        assert_eq!(transport.request_count(), 1);
        let sent = transport.requests()[0].body.clone().unwrap();
        assert!(!String::from_utf8(sent).unwrap().contains("secret diff"));
    }
}

#[tokio::test]
async fn refuses_a_cloud_model_name_before_transmitting_the_diff() {
    for model in [
        "gpt-oss:120b-cloud",
        "remote:cloud",
        "remote:CLOUD:latest",
        "big-cloud:latest",
    ] {
        let (transport, provider) = fixture();
        transport.reply_json(200, json!({ "remote_model": "", "remote_host": "" }));
        let message = unavailable(generate(&provider, model, "secret diff").await);
        assert!(message.contains("locally installed"), "{model}");
        assert_eq!(transport.request_count(), 1);
    }
    // A name that merely mentions the word is a local model.
    let (transport, provider) = fixture();
    transport.reply_json(200, json!({}));
    transport.reply_json(
        200,
        json!({ "done": true, "message": { "role": "assistant", "content": "Draft" } }),
    );
    assert_eq!(generate(&provider, "cloudy:latest", "diff").await.unwrap(), "Draft");
}

#[tokio::test]
async fn rejects_unavailable_incomplete_and_oversized_responses() {
    for response in [
        HttpResponse::new(404).with_body("secret error"),
        HttpResponse::new(200).with_json(&json!({ "done": false, "message": { "content": "partial" } })),
        HttpResponse::new(200).with_body("x".repeat(600_000)),
    ] {
        let (transport, provider) = fixture();
        transport.reply_json(200, json!({}));
        transport.reply(response.clone());
        let error = generate(&provider, "local", "diff").await.unwrap_err();
        assert!(!format!("{error:?}").contains("secret"));
        let message = unavailable::<()>(Err(error));
        assert!(message.contains("Ollama is unavailable"), "HTTP {}", response.status);
        assert_eq!(message, UNAVAILABLE);
        assert_eq!(transport.request_count(), 2);
    }
}

#[tokio::test]
async fn rejects_model_descriptions_and_chat_results_of_another_shape() {
    for metadata in [
        json!([]),
        json!("local"),
        json!(null),
        json!({ "remote_model": null }),
        json!({ "remote_host": false }),
        json!({ "remote_model": 7 }),
    ] {
        let (transport, provider) = fixture();
        transport.reply_json(200, metadata.clone());
        assert_eq!(
            unavailable(generate(&provider, "local", "secret diff").await),
            UNAVAILABLE,
            "{metadata}"
        );
        // The diff is not sent to a model whose description cannot be read.
        assert_eq!(transport.request_count(), 1, "{metadata}");
    }

    let message = |message: Value| json!({ "done": true, "message": message });
    for result in [
        json!({ "message": { "role": "assistant", "content": "no done flag" } }),
        json!({ "done": "true", "message": { "role": "assistant", "content": "text flag" } }),
        json!({ "done": 1, "message": { "role": "assistant", "content": "numeric flag" } }),
        json!({ "done": true }),
        message(json!("text")),
        message(json!({ "content": "no role" })),
        message(json!({ "role": "tool", "content": "another role" })),
        message(json!({ "role": "assistant" })),
        message(json!({ "role": "assistant", "content": null })),
        message(json!({ "role": "assistant", "content": "" })),
        message(json!({ "role": "assistant", "content": " \n\u{feff}" })),
        message(json!({ "role": "assistant", "content": "x".repeat(32_769) })),
        message(json!({ "role": "assistant", "content": "tool use", "tool_calls": [{ "function": {} }] })),
        message(json!({ "role": "assistant", "content": "null tools", "tool_calls": null })),
        message(json!({ "role": "assistant", "content": "tools of another type", "tool_calls": {} })),
    ] {
        let (transport, provider) = fixture();
        transport.reply_json(200, json!({}));
        transport.reply_json(200, result.clone());
        let label = result.to_string().chars().take(80).collect::<String>();
        assert_eq!(
            unavailable(generate(&provider, "local", "diff").await),
            UNAVAILABLE,
            "{label}"
        );
    }

    let (transport, provider) = fixture();
    transport.reply_json(200, json!({}));
    transport.reply_json(
        200,
        message(json!({ "role": "assistant", "content": "  Draft\n", "tool_calls": [], "thinking": "" })),
    );
    assert_eq!(generate(&provider, "local", "diff").await.unwrap(), "Draft");
}

#[tokio::test]
async fn reports_a_cancelled_or_timed_out_generation_as_such() {
    let (transport, provider) = fixture();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let outcome = provider.generate("", "local", "", "diff", &cancelled).await;
    assert_eq!(unavailable(outcome), GENERATION_ABORTED);
    assert_eq!(transport.request_count(), 0);

    for failure in [HttpError::Cancelled, HttpError::Timeout] {
        // While describing the model, and while generating.
        let (transport, provider) = fixture();
        transport.fail(failure.clone());
        assert_eq!(
            unavailable(generate(&provider, "local", "diff").await),
            GENERATION_ABORTED
        );

        let (transport, provider) = fixture();
        transport.reply_json(200, json!({}));
        transport.fail(failure);
        assert_eq!(
            unavailable(generate(&provider, "local", "diff").await),
            GENERATION_ABORTED
        );
    }

    let (transport, provider) = fixture();
    transport.fail(HttpError::Network("connection refused".to_owned()));
    assert_eq!(unavailable(generate(&provider, "local", "diff").await), UNAVAILABLE);
    assert_eq!(transport.request_count(), 1);
}
