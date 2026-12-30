//! Creating, renaming, deleting and retargeting local branches.

use super::*;
use crate::repositories::network::fixtures::Fixture;
use RepositoryReferenceFailureReason as Reason;

fn at(commit: &str) -> Value {
    json!({ "kind": "commit", "commitId": commit })
}

fn from(full_name: &str) -> Value {
    json!({ "kind": "reference", "fullName": full_name })
}

fn create(name: &str, start: Value, checkout: bool, tracking: &str) -> Value {
    json!({ "kind": "create-branch", "name": name, "startPoint": start, "checkout": checkout, "tracking": tracking })
}

#[tokio::test]
async fn creates_a_branch_at_a_commit_without_moving_head() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    let result = apply(&repository, create("topic", at(&commit), false, "auto")).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Created branch 'topic'.");
    assert_eq!(repository.git(&["rev-parse", "refs/heads/topic"]).await, commit);
    assert_eq!(current_branch(&repository).await.as_deref(), Some("main"));
}

#[tokio::test]
async fn creates_and_checks_out_a_branch_that_tracks_a_remote_branch() {
    let fixture = Fixture::published().await;
    let result = apply(
        &fixture.local,
        create("from-remote", from("refs/remotes/origin/main"), true, "track"),
    )
    .await;
    assert_eq!(assert_applied(&result).name.as_deref(), Some("from-remote"));
    assert_eq!(result.message(), "Created and checked out 'from-remote'.");
    assert_eq!(current_branch(&fixture.local).await.as_deref(), Some("from-remote"));
    assert_eq!(
        fixture
            .local
            .git(&["rev-parse", "--abbrev-ref", "from-remote@{upstream}"])
            .await,
        "origin/main"
    );
}

#[tokio::test]
async fn honors_an_explicit_request_not_to_track_the_starting_branch() {
    let fixture = Fixture::published().await;
    let result = apply(
        &fixture.local,
        create("untracked-branch", from("refs/remotes/origin/main"), false, "no-track"),
    )
    .await;
    assert_applied(&result);
    let upstream = ["rev-parse", "--abbrev-ref", "untracked-branch@{upstream}"];
    assert_eq!(output(&fixture.local, &upstream).await, None);
}

#[tokio::test]
async fn refuses_a_name_that_already_exists_and_one_git_does_not_accept() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    let duplicate = apply(&repository, create("main", at(&commit), false, "auto")).await;
    let (message, _) = assert_blocked(&duplicate, Reason::Exists, false);
    assert_eq!(message, "A branch named 'main' already exists.");

    let invalid = apply(&repository, create("bad name", at(&commit), false, "auto")).await;
    let (message, _) = assert_blocked(&invalid, Reason::InvalidName, false);
    assert_eq!(message, "Git does not accept 'bad name' as a branch name.");
    assert_eq!(
        repository
            .git(&["for-each-ref", "--format=%(refname)", "refs/heads"])
            .await,
        "refs/heads/main"
    );
}

#[tokio::test]
async fn a_name_inside_an_existing_branch_is_gits_own_refusal() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    let before = state(&repository).await;
    let result = apply(&repository, create("main/topic", at(&commit), false, "auto")).await;
    let (message, _) = assert_blocked(&result, Reason::Exists, false);
    assert_eq!(message, "Git refused the name because a reference already exists.");
    assert!(result.output().contains("refs/heads/main"), "{}", result.output());
    assert_eq!(state(&repository).await, before);
}

#[tokio::test]
async fn renames_a_branch_and_keeps_its_commit() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    let target = repository.git(&["rev-parse", "refs/heads/feature"]).await;
    let rename = |name: &str| json!({ "kind": "rename-branch", "fullName": "refs/heads/feature", "name": name });

    assert_blocked(&apply(&repository, rename("main")).await, Reason::Exists, false);
    let result = apply(&repository, rename("renamed")).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Renamed 'feature' to 'renamed'.");
    assert_eq!(repository.git(&["rev-parse", "refs/heads/renamed"]).await, target);
    let old = ["rev-parse", "--verify", "--quiet", "refs/heads/feature"];
    assert_eq!(output(&repository, &old).await, None);
}

#[tokio::test]
async fn deletes_a_merged_branch_and_only_deletes_an_unmerged_one_when_forced() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "merged"]).await;
    add_branch_commit(&repository, "unmerged", "work\n").await;
    let delete = |name: &str, force: bool| json!({ "kind": "delete-branch", "fullName": format!("refs/heads/{name}"), "force": force });
    let unmerged = ["rev-parse", "--verify", "--quiet", "refs/heads/unmerged"];

    assert_applied(&apply(&repository, delete("merged", false)).await);
    let merged = ["rev-parse", "--verify", "--quiet", "refs/heads/merged"];
    assert_eq!(output(&repository, &merged).await, None);

    let refused = apply(&repository, delete("unmerged", false)).await;
    let (message, _) = assert_blocked(&refused, Reason::NotMerged, true);
    assert_eq!(message, "'unmerged' is not fully merged into the current branch.");
    assert!(output(&repository, &unmerged).await.is_some());

    assert_applied(&apply(&repository, delete("unmerged", true)).await);
    assert_eq!(output(&repository, &unmerged).await, None);
}

