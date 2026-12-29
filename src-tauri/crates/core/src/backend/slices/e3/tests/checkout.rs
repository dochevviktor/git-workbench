//! A checkout with the user's choice for local changes around it, and the update of the
//! submodules after it. The cases of `review-regressions.test.ts` ("branch workflow recovery")
//! and of `p12-productivity.test.ts`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use async_trait::async_trait;

use super::*;
use crate::backend::{Backend, ProductivityPreferences};
use crate::error::{Error, GitError};
use crate::git::{CommandResult, GitVersion, RunOptions};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::testing::test_runner;

/// A checkout of `topic` with the local changes as they are now.
async fn checkout_topic(f: &Fixture, policy: &str) -> RepositoryOperation {
    let preview = f.preview().await;
    f.apply(json!({
        "kind": "checkout-branch",
        "fullName": "refs/heads/topic",
        "localChanges": policy,
        "changesSnapshot": preview.snapshot,
    }))
    .await
}

/// `topic` changes `base.txt`, and `main` is checked out again.
async fn diverging_topic(f: &Fixture) -> String {
    f.git(&["checkout", "--quiet", "-b", "topic"]).await;
    f.repository.write("base.txt", "topic\n");
    f.git(&["commit", "--quiet", "-am", "topic"]).await;
    let target = f.repository.head().await;
    f.git(&["checkout", "--quiet", "main"]).await;
    target
}

#[tokio::test]
async fn stashes_and_reapplies_staged_unstaged_and_untracked_changes_on_checkout() {
    let f = Fixture::new().await;
    f.git(&["branch", "topic"]).await;
    f.repository.write("base.txt", "staged\n");
    f.git(&["add", "--all"]).await;
    f.repository.write("base.txt", "staged\nunstaged\n");
    f.repository.write("new.txt", "untracked\n");
    let ended = checkout_topic(&f, "stash").await;
    applied(&ended);
    assert_eq!(ended.title, "checkout branch 'topic'");
    assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "staged");
    assert_eq!(f.repository.read("base.txt"), "staged\nunstaged\n");
    assert_eq!(f.repository.read("new.txt"), "untracked\n");
    assert_eq!(f.git(&["stash", "list"]).await, "");
    let copies = f.recovery().await.copies;
    assert_eq!(copies.len(), 1);
    assert!(!copies[0].pending && copies[0].commit_id.is_some());
}

#[tokio::test]
async fn drops_only_the_automatic_stash_after_a_one_shot_checkout() {
    let f = Fixture::new().await;
    f.repository.write("base.txt", "older saved work\n");
    f.git(&["stash", "push", "-m", "Keep this older stash"]).await;
    let older = f.git(&["rev-parse", "refs/stash"]).await;
    f.git(&["branch", "topic"]).await;
    f.repository.write("base.txt", "current work\n");
    applied(&checkout_topic(&f, "stash").await);
    assert_eq!(f.git(&["stash", "list", "--format=%H"]).await, older);
    assert_eq!(f.repository.read("base.txt"), "current work\n");
}

#[tokio::test]
async fn retains_index_only_changes_for_recovery_when_an_index_fallback_merges_without_conflicts() {
    let f = Fixture::new().await;
    diverging_topic(&f).await;
    f.repository.write("base.txt", "index only\n");
    f.git(&["add", "base.txt"]).await;
    f.repository.write("base.txt", "base\n");
    let ended = checkout_topic(&f, "stash").await;
    let value = applied(&ended);
    assert_eq!(value["requiresRecovery"], true);
    assert!(value["message"]
        .as_str()
        .is_some_and(|message| message.contains("saved index")));
    assert_eq!(f.git(&["ls-files", "--unmerged"]).await, "");
    assert_eq!(
        f.recovery().await.pending_operation,
        Some(RepositoryCommitPendingOperation::Stash)
    );
    // The way back is the recovery slice's; the service is asked directly.
    f.recover(RepositoryRecoveryAction::AbortCheckout, None)
        .await
        .expect("the return to the original branch");
    assert_eq!(f.git(&["branch", "--show-current"]).await, "main");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "index only");
    assert_eq!(f.repository.read("base.txt"), "base\n");
    assert_ne!(f.git(&["stash", "list"]).await, "");
}

