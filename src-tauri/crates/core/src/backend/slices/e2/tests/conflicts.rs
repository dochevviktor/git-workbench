//! `repository:get-conflicts`, `repository:resolve-conflict` and
//! `repository:start-conflict-resolution`.
//!
//! The original cases start their merges, and end them, through channels of other slices. Here
//! Git itself starts them, which leaves the same state behind, and concludes them where a case
//! concludes one through Recovery.

use serde_json::json;

use super::{refused, succeeded, Fixture};
use crate::dto::OperationKind;
use crate::error::ErrorCode;
use crate::ipc::channels::*;
use crate::testing::TempRepo;

const PATH: &str = "conflict.txt";

/// The repository of `conflict-editor.test.ts`, in a merge of `feature` that conflicts in
/// [`PATH`]. Returns `HEAD` before the merge and the merged commit.
async fn merging() -> (Fixture, String, String) {
    let f = Fixture::with_files(&[(PATH, "header\nbase value\nfooter\n")]).await;
    let repository = &f.repository;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.write(PATH, "header\nfeature value\nfooter\n");
    repository.git(&["commit", "--quiet", "-am", "feature"]).await;
    let source = repository.head().await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write(PATH, "header\nmain value\nfooter\n");
    repository.git(&["commit", "--quiet", "-am", "main"]).await;
    let before = repository.head().await;
    assert!(repository.try_git(&["merge", "--no-edit", "feature"]).await.is_err());
    (f, before, source)
}