/// The commit was reviewed. What another program adds until the deletion was not.
#[tokio::test]
async fn a_forced_deletion_keeps_a_branch_that_gets_a_commit_at_the_last_moment() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "first"]).await;
    add_branch_commit(&repository, "topic", "work\n").await;
    repository.git(&["config", "branch.topic.description", "kept"]).await;
    let late = repository
        .git(&["commit-tree", "-p", "topic", "-m", "late", "topic^{tree}"])
        .await;
    let before = repository.git(&["rev-parse", "first"]).await;
    for delete in [
        json!({ "kind": "delete-branch", "fullName": "refs/heads/topic", "force": true }),
        json!({ "kind": "delete-references", "fullNames": ["refs/heads/first", "refs/heads/topic"], "force": true }),
    ] {
        repository.git(&["branch", "--force", "topic", "topic~0"]).await;
        let (path, content) = (repository.git_dir().join("refs/heads/topic"), format!("{late}\n"));
        let reviewed = std::fs::read_to_string(&path).unwrap();
        let moved = path.clone();
        let runner = RecordingRunner::intercepting(&repository, move |args| {
            if args[0] == "update-ref" {
                std::fs::write(&moved, &content).unwrap();
            }
            None
        });
        let input = request(&runner, &repository.path, delete).await;
        let result = apply_input(&runner, &input).await;
        let (message, _) = assert_blocked(&result, Reason::Other, false);
        assert_eq!(
            message,
            "Local references changed at that moment, so nothing was deleted. Review them again."
        );
        assert_eq!(repository.git(&["rev-parse", "topic"]).await, late);
        assert_eq!(repository.git(&["rev-parse", "first"]).await, before);
        assert_eq!(repository.git(&["config", "branch.topic.description"]).await, "kept");
        std::fs::write(&path, reviewed).unwrap();
    }
}

#[tokio::test]
async fn a_forced_deletion_does_what_git_branch_does() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "topic", "work\n").await;
    let commit = repository.git(&["rev-parse", "topic"]).await;
    repository.git(&["config", "branch.topic.description", "gone"]).await;
    let delete = json!({ "kind": "delete-branch", "fullName": "refs/heads/topic", "force": true });
    let started = repository.git_dir().join("BISECT_START");
    std::fs::write(&started, "topic\n").unwrap();
    let refused = apply(&repository, delete.clone()).await;
    let (message, _) = assert_blocked(&refused, Reason::CheckedOut, false);
    assert_eq!(
        message,
        "'topic' belongs to a rebase or bisect that is not finished in this repository. Finish or abort it first."
    );
    std::fs::remove_file(started).unwrap();

    let result = apply(&repository, delete).await;
    assert_applied(&result);
    let RepositoryReferenceActionResult::Applied { output: shown, .. } = &result else {
        unreachable!();
    };
    assert_eq!(*shown, format!("Deleted branch topic (was {commit})."));
    assert_eq!(
        output(&repository, &["config", "--get-regexp", "^branch\\.topic"]).await,
        None
    );
    assert!(!repository.git_dir().join("logs/refs/heads/topic").exists());
}

#[tokio::test]
async fn refuses_to_delete_the_current_branch() {
    let repository = TempRepo::with_commit().await;
    let result = apply(
        &repository,
        json!({ "kind": "delete-branch", "fullName": "refs/heads/main", "force": true }),
    )
    .await;
    assert_blocked(&result, Reason::CurrentBranch, false);
    assert!(output(&repository, &["rev-parse", "--verify", "refs/heads/main"])
        .await
        .is_some());
}

#[tokio::test]
async fn sets_and_unsets_the_upstream_of_a_branch() {
    let fixture = Fixture::new().await;
    fixture.local.git(&["push", "--quiet", "origin", "main"]).await;
    let set = |upstream: Value| json!({ "kind": "set-upstream", "fullName": "refs/heads/main", "upstream": upstream });
    let upstream = ["rev-parse", "--abbrev-ref", "main@{upstream}"];

    let result = apply(&fixture.local, set(json!("origin/main"))).await;
    assert_applied(&result);
    assert_eq!(result.message(), "'main' now tracks 'origin/main'.");
    assert_eq!(output(&fixture.local, &upstream).await.as_deref(), Some("origin/main"));

    let result = apply(&fixture.local, set(Value::Null)).await;
    assert_applied(&result);
    assert_eq!(result.message(), "'main' no longer tracks a branch.");
    assert_eq!(output(&fixture.local, &upstream).await, None);
}

