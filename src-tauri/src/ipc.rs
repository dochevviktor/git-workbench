//! The one command a window can invoke.
//!
//! `ipc` takes a contract channel name and its payload, establishes which window is asking, and
//! hands the request to the router. Whatever happens, the answer is the contract's envelope.
//! The renderer has no other way into the process: the capability file grants this command,
//! event listening and window dragging, and nothing else.

use std::sync::Arc;

use git_workbench_core::ipc::{channels, Caller, Envelope, Router};
use git_workbench_core::ErrorCode;
use serde_json::Value;
use tauri::ipc::{InvokeBody, Request};
use tauri::{Manager, Webview};

use crate::app::ShellApp;
use crate::security::{authorize, UNAUTHORIZED_MESSAGE};

/// What the command needs, managed by the application.
pub struct IpcState {
    pub shell: Arc<ShellApp>,
    pub router: Router,
}

/// One request as a window sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub channel: String,
    pub payload: Value,
}

/// Reads `{ channel, payload? }`. An absent payload is the contract's "no input" and becomes
/// `null` for the router; an explicit `null` is not "no input" and is refused, as is any other
/// member, a channel that is not text, and a body that is not a JSON object.
pub fn parse_call(body: &InvokeBody) -> Option<Call> {
    let InvokeBody::Json(Value::Object(members)) = body else {
        return None;
    };
    if members.keys().any(|name| name != "channel" && name != "payload") {
        return None;
    }
    let channel = members.get("channel")?.as_str()?.to_owned();
    let payload = match members.get("payload") {
        None => Value::Null,
        Some(Value::Null) => return None,
        Some(payload) => payload.clone(),
    };
    Some(Call { channel, payload })
}

fn refused() -> Envelope {
    Envelope::failure(ErrorCode::Forbidden, UNAUTHORIZED_MESSAGE)
}

/// The caller of a request that arrived on `webview`: the window the shell registered under that
/// label, provided it shows the application document at this moment.
fn caller_of(shell: &ShellApp, webview: &Webview) -> Option<Caller> {
    authorize(
        shell.registry.caller_for_label(webview.label()),
        webview.url().ok().as_ref(),
        &shell.application_url,
    )
}

/// The single entry point of the renderer.
///
/// The result is always `Ok`: failures are envelopes. (The `Result` is there because the command
/// borrows the request.)
#[tauri::command]
pub async fn ipc(webview: Webview, request: Request<'_>) -> Result<Envelope, ()> {
    let Some(state) = webview.try_state::<Arc<IpcState>>() else {
        return Ok(refused());
    };
    let state = Arc::clone(state.inner());
    let Some(caller) = caller_of(&state.shell, &webview) else {
        return Ok(refused());
    };
    let Some(call) = parse_call(request.body()) else {
        return Ok(Envelope::failure(
            ErrorCode::InvalidRequest,
            "The request was not valid.",
        ));
    };
    // Changing the workspaces and changing which window shows which one happen one at a time,
    // across all windows.
    let _turn = match call.channel.as_str() {
        channels::WORKSPACE_EDIT | channels::WORKSPACE_OPEN => Some(state.shell.workspace_queue.lock().await),
        _ => None,
    };
    #[cfg(feature = "e2e")]
    crate::e2e::gate::hold(&call.channel, crate::e2e::gate::Phase::Before).await;
    let envelope = state.router.dispatch(caller, &call.channel, call.payload).await;
    #[cfg(feature = "e2e")]
    crate::e2e::answered(&call.channel, &envelope);
    #[cfg(feature = "e2e")]
    crate::e2e::gate::hold(&call.channel, crate::e2e::gate::Phase::After).await;
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(body: Value) -> Option<Call> {
        parse_call(&InvokeBody::Json(body))
    }

    #[test]
    fn a_call_names_a_channel_and_may_carry_a_payload() {
        assert_eq!(
            call(json!({ "channel": "app:get-info" })),
            Some(Call {
                channel: "app:get-info".into(),
                payload: Value::Null
            })
        );
        assert_eq!(
            call(json!({ "channel": "window:command", "payload": { "action": "close" } })),
            Some(Call {
                channel: "window:command".into(),
                payload: json!({ "action": "close" })
            })
        );
        // Payloads are passed on as they are; the router validates them.
        assert_eq!(
            call(json!({ "channel": "x", "payload": [1] })).unwrap().payload,
            json!([1])
        );
        assert_eq!(
            call(json!({ "channel": "x", "payload": false })).unwrap().payload,
            json!(false)
        );
    }

    #[test]
    fn anything_else_is_not_a_call() {
        for body in [
            json!({}),
            json!({ "payload": {} }),
            json!({ "channel": 1 }),
            json!({ "channel": null }),
            json!({ "channel": ["app:get-info"] }),
            // An explicit null is not an absent payload.
            json!({ "channel": "app:get-info", "payload": null }),
            json!({ "channel": "app:get-info", "extra": true }),
            json!(["app:get-info"]),
            json!("app:get-info"),
            Value::Null,
        ] {
            assert_eq!(call(body.clone()), None, "{body}");
        }
        assert_eq!(
            parse_call(&InvokeBody::Raw(b"{\"channel\":\"app:get-info\"}".to_vec())),
            None
        );
    }

    #[test]
    fn a_refusal_is_the_forbidden_envelope() {
        assert_eq!(
            serde_json::to_value(refused()).unwrap(),
            json!({ "ok": false, "error": { "code": "FORBIDDEN", "message": "This window cannot make that request." } })
        );
    }
}
