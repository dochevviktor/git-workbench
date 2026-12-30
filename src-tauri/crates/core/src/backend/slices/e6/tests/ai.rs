//! The AI channels. `api.openai.com` and the local server are the scripted transport.

use super::*;

const EXPIRED: &str = "AI preview expired or settings changed. Preview again before sending.";
const KEY: &str = "sk-test-not-a-real-api-key";

const OTHER_WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";

impl Fixture {
    fn staged(&self) -> Value {
        json!({ "id": self.id, "target": { "kind": "staged" } })
    }

    /// A staged change, and AI enabled with a key file.
    async fn with_ai() -> Self {
        let f = Self::new().await;
        f.repository.write("a.txt", "test\n");
        f.repository.git(&["add", "."]).await;
        let key = f.repository.sibling("key.txt");
        std::fs::write(&key, KEY).unwrap();
        f.app.shell.reply_open(vec![key]);
        let settings = f.ask(AI_CONFIGURE, json!({ "model": "test-model" })).await;
        assert_eq!(settings["enabled"], true);
        assert!(!settings.to_string().contains(KEY));
        f
    }

    async fn send(&self, preview: &Value) -> Result<Value, BackendError> {
        self.call(1, AI_SEND, json!({ "id": self.id, "token": preview["token"] }))
            .await
    }
}

// ai.test.ts: "repository ownership, tab close and window disposal invalidate previews".
#[tokio::test]
async fn repository_ownership_tab_close_reload_and_window_disposal_invalidate_previews() {
    let f = Fixture::with_ai().await;
    // A window that shows another workspace.
    f.app.backend.bind_workspace(2, OTHER_WORKSPACE).unwrap();
    refused(
        f.call(2, AI_PREVIEW, f.staged()).await,
        ErrorCode::RepositoryNotOpen,
        NOT_OPEN,
    );

    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    f.ask(REPOSITORY_CLOSE, json!({ "id": f.id })).await;
    refused(f.send(&preview).await, ErrorCode::RepositoryNotOpen, NOT_OPEN);
    f.app.open(1, &f.repository).await;
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);

    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    f.app.backend.document_loading(1);
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);

    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    f.app.backend.dispose_window(1);
    f.app.open(1, &f.repository).await;
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);
    assert_eq!(f.app.http.request_count(), 0);
}

/// The tabs of a window are restored by its first request, whichever that is.
#[tokio::test]
async fn a_preview_can_be_the_first_request_of_a_window() {
    let f = Fixture::with_ai().await;
    f.app.backend.dispose_window(1);
    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    assert!(preview["material"].as_str().unwrap().contains("+test"));
    f.app.backend.dispose_window(1);
    // Not that the repository is not open.
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);
}

/// A preview reads and a transmission does not even do that, so neither waits for an operation.
#[tokio::test]
async fn previews_and_sends_while_an_operation_runs_in_the_repository() {
    use crate::dto::{OperationKind, OperationSource};
    use crate::operations::{OperationDescriptor, OperationOutcome};
    let f = Fixture::with_ai().await;
    let running = f
        .app
        .backend
        .start_operation(
            OperationDescriptor {
                owner_id: 1,
                repository_id: f.id.clone(),
                kind: OperationKind::Fetch,
                source: OperationSource::User,
                title: "Fetch".to_owned(),
                command: String::new(),
            },
            |handle| async move {
                handle.cancel.cancelled().await;
                Ok(OperationOutcome::failed("Stopped.", ""))
            },
        )
        .unwrap();
    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    let content = json!([{ "type": "output_text", "text": "Add a file" }]);
    f.app.http.reply_json(
        200,
        json!({
            "status": "completed",
            "output": [{ "type": "message", "role": "assistant", "content": content }],
        }),
    );
    assert_eq!(f.send(&preview).await.unwrap()["text"], "Add a file");
    assert_eq!(f.find(1, &running).unwrap().status, OperationStatus::Running);
}

