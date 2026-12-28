//! `history-operations.test.ts`, "F19 cherry-pick, revert, and reset".
//!
//! Conflicts are read and resolved through `repository:get-conflicts` and
//! `repository:resolve-conflict`, and the history through `repository:get-history`.

use serde_json::{json, Value};

use super::{failed, succeeded, Fixture};
use crate::dto::{FailureReason, OperationKind, RepositoryOperation};
use crate::ipc::channels::*;
use crate::testing::TempRepo;

struct History {
    f: Fixture,
    base: String,
    /// The tip of `feature`.
    source: String,
    /// `main` before the operation.
    before: String,
}

/// `main` and `feature` each have one commit over `Base`. With `conflict` both change
/// `value.txt`; otherwise each adds a file of its own.
async fn fixture(conflict: bool) -> History {
    let repository = TempRepo::init().await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("value.txt", "base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Base"]).await;
    let base = repository.head().await;

    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.write("value.txt", if conflict { "feature\n" } else { "base\n" });
    if !conflict {
        repository.write("feature.txt", "feature\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Feature change"]).await;
    let source = repository.head().await;

    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("value.txt", if conflict { "main\n" } else { "base\n" });
    if !conflict {
        repository.write("main.txt", "main\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Main change"]).await;
    let before = repository.head().await;
    History {
        f: Fixture::over(repository).await,
        base,
        source,
        before,
    }
}

async fn preview(f: &Fixture, request: Value) -> Value {
    f.value(REPOSITORY_GET_HISTORY_OPERATION_PREVIEW, request).await
}

async fn start(f: &Fixture, action: Value) -> RepositoryOperation {
    let request = json!({ "id": f.id, "action": action });
    f.operation(REPOSITORY_START_HISTORY_OPERATION, request).await
}

fn cherry_action(preview: &Value) -> Value {
    json!({
        "kind": "cherry-pick",
        "commitId": preview["targetCommitId"],
        "snapshot": preview["snapshot"],
        "commitChanges": true,
        "appendOrigin": false,
        "autostash": false,
    })
}

fn revert_action(preview: &Value, commit_changes: bool) -> Value {
    json!({
        "kind": "revert",
        "commitId": preview["targetCommitId"],
        "snapshot": preview["snapshot"],
        "commitChanges": commit_changes,
        "autostash": false,
    })
}

fn reset_action(preview: &Value, mode: &str, confirm_discard: bool) -> Value {
    json!({
        "kind": "reset",
        "targetCommitId": preview["targetCommitId"],
        "mode": mode,
        "snapshot": preview["snapshot"],
        "changesSnapshot": preview["workingChanges"]["snapshot"],
        "confirmDiscard": confirm_discard,
    })
}

fn text(value: &Value) -> &str {
    value.as_str().expect("text")
}

#[tokio::test]
async fn cherry_picks_a_selected_commit_and_preserves_the_source_author_and_message() {
    let History { f, source, before, .. } = fixture(false).await;
    let preview = preview(&f, json!({ "kind": "cherry-pick", "id": f.id, "commitId": source })).await;
    assert_eq!(preview["kind"], "cherry-pick");
    assert_eq!(preview["canStart"], true);
    assert_eq!(preview["targetSubject"], "Feature change");
    let result = start(&f, cherry_action(&preview)).await;
    succeeded(&result);
    assert_eq!(result.kind, OperationKind::CherryPick);
    assert_eq!(f.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD"]).await, "Feature change");
    assert_eq!(f.git(&["show", "-s", "--format=%an", "HEAD"]).await, "Test Author");
    assert_eq!(f.repository.read("feature.txt"), "feature\n");
}

#[tokio::test]
async fn reverts_a_selected_commit_and_supports_a_staged_no_commit_result() {
    let History { f, source, before, .. } = fixture(false).await;
    let cherry = preview(&f, json!({ "kind": "cherry-pick", "id": f.id, "commitId": source })).await;
    start(&f, cherry_action(&cherry)).await;
    let preview = preview(&f, json!({ "kind": "revert", "id": f.id, "commitId": source })).await;
    let result = start(&f, revert_action(&preview, false)).await;
    succeeded(&result);
    assert_eq!(result.kind, OperationKind::Revert);
    assert_ne!(f.git(&["rev-parse", "HEAD"]).await, before);
    assert!(f
        .git(&["diff", "--cached", "--name-only"])
        .await
        .contains("feature.txt"));
    assert!(!f.repository.path.join("feature.txt").exists());
}

#[tokio::test]
async fn leaves_a_cherry_pick_conflict_in_recovery_labels_its_sides_then_continues_it() {
    let History { f, source, .. } = fixture(true).await;
    let preview = preview(&f, json!({ "kind": "cherry-pick", "id": f.id, "commitId": source })).await;
    failed(&start(&f, cherry_action(&preview)).await, FailureReason::Conflict);
    assert_eq!(f.recovery().await["pendingOperation"], "cherry-pick");
    let conflict = f.conflicts(Some("value.txt")).await;
    assert_eq!(conflict["operation"], "cherry-pick");
    assert_eq!(conflict["oursLabel"], "Current 'main'");
    assert!(text(&conflict["theirsLabel"]).contains("Cherry-picked"));
    let resolution = json!({
        "id": f.id,
        "path": "value.txt",
        "snapshot": conflict["snapshot"],
        "content": "feature\n",
    });
    let resolved = f.value(REPOSITORY_RESOLVE_CONFLICT, resolution).await;
    assert_eq!(resolved["conflictedCount"], 0);
    succeeded(&f.recover("continue").await);
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD"]).await, "Feature change");
    assert_eq!(f.repository.read("value.txt"), "feature\n");
}

#[tokio::test]
async fn aborts_a_revert_conflict_and_restores_the_original_branch_and_worktree() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("value.txt", "base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Base"]).await;
    repository.write("value.txt", "middle\n");
    repository.git(&["commit", "--quiet", "-am", "Middle change"]).await;
    let target = repository.head().await;
    repository.write("value.txt", "latest\n");
    repository.git(&["commit", "--quiet", "-am", "Latest change"]).await;
    let before = repository.head().await;
    let f = Fixture::over(repository).await;

    let preview = preview(&f, json!({ "kind": "revert", "id": f.id, "commitId": target })).await;
    failed(&start(&f, revert_action(&preview, true)).await, FailureReason::Conflict);
    let conflict = f.conflicts(Some("value.txt")).await;
    assert_eq!(conflict["operation"], "revert");
    assert_eq!(conflict["oursLabel"], "Current 'main'");
    assert!(text(&conflict["theirsLabel"]).contains("Reverted"));
    succeeded(&f.recover("abort").await);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
    assert_eq!(f.repository.read("value.txt"), "latest\n");
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

