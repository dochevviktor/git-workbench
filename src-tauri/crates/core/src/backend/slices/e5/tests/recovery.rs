//! The cases of `p06-workflows.test.ts` and `conflict-editor.test.ts` that end in this slice.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::{failed, succeeded, Fixture};
use crate::backend::testing::TestBackend;
use crate::dto::{FailureReason, OperationStatus, RepositoryOperation};
use crate::error::Result;
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::testing::{test_runner, TempRepo};

// p06-workflows.test.ts: "recovers a no-commit revert with %s after restart"

async fn recovers_a_no_commit_revert_after_restart_with(action: &str) {
    let f = Fixture::with_files(&[("value.txt", "base\n"), ("unrelated.txt", "original\n")]).await;
    f.repository.write("value.txt", "middle\n");
    f.git(&["commit", "--quiet", "-am", "Middle"]).await;
    let target = f.repository.head().await;
    f.repository.write("value.txt", "latest\n");
    f.git(&["commit", "--quiet", "-am", "Latest"]).await;
    let before = f.repository.head().await;
    let request = json!({ "id": f.id, "kind": "revert", "commitId": target });
    let preview = f.value(REPOSITORY_GET_HISTORY_OPERATION_PREVIEW, request).await;
    let revert = json!({
        "kind": "revert",
        "commitId": target,
        "snapshot": preview["snapshot"],
        "commitChanges": false,
        "autostash": false,
    });
    let request = json!({ "id": f.id, "action": revert });
    let stopped = f.operation(REPOSITORY_START_HISTORY_OPERATION, request).await;
    assert_eq!(stopped.status, OperationStatus::Failed);

    let f = f.restarted().await;
    if action != "abort" {
        let state = f.conflicts(Some("value.txt")).await;
        let resolution = json!({
            "id": f.id,
            "path": "value.txt",
            "snapshot": state["snapshot"],
            "choice": "theirs",
        });
        f.value(REPOSITORY_RESOLVE_CONFLICT, resolution).await;
    }
    let result = if action == "commit" {
        f.commit("Reviewed revert", "", false).await
    } else {
        f.recover(action).await
    };
    succeeded(&result);
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
    let staged = if action == "abort" { "latest" } else { "base" };
    assert_eq!(f.git(&["show", ":value.txt"]).await, staged);
    if action == "commit" {
        assert_eq!(f.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
    } else {
        assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
    }
}

#[tokio::test]
async fn recovers_a_no_commit_revert_with_continue_after_restart() {
    recovers_a_no_commit_revert_after_restart_with("continue").await;
}

#[tokio::test]
async fn recovers_a_no_commit_revert_with_abort_after_restart() {
    recovers_a_no_commit_revert_after_restart_with("abort").await;
}

#[tokio::test]
async fn recovers_a_no_commit_revert_with_commit_after_restart() {
    recovers_a_no_commit_revert_after_restart_with("commit").await;
}

/// Git, with every `git merge` held until the test lets it go.
struct Gate {
    inner: Arc<dyn GitRun>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl GitRun for Gate {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.first().is_some_and(|command| command == "merge") {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.run(args, options).await
    }
}

// conflict-editor.test.ts: "does not turn a cancelled merge into a successful resolution state".
// The snapshot of the references is read from the preview of the merge, as in `merge_modes`.

#[tokio::test]
async fn does_not_turn_a_cancelled_merge_into_a_successful_resolution_state() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("conflict.txt", "header\nbase value\nfooter\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.write("conflict.txt", "header\nfeature value\nfooter\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "feature"]).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("conflict.txt", "header\nmain value\nfooter\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "main"]).await;
    let before = repository.head().await;

    let gate = Arc::new(Gate {
        inner: test_runner(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let app = TestBackend::builder().runner(gate.clone()).build();
    let id = app.open_trusted(1, &repository).await.id;
    let f = Fixture { app, repository, id };
    let request = json!({ "id": f.id, "kind": "merge", "sourceFullName": "refs/heads/feature" });
    let preview = f.value(REPOSITORY_GET_MERGE_REBASE_PREVIEW, request).await;
    let action = json!({
        "kind": "merge",
        "mode": "default",
        "sourceFullName": "refs/heads/feature",
        "autostash": false,
        "snapshot": preview["snapshot"],
        "changesSnapshot": f.local_changes().await["snapshot"],
    });
    let request = json!({ "id": f.id, "action": action });
    let accepted: RepositoryOperation = f
        .app
        .call(1, REPOSITORY_START_MERGE_REBASE, request)
        .await
        .expect("an accepted operation");
    gate.entered.notified().await;
    f.value(REPOSITORY_CANCEL_OPERATION, json!({ "operationId": accepted.id }))
        .await;
    gate.release.notify_one();
    let finished = f.app.finished(1, &accepted.id).await;
    assert_eq!(finished.status, OperationStatus::Cancelled);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
}

/// Each of the two commits conflicts with the branch, one after the other.
#[tokio::test]
async fn a_continue_that_stops_at_the_next_conflict_says_so() {
    let f = Fixture::with_files(&[("one.txt", "base\n"), ("two.txt", "base\n")]).await;
    f.git(&["checkout", "--quiet", "-b", "topic"]).await;
    f.commit_all("one.txt", "topic\n", "one").await;
    f.commit_all("two.txt", "topic\n", "two").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.repository.write("one.txt", "main\n");
    f.commit_all("two.txt", "main\n", "main").await;
    f.git(&["checkout", "--quiet", "topic"]).await;
    assert!(f.repository.try_git(&["rebase", "main"]).await.is_err());
    f.repository.write("one.txt", "both\n");
    f.git(&["add", "one.txt"]).await;
    let next = f.recover("continue").await;
    failed(&next, FailureReason::Conflict);
    assert_eq!(
        next.message,
        "The next commit stopped with conflicts. Resolve and stage the files, then continue, skip, or abort from \
         Recovery."
    );
    assert!(next.output.contains("two.txt"), "{}", next.output);
    succeeded(&f.recover("skip").await);
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn an_abort_whose_saved_changes_do_not_apply_again_is_still_done() {
    let f = Fixture::with_files(&[("value.txt", "base\n"), ("mine.txt", "base\n")]).await;
    f.git(&["checkout", "--quiet", "-b", "topic"]).await;
    f.commit_all("value.txt", "topic\n", "topic").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.commit_all("value.txt", "main\n", "main").await;
    f.repository.write("new.txt", "saved\n");
    let request = json!({ "id": f.id, "kind": "merge", "sourceFullName": "refs/heads/topic" });
    let preview = f.value(REPOSITORY_GET_MERGE_REBASE_PREVIEW, request).await;
    let action = json!({
        "kind": "merge", "sourceFullName": "refs/heads/topic", "autostash": true,
        "snapshot": preview["snapshot"], "changesSnapshot": f.local_changes().await["snapshot"],
    });
    let request = json!({ "id": f.id, "action": action });
    let stopped = f.operation(REPOSITORY_START_MERGE_REBASE, request).await;
    failed(&stopped, FailureReason::Conflict);

    // Another program has made a file of the same name by now.
    f.repository.write("new.txt", "another\n");
    let aborted = f.recover("abort").await;
    succeeded(&aborted);
    assert!(
        aborted
            .message
            .starts_with("Recovery action completed, but the saved changes were not applied again."),
        "{}",
        aborted.message
    );
    let state = f.recovery().await;
    assert_eq!(state["copies"][0]["pending"], true);
    assert_eq!(f.repository.read("new.txt"), "another\n");
    assert_eq!(
        f.git(&[
            "show",
            &format!("{}^3:new.txt", state["copies"][0]["commitId"].as_str().unwrap())
        ])
        .await,
        "saved"
    );
}
