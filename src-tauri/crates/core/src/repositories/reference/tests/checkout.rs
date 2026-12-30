//! Checkouts, and what they leave behind when local changes are present.

use super::*;
use crate::dto::HeadState;
use crate::error::{GitCommandError, GitError};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::repositories::network::fixtures::Fixture;
use RepositoryReferenceFailureReason as Reason;

fn checkout(name: &str) -> Value {
    json!({ "kind": "checkout-branch", "fullName": format!("refs/heads/{name}") })
}

#[tokio::test]
async fn checks_out_a_branch_and_reports_the_new_head() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    let result = apply(&repository, checkout("feature")).await;
    assert_eq!(assert_applied(&result).name.as_deref(), Some("feature"));
    assert_eq!(result.message(), "Checked out 'feature'.");
    assert_eq!(current_branch(&repository).await.as_deref(), Some("feature"));
    assert_eq!(repository.read("feature.txt"), "feature\n");
}

#[tokio::test]
async fn keeps_local_changes_when_git_refuses_to_overwrite_them() {
    let repository = TempRepo::with_commit().await;
    add_conflicting_branch(&repository).await;
    repository.write("file.txt", "older work\n");
    repository
        .git(&["stash", "push", "--quiet", "-m", "saved before"])
        .await;
    repository.write("staged.txt", "staged\n");
    repository.git(&["add", "staged.txt"]).await;
    repository.write("file.txt", "local edit\n");
    repository.write("untracked.txt", "untracked\n");
    let before = state(&repository).await;

    let other = repository.git(&["rev-parse", "refs/heads/other"]).await;
    for value in [
        checkout("other"),
        json!({ "kind": "checkout-commit", "commitId": other }),
        json!({
            "kind": "create-branch", "name": "from-other", "checkout": true, "tracking": "auto",
            "startPoint": { "kind": "reference", "fullName": "refs/heads/other" }
        }),
    ] {
        let result = apply(&repository, value).await;
        let (message, paths) = assert_blocked(&result, Reason::LocalChanges, false);
        assert_eq!(
            message,
            "Local changes would be overwritten. Commit, stage, or stash them first."
        );
        assert_eq!(paths, ["file.txt"]);
        // HEAD, the index, the stash list and every reference are as they were; no branch was left.
        assert_eq!(state(&repository).await, before);
        assert_eq!(repository.read("file.txt"), "local edit\n");
        assert_eq!(repository.read("untracked.txt"), "untracked\n");
    }
}

#[tokio::test]
async fn refuses_to_overwrite_an_untracked_file() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    repository.write("feature.txt", "mine\n");
    let before = state(&repository).await;
    let result = apply(&repository, checkout("feature")).await;
    let (_, paths) = assert_blocked(&result, Reason::LocalChanges, false);
    assert_eq!(paths, ["feature.txt"]);
    assert_eq!(state(&repository).await, before);
    assert_eq!(repository.read("feature.txt"), "mine\n");
}

/// Git replaces an ignored file without a word, unless it is told not to. A branch without commits
/// is no exception.
#[tokio::test]
async fn refuses_to_overwrite_an_ignored_file() {
    for has_commits in [true, false] {
        let repository = TempRepo::with_commit().await;
        add_branch_commit(&repository, "feature", "feature\n").await;
        let feature = repository.git(&["rev-parse", "feature"]).await;
        if !has_commits {
            repository.git(&["switch", "--quiet", "--orphan", "empty"]).await;
        }
        repository.ignore("feature.txt");
        repository.write("feature.txt", "mine\n");
        let before = state(&repository).await;
        for action in [
            checkout("feature"),
            json!({ "kind": "checkout-commit", "commitId": feature }),
            json!({
                "kind": "create-branch",
                "name": "topic",
                "startPoint": { "kind": "reference", "fullName": "refs/heads/feature" },
                "checkout": true,
                "tracking": "auto",
            }),
        ] {
            let result = apply(&repository, action).await;
            let (message, _) = assert_blocked(&result, Reason::LocalChanges, false);
            assert_eq!(
                message,
                "Git ignores 'feature.txt' here, and the checkout would overwrite it, so it was not started. Move or \
                 rename it first, then try again."
            );
            assert_eq!(state(&repository).await, before);
            assert_eq!(repository.read("feature.txt"), "mine\n");
        }
    }
}