#[tokio::test]
async fn refuses_a_changed_discard_preview_and_retains_a_recoverable_copy_of_a_confirmed_discard() {
    let f = Fixture::new().await;
    f.git(&["branch", "topic"]).await;
    f.repository.write("base.txt", "discard this\n");
    let old = f.preview().await;
    f.repository.write("new.txt", "keep recoverable\n");
    let discard = |snapshot: &str| {
        json!({
            "kind": "checkout-branch",
            "fullName": "refs/heads/topic",
            "localChanges": "discard",
            "changesSnapshot": snapshot,
        })
    };
    let request = f.reference_request(discard(&old.snapshot)).await;
    let error = f.apply_directly(request.clone()).await.expect_err("a changed preview");
    let expected = error.as_expected().expect("an expected failure").clone();
    assert_eq!(expected.code, ErrorCode::StaleSnapshot);
    // As an operation the same refusal is its message.
    let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, request).await;
    assert_eq!(
        (ended.status, ended.message.as_str()),
        (OperationStatus::Failed, expected.message.as_str())
    );
    assert_eq!(f.git(&["branch", "--show-current"]).await, "main");

    let preview = f.preview().await;
    assert_eq!(preview.untracked_paths, ["new.txt"]);
    applied(&f.apply(discard(&preview.snapshot)).await);
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
    let copies = f.recovery().await.copies;
    assert_eq!(copies.len(), 1);
    assert!(!copies[0].pending);
    // Applying the copy again is the recovery slice's; the service is asked directly.
    f.recover(RepositoryRecoveryAction::Apply, Some(&copies[0].id))
        .await
        .expect("the copy applied again");
    assert_eq!(f.repository.read("new.txt"), "keep recoverable\n");
    assert_eq!(f.repository.read("base.txt"), "discard this\n");
}

async fn keeps_checkout_conflicts_resolvable_across_restart(staged: bool) {
    let f = Fixture::new().await;
    diverging_topic(&f).await;
    f.repository.write("base.txt", "local\n");
    if staged {
        f.git(&["add", "base.txt"]).await;
    }
    let ended = checkout_topic(&f, "stash").await;
    let value = applied(&ended);
    assert_eq!(value["requiresRecovery"], true);
    assert_eq!(value["head"]["name"], "topic");
    assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");

    let f = f.restarted().await;
    let recovery = f.recovery().await;
    assert!(recovery.copies[0].pending);
    assert_eq!(recovery.checkout_return_branch.as_deref(), Some("main"));
    let saved = recovery.copies[0].commit_id.clone().expect("the saved commit");
    assert_eq!(f.git(&["show", &format!("{saved}:base.txt")]).await, "local");
    assert_ne!(f.git(&["ls-files", "--unmerged"]).await, "");
    f.repository.write("base.txt", "resolved\n");
    f.git(&["add", "--", "base.txt"]).await;
    // Finishing is the recovery slice's; the service is asked directly.
    f.recover(RepositoryRecoveryAction::Finish, Some(&recovery.copies[0].id))
        .await
        .expect("the copy declared handled");
    assert_ne!(f.git(&["stash", "list"]).await, "");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "resolved");
    assert_eq!(f.recovery().await.pending_operation, None);
}

#[tokio::test]
async fn keeps_unstaged_checkout_conflicts_resolvable_across_restart() {
    keeps_checkout_conflicts_resolvable_across_restart(false).await;
}

