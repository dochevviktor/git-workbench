//! The channels of this slice, called through the router as a window calls them. Programs are
//! `/bin/sh` and Bash with small scripts, AI providers are the scripted HTTP transport, and the
//! LFS server is a loopback socket of the test.

use std::path::Path;

use serde_json::{json, Value};
use uuid::Uuid;

use crate::backend::testing::TestBackend;
use crate::dto::{OperationStatus, RepositoryOperation};
use crate::error::{BackendError, ErrorCode};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, OwnerId, WindowKind};
use crate::testing::TempRepo;

mod ai;
#[cfg(unix)]
mod commands;
mod lfs;
#[cfg(unix)]
mod tools;

const NOT_OPEN: &str = "That repository is not open in this window.";
const BUSY: &str = "An operation is already running for this repository.";

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

/// A trusted repository in window 1; windows 2 and 3 are open and empty.
struct Fixture {
    app: TestBackend,
    repository: TempRepo,
    id: String,
}

impl Fixture {
    async fn over(repository: TempRepo) -> Self {
        let app = TestBackend::builder().main_windows(&[1, 2, 3]).build();
        let id = app.open_trusted(1, &repository).await.id;
        Self { app, repository, id }
    }

    async fn new() -> Self {
        Self::over(TempRepo::with_commit().await).await
    }

    async fn call(&self, owner: OwnerId, channel: &str, payload: Value) -> Result<Value, BackendError> {
        self.app.call(owner, channel, payload).await
    }

    /// A request of window 1 that must succeed.
    async fn ask(&self, channel: &str, payload: Value) -> Value {
        match self.call(1, channel, payload).await {
            Ok(value) => value,
            Err(error) => panic!("{channel} failed: {error:?}"),
        }
    }

    /// Starts an operation of window 1.
    async fn start(&self, channel: &str, payload: Value) -> RepositoryOperation {
        serde_json::from_value(self.ask(channel, payload).await).expect("an accepted operation")
    }

    async fn finish(&self, operation: &RepositoryOperation) -> RepositoryOperation {
        self.app.finished(1, &operation.id).await
    }

    fn find(&self, owner: OwnerId, operation: &RepositoryOperation) -> Option<RepositoryOperation> {
        let operations = self.app.backend.list_operations(owner);
        operations.into_iter().find(|entry| entry.id == operation.id)
    }

    fn output(&self, owner: OwnerId, operation: &RepositoryOperation) -> String {
        self.find(owner, operation).expect("a known operation").output
    }

    async fn eventually(&self, what: &str, mut probe: impl FnMut() -> bool) {
        let reached = self.app.eventually(|| probe().then_some(())).await;
        assert!(reached.is_some(), "{what}");
    }

    fn settings_events(&self) -> usize {
        self.app.events(1, EVENT_SETTINGS_CHANGED).len()
    }
}

#[track_caller]
fn refused<T: std::fmt::Debug>(answer: Result<T, BackendError>, code: ErrorCode, message: &str) {
    let error = answer.expect_err("a refusal");
    assert_eq!(error.code, code, "{error:?}");
    assert!(error.message.contains(message), "{:?} in {:?}", message, error.message);
}

/// The `id` and `revision` of a saved tool or command.
fn selection(saved: &Value) -> Value {
    json!({ "id": saved["id"], "revision": saved["revision"] })
}

/// `Z` for a process that ended and waits to be reaped, `gone` for one that no longer exists.
#[cfg(target_os = "linux")]
fn process_state(pid: &str) -> String {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap_or("unknown")
            .to_owned(),
        Err(_) => "gone".to_owned(),
    }
}