#[tokio::test]
async fn rejects_an_upstream_that_this_read_never_reported() {
    let repository = TempRepo::with_commit().await;
    let result = apply(
        &repository,
        json!({ "kind": "set-upstream", "fullName": "refs/heads/main", "upstream": "origin/invented" }),
    )
    .await;
    assert_blocked(&result, Reason::NotFound, false);
}

#[tokio::test]
async fn retains_the_selected_branch_namespace_when_a_tag_has_the_same_name() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["tag", "topic"]).await;
    let target = repository.commit_file("file.txt", "new\n", "new").await;
    repository.git(&["branch", "topic"]).await;
    let topic = "refs/heads/topic";

    let tag = apply(
        &repository,
        json!({ "kind": "create-tag", "name": "release", "message": "", "startPoint": from(topic) }),
    )
    .await;
    assert_applied(&tag);
    assert_applied(&apply(&repository, create("copied", from(topic), false, "auto")).await);
    assert_eq!(
        repository.git(&["rev-parse", "refs/tags/release^{commit}"]).await,
        target
    );
    assert_eq!(repository.git(&["rev-parse", "refs/heads/copied"]).await, target);
    let checkout = apply(&repository, json!({ "kind": "checkout-branch", "fullName": topic })).await;
    assert_eq!(assert_applied(&checkout).name.as_deref(), Some("topic"));
    assert_eq!(current_branch(&repository).await.as_deref(), Some("topic"));
}

#[tokio::test]
async fn distinguishes_a_remote_tracking_ref_from_a_local_branch_with_the_same_display_name() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    let remote_target = local.git(&["rev-parse", "refs/remotes/origin/main"]).await;
    local.commit_file("file.txt", "local only\n", "local only").await;
    local.git(&["branch", "origin/main"]).await;
    assert!(context(local).await.remote_branches.contains(&"origin/main".to_owned()));
    let tag = apply(
        local,
        json!({ "kind": "create-tag", "name": "remote-tag", "message": "", "startPoint": from("refs/remotes/origin/main") }),
    )
    .await;
    assert_applied(&tag);
    assert_eq!(
        local.git(&["rev-parse", "refs/tags/remote-tag^{commit}"]).await,
        remote_target
    );
    let set = |upstream: &str| json!({ "kind": "set-upstream", "fullName": "refs/heads/main", "upstream": upstream });
    let ambiguous = apply(local, set("origin/main")).await;
    let (message, _) = assert_blocked(&ambiguous, Reason::NotFound, false);
    assert_eq!(
        message,
        "Choose an unambiguous upstream reference from the refreshed list."
    );
    assert_applied(&apply(local, set("refs/heads/origin/main")).await);
    assert_eq!(local.git(&["config", "branch.main.remote"]).await, ".");
    assert_applied(&apply(local, set("refs/remotes/origin/main")).await);
    assert_eq!(local.git(&["config", "branch.main.remote"]).await, "origin");
}

#[tokio::test]
async fn validates_every_selected_branch_before_batch_deletion_and_protects_current_and_worktree_branches() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "one"]).await;
    repository.git(&["branch", "two"]).await;
    let delete =
        |names: &[&str], force: bool| json!({ "kind": "delete-references", "fullNames": names, "force": force });

    let result = apply(&repository, delete(&["refs/heads/one", "refs/heads/main"], true)).await;
    assert_blocked(&result, Reason::CurrentBranch, false);
    assert_eq!(repository.git(&["rev-parse", "one"]).await, repository.head().await);
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", text(&linked), "two"])
        .await;
    let result = apply(&repository, delete(&["refs/heads/one", "refs/heads/two"], true)).await;
    assert_blocked(&result, Reason::CheckedOut, false);

    let before = state(&repository).await;
    for names in [
        &["refs/heads/one", "refs/heads/one"][..],
        &["refs/heads/one", "refs/tags/v1"],
        &["refs/heads/one", "refs/heads/absent"],
        &["refs/tags/absent"],
        &["refs/remotes/origin/main"],
    ] {
        assert_blocked(&apply(&repository, delete(names, true)).await, Reason::NotFound, false);
    }
    assert_eq!(state(&repository).await, before, "a refused batch deletes nothing");

    repository.git(&["branch", "three"]).await;
    let result = apply(&repository, delete(&["refs/heads/one", "refs/heads/three"], false)).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Deleted 2 branches locally.");
    assert_eq!(
        repository.git(&["branch", "--format=%(refname)"]).await,
        "refs/heads/main\nrefs/heads/two"
    );

    repository.git(&["tag", "v1"]).await;
    repository.git(&["tag", "v2"]).await;
    let result = apply(&repository, delete(&["refs/tags/v1", "refs/tags/v2"], false)).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Deleted 2 tags locally.");
    assert_eq!(output(&repository, &["tag", "--list"]).await, None);
}