#[tokio::test]
async fn carries_changes_that_do_not_collide_to_the_new_branch() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    repository.write("file.txt", "staged\n");
    repository.git(&["add", "file.txt"]).await;
    repository.write("file.txt", "staged\nunstaged\n");
    repository.write("untracked.txt", "untracked\n");
    let before = state(&repository).await;

    // The policy is handled around the action; on its own the action keeps local changes.
    let mut value = checkout("feature");
    value["localChanges"] = json!("keep");
    assert_applied(&apply(&repository, value).await);
    let after = state(&repository).await;
    assert_eq!(after.symbolic_head.as_deref(), Some("refs/heads/feature"));
    assert_eq!(after.status, before.status);
    assert_eq!(after.unstaged, before.unstaged);
    assert_eq!((after.stashes, after.references), (before.stashes, before.references));
    assert_eq!(repository.git(&["show", ":file.txt"]).await, "staged");
    assert_eq!(repository.read("file.txt"), "staged\nunstaged\n");
    assert_eq!(repository.read("untracked.txt"), "untracked\n");
}

#[tokio::test]
async fn a_refused_checkout_leaves_an_automatic_stash_in_place() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    repository.write("file.txt", "saved work\n");
    repository
        .git(&[
            "stash",
            "push",
            "--quiet",
            "--include-untracked",
            "-m",
            "Git Workbench recovery",
        ])
        .await;
    // A colliding file appears between saving the changes and the checkout.
    let input = request(&*repository.runner, &repository.path, checkout("feature")).await;
    repository.write("feature.txt", "late\n");
    let before = state(&repository).await;
    assert!(before.stashes.is_some());
    let result = apply_input(&*repository.runner, &input).await;
    assert_blocked(&result, Reason::LocalChanges, false);
    assert_eq!(state(&repository).await, before);
    assert_eq!(repository.git(&["show", "stash@{0}:file.txt"]).await, "saved work");
}

#[cfg(unix)]
fn install_failing_post_checkout_hook(repository: &TempRepo) {
    use std::os::unix::fs::PermissionsExt;

    let hook = repository.write(
        ".git/hooks/post-checkout",
        "#!/bin/sh\necho 'hook says no' >&2\nexit 1\n",
    );
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Git runs `post-checkout` once HEAD, the index and the files have moved, and returns the hook's
/// status as its own. The checkout happened, so the result says so.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_post_checkout_hook_does_not_hide_that_the_checkout_completed() {
    let fixture = Fixture::published().await;
    let repository = &fixture.local;
    let first = repository.head().await;
    add_branch_commit(repository, "feature", "feature\n").await;
    let feature = repository.git(&["rev-parse", "refs/heads/feature"]).await;
    repository
        .git(&["update-ref", "refs/remotes/origin/feature", &feature])
        .await;
    repository.write("untracked.txt", "kept\n");
    install_failing_post_checkout_hook(repository);
    let start = json!({ "kind": "reference", "fullName": "refs/heads/feature" });
    for (value, branch, message) in [
        (
            checkout("feature"),
            Some("feature"),
            "Checked out 'feature'.".to_owned(),
        ),
        (
            json!({ "kind": "create-branch", "name": "created", "checkout": true, "tracking": "auto", "startPoint": start }),
            Some("created"),
            "Created and checked out 'created'.".to_owned(),
        ),
        (
            json!({ "kind": "checkout-remote-branch", "fullName": "refs/remotes/origin/feature", "name": "tracked" }),
            Some("tracked"),
            "Checked out 'tracked' tracking 'origin/feature'.".to_owned(),
        ),
        (
            json!({ "kind": "checkout-commit", "commitId": feature }),
            None,
            format!("Checked out {} with a detached HEAD.", &feature[..7]),
        ),
    ] {
        let result = apply(repository, value).await;
        let head = assert_applied(&result);
        assert_eq!(
            (head.name.as_deref(), head.commit.as_deref()),
            (branch, Some(feature.as_str()))
        );
        assert_eq!(
            result.message(),
            format!("{message} The checkout completed, but a hook reported a failure.")
        );
        assert!(result.output().contains("hook says no"), "{}", result.output());
        assert_eq!(current_branch(repository).await.as_deref(), branch);
        assert_eq!(repository.head().await, feature);
        assert_eq!(repository.read("feature.txt"), "feature\n");
        assert_eq!(repository.git(&["status", "--porcelain"]).await, "?? untracked.txt");
        // Back to `main` for the next kind; the hook fails for this checkout as well.
        assert!(repository.try_git(&["checkout", "--quiet", "main"]).await.is_err());
        assert_eq!(repository.head().await, first);
    }
}

