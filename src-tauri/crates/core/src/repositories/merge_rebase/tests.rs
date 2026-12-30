use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use super::fixtures::{appears, repository_id, GitState, InterferingRunner, Job, Worktree};
use super::*;
use crate::dto::{OperationKind, RepositoryHead};
use crate::error::{ErrorCode, OutputStream};
use crate::git::CommandResult;
use crate::repositories::recovery::{preview_local_changes, RepositoryRecoveryAction as Action};
use crate::testing::contract::sample;
use crate::testing::TempRepo;
use RepositoryCommitPendingOperation as Pending;

const CONFLICTED_MERGE: &str =
    "Merge stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.";
const CONFLICTED_REBASE: &str =
    "Rebase stopped with conflicts. Resolve and stage the files, then continue, skip, or abort from Recovery.";
const FAILED: &str = "Git could not complete the merge or rebase. Its output is shown below.";
const UP_TO_DATE: &str = "'main' is already up to date with 'feature'.";
const LOCAL_CHANGES: &str = "Local changes would be overwritten. Choose Stash and reapply, or commit them first.";

/// `main` with one commit, and `feature` one commit ahead of it.
struct Bench {
    repository: TempRepo,
    /// The tip of `feature`.
    source: String,
    /// The tip of `main` before the operation.
    before: String,
}

impl Bench {
    async fn linear() -> Self {
        let repository = TempRepo::init().await;
        repository.commit_file("base.txt", "base\n", "base").await;
        repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
        let source = repository
            .commit_file("feature.txt", "feature\n", "feature addition")
            .await;
        repository.git(&["checkout", "--quiet", "main"]).await;
        let before = repository.head().await;
        Self {
            repository,
            source,
            before,
        }
    }

    /// Like [`Bench::linear`], with a commit of its own on `main`.
    async fn divergent() -> Self {
        let mut bench = Self::linear().await;
        bench.before = bench
            .repository
            .commit_file("main.txt", "main\n", "main addition")
            .await;
        bench
    }

    /// Both branches change `base.txt`.
    async fn conflicting() -> Self {
        let repository = TempRepo::init().await;
        repository.commit_file("base.txt", "base\n", "base").await;
        repository.commit_file("other.txt", "other\n", "other").await;
        repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
        let source = repository.commit_file("base.txt", "feature\n", "feature").await;
        repository.git(&["checkout", "--quiet", "main"]).await;
        let before = repository.commit_file("base.txt", "main\n", "main").await;
        Self {
            repository,
            source,
            before,
        }
    }

    fn worktree(&self) -> Worktree<'_> {
        Worktree::main(&self.repository)
    }

    async fn state(&self) -> GitState {
        self.worktree().state().await
    }

    async fn run(&self, changes: Value) -> Result<OperationOutcome> {
        run_in(&self.worktree(), &*self.repository.runner, changes).await
    }

    async fn parents(&self) -> String {
        self.repository.git(&["show", "-s", "--format=%P", "HEAD"]).await
    }
}

/// The action of a request that was reviewed just now, with `changes` over it.
async fn reviewed(worktree: &Worktree<'_>, changes: Value) -> RepositoryMergeRebaseAction {
    let runner = &*worktree.repository.runner;
    let context = worktree.context().await;
    let references = read_reference_context(runner, &context, ReferencePurpose::Display)
        .await
        .unwrap();
    let mut action = json!({
        "sourceFullName": "refs/heads/feature",
        "autostash": false,
        "snapshot": references.snapshot,
    });
    if changes["autostash"] == json!(true) {
        let preview = preview_local_changes(
            runner,
            RecoveryContext {
                id: &context.repository_id,
                cwd: &context.cwd,
                git_dir: &context.git_dir,
                head: &context.head,
            },
        )
        .await
        .unwrap();
        action["changesSnapshot"] = json!(preview.snapshot);
    }
    for (name, value) in changes.as_object().unwrap() {
        action[name.as_str()] = value.clone();
    }
    let action: RepositoryMergeRebaseAction = serde_json::from_value(action).unwrap();
    assert!(action.validate().is_ok());
    sample("repositoryMergeRebaseActionSchema", &action);
    action
}

async fn run_action(
    worktree: &Worktree<'_>,
    runner: &dyn GitRun,
    action: &RepositoryMergeRebaseAction,
    job: &Job,
) -> Result<OperationOutcome> {
    run_merge_rebase(runner, &worktree.context().await, action, &job.handle).await
}

async fn run_in(worktree: &Worktree<'_>, runner: &dyn GitRun, changes: Value) -> Result<OperationOutcome> {
    let action = reviewed(worktree, changes).await;
    let job = Job::new(match action.kind() {
        MergeRebaseKind::Merge => OperationKind::Merge,
        MergeRebaseKind::Rebase => OperationKind::Rebase,
    })
    .await;
    let result = run_action(worktree, runner, &action, &job).await;
    if let Ok(outcome) = &result {
        job.finish(outcome.clone()).await;
    }
    result
}

fn merge(mode: &str) -> Value {
    json!({ "kind": "merge", "mode": mode })
}

fn rebase() -> Value {
    json!({ "kind": "rebase" })
}

fn stashing(mut action: Value) -> Value {
    action["autostash"] = json!(true);
    action
}

#[track_caller]
fn assert_succeeded(result: Result<OperationOutcome>, message: &str) -> OperationOutcome {
    let outcome = result.unwrap();
    assert!(outcome.succeeded, "{outcome:?}");
    assert_eq!(outcome.message, message);
    assert_eq!(outcome.failure_reason, None);
    outcome
}

#[track_caller]
fn assert_failed(result: Result<OperationOutcome>, reason: FailureReason, message: &str) -> OperationOutcome {
    let outcome = result.unwrap();
    assert!(!outcome.succeeded, "{outcome:?}");
    assert_eq!(outcome.message, message);
    assert_eq!(outcome.failure_reason, Some(reason));
    outcome
}

#[track_caller]
fn assert_refused(result: Result<OperationOutcome>, message: &str) {
    let error = result.unwrap_err();
    let request = error
        .downcast_ref::<MergeRebaseRequestError>()
        .unwrap_or_else(|| panic!("not a request error: {error:?}"));
    assert_eq!(request.message, message);
}

#[track_caller]
fn assert_stale(result: Result<OperationOutcome>) {
    let error = result.unwrap_err();
    assert!(
        error.downcast_ref::<StaleReferenceSnapshotError>().is_some(),
        "{error:?}"
    );
}

/// Staged, edited after staging, and untracked at once.
async fn edit(repository: &TempRepo, tracked: &str) {
    repository.write(tracked, "staged\n");
    repository.git(&["add", "--", tracked]).await;
    repository.write(tracked, "staged and edited\n");
    repository.write("untracked.txt", "untracked\n");
}

async fn assert_edited(repository: &TempRepo, tracked: &str) {
    assert_eq!(repository.git(&["show", &format!(":{tracked}")]).await, "staged");
    assert_eq!(repository.read(tracked), "staged and edited\n");
    assert_eq!(repository.read("untracked.txt"), "untracked\n");
}

// Files and edits Git was told to ignore.

/// Git replaces an ignored file without a word when the other branch tracks one of its name.
#[tokio::test]
async fn an_ignored_file_that_the_other_branch_tracks_stops_a_merge_and_a_rebase_before_they_start() {
    for bench in [Bench::linear().await, Bench::divergent().await] {
        let repository = &bench.repository;
        repository.ignore("feature.txt");
        repository.write("feature.txt", "mine\n");
        let before = bench.state().await;
        for (action, what) in [
            (merge("default"), "merge"),
            (merge("no-ff"), "merge"),
            (merge("squash"), "merge"),
            (merge("no-commit"), "merge"),
            (rebase(), "rebase"),
        ] {
            assert_failed(
                bench.run(action).await,
                FailureReason::LocalChanges,
                &format!(
                    "Git ignores 'feature.txt' here, and the {what} would overwrite it, so it was not started. Move \
                     or rename it first, then try again."
                ),
            );
            assert_eq!(bench.state().await, before);
            assert_eq!(repository.read("feature.txt"), "mine\n");
        }
        // The local changes are not saved for a merge that does not start.
        edit(repository, "base.txt").await;
        let outcome = bench.run(stashing(merge("default"))).await.unwrap();
        assert!(
            outcome.message.starts_with("Git ignores 'feature.txt' here"),
            "{outcome:?}"
        );
        assert_edited(repository, "base.txt").await;
        assert_eq!(bench.state().await.stashes, "");
    }
}

/// Git takes a refused merge back with a hard reset, which replaces every such file.
#[tokio::test]
async fn a_refused_merge_leaves_edits_in_assume_unchanged_files_alone() {
    for mode in ["default", "no-ff", "squash", "no-commit"] {
        let bench = Bench::conflicting().await;
        let repository = &bench.repository;
        for name in ["base.txt", "other.txt"] {
            repository.git(&["update-index", "--assume-unchanged", name]).await;
            repository.write(name, "mine\n");
        }
        let outcome = assert_failed(bench.run(merge(mode)).await, FailureReason::Other, FAILED);
        assert!(outcome.output.contains("would be overwritten by merge"), "{outcome:?}");
        assert!(
            outcome
                .output
                .ends_with("Git is set to ignore changes to 'base.txt', 'other.txt'. The edits there were put back."),
            "{outcome:?}"
        );
        for name in ["base.txt", "other.txt"] {
            assert_eq!(repository.read(name), "mine\n", "{mode} {name}");
        }
        assert_eq!(repository.git(&["ls-files", "-v"]).await, "h base.txt\nh other.txt");
        assert_eq!(repository.head().await, bench.before);
    }
}

