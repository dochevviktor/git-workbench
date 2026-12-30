//! `repository:list-stashes`, `repository:get-stash-details` and
//! `repository:start-stash-operation`.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::{refused, succeeded, Fixture};
use crate::backend::testing::TestBackend;
use crate::dto::{FailureReason, OperationKind, OperationStatus};
use crate::error::{ErrorCode, GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::repositories::stash::fixtures::many_stashes;
use crate::repositories::stash_application::{begin_stash_application, STASH_APPLICATION_FILE};
use crate::testing::TempRepo;

/// The commit exists, so its message says so, and why its ID is missing goes to the log.
#[tokio::test]
async fn a_problem_after_a_commit_is_logged() {
    let repository = TempRepo::with_commit().await;
    let runner = InterferingRunner::answering(repository.runner.clone(), |args| {
        (args == ["rev-parse", "--verify", "HEAD"]).then(|| Err(GitError::Spawn.into()))
    });
    let app = TestBackend::builder().runner(Arc::new(runner)).build();
    let fixture = Fixture::over(repository, app).await;
    fixture.repository.write("file.txt", "two\n");
    fixture.repository.git(&["add", "--all"]).await;
    let committed = fixture.commit("Second").await;
    assert!(
        committed.message.starts_with("The commit was created"),
        "{}",
        committed.message
    );
    let expected = format!("After a commit, reading its ID failed: {}", GitError::Spawn);
    assert_eq!(*fixture.app.logged.lock().unwrap(), [expected]);
}

/// The commit is there, but the stash it completes is still shown as being applied.
#[tokio::test]
async fn a_problem_after_a_commit_is_shown_with_what_to_do() {
    let repository = TempRepo::with_commit().await;
    let journal = repository.git_dir().join(STASH_APPLICATION_FILE);
    let blocked = journal.clone();
    let runner = InterferingRunner::after(repository.runner.clone(), move |args| {
        // A folder in the place of the record cannot be removed like a file.
        if args.iter().any(|arg| arg == "commit") && args[0] != "stash" {
            fs::remove_file(&blocked).unwrap();
            fs::create_dir(&blocked).unwrap();
        }
    });
    let app = TestBackend::builder().runner(Arc::new(runner)).build();
    let f = Fixture::over(repository, app).await;
    f.repository.write("file.txt", "stashed\n");
    succeeded(&f.save_all("pending").await);
    let stash = f.stashes().await.remove(0).commit_id;
    let git_dir = f.repository.git_dir();
    begin_stash_application(&*f.repository.runner, &f.repository.path, &git_dir, &stash, None)
        .await
        .unwrap();
    f.repository.write("file.txt", "resolved\n");
    f.repository.git(&["add", "--all"]).await;
    let committed = f.commit("Second").await;
    succeeded(&committed);
    let id = f.repository.head().await;
    assert_eq!(
        committed.message,
        format!(
            "Created commit {}. The stash is still shown as being applied, because its record could not be removed. \
             Choose Continue stash.",
            &id[..7]
        )
    );
    let logged = f.app.logged.lock().unwrap().join(" ");
    assert!(logged.contains("removing the stash-application journal"), "{logged}");
}

// stash-service.test.ts

#[tokio::test]
async fn stages_new_files_into_a_two_parent_stash_and_preserves_the_existing_staged_distinction() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write(".gitignore", "ignored.txt\n");
    repository.git(&["add", ".gitignore"]).await;
    repository.git(&["commit", "--quiet", "-m", "ignore"]).await;
    let head = repository.head().await;
    repository.write("a.txt", "staged\n");
    repository.git(&["add", "a.txt"]).await;
    repository.write("a.txt", "unstaged\n");
    repository.write("new.txt", "new file\n");
    repository.write("ignored.txt", "ignored\n");
    let saved = f
        .stash_action(json!({
            "kind": "save",
            "message": "",
            "includeUntracked": false,
            "stageNewFiles": true,
            "paths": [],
            "changesSnapshot": f.changes_snapshot().await,
        }))
        .await;
    succeeded(&saved);
    assert_eq!(
        (saved.kind, saved.title.as_str()),
        (OperationKind::Stash, "Save changes as stash")
    );
    let entry = f.stashes().await.remove(0);
    let id = entry.commit_id.as_str();
    let parents = repository.git(&["show", "-s", "--format=%P", id]).await;
    assert_eq!(parents.split(' ').count(), 2);
    assert_eq!(repository.git(&["show", &format!("{id}^2:new.txt")]).await, "new file");
    assert_eq!(repository.git(&["show", &format!("{id}^2:a.txt")]).await, "staged");
    assert_eq!(repository.git(&["show", &format!("{id}:a.txt")]).await, "unstaged");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.read("ignored.txt"), "ignored\n");
    let applied = f.stash_action(json!({ "kind": "apply", "stashId": id })).await;
    succeeded(&applied);
    assert_eq!(applied.message, "Applied stash@{0}; the stash was retained.");
    assert_eq!(repository.git(&["show", ":a.txt"]).await, "staged");
    assert_eq!(repository.git(&["show", ":new.txt"]).await, "new file");
}