/// A failure before HEAD moves stays a refusal, with a failing hook installed as well, and also when
/// HEAD was already where the action wanted it.
#[cfg(unix)]
#[tokio::test]
async fn a_checkout_that_did_not_move_head_stays_blocked() {
    let repository = TempRepo::with_commit().await;
    add_conflicting_branch(&repository).await;
    install_failing_post_checkout_hook(&repository);
    repository.write("file.txt", "local edit\n");
    let before = state(&repository).await;
    let result = apply(&repository, checkout("other")).await;
    assert_blocked(&result, Reason::LocalChanges, false);
    assert_eq!(state(&repository).await, before);

    let commit = repository.head().await;
    assert!(repository.try_git(&["checkout", "--quiet", "--detach"]).await.is_err());
    let before = state(&repository).await;
    assert_eq!(before.symbolic_head, None);
    let lock = repository.write(".git/index.lock", "");
    let same = json!({ "kind": "checkout-commit", "commitId": commit });
    let result = apply(&repository, same).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(message, "Git could not check out that commit.");
    std::fs::remove_file(lock).unwrap();
    assert_eq!(state(&repository).await, before);
}

#[tokio::test]
async fn checks_out_a_commit_with_a_detached_head() {
    let repository = TempRepo::with_commit().await;
    let first = repository.head().await;
    repository.commit_file("file.txt", "two\n", "second").await;
    let result = apply(&repository, json!({ "kind": "checkout-commit", "commitId": first })).await;
    let head = assert_applied(&result);
    assert_eq!(
        (head.state, head.commit.as_deref()),
        (HeadState::Detached, Some(first.as_str()))
    );
    assert_eq!(
        result.message(),
        format!("Checked out {} with a detached HEAD.", &first[..7])
    );
    assert_eq!(current_branch(&repository).await, None);
    assert_eq!(repository.read("file.txt"), "one\n");
}

#[tokio::test]
async fn an_unknown_commit_is_not_found() {
    let repository = TempRepo::with_commit().await;
    let before = state(&repository).await;
    let missing = json!({ "kind": "checkout-commit", "commitId": "1".repeat(40) });
    let result = apply(&repository, missing).await;
    assert!(!result.is_applied());
    assert_eq!(state(&repository).await, before);
}

#[tokio::test]
async fn checks_out_a_remote_branch_as_a_new_local_tracking_branch() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["push", "--quiet", "origin", "main:published"]).await;
    local.git(&["fetch", "--quiet", "origin"]).await;
    let track = |remote: &str, name: &str| json!({ "kind": "checkout-remote-branch", "fullName": format!("refs/remotes/{remote}"), "name": name });

    let existing = apply(local, track("origin/published", "main")).await;
    let (message, _) = assert_blocked(&existing, Reason::Exists, false);
    assert_eq!(
        message,
        "A local branch named 'main' already exists. Check it out instead."
    );
    let absent = apply(local, track("origin/absent", "absent")).await;
    assert_blocked(&absent, Reason::NotFound, false);

    let result = apply(local, track("origin/published", "published")).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Checked out 'published' tracking 'origin/published'.");
    assert_eq!(current_branch(local).await.as_deref(), Some("published"));
    assert_eq!(
        local.git(&["rev-parse", "--abbrev-ref", "published@{upstream}"]).await,
        "origin/published"
    );
}

