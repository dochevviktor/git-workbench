//! Tests of the slice, through the router as a window calls it.
//!
//! The cases are those of the TypeScript suite that reach this slice's channels. Where a case
//! prepares its state with a channel of another slice (a merge, a recovery, a diff), the state is
//! made with Git itself or read from the service directly, and the comment says so.

mod changes;
mod conflicts;
mod stashes;

use serde_json::{json, Value};

use crate::backend::testing::TestBackend;
use crate::dto::{OperationStatus, RepositoryOperation};
use crate::error::{BackendError, ErrorCode};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, WindowKind};
use crate::repositories::diff::{read_repository_diff, ReadRepositoryDiffInput, RepositoryDiff};
use crate::repositories::recovery::{preview_local_changes, RecoveryContext};
use crate::repositories::stash::RepositoryStashEntry;
use crate::testing::TempRepo;

type Answer = std::result::Result<Value, BackendError>;

const NOT_VALID: &str = "The request was not valid.";
const BUSY: &str = "An operation is already running for this repository.";
const NO_WORKING_TREE: &str = "This repository has no working tree.";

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

/// A backend with one trusted repository open in window 1.
struct Fixture {
    app: TestBackend,
    repository: TempRepo,
    id: String,
}

impl Fixture {
    /// A repository whose first commit holds `files`.
    async fn with_files(files: &[(&str, &str)]) -> Self {
        let repository = TempRepo::init().await;
        for (path, content) in files {
            repository.write(path, content);
        }
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "base"]).await;
        Self::over(repository, TestBackend::new()).await
    }

    /// The repository of `stash-service.test.ts`.
    async fn stash() -> Self {
        Self::with_files(&[("a.txt", "a base\n"), ("b.txt", "b base\n")]).await
    }

    /// The repository of `p06-workflows.test.ts`.
    async fn workflow() -> Self {
        Self::with_files(&[("value.txt", "base\n"), ("unrelated.txt", "original\n")]).await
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

    async fn call(&self, channel: &str, payload: Value) -> Answer {
        self.app.call(1, channel, payload).await
    }

    /// Starts an operation and waits for its end.
    async fn operation(&self, channel: &str, payload: Value) -> RepositoryOperation {
        let accepted: RepositoryOperation = self.app.call(1, channel, payload).await.expect("an accepted operation");
        assert_eq!(accepted.status, OperationStatus::Running);
        self.app.finished(1, &accepted.id).await
    }

    async fn stash_action(&self, request: Value) -> RepositoryOperation {
        let payload = json!({ "id": self.id, "request": request });
        self.operation(REPOSITORY_START_STASH_OPERATION, payload).await
    }

    async fn save_all(&self, message: &str) -> RepositoryOperation {
        let request = json!({ "kind": "save", "message": message, "includeUntracked": false, "paths": [] });
        self.stash_action(request).await
    }

    async fn stashes(&self) -> Vec<RepositoryStashEntry> {
        let listed = self.app.call(1, REPOSITORY_LIST_STASHES, self.session()).await;
        listed.expect("the stash list")
    }

    async fn conflicts(&self, path: Option<&str>) -> Value {
        let mut request = self.session();
        if let Some(path) = path {
            request["path"] = json!(path);
        }
        self.call(REPOSITORY_GET_CONFLICTS, request)
            .await
            .expect("the conflicts")
    }

    /// A resolution request: `key` is `choice` or `content`.
    fn resolution(&self, state: &Value, path: &str, key: &str, value: &str) -> Value {
        json!({ "id": self.id, "path": path, "snapshot": state["snapshot"], key: value })
    }

    async fn commit_context(&self) -> Value {
        self.call(REPOSITORY_GET_COMMIT_CONTEXT, self.session())
            .await
            .expect("the commit context")
    }

    fn commit_request(&self, subject: &str, amend: bool, snapshot: &Value) -> Value {
        json!({
            "id": self.id,
            "subject": subject,
            "body": "",
            "amend": amend,
            "snapshot": snapshot,
            "skipHooks": false,
        })
    }

    /// Commits what is staged, with the snapshot of a context read just before.
    async fn commit(&self, subject: &str) -> RepositoryOperation {
        let context = self.commit_context().await;
        let request = self.commit_request(subject, false, &context["snapshot"]);
        self.operation(REPOSITORY_COMMIT, request).await
    }

    fn target(area: &str, path: &str) -> Value {
        json!({ "area": area, "path": path, "previousPath": null })
    }

    /// The diff of one working change. `repository:get-diff` belongs to another slice, so this
    /// reads from the diff service as that channel does.
    async fn diff(&self, area: &str, path: &str) -> RepositoryDiff {
        let target = json!({ "kind": "working", "area": area, "path": path, "previousPath": null });
        let target = serde_json::from_value(target).expect("a diff target");
        let input = ReadRepositoryDiffInput::new(self.id.as_str(), &self.repository.path, target);
        read_repository_diff(self.repository.runner.as_ref(), input)
            .await
            .expect("a diff")
    }

    /// The token of the local changes. `repository:preview-local-changes` belongs to another
    /// slice, so this reads from the recovery service as that channel does.
    async fn changes_snapshot(&self) -> String {
        let session = self
            .app
            .backend
            .worktree_session(1_u32, &self.id)
            .await
            .expect("a session");
        let context = RecoveryContext {
            id: &self.id,
            cwd: &self.repository.path,
            git_dir: session.git_dir(),
            head: &session.summary.head,
        };
        let preview = preview_local_changes(self.repository.runner.as_ref(), context).await;
        preview.expect("a preview").snapshot
    }

    async fn stage(&self, area: &str, path: &str) -> Answer {
        let request = json!({
            "id": self.id,
            "action": "stage",
            "targets": [Self::target(area, path)],
            "selection": { "kind": "file" },
            "snapshot": null,
        });
        self.call(REPOSITORY_APPLY_WORKING_CHANGE, request).await
    }
}

