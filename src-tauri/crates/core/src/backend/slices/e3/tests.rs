//! Tests of the slice, through the router as a window calls it.
//!
//! The cases are those of the TypeScript suite that reach this slice's channels. Where a case
//! uses a channel of another slice (the preview of local changes, Recovery, the resolution of a
//! conflict), that step is made with the service directly or with Git itself, and the comment
//! says so.

mod checkout;
mod references;
mod submodules;
mod worktrees;

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::references::{apply_action, Observers};
use crate::backend::testing::TestBackend;
use crate::dto::{OperationStatus, RepositoryHead, RepositoryOperation};
use crate::error::{BackendError, ErrorCode, Result};
use crate::git::{GitRun, GitRunner, GitRunnerOptions};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, WindowKind};
use crate::repositories::recovery::{
    preview_local_changes, read_recovery, recover, RecoveryContext, RepositoryLocalChangesPreview,
    RepositoryRecoveryAction, RepositoryRecoveryRequest, RepositoryRecoveryState,
};
use crate::repositories::reference::{RepositoryReferenceActionRequest, RepositoryReferenceActionResult};
use crate::testing::{isolated_environment, TempRepo};

type Answer = std::result::Result<Value, BackendError>;

const NOT_OPEN: &str = "That repository is not open in this window.";
const TAB_NOT_OPEN: &str = "That repository tab is not open in this window.";
const NOT_VALID: &str = "The request was not valid.";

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

/// An operation that succeeded with an applied result.
#[track_caller]
fn applied(operation: &RepositoryOperation) -> &Value {
    succeeded(operation);
    let value = result_of(operation);
    assert_eq!(value["status"], "applied", "{value}");
    value
}

/// A runner whose Git accepts submodules from local paths, as a user does who consented to them.
/// The setting lives in a configuration file of the fixture, never in the user's.
fn consenting_runner(directory: &Path) -> Arc<GitRunner> {
    let configuration = directory.join("consenting-gitconfig");
    std::fs::write(
        &configuration,
        "[core]\n\tautocrlf = false\n[commit]\n\tgpgsign = false\n[protocol \"file\"]\n\tallow = always\n",
    )
    .expect("a writable fixture configuration");
    let mut environment = isolated_environment();
    environment.set("GIT_CONFIG_GLOBAL", configuration.into_os_string());
    Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    }))
}

/// A backend with one trusted repository open in window 1.
struct Fixture {
    app: TestBackend,
    repository: TempRepo,
    id: String,
}

impl Fixture {
    /// The repository of `review-regressions.test.ts`: `base.txt` committed on `main`.
    async fn new() -> Self {
        Self::over(base_repository().await, TestBackend::new()).await
    }

    async fn over(repository: TempRepo, app: TestBackend) -> Self {
        let id = app.open_trusted(1, &repository).await.id;
        Self { app, repository, id }
    }

    /// The same repository in a backend that was started again on the same profile.
    async fn restarted(self) -> Self {
        let app = self.app.restart().await;
        let id = app.open(1, &self.repository).await.id;
        assert_eq!(id, self.id);
        Self { app, ..self }
    }