/// Git checks a skip-worktree file out again when it stops there because the other side deleted it.
#[tokio::test]
async fn a_merge_that_stops_at_a_deleted_file_keeps_a_hidden_edit_in_it() {
    for mode in ["default", "no-ff", "squash", "no-commit"] {
        let mut bench = Bench::linear().await;
        let repository = &bench.repository;
        repository.git(&["checkout", "--quiet", "feature"]).await;
        repository.git(&["rm", "--quiet", "base.txt"]).await;
        repository.git(&["commit", "--quiet", "-m", "delete"]).await;
        bench.source = repository.head().await;
        repository.git(&["checkout", "--quiet", "main"]).await;
        bench.before = repository.commit_file("base.txt", "main\n", "main").await;
        repository.git(&["update-index", "--skip-worktree", "base.txt"]).await;
        // Of another length: Git for Windows could take it for the committed file otherwise.
        repository.write("base.txt", "mine, kept\n");
        let outcome = bench.run(merge(mode)).await.unwrap();
        assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict), "{outcome:?}");
        assert!(
            outcome
                .output
                .ends_with("Git is set to ignore changes to 'base.txt'. The edits there were put back."),
            "{outcome:?}"
        );
        assert_eq!(repository.read("base.txt"), "mine, kept\n", "{mode}");
        let status = repository.git(&["status", "--porcelain"]).await;
        assert!(status.starts_with("UD base.txt"), "{status}");
    }
}

#[tokio::test]
async fn an_edit_git_was_told_to_ignore_does_not_stop_a_merge_or_rebase() {
    for action in [merge("no-ff"), rebase()] {
        let bench = Bench::divergent().await;
        let repository = &bench.repository;
        repository
            .git(&["update-index", "--assume-unchanged", "base.txt"])
            .await;
        repository.write("base.txt", "mine\n");
        assert!(bench.run(action).await.unwrap().succeeded);
        assert_eq!(repository.read("base.txt"), "mine\n");
        assert_eq!(repository.read("feature.txt"), "feature\n");
    }
}

#[tokio::test]
async fn a_merge_does_not_start_when_hidden_edits_cannot_be_checked() {
    let bench = Bench::divergent().await;
    let worktree = bench.worktree();
    let context = ReferenceContextInput {
        // The files cannot be kept in a folder that is not there.
        git_dir: bench.repository.root.path().join("missing"),
        ..worktree.context().await
    };
    bench
        .repository
        .git(&["update-index", "--assume-unchanged", "base.txt"])
        .await;
    bench.repository.write("base.txt", "mine\n");
    let action = reviewed(&worktree, merge("no-ff")).await;
    let job = Job::new(OperationKind::Merge).await;
    let error = run_merge_rebase(&*bench.repository.runner, &context, &action, &job.handle)
        .await
        .unwrap_err();
    assert!(error.as_expected().unwrap().message.contains("so nothing was done"));
    assert_eq!(bench.repository.head().await, bench.before);
}

// Merge modes.

#[tokio::test]
async fn fast_forwards_by_default_even_with_merge_ff_false_and_no_commit_still_fast_forwards() {
    for (mode, message) in [
        ("default", "Merged 'feature' into 'main'."),
        ("no-commit", "Fast-forward completed."),
    ] {
        let bench = Bench::linear().await;
        bench.repository.git(&["config", "merge.ff", "false"]).await;
        let outcome = assert_succeeded(bench.run(merge(mode)).await, message);
        assert!(outcome.output.contains("Fast-forward"));
        let state = bench.state().await;
        assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.source));
        assert_eq!(
            (state.status.as_str(), state.stashes.as_str(), state.pending),
            ("", "", None)
        );
        assert_eq!(bench.repository.read("feature.txt"), "feature\n");
    }
}

#[tokio::test]
async fn an_absent_mode_is_the_default_one() {
    let bench = Bench::linear().await;
    assert_succeeded(
        bench.run(json!({ "kind": "merge" })).await,
        "Merged 'feature' into 'main'.",
    );
    assert_eq!(bench.repository.head().await, bench.source);
}

#[tokio::test]
async fn creates_both_ordered_parents_for_no_fast_forward_on_an_otherwise_linear_history() {
    let bench = Bench::linear().await;
    assert_succeeded(bench.run(merge("no-ff")).await, "Merged 'feature' into 'main'.");
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
    assert_eq!(
        bench.repository.git(&["log", "-1", "--format=%B"]).await,
        "Merge branch 'feature'"
    );
    let state = bench.state().await;
    assert_eq!(
        (state.branch.as_deref(), state.status.as_str(), state.pending),
        (Some("main"), "", None)
    );
}

#[tokio::test]
async fn merges_a_divergent_branch_and_preserves_both_parents() {
    let bench = Bench::divergent().await;
    assert_succeeded(
        bench.run(json!({ "kind": "merge" })).await,
        "Merged 'feature' into 'main'.",
    );
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
    assert_eq!(bench.repository.git(&["show", "HEAD:feature.txt"]).await, "feature");
    assert_eq!(bench.repository.git(&["show", "HEAD:main.txt"]).await, "main");
    assert_eq!(bench.repository.git(&["rev-parse", "feature"]).await, bench.source);
    let state = bench.state().await;
    assert_eq!(
        (state.status.as_str(), state.stashes.as_str(), state.pending),
        ("", "", None)
    );
}

#[tokio::test]
async fn pauses_a_divergent_no_commit_merge_before_its_commit() {
    let bench = Bench::divergent().await;
    assert_succeeded(
        bench.run(merge("no-commit")).await,
        "Merge changes are staged. Review the generated message and Commit in Local Changes.",
    );
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.before));
    assert_eq!(
        (state.status.as_str(), state.pending),
        ("A  feature.txt", Some(Pending::Merge))
    );
    assert_eq!(bench.repository.git(&["rev-parse", "MERGE_HEAD"]).await, bench.source);
    assert!(bench
        .repository
        .read(".git/MERGE_MSG")
        .contains("Merge branch 'feature'"));
}

#[tokio::test]
async fn pauses_a_squash_without_recording_the_source_as_a_parent() {
    let bench = Bench::linear().await;
    assert_succeeded(
        bench.run(merge("squash")).await,
        "Squash changes are staged. Review the generated message and choose Squash in Local Changes.",
    );
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.before));
    assert_eq!(
        (state.status.as_str(), state.pending),
        ("A  feature.txt", Some(Pending::Squash))
    );
    assert!(!bench.repository.git_dir().join("MERGE_HEAD").exists());
    assert!(bench.repository.read(".git/SQUASH_MSG").contains("feature addition"));
}

#[tokio::test]
async fn defers_saved_local_changes_until_a_squash_continuation_finishes() {
    let bench = Bench::linear().await;
    bench.repository.write("base.txt", "saved edit\n");
    assert_succeeded(
        bench.run(stashing(merge("squash"))).await,
        "Squash changes are staged. Review the generated message and choose Squash in Local Changes.",
    );
    assert_eq!(bench.repository.read("base.txt"), "base\n");
    assert!(bench.worktree().recovery().await.copies[0].pending);
    bench.worktree().recover(Action::Continue).await.unwrap();
    assert_eq!(bench.repository.read("base.txt"), "saved edit\n");
    assert!(!bench.worktree().recovery().await.copies[0].pending);
    assert_eq!(bench.parents().await, bench.before);
    assert_eq!(bench.state().await.pending, None);
}

// Already up to date.

#[tokio::test]
async fn an_integration_that_is_already_up_to_date_says_so_and_changes_nothing() {
    for action in [
        merge("default"),
        merge("no-ff"),
        merge("squash"),
        merge("no-commit"),
        rebase(),
    ] {
        let bench = Bench::linear().await;
        bench.repository.git(&["merge", "--quiet", "--ff", "feature"]).await;
        bench.repository.commit_file("later.txt", "later\n", "later").await;
        let before = bench.state().await;
        // Whatever Git prints: the repository decides.
        let silent = InterferingRunner::transforming(bench.repository.runner.clone(), |args, result| {
            if ["merge", "rebase"].contains(&args[0].as_str()) {
                result.map(|_| CommandResult::default())
            } else {
                result
            }
        });
        let outcome = run_in(&bench.worktree(), &silent, action.clone()).await;
        assert_succeeded(outcome, UP_TO_DATE);
        assert_succeeded(bench.run(action).await, UP_TO_DATE);
        assert_eq!(bench.state().await, before);
    }
}

/// Not up to date in history, but there is nothing to commit either.
#[tokio::test]
async fn a_squash_of_changes_that_are_already_there_points_to_recovery() {
    let bench = Bench::linear().await;
    bench
        .repository
        .commit_file("feature.txt", "feature\n", "the same change")
        .await;
    let before = bench.state().await;
    assert_succeeded(
        bench.run(merge("squash")).await,
        "The selected source has no squash changes to apply. Abort the pending squash in Recovery.",
    );
    assert_eq!(bench.state().await.pending, Some(Pending::Squash));
    bench.worktree().recover(Action::Abort).await.unwrap();
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn a_rebase_onto_the_same_commit_is_refused() {
    let bench = Bench::linear().await;
    bench.repository.git(&["branch", "twin"]).await;
    let before = bench.state().await;
    assert_refused(
        bench
            .run(json!({ "kind": "rebase", "sourceFullName": "refs/heads/twin" }))
            .await,
        "'twin' already contains 'main'.",
    );
    assert_eq!(bench.state().await, before);
    // A merge of the same commit is a harmless no-op and stays allowed.
    assert_succeeded(
        bench
            .run(json!({ "kind": "merge", "sourceFullName": "refs/heads/twin" }))
            .await,
        "'main' is already up to date with 'twin'.",
    );
    assert_eq!(bench.state().await, before);
}

// Rebase.

#[tokio::test]
async fn a_rebase_of_a_branch_that_is_behind_fast_forwards_it() {
    let bench = Bench::linear().await;
    assert_succeeded(bench.run(rebase()).await, "Rebased 'main' on 'feature'.");
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.source));
    assert_eq!(
        (state.status.as_str(), state.stashes.as_str(), state.pending),
        ("", "", None)
    );
}