/// A request of each channel that its handler accepts for the repository `id`.
fn valid_requests(id: &str) -> Vec<(&'static str, Value)> {
    let snapshot = "0".repeat(64);
    let stash = "0".repeat(40);
    let target = Fixture::target("unstaged", "file.txt");
    let resolution = json!({ "id": id, "path": "file.txt", "snapshot": snapshot, "choice": "ours" });
    vec![
        (
            REPOSITORY_PREVIEW_DISCARD,
            json!({ "id": id, "targets": [target.clone()] }),
        ),
        (REPOSITORY_GET_CONFLICTS, json!({ "id": id })),
        (REPOSITORY_RESOLVE_CONFLICT, resolution.clone()),
        (REPOSITORY_START_CONFLICT_RESOLUTION, resolution),
        (
            REPOSITORY_APPLY_WORKING_CHANGE,
            json!({
                "id": id,
                "action": "stage",
                "targets": [target],
                "snapshot": null,
                "selection": { "kind": "file" },
            }),
        ),
        (REPOSITORY_GET_COMMIT_CONTEXT, json!({ "id": id })),
        (
            REPOSITORY_COMMIT,
            json!({ "id": id, "subject": "s", "body": "", "amend": false, "snapshot": snapshot, "skipHooks": false }),
        ),
        (REPOSITORY_GET_AMEND_CHANGES, json!({ "id": id })),
        (REPOSITORY_LIST_STASHES, json!({ "id": id })),
        (REPOSITORY_GET_STASH_DETAILS, json!({ "id": id, "stashId": stash })),
        (
            REPOSITORY_START_STASH_OPERATION,
            json!({ "id": id, "request": { "kind": "drop", "stashId": stash } }),
        ),
    ]
}

#[tokio::test]
async fn every_channel_refuses_an_invalid_request_an_inspector_and_a_repository_that_is_not_open() {
    let f = Fixture::over(TempRepo::with_commit().await, TestBackend::new()).await;
    let requests = valid_requests(&f.id);
    assert_eq!(requests.len(), 11);
    for (channel, request) in requests {
        // An unknown field, as the contract's strict objects refuse it.
        let mut unknown = request.clone();
        unknown["unexpected"] = json!(true);
        refused(f.call(channel, unknown).await, ErrorCode::InvalidRequest, NOT_VALID);
        refused(f.call(channel, json!({})).await, ErrorCode::InvalidRequest, NOT_VALID);

        for kind in [
            InspectorKind::CommitDetails,
            InspectorKind::FileHistory,
            InspectorKind::Blame,
        ] {
            let caller = Caller {
                owner_id: 1,
                kind: WindowKind::Inspector(kind),
            };
            let Envelope::Failure { error, .. } = f.app.call_as(caller, channel, request.clone()).await else {
                panic!("{channel} answered an inspector window");
            };
            assert_eq!(
                (error.code, error.message.as_str()),
                (ErrorCode::Forbidden, "The request is not available in this window."),
            );
        }
    }
    // Only a repository this window has open can be addressed.
    for (channel, request) in valid_requests(&format!("repo-{}", "7".repeat(64))) {
        let foreign = f.call(channel, request).await.expect_err("a refusal");
        assert_eq!(foreign.code, ErrorCode::RepositoryNotOpen, "{channel}");
    }
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
}

// repository-service.test.ts: "refuses commit workflows for a bare repository"

#[tokio::test]
async fn refuses_commit_workflows_for_a_bare_repository() {
    let f = Fixture::over(TempRepo::init_bare().await, TestBackend::new()).await;
    for channel in [
        REPOSITORY_GET_COMMIT_CONTEXT,
        REPOSITORY_GET_AMEND_CHANGES,
        REPOSITORY_GET_CONFLICTS,
        REPOSITORY_LIST_STASHES,
    ] {
        refused(
            f.call(channel, f.session()).await,
            ErrorCode::Unavailable,
            NO_WORKING_TREE,
        );
    }
    for (channel, request) in valid_requests(&f.id) {
        match channel {
            REPOSITORY_COMMIT | REPOSITORY_START_STASH_OPERATION | REPOSITORY_START_CONFLICT_RESOLUTION => {
                // An operation is accepted first; the refusal is how it ends.
                let ended = f.operation(channel, request).await;
                assert_eq!(
                    (ended.status, ended.message.as_str()),
                    (OperationStatus::Failed, NO_WORKING_TREE)
                );
            }
            _ => refused(f.call(channel, request).await, ErrorCode::Unavailable, NO_WORKING_TREE),
        }
    }
}