#[tokio::test]
async fn renames_a_non_top_stash_while_preserving_all_saved_objects_and_worktree_contents() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write("a.txt", "first stash\n");
    assert_eq!(f.save_all("first").await.message, "Saved stash 'first'.");
    let first = f.stashes().await.remove(0);
    repository.write("b.txt", "second stash\n");
    succeeded(&f.save_all("second").await);
    let renamed = f
        .stash_action(json!({ "kind": "rename", "stashId": first.commit_id, "message": "renamed café" }))
        .await;
    succeeded(&renamed);
    assert_eq!(
        (renamed.title.as_str(), renamed.message.as_str()),
        ("Rename stash", "Renamed the stash and moved it to the top of the list.")
    );
    let messages: Vec<String> = f.stashes().await.into_iter().map(|entry| entry.message).collect();
    assert_eq!(messages, ["renamed café", "second"]);
    let saved = repository.git(&["show", &format!("{}:a.txt", first.commit_id)]).await;
    assert_eq!(saved, "first stash");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

/// Git would make the stash without the edit, then fail to take the changes out of the files.
#[tokio::test]
async fn does_not_begin_to_save_a_staged_file_with_an_edit_git_was_told_to_ignore() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::stash().await;
        f.repository.write("a.txt", "staged\n");
        f.repository.git(&["add", "a.txt"]).await;
        f.repository.git(&["update-index", flag, "a.txt"]).await;
        f.repository.write("a.txt", "hidden\n");
        f.repository.write("b.txt", "other\n");
        f.repository.write("new.txt", "new\n");
        let status = f.repository.git(&["status", "--short"]).await;
        let saved = f
            .stash_action(json!({
                "kind": "save", "message": "before", "includeUntracked": false, "stageNewFiles": true, "paths": []
            }))
            .await;
        assert_eq!(saved.status, OperationStatus::Failed, "{flag}");
        assert_eq!(
            saved.message,
            "Git is set to ignore changes to 'a.txt', which also has staged changes, so nothing was saved. Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree) and save again."
        );
        assert_eq!(f.repository.git(&["status", "--short"]).await, status);
        assert_eq!(f.repository.read("a.txt"), "hidden\n");
        assert!(f.stashes().await.is_empty());

        // The same edit in a file that is not to be saved stops nothing, and stays.
        f.repository
            .git(&["restore", "--staged", "--ignore-skip-worktree-bits", "a.txt"])
            .await;
        f.repository.git(&["update-index", flag, "a.txt"]).await;
        succeeded(&f.save_all("before").await);
        assert_eq!(f.repository.read("a.txt"), "hidden\n");
        assert_eq!(f.repository.read("b.txt"), "b base\n");
    }
}

/// Git refuses a path its index does not have, which the old name of a staged rename is.
#[tokio::test]
async fn saves_all_with_a_staged_rename_and_a_staged_deletion() {
    let f = Fixture::stash().await;
    f.repository.git(&["mv", "a.txt", "renamed.txt"]).await;
    f.repository.git(&["rm", "--quiet", "b.txt"]).await;
    f.repository.write("new.txt", "new\n");
    let saved = f
        .stash_action(json!({
            "kind": "save", "message": "all", "includeUntracked": true, "paths": [],
            "changesSnapshot": f.changes_snapshot().await,
        }))
        .await;
    succeeded(&saved);
    assert_eq!(saved.message, "Saved stash 'all'.");
    assert_eq!(f.repository.git(&["status", "--short"]).await, "");
    let stash = &f.stashes().await[0];
    assert!(stash.includes_untracked);
    succeeded(
        &f.stash_action(json!({ "kind": "pop", "stashId": stash.commit_id }))
            .await,
    );
    assert_eq!(
        f.repository.git(&["status", "--short"]).await,
        "D  b.txt\nR  a.txt -> renamed.txt\n?? new.txt"
    );
}

/// Git leaves a nested repository where it is. Alone it would give an empty stash.
#[tokio::test]
async fn saves_and_applies_beside_a_nested_repository_and_names_it() {
    let fixture = Fixture::stash().await;
    let repository = &fixture.repository;
    let nested = repository.path.join("nested");
    std::fs::create_dir(&nested).unwrap();
    repository.git_in(&nested, &["init", "--quiet"]).await;
    repository.write("nested/work.txt", "work\n");
    let refused = fixture.save_all("Only").await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(
        refused.message,
        "Only 'nested/' changed. A stash holds the files of this repository, not nested repositories or submodules."
    );
    assert_eq!(repository.git(&["stash", "list"]).await, "");

    repository.write("a.txt", "edited\n");
    let saved = fixture.save_all("Files").await;
    succeeded(&saved);
    assert_eq!(
        saved.message,
        "Saved stash 'Files'. 'nested/' stayed as it was: a stash does not hold nested repositories or \
         submodules."
    );
    assert_eq!(repository.read("nested/work.txt"), "work\n");
    let stash = fixture.stashes().await.remove(0).commit_id;
    let popped = fixture.stash_action(json!({ "kind": "pop", "stashId": stash })).await;
    succeeded(&popped);
    assert_eq!(repository.read("a.txt"), "edited\n");
    assert_eq!(repository.git(&["stash", "list"]).await, "");
}