#[tokio::test]
async fn refuses_a_checkout_while_a_merge_is_in_progress() {
    let repository = TempRepo::with_commit().await;
    add_conflicting_branch(&repository).await;
    repository.git(&["checkout", "--quiet", "-b", "right"]).await;
    repository.commit_file("file.txt", "right\n", "right").await;
    assert!(repository.try_git(&["merge", "other"]).await.is_err());
    let before = state(&repository).await;

    let commit = repository.head().await;
    for value in [
        checkout("main"),
        json!({ "kind": "checkout-commit", "commitId": commit }),
        json!({
            "kind": "create-branch", "name": "new", "checkout": true, "tracking": "auto",
            "startPoint": { "kind": "commit", "commitId": commit }
        }),
    ] {
        let result = apply(&repository, value).await;
        let (message, _) = assert_blocked(&result, Reason::PendingOperation, false);
        assert_eq!(message, "Finish or abort the merge in progress before checking out.");
    }
    assert_eq!(state(&repository).await, before);

    // Unmerged files without a recorded operation block a checkout as well.
    std::fs::remove_file(repository.git_dir().join("MERGE_HEAD")).unwrap();
    let result = apply(&repository, checkout("main")).await;
    let (message, _) = assert_blocked(&result, Reason::LocalChanges, false);
    assert_eq!(message, "Resolve the unmerged files before checking out.");
    assert_eq!(current_branch(&repository).await.as_deref(), Some("right"));
}

#[tokio::test]
async fn refuses_to_check_out_or_delete_a_branch_another_worktree_has_checked_out() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", text(&linked), "feature"])
        .await;
    let result = apply(&repository, checkout("feature")).await;
    let (message, _) = assert_blocked(&result, Reason::CheckedOut, false);
    assert!(message.contains(text(&linked)));
    assert_eq!(current_branch(&repository).await.as_deref(), Some("main"));
    let delete = json!({ "kind": "delete-branch", "fullName": "refs/heads/feature", "force": true });
    assert_blocked(&apply(&repository, delete).await, Reason::CheckedOut, false);
    // Changing its upstream does not touch the other worktree.
    let upstream = json!({ "kind": "set-upstream", "fullName": "refs/heads/feature", "upstream": "main" });
    assert_applied(&apply(&repository, upstream).await);
}

#[tokio::test]
async fn reports_that_a_branch_is_already_checked_out_instead_of_running_git() {
    let repository = TempRepo::with_commit().await;
    let runner = RecordingRunner::new(&repository);
    let input = request(&runner, &repository.path, checkout("main")).await;
    let result = apply_input(&runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(message, "'main' is already checked out.");
    assert_eq!(runner.mutations(), []);
}

#[tokio::test]
async fn a_stopped_checkout_says_what_is_checked_out() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "topic"]).await;
    let runner = RecordingRunner::intercepting(&repository, |args| {
        (args[0] == "checkout").then(|| Err(GitError::Timeout.into()))
    });
    let input = request(&runner, &repository.path, checkout("topic")).await;
    let result = apply_input(&runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(
        message,
        "The checkout took too long and was stopped, and 'main' is still checked out. Files Git had already replaced \
         show in Local Changes."
    );

    let mut input = request(&*repository.runner, &repository.path, checkout("topic")).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    input.cancel = Some(cancel);
    let before = state(&repository).await;
    let result = apply_input(&*repository.runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert!(
        message.starts_with("The checkout was cancelled, and 'main' is still"),
        "{message}"
    );
    assert_eq!(state(&repository).await, before);

    // Stopped in its hook, after the branch was checked out.
    let runner = InterferingRunner::transforming(repository.runner.clone(), |args, result| {
        if args[0] == "checkout" {
            return Err(GitError::Cancelled.into());
        }
        result
    });
    let input = request(&*repository.runner, &repository.path, checkout("topic")).await;
    let result = apply_input(&runner, &input).await;
    let head = assert_applied(&result);
    assert_eq!(head.name.as_deref(), Some("topic"));
    assert_eq!(
        result.message(),
        "Checked out 'topic'. Git was stopped after the checkout, before it had run its hook to the end."
    );
}

#[tokio::test]
async fn blocked_output_is_redacted_and_names_at_most_two_hundred_paths() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "topic"]).await;
    let runner = RecordingRunner::intercepting(&repository, |args| {
        (args[0] == "checkout").then(|| {
            Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(1),
                signal: None,
                stdout: b"https://user:secret@example.test\n".to_vec(),
                stderr: format!("would be overwritten by checkout:\n{}", "\tfile\n".repeat(250)),
            }))
            .into())
        })
    });
    let input = request(&runner, &repository.path, checkout("topic")).await;
    let result = apply_input(&runner, &input).await;
    let (_, paths) = assert_blocked(&result, Reason::LocalChanges, false);
    assert_eq!(paths.len(), 200);
    assert!(result.output().contains("<redacted>") && !result.output().contains("secret"));
}
