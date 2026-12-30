//! The local Ollama adapter: model discovery and chat against the daemon on this machine.
//!
//! Only the fixed loopback address is ever contacted. Material is sent to a model only after the
//! daemon has confirmed that the model is installed locally: a cloud model would forward the diff
//! to a remote host under a local name.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::openai_provider::{
    optional_string, read_ai_response, send, trim_ecmascript, was_aborted, AiProvider, AiResult, AI_GENERATION_TIMEOUT,
};
use crate::error::{Error, Result};
use crate::http::{HttpRequest, SharedHttp};
use crate::ipc::strict;
use crate::text::utf16_len;

/// Most models that are offered for selection (`aiModelsLimit`).
pub const AI_MODELS_LIMIT: usize = 1000;

/// Deadline of one catalogue request, the same limit the AI service puts on model discovery.
pub const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

const API: &str = "http://127.0.0.1:11434/api";

/// Names that select a model hosted by Ollama's cloud, whatever the daemon says about it.
static CLOUD_MODEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:-cloud|:cloud)(?:$|:)").expect("a valid built-in pattern"));

/// Whether `value` is a model name the contract accepts (`aiModelSchema`): an ASCII letter or
/// digit, then up to 127 more characters from letters, digits and `_`, `.`, `:`, `/`, `-`.
///
/// Underscores are common in model tags (`q4_K_M`). A name outside the pattern is one the
/// renderer refuses together with the whole response that carries it, so it never leaves here.
pub fn is_ai_model(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && rest.len() <= 127
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// The installed models as they cross IPC (`aiModelsSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiModels {
    pub models: Vec<String>,
    /// How many more are installed than `models` has room for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub omitted: Option<u32>,
}

impl AiModels {
    /// Keeps the first [`AI_MODELS_LIMIT`] names and counts the others. A name that is not valid is an
    /// internal error, which [`model_discovery_error`] turns into the message the user sees.
    pub fn new(mut models: Vec<String>) -> Result<Self> {
        if !models.iter().all(|model| is_ai_model(model)) {
            return Err(Error::internal("The model catalogue is not valid."));
        }
        let omitted = models.len().saturating_sub(AI_MODELS_LIMIT);
        models.truncate(AI_MODELS_LIMIT);
        Ok(Self {
            models,
            omitted: (omitted > 0).then(|| u32::try_from(omitted).unwrap_or(u32::MAX)),
        })
    }
}

/// The one place a failed model discovery becomes what the user is told.
///
/// An expected failure passes through unchanged. Everything else (a transport failure, an
/// unsuccessful status, a malformed or oversized catalogue, a result that fails validation)
/// becomes one of two fixed `UNAVAILABLE` messages, chosen by whether the request was cancelled
/// or ran out of time. Nothing of the cause is kept: it may contain response data.
///
/// [`LocalAiProvider::list_models`] of [`OllamaProvider`] reports every failure through this
/// function, and the AI service uses it for whatever else fails around that call.
pub fn model_discovery_error(error: Error, cancel: &CancellationToken) -> Error {
    if error.is_expected() {
        error
    } else if was_aborted(&error, cancel) {
        Error::unavailable("Ollama model discovery was cancelled or timed out.")
    } else {
        Error::unavailable("Ollama models could not be loaded. Start the local server on port 11434 and try again.")
    }
}

/// A local adapter: generation, and model discovery where the adapter offers it.
#[async_trait]
pub trait LocalAiProvider: AiProvider {
    /// The names of the locally installed models, sorted and distinct.
    ///
    /// An adapter that only generates keeps this default, so asking it for models never reaches
    /// a live transport.
    async fn list_models(&self, _cancel: &CancellationToken) -> Result<Vec<String>> {
        Err(Error::unavailable("This Ollama adapter cannot list models."))
    }
}

/// One catalogue entry, when it is well formed.
///
/// Each entry is judged on its own, so a model this application cannot name, or an entry whose
/// shape is not understood, is left out without hiding the other installed models. Whether an
/// entry is local can only be decided for a well-formed one, which is why a malformed entry is
/// never listed.
struct CatalogueEntry<'a> {
    name: &'a str,
    model: Option<&'a str>,
    remote_model: Option<&'a str>,
    remote_host: Option<&'a str>,
}

impl<'a> CatalogueEntry<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        let entry = value.as_object()?;
        let name = entry.get("name")?.as_str().filter(|name| is_ai_model(name))?;
        let model = optional_string(entry, "model")?;
        if model.is_some_and(|model| !is_ai_model(model)) {
            return None;
        }
        Some(Self {
            name,
            model,
            remote_model: Self::remote(entry, "remote_model")?,
            remote_host: Self::remote(entry, "remote_host")?,
        })
    }

    /// An optional string of at most 4,096 UTF-16 code units.
    fn remote(entry: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
        let text = optional_string(entry, key)?;
        if text.is_some_and(|text| utf16_len(text) > 4096) {
            return None;
        }
        Some(text)
    }

    fn is_local(&self) -> bool {
        self.remote_model.is_none_or(str::is_empty)
            && self.remote_host.is_none_or(str::is_empty)
            && !CLOUD_MODEL.is_match(self.name)
            && !CLOUD_MODEL.is_match(self.model.unwrap_or_default())
    }
}

