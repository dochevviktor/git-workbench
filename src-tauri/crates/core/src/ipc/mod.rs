//! The request boundary between a window and the backend.
//!
//! The shell exposes one entry point. A request names one of the contract's stable channels and
//! carries a JSON payload; the router finds the handler, deserializes and validates the payload,
//! and returns the contract's result envelope. Nothing here executes a command the renderer chose:
//! each channel is a named capability with a typed payload.

pub mod channels;
pub mod inspector;
pub mod strict;
pub mod validate;

use std::any::TypeId;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::error::{BackendError, Error, ErrorCode, Result, INTERNAL_ERROR_MESSAGE};
pub use crate::operations::registry::OwnerId;
pub use inspector::{can_invoke_inspector, InspectorKind};
pub use validate::{Invalid, RepositorySession, Validate, Validation};

/// What kind of window sent a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKind {
    Main,
    Inspector(InspectorKind),
}

/// The window a request came from, as the shell authenticated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Caller {
    pub owner_id: OwnerId,
    pub kind: WindowKind,
}

impl Caller {
    pub fn main(owner_id: OwnerId) -> Self {
        Self {
            owner_id,
            kind: WindowKind::Main,
        }
    }
}

/// `IpcResult` of the contract: `{ ok: true, value }` or `{ ok: false, error: { code, message } }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Envelope {
    Success { ok: bool, value: Value },
    Failure { ok: bool, error: BackendError },
}

impl Envelope {
    pub fn success(value: Value) -> Self {
        Self::Success { ok: true, value }
    }

    pub fn failure(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Failure {
            ok: false,
            error: BackendError::new(code, message),
        }
    }