#[tokio::test]
async fn keeps_staged_checkout_conflicts_resolvable_across_restart() {
    keeps_checkout_conflicts_resolvable_across_restart(true).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Abort {
    Return,
    Stay,
    Moved,
    Occupied,
}

async fn aborts_checkout_conflicts_safely(abort: Abort) {
    let f = Fixture::new().await;
    let target = diverging_topic(&f).await;
    f.repository.write("base.txt", "staged\n");
    f.git(&["add", "base.txt"]).await;
    f.repository.write("base.txt", "staged\nunstaged\n");
    f.repository.write("new.txt", "untracked\n");
    let ended = checkout_topic(&f, "stash").await;
    assert_eq!(applied(&ended)["requiresRecovery"], true);
    let saved = f.git(&["rev-parse", "refs/stash"]).await;
    match abort {
        Abort::Moved => {
            f.git(&["update-ref", "refs/heads/main", &target]).await;
        }
        Abort::Occupied => {
            let other = f.repository.sibling("other");
            f.git(&["worktree", "add", &other.to_string_lossy(), "main"]).await;
        }
        Abort::Return | Abort::Stay => {}
    }
    // Independent edits outside the stash's rollback scope must survive either abort route.
    f.repository.write("unrelated.txt", "keep\n");
    let before = f.git(&["ls-files", "--stage"]).await;
    // The abort is the recovery slice's; the service is asked directly.
    let action = if abort == Abort::Stay {
        RepositoryRecoveryAction::Abort
    } else {
        RepositoryRecoveryAction::AbortCheckout
    };
    let result = f.recover(action, None).await;
    assert_eq!(f.git(&["rev-parse", "refs/stash"]).await, saved);
    assert_eq!(f.repository.read("unrelated.txt"), "keep\n");
    match abort {
        Abort::Moved | Abort::Occupied => {
            assert!(result.is_err());
            assert_eq!(f.git(&["ls-files", "--stage"]).await, before);
            assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");
        }
        Abort::Return => {
            result.expect("the return to the original branch");
            assert_eq!(f.git(&["ls-files", "--unmerged"]).await, "");
            assert_eq!(f.recovery().await.pending_operation, None);
            assert_eq!(f.git(&["branch", "--show-current"]).await, "main");
            assert_eq!(f.git(&["show", ":base.txt"]).await, "staged");
            assert_eq!(f.repository.read("base.txt"), "staged\nunstaged\n");
            assert_eq!(f.repository.read("new.txt"), "untracked\n");
        }
        Abort::Stay => {
            result.expect("the saved changes taken out again");
            assert_eq!(f.git(&["ls-files", "--unmerged"]).await, "");
            assert_eq!(f.recovery().await.pending_operation, None);
            assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");
            assert_eq!(f.git(&["diff", "HEAD"]).await, "");
        }
    }
}

#[tokio::test]
async fn aborts_checkout_conflicts_safely_by_returning() {
    aborts_checkout_conflicts_safely(Abort::Return).await;
}

#[tokio::test]
async fn aborts_checkout_conflicts_safely_by_staying() {
    aborts_checkout_conflicts_safely(Abort::Stay).await;
}

#[tokio::test]
async fn aborts_checkout_conflicts_safely_when_the_original_branch_moved() {
    aborts_checkout_conflicts_safely(Abort::Moved).await;
}

#[tokio::test]
async fn aborts_checkout_conflicts_safely_when_the_original_branch_is_occupied() {
    aborts_checkout_conflicts_safely(Abort::Occupied).await;
}

/// The installed Git, which once reports a failure after the checkout that returns to the
/// original branch has run.
struct Interrupting {
    inner: Arc<dyn GitRun>,
    armed: AtomicBool,
}

#[async_trait]
impl GitRun for Interrupting {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let result = self.inner.run(args, options).await;
        let returns = args.first().is_some_and(|argument| argument == "checkout")
            && args
                .get(1)
                .is_some_and(|argument| argument == "--no-recurse-submodules");
        if returns && self.armed.swap(false, Ordering::SeqCst) {
            return Err(Error::internal(
                "Simulated interruption after returning to the original branch.",
            ));
        }
        result
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn resumes_an_interrupted_return_after_checkout_without_losing_the_saved_index() {
    let f = Fixture::new().await;
    diverging_topic(&f).await;
    f.repository.write("base.txt", "saved index\n");
    f.git(&["add", "base.txt"]).await;
    let ended = checkout_topic(&f, "stash").await;
    assert_eq!(result_of(&ended)["requiresRecovery"], true);
    // The return is the recovery slice's; the service is asked directly, once with a Git that is
    // interrupted and, after a restart, with one that is not.
    let interrupting = Interrupting {
        inner: test_runner(),
        armed: AtomicBool::new(true),
    };
    let interrupted = f
        .recover_with(&interrupting, RepositoryRecoveryAction::AbortCheckout, None)
        .await;
    assert!(interrupted.is_err());
    assert_eq!(f.git(&["branch", "--show-current"]).await, "main");
    let f = f.restarted().await;
    f.recover(RepositoryRecoveryAction::AbortCheckout, None)
        .await
        .expect("the return completed");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "saved index");
    assert_ne!(f.git(&["stash", "list"]).await, "");
}

// `p12-productivity.test.ts`: "applies checkout submodule preferences safely, preserves dirty
// children and records verbose operation commands" (the reference, submodule and verbose parts).
#[tokio::test]
async fn updates_submodules_after_a_checkout_and_preserves_a_dirty_child() {
    let parent = TempRepo::init().await;
    let child = parent.sibling("child");
    std::fs::create_dir(&child).expect("the child directory");
    for arguments in [
        &["init", "--quiet", "--initial-branch=main"][..],
        &["config", "user.name", "P12"],
        &["config", "user.email", "p12@example.test"],
    ] {
        parent.git_in(&child, arguments).await;
    }
    std::fs::write(child.join("value"), "one\n").expect("the child's file");
    parent.git_in(&child, &["add", "."]).await;
    parent.git_in(&child, &["commit", "--quiet", "-m", "One"]).await;
    let old = parent.git_in(&child, &["rev-parse", "HEAD"]).await;
    let source = child.to_string_lossy().into_owned();
    parent
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &source,
            "lib",
        ])
        .await;
    parent.git(&["commit", "--quiet", "-am", "Old pointer"]).await;
    parent.git(&["branch", "old"]).await;
    std::fs::write(child.join("value"), "two\n").expect("the child's file");
    parent.git_in(&child, &["commit", "--quiet", "-am", "Two"]).await;
    let lib = parent.path.join("lib");
    parent.git_in(&lib, &["fetch", "--quiet"]).await;
    parent.git_in(&lib, &["checkout", "--quiet", "origin/main"]).await;
    parent.git(&["commit", "--quiet", "-am", "New pointer"]).await;

    let app = TestBackend::builder()
        .runner(consenting_runner(parent.root.path()))
        .build();
    let f = Fixture::over(parent, app).await;
    let preferences = f.app.backend.productivity_preferences();
    let saved = preferences.read().await.expect("the preferences");
    let wanted = ProductivityPreferences {
        update_submodules_on_checkout: true,
        verbose_git_output: true,
        fetch_all_tags: false,
        ..saved
    };
    preferences.save(wanted).await.expect("the saved preferences");

    let ended = f
        .apply(json!({ "kind": "checkout-branch", "fullName": "refs/heads/old" }))
        .await;
    succeeded(&ended);
    assert!(ended.output.contains("$ git"), "{}", ended.output);
    assert_eq!(f.repository.git_in(&lib, &["rev-parse", "HEAD"]).await, old);
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");

    std::fs::write(lib.join("value"), "local edit\n").expect("the edit in the child");
    let request = f
        .reference_request(json!({ "kind": "checkout-branch", "fullName": "refs/heads/main" }))
        .await;
    let result = f.apply_directly(request).await.expect("the checkout");
    assert!(result.is_applied());
    assert!(
        result.message().contains("Submodule update stopped"),
        "{}",
        result.message()
    );
    assert_eq!(std::fs::read_to_string(lib.join("value")).unwrap(), "local edit\n");
    assert_eq!(f.git(&["branch", "--show-current"]).await, "main");
}