#[tokio::test]
async fn rebases_the_current_branch_onto_a_selected_branch_without_invoking_an_editor() {
    let bench = Bench::divergent().await;
    let opened = bench.repository.sibling("editor-opened");
    let editor = format!("touch '{}'; false", opened.display());
    for name in ["core.editor", "sequence.editor"] {
        bench.repository.git(&["config", name, &editor]).await;
    }
    assert_succeeded(bench.run(rebase()).await, "Rebased 'main' on 'feature'.");
    assert_eq!(
        bench.repository.git(&["log", "-2", "--format=%s"]).await,
        "main addition\nfeature addition"
    );
    assert_eq!(bench.parents().await, bench.source);
    assert_eq!(bench.repository.git(&["show", "HEAD:feature.txt"]).await, "feature");
    assert_eq!(bench.repository.git(&["show", "HEAD:main.txt"]).await, "main");
    let state = bench.state().await;
    assert_eq!(
        (state.branch.as_deref(), state.status.as_str(), state.pending),
        (Some("main"), "", None)
    );
    assert!(!opened.exists());
}

#[tokio::test]
async fn a_merge_commit_does_not_invoke_an_editor() {
    let bench = Bench::divergent().await;
    let opened = bench.repository.sibling("editor-opened");
    let editor = format!("touch '{}'; false", opened.display());
    bench.repository.git(&["config", "core.editor", &editor]).await;
    assert_succeeded(bench.run(merge("no-ff")).await, "Merged 'feature' into 'main'.");
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
    assert!(!opened.exists());
}

// Conflicts.

#[tokio::test]
async fn leaves_a_merge_conflict_in_recovery_and_continues_it() {
    let bench = Bench::conflicting().await;
    let outcome = assert_failed(
        bench.run(json!({ "kind": "merge" })).await,
        FailureReason::Conflict,
        CONFLICTED_MERGE,
    );
    assert!(outcome.output.contains("CONFLICT"));
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.before));
    assert_eq!(
        (state.status.as_str(), state.pending),
        ("UU base.txt", Some(Pending::Merge))
    );
    assert_eq!(bench.repository.git(&["rev-parse", "MERGE_HEAD"]).await, bench.source);

    bench.repository.write("base.txt", "resolved\n");
    bench.repository.git(&["add", "--", "base.txt"]).await;
    bench.worktree().recover(Action::Continue).await.unwrap();
    assert_eq!(bench.state().await.pending, None);
    assert_eq!(bench.repository.git(&["show", "HEAD:base.txt"]).await, "resolved");
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
}

#[tokio::test]
async fn a_conflicting_squash_pauses_and_can_be_aborted() {
    let bench = Bench::conflicting().await;
    let before = bench.state().await;
    assert_failed(
        bench.run(merge("squash")).await,
        FailureReason::Conflict,
        CONFLICTED_MERGE,
    );
    let state = bench.state().await;
    assert_eq!((&state.head, state.status.as_str()), (&bench.before, "UU base.txt"));
    assert_eq!(state.pending, Some(Pending::Squash));
    bench.worktree().recover(Action::Abort).await.unwrap();
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn a_conflicted_rebase_can_be_skipped_or_aborted_from_recovery() {
    for action in [Action::Skip, Action::Abort] {
        let bench = Bench::conflicting().await;
        let before = bench.state().await;
        let outcome = assert_failed(bench.run(rebase()).await, FailureReason::Conflict, CONFLICTED_REBASE);
        assert!(outcome.output.contains("could not apply"));
        let state = bench.state().await;
        // HEAD is detached at the source while the branch itself has not moved.
        assert_eq!((state.branch.as_deref(), &state.head), (None, &bench.source));
        assert_eq!(
            (state.status.as_str(), state.pending),
            ("UU base.txt", Some(Pending::Rebase))
        );
        assert_eq!(state.branches, before.branches);
        bench.worktree().recover(action).await.unwrap();
        let after = bench.state().await;
        if action == Action::Skip {
            assert_eq!((after.branch.as_deref(), &after.head), (Some("main"), &bench.source));
            assert_eq!((after.status.as_str(), after.pending), ("", None));
        } else {
            assert_eq!(after, before);
        }
    }
}

// Local changes.

#[tokio::test]
async fn refuses_local_changes_of_every_kind_without_the_stash_choice() {
    for kind in ["staged", "unstaged", "untracked"] {
        for action in [json!({ "kind": "merge" }), rebase()] {
            let bench = Bench::divergent().await;
            match kind {
                "untracked" => bench.repository.write("new.txt", "new\n"),
                _ => bench.repository.write("base.txt", "edited\n"),
            };
            if kind == "staged" {
                bench.repository.git(&["add", "--", "base.txt"]).await;
            }
            // Git's own automatic stash must not take the place of the application's.
            bench.repository.git(&["config", "merge.autoStash", "true"]).await;
            bench.repository.git(&["config", "rebase.autoStash", "true"]).await;
            let before = bench.state().await;
            let outcome = assert_failed(bench.run(action).await, FailureReason::LocalChanges, LOCAL_CHANGES);
            assert_eq!(outcome.output, "");
            assert_eq!(bench.state().await, before);
        }
    }
}

#[tokio::test]
async fn ignored_files_are_not_local_changes() {
    let bench = Bench::divergent().await;
    bench.repository.write(".git/info/exclude", "ignored.txt\n");
    bench.repository.write("ignored.txt", "kept\n");
    assert_succeeded(bench.run(rebase()).await, "Rebased 'main' on 'feature'.");
    assert_eq!(bench.repository.read("ignored.txt"), "kept\n");
}

#[tokio::test]
async fn stashes_and_reapplies_local_edits_around_a_merge_and_a_rebase_keeping_the_staged_index_state() {
    for (action, message) in [
        (json!({ "kind": "merge" }), "Merged 'feature' into 'main'."),
        (rebase(), "Rebased 'main' on 'feature'."),
    ] {
        let bench = Bench::divergent().await;
        edit(&bench.repository, "base.txt").await;
        let before = bench.state().await;
        assert_succeeded(bench.run(stashing(action.clone())).await, message);
        assert_edited(&bench.repository, "base.txt").await;
        let state = bench.state().await;
        assert_eq!((state.branch.as_deref(), state.pending), (Some("main"), None));
        assert_eq!(state.status, before.status);
        assert_eq!(
            bench.parents().await,
            if action["kind"] == json!("merge") {
                format!("{} {}", bench.before, bench.source)
            } else {
                bench.source.clone()
            }
        );
        // The saved copy stays available, both as a stash and in Recovery.
        let copies = bench.worktree().recovery().await.copies;
        assert_eq!(copies.len(), 1);
        assert!(!copies[0].pending);
        assert_eq!(copies[0].commit_id.as_deref(), Some(state.stashes.as_str()));
    }
}

#[tokio::test]
async fn the_stash_choice_without_local_changes_saves_nothing() {
    for (action, message) in [
        (json!({ "kind": "merge" }), "Merged 'feature' into 'main'."),
        (rebase(), "Rebased 'main' on 'feature'."),
    ] {
        let bench = Bench::divergent().await;
        assert_succeeded(bench.run(stashing(action)).await, message);
        assert_eq!(bench.state().await.stashes, "");
        assert!(bench.worktree().recovery().await.copies.is_empty());
    }
}

#[tokio::test]
async fn a_conflict_keeps_the_saved_changes_pending_until_recovery_aborts_it() {
    for (action, conflict, pending) in [
        (json!({ "kind": "merge" }), CONFLICTED_MERGE, Pending::Merge),
        (rebase(), CONFLICTED_REBASE, Pending::Rebase),
    ] {
        let bench = Bench::conflicting().await;
        edit(&bench.repository, "other.txt").await;
        let before = bench.state().await;
        let outcome = assert_failed(
            bench.run(stashing(action)).await,
            FailureReason::Conflict,
            &format!("{conflict} The saved changes are available in Recovery."),
        );
        assert!(outcome.output.contains("CONFLICT"));
        let state = bench.state().await;
        assert_eq!((state.status.as_str(), state.pending), ("UU base.txt", Some(pending)));
        assert_eq!(state.branches, before.branches);
        assert!(!bench.repository.path.join("untracked.txt").exists());
        let copies = bench.worktree().recovery().await.copies;
        assert!(copies[0].pending);
        assert_eq!(copies[0].commit_id.as_deref(), Some(state.stashes.as_str()));

        bench.worktree().recover(Action::Abort).await.unwrap();
        assert_edited(&bench.repository, "other.txt").await;
        let after = bench.state().await;
        assert_eq!((after.branch.as_deref(), &after.head), (Some("main"), &bench.before));
        assert_eq!((after.status, after.pending), (before.status, None));
    }
}

#[tokio::test]
async fn a_conflict_with_the_stash_choice_but_nothing_saved_does_not_mention_recovery_copies() {
    let bench = Bench::conflicting().await;
    assert_failed(
        bench.run(stashing(json!({ "kind": "merge" }))).await,
        FailureReason::Conflict,
        CONFLICTED_MERGE,
    );
    assert!(bench.worktree().recovery().await.copies.is_empty());
}

const NOT_REAPPLIED: &str = "The saved changes could not be fully reapplied and are kept in Recovery.";

#[tokio::test]
async fn an_edit_that_no_longer_applies_is_reported_after_the_completed_integration() {
    for (action, message) in [
        (merge("default"), "Merged 'feature' into 'main'."),
        (merge("no-commit"), "Fast-forward completed."),
        (rebase(), "Rebased 'main' on 'feature'."),
    ] {
        let bench = Bench::linear().await;
        bench.repository.git(&["checkout", "--quiet", "feature"]).await;
        let source = bench
            .repository
            .commit_file("base.txt", "feature\n", "changes base")
            .await;
        bench.repository.git(&["checkout", "--quiet", "main"]).await;
        bench.repository.write("base.txt", "local\n");
        let outcome = assert_succeeded(bench.run(stashing(action)).await, &format!("{message} {NOT_REAPPLIED}"));
        // Git's words about the integration, then about the saved changes.
        let (integration, reapplication) = outcome
            .output
            .split_once("Saved changes need attention in Recovery.")
            .unwrap();
        assert!(!integration.is_empty());
        assert!(reapplication.contains("base.txt"));
        let state = bench.state().await;
        assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &source));
        // The renderer opens the changes view, with Recovery, for a pending operation.
        assert_eq!(
            (state.status.as_str(), state.pending),
            ("UU base.txt", Some(Pending::Stash))
        );
        let copies = bench.worktree().recovery().await.copies;
        assert!(copies[0].pending);
        assert_eq!(copies[0].commit_id.as_deref(), Some(state.stashes.as_str()));
    }
}