/// A submodule at another commit stays there; what is staged of it stays apart from an application.
#[tokio::test]
async fn saves_and_applies_beside_a_changed_submodule() {
    let fixture = Fixture::stash().await;
    let repository = &fixture.repository;
    let source = TempRepo::with_commit().await;
    source.commit_file("file.txt", "two\n", "second").await;
    let url = source.path.to_str().unwrap();
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            url,
            "module",
        ])
        .await;
    repository.git(&["commit", "--quiet", "-m", "Submodule"]).await;
    let module = repository.path.join("module");
    repository.git_in(&module, &["checkout", "--quiet", "HEAD~1"]).await;
    let first = repository.git_in(&module, &["rev-parse", "HEAD"]).await;
    repository.write("a.txt", "edited\n");
    let selected = fixture
        .stash_action(json!({
            "kind": "save", "message": "", "includeUntracked": false, "paths": ["a.txt", "module"]
        }))
        .await;
    assert_eq!(
        selected.message,
        "'module' is a submodule, which a stash does not hold. Take it out of the selection."
    );
    succeeded(
        &fixture
            .stash_action(json!({
                "kind": "save", "message": "", "includeUntracked": false, "paths": ["a.txt"]
            }))
            .await,
    );
    assert_eq!(repository.git(&["status", "--porcelain"]).await, " M module");
    let stash = fixture.stashes().await.remove(0).commit_id;
    let apply = json!({ "kind": "apply", "stashId": stash });

    repository.git(&["add", "module"]).await;
    let refused = fixture.stash_action(apply.clone()).await;
    assert_eq!(refused.failure_reason, Some(FailureReason::LocalChanges));
    repository.git(&["reset", "--quiet", "module"]).await;
    succeeded(&fixture.stash_action(apply).await);
    assert_eq!(repository.read("a.txt"), "edited\n");
    assert_eq!(repository.git_in(&module, &["rev-parse", "HEAD"]).await, first);
}

#[tokio::test]
async fn renames_the_newest_stash() {
    let f = Fixture::stash().await;
    f.repository.write("a.txt", "saved\n");
    succeeded(&f.save_all("before").await);
    let entry = f.stashes().await.remove(0);
    let renamed = f
        .stash_action(json!({ "kind": "rename", "stashId": entry.commit_id, "message": "after" }))
        .await;
    succeeded(&renamed);
    let listed = f.stashes().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].commit_id.as_str(), listed[0].message.as_str()),
        (entry.commit_id.as_str(), "after")
    );
}

#[tokio::test]
async fn retains_a_conflicting_pop_and_accepts_external_resolution_without_moving_head() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write("a.txt", "stash change\n");
    succeeded(&f.save_all("conflict").await);
    let entry = f.stashes().await.remove(0);
    repository.write("a.txt", "branch change\n");
    repository.git(&["add", "a.txt"]).await;
    repository.git(&["commit", "--quiet", "-m", "branch"]).await;
    let head = repository.head().await;
    repository.write("note.txt", "untracked note\n");
    let popped = f
        .stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
        .await;
    assert_eq!(
        (popped.status, popped.failure_reason),
        (OperationStatus::Failed, Some(FailureReason::Conflict))
    );
    assert!(
        popped
            .message
            .starts_with("The stash could not be applied, so it was retained. "),
        "{}",
        popped.message
    );
    // The original counts the conflicts through Recovery, which is another slice's channel.
    let conflicts = f.conflicts(None).await;
    assert_eq!(
        (&conflicts["conflictedCount"], &conflicts["operation"]),
        (&json!(1), &json!("stash"))
    );
    assert_eq!(f.stashes().await.len(), 1);
    assert_eq!(repository.read("note.txt"), "untracked note\n");
    repository.write("a.txt", "stash change\n");
    repository.git(&["add", "a.txt"]).await;
    assert_eq!(f.conflicts(None).await["conflictedCount"], json!(0));
    assert_eq!(repository.head().await, head);
    assert_eq!(f.stashes().await.len(), 1);
}