#[derive(Serialize)]
struct ShowRequest<'a> {
    model: &'a str,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    stream: bool,
    think: bool,
    keep_alive: u8,
    messages: [ChatMessage<'a>; 2],
    tools: [Value; 0],
    options: ChatOptions,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
struct ChatOptions {
    num_predict: u32,
}

/// Whether the daemon describes the model as hosted elsewhere. `None` when the description has
/// another shape.
fn is_remote(metadata: &Value) -> Option<bool> {
    let metadata = metadata.as_object()?;
    let remote_model = optional_string(metadata, "remote_model")?;
    let remote_host = optional_string(metadata, "remote_host")?;
    Some(remote_model.is_some_and(|value| !value.is_empty()) || remote_host.is_some_and(|value| !value.is_empty()))
}

/// The answer of a finished chat that used no tools. `None` for anything else.
fn chat_text(result: &Value) -> Option<&str> {
    let result = result.as_object()?;
    if result.get("done")? != &Value::Bool(true) {
        return None;
    }
    let message = result.get("message")?.as_object()?;
    if message.get("role")?.as_str()? != "assistant" {
        return None;
    }
    let content = message.get("content")?.as_str()?;
    if let Some(calls) = message.get("tool_calls") {
        if !calls.as_array()?.is_empty() {
            return None;
        }
    }
    Some(content)
}

/// An explicitly configured local daemon; never downloads models or follows redirects.
pub struct OllamaProvider {
    transport: SharedHttp,
}

impl OllamaProvider {
    pub fn new(transport: SharedHttp) -> Self {
        Self { transport }
    }

    async fn installed_models(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        let request = HttpRequest::get(format!("{API}/tags")).timeout(MODEL_DISCOVERY_TIMEOUT);
        let response = send(self.transport.as_ref(), request, cancel).await?;
        if !response.ok() {
            return Err(Error::internal("Local models unavailable"));
        }
        let catalogue = read_ai_response(&response)?;
        let entries = catalogue
            .as_object()
            .and_then(|catalogue| catalogue.get("models"))
            .and_then(Value::as_array)
            .ok_or_else(|| Error::internal("The model catalogue is not valid."))?;
        let names: BTreeSet<&str> = entries
            .iter()
            .filter_map(CatalogueEntry::parse)
            .filter(CatalogueEntry::is_local)
            .map(|entry| entry.name)
            .collect();
        Ok(names.into_iter().map(str::to_owned).collect())
    }

    async fn post(&self, path: &str, body: &impl Serialize, cancel: &CancellationToken) -> Result<Value> {
        let request = HttpRequest::post(format!("{API}/{path}"))
            .header("Content-Type", "application/json")
            .body(serde_json::to_vec(body)?)
            .timeout(AI_GENERATION_TIMEOUT);
        let response = send(self.transport.as_ref(), request, cancel).await?;
        if !response.ok() {
            return Err(Error::internal("Local model unavailable"));
        }
        read_ai_response(&response)
    }

    async fn chat(
        &self,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let metadata = self.post("show", &ShowRequest { model }, cancel).await?;
        let remote = is_remote(&metadata).ok_or_else(|| Error::internal("The model description is not valid."))?;
        if remote || CLOUD_MODEL.is_match(model) {
            return Err(Error::unavailable(
                "Choose a locally installed Ollama model. Cloud models are not supported by the local adapter.",
            ));
        }
        let result = self
            .post(
                "chat",
                &ChatRequest {
                    model,
                    stream: false,
                    think: false,
                    keep_alive: 0,
                    messages: [
                        ChatMessage {
                            role: "system",
                            content: instructions,
                        },
                        ChatMessage {
                            role: "user",
                            content: material,
                        },
                    ],
                    tools: [],
                    options: ChatOptions { num_predict: 4096 },
                },
                cancel,
            )
            .await?;
        let content = chat_text(&result).ok_or_else(|| Error::internal("The chat result is not valid."))?;
        Ok(AiResult::new(trim_ecmascript(content))?.text)
    }
}

#[async_trait]
impl AiProvider for OllamaProvider {
    async fn generate(
        &self,
        _key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        self.chat(model, instructions, material, cancel).await.map_err(|error| {
            if error.is_expected() {
                error
            } else if was_aborted(&error, cancel) {
                Error::unavailable("The local AI request was cancelled or timed out.")
            } else {
                Error::unavailable(
                    "Ollama is unavailable or returned an invalid response. Start the local server on port 11434 and install the selected model first.",
                )
            }
        })
    }
}

#[async_trait]
impl LocalAiProvider for OllamaProvider {
    async fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        self.installed_models(cancel)
            .await
            .map_err(|error| model_discovery_error(error, cancel))
    }
}

#[cfg(test)]
mod tests;
