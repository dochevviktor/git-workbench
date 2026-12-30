//! `repository:get-reference-context` and the reference action as an operation.

use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::dto::OperationKind;
use crate::git::{CommandResult, GitVersion, RunOptions};
use crate::git_args;
use crate::testing::test_runner;

/// The installed Git, with every command recorded.
pub(super) struct Recording {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Recording {
    fn new() -> Arc<Self> {
        Self::over(test_runner())
    }

    pub(super) fn over(inner: Arc<dyn GitRun>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn take(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

// `repository-service.test.ts`: "creates and checks out a branch through the repository service
// and rejects a stale token".
#[tokio::test]
async fn creates_and_checks_out_a_branch_and_rejects_a_stale_token() {
    let f = Fixture::over(TempRepo::with_commit().await, TestBackend::new()).await;
    let context = f.references().await;
    let branches = context["branches"].as_array().expect("the branches");
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["isHead"], true);
    assert_eq!(branches[0]["worktreePath"], Value::Null);
    assert_eq!(branches[0]["merged"], true);

    // Only a repository this window has open can be addressed.
    let unknown = json!({ "id": unknown_repository() });
    let answer = f.call(REPOSITORY_GET_REFERENCE_CONTEXT, unknown).await;
    refused(answer, ErrorCode::RepositoryNotOpen, TAB_NOT_OPEN);

    let create = json!({
        "id": f.id,
        "action": {
            "kind": "create-branch",
            "name": "topic",
            "startPoint": { "kind": "reference", "fullName": branches[0]["fullName"] },
            "checkout": true,
            "tracking": "auto",
        },
        "snapshot": context["snapshot"],
    });
    let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, create).await;
    assert_eq!(applied(&ended)["kind"], "create-branch");
    assert_eq!(
        (ended.kind, ended.title.as_str()),
        (OperationKind::Reference, "create branch 'topic'")
    );
    assert_eq!(f.git(&["symbolic-ref", "--short", "HEAD"]).await, "topic");

    // The list the window reviewed is no longer the repository's.
    let stale = json!({
        "id": f.id,
        "action": { "kind": "delete-branch", "fullName": "refs/heads/topic", "force": true },
        "snapshot": context["snapshot"],
    });
    let error = f.apply_directly(stale.clone()).await.expect_err("a stale token");
    let expected = error.as_expected().expect("an expected failure");
    assert_eq!(expected.code, ErrorCode::StaleSnapshot);
    let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, stale).await;
    assert_eq!(ended.status, OperationStatus::Failed);
    assert_eq!(ended.message, expected.message);
    assert_eq!(ended.title, "delete branch 'topic'");
    assert_eq!(f.git(&["symbolic-ref", "--short", "HEAD"]).await, "topic");
}

#[tokio::test]
async fn an_operation_names_every_branch_it_is_about_and_counts_a_selection() {
    let f = Fixture::over(TempRepo::with_commit().await, TestBackend::new()).await;
    for name in ["old", "one", "two"] {
        f.git(&["branch", name]).await;
    }
    f.git(&["update-ref", "refs/remotes/origin/topic", "HEAD"]).await;
    f.git(&["remote", "add", "origin", "https://example.test/repository.git"])
        .await;
    for (action, title) in [
        (
            json!({ "kind": "rename-branch", "fullName": "refs/heads/old", "name": "new" }),
            "rename branch 'old' to 'new'",
        ),
        (
            json!({
                "kind": "checkout-remote-branch", "fullName": "refs/remotes/origin/topic", "name": "mine",
                "localChanges": "keep",
            }),
            "checkout remote branch 'origin/topic' as 'mine'",
        ),
        (
            json!({
                "kind": "delete-references", "fullNames": ["refs/heads/one", "refs/heads/two"], "force": false,
            }),
            "delete 2 branches",
        ),
    ] {
        let request = json!({ "id": f.id, "action": action, "snapshot": f.references().await["snapshot"] });
        let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, request).await;
        applied(&ended);
        assert_eq!(ended.title, title);
    }
}

// `repository-service.test.ts`: "refuses branch and tag workflows for a bare repository".
#[tokio::test]
async fn refuses_branch_and_tag_workflows_for_a_bare_repository() {
    let repository = TempRepo::init_bare().await;
    let app = TestBackend::new();
    let id = app.open(1, &repository).await.id;
    let answer = app.call(1, REPOSITORY_GET_REFERENCE_CONTEXT, json!({ "id": id })).await;
    refused(answer, ErrorCode::Unavailable, "This repository has no working tree.");
}

// `review-regressions.test.ts`: the context half of "recognizes local upstreams and refreshes
// externally changed HEAD and refs".
#[tokio::test]
async fn recognizes_a_local_upstream() {
    let f = Fixture::new().await;
    f.git(&["branch", "topic"]).await;
    f.git(&["branch", "--set-upstream-to=main", "topic"]).await;
    let context = f.references().await;
    let topic = context["branches"]
        .as_array()
        .and_then(|branches| branches.iter().find(|branch| branch["name"] == "topic"))
        .expect("the branch");
    assert_eq!(topic["upstreamGone"], false);
    assert_eq!(topic["upstreamFullName"], "refs/heads/main");
    assert_eq!(topic["upstreamRemote"], ".");
    assert_eq!(topic["upstreamBranch"], "main");
}

// `review-regressions.test.ts`: "measures checkout process work with 1000 local branches".
#[tokio::test]
async fn measures_checkout_process_work_with_1000_local_branches() {
    let recording = Recording::new();
    let app = TestBackend::builder().runner(recording.clone()).build();
    let f = Fixture::over(base_repository().await, app).await;
    let head = f.repository.head().await;
    let created: String = (0..1000)
        .map(|index| format!("create refs/heads/topic-{index} {head}\n"))
        .collect();
    let options = RunOptions::new(&f.repository.path).stdin(created);
    let update = git_args!["update-ref", "--stdin"];
    let updated = f.repository.runner.run(&update, options).await;
    updated.expect("a thousand branches");

    for name in ["topic-0", "main", "topic-1", "main"] {
        let action = json!({ "kind": "checkout-branch", "fullName": format!("refs/heads/{name}") });
        let request = f.reference_request(action).await;
        recording.take();
        let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, request).await;
        assert_eq!(applied(&ended)["head"]["name"], name);
        // The original's bound is nine. The reference service lists branches, tags and
        // remote-tracking branches with three commands where the original used one; the facade
        // adds none: the head (2), the list (5) and the status, the files that the checkout brings
        // (ignored ones may be in their way), the checkout, the head again (2).
        let commands = recording.take();
        assert!(commands.len() <= 12, "{} commands: {commands:?}", commands.len());
    }
}