#[tokio::test]
async fn saves_only_selected_files_and_restores_staged_state_with_apply_index() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write("a.txt", "a staged\n");
    repository.git(&["add", "--", "a.txt"]).await;
    repository.write("a.txt", "a staged and unstaged\n");
    repository.write("b.txt", "b remains\n");
    repository.write("untracked.txt", "untracked remains\n");

    let saved = f
        .stash_action(json!({
            "kind": "save",
            "message": "selected work",
            "includeUntracked": false,
            "paths": ["a.txt"],
            "changesSnapshot": f.changes_snapshot().await,
        }))
        .await;
    succeeded(&saved);
    assert_eq!(
        (saved.kind, saved.title.as_str(), saved.message.as_str()),
        (
            OperationKind::Stash,
            "Save selected changes as stash",
            "Saved stash 'selected work'."
        )
    );
    assert_eq!(repository.read("a.txt"), "a base\n");
    assert_eq!(repository.read("b.txt"), "b remains\n");
    assert_eq!(repository.read("untracked.txt"), "untracked remains\n");

    let entries = f.stashes().await;
    assert_eq!(entries.len(), 1);
    let selected = &entries[0];
    assert_eq!(
        (selected.message.as_str(), selected.includes_untracked),
        ("selected work", false)
    );

    // Save the remaining files so the selected stash can be applied to a clean worktree.
    let remaining = f
        .stash_action(json!({ "kind": "save", "message": "remaining work", "includeUntracked": true, "paths": [] }))
        .await;
    succeeded(&remaining);
    succeeded(
        &f.stash_action(json!({ "kind": "apply", "stashId": selected.commit_id }))
            .await,
    );
    let staged = repository.git(&["diff", "--cached", "--", "a.txt"]).await;
    assert!(staged.contains("+a staged"), "{staged}");
    let unstaged = repository.git(&["diff", "--", "a.txt"]).await;
    assert!(unstaged.contains("+a staged and unstaged"), "{unstaged}");
    let listed = f.stashes().await;
    assert!(listed.iter().any(|entry| entry.commit_id == selected.commit_id));
}

/// Only what was chosen is saved: the file a copy came from has changes of its own.
#[tokio::test]
async fn saves_a_selected_copy_without_the_file_it_was_copied_from() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.git(&["config", "status.renames", "copies"]).await;
    repository.write("copy.txt", "a base\n");
    repository.write("a.txt", "a base\nmore\n");
    repository.git(&["add", "copy.txt", "a.txt"]).await;
    assert!(repository
        .git(&["status", "--porcelain"])
        .await
        .contains("C  a.txt -> copy.txt"));
    let saved = f
        .stash_action(json!({
            "kind": "save", "message": "copy", "includeUntracked": false, "paths": ["copy.txt"]
        }))
        .await;
    succeeded(&saved);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "M  a.txt");
    assert_eq!(repository.read("a.txt"), "a base\nmore\n");
    let stash = &f.stashes().await[0].commit_id;
    let changed = repository
        .git(&["diff", "--name-status", "--no-renames", &format!("{stash}^1"), stash])
        .await;
    assert_eq!(changed, "A\tcopy.txt");
}

#[tokio::test]
async fn does_not_delete_a_stash_when_pop_cannot_apply_to_a_dirty_worktree() {
    let f = Fixture::stash().await;
    f.repository.write("a.txt", "saved\n");
    succeeded(&f.save_all("conflicting pop").await);
    let entry = f.stashes().await.remove(0);
    f.repository.write("a.txt", "local\n");
    let popped = f
        .stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
        .await;
    assert_eq!(
        (popped.status, popped.failure_reason, popped.message.as_str()),
        (
            OperationStatus::Failed,
            Some(FailureReason::LocalChanges),
            "Tracked files have local changes. Save or commit them before applying a stash."
        )
    );
    let listed = f.stashes().await;
    assert!(listed.iter().any(|candidate| candidate.commit_id == entry.commit_id));
}

/// The stash half of "inspects and exports commit, stash, and selected working patches", then a
/// pop and a drop of what was inspected.
#[tokio::test]
async fn inspects_pops_and_drops_a_stash() {
    let f = Fixture::stash().await;
    f.repository.write("a.txt", "working\n");
    succeeded(&f.save_all("export me").await);
    let entry = f.stashes().await.remove(0);
    let request = json!({ "id": f.id, "stashId": entry.commit_id });
    let details = f.call(REPOSITORY_GET_STASH_DETAILS, request).await.unwrap();
    assert_eq!(
        (&details["state"], &details["entry"]["message"]),
        (&json!("text"), &json!("export me"))
    );
    assert!(details["content"].as_str().unwrap().contains("working"));

    let popped = f
        .stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
        .await;
    succeeded(&popped);
    assert_eq!(popped.message, "Applied and deleted stash@{0}.");
    assert_eq!(f.repository.read("a.txt"), "working\n");
    assert!(f.stashes().await.is_empty());

    // What is gone can neither be inspected nor deleted.
    let gone = json!({ "id": f.id, "stashId": entry.commit_id });
    refused(
        f.call(REPOSITORY_GET_STASH_DETAILS, gone).await,
        ErrorCode::OperationFailed,
        "That stash is no longer available. Refresh the stash list and try again.",
    );
    let dropped = f
        .stash_action(json!({ "kind": "drop", "stashId": entry.commit_id }))
        .await;
    assert_eq!(
        (dropped.status, dropped.failure_reason, dropped.message.as_str()),
        (
            OperationStatus::Failed,
            Some(FailureReason::NotFound),
            "That stash no longer exists. Refresh the stash list."
        )
    );

    succeeded(&f.save_all("drop me").await);
    let entry = f.stashes().await.remove(0);
    let dropped = f
        .stash_action(json!({ "kind": "drop", "stashId": entry.commit_id }))
        .await;
    succeeded(&dropped);
    assert_eq!(
        (dropped.command.as_str(), dropped.message.as_str()),
        ("git stash drop \"stash@{0}\"", "Deleted stash@{0}.")
    );
    assert!(f.stashes().await.is_empty());
    assert_eq!(f.repository.read("a.txt"), "a base\n");
}