/// The configuration is the application's, so every window has to hear of a change.
#[tokio::test]
async fn tells_every_window_when_ai_is_configured_or_disabled() {
    let f = Fixture::new().await;
    let events = || f.app.events(2, EVENT_SETTINGS_CHANGED).len();
    assert_eq!(events(), 0);
    let request = json!({ "provider": "ollama", "model": "local" });
    f.ask(AI_CONFIGURE, request).await;
    assert_eq!(events(), 1);
    // The dialog for the key file is dismissed.
    f.ask(AI_CONFIGURE, json!({ "model": "test-model" })).await;
    assert_eq!(events(), 1);
    f.ask(AI_DISABLE, Value::Null).await;
    assert_eq!(events(), 2);
}

#[tokio::test]
async fn sends_a_reviewed_preview_once_and_never_answers_with_the_credential() {
    let f = Fixture::with_ai().await;
    let (owner, dialog) = f.app.shell.open_dialogs().remove(0);
    assert_eq!(
        (owner, dialog.title.as_deref()),
        (1, Some("Select AI API key file (session only)"))
    );
    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    assert!(preview["material"].as_str().unwrap().contains("+test"));
    let content = json!([{ "type": "output_text", "text": format!("Add a file {KEY}") }]);
    let answer = json!({
        "status": "completed",
        "output": [{ "type": "message", "role": "assistant", "content": content }],
    });
    f.app.http.reply_json(200, answer);
    let result = f.send(&preview).await.unwrap();
    assert_eq!(result["text"], "Add a file [redacted]");
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);
    assert_eq!(f.app.http.request_count(), 1);

    let preview = f.ask(AI_PREVIEW, f.staged()).await;
    assert_eq!(f.ask(AI_CANCEL, json!({ "id": f.id })).await, Value::Null);
    refused(f.send(&preview).await, ErrorCode::StaleSnapshot, EXPIRED);

    // A dismissed dialog keeps what was configured.
    let request = json!({ "provider": "cursor", "model": "other", "selectExecutable": true });
    assert_eq!(f.ask(AI_CONFIGURE, request).await["model"], "test-model");
    let (_, dialog) = f.app.shell.open_dialogs().pop().unwrap();
    assert_eq!(dialog.title.as_deref(), Some("Select installed AI agent executable"));

    assert_eq!(f.ask(AI_DISABLE, Value::Null).await["enabled"], false);
    assert_eq!(f.ask(AI_GET_SETTINGS, Value::Null).await["enabled"], false);
    refused(
        f.call(1, AI_PREVIEW, f.staged()).await,
        ErrorCode::Unavailable,
        "Enable AI in AI Integration first.",
    );
}

#[tokio::test]
async fn a_repository_without_a_working_tree_has_no_staged_message() {
    let f = Fixture::over(TempRepo::init_bare().await).await;
    for kind in ["staged", "amend"] {
        refused(
            f.call(1, AI_PREVIEW, json!({ "id": f.id, "target": { "kind": kind } }))
                .await,
            ErrorCode::Unavailable,
            "Staged AI messages require a working tree.",
        );
    }
}

// ipc-routing.test.ts 245 and ai-models.test.ts "validates preload input and output and denies
// discovery to inspector windows"; the refusals of inspectors are in the test of every channel.
#[tokio::test]
async fn discovers_local_models_for_a_main_window_and_cancels_when_its_document_reloads() {
    let f = Fixture::new().await;
    let request = json!({ "provider": "ollama" });
    for invalid in [
        json!({ "provider": "openai" }),
        json!({ "provider": "ollama", "url": "https://remote.example" }),
        json!({ "provider": "ollama", "apiKey": "secret" }),
    ] {
        refused(f.call(1, AI_LIST_MODELS, invalid).await, ErrorCode::InvalidRequest, "");
    }
    assert_eq!(f.app.http.request_count(), 0);
    f.app
        .http
        .reply_json(200, json!({ "models": [{ "name": "local:latest" }] }));
    assert_eq!(
        f.ask(AI_LIST_MODELS, request.clone()).await,
        json!({ "models": ["local:latest"] })
    );
    assert_eq!(f.app.http.request_count(), 1);

    f.app.http.stall();
    let discovery = f.call(1, AI_LIST_MODELS, request);
    let reload = async {
        f.eventually("the discovery is sent", || f.app.http.request_count() == 2)
            .await;
        f.app.backend.document_loading(1);
    };
    let (answer, ()) = tokio::join!(discovery, reload);
    refused(answer, ErrorCode::Unavailable, "cancelled");
}