#[tokio::test]
async fn any_failure_after_the_integration_says_that_it_was_done() {
    let bench = Bench::divergent().await;
    edit(&bench.repository, "base.txt").await;
    let runner = InterferingRunner::answering(bench.repository.runner.clone(), |args| {
        (args[0] == "stash" && args[1] == "apply").then(|| Err(git_failure("fatal: no space left")))
    });
    let outcome = assert_succeeded(
        run_in(&bench.worktree(), &runner, stashing(merge("default"))).await,
        &format!("Merged 'feature' into 'main'. {NOT_REAPPLIED}"),
    );
    assert!(outcome.output.contains("no space left"));
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
    assert!(bench.worktree().recovery().await.copies[0].pending);
}

#[tokio::test]
async fn a_cancellation_after_the_integration_does_not_deny_it() {
    let bench = Bench::divergent().await;
    edit(&bench.repository, "base.txt").await;
    let worktree = bench.worktree();
    let action = reviewed(&worktree, stashing(rebase())).await;
    let job = Job::new(OperationKind::Rebase).await;
    let cancel = job.handle.cancel.clone();
    let runner = InterferingRunner::after(bench.repository.runner.clone(), move |args| {
        if args[0] == "rebase" {
            cancel.cancel();
        }
    });
    assert_succeeded(
        run_action(&worktree, &runner, &action, &job).await,
        "Rebased 'main' on 'feature'.",
    );
    assert_eq!(bench.parents().await, bench.source);
    assert!(!bench.worktree().recovery().await.copies[0].pending);
}

#[tokio::test]
async fn local_changes_that_differ_from_the_preview_are_stale() {
    let bench = Bench::divergent().await;
    bench.repository.write("base.txt", "reviewed\n");
    let worktree = bench.worktree();
    let action = reviewed(&worktree, stashing(rebase())).await;
    bench.repository.write("base.txt", "edited since\n");
    let before = bench.state().await;
    let job = Job::new(OperationKind::Rebase).await;
    let error = run_action(&worktree, &*bench.repository.runner, &action, &job)
        .await
        .unwrap_err();
    assert_eq!(error.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    assert_eq!(bench.state().await, before);
    assert_eq!(bench.repository.read("base.txt"), "edited since\n");
}

#[tokio::test]
async fn existing_conflicted_files_are_refused_even_with_the_stash_choice() {
    let bench = Bench::conflicting().await;
    // Applying a stash that conflicts leaves unmerged files and no operation Git knows about.
    bench.repository.write("base.txt", "stashed\n");
    bench.repository.git(&["stash", "push", "--quiet"]).await;
    bench.repository.commit_file("base.txt", "moved on\n", "moved on").await;
    assert!(bench.repository.try_git(&["stash", "apply"]).await.is_err());
    let before = bench.state().await;
    assert_eq!(before.status, "UU base.txt");
    for changes in [json!({ "kind": "merge" }), rebase()] {
        for autostash in [false, true] {
            let mut changes = changes.clone();
            changes["autostash"] = json!(autostash);
            assert_failed(
                bench.run(changes).await,
                FailureReason::Conflict,
                "Resolve the existing conflicted files before merging or rebasing.",
            );
            assert_eq!(bench.state().await, before);
        }
    }
}

// What ties a request to what was reviewed, and refusals.

#[tokio::test]
async fn a_reference_that_moved_after_the_review_is_stale() {
    let bench = Bench::divergent().await;
    let worktree = bench.worktree();
    let action = reviewed(&worktree, rebase()).await;
    bench.repository.git(&["branch", "appeared"]).await;
    let before = bench.state().await;
    let job = Job::new(OperationKind::Rebase).await;
    assert_stale(run_action(&worktree, &*bench.repository.runner, &action, &job).await);
    assert_eq!(bench.state().await, before);

    // The listing is current, but the source is not the commit that was previewed.
    for kind in ["merge", "rebase"] {
        assert_stale(bench.run(json!({ "kind": kind, "sourceCommitId": bench.before })).await);
        assert_eq!(bench.state().await, before);
    }
    assert_succeeded(
        bench
            .run(json!({ "kind": "merge", "sourceCommitId": bench.source }))
            .await,
        "Merged 'feature' into 'main'.",
    );
}

/// The listing's token does not cover remote-tracking branches; the previewed commit does.
#[tokio::test]
async fn a_fetched_source_is_stale_against_the_previewed_commit() {
    let bench = Bench::divergent().await;
    let name = "refs/remotes/origin/topic";
    bench
        .repository
        .git(&["remote", "add", "origin", "/not/contacted"])
        .await;
    bench.repository.git(&["update-ref", name, &bench.source]).await;
    let source = json!({ "kind": "merge", "sourceFullName": name, "sourceCommitId": bench.source });
    let worktree = bench.worktree();
    let action = reviewed(&worktree, source).await;
    bench.repository.git(&["update-ref", name, "main~1"]).await;
    let before = bench.state().await;
    let job = Job::new(OperationKind::Merge).await;
    assert_stale(run_action(&worktree, &*bench.repository.runner, &action, &job).await);
    assert_eq!(bench.state().await, before);
    bench.repository.git(&["update-ref", name, &bench.source]).await;
    assert_succeeded(
        run_action(&worktree, &*bench.repository.runner, &action, &job).await,
        "Merged 'origin/topic' into 'main'.",
    );
    assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
}

#[tokio::test]
async fn merges_and_rebases_on_an_annotated_tag() {
    for (kind, message) in [
        ("merge", "Merged 'v1' into 'main'."),
        ("rebase", "Rebased 'main' on 'v1'."),
    ] {
        let bench = Bench::linear().await;
        bench.repository.git(&["tag", "-a", "-m", "one", "v1", "feature"]).await;
        assert_succeeded(
            bench
                .run(json!({ "kind": kind, "sourceFullName": "refs/tags/v1" }))
                .await,
            message,
        );
        assert_eq!(bench.repository.head().await, bench.source);
    }
}

/// Git refuses to create such names itself, but a repository can hold them.
#[tokio::test]
async fn a_source_named_like_an_option_reaches_git_only_as_a_commit_id() {
    for (name, label) in [
        ("refs/heads/--abort", "--abort"),
        ("refs/tags/-s", "-s"),
        ("refs/remotes/-x/--exec=false", "-x/--exec=false"),
    ] {
        for kind in ["merge", "rebase"] {
            let bench = Bench::linear().await;
            bench.repository.git(&["update-ref", name, &bench.source]).await;
            let runner = InterferingRunner::recording(bench.repository.runner.clone());
            let outcome = run_in(
                &bench.worktree(),
                &runner,
                json!({ "kind": kind, "sourceFullName": name }),
            )
            .await;
            assert_succeeded(
                outcome,
                &match kind {
                    "merge" => format!("Merged '{label}' into 'main'."),
                    _ => format!("Rebased 'main' on '{label}'."),
                },
            );
            assert!(runner.with_argument(label).is_empty());
            let commands = runner.with_argument(kind);
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].args.last(), Some(&bench.source));
            let state = bench.state().await;
            assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.source));
            assert_eq!((state.status.as_str(), state.pending), ("", None));
        }
    }
}