/// `conflict` of `p06-workflows.test.ts`: a merge of `feature` into `main` that conflicts in the
/// given way. Returns the merged commit and `HEAD`.
async fn conflict(repository: &TempRepo, kind: &str) -> (String, String) {
    if kind == "binary" {
        repository.write("value.txt", [0_u8, 1]);
        repository.git(&["commit", "--quiet", "-am", "Binary base"]).await;
    }
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    match kind {
        "delete" => {
            repository.git(&["rm", "--quiet", "value.txt"]).await;
        }
        "rename" => {
            repository.git(&["mv", "value.txt", "feature-name.txt"]).await;
        }
        "add" => {
            repository.write("added.txt", "feature\n");
        }
        "binary" => {
            repository.write("value.txt", [0_u8, 2]);
        }
        _ => {
            repository.write("value.txt", "feature\n");
        }
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Feature"]).await;
    let source = repository.head().await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    match kind {
        "rename" => {
            repository.git(&["mv", "value.txt", "main-name.txt"]).await;
        }
        "add" => {
            repository.write("added.txt", "main\n");
        }
        "binary" => {
            repository.write("value.txt", [0_u8, 3]);
        }
        _ => {
            repository.write("value.txt", "main\n");
        }
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Main"]).await;
    let head = repository.head().await;
    let _ = repository.try_git(&["merge", "--no-edit", "feature"]).await;
    (source, head)
}

// conflict-editor.test.ts

#[tokio::test]
async fn reads_operation_aware_merge_stages_and_writes_stages_then_commits_a_manual_result() {
    let (f, before, source) = merging().await;
    let repository = &f.repository;

    let state = f.conflicts(Some(PATH)).await;
    assert_eq!(state["operation"], json!("merge"));
    assert_eq!(state["oursLabel"], json!("Current 'main'"));
    assert_eq!(state["theirsLabel"], json!("Merged 'feature'"));
    assert_eq!(state["conflictedCount"], json!(1));
    let selected = &state["selected"];
    assert_eq!(
        (&selected["kind"], &selected["unresolvedRegions"]),
        (&json!("text"), &json!(1))
    );
    for (side, content) in [
        ("base", "header\nbase value\nfooter\n"),
        ("ours", "header\nmain value\nfooter\n"),
        ("theirs", "header\nfeature value\nfooter\n"),
    ] {
        let shown = (&selected[side]["state"], &selected[side]["content"]);
        assert_eq!(shown, (&json!("text"), &json!(content)), "{side}");
    }

    let unresolved = selected["result"]["content"].as_str().unwrap();
    let refusal = f
        .call(
            REPOSITORY_RESOLVE_CONFLICT,
            f.resolution(&state, PATH, "content", unresolved),
        )
        .await
        .expect_err("a refusal");
    assert_eq!(refusal.code, ErrorCode::OperationFailed);
    assert!(refusal.message.contains("every conflict marker"), "{}", refusal.message);

    let resolved = f
        .call(
            REPOSITORY_RESOLVE_CONFLICT,
            f.resolution(&state, PATH, "content", "header\nfeature value\nfooter\n"),
        )
        .await
        .unwrap();
    assert_eq!(resolved["conflictedCount"], json!(0));
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, PATH);
    assert_eq!(
        repository.git(&["show", &format!(":{PATH}")]).await,
        "header\nfeature value\nfooter"
    );

    // The reviewed conflict is no longer the current one.
    refused(
        f.call(
            REPOSITORY_RESOLVE_CONFLICT,
            f.resolution(&state, PATH, "choice", "ours"),
        )
        .await,
        ErrorCode::OperationFailed,
        "That file is no longer conflicted. Refresh Local Changes.",
    );

    succeeded(&f.commit("Merge resolved conflict").await);
    let parents = repository.git(&["show", "-s", "--format=%P", "HEAD"]).await;
    assert_eq!(parents, format!("{before} {source}"));
}

#[tokio::test]
async fn retains_conflict_inspection_across_a_fresh_service_and_abort_restores_the_original_tree() {
    let (f, before, _) = merging().await;
    assert_eq!(f.conflicts(Some(PATH)).await["conflictedCount"], json!(1));
    let f = f.restarted().await;
    assert_eq!(f.conflicts(Some(PATH)).await["conflictedCount"], json!(1));
    // The original aborts through Recovery, which is another slice's channel.
    f.repository.git(&["merge", "--abort"]).await;
    assert_eq!(f.repository.head().await, before);
    assert_eq!(f.repository.read(PATH), "header\nmain value\nfooter\n");
    assert_eq!(f.conflicts(None).await["conflictedCount"], json!(0));
}

/// `repository:start-conflict-resolution` runs the same resolution as an operation.
#[tokio::test]
async fn stages_a_resolution_as_an_operation() {
    let (f, _, _) = merging().await;
    let state = f.conflicts(Some(PATH)).await;
    let request = f.resolution(&state, PATH, "choice", "theirs");
    let ended = f.operation(REPOSITORY_START_CONFLICT_RESOLUTION, request.clone()).await;
    succeeded(&ended);
    assert_eq!(
        (
            ended.kind,
            ended.title.as_str(),
            ended.command.as_str(),
            ended.message.as_str()
        ),
        (
            OperationKind::ResolveConflict,
            "Resolve conflict.txt",
            "Stage conflict resolution",
            "Resolved and staged conflict.txt."
        )
    );
    assert_eq!(f.repository.read(PATH), "header\nfeature value\nfooter\n");
    assert_eq!(f.repository.git(&["ls-files", "--unmerged"]).await, "");

    // A second resolution of the same conflict ends as a failed operation.
    let again = f.operation(REPOSITORY_START_CONFLICT_RESOLUTION, request).await;
    assert_eq!(
        again.message,
        "That file is no longer conflicted. Refresh Local Changes."
    );
}

// p06-workflows.test.ts

/// "resolves %s conflicts after restart without touching unrelated changes" and the reading half
/// of "aborts an external %s merge after reopening and retains unrelated edits".
#[tokio::test]
async fn resolves_external_conflicts_after_restart_without_touching_unrelated_changes() {
    for kind in ["binary", "delete", "add", "rename"] {
        let f = Fixture::workflow().await;
        let (source, head) = conflict(&f.repository, kind).await;
        f.repository.write("unrelated.txt", "keep unstaged\n");
        f.repository.write("note.txt", "keep untracked\n");
        let f = f.restarted().await;
        let repository = &f.repository;
        let mut state = f.conflicts(None).await;
        assert!(state["conflictedCount"].as_u64().unwrap() > 0, "{kind}");
        while let Some(path) = state["selected"]["path"].as_str() {
            let request = f.resolution(&state, path, "choice", "theirs");
            state = f.call(REPOSITORY_RESOLVE_CONFLICT, request).await.unwrap();
        }
        assert_eq!(repository.git(&["ls-files", "--unmerged"]).await, "", "{kind}");
        // The original continues through Recovery, which is another slice's channel.
        repository.git(&["commit", "--quiet", "--no-edit"]).await;
        let parents = repository.git(&["show", "-s", "--format=%P", "HEAD"]).await;
        assert_eq!(parents, format!("{head} {source}"), "{kind}");
        assert_eq!(repository.read("unrelated.txt"), "keep unstaged\n");
        assert_eq!(repository.read("note.txt"), "keep untracked\n");
        let value = repository.path.join("value.txt");
        match kind {
            "binary" => assert_eq!(std::fs::read(value).unwrap(), [0, 2]),
            "delete" => assert!(!value.exists()),
            "rename" => assert_eq!(
                repository.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await,
                "feature-name.txt\nunrelated.txt"
            ),
            _ => {}
        }
    }
}

/// The commit half of "recovers a no-commit revert with %s after restart".
#[tokio::test]
async fn commits_a_resolved_no_commit_revert_after_restart() {
    let f = Fixture::workflow().await;
    let repository = &f.repository;
    repository.write("value.txt", "middle\n");
    repository.git(&["commit", "--quiet", "-am", "Middle"]).await;
    let target = repository.head().await;
    repository.write("value.txt", "latest\n");
    repository.git(&["commit", "--quiet", "-am", "Latest"]).await;
    let before = repository.head().await;
    // The original starts the revert through a history operation of another slice.
    assert!(repository.try_git(&["revert", "--no-commit", &target]).await.is_err());
    let f = f.restarted().await;
    let repository = &f.repository;
    let state = f.conflicts(Some("value.txt")).await;
    let request = f.resolution(&state, "value.txt", "choice", "theirs");
    f.call(REPOSITORY_RESOLVE_CONFLICT, request).await.unwrap();
    succeeded(&f.commit("Reviewed revert").await);
    assert_eq!(f.commit_context().await["pendingOperation"], json!(null));
    assert_eq!(repository.git(&["show", ":value.txt"]).await, "base");
    assert_eq!(repository.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
}