/// A checkout of `topic` over `runner`. The operation is cancelled after the first command that
/// contains `argument`, and that command ends as a stopped one does.
async fn cancelled_after(repository: TempRepo, runner: Arc<dyn GitRun>, argument: &'static str) -> Fixture {
    let backend: Arc<OnceLock<Arc<Backend>>> = Arc::default();
    let known = backend.clone();
    let armed = AtomicBool::new(true);
    let runner = InterferingRunner::transforming(runner, move |args, result| {
        let running = known.get().and_then(|backend| {
            let operations = backend.operations();
            Some((operations, operations.list(1).into_iter().next()?))
        });
        match running {
            Some((operations, running))
                if running.status == OperationStatus::Running
                    && args.iter().any(|value| value == argument)
                    && armed.swap(false, Ordering::SeqCst) =>
            {
                operations.cancel(1, &running.id);
                Err(GitError::Cancelled.into())
            }
            _ => result,
        }
    });
    let app = TestBackend::builder().runner(Arc::new(runner)).build();
    let f = Fixture::over(repository, app).await;
    let _ = backend.set(f.app.backend.clone());
    f
}

#[tokio::test]
async fn a_checkout_cancelled_during_the_update_of_submodules_is_done_and_says_what_is_left() {
    let source = TempRepo::with_commit().await;
    let parent = base_repository().await;
    let url = source.path.to_string_lossy().into_owned();
    parent
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            &url,
            "lib",
        ])
        .await;
    parent.git(&["commit", "--quiet", "-m", "Submodule"]).await;
    parent.git(&["branch", "topic"]).await;
    let runner = consenting_runner(source.root.path());
    let f = cancelled_after(parent, runner, "update").await;
    let preferences = f.app.backend.productivity_preferences();
    let saved = preferences.read().await.expect("the preferences");
    let wanted = ProductivityPreferences {
        update_submodules_on_checkout: true,
        ..saved
    };
    preferences.save(wanted).await.expect("the saved preferences");
    f.repository.write("base.txt", "mine\n");
    let ended = checkout_topic(&f, "stash").await;
    applied(&ended);
    assert_eq!(
        ended.message,
        "Checked out 'topic'. The update of the submodules was cancelled, so some may still be at another commit. \
         Update them to finish it."
    );
    assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    assert!(!f.recovery().await.copies[0].pending);
}