// p06-workflows.test.ts

#[tokio::test]
async fn refuses_an_unborn_stash_before_stage_new_files_can_alter_the_index() {
    let f = Fixture::workflow().await;
    let repository = &f.repository;
    repository.git(&["checkout", "--orphan", "unborn"]).await;
    repository.git(&["rm", "--cached", "-r", "."]).await;
    let status = repository.git(&["status", "--porcelain"]).await;
    let result = f
        .stash_action(json!({
            "kind": "save",
            "message": "",
            "stageNewFiles": true,
            "includeUntracked": false,
            "paths": [],
        }))
        .await;
    assert_eq!(
        (result.status, result.message.as_str()),
        (
            OperationStatus::Failed,
            "Create the first commit before saving a stash."
        )
    );
    assert_eq!(repository.git(&["status", "--porcelain"]).await, status);
    assert_eq!(repository.git(&["ls-files"]).await, "");
}

#[tokio::test]
async fn stashes_one_hunk_keeps_other_changes_and_restores_its_staging_distinction() {
    for area in ["staged", "unstaged"] {
        let f = Fixture::workflow().await;
        let repository = &f.repository;
        let base: String = (0..30).map(|line| format!("line {line}\n")).collect();
        repository.write("value.txt", &base);
        repository.git(&["commit", "--quiet", "-am", "Lines"]).await;
        let changed = base
            .replace("line 2\n", "selected\n")
            .replace("line 22\n", "remaining\n");
        repository.write("value.txt", &changed);
        if area == "staged" {
            repository.git(&["add", "value.txt"]).await;
        }
        repository.write("unrelated.txt", "staged separately\n");
        repository.git(&["add", "unrelated.txt"]).await;
        let diff = f.diff(area, "value.txt").await;
        let result = f
            .stash_action(json!({
                "kind": "save-selection",
                "target": Fixture::target(area, "value.txt"),
                "selection": { "kind": "hunk", "hunk": 0 },
                "snapshot": diff.snapshot,
                "message": "Just the first hunk",
            }))
            .await;
        succeeded(&result);
        assert_eq!(
            (result.title.as_str(), result.command.as_str(), result.message.as_str()),
            (
                "Save selected changes as stash",
                "git stash store",
                "Saved the selected changes as a stash."
            )
        );
        assert_eq!(repository.read("value.txt"), base.replace("line 22\n", "remaining\n"));
        assert_eq!(repository.git(&["show", ":unrelated.txt"]).await, "staged separately");
        let stash = f.stashes().await.remove(0);
        let saved = repository
            .git(&["stash", "show", "--name-only", &stash.commit_id])
            .await;
        assert_eq!(saved, "value.txt");
        // Commit the unselected work, then inspect the native stash's selected patch and index parent.
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "Remaining work"]).await;
        succeeded(
            &f.stash_action(json!({ "kind": "apply", "stashId": stash.commit_id }))
                .await,
        );
        assert_eq!(repository.read("value.txt"), changed);
        let staged = repository.git(&["diff", "--cached", "--name-only"]).await;
        assert_eq!(staged, if area == "staged" { "value.txt" } else { "" });
    }
}

#[tokio::test]
async fn stashes_only_selected_lines_and_rejects_a_stale_line_selection() {
    let f = Fixture::workflow().await;
    let repository = &f.repository;
    repository.write("value.txt", "selected\n");
    let diff = f.diff("unstaged", "value.txt").await;
    let lines: Vec<&str> = diff.content.split('\n').collect();
    let offset = lines.iter().position(|line| line.starts_with("@@")).unwrap() + 1;
    let added = lines.iter().position(|line| *line == "+selected").unwrap() - offset;
    let mut request = json!({
        "kind": "save-selection",
        "message": "Only the added line",
        "target": Fixture::target("unstaged", "value.txt"),
        "snapshot": diff.snapshot,
        "selection": { "kind": "lines", "hunk": 0, "lineIndexes": [added] },
    });
    repository.write("value.txt", "different\n");
    let stale = f.stash_action(request.clone()).await;
    assert_eq!(
        (stale.status, stale.message.as_str()),
        (
            OperationStatus::Failed,
            "The file changed after its diff was read. Refresh the changes and try again."
        )
    );
    assert!(f.stashes().await.is_empty());
    repository.write("value.txt", "selected\n");
    request["snapshot"] = json!(f.diff("unstaged", "value.txt").await.snapshot);
    succeeded(&f.stash_action(request).await);
    assert_eq!(
        repository.git(&["show", "refs/stash:value.txt"]).await,
        "base\nselected"
    );
    assert_eq!(repository.read("value.txt"), "");
    assert_eq!(repository.git(&["show", ":value.txt"]).await, "base");
}