/// Every channel of the slice with a request that has the right shape.
fn requests(id: &str) -> Vec<(&'static str, Value)> {
    let commit = "1".repeat(40);
    let saved = json!({ "id": uuid(), "revision": uuid() });
    let command = json!({
        "name": "Status", "target": "repository", "fields": [],
        "action": { "kind": "bash", "script": "true" },
    });
    let tool = json!({ "kind": "terminal", "name": "Terminal", "executable": "/bin/sh", "args": [] });
    let context = json!({ "repositoryId": id, "target": "repository", "value": "" });
    let track = json!({ "kind": "track", "pattern": "*.psd", "lockable": false });
    vec![
        (AI_GET_SETTINGS, Value::Null),
        (AI_LIST_MODELS, json!({ "provider": "ollama" })),
        (AI_CONFIGURE, json!({ "provider": "ollama", "model": "local" })),
        (AI_DISABLE, Value::Null),
        (AI_PREVIEW, json!({ "id": id, "target": { "kind": "staged" } })),
        (AI_SEND, json!({ "id": id, "token": uuid() })),
        (AI_CANCEL, json!({ "id": id })),
        (EXTERNAL_TOOLS_LIST, Value::Null),
        (EXTERNAL_TOOLS_SAVE, json!({ "definition": tool })),
        (EXTERNAL_TOOLS_REMOVE, saved.clone()),
        (
            EXTERNAL_TOOLS_RUN,
            json!({ "repositoryId": id, "tool": saved, "target": { "kind": "repository" } }),
        ),
        (EXTERNAL_TOOLS_PICK_EXECUTABLE, Value::Null),
        (CUSTOM_COMMANDS_LIST, Value::Null),
        (CUSTOM_COMMANDS_SAVE, json!({ "definition": command, "enabled": true })),
        (CUSTOM_COMMANDS_REMOVE, saved.clone()),
        (
            CUSTOM_COMMANDS_PREVIEW,
            json!({ "commandId": uuid(), "context": context, "inputs": [] }),
        ),
        (CUSTOM_COMMANDS_RUN, json!({ "token": uuid() })),
        (CUSTOM_COMMANDS_PICK_INPUT_FILE, Value::Null),
        (CUSTOM_COMMANDS_IMPORT, Value::Null),
        (CUSTOM_COMMANDS_EXPORT, saved),
        (
            REPOSITORY_GET_LFS_FILE,
            json!({ "id": id, "commitId": commit, "path": "file.txt" }),
        ),
        (REPOSITORY_GET_LFS_CONTEXT, json!({ "id": id })),
        (
            REPOSITORY_START_LFS_OPERATION,
            json!({ "id": id, "snapshot": "a".repeat(64), "action": track }),
        ),
        (REPOSITORY_START_LFS_INITIALIZATION, json!({ "id": id })),
        (
            REPOSITORY_SAVE_LFS_PAYLOAD,
            json!({ "id": id, "commitId": commit, "path": "file.txt" }),
        ),
    ]
}

// ai.test.ts "has strict schemas and denies all AI channels to inspectors", the inspector checks
// of ai-models.test.ts, ipc-routing.test.ts 245, custom-commands.test.ts and
// external-tools.test.ts, and commit-inspector-policy.ts for the LFS channels.
#[tokio::test]
async fn every_channel_refuses_an_invalid_request_and_all_but_two_refuse_an_inspector() {
    let f = Fixture::new().await;
    let requests = requests(&f.id);
    assert_eq!(requests.len(), 25);
    for (channel, request) in requests {
        let mut unknown = request.clone();
        if request.is_null() {
            unknown = json!({});
        } else {
            unknown["unexpected"] = json!(true);
        }
        refused(f.call(1, channel, unknown).await, ErrorCode::InvalidRequest, "");

        for kind in [
            InspectorKind::CommitDetails,
            InspectorKind::FileHistory,
            InspectorKind::Blame,
        ] {
            let caller = Caller {
                owner_id: 1,
                kind: WindowKind::Inspector(kind),
            };
            let allowed = kind == InspectorKind::CommitDetails
                && [REPOSITORY_GET_LFS_FILE, REPOSITORY_SAVE_LFS_PAYLOAD].contains(&channel);
            let forbidden = match f.app.call_as(caller, channel, request.clone()).await {
                Envelope::Success { .. } => false,
                Envelope::Failure { error, .. } => error.code == ErrorCode::Forbidden,
            };
            assert_eq!(forbidden, !allowed, "{channel} for {kind:?}");
        }
    }
    for (channel, request) in [
        (
            AI_PREVIEW,
            json!({ "id": f.id, "target": { "kind": "range", "base": "--help", "head": "HEAD", "mergeBase": false } }),
        ),
        (AI_LIST_MODELS, json!({ "provider": "openai" })),
        (CUSTOM_COMMANDS_RUN, json!({ "script": "evil", "token": uuid() })),
        (
            CUSTOM_COMMANDS_SAVE,
            json!({
                "enabled": true,
                "definition": {
                    "name": "NUL", "target": "repository", "fields": [],
                    "action": { "kind": "process", "executable": "git", "args": ["a\0b"] },
                },
            }),
        ),
        (
            EXTERNAL_TOOLS_RUN,
            json!({
                "repositoryId": f.id,
                "tool": { "id": uuid(), "revision": uuid() },
                "target": { "kind": "working", "path": "../escape", "line": 1 },
            }),
        ),
    ] {
        refused(f.call(1, channel, request).await, ErrorCode::InvalidRequest, "");
    }
}

#[tokio::test]
async fn only_a_repository_open_in_the_window_can_be_addressed() {
    let f = Fixture::new().await;
    f.app.shell.reply_save(Some(f.repository.sibling("payload")));
    let foreign = format!("repo-{}", "7".repeat(64));
    for (channel, request) in requests(&foreign) {
        // Cancelling what is not running is not an error, for any repository.
        if request.to_string().contains(&foreign) && channel != AI_CANCEL {
            refused(
                f.call(1, channel, request).await,
                ErrorCode::RepositoryNotOpen,
                "not open in this window.",
            );
        }
    }
}