#[tokio::test]
async fn a_checkout_cancelled_before_it_moved_puts_the_saved_changes_back() {
    for policy in ["stash", "discard"] {
        let repository = base_repository().await;
        repository.git(&["branch", "topic"]).await;
        let git = repository.runner.clone();
        // Git is stopped before it has done anything.
        let refusing = InterferingRunner::answering(git, |args| {
            (args[0] == "checkout").then(|| Err(GitError::Cancelled.into()))
        });
        let f = cancelled_after(repository, Arc::new(refusing), "checkout").await;
        f.repository.write("base.txt", "mine\n");
        f.repository.write("new.txt", "new\n");
        let ended = checkout_topic(&f, policy).await;
        assert_eq!(ended.status, OperationStatus::Cancelled);
        assert_eq!(
            ended.message,
            "The checkout was cancelled, and 'main' is still checked out. Files Git had already replaced show in \
             Local Changes."
        );
        assert_eq!(f.repository.read("base.txt"), "mine\n");
        assert_eq!(f.repository.read("new.txt"), "new\n");
        assert_eq!(f.git(&["stash", "list"]).await, "");
        assert!(!f.recovery().await.copies[0].pending);
    }
}

#[tokio::test]
async fn a_refused_checkout_puts_the_saved_changes_back() {
    let f = Fixture::new().await;
    f.git(&["branch", "topic"]).await;
    f.repository.write("base.txt", "mine\n");
    f.git(&["add", "base.txt"]).await;
    let preview = f.preview().await;
    let request = f
        .reference_request(json!({
            "kind": "create-branch", "name": "topic", "startPoint": {
                "kind": "reference", "fullName": "refs/heads/topic"
            },
            "checkout": true, "tracking": "no-track",
            "localChanges": "stash", "changesSnapshot": preview.snapshot
        }))
        .await;
    let ended = f.operation(REPOSITORY_APPLY_REFERENCE_ACTION, request).await;
    assert_eq!(ended.status, OperationStatus::Failed);
    assert_eq!(result_of(&ended)["status"], "blocked", "{}", ended.message);
    assert!(!ended.message.contains("Recovery"), "{}", ended.message);
    assert_eq!(f.git(&["show", ":base.txt"]).await, "mine");
    assert_eq!(f.git(&["stash", "list"]).await, "");
    assert!(!f.recovery().await.copies[0].pending);
}

/// The branch has a file where a new one was saved.
#[tokio::test]
async fn a_checkout_whose_saved_changes_cannot_come_back_is_still_done() {
    let f = Fixture::new().await;
    f.git(&["checkout", "--quiet", "-b", "topic"]).await;
    f.repository.commit_file("new.txt", "theirs\n", "new").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.repository.write("new.txt", "mine\n");
    let ended = checkout_topic(&f, "stash").await;
    let value = applied(&ended);
    assert_eq!(value["requiresRecovery"], true);
    assert!(
        ended.message.starts_with(
            "Checked out 'topic'. Saved changes need attention in Recovery. The recovery copy is retained."
        ),
        "{}",
        ended.message
    );
    let recovery = f.recovery().await;
    assert!(recovery.copies[0].pending);
    assert_eq!(recovery.pending_operation, None);
    assert_eq!(f.repository.read("new.txt"), "theirs\n");
}