    /// Expected failures cross the boundary as they are. Everything else is logged by the caller
    /// and replaced by a generic message, so internal detail never reaches a window.
    pub fn from_error(error: &Error) -> Self {
        match error.as_expected() {
            Some(expected) => Self::Failure {
                ok: false,
                error: expected.clone(),
            },
            None => Self::failure(ErrorCode::InternalError, INTERNAL_ERROR_MESSAGE),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Success { .. })
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Handler = Arc<dyn Fn(Caller, Value) -> BoxFuture<Result<Value>> + Send + Sync>;

/// Receives the detail of a failure that is not shown to the user.
pub type FailureLog = Arc<dyn Fn(&str, &Error) + Send + Sync>;

/// Maps channel names to typed handlers.
#[derive(Default)]
pub struct Router {
    handlers: HashMap<&'static str, Handler>,
    log: Option<FailureLog>,
    record_samples: bool,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_failure_log(mut self, log: FailureLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Records every successful request for the contract conformance test when
    /// `GW_CONTRACT_SAMPLES` is set. Only routers that hold the real handlers turn this on.
    pub fn with_contract_samples(mut self) -> Self {
        self.record_samples = true;
        self
    }

    /// Registers the handler of one channel.
    ///
    /// `Input` is deserialized strictly and validated before the handler runs; a payload that does
    /// not fit is answered with `INVALID_REQUEST` and never reaches it. A channel without input
    /// takes `()`, which accepts only an absent payload.
    ///
    /// # Panics
    ///
    /// When the channel is not part of the contract or is registered twice: both are programming
    /// errors that must fail at startup, not at the first request.
    pub fn register<Input, Output, Handle, Fut>(&mut self, channel: &'static str, handle: Handle)
    where
        Input: DeserializeOwned + Validate + Send + 'static,
        Output: Serialize + 'static,
        Handle: Fn(Caller, Input) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Output>> + Send + 'static,
    {
        assert!(
            channels::REQUESTS.contains(&channel),
            "{channel} is not a contract channel"
        );
        let handle = Arc::new(handle);
        let handler: Handler = Arc::new(move |caller, payload| {
            let handle = Arc::clone(&handle);
            Box::pin(async move {
                let input: Input = if TypeId::of::<Input>() == TypeId::of::<()>() {
                    // `()` would also accept `null`; the contract's `z.undefined()` does not.
                    match payload {
                        Value::Null => serde_json::from_value(Value::Null)?,
                        _ => return Err(invalid_payload()),
                    }
                } else if payload.is_object() {
                    serde_json::from_value(payload).map_err(|_| invalid_payload())?
                } else {
                    // Every contract input is an object. serde would also read a struct from an
                    // array of its fields, which the renderer's strict schema never accepts.
                    return Err(invalid_payload());
                };
                input.validate().map_err(|_| invalid_payload())?;
                let output = handle(caller, input).await?;
                Ok(serde_json::to_value(output)?)
            })
        });
        let previous = self.handlers.insert(channel, handler);
        assert!(previous.is_none(), "{channel} is registered twice");
    }

    pub fn has(&self, channel: &str) -> bool {
        self.handlers.contains_key(channel)
    }

    /// Contract channels that have no handler yet, in contract order.
    pub fn missing(&self) -> Vec<&'static str> {
        channels::REQUESTS
            .iter()
            .copied()
            .filter(|channel| !self.has(channel))
            .collect()
    }

    /// Runs one request to its envelope. This never fails and never panics the caller: an unknown
    /// channel, a refused payload and a handler error all become a failure envelope.
    pub async fn dispatch(&self, caller: Caller, channel: &str, payload: Value) -> Envelope {
        if let WindowKind::Inspector(kind) = caller.kind {
            if !can_invoke_inspector(kind, channel, &payload) {
                return Envelope::failure(ErrorCode::Forbidden, "The request is not available in this window.");
            }
        }
        let Some(handler) = self.handlers.get(channel) else {
            return Envelope::failure(ErrorCode::InvalidRequest, "The request is not supported.");
        };
        let sample = if self.record_samples {
            samples::input(channel, &payload)
        } else {
            None
        };
        match handler(caller, payload).await {
            Ok(value) => {
                samples::record(channel, sample, &value);
                Envelope::success(value)
            }
            Err(error) => {
                if !error.is_expected() {
                    if let Some(log) = &self.log {
                        log(channel, &error);
                    }
                }
                Envelope::from_error(&error)
            }
        }
    }
}

fn invalid_payload() -> Error {
    Error::invalid_request("The request was not valid.")
}

/// Records real request/response pairs for the contract conformance test.
///
/// When `GW_CONTRACT_SAMPLES` names a directory, every successful request appends one JSON line to a
/// file there. `tests/contract/rust-samples.test.ts` then parses each recorded input and output
/// with the zod schema of its channel, which is what keeps the Rust types and the shared contract
/// in agreement. Nothing is recorded in a normal run.
mod samples {
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    use serde_json::{json, Value};

    fn directory() -> Option<&'static PathBuf> {
        static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();
        DIRECTORY
            .get_or_init(|| {
                std::env::var_os("GW_CONTRACT_SAMPLES")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .as_ref()
    }

    pub fn input(channel: &str, payload: &Value) -> Option<Value> {
        directory().map(|_| json!({ "channel": channel, "input": payload }))
    }

    pub fn record(_channel: &str, sample: Option<Value>, output: &Value) {
        let (Some(directory), Some(mut sample)) = (directory(), sample) else {
            return;
        };
        sample["output"] = output.clone();
        // An absent payload is `undefined` for the renderer, which JSON cannot spell.
        if sample["input"].is_null() {
            sample.as_object_mut().expect("a sample is an object").remove("input");
        }
        // One line, one write, one writer at a time: tests record from many threads, and a line
        // written in pieces would be interleaved with another test's.
        static WRITING: Mutex<()> = Mutex::new(());
        let line = format!("{sample}\n");
        let _writing = WRITING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = std::fs::create_dir_all(directory);
        let path = directory.join(format!("requests-{}.jsonl", std::process::id()));
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rename {
        id: String,
        name: String,
    }

    impl Validate for Rename {
        fn validate(&self) -> Validation {
            validate::check(validate::is_repository_id(&self.id), "id")?;
            validate::len_between(&self.name, 1, 8, "name")
        }
    }

    fn router() -> Router {
        let mut router = Router::new();
        router.register(channels::APP_GET_INFO, |caller: Caller, (): ()| async move {
            Ok(json!({ "owner": caller.owner_id }))
        });
        router.register(channels::REPOSITORY_CLOSE, |_, input: RepositorySession| async move {
            if input.id.ends_with('f') {
                return Err(Error::not_open("The repository is not open."));
            }
            Ok(())
        });
        router.register(channels::REPOSITORY_OPEN, |_, input: Rename| async move {
            Ok(Some(input.name))
        });
        router.register(channels::GIT_GET_INFO, |_, (): ()| async move {
            Err::<(), _>(Error::internal("secret detail: /home/user/.ssh/id_ed25519"))
        });
        router
    }

    fn repository(tag: char) -> String {
        format!("repo-{}", tag.to_string().repeat(64))
    }

    #[tokio::test]
    async fn a_valid_request_returns_a_success_envelope() {
        let router = router();
        let envelope = router
            .dispatch(Caller::main(7), channels::APP_GET_INFO, Value::Null)
            .await;
        assert_eq!(
            serde_json::to_value(&envelope).unwrap(),
            json!({ "ok": true, "value": { "owner": 7 } })
        );
        // A request without a result answers with `null`, which is what `z.null()` expects.
        let closed = router
            .dispatch(
                Caller::main(7),
                channels::REPOSITORY_CLOSE,
                json!({ "id": repository('a') }),
            )
            .await;
        assert_eq!(
            serde_json::to_value(&closed).unwrap(),
            json!({ "ok": true, "value": null })
        );
    }

    #[tokio::test]
    async fn a_payload_that_does_not_fit_never_reaches_the_handler() {
        let router = router();
        let id = repository('a');
        for payload in [
            json!({ "id": id, "name": "x", "force": true }),
            json!({ "id": id }),
            json!({ "id": "HEAD", "name": "x" }),
            json!({ "id": id, "name": "far too long" }),
            json!({ "id": id, "name": 5 }),
            json!([id, "x"]),
            Value::Null,
        ] {
            let envelope = router
                .dispatch(Caller::main(1), channels::REPOSITORY_OPEN, payload.clone())
                .await;
            assert_eq!(
                serde_json::to_value(&envelope).unwrap(),
                json!({ "ok": false, "error": { "code": "INVALID_REQUEST", "message": "The request was not valid." } }),
                "{payload}"
            );
        }
        // A channel without input accepts only an absent payload.
        for payload in [json!({}), json!([]), json!("x")] {
            assert!(!router
                .dispatch(Caller::main(1), channels::APP_GET_INFO, payload)
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn expected_failures_cross_and_internal_ones_are_replaced() {
        let logged = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logged);
        let router = router().with_failure_log(Arc::new(move |channel, error| {
            sink.lock().unwrap().push(format!("{channel}: {error}"));
        }));
        let expected = router
            .dispatch(
                Caller::main(1),
                channels::REPOSITORY_CLOSE,
                json!({ "id": repository('f') }),
            )
            .await;
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            json!({ "ok": false, "error": { "code": "REPOSITORY_NOT_OPEN", "message": "The repository is not open." } })
        );
        let internal = router
            .dispatch(Caller::main(1), channels::GIT_GET_INFO, Value::Null)
            .await;
        assert_eq!(
            serde_json::to_value(&internal).unwrap(),
            json!({ "ok": false, "error": { "code": "INTERNAL_ERROR", "message": INTERNAL_ERROR_MESSAGE } })
        );
        let logged = logged.lock().unwrap();
        assert_eq!(logged.len(), 1, "only the unexpected failure is logged");
        assert!(logged[0].contains("secret detail"));
    }

    #[tokio::test]
    async fn unknown_channels_and_inspector_restrictions_are_refused() {
        let router = router();
        let unknown = router
            .dispatch(Caller::main(1), "repository:run-anything", json!({}))
            .await;
        assert!(!unknown.is_ok());
        let inspector = Caller {
            owner_id: 2,
            kind: WindowKind::Inspector(InspectorKind::Blame),
        };
        let refused = router
            .dispatch(inspector, channels::REPOSITORY_CLOSE, json!({ "id": repository('a') }))
            .await;
        assert_eq!(
            serde_json::to_value(&refused).unwrap()["error"]["code"],
            "FORBIDDEN",
            "an inspector cannot reach a mutation even though the handler exists"
        );
        assert!(router
            .dispatch(inspector, channels::APP_GET_INFO, Value::Null)
            .await
            .is_ok());
    }

    #[test]
    fn reports_unregistered_channels() {
        let router = router();
        assert!(router.has(channels::APP_GET_INFO));
        let missing = router.missing();
        assert_eq!(missing.len(), channels::REQUESTS.len() - 4);
        assert!(!missing.contains(&channels::APP_GET_INFO));
    }

    #[test]
    #[should_panic(expected = "not a contract channel")]
    fn a_channel_outside_the_contract_cannot_be_registered() {
        Router::new().register("repository:run-anything", |_, (): ()| async move { Ok(()) });
    }
}