#[tokio::test]
async fn refuses_sources_that_are_current_unknown_or_gone() {
    let bench = Bench::divergent().await;
    let before = bench.state().await;
    let unlisted = "That source branch is no longer in the refreshed reference list.";
    for (source, message) in [
        ("refs/heads/main", "'main' is already the current branch."),
        ("refs/heads/missing", unlisted),
        ("refs/tags/missing", unlisted),
        ("refs/remotes/origin/missing", unlisted),
        ("refs/remotes/", unlisted),
    ] {
        for kind in ["merge", "rebase"] {
            assert_refused(
                bench.run(json!({ "kind": kind, "sourceFullName": source })).await,
                message,
            );
        }
    }
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn a_remote_tracking_branch_that_does_not_resolve_is_refused() {
    let bench = Bench::divergent().await;
    bench
        .repository
        .git(&["remote", "add", "origin", "/not/contacted"])
        .await;
    bench
        .repository
        .git(&["update-ref", "refs/remotes/origin/topic", &bench.source])
        .await;
    let source = json!({ "kind": "merge", "sourceFullName": "refs/remotes/origin/topic" });
    let before = bench.state().await;
    let worktree = bench.worktree();
    let command = |args: &[String]| args.contains(&"refs/remotes/origin/topic^{commit}".to_owned());
    let failing = InterferingRunner::answering(bench.repository.runner.clone(), move |args| {
        command(args).then(|| Err(git_failure("fatal: Needed a single revision")))
    });
    assert_refused(
        run_in(&worktree, &failing, source.clone()).await,
        "That source branch no longer resolves to a commit.",
    );
    let unreadable = InterferingRunner::answering(bench.repository.runner.clone(), move |args| {
        command(args).then(|| Ok(CommandResult::default()))
    });
    let error = run_in(&worktree, &unreadable, source).await.unwrap_err();
    assert!(matches!(error, Error::Internal(_)), "{error:?}");
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn refuses_a_detached_or_unborn_head() {
    let message = "Check out a branch with a commit before merging or rebasing.";
    let bench = Bench::divergent().await;
    for step in [
        vec!["checkout", "--quiet", "--detach"],
        vec!["checkout", "--quiet", "--orphan", "empty"],
    ] {
        bench.repository.git(&step).await;
        let before = bench.state().await;
        for action in [json!({ "kind": "merge" }), rebase()] {
            assert_refused(bench.run(action).await, message);
        }
        assert_eq!(bench.state().await, before);
    }
}

#[tokio::test]
async fn refuses_to_start_over_an_unfinished_operation() {
    for (start, label) in [
        (json!({ "kind": "merge" }), "merge"),
        (merge("squash"), "squash"),
        (rebase(), "rebase"),
    ] {
        let bench = Bench::conflicting().await;
        assert!(!bench.run(start).await.unwrap().succeeded);
        let before = bench.state().await;
        for action in [json!({ "kind": "merge" }), rebase()] {
            assert_refused(
                bench.run(action).await,
                &format!("Finish or abort the {label} before starting another operation."),
            );
        }
        assert_eq!(bench.state().await, before);
    }
}

#[tokio::test]
async fn a_bare_repository_is_an_error_and_its_branches_stay() {
    let bench = Bench::divergent().await;
    let bare = bench.repository.sibling("bare.git");
    bench
        .repository
        .git(&["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()])
        .await;
    let input = ReferenceContextInput {
        repository_id: repository_id(),
        cwd: bare.clone(),
        git_dir: bare.clone(),
        worktree_path: bare.clone(),
        head: RepositoryHead::from_parts(Some("main".to_owned()), Some(bench.before.clone())),
    };
    let action = reviewed(&bench.worktree(), rebase()).await;
    let job = Job::new(OperationKind::Rebase).await;
    let references = ["for-each-ref"];
    let before = bench.repository.git_in(&bare, &references).await;
    assert!(
        run_merge_rebase(&*bench.repository.runner, &input, &action, &job.handle)
            .await
            .is_err()
    );
    assert_eq!(bench.repository.git_in(&bare, &references).await, before);
}

#[tokio::test]
async fn a_linked_worktree_keeps_its_own_operation() {
    for (action, pending) in [
        (json!({ "kind": "merge" }), Pending::Merge),
        (rebase(), Pending::Rebase),
    ] {
        let bench = Bench::conflicting().await;
        let path = bench.repository.sibling("linked");
        bench
            .repository
            .git(&[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "side",
                path.to_str().unwrap(),
                "main",
            ])
            .await;
        let linked = Worktree::linked(&bench.repository, path).await;
        let main = bench.state().await;
        let before = linked.state().await;
        assert!(
            !run_in(&linked, &*bench.repository.runner, action)
                .await
                .unwrap()
                .succeeded
        );
        assert_eq!(linked.state().await.pending, Some(pending));
        assert_eq!(bench.state().await, main);
        linked.recover(Action::Abort).await.unwrap();
        assert_eq!(linked.state().await, before);
        // `main` is checked out elsewhere, which does not matter for a source.
        assert_succeeded(
            run_in(
                &linked,
                &*bench.repository.runner,
                json!({ "kind": "merge", "sourceFullName": "refs/heads/main" }),
            )
            .await,
            "'side' is already up to date with 'main'.",
        );
    }
}

// The command.

fn git_failure(stderr: &str) -> Error {
    GitError::Command(Box::new(crate::GitCommandError {
        args: Vec::new(),
        exit_code: Some(1),
        signal: None,
        stdout: Vec::new(),
        stderr: stderr.to_owned(),
    }))
    .into()
}

#[tokio::test]
async fn runs_one_command_with_no_editor_a_long_deadline_and_the_operations_cancellation() {
    let bench = Bench::linear().await;
    let source = bench.source.clone();
    let expected = |mode: &[&str]| {
        let mut args = vec!["merge", "--no-edit", "--no-autostash"];
        args.extend(mode);
        args.extend(["-m", "Merge branch 'feature'", "--", &source]);
        args.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    for (action, args) in [
        (merge("default"), expected(&["--ff"])),
        (merge("no-ff"), expected(&["--no-ff"])),
        (merge("squash"), expected(&["--squash"])),
        (merge("no-commit"), expected(&["--ff", "--no-commit"])),
        (rebase(), git_args!["rebase", "--no-autostash", source.as_str()]),
    ] {
        let name = args[0].clone();
        let runner = InterferingRunner::answering(bench.repository.runner.clone(), move |args| {
            (args[0] == name).then(|| Ok(CommandResult::default()))
        });
        let worktree = bench.worktree();
        let action = reviewed(&worktree, action).await;
        let job = Job::new(OperationKind::Merge).await;
        assert!(run_action(&worktree, &runner, &action, &job).await.unwrap().succeeded);
        let commands = runner.with_argument(&args[0]);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args, args);
        let options = &commands[0].options;
        assert_eq!(options.cwd, bench.repository.path);
        assert_eq!(options.timeout_ms, Some(600_000));
        assert_eq!(options.max_output_bytes, Some(8 * 1024 * 1024));
        assert!(options.cancel.is_some());
        for name in ["GIT_EDITOR", "GIT_SEQUENCE_EDITOR"] {
            assert!(options.env.contains(&(name.to_owned(), ":".into())), "{name}");
        }
        assert_eq!(job.command(), quoted_command(&args));
    }
    assert_eq!(
        quoted_command(&git_args!["merge", "-m", "a \"b\" \\ é"]),
        r#"git "merge" "-m" "a \"b\" \\ é""#
    );
}

#[tokio::test]
async fn the_repository_and_not_the_output_tells_a_conflict_from_a_refusal() {
    // Git's own words about conflicts, without any.
    for text in [
        "CONFLICT (content): x",
        "fix conflicts and then commit",
        "Resolve all conflicts manually",
        "error: could not apply abc",
        "",
    ] {
        for (action, name) in [(merge("default"), "merge"), (rebase(), "rebase")] {
            let bench = Bench::divergent().await;
            let runner = InterferingRunner::answering(bench.repository.runner.clone(), move |args| {
                (args[0] == name).then(|| Err(git_failure(text)))
            });
            let outcome = run_in(&bench.worktree(), &runner, action).await;
            assert_eq!(assert_failed(outcome, FailureReason::Other, FAILED).output, text);
        }
    }
    // Conflicts, without a word about them.
    for (action, message, name) in [
        (merge("default"), CONFLICTED_MERGE, "merge"),
        (merge("squash"), CONFLICTED_MERGE, "merge"),
        (rebase(), CONFLICTED_REBASE, "rebase"),
    ] {
        let bench = Bench::conflicting().await;
        let runner = InterferingRunner::transforming(bench.repository.runner.clone(), move |args, result| {
            if args[0] == name {
                assert!(result.unwrap_err().is_git_command());
                Err(git_failure(""))
            } else {
                result
            }
        });
        let outcome = run_in(&bench.worktree(), &runner, action).await;
        assert_eq!(assert_failed(outcome, FailureReason::Conflict, message).output, "");
        assert_eq!(bench.state().await.status, "UU base.txt");
    }
}

#[tokio::test]
async fn a_stopped_command_that_changed_nothing_and_a_process_that_never_ran() {
    type Fail = fn() -> Error;
    let bench = Bench::divergent().await;
    let before = bench.state().await;
    let runner = |fail: Fail| {
        InterferingRunner::answering(bench.repository.runner.clone(), move |args| {
            (args[0] == "merge").then(|| Err(fail()))
        })
    };
    let worktree = bench.worktree();
    let cases: [(Fail, FailureReason, &str); 2] = [
        (
            || GitError::Timeout.into(),
            FailureReason::Timeout,
            "Git stopped responding. Refresh the repository to see what it had already changed.",
        ),
        (
            || GitError::OutputLimit(OutputStream::Stdout).into(),
            FailureReason::Other,
            "Git was stopped because it printed too much output. Refresh the repository to see what it had already changed.",
        ),
    ];
    for (fail, reason, message) in cases {
        assert_failed(
            run_in(&worktree, &runner(fail), merge("default")).await,
            reason,
            message,
        );
    }
    let spawn = runner(|| GitError::Spawn.into());
    let error = run_in(&worktree, &spawn, merge("default")).await.unwrap_err();
    assert!(error.is_git_spawn());
    assert_eq!(bench.state().await, before);
}

// Cancellation.

#[tokio::test]
async fn an_operation_cancelled_before_git_starts_changes_nothing() {
    for (action, autostash) in [(json!({ "kind": "merge" }), false), (rebase(), true)] {
        let bench = Bench::divergent().await;
        if autostash {
            bench.repository.write("base.txt", "local\n");
        }
        let mut action = action;
        action["autostash"] = json!(autostash);
        let worktree = bench.worktree();
        let action = reviewed(&worktree, action).await;
        let before = bench.state().await;
        let job = Job::new(OperationKind::Merge).await;
        job.handle.cancel.cancel();
        let error = run_action(&worktree, &*bench.repository.runner, &action, &job)
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
        assert_eq!(bench.state().await, before);
    }
}

#[cfg(unix)]
mod hooks {
    use super::super::fixtures::hook;
    use super::*;

    const CANCELLED: &str = "The merge or rebase was cancelled. Refresh the repository to see what Git changed.";
    const ROLLED_BACK: &str = "The changes it had staged were rolled back.";
    const STILL_STAGED: &str =
        "Changes from 'feature' may still be staged, and committing them would not record a merge.";

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        Cancel,
        Timeout,
    }

    /// Runs `changes` until `marker` appears, and stops Git there.
    async fn stop_at(bench: &Bench, marker: &Path, changes: Value, stop: Stop) -> OperationOutcome {
        let worktree = bench.worktree();
        let action = reviewed(&worktree, changes).await;
        let job = Job::new(OperationKind::Merge).await;
        let cancel = job.handle.cancel.clone();
        let mut runner = InterferingRunner::recording(bench.repository.runner.clone());
        if stop == Stop::Timeout {
            let name = match action.kind() {
                MergeRebaseKind::Merge => "merge",
                MergeRebaseKind::Rebase => "rebase",
            };
            runner.deadline = Some((name, 2_000));
        }
        let (outcome, ()) = tokio::join!(run_action(&worktree, &runner, &action, &job), async {
            appears(marker).await;
            if stop == Stop::Cancel {
                cancel.cancel();
            }
        });
        outcome.unwrap()
    }

    /// Stops Git in a hook that runs `script` first and then does not end by itself.
    async fn stop_in_hook(bench: &Bench, name: &str, script: &str, changes: Value, stop: Stop) -> OperationOutcome {
        let marker = bench.repository.sibling("reached");
        let script = format!("{script}\ntouch '{}'\nexec sleep 30", marker.display());
        hook(&bench.repository, name, &script);
        let outcome = stop_at(bench, &marker, changes, stop).await;
        std::fs::remove_file(bench.repository.git_dir().join("hooks").join(name)).unwrap();
        std::fs::remove_file(marker).unwrap();
        outcome
    }

    /// Git records `MERGE_HEAD` only after the `pre-merge-commit` hook, and runs `post-merge` for a
    /// squash. The hook stops while the other branch's changes are staged.
    const MERGES: [(&str, &str); 3] = [
        ("default", "pre-merge-commit"),
        ("no-ff", "pre-merge-commit"),
        ("squash", "post-merge"),
    ];

    #[tokio::test]
    async fn a_merge_stopped_midway_leaves_the_repository_as_it_was() {
        for (stop, reason, summary) in [
            (Stop::Cancel, FailureReason::Cancelled, "The merge was cancelled."),
            (Stop::Timeout, FailureReason::Timeout, "Git stopped responding."),
        ] {
            for (mode, hook_name) in MERGES {
                let bench = Bench::conflicting().await;
                // A merge that adds, changes and deletes.
                bench.repository.git(&["checkout", "--quiet", "feature"]).await;
                bench
                    .repository
                    .git(&["checkout", "--quiet", "main", "--", "base.txt"])
                    .await;
                bench.repository.git(&["rm", "--quiet", "other.txt"]).await;
                bench.repository.commit_file("added.txt", "added\n", "more").await;
                bench.repository.git(&["checkout", "--quiet", "main"]).await;
                bench.repository.write(".git/info/exclude", "ignored.txt\n");
                bench.repository.write("ignored.txt", "ignored\n");
                bench.repository.write("stashed.txt", "older work\n");
                bench
                    .repository
                    .git(&["stash", "push", "--quiet", "--include-untracked"])
                    .await;
                let before = bench.state().await;
                let outcome = stop_in_hook(
                    &bench,
                    hook_name,
                    "[ -f added.txt ] && [ ! -f other.txt ] || exit 1",
                    merge(mode),
                    stop,
                )
                .await;
                let outcome = assert_failed(Ok(outcome), reason, &format!("{summary} {ROLLED_BACK}"));
                assert_eq!(outcome.output, ROLLED_BACK);
                assert_eq!(bench.state().await, before, "{mode}");
                assert_eq!(bench.repository.read("base.txt"), "main\n");
                assert_eq!(bench.repository.read("other.txt"), "other\n");
                assert_eq!(bench.repository.read("ignored.txt"), "ignored\n");
                assert!(!bench.repository.path.join("added.txt").exists());
                // Nothing is in the way of doing it again.
                assert!(bench.run(merge(mode)).await.unwrap().succeeded);
            }
        }
    }

    #[tokio::test]
    async fn a_stopped_merge_gives_the_saved_changes_back() {
        for (mode, hook_name) in MERGES {
            let bench = Bench::divergent().await;
            edit(&bench.repository, "base.txt").await;
            let before = bench.state().await;
            let outcome = stop_in_hook(&bench, hook_name, "", stashing(merge(mode)), Stop::Cancel).await;
            assert_failed(
                Ok(outcome),
                FailureReason::Cancelled,
                &format!("The merge was cancelled. {ROLLED_BACK}"),
            );
            assert_eq!(bench.state().await, before);
            assert_edited(&bench.repository, "base.txt").await;
            assert!(!bench.worktree().recovery().await.copies[0].pending);
        }
    }

    /// Edits another program makes while Git works.
    #[tokio::test]
    async fn a_rollback_keeps_edits_the_merge_did_not_touch() {
        let bench = Bench::divergent().await;
        let script = "echo edited >> main.txt\necho new > new.txt";
        let outcome = stop_in_hook(&bench, "pre-merge-commit", script, merge("default"), Stop::Cancel).await;
        assert_failed(
            Ok(outcome),
            FailureReason::Cancelled,
            &format!("The merge was cancelled. {ROLLED_BACK}"),
        );
        let state = bench.state().await;
        assert_eq!(
            (&state.head, state.status.as_str()),
            (&bench.before, " M main.txt\n?? new.txt")
        );
        assert_eq!(bench.repository.read("main.txt"), "main\nedited\n");
        assert_eq!(bench.repository.read("new.txt"), "new\n");
    }

    #[tokio::test]
    async fn a_merge_is_not_rolled_back_over_edits_or_other_staged_changes() {
        for (script, why, status) in [
            (
                "echo edited >> feature.txt",
                "The merge could not be rolled back.",
                "AM feature.txt",
            ),
            (
                "echo new > new.txt; git add new.txt",
                "The staged changes are not only those of the merge, so it was not rolled back.",
                "A  feature.txt\nA  new.txt",
            ),
            (
                "echo edited >> feature.txt; git add feature.txt",
                "The staged changes are not only those of the merge, so it was not rolled back.",
                "A  feature.txt",
            ),
        ] {
            let bench = Bench::divergent().await;
            let outcome = stop_in_hook(&bench, "pre-merge-commit", script, merge("default"), Stop::Cancel).await;
            let state = format!("{why} {STILL_STAGED}");
            let outcome = assert_failed(
                Ok(outcome),
                FailureReason::Cancelled,
                &format!("The merge was cancelled. {state}"),
            );
            // The registry cuts a long message; the output has all of it.
            assert!(outcome.output.starts_with(&state), "{}", outcome.output);
            let after = bench.state().await;
            assert_eq!((&after.head, after.status.as_str()), (&bench.before, status));
            if script.contains("edited") {
                assert_eq!(bench.repository.read("feature.txt"), "feature\nedited\n");
            }
        }
    }

    /// Git writes the index of a fast-forward before it moves the branch.
    #[tokio::test]
    async fn a_refused_fast_forward_is_rolled_back_unless_something_was_staged_before() {
        let refuse = "[ \"$1\" = prepared ] && grep -q refs/heads/main && { echo 'hook says no' >&2; exit 1; }\nexit 0";
        let failed = "Git could not complete the merge. Its output is shown below.";
        let bench = Bench::linear().await;
        let before = bench.state().await;
        hook(&bench.repository, "reference-transaction", refuse);
        let outcome = assert_failed(
            bench.run(merge("default")).await,
            FailureReason::Other,
            &format!("{failed} {ROLLED_BACK}"),
        );
        assert!(outcome.output.contains("hook says no"), "{}", outcome.output);
        assert_eq!(bench.state().await, before);

        // Another program stages a file after the changes were checked.
        let path = bench.repository.path.clone();
        let runner = InterferingRunner::after(bench.repository.runner.clone(), move |args| {
            if args == git_args!["rev-parse", "--verify", "HEAD"].as_slice() && !path.join("late.txt").exists() {
                std::fs::write(path.join("late.txt"), "late\n").unwrap();
                let added = std::process::Command::new("git")
                    .args(["add", "late.txt"])
                    .current_dir(&path)
                    .status();
                assert!(added.unwrap().success());
            }
        });
        assert_failed(
            run_in(&bench.worktree(), &runner, merge("default")).await,
            FailureReason::Other,
            &format!(
                "{failed} Changes were already staged before the merge, so it was not rolled back. {STILL_STAGED}"
            ),
        );
        let after = bench.state().await;
        assert_eq!(
            (&after.head, after.status.as_str()),
            (&bench.before, "A  feature.txt\nA  late.txt")
        );
        assert_eq!(bench.repository.read("late.txt"), "late\n");
    }

    /// `aaa.txt` is on disk and the filter of `zzz.txt` hangs, before Git has written the index.
    async fn slow_checkout() -> (Bench, PathBuf) {
        let bench = Bench::divergent().await;
        bench.repository.git(&["checkout", "--quiet", "feature"]).await;
        bench.repository.commit_file("aaa.txt", "aaa\n", "aaa").await;
        bench.repository.commit_file("zzz.txt", "zzz\n", "zzz").await;
        bench.repository.git(&["checkout", "--quiet", "main"]).await;
        let marker = bench.repository.sibling("reached");
        let smudge = format!("sh -c 'touch \"{}\"; exec sleep 30'", marker.display());
        bench.repository.git(&["config", "filter.slow.smudge", &smudge]).await;
        bench.repository.write(".git/info/attributes", "zzz.txt filter=slow\n");
        (bench, marker)
    }

    /// Files Git wrote before its index are not staged and cannot be told from the user's with
    /// certainty, so they stay and the message names them.
    #[tokio::test]
    async fn a_merge_stopped_while_writing_files_says_what_may_remain() {
        let (bench, marker) = slow_checkout().await;
        let before = bench.state().await;
        let outcome = stop_at(&bench, &marker, merge("default"), Stop::Cancel).await;
        assert_failed(
            Ok(outcome),
            FailureReason::Cancelled,
            "The merge was cancelled. It stopped while Git was writing files. What it wrote from 'feature' is left in \
             the working folder: 'aaa.txt', 'feature.txt'. Discard this in Local Changes before you merge again.",
        );
        let state = bench.state().await;
        assert_eq!(
            (&state.head, &state.index, state.pending),
            (&before.head, &before.index, None)
        );
        assert!(state.status.contains("?? aaa.txt"), "{}", state.status);
    }

    #[tokio::test]
    async fn a_rebase_stopped_at_any_moment_can_be_aborted() {
        for (name, pending) in [
            ("pre-rebase", None),
            ("post-checkout", Some(Pending::Rebase)),
            ("prepare-commit-msg", Some(Pending::Rebase)),
            ("post-rewrite", Some(Pending::Rebase)),
        ] {
            for stop in [Stop::Cancel, Stop::Timeout] {
                let bench = Bench::divergent().await;
                let before = bench.state().await;
                let outcome = stop_in_hook(&bench, name, "", rebase(), stop).await;
                assert!(!outcome.succeeded);
                if stop == Stop::Cancel {
                    assert_failed(Ok(outcome), FailureReason::Cancelled, CANCELLED);
                }
                let state = bench.state().await;
                assert_eq!(state.pending, pending, "{name}");
                if pending.is_some() {
                    bench.worktree().recover(Action::Abort).await.unwrap();
                }
                assert_eq!(bench.state().await, before, "{name}");
            }
        }
        let (bench, marker) = slow_checkout().await;
        let before = bench.state().await;
        stop_at(&bench, &marker, rebase(), Stop::Cancel).await;
        assert_eq!(bench.state().await.pending, Some(Pending::Rebase));
        bench.repository.git(&["config", "filter.slow.smudge", "cat"]).await;
        bench.worktree().recover(Action::Abort).await.unwrap();
        let after = bench.state().await;
        assert_eq!(
            (&after.head, &after.branches, &after.index),
            (&before.head, &before.branches, &before.index)
        );
        // Git's own abort leaves new files it had written before it was stopped.
        assert!(
            !after.status.contains(" M ") && !after.status.contains(" D "),
            "{}",
            after.status
        );
    }

    #[tokio::test]
    async fn a_stopped_rebase_leaves_saved_changes_in_recovery() {
        let bench = Bench::divergent().await;
        edit(&bench.repository, "base.txt").await;
        let outcome = stop_in_hook(&bench, "prepare-commit-msg", "", stashing(rebase()), Stop::Cancel).await;
        assert_failed(
            Ok(outcome),
            FailureReason::Cancelled,
            &format!("{CANCELLED} The saved changes are available in Recovery."),
        );
        assert!(bench.worktree().recovery().await.copies[0].pending);
        bench.worktree().recover(Action::Abort).await.unwrap();
        assert_eq!(bench.repository.head().await, bench.before);
        assert_edited(&bench.repository, "base.txt").await;
    }

    #[tokio::test]
    async fn a_hook_that_refuses_and_prints_conflict_is_a_refusal() {
        let words = "echo 'CONFLICT: could not apply, fix conflicts' >&2\nexit 1";
        for (name, action) in [
            ("pre-merge-commit", merge("default")),
            ("pre-rebase", rebase()),
            ("prepare-commit-msg", rebase()),
        ] {
            let bench = Bench::divergent().await;
            hook(&bench.repository, name, words);
            let outcome = assert_failed(bench.run(action).await, FailureReason::Other, FAILED);
            assert!(
                outcome.output.contains("CONFLICT: could not apply"),
                "{}",
                outcome.output
            );
            assert_eq!(bench.repository.git(&["ls-files", "--unmerged"]).await, "");
        }
    }

    /// The runner sets `LC_ALL=C`; a wrapper in Git's place puts another language back.
    #[tokio::test]
    async fn a_conflict_reported_in_another_language_is_a_conflict() {
        use crate::git::{GitRunner, GitRunnerOptions};
        // Git speaks German only where its translation and the locale are installed.
        let locales = std::process::Command::new("locale").arg("-a").output();
        let german = Path::new("/usr/share/locale/de/LC_MESSAGES/git.mo").exists()
            && locales.is_ok_and(|locales| {
                String::from_utf8_lossy(&locales.stdout)
                    .lines()
                    .any(|name| name.eq_ignore_ascii_case("de_DE.utf8"))
            });
        for (action, message) in [(merge("default"), CONFLICTED_MERGE), (rebase(), CONFLICTED_REBASE)] {
            let bench = Bench::conflicting().await;
            hook(
                &bench.repository,
                "translated-git",
                "LC_ALL=de_DE.UTF-8 LANGUAGE=de exec git \"$@\"",
            );
            let path = bench.repository.git_dir().join("hooks/translated-git");
            let translated = GitRunner::new(GitRunnerOptions {
                executable: Some(path.to_str().unwrap().to_owned()),
                environment: Some(crate::testing::isolated_environment()),
                ..GitRunnerOptions::default()
            });
            let outcome = run_in(&bench.worktree(), &translated, action).await;
            let outcome = assert_failed(outcome, FailureReason::Conflict, message);
            if german {
                assert!(outcome.output.contains("KONFLIKT"), "{}", outcome.output);
            }
        }
    }

    #[tokio::test]
    async fn a_hook_that_refuses_the_merge_commit_leaves_the_merge_pending() {
        for name in ["pre-merge-commit", "commit-msg", "prepare-commit-msg"] {
            let bench = Bench::divergent().await;
            hook(&bench.repository, name, "echo 'hook says no' >&2\nexit 1");
            let outcome = assert_failed(
                bench.run(json!({ "kind": "merge" })).await,
                FailureReason::Other,
                FAILED,
            );
            assert!(outcome.output.contains("hook says no"), "{name}: {}", outcome.output);
            let state = bench.state().await;
            assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.before));
            assert_eq!(
                (state.status.as_str(), state.pending),
                ("A  feature.txt", Some(Pending::Merge))
            );
        }
    }

    #[tokio::test]
    async fn a_hook_that_refuses_the_rebase_leaves_everything_in_place() {
        let bench = Bench::divergent().await;
        hook(&bench.repository, "pre-rebase", "echo 'hook says no' >&2\nexit 1");
        let before = bench.state().await;
        let outcome = assert_failed(bench.run(rebase()).await, FailureReason::Other, FAILED);
        assert!(outcome.output.contains("hook says no"), "{}", outcome.output);
        assert_eq!(bench.state().await, before);
    }

    #[tokio::test]
    async fn a_failing_hook_gives_the_saved_changes_back() {
        let bench = Bench::divergent().await;
        edit(&bench.repository, "base.txt").await;
        let before = bench.state().await;
        hook(&bench.repository, "pre-rebase", "exit 1");
        assert_failed(bench.run(stashing(rebase())).await, FailureReason::Other, FAILED);
        assert_eq!(bench.state().await, before);
        assert_edited(&bench.repository, "base.txt").await;
        assert!(!bench.worktree().recovery().await.copies[0].pending);
    }

    /// Something else changed a file meanwhile, so the changes are not put on top of that.
    #[tokio::test]
    async fn a_failing_hook_that_changed_a_file_leaves_the_saved_changes_in_recovery() {
        let bench = Bench::divergent().await;
        edit(&bench.repository, "base.txt").await;
        hook(&bench.repository, "pre-rebase", "echo formatted > base.txt\nexit 1");
        assert_failed(
            bench.run(stashing(rebase())).await,
            FailureReason::Other,
            &format!("{FAILED} The saved changes are available in Recovery."),
        );
        let state = bench.state().await;
        assert_eq!(
            (&state.head, state.status.as_str(), state.pending),
            (&bench.before, " M base.txt", None)
        );
        assert_eq!(bench.repository.read("base.txt"), "formatted\n");
        assert!(bench.worktree().recovery().await.copies[0].pending);
    }

    /// Git ignores the status of the hooks it runs once a merge or rebase is done, so a completed
    /// operation is never reported as failed because of one.
    #[tokio::test]
    async fn a_hook_that_fails_after_the_work_does_not_fail_the_operation() {
        let failing = "echo ran >> \"$(git rev-parse --git-dir)/ran\"\nexit 1";
        for name in ["post-merge", "post-commit", "post-checkout", "post-rewrite"] {
            for (action, message) in [
                (merge("default"), "Merged 'feature' into 'main'."),
                (rebase(), "Rebased 'main' on 'feature'."),
            ] {
                for fast_forward in [false, true] {
                    let bench = if fast_forward {
                        Bench::linear().await
                    } else {
                        Bench::divergent().await
                    };
                    hook(&bench.repository, name, failing);
                    let is_merge = action["kind"] == json!("merge");
                    assert_succeeded(bench.run(action.clone()).await, message);
                    let state = bench.state().await;
                    assert_eq!((state.branch.as_deref(), state.status.as_str()), (Some("main"), ""));
                    assert_eq!(state.pending, None);
                    if fast_forward {
                        assert_eq!(state.head, bench.source);
                    } else if is_merge {
                        assert_eq!(bench.parents().await, format!("{} {}", bench.before, bench.source));
                    } else {
                        assert_eq!(bench.parents().await, bench.source);
                    }
                    // The case means nothing unless the hook ran.
                    let expected = match name {
                        "post-merge" => is_merge,
                        "post-checkout" => !is_merge,
                        _ => !is_merge && !fast_forward,
                    };
                    let ran = bench.repository.git_dir().join("ran").exists();
                    assert!(
                        ran || !expected,
                        "{name} did not run (merge: {is_merge}, fast-forward: {fast_forward})"
                    );
                }
            }
        }
    }
}

// Previews.

async fn preview(bench: &Bench, kind: &str, source: &str) -> Result<RepositoryMergeRebasePreview> {
    let request: RepositoryMergeRebasePreviewRequest = serde_json::from_value(json!({
        "id": repository_id(), "kind": kind, "sourceFullName": source
    }))
    .unwrap();
    assert!(request.validate().is_ok());
    sample("repositoryMergeRebasePreviewRequestSchema", &request);
    let context = bench.worktree().context().await;
    let preview = read_merge_rebase_preview(&*bench.repository.runner, &context, &request).await?;
    sample("repositoryMergeRebasePreviewSchema", &preview);
    Ok(preview)
}

#[tokio::test]
async fn previews_conflicts_without_moving_refs_or_the_index_and_binds_the_reviewed_source() {
    let bench = Bench::conflicting().await;
    let before = bench.state().await;
    let merged = preview(&bench, "merge", "refs/heads/feature").await.unwrap();
    assert_eq!(merged.state, IntegrationPreviewState::Conflicts);
    assert_eq!(merged.message, "Merge will cause conflicts.");
    assert_eq!(merged.source_commit_id, bench.source);
    let rebased = preview(&bench, "rebase", "refs/heads/feature").await.unwrap();
    assert_eq!(rebased.state, IntegrationPreviewState::Conflicts);
    assert_eq!(rebased.snapshot, merged.snapshot);
    assert_eq!(bench.state().await, before);
    // The source of the request is not the reviewed one.
    assert_stale(
        bench
            .run(json!({ "kind": "merge", "sourceCommitId": bench.before, "snapshot": merged.snapshot }))
            .await,
    );
    assert_eq!(bench.state().await, before);
    // The reviewed one goes through.
    let reviewed = json!({ "kind": "merge", "sourceCommitId": bench.source, "snapshot": merged.snapshot });
    assert_failed(bench.run(reviewed).await, FailureReason::Conflict, CONFLICTED_MERGE);

    let pending = preview(&bench, "merge", "refs/heads/feature").await.unwrap();
    assert_eq!(pending.state, IntegrationPreviewState::Unknown);
    assert_eq!(
        pending.message,
        "Finish the current Git operation before starting another."
    );
}

#[tokio::test]
async fn previews_a_clean_integration_and_refuses_an_unknown_source() {
    let bench = Bench::divergent().await;
    for (kind, message) in [
        ("merge", "Merge can be done without conflicts."),
        ("rebase", "Rebase can be done without conflicts."),
    ] {
        let clean = preview(&bench, kind, "refs/heads/feature").await.unwrap();
        assert_eq!(
            (clean.state, clean.message.as_str()),
            (IntegrationPreviewState::Clean, message)
        );
    }
    let error = preview(&bench, "merge", "refs/heads/missing").await.unwrap_err();
    assert!(error.downcast_ref::<MergeRebaseRequestError>().is_some());
    bench
        .repository
        .git(&["checkout", "--quiet", "--orphan", "empty"])
        .await;
    let unborn = preview(&bench, "merge", "refs/heads/feature").await.unwrap();
    assert_eq!(unborn.state, IntegrationPreviewState::Unknown);
}

// Requests.

#[test]
fn validates_requests_like_the_contract() {
    fn accepted(value: Value) -> bool {
        serde_json::from_value::<RepositoryMergeRebaseRequest>(value).is_ok_and(|request| request.validate().is_ok())
    }
    let request = |changes: Value| {
        let mut action = json!({
            "kind": "merge", "sourceFullName": "refs/heads/topic", "snapshot": "c".repeat(64), "autostash": false
        });
        for (name, value) in changes.as_object().unwrap() {
            action[name.as_str()] = value.clone();
        }
        json!({ "id": repository_id(), "action": action })
    };
    let long = |length: usize| format!("refs/heads/{}", "a".repeat(length - 11));
    for changes in [
        json!({}),
        json!({ "kind": "rebase" }),
        json!({ "mode": "no-ff" }),
        json!({ "sourceFullName": "refs/remotes/origin/a b" }),
        json!({ "sourceFullName": "refs/tags/v1", "sourceCommitId": "b".repeat(64) }),
        json!({ "sourceFullName": long(32_768) }),
        json!({ "autostash": true, "changesSnapshot": "d".repeat(64) }),
        json!({ "changesSnapshot": "d".repeat(64) }),
    ] {
        assert!(accepted(request(changes.clone())), "{changes}");
        sample("repositoryMergeRebaseRequestSchema", &request(changes));
    }
    for changes in [
        json!({ "kind": "rebase", "mode": "no-ff" }),
        json!({ "kind": "cherry-pick" }),
        json!({ "mode": "ff-only" }),
        json!({ "mode": null }),
        json!({ "sourceFullName": "HEAD; echo danger" }),
        json!({ "sourceFullName": "refs/stash" }),
        json!({ "sourceFullName": "" }),
        json!({ "sourceFullName": "refs/heads/a\nb" }),
        json!({ "sourceFullName": "refs/heads/a\u{7f}" }),
        json!({ "sourceFullName": long(32_769) }),
        json!({ "sourceCommitId": "abc" }),
        json!({ "sourceCommitId": null }),
        json!({ "snapshot": "c".repeat(63) }),
        json!({ "autostash": true }),
        json!({ "autostash": true, "changesSnapshot": "d" }),
        json!({ "args": ["--hard"] }),
    ] {
        assert!(!accepted(request(changes.clone())), "{changes}");
    }
    let mut unknown = request(json!({}));
    unknown["id"] = json!("repo-1");
    assert!(!accepted(unknown));

    let preview = |source: &str, kind: &str| {
        serde_json::from_value::<RepositoryMergeRebasePreviewRequest>(
            json!({ "id": repository_id(), "kind": kind, "sourceFullName": source }),
        )
        .is_ok_and(|request| request.validate().is_ok())
    };
    assert!(preview("refs/heads/topic", "merge"));
    assert!(!preview("HEAD; echo danger", "merge"));
    assert!(!preview("refs/heads/topic", "revert"));
}

#[test]
fn the_operation_can_run_on_any_thread() {
    fn is_send<T: Send>(value: T) -> T {
        value
    }
    #[allow(dead_code)]
    fn check(
        runner: Arc<dyn GitRun>,
        input: ReferenceContextInput,
        action: RepositoryMergeRebaseAction,
        handle: OperationHandle,
    ) {
        drop(is_send(async move {
            run_merge_rebase(&*runner, &input, &action, &handle).await
        }));
    }
}

/// `base.txt` conflicts, and the way it was resolved once is recorded.
async fn resolved_before() -> Bench {
    let bench = Bench::conflicting().await;
    let repository = &bench.repository;
    repository.git(&["config", "rerere.enabled", "true"]).await;
    repository.git(&["config", "rerere.autoUpdate", "true"]).await;
    assert!(repository.try_git(&["merge", "feature"]).await.is_err());
    repository.write("base.txt", "both\n");
    repository.git(&["add", "base.txt"]).await;
    repository.git(&["commit", "--quiet", "--message", "merged"]).await;
    repository.git(&["reset", "--quiet", "--hard", &bench.before]).await;
    bench
}

#[tokio::test]
async fn a_stop_at_conflicts_git_resolved_itself_says_so() {
    for (change, message) in [
        (
            merge("default"),
            "Merge stopped. Git resolved and staged the conflicts as they were resolved before. Review them in Local \
             Changes, then continue or abort from Recovery.",
        ),
        (
            rebase(),
            "Rebase stopped. Git resolved and staged the conflicts as they were resolved before. Review them in Local \
             Changes, then continue or abort from Recovery.",
        ),
    ] {
        let bench = resolved_before().await;
        let outcome = assert_failed(bench.run(change).await, FailureReason::Conflict, message);
        assert!(outcome.output.contains("base.txt"), "{}", outcome.output);
        assert_eq!(bench.state().await.status, "M  base.txt");
        bench.worktree().recover(Action::Continue).await.unwrap();
        assert_eq!(bench.repository.read("base.txt"), "both\n");
        assert_eq!(bench.state().await.pending, None);
    }
}

/// A hook that refuses the merge commit stops at a merge without conflicts.
#[cfg(unix)]
#[tokio::test]
async fn a_merge_without_conflicts_is_not_said_to_have_had_any() {
    let bench = resolved_before().await;
    bench
        .repository
        .git(&["checkout", "--quiet", "-b", "other", "main~1"])
        .await;
    bench.repository.commit_file("more.txt", "more\n", "more").await;
    bench.repository.git(&["checkout", "--quiet", "main"]).await;
    bench
        .repository
        .git(&["branch", "--quiet", "--force", "feature", "other"])
        .await;
    super::fixtures::hook(&bench.repository, "commit-msg", "exit 1");
    let outcome = bench.run(merge("default")).await.unwrap();
    assert!(!outcome.succeeded);
    assert_eq!(
        outcome.failure_reason,
        Some(FailureReason::Other),
        "{}",
        outcome.message
    );
}

/// `HEAD` merges two branches at once, and doing that again fails at the first. Git then resets hard.
async fn conflicting_octopus(repository: &TempRepo) -> String {
    repository.commit_file("marked.txt", "committed\n", "marked").await;
    let base = repository.commit_file("shared.txt", "base\n", "base").await;
    for (branch, path) in [("one", "shared.txt"), ("two", "two.txt")] {
        repository.git(&["checkout", "--quiet", "-b", branch, &base]).await;
        repository.commit_file(path, format!("{branch}\n"), branch).await;
    }
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("shared.txt", "main\n", "main").await;
    let octopus = repository
        .git(&[
            "commit-tree",
            "-m",
            "octopus",
            "-p",
            "HEAD",
            "-p",
            "one",
            "-p",
            "two",
            "HEAD^{tree}",
        ])
        .await;
    repository.git(&["reset", "--quiet", "--hard", &octopus]).await;
    repository
        .git(&["update-index", "--assume-unchanged", "marked.txt"])
        .await;
    repository.write("marked.txt", "mine\n");
    base
}

#[tokio::test]
async fn a_rebase_that_merges_several_branches_again_keeps_edits_git_was_told_to_ignore() {
    let repository = TempRepo::init().await;
    let base = conflicting_octopus(&repository).await;
    repository.git(&["config", "rebase.rebaseMerges", "true"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature", &base]).await;
    let source = repository.commit_file("feature.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let before = repository.head().await;
    let bench = Bench {
        repository,
        source,
        before,
    };
    let outcome = bench.run(rebase()).await.unwrap();
    assert!(!outcome.succeeded);
    assert!(outcome.output.contains("octopus"), "{}", outcome.output);
    assert_eq!(bench.repository.read("marked.txt"), "mine\n");
    bench.worktree().recover(Action::Abort).await.unwrap();
    assert_eq!(bench.repository.read("marked.txt"), "mine\n");
    assert_eq!(bench.state().await.head, bench.before);
}