    fn session(&self) -> Value {
        json!({ "id": self.id })
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    async fn call(&self, channel: &str, payload: Value) -> Answer {
        self.app.call(1, channel, payload).await
    }

    /// Starts an operation and waits for its end.
    async fn operation(&self, channel: &str, payload: Value) -> RepositoryOperation {
        let accepted: RepositoryOperation = self.app.call(1, channel, payload).await.expect("an accepted operation");
        assert_eq!(accepted.status, OperationStatus::Running);
        self.app.finished(1, &accepted.id).await
    }

    async fn references(&self) -> Value {
        self.call(REPOSITORY_GET_REFERENCE_CONTEXT, self.session())
            .await
            .expect("the reference context")
    }

    /// The request for `action` against the references as they are now.
    async fn reference_request(&self, action: Value) -> Value {
        json!({ "id": self.id, "action": action, "snapshot": self.references().await["snapshot"] })
    }

    /// `startReferenceAction` through its channel, waited for.
    async fn apply(&self, action: Value) -> RepositoryOperation {
        let request = self.reference_request(action).await;
        self.operation(REPOSITORY_APPLY_REFERENCE_ACTION, request).await
    }

    /// `applyReferenceAction` as the original's tests call it: without an operation around it, so
    /// that a refusal keeps its code.
    async fn apply_directly(&self, request: Value) -> Result<RepositoryReferenceActionResult> {
        let request: RepositoryReferenceActionRequest = serde_json::from_value(request).expect("a request");
        apply_action(&self.app.backend, 1, &request, &Observers::default()).await
    }

    async fn head(&self) -> RepositoryHead {
        let session = self.app.backend.session(1, &self.id).await.expect("the session");
        session.summary.head
    }

    fn runner(&self) -> &dyn GitRun {
        self.repository.runner.as_ref()
    }

    /// `previewLocalChanges`, a channel of the recovery slice: read from the service.
    async fn preview(&self) -> RepositoryLocalChangesPreview {
        let head = self.head().await;
        let git_dir = self.repository.git_dir();
        let context = RecoveryContext {
            id: &self.id,
            cwd: &self.repository.path,
            git_dir: &git_dir,
            head: &head,
        };
        preview_local_changes(self.runner(), context)
            .await
            .expect("the preview of local changes")
    }

    /// `getRecovery`, a channel of the recovery slice: read from the service.
    async fn recovery(&self) -> RepositoryRecoveryState {
        let head = self.head().await;
        let git_dir = self.repository.git_dir();
        let context = RecoveryContext {
            id: &self.id,
            cwd: &self.repository.path,
            git_dir: &git_dir,
            head: &head,
        };
        read_recovery(self.runner(), context).await.expect("the recovery state")
    }

    /// `startRecovery`, a channel of the recovery slice: the service is called with `runner`.
    async fn recover_with(
        &self,
        runner: &dyn GitRun,
        action: RepositoryRecoveryAction,
        copy_id: Option<&str>,
    ) -> Result<()> {
        let request = RepositoryRecoveryRequest {
            id: self.id.clone(),
            snapshot: self.recovery().await.snapshot,
            action,
            copy_id: copy_id.map(str::to_owned),
        };
        let head = self.head().await;
        let git_dir = self.repository.git_dir();
        let context = RecoveryContext {
            id: &self.id,
            cwd: &self.repository.path,
            git_dir: &git_dir,
            head: &head,
        };
        recover(runner, context, &request, &CancellationToken::new())
            .await
            .map(drop)
    }

    async fn recover(&self, action: RepositoryRecoveryAction, copy_id: Option<&str>) -> Result<()> {
        self.recover_with(self.runner(), action, copy_id).await
    }
}

async fn base_repository() -> TempRepo {
    let repository = TempRepo::init().await;
    repository.commit_file("base.txt", "base\n", "base").await;
    repository
}

fn unknown_repository() -> String {
    format!("repo-{}", "8".repeat(64))
}

fn snapshot() -> String {
    "a".repeat(64)
}

/// One valid request per channel for the repository `id`.
fn requests(id: &str) -> Vec<(&'static str, Value)> {
    let submodule = format!("submodule-{}", "b".repeat(64));
    vec![
        (REPOSITORY_GET_REFERENCE_CONTEXT, json!({ "id": id })),
        (
            REPOSITORY_APPLY_REFERENCE_ACTION,
            json!({
                "id": id,
                "action": { "kind": "checkout-branch", "fullName": "refs/heads/topic" },
                "snapshot": snapshot(),
            }),
        ),
        (REPOSITORY_GET_WORKTREES, json!({ "id": id })),
        (
            REPOSITORY_START_WORKTREE_OPERATION,
            json!({ "id": id, "action": { "kind": "prune" }, "snapshot": snapshot() }),
        ),
        (REPOSITORY_GET_SUBMODULES, json!({ "id": id })),
        (
            REPOSITORY_GET_SUBMODULE_COMPARISON,
            json!({ "id": id, "submoduleId": submodule, "area": "staged" }),
        ),
        (
            REPOSITORY_START_SUBMODULE_OPERATION,
            json!({
                "id": id,
                "action": { "kind": "update", "submoduleId": submodule, "recursive": false },
                "snapshot": snapshot(),
            }),
        ),
        (REPOSITORY_OPEN_SUBMODULE, json!({ "id": id, "submoduleId": submodule })),
    ]
}

/// The refusal of a repository the window has not open. The lookup of an operation and the
/// lookup that asks Git word it differently, as the original's two lookups do.
#[track_caller]
fn refused_as_not_open(answer: Answer) {
    let error = answer.expect_err("a refusal");
    assert_eq!(error.code, ErrorCode::RepositoryNotOpen);
    assert!(
        [NOT_OPEN, TAB_NOT_OPEN].contains(&error.message.as_str()),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn every_channel_addresses_only_a_repository_its_window_has_open() {
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    // The second window has restored its tabs before the first one opens the repository.
    app.backend.ensure_sessions(2).await.expect("the second window's tabs");
    let f = Fixture::over(base_repository().await, app).await;
    for (channel, payload) in requests(&unknown_repository()) {
        refused_as_not_open(f.call(channel, payload).await);
    }
    // Open in window 1 is not open in window 2.
    assert!(f.app.backend.list_open_cached(2).is_empty());
    for (channel, payload) in requests(&f.id) {
        refused_as_not_open(f.app.call(2, channel, payload).await);
    }
}

#[tokio::test]
async fn every_channel_refuses_a_request_outside_its_schema() {
    let f = Fixture::new().await;
    for (channel, mut payload) in requests(&f.id) {
        payload["path"] = json!("/unowned");
        refused(f.call(channel, payload).await, ErrorCode::InvalidRequest, NOT_VALID);
    }
    for (channel, mut payload) in requests(&f.id) {
        payload["id"] = json!("not-a-repository");
        refused(f.call(channel, payload).await, ErrorCode::InvalidRequest, NOT_VALID);
    }
    // `desktop-api.test.ts`: a name that reads as an option and an action nobody defined.
    let dashed = json!({
        "id": f.id,
        "action": {
            "kind": "create-branch",
            "name": "-topic",
            "startPoint": { "kind": "reference", "fullName": "refs/heads/main" },
            "checkout": true,
            "tracking": "auto",
        },
        "snapshot": snapshot(),
    });
    let unknown = json!({ "id": f.id, "action": { "kind": "rewrite-history" }, "snapshot": snapshot() });
    for payload in [dashed, unknown] {
        let answer = f.call(REPOSITORY_APPLY_REFERENCE_ACTION, payload).await;
        refused(answer, ErrorCode::InvalidRequest, NOT_VALID);
    }
}

#[tokio::test]
async fn no_channel_of_the_slice_is_open_to_an_inspector_window() {
    let f = Fixture::new().await;
    for kind in [
        InspectorKind::CommitDetails,
        InspectorKind::FileHistory,
        InspectorKind::Blame,
    ] {
        let inspector = Caller {
            owner_id: 1,
            kind: WindowKind::Inspector(kind),
        };
        for (channel, payload) in requests(&f.id) {
            let Envelope::Failure { error, .. } = f.app.call_as(inspector, channel, payload).await else {
                panic!("{channel} answered an inspector window");
            };
            assert_eq!(error.code, ErrorCode::Forbidden, "{channel}");
        }
    }
}