#[tokio::test]
async fn uses_literal_file_selections_and_keeps_unrelated_staged_changes_outside_a_selected_stash() {
    let f = Fixture::workflow().await;
    let repository = &f.repository;
    repository.write("a[1].txt", "literal base\n");
    repository.write("a1.txt", "other base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Paths"]).await;
    repository.write("a[1].txt", "selected\n");
    repository.git(&["add", "--", "a[1].txt"]).await;
    repository.write("a1.txt", "keep unstaged\n");
    repository.write("unrelated.txt", "keep staged\n");
    repository.git(&["add", "unrelated.txt"]).await;
    let result = f
        .stash_action(json!({
            "kind": "save",
            "message": "Literal path",
            "includeUntracked": false,
            "paths": ["a[1].txt"],
        }))
        .await;
    succeeded(&result);
    assert_eq!(repository.git(&["stash", "show", "--name-only"]).await, "a[1].txt");
    assert_eq!(
        repository.git(&["show", "refs/stash^2:unrelated.txt"]).await,
        "original"
    );
    assert_eq!(repository.git(&["show", ":unrelated.txt"]).await, "keep staged");
    assert_eq!(repository.read("a1.txt"), "keep unstaged\n");
}

// Edits Git was told to ignore

#[tokio::test]
async fn does_not_start_an_application_over_an_edit_git_was_told_to_ignore() {
    for (mark, clear) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        let f = Fixture::stash().await;
        let repository = &f.repository;
        repository.write("a.txt", "saved\n");
        succeeded(&f.save_all("saved").await);
        let entry = f.stashes().await.remove(0);
        repository.git(&["update-index", mark, "a.txt"]).await;
        repository.write("a.txt", "hidden\n");
        for kind in ["apply", "pop"] {
            let refused = f
                .stash_action(json!({ "kind": kind, "stashId": entry.commit_id }))
                .await;
            assert_eq!(
                (refused.status, refused.message.as_str()),
                (
                    OperationStatus::Failed,
                    "Git is set to ignore changes to 'a.txt', which the saved changes also contain, so they were not applied. Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them. The saved changes are retained."
                )
            );
            // Nothing is pending, so nothing can be aborted over the edit.
            assert_eq!(f.conflicts(None).await["operation"], json!("unknown"));
            assert_eq!(repository.read("a.txt"), "hidden\n");
            assert_eq!(f.stashes().await.len(), 1);
        }
        repository.git(&["update-index", clear, "a.txt"]).await;
        repository.git(&["restore", "a.txt"]).await;
        succeeded(
            &f.stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
                .await,
        );
        assert_eq!(repository.read("a.txt"), "saved\n");
    }
}

/// A file may be called "conflict"; only unmerged entries of the index are one.
#[tokio::test]
async fn a_refused_stash_is_no_conflict_because_of_a_file_name() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write("conflict.txt", "saved\n");
    repository.git(&["add", "conflict.txt"]).await;
    succeeded(&f.save_all("new file").await);
    let entry = f.stashes().await.remove(0);
    repository.write("conflict.txt", "another\n");
    let refused = f
        .stash_action(json!({ "kind": "apply", "stashId": entry.commit_id }))
        .await;
    assert_eq!(
        (refused.status, refused.failure_reason),
        (OperationStatus::Failed, Some(FailureReason::Other)),
        "{}",
        refused.message
    );
    assert!(refused.message.contains("conflict.txt"), "{}", refused.message);
    assert_eq!(repository.read("conflict.txt"), "another\n");

    // Git changed nothing, so nothing waits to be finished or aborted.
    let record = repository.git_dir().join(STASH_APPLICATION_FILE);
    assert!(!record.exists());
    fs::remove_file(repository.path.join("conflict.txt")).unwrap();
    succeeded(
        &f.stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
            .await,
    );
    assert_eq!(repository.read("conflict.txt"), "saved\n");
}

