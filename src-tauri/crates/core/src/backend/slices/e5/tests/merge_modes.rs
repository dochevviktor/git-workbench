//! `merge-modes.test.ts`, "P1-006 catalogue merge modes".
//!
//! The original read the snapshot of the references with `repository:get-reference-context`,
//! which belongs to a slice that is not in this build. The preview of the merge carries the same
//! snapshot, so the cases read it there.

use serde_json::{json, Value};

use super::{succeeded, Fixture};
use crate::dto::RepositoryOperation;
use crate::ipc::channels::*;
use crate::testing::TempRepo;

struct Merge {
    f: Fixture,
    /// `main` before the merge.
    before: String,
    /// The tip of `feature`.
    source: String,
}

/// `feature` is one commit ahead of `main`; when `divergent`, `main` has a commit of its own.
async fn fixture(divergent: bool) -> Merge {
    let repository = TempRepo::init().await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("base.txt", "base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.write("feature.txt", "feature\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "feature addition"]).await;
    let source = repository.head().await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    if divergent {
        repository.write("main.txt", "main\n");
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "main addition"]).await;
    }
    let before = repository.head().await;
    Merge {
        f: Fixture::over(repository).await,
        before,
        source,
    }
}

async fn merge(f: &Fixture, mode: &str, autostash: bool) -> RepositoryOperation {
    let preview = f
        .value(
            REPOSITORY_GET_MERGE_REBASE_PREVIEW,
            json!({ "id": f.id, "kind": "merge", "sourceFullName": "refs/heads/feature" }),
        )
        .await;
    let changes = f.local_changes().await;
    let action = json!({
        "kind": "merge",
        "mode": mode,
        "sourceFullName": "refs/heads/feature",
        "autostash": autostash,
        "snapshot": preview["snapshot"],
        "changesSnapshot": changes["snapshot"],
    });
    f.operation(REPOSITORY_START_MERGE_REBASE, json!({ "id": f.id, "action": action }))
        .await
}

fn text(value: &Value) -> &str {
    value.as_str().expect("text")
}

#[tokio::test]
async fn fast_forwards_by_default_even_with_merge_ff_false_and_no_commit_still_fast_forwards() {
    for mode in ["default", "no-commit"] {
        let Merge { f, source, .. } = fixture(false).await;
        f.git(&["config", "merge.ff", "false"]).await;
        succeeded(&merge(&f, mode, false).await);
        assert_eq!(f.git(&["rev-parse", "HEAD"]).await, source);
        assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
    }
}

#[tokio::test]
async fn creates_both_ordered_parents_for_no_fast_forward_on_an_otherwise_linear_history() {
    let Merge { f, before, source } = fixture(false).await;
    succeeded(&merge(&f, "no-ff", false).await);
    assert_eq!(
        f.git(&["show", "-s", "--format=%P", "HEAD"]).await,
        format!("{before} {source}")
    );
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn pauses_a_divergent_no_commit_merge_and_completes_through_the_ordinary_composer() {
    let Merge { f, before, source } = fixture(true).await;
    succeeded(&merge(&f, "no-commit", false).await);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
    assert_eq!(f.git(&["rev-parse", "MERGE_HEAD"]).await, source);
    let context = f.commit_context().await;
    assert_eq!(context["pendingOperation"], "merge");
    assert_eq!(context["stagedCount"], 1);
    assert!(text(&context["pendingMessage"]).contains("Merge branch 'feature'"));
    succeeded(&f.commit("Merge branch 'feature'", "", false).await);
    assert_eq!(
        f.git(&["show", "-s", "--format=%P", "HEAD"]).await,
        format!("{before} {source}")
    );
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn persists_a_squash_pause_across_a_fresh_service_and_completes_as_a_single_parent_commit() {
    let Merge { f, before, .. } = fixture(false).await;
    succeeded(&merge(&f, "squash", false).await);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
    let merge_head = ["rev-parse", "--verify", "--quiet", "MERGE_HEAD"];
    assert!(f.repository.try_git(&merge_head).await.is_err());
    let f = f.restarted().await;
    let context = f.commit_context().await;
    assert_eq!(context["pendingOperation"], "squash");
    assert!(text(&context["pendingMessage"]).contains("feature addition"));
    succeeded(&f.commit("Squashed feature", "", false).await);
    assert_eq!(f.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn aborts_a_squash_preserving_a_later_unrelated_unstaged_edit() {
    let Merge { f, before, .. } = fixture(false).await;
    succeeded(&merge(&f, "squash", false).await);
    f.repository.write("base.txt", "unrelated later edit\n");
    succeeded(&f.recover("abort").await);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, before);
    assert_eq!(f.git(&["diff", "--cached", "--name-only"]).await, "");
    assert_eq!(f.repository.read("base.txt"), "unrelated later edit\n");
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn defers_saved_local_changes_until_squash_continuation_finishes() {
    let Merge { f, .. } = fixture(false).await;
    f.repository.write("base.txt", "saved edit\n");
    succeeded(&merge(&f, "squash", true).await);
    assert_eq!(f.repository.read("base.txt"), "base\n");
    assert_eq!(f.recovery().await["copies"][0]["pending"], true);
    succeeded(&f.recover("continue").await);
    assert_eq!(f.repository.read("base.txt"), "saved edit\n");
    assert_eq!(f.recovery().await["copies"][0]["pending"], false);
}
