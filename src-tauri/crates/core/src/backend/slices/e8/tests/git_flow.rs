//! `repository:get-git-flow` and `repository:start-git-flow-operation`: the cases of
//! `gitflow-service.test.ts`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use super::*;
use crate::dto::{FailureReason, OperationKind};
use crate::error::{GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::testing::test_runner;

struct Flow {
    app: TestBackend,
    repository: TempRepo,
    id: String,
}

fn configuration(tag_prefix: Option<&str>) -> Value {
    let mut value = json!({
        "productionBranch": "main",
        "developBranch": "develop",
        "featurePrefix": "feature/",
        "releasePrefix": "release/",
        "hotfixPrefix": "hotfix/",
    });
    if let Some(prefix) = tag_prefix {
        value["tagPrefix"] = json!(prefix);
    }
    value
}

fn start(topic: &str, name: &str) -> Value {
    json!({ "kind": "start", "type": topic, "name": name })
}

/// A finish with merge commits, both destinations, and the topic branch deleted.
fn finish(topic: &str, name: &str, tag_message: &str) -> Value {
    json!({
        "kind": "finish",
        "type": topic,
        "name": name,
        "noFastForward": true,
        "mergeIntoDevelop": true,
        "keepBranch": false,
        "tagMessage": tag_message,
    })
}

#[track_caller]
fn applied(operation: &RepositoryOperation) -> &Value {
    succeeded(operation);
    assert_eq!(operation.failure_reason, None);
    let value = result_of(operation);
    assert_eq!(value["status"], "applied", "{value}");
    value
}

#[track_caller]
fn blocked(operation: &RepositoryOperation) -> &Value {
    assert_eq!(operation.status, OperationStatus::Failed);
    let value = result_of(operation);
    assert_eq!(value["status"], "blocked", "{value}");
    value
}

impl Flow {
    async fn new() -> Self {
        Self::over(TestBackend::new()).await
    }

    async fn over(app: TestBackend) -> Self {
        let repository = TempRepo::init().await;
        repository.commit_file("README.md", "baseline\n", "baseline").await;
        let id = app.open_trusted(1, &repository).await.id;
        Self { app, repository, id }
    }

    async fn initialized(self, tag_prefix: &str) -> Self {
        let action = json!({ "kind": "initialize", "config": configuration(Some(tag_prefix)) });
        applied(&self.apply(action).await);
        self
    }

    /// The same repository in a backend that was started again on the same profile.
    async fn restarted(self) -> Self {
        let app = self.app.restart().await;
        assert_eq!(app.open(1, &self.repository).await.id, self.id);
        Self { app, ..self }
    }

    async fn context_of(&self, id: &str) -> Value {
        call(&self.app, REPOSITORY_GET_GIT_FLOW, json!({ "id": id }))
            .await
            .expect("the Git-flow state")
    }

    async fn context(&self) -> Value {
        self.context_of(&self.id).await
    }

    /// Runs an action against the state as it is now.
    async fn apply_in(&self, id: &str, mut action: Value) -> RepositoryOperation {
        action["snapshot"] = self.context_of(id).await["snapshot"].clone();
        let request = json!({ "id": id, "action": action });
        operation(&self.app, REPOSITORY_START_GIT_FLOW_OPERATION, request).await
    }

    async fn apply(&self, action: Value) -> RepositoryOperation {
        self.apply_in(&self.id, action).await
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    async fn commit_in(&self, directory: &Path, file: &str, contents: &str, message: &str) {
        std::fs::write(directory.join(file), contents).expect("a file");
        self.repository.git_in(directory, &["add", "--", file]).await;
        self.repository
            .git_in(directory, &["commit", "--quiet", "-m", message])
            .await;
    }

    async fn commit(&self, file: &str, contents: &str, message: &str) {
        self.commit_in(&self.repository.path, file, contents, message).await;
    }

    async fn has_ref(&self, name: &str) -> bool {
        let found = self
            .repository
            .try_git(&["show-ref", "--verify", "--quiet", name])
            .await;
        found.is_ok()
    }
}

#[tokio::test]
async fn finishes_a_topic_from_its_linked_worktree_and_honors_fast_forward_retention_and_production_only_options() {
    let f = Flow::new().await.initialized("v").await;
    let production = f.git(&["rev-parse", "main"]).await;
    let linked = f.repository.sibling("topic-worktree");
    let path = linked.to_string_lossy().into_owned();
    f.git(&["worktree", "add", "--quiet", "-b", "feature/linked", &path, "develop"])
        .await;
    let id = f.app.open_path(1, &linked).await.id;
    f.app.trust(1, &id).await;
    f.commit_in(&linked, "linked.txt", "feature\n", "linked feature").await;
    let source = f.repository.git_in(&linked, &["rev-parse", "HEAD"]).await;
    let mut feature = finish("feature", "linked", "");
    feature["noFastForward"] = json!(false);
    feature["keepBranch"] = json!(true);
    applied(&f.apply_in(&id, feature).await);
    assert_eq!(f.git(&["rev-parse", "main"]).await, production);
    assert_eq!(f.git(&["rev-parse", "develop"]).await, source);
    assert!(f.has_ref("refs/heads/feature/linked").await);

    applied(&f.apply_in(&id, start("release", "4.0")).await);
    f.commit_in(&linked, "VERSION", "4.0\n", "release").await;
    assert_eq!(f.context_of(&id).await["capabilities"]["canFinish"], false);
    f.git(&["checkout", "--quiet", "-b", "parking"]).await;
    let mut release = finish("release", "4.0", "Version four");
    release["noFastForward"] = json!(false);
    release["mergeIntoDevelop"] = json!(false);
    let finished = f.apply_in(&id, release).await;
    let value = applied(&finished);
    assert_eq!(
        (&value["tag"], &value["context"]["head"]["name"]),
        (&json!("refs/tags/v4.0"), &json!("main"))
    );
    assert_eq!(f.git(&["rev-parse", "develop"]).await, source);
    assert_eq!(f.git(&["cat-file", "-t", "v4.0"]).await, "tag");
    assert!(!f.has_ref("refs/heads/release/4.0").await);
}

#[tokio::test]
async fn resumes_a_feature_conflict_after_restarting_without_merging_it_into_production() {
    let f = Flow::new().await.initialized("").await;
    let main = f.git(&["rev-parse", "main"]).await;
    applied(&f.apply(start("feature", "conflict")).await);
    f.commit("README.md", "feature\n", "feature edit").await;
    f.git(&["checkout", "--quiet", "develop"]).await;
    f.commit("README.md", "develop\n", "develop edit").await;
    f.git(&["checkout", "--quiet", "feature/conflict"]).await;
    let failed = f.apply(finish("feature", "conflict", "")).await;
    assert_eq!(failed.failure_reason, Some(FailureReason::Conflict));
    let value = blocked(&failed);
    assert_eq!(value["reason"], "conflict");
    assert_eq!(value["context"]["pendingFinish"]["name"], "conflict");
    assert_eq!(value["context"]["pendingOperation"], "merge");

    let f = f.restarted().await;
    let step = f.context().await["pendingFinish"]["step"].clone();
    assert!(step.as_str().expect("a step").contains("develop"));
    f.repository.write("README.md", "resolved\n");
    f.git(&["add", "README.md"]).await;
    let finished = f.apply(json!({ "kind": "continue" })).await;
    assert_eq!(finished.title, "Continue Git-flow finish");
    let context = &applied(&finished)["context"];
    assert_eq!(
        (&context["pendingFinish"], &context["pendingOperation"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(context["head"]["name"], "develop");
    assert_eq!(f.git(&["rev-parse", "main"]).await, main);
    assert!(!f.has_ref("refs/heads/feature/conflict").await);
    assert_eq!(f.repository.read("README.md"), "resolved\n");
}

#[tokio::test]
async fn retains_production_and_the_prefixed_tag_when_a_later_release_merge_is_stopped() {
    let f = Flow::new().await.initialized("v").await;
    applied(&f.apply(start("release", "2.0")).await);
    f.commit("README.md", "release\n", "release edit").await;
    f.git(&["checkout", "--quiet", "develop"]).await;
    f.commit("README.md", "develop\n", "develop edit").await;
    f.git(&["checkout", "--quiet", "release/2.0"]).await;
    let failed = f.apply(finish("release", "2.0", "Version two")).await;
    let value = blocked(&failed);
    assert_eq!(
        (&value["reason"], &value["tag"]),
        (&json!("conflict"), &json!("refs/tags/v2.0"))
    );
    let production = f.git(&["rev-parse", "main"]).await;
    assert_eq!(f.git(&["rev-parse", "v2.0^{commit}"]).await, production);
    f.git(&["merge", "--abort"]).await;
    let stopped = f.apply(json!({ "kind": "stop" })).await;
    assert_eq!(stopped.title, "Stop Git-flow finish");
    assert_eq!(applied(&stopped)["context"]["pendingFinish"], Value::Null);
    assert_eq!(f.git(&["rev-parse", "main"]).await, production);
    assert!(f.has_ref("refs/heads/release/2.0").await);
    assert!(f.has_ref("refs/tags/v2.0").await);
}

/// The installed Git, whose first merge completes and is then reported as interrupted.
struct InterruptedMerge {
    inner: Arc<dyn GitRun>,
    interrupted: AtomicBool,
}

#[async_trait]
impl GitRun for InterruptedMerge {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let result = self.inner.run(args, options).await?;
        if args[0] == "merge" && !self.interrupted.swap(true, Ordering::SeqCst) {
            return Err(GitError::Cancelled.into());
        }
        Ok(result)
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn recognizes_a_completed_merge_interrupted_before_journaling_its_result_and_does_not_duplicate_it() {
    let runner = Arc::new(InterruptedMerge {
        inner: test_runner(),
        interrupted: AtomicBool::new(false),
    });
    let app = TestBackend::builder().runner(runner.clone()).build();
    let f = Flow::over(app).await.initialized("").await;
    applied(&f.apply(start("hotfix", "3.0")).await);
    f.commit("hotfix.txt", "fix\n", "fix").await;
    let mut action = finish("hotfix", "3.0", "");
    action["keepBranch"] = json!(true);
    let interrupted = f.apply(action).await;
    assert!(runner.interrupted.load(Ordering::SeqCst));
    assert_ne!(interrupted.status, OperationStatus::Succeeded);
    assert!(interrupted.result.is_none());
    let production = f.git(&["rev-parse", "main"]).await;

    let f = f.restarted().await;
    let finished = f.apply(json!({ "kind": "continue" })).await;
    assert_eq!(applied(&finished)["context"]["pendingFinish"], Value::Null);
    assert_eq!(f.git(&["rev-parse", "main"]).await, production);
    assert!(f.has_ref("refs/heads/hotfix/3.0").await);
    assert_eq!(f.git(&["show", "develop:hotfix.txt"]).await, "fix");
}

#[tokio::test]
async fn preflights_both_finish_destinations_before_writing_any_history_when_another_worktree_owns_one() {
    let f = Flow::new().await.initialized("").await;
    applied(&f.apply(start("release", "occupied")).await);
    f.commit("release.txt", "release\n", "release").await;
    let refs = f.git(&["show-ref"]).await;
    let development = f.repository.sibling("development").to_string_lossy().into_owned();
    f.git(&["worktree", "add", "--quiet", &development, "develop"]).await;
    blocked(&f.apply(finish("release", "occupied", "")).await);
    assert_eq!(f.git(&["show-ref"]).await, refs);
    assert_eq!(f.context().await["head"]["name"], "release/occupied");
}

#[tokio::test]
async fn initializes_and_completes_feature_release_and_hotfix_lifecycles() {
    let f = Flow::new().await;
    let unconfigured = f.context().await;
    assert_eq!(unconfigured["status"], "unconfigured");
    let capabilities = &unconfigured["capabilities"];
    assert_eq!(
        (
            &capabilities["canInitialize"],
            &capabilities["canStart"],
            &capabilities["canFinish"]
        ),
        (&json!(true), &json!(false), &json!(false))
    );

    let request = json!({
        "id": f.id,
        "action": { "kind": "initialize", "config": configuration(None), "snapshot": unconfigured["snapshot"] },
    });
    let accepted: RepositoryOperation = f
        .app
        .call(1, REPOSITORY_START_GIT_FLOW_OPERATION, request)
        .await
        .expect("an accepted operation");
    assert_eq!(
        (accepted.kind, accepted.title.as_str(), accepted.command.as_str()),
        (OperationKind::GitFlow, "Initialize Git-flow", "git flow initialize")
    );
    let initialized = f.app.finished(1, &accepted.id).await;
    let value = applied(&initialized);
    assert_eq!(
        (&value["kind"], &value["createdBranch"]),
        (&json!("initialize"), &json!("refs/heads/develop"))
    );
    assert!(f.has_ref("refs/heads/develop").await);

    let started = f.apply(start("feature", "settings")).await;
    assert_eq!(started.title, "Start feature 'settings'");
    assert!(started.command.starts_with("git \""), "{}", started.command);
    let value = applied(&started);
    assert_eq!(value["createdBranch"], "refs/heads/feature/settings");
    assert_eq!(value["context"]["head"]["name"], "feature/settings");
    f.commit("settings.txt", "feature\n", "feature settings").await;
    let production = f.git(&["rev-parse", "main"]).await;
    let finished = f.apply(finish("feature", "settings", "")).await;
    assert_eq!(finished.title, "Finish feature 'settings'");
    let value = applied(&finished);
    assert_eq!(value["deletedBranch"], "refs/heads/feature/settings");
    assert_eq!(value["context"]["head"]["name"], "develop");
    assert!(!f.has_ref("refs/heads/feature/settings").await);
    assert_eq!(f.git(&["rev-parse", "main"]).await, production);
    assert_eq!(f.git(&["show", "develop:settings.txt"]).await, "feature");

    for (topic, name, file, contents, tag_message) in [
        ("release", "1.0.0", "VERSION", "1.0.0\n", "Release 1.0.0"),
        ("hotfix", "1.0.1", "fix.txt", "hotfix\n", ""),
    ] {
        applied(&f.apply(start(topic, name)).await);
        f.commit(file, contents, "topic edit").await;
        let finished = f.apply(finish(topic, name, tag_message)).await;
        let value = applied(&finished);
        assert_eq!(value["deletedBranch"], json!(format!("refs/heads/{topic}/{name}")));
        assert_eq!(value["tag"], json!(format!("refs/tags/{name}")));
        assert_eq!(value["context"]["head"]["name"], "develop");
    }
    assert_eq!(f.git(&["cat-file", "-t", "refs/tags/1.0.0"]).await, "tag");
    assert_eq!(f.git(&["show", "refs/heads/develop:fix.txt"]).await, "hotfix");
}

#[tokio::test]
async fn refuses_stale_and_dirty_mutations_without_changing_refs() {
    let f = Flow::new().await;
    let initialized = f
        .apply(json!({ "kind": "initialize", "config": configuration(None) }))
        .await;
    let snapshot = applied(&initialized)["context"]["snapshot"].clone();
    let local = f.repository.write("local.txt", "unsaved\n");
    assert_eq!(f.context().await["capabilities"]["canStart"], false);
    let refused = f.apply(start("feature", "blocked")).await;
    assert_eq!(refused.failure_reason, Some(FailureReason::LocalChanges));
    assert_eq!(blocked(&refused)["reason"], "dirty");
    assert!(!f.has_ref("refs/heads/feature/blocked").await);

    std::fs::remove_file(local).expect("a removed file");
    f.git(&["branch", "external"]).await;
    let mut action = start("feature", "stale");
    action["snapshot"] = snapshot;
    let request = json!({ "id": f.id, "action": action });
    let stale = operation(&f.app, REPOSITORY_START_GIT_FLOW_OPERATION, request).await;
    assert_eq!(
        (stale.status, stale.message.as_str()),
        (
            OperationStatus::Failed,
            "The Git-flow configuration or branches changed after they were read. Refresh and try again."
        )
    );
    assert!(stale.result.is_none());
    assert!(!f.has_ref("refs/heads/feature/stale").await);
}