/// Git restores the untracked files last, so the others are changed by then.
#[tokio::test]
async fn a_stash_that_was_applied_in_part_stays_to_be_finished_or_aborted() {
    for changes_a_tracked_file in [true, false] {
        let f = Fixture::stash().await;
        let repository = &f.repository;
        if changes_a_tracked_file {
            repository.write("a.txt", "saved\n");
        }
        repository.write("one.txt", "saved\n");
        repository.write("two.txt", "saved\n");
        succeeded(
            &f.stash_action(json!({ "kind": "save", "message": "", "includeUntracked": true, "paths": [] }))
                .await,
        );
        let entry = f.stashes().await.remove(0);
        repository.write("one.txt", "another\n");
        let applied = f
            .stash_action(json!({ "kind": "apply", "stashId": entry.commit_id }))
            .await;
        assert_eq!(applied.status, OperationStatus::Failed);
        assert_eq!(repository.read("one.txt"), "another\n");
        assert_eq!(repository.read("two.txt"), "saved\n");
        assert!(repository.git_dir().join(STASH_APPLICATION_FILE).exists());
    }
}

/// Entries that are still unmerged, but of no operation Git has a record of.
#[tokio::test]
async fn a_save_that_git_refuses_over_unmerged_entries_is_a_conflict() {
    let f = Fixture::stash().await;
    let repository = &f.repository;
    repository.write("a.txt", "stash change\n");
    repository.git(&["stash", "push", "--quiet"]).await;
    repository.write("a.txt", "branch change\n");
    repository.git(&["commit", "--quiet", "-am", "branch"]).await;
    repository.try_git(&["stash", "apply"]).await.unwrap_err();
    let saved = f.save_all("again").await;
    assert_eq!(
        (saved.status, saved.failure_reason),
        (OperationStatus::Failed, Some(FailureReason::Conflict)),
        "{}",
        saved.message
    );
    assert_eq!(f.stashes().await.len(), 1);
}

#[tokio::test]
async fn acts_on_a_stash_beyond_the_ones_listed() {
    let f = Fixture::stash().await;
    f.repository.write("a.txt", "the oldest\n");
    succeeded(&f.save_all("the oldest").await);
    let oldest = f.stashes().await.remove(0);
    many_stashes(&f.repository, 1_000).await;

    let listed = f.stashes().await;
    assert_eq!(listed.len(), 1_000);
    assert!(listed.iter().all(|entry| entry.commit_id != oldest.commit_id));
    let popped = f
        .stash_action(json!({ "kind": "pop", "stashId": oldest.commit_id }))
        .await;
    succeeded(&popped);
    assert_eq!(popped.message, "Applied and deleted stash@{1000}.");
    assert_eq!(f.repository.read("a.txt"), "the oldest\n");
}

/// A pop asked for again would apply the changes twice.
#[tokio::test]
async fn a_pop_whose_stash_cannot_be_deleted_is_done() {
    let repository = TempRepo::init().await;
    repository.commit_file("a.txt", "a base\n", "base").await;
    let runner = InterferingRunner::answering(repository.runner.clone(), |args| {
        (args[0] == "stash" && args[1] == "drop").then(|| Err(GitError::Timeout.into()))
    });
    let app = TestBackend::builder().runner(Arc::new(runner)).build();
    let f = Fixture::over(repository, app).await;
    f.repository.write("a.txt", "changed\n");
    succeeded(&f.save_all("kept").await);
    let entry = f.stashes().await.remove(0);
    let popped = f
        .stash_action(json!({ "kind": "pop", "stashId": entry.commit_id }))
        .await;
    succeeded(&popped);
    assert_eq!(
        popped.message,
        "Applied stash@{0}, but it could not be deleted. If it is still in the list, delete it there."
    );
    assert_eq!(f.repository.read("a.txt"), "changed\n");
    assert_eq!(f.stashes().await, [entry]);
}

/// When a [`Stopping`] runner ends the command it was told to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Before,
    After,
}

/// Ends one `git stash push` or `git stash apply` as a stopped command, before or after its work.
struct Stopping {
    inner: Arc<dyn GitRun>,
    next: Mutex<Option<(Stop, GitError)>>,
    /// Whether the stash list can be read again after that.
    unreadable: AtomicBool,
    stopped: AtomicBool,
}

