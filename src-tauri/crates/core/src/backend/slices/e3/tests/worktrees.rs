//! `repository:get-worktrees`, the worktree actions as operations, and the worktree locator.
//!
//! `worktree-service.test.ts` has no case that goes through the old `RepositoryService`. These
//! are the routed samples of the two channels, with what the facade adds to the service: titles,
//! the displayed command, the failure reason, the closed tab of a removed worktree and the path
//! behind a worktree's identifier.

use super::*;
use crate::backend::RepositoryLocation;
use crate::dto::{FailureReason, OperationKind};

async fn worktrees(f: &Fixture) -> Value {
    f.call(REPOSITORY_GET_WORKTREES, f.session())
        .await
        .expect("the worktrees")
}

async fn action(f: &Fixture, action: Value) -> RepositoryOperation {
    let snapshot = worktrees(f).await["snapshot"].clone();
    let request = json!({ "id": f.id, "action": action, "snapshot": snapshot });
    f.operation(REPOSITORY_START_WORKTREE_OPERATION, request).await
}

fn is_open(f: &Fixture, owner_id: crate::ipc::OwnerId, repository_id: &str) -> bool {
    let open = f.app.backend.list_open_cached(owner_id);
    open.iter().any(|summary| summary.id == repository_id)
}

#[tokio::test]
async fn creates_locates_and_removes_a_linked_worktree_and_closes_its_tab() {
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let f = Fixture::over(base_repository().await, app).await;
    f.git(&["branch", "topic"]).await;
    let listed = worktrees(&f).await;
    let entries = listed["worktrees"].as_array().expect("the worktrees");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (&entries[0]["isMain"], &entries[0]["isCurrent"]),
        (&json!(true), &json!(true))
    );

    // An action against a list that is no longer the repository's is refused.
    let stale = json!({ "id": f.id, "action": { "kind": "prune" }, "snapshot": snapshot() });
    let ended = f.operation(REPOSITORY_START_WORKTREE_OPERATION, stale).await;
    assert_eq!(ended.status, OperationStatus::Failed);
    assert_eq!(
        ended.message,
        "The worktree layout changed after it was read. Refresh and try again."
    );
    assert_eq!(
        (ended.title.as_str(), ended.result.is_none()),
        ("Prune worktrees", true)
    );

    let linked = f.repository.sibling("linked");
    let create = json!({ "kind": "create", "path": linked, "sourceFullName": "refs/heads/topic" });
    let request = json!({ "id": f.id, "action": create, "snapshot": listed["snapshot"] });
    let accepted: RepositoryOperation = f
        .app
        .call(1, REPOSITORY_START_WORKTREE_OPERATION, request)
        .await
        .expect("an accepted operation");
    assert_eq!(
        (accepted.kind, accepted.title.as_str(), accepted.command.as_str()),
        (OperationKind::Worktree, "Create worktree", "git worktree create")
    );
    let created = f.app.finished(1, &accepted.id).await;
    let value = applied(&created);
    assert_eq!(value["kind"], "create");
    assert!(
        created.command.starts_with("git \"worktree\" \"add\""),
        "{}",
        created.command
    );
    let worktree_id = value["worktreeId"].as_str().expect("the new worktree's id").to_owned();

    // The identifier names the registered worktree, and nothing that is not registered.
    let location = RepositoryLocation::Worktree {
        repository_id: f.id.clone(),
        worktree_id: worktree_id.clone(),
    };
    let located = f.app.backend.resolve_location(1, &location).await.expect("the path");
    assert_eq!(Path::new(&located), linked);
    let unregistered = RepositoryLocation::Worktree {
        repository_id: f.id.clone(),
        worktree_id: format!("worktree-{}", "0".repeat(64)),
    };
    let error = f
        .app
        .backend
        .resolve_location(1, &unregistered)
        .await
        .expect_err("no such worktree");
    assert_eq!(
        error.as_expected().map(|error| error.code),
        Some(ErrorCode::PathNotFound)
    );

    // Another window has the linked worktree open as a tab.
    let tab = f.app.open_path(2, &linked).await;
    std::fs::write(linked.join("local.txt"), "not committed\n").expect("a local file");
    let remove = |force: bool| json!({ "kind": "remove", "worktreeId": worktree_id, "force": force });
    let blocked = action(&f, remove(false)).await;
    assert_eq!(
        (blocked.status, blocked.title.as_str(), blocked.failure_reason),
        (
            OperationStatus::Failed,
            "Remove worktree",
            Some(FailureReason::LocalChanges)
        )
    );
    assert_eq!(result_of(&blocked)["status"], "blocked");
    assert!(is_open(&f, 2, &tab.id));

    let removed = action(&f, remove(true)).await;
    assert_eq!(applied(&removed)["path"], json!(located));
    assert_eq!(removed.failure_reason, None);
    assert!(!linked.exists());
    assert!(!is_open(&f, 2, &tab.id));
    assert!(is_open(&f, 1, &f.id) && is_open(&f, 2, &f.id));
    assert_eq!(worktrees(&f).await["worktrees"].as_array().map(Vec::len), Some(1));
}

/// Git forgets the worktree even when it cannot delete every file. A tab in what is left would read
/// a folder that is no repository any more, or the one around it.
#[cfg(unix)]
#[tokio::test]
async fn closes_the_tab_of_a_worktree_whose_removal_left_files_behind() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await;
    f.git(&["branch", "topic"]).await;
    let linked = f.repository.sibling("linked");
    let path = linked.to_string_lossy();
    f.git(&["worktree", "add", "--quiet", &path, "topic"]).await;
    let guarded = linked.join("guarded");
    std::fs::create_dir(&guarded).unwrap();
    std::fs::write(guarded.join("file"), "x").unwrap();
    let mode = |mode| std::fs::set_permissions(&guarded, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    if std::fs::write(guarded.join("probe"), "").is_ok() {
        eprintln!("skipped: permissions do not apply to this user");
        return;
    }
    let tab = f.app.open_path(1, &linked).await;
    let listed = worktrees(&f).await;
    let id = &listed["worktrees"][1]["id"];
    let removed = action(&f, json!({ "kind": "remove", "worktreeId": id, "force": true })).await;
    mode(0o755);
    assert_eq!(removed.status, OperationStatus::Failed);
    assert!(
        removed.message.contains("could not delete all of its files"),
        "{}",
        removed.message
    );
    assert!(guarded.join("file").exists());
    assert!(!is_open(&f, 1, &tab.id) && is_open(&f, 1, &f.id));
}