#[tokio::test]
async fn an_unmerged_branch_in_a_batch_needs_force_and_deletes_nothing() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "merged"]).await;
    add_branch_commit(&repository, "unmerged", "work\n").await;
    let names = ["refs/heads/merged", "refs/heads/unmerged"];
    let before = state(&repository).await;
    let delete = |force: bool| json!({ "kind": "delete-references", "fullNames": names, "force": force });
    assert_blocked(&apply(&repository, delete(false)).await, Reason::NotMerged, true);
    assert_eq!(state(&repository).await, before);
    assert_applied(&apply(&repository, delete(true)).await);
    assert_eq!(repository.git(&["branch", "--format=%(refname:short)"]).await, "main");
}

/// Git compares a branch with its upstream when it has one, so it may refuse a branch that is merged
/// here. It has deleted the ones before it by then.
#[tokio::test]
async fn a_batch_that_git_finishes_only_in_part_says_which_branches_are_left() {
    let fixture = Fixture::published().await;
    let repository = &fixture.local;
    repository.git(&["branch", "behind", "main"]).await;
    repository.commit_file("next.txt", "next\n", "next").await;
    for name in ["first", "ahead", "last"] {
        repository.git(&["branch", "--no-track", name]).await;
    }
    repository.git(&["branch", "--set-upstream-to=behind", "ahead"]).await;
    let names = ["refs/heads/first", "refs/heads/ahead", "refs/heads/last"];
    let delete = json!({ "kind": "delete-references", "fullNames": names, "force": false });

    let result = apply(repository, delete).await;
    let (message, _) = assert_blocked(&result, Reason::NotMerged, false);
    assert_eq!(
        message,
        "Deleted 2 of 3 branches. Not deleted: 'ahead'. Git keeps a branch with commits that are not merged. To \
         delete it anyway, delete it on its own."
    );
    assert_eq!(
        repository.git(&["branch", "--format=%(refname:short)"]).await,
        "ahead\nbehind\nmain"
    );
}

#[tokio::test]
async fn rejects_a_snapshot_taken_before_the_references_changed() {
    let repository = TempRepo::with_commit().await;
    let delete = json!({ "kind": "delete-branch", "fullName": "refs/heads/created-elsewhere", "force": false });
    let stale = request(&*repository.runner, &repository.path, delete).await;
    repository.git(&["branch", "created-elsewhere"]).await;

    let error = apply_reference_action(&*repository.runner, &stale).await.unwrap_err();
    assert!(error.downcast_ref::<StaleReferenceSnapshotError>().is_some());
    assert_eq!(
        error.to_string(),
        "The repository references changed after they were read. Refresh and try again."
    );
    assert!(output(&repository, &["rev-parse", "refs/heads/created-elsewhere"])
        .await
        .is_some());
}

#[tokio::test]
async fn a_created_branch_makes_the_reviewed_snapshot_stale() {
    let repository = TempRepo::with_commit().await;
    let current = context(&repository).await;
    assert_eq!(current.branches.len(), 1);
    let created = apply(
        &repository,
        create("topic", from(&current.branches[0].full_name), true, "auto"),
    )
    .await;
    assert_applied(&created);
    assert_eq!(current_branch(&repository).await.as_deref(), Some("topic"));
    let mut again = request(
        &*repository.runner,
        &repository.path,
        json!({ "kind": "delete-branch", "fullName": "refs/heads/topic", "force": true }),
    )
    .await;
    again.snapshot = current.snapshot;
    let error = apply_reference_action(&*repository.runner, &again).await.unwrap_err();
    assert!(error.downcast_ref::<StaleReferenceSnapshotError>().is_some());
}

#[tokio::test]
async fn accepts_only_a_reference_the_same_read_reported_as_a_starting_point() {
    let repository = TempRepo::with_commit().await;
    let before = state(&repository).await;
    for syntax in [
        "HEAD@{1}",
        "HEAD",
        "main",
        ":/first",
        "refs/heads/main~0",
        "refs/remotes/origin/main",
        "--orphan",
    ] {
        let result = apply(&repository, create("from-syntax", from(syntax), false, "auto")).await;
        assert_blocked(&result, Reason::NotFound, false);
    }
    assert_eq!(state(&repository).await, before);
}