#[async_trait]
impl GitRun for Stopping {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let is = |action: &str| args.first().is_some_and(|arg| arg == "stash") && args[1] == action;
        if is("list") && self.stopped.load(Ordering::SeqCst) && self.unreadable.load(Ordering::SeqCst) {
            return Err(GitError::Timeout.into());
        }
        let stop = if is("push") || is("apply") {
            self.next.lock().unwrap().take()
        } else {
            None
        };
        let Some((when, error)) = stop else {
            return self.inner.run(args, options).await;
        };
        if when == Stop::After {
            self.inner.run(args, options).await?;
        }
        self.stopped.store(true, Ordering::SeqCst);
        Err(error.into())
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

impl Stopping {
    async fn fixture() -> (Fixture, Arc<Self>) {
        let repository = TempRepo::init().await;
        repository.write("a.txt", "a base\n");
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "base"]).await;
        let runner = Arc::new(Self {
            inner: repository.runner.clone(),
            next: Mutex::default(),
            unreadable: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        let app = TestBackend::builder().runner(runner.clone()).build();
        (Fixture::over(repository, app).await, runner)
    }

    fn stop(&self, when: Stop, error: GitError) {
        *self.next.lock().unwrap() = Some((when, error));
    }
}

#[tokio::test]
async fn a_save_that_was_stopped_says_whether_there_is_a_stash() {
    for paths in [json!([]), json!(["a.txt"])] {
        for (error, before, after) in [
            (
                GitError::Cancelled,
                "Saving was cancelled before a stash was made.",
                "the operation was cancelled before Git had removed all",
            ),
            (
                GitError::Timeout,
                "Git took too long, so no stash was made.",
                "Git took too long to remove all",
            ),
        ] {
            let (f, runner) = Stopping::fixture().await;
            let save = json!({ "kind": "save", "message": "", "includeUntracked": false, "paths": paths });
            f.repository.write("a.txt", "changed\n");
            runner.stop(Stop::Before, error.clone());
            let stopped = f.stash_action(save.clone()).await;
            assert_eq!(stopped.message, format!("{before} The local changes are as they were."));
            assert_eq!(f.repository.read("a.txt"), "changed\n");
            assert!(f.stashes().await.is_empty());

            runner.stop(Stop::After, error);
            let stopped = f.stash_action(save).await;
            assert_eq!(stopped.status, OperationStatus::Failed);
            let stash = f.stashes().await.remove(0);
            assert!(
                stopped.message.contains(&format!(
                    " saved as stash {}, but {after} of the saved changes from the working tree.",
                    &stash.commit_id[..7]
                )),
                "{}",
                stopped.message
            );
        }
    }
}

#[tokio::test]
async fn a_save_does_not_guess_when_the_stash_list_cannot_be_read() {
    for paths in [json!([]), json!(["a.txt"])] {
        let (f, runner) = Stopping::fixture().await;
        f.repository.write("a.txt", "changed\n");
        runner.unreadable.store(true, Ordering::SeqCst);
        runner.stop(Stop::After, GitError::Timeout);
        let save = json!({ "kind": "save", "message": "", "includeUntracked": false, "paths": paths });
        let stopped = f.stash_action(save).await;
        assert!(
            stopped
                .message
                .starts_with("The stash list could not be read, so it is not known whether the changes were saved."),
            "{}",
            stopped.message
        );
    }
}

#[tokio::test]
async fn an_application_that_was_stopped_says_whether_it_changed_anything() {
    for kind in ["apply", "pop"] {
        for (error, reason, what) in [
            (
                GitError::Cancelled,
                FailureReason::Cancelled,
                "Applying the stash was cancelled.",
            ),
            (
                GitError::Timeout,
                FailureReason::Timeout,
                "Git took too long to apply the stash.",
            ),
        ] {
            let (f, runner) = Stopping::fixture().await;
            f.repository.write("a.txt", "changed\n");
            succeeded(&f.save_all("saved").await);
            let request = json!({ "kind": kind, "stashId": f.stashes().await[0].commit_id });
            let record = f.repository.git_dir().join(STASH_APPLICATION_FILE);

            runner.stop(Stop::Before, error.clone());
            let stopped = f.stash_action(request.clone()).await;
            assert_eq!(stopped.failure_reason, Some(reason));
            assert_eq!(
                stopped.message,
                format!("{what} Nothing was changed, and the stash was retained.")
            );
            assert!(!record.exists());

            runner.stop(Stop::After, error);
            let stopped = f.stash_action(request).await;
            assert_eq!(stopped.failure_reason, Some(reason));
            assert_eq!(
                stopped.message,
                format!(
                    "{what} Part of it may have been applied, and the stash was retained. Choose Abort stash in \
                     Recovery to take that part back."
                )
            );
            assert!(record.exists());
            assert_eq!(f.stashes().await.len(), 1);
        }
    }
}

/// As many as the list of changes shows can be selected, here with files that stay.
#[tokio::test]
async fn stashes_more_than_a_thousand_selected_files() {
    let f = Fixture::over(TempRepo::init().await, TestBackend::new()).await;
    let names: Vec<String> = (0..1_600).map(|index| format!("folder/file {index:04}")).collect();
    for name in &names {
        f.repository.write(name, "base\n");
    }
    f.repository.git(&["add", "--all"]).await;
    f.repository.git(&["commit", "--quiet", "--message", "Base"]).await;
    for name in &names {
        f.repository.write(name, "changed\n");
    }
    let request = json!({ "kind": "save", "message": "many", "includeUntracked": false, "paths": names[..1_500] });
    succeeded(&f.stash_action(request).await);
    let left = f.repository.git(&["diff", "--name-only"]).await;
    assert_eq!(left.lines().count(), 100);
    let saved = f
        .repository
        .git(&["diff", "--name-only", "stash@{0}^", "stash@{0}"])
        .await;
    assert_eq!(saved.lines().count(), 1_500);
}
