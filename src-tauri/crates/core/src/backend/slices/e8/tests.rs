//! Tests of the slice, through the router as a window calls it. The cases are those of the
//! TypeScript suite for these channels, and one accepted and one refused request of each.

mod git_flow;
mod settings;
mod signing;
mod statistics;
mod workflows;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::backend::testing::TestBackend;
use crate::dto::{OperationStatus, RepositoryOperation};
use crate::error::{BackendError, ErrorCode, GitError, Result};
use crate::git::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, WindowKind};
use crate::testing::{test_runner, TempRepo};

type Answer = std::result::Result<Value, BackendError>;

const NOT_VALID: &str = "The request was not valid.";
const INSPECTORS: [InspectorKind; 3] = [
    InspectorKind::CommitDetails,
    InspectorKind::FileHistory,
    InspectorKind::Blame,
];

/// The name of a Git command, and what it fails with.
type Failure = (&'static str, fn() -> GitError);

/// The installed Git, whose commands of one name can be made to fail.
struct FailingGit {
    inner: Arc<dyn GitRun>,
    failing: Mutex<Option<Failure>>,
}

impl FailingGit {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: test_runner(),
            failing: Mutex::new(None),
        })
    }

    fn fail(&self, command: &'static str, error: fn() -> GitError) {
        *self.failing.lock().unwrap() = Some((command, error));
    }
}

#[async_trait]
impl GitRun for FailingGit {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let failing = *self.failing.lock().unwrap();
        match failing {
            Some((command, error)) if args.get(git_command_index(args)).is_some_and(|arg| arg == command) => {
                Err(error().into())
            }
            _ => self.inner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[track_caller]
fn refused(answer: Answer, code: ErrorCode, message: &str) {
    let error = answer.expect_err("a refusal");
    assert_eq!((error.code, error.message.as_str()), (code, message));
}

#[track_caller]
fn succeeded(operation: &RepositoryOperation) {
    assert_eq!(
        operation.status,
        OperationStatus::Succeeded,
        "{} {}",
        operation.message,
        operation.output
    );
}

/// The value an operation ended with, as the window reads it from the operation's result.
#[track_caller]
fn result_of(operation: &RepositoryOperation) -> &Value {
    &operation
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("no result: {} {}", operation.message, operation.output))
        .value
}

async fn call(app: &TestBackend, channel: &str, payload: Value) -> Answer {
    app.call(1, channel, payload).await
}

/// Starts an operation of window 1 and waits for its end.
async fn operation(app: &TestBackend, channel: &str, payload: Value) -> RepositoryOperation {
    let accepted: RepositoryOperation = app.call(1, channel, payload).await.expect("an accepted operation");
    assert_eq!(accepted.status, OperationStatus::Running);
    app.finished(1, &accepted.id).await
}

fn statistics_request(id: &str) -> Value {
    json!({ "id": id, "readId": uuid::Uuid::new_v4().to_string(), "from": null, "to": null, "refresh": false })
}

/// One valid request per channel for the repository `id`.
fn requests(id: &str) -> Vec<(&'static str, Value)> {
    let snapshot = "a".repeat(64);
    vec![
        (SETTINGS_GET_GIT, json!({ "id": id })),
        (
            SETTINGS_SAVE_GIT,
            json!({ "id": id, "snapshot": snapshot, "name": null, "email": null, "issueRule": null }),
        ),
        (SETTINGS_OPEN_ISSUE, json!({ "id": id, "number": "12" })),
        (REPOSITORY_GET_SIGNING_SETTINGS, json!({ "id": id })),
        (
            REPOSITORY_SET_SIGNING_KEY,
            json!({ "id": id, "key": null, "snapshot": snapshot }),
        ),
        (
            REPOSITORY_VERIFY_SIGNATURE,
            json!({ "id": id, "objectId": "b".repeat(40), "kind": "commit" }),
        ),
        (REPOSITORY_GET_STATISTICS, statistics_request(id)),
        (
            REPOSITORY_CANCEL_STATISTICS,
            json!({ "id": id, "readId": uuid::Uuid::new_v4().to_string() }),
        ),
        (REPOSITORY_GET_BISECT, json!({ "id": id })),
        (
            REPOSITORY_START_BISECT_OPERATION,
            json!({ "id": id, "action": "start", "snapshot": snapshot }),
        ),
        (REPOSITORY_GET_LEAN, json!({ "id": id })),
        (
            REPOSITORY_START_LEAN,
            json!({ "id": id, "kind": "sync", "base": "main", "snapshot": snapshot }),
        ),
        (REPOSITORY_GET_GIT_FLOW, json!({ "id": id })),
        (
            REPOSITORY_START_GIT_FLOW_OPERATION,
            json!({ "id": id, "action": { "kind": "continue", "snapshot": snapshot } }),
        ),
    ]
}

#[tokio::test]
async fn every_channel_refuses_a_request_outside_its_schema_and_a_repository_that_is_not_open() {
    let app = TestBackend::new();
    let id = app.open_trusted(1, &TempRepo::with_commit().await).await.id;
    for (channel, mut payload) in requests(&id) {
        payload["path"] = json!("/unowned");
        refused(call(&app, channel, payload).await, ErrorCode::InvalidRequest, NOT_VALID);
    }
    for (channel, payload) in requests(&format!("repo-{}", "8".repeat(64))) {
        let answer = call(&app, channel, payload).await;
        if channel == REPOSITORY_CANCEL_STATISTICS {
            // Cancelling what is not running is not an error, for any repository.
            assert_eq!(answer.expect("an answer"), Value::Null);
            continue;
        }
        let error = answer.expect_err("a refusal");
        assert_eq!(error.code, ErrorCode::RepositoryNotOpen, "{channel}");
    }
}

// commit-inspector-policy.test.ts, lean-branching.test.ts ("denies all inspector variants"),
// statistics-service.test.ts and settings.test.ts 260-261.
#[tokio::test]
async fn an_inspector_window_verifies_signatures_and_follows_issue_links_and_does_nothing_else() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &repository).await.id;
    let rule = json!({ "prefix": "BUG-", "url": "https://example.test/issues/{id}" });
    settings::save_issue_rule(&app, &id, &rule).await;
    for kind in INSPECTORS {
        let caller = Caller {
            owner_id: 1,
            kind: WindowKind::Inspector(kind),
        };
        for (channel, mut payload) in requests(&id) {
            let allowed = [REPOSITORY_VERIFY_SIGNATURE, SETTINGS_GET_GIT, SETTINGS_OPEN_ISSUE].contains(&channel);
            if channel == REPOSITORY_VERIFY_SIGNATURE {
                payload["objectId"] = json!(repository.head().await);
            }
            match app.call_as(caller, channel, payload).await {
                Envelope::Success { .. } => assert!(allowed, "{channel} answered an inspector window"),
                Envelope::Failure { error, .. } => {
                    assert!(!allowed, "{channel}: {error:?}");
                    assert_eq!(error.code, ErrorCode::Forbidden, "{channel}");
                }
            }
        }
        // The user's own settings belong to no commit an inspector shows.
        let global = app.call_as(caller, SETTINGS_GET_GIT, json!({ "id": null })).await;
        let Envelope::Failure { error, .. } = global else {
            panic!("an inspector window read the global settings");
        };
        assert_eq!(error.code, ErrorCode::Forbidden);
    }
}