// "reset %s moves HEAD while keeping the worktree"

async fn reset_moves_head_while_keeping_the_worktree(mode: &str) {
    let History { f, base, .. } = fixture(false).await;
    f.repository.write("value.txt", "working\n");
    let request = json!({ "kind": "reset", "id": f.id, "targetCommitId": base, "mode": mode });
    let preview = preview(&f, request).await;
    let result = start(&f, reset_action(&preview, mode, false)).await;
    succeeded(&result);
    assert_eq!(result.kind, OperationKind::Reset);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, base);
    let staged = f.repository.try_git(&["show", ":main.txt"]).await;
    if mode == "soft" {
        assert_eq!(staged.expect("the staged file").text().trim_end(), "main");
    } else {
        assert!(staged.is_err());
    }
    assert_eq!(f.repository.read("value.txt"), "working\n");
}

#[tokio::test]
async fn reset_soft_moves_head_while_keeping_the_worktree() {
    reset_moves_head_while_keeping_the_worktree("soft").await;
}

#[tokio::test]
async fn reset_mixed_moves_head_while_keeping_the_worktree() {
    reset_moves_head_while_keeping_the_worktree("mixed").await;
}

#[tokio::test]
async fn hard_reset_saves_a_recovery_copy_before_discarding_tracked_changes() {
    let History { f, base, .. } = fixture(false).await;
    f.repository.write("value.txt", "local staged\n");
    f.git(&["add", "--all"]).await;
    f.repository.write("value.txt", "local unstaged\n");
    let request = json!({ "kind": "reset", "id": f.id, "targetCommitId": base, "mode": "hard" });
    let preview = preview(&f, request).await;
    let result = start(&f, reset_action(&preview, "hard", true)).await;
    succeeded(&result);
    assert_eq!(result.kind, OperationKind::Reset);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, base);
    assert_eq!(f.repository.read("value.txt"), "base\n");
    let recovery = f.recovery().await;
    assert_eq!(recovery["copies"].as_array().unwrap().len(), 1);
    assert_eq!(recovery["copies"][0]["pending"], false);
    let apply = json!({
        "id": f.id,
        "action": "apply",
        "copyId": recovery["copies"][0]["id"],
        "snapshot": recovery["snapshot"],
    });
    succeeded(&f.operation(REPOSITORY_RECOVER, apply).await);
    assert_eq!(f.repository.read("value.txt"), "local unstaged\n");
}

#[tokio::test]
async fn recovers_a_reflog_only_commit_with_the_existing_mixed_reset_workflow() {
    let History { f, before, .. } = fixture(false).await;
    let lost = f.commit_all("recovered.txt", "recovered\n", "Lost main commit").await;
    f.git(&["reset", "--hard", &before]).await;

    let page = json!({ "id": f.id, "offset": 0, "limit": 100 });
    let ids = |history: &Value| -> Vec<String> {
        let commits = history["commits"].as_array().expect("commits");
        commits.iter().map(|commit| text(&commit["id"]).to_owned()).collect()
    };
    let normal = f.value(REPOSITORY_GET_HISTORY, page.clone()).await;
    assert!(!ids(&normal).contains(&lost));
    let reflog_page = json!({ "id": f.id, "offset": 0, "limit": 100, "mode": "reflog" });
    let reflog = f.value(REPOSITORY_GET_HISTORY, reflog_page).await;
    assert_eq!(reflog["commits"][0]["id"], lost.as_str());
    assert_eq!(reflog["commits"][0]["subject"], "Lost main commit");

    let request = json!({ "kind": "reset", "id": f.id, "targetCommitId": lost, "mode": "mixed" });
    let preview = preview(&f, request).await;
    let result = start(&f, reset_action(&preview, "mixed", false)).await;
    succeeded(&result);
    assert_eq!(result.kind, OperationKind::Reset);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, lost);
    assert_eq!(f.git(&["show", ":recovered.txt"]).await, "recovered");
    assert!(!f.repository.path.join("recovered.txt").exists());
    assert!(ids(&f.value(REPOSITORY_GET_HISTORY, page).await).contains(&lost));
}
