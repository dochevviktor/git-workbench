use serde_json::json;

use super::*;
use crate::dto::OperationKind;
use crate::repositories::merge_rebase::fixtures::{repository_id, GitState, InterferingRunner, Job, Worktree};
use crate::repositories::network::fixtures::Fixture;
use crate::repositories::pending_operation::RepositoryCommitPendingOperation as Pending;
use crate::repositories::recovery::RepositoryRecoveryAction as Recovery;
use crate::testing::contract::sample;
use crate::testing::TempRepo;
use RepositoryLeanActionKind::{Finish, Start, Sync};

const SYNCHRONIZED: &str = "Branch synchronized. Remote refs were not changed; review any push separately.";
const FINISHED: &str = "Branch finished into the base. The topic branch was retained.";

/// `main` with one commit.
struct Bench {
    repository: TempRepo,
    initial: String,
}

impl Bench {
    async fn new() -> Self {
        let repository = TempRepo::init().await;
        let initial = repository.commit_file("file.txt", "initial", "initial").await;
        Self { repository, initial }
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    /// Commits `content`, which is also the subject.
    async fn commit(&self, file: &str, content: &str) -> String {
        self.repository.commit_file(file, content, content).await
    }

    fn worktree(&self) -> Worktree<'_> {
        Worktree::main(&self.repository)
    }

    async fn state(&self) -> GitState {
        self.worktree().state().await
    }

    async fn branch(&self) -> String {
        self.git(&["symbolic-ref", "--short", "HEAD"]).await
    }

    async fn context(&self) -> RepositoryLeanContext {
        context_in(&self.worktree(), Some("main")).await
    }

    async fn apply(&self, kind: RepositoryLeanActionKind, name: Option<&str>) -> OperationOutcome {
        let action = self.reviewed(kind, name).await;
        self.run(&*self.repository.runner, &action).await.unwrap()
    }

    async fn reviewed(&self, kind: RepositoryLeanActionKind, name: Option<&str>) -> RepositoryLeanAction {
        request(kind, name, &self.context().await.snapshot)
    }

    async fn run(&self, runner: &dyn GitRun, action: &RepositoryLeanAction) -> Result<OperationOutcome> {
        let job = Job::new(OperationKind::LeanBranching).await;
        let result = run_lean_action(runner, &input(&self.worktree()), action, &job.handle).await;
        if let Ok(outcome) = &result {
            job.finish(outcome.clone()).await;
        }
        result
    }

    /// A branch `topic` with one commit, checked out.
    async fn topic(&self) -> String {
        assert!(self.apply(Start, Some("topic")).await.succeeded);
        self.commit("topic.txt", "topic").await
    }
}

fn input(worktree: &Worktree<'_>) -> LeanInput {
    LeanInput {
        repository_id: repository_id(),
        cwd: worktree.cwd.clone(),
        git_dir: worktree.git_dir.clone(),
        worktree_path: worktree.cwd.clone(),
    }
}

async fn context_in(worktree: &Worktree<'_>, base: Option<&str>) -> RepositoryLeanContext {
    let context = read_lean_context(&*worktree.repository.runner, &input(worktree), base)
        .await
        .unwrap();
    sample("repositoryLeanContextSchema", &context);
    context
}

fn request(kind: RepositoryLeanActionKind, name: Option<&str>, snapshot: &str) -> RepositoryLeanAction {
    let action = RepositoryLeanAction {
        id: repository_id(),
        kind,
        base: "main".to_owned(),
        name: name.map(str::to_owned),
        snapshot: snapshot.to_owned(),
    };
    assert!(action.validate().is_ok());
    sample("repositoryLeanActionSchema", &action);
    action
}

#[track_caller]
fn assert_stale(result: Result<OperationOutcome>) {
    let error = result.unwrap_err();
    assert!(
        error.downcast_ref::<StaleReferenceSnapshotError>().is_some(),
        "{error:?}"
    );
}

#[track_caller]
fn assert_reason(reason: &Option<String>, part: &str) {
    assert!(
        reason.as_deref().is_some_and(|reason| reason.contains(part)),
        "{reason:?}"
    );
}

#[tokio::test]
async fn starts_without_git_flow_retains_the_topic_fast_forwards_one_commit_and_merges_multiple_commits() {
    let bench = Bench::new().await;
    assert_reason(&bench.context().await.finish_reason, "itself");
    let started = bench.apply(Start, Some("topic/one")).await;
    assert!(started.succeeded);
    assert_eq!(bench.branch().await, "topic/one");
    let tip = bench.commit("one.txt", "one").await;
    let finished = bench.apply(Finish, None).await;
    assert!(finished.succeeded);
    assert_eq!(finished.message, FINISHED);
    assert_eq!(bench.branch().await, "main");
    assert_eq!(bench.repository.head().await, tip);
    assert_eq!(bench.git(&["rev-parse", "topic/one"]).await, tip);

    assert!(bench.apply(Start, Some("topic/two")).await.succeeded);
    bench.commit("two.txt", "two").await;
    let topic = bench.commit("three.txt", "three").await;
    assert_eq!(bench.context().await.commit_count, 2);
    assert!(bench.apply(Finish, None).await.succeeded);
    assert_eq!(bench.branch().await, "main");
    assert_eq!(
        bench.git(&["show", "-s", "--format=%P"]).await,
        format!("{tip} {topic}")
    );
    assert_eq!(
        bench.git(&["show", "-s", "--format=%s"]).await,
        "Merge branch 'topic/two'"
    );
    assert_eq!(bench.git(&["rev-parse", "topic/two"]).await, topic);
    let state = bench.state().await;
    assert_eq!(
        (state.status.as_str(), state.stashes.as_str(), state.pending),
        ("", "", None)
    );
}

#[tokio::test]
async fn starts_at_the_newer_upstream_and_rejects_stale_fetched_refs_without_checkout() {
    let bench = Bench::new().await;
    bench.git(&["branch", "upstream"]).await;
    bench.git(&["branch", "--set-upstream-to=upstream", "main"]).await;
    bench.git(&["checkout", "-q", "upstream"]).await;
    let newer = bench.commit("new.txt", "new").await;
    bench.git(&["checkout", "-q", "main"]).await;
    let before = bench.context().await;
    assert_eq!(before.start_target.as_deref(), Some(newer.as_str()));
    assert_eq!(before.base_target.as_deref(), Some(bench.initial.as_str()));
    assert_eq!(before.upstream.as_deref(), Some("refs/heads/upstream"));
    bench.git(&["update-ref", "refs/heads/upstream", &bench.initial]).await;
    let stale = request(Start, Some("stale"), &before.snapshot);
    assert_stale(bench.run(&*bench.repository.runner, &stale).await);
    assert_eq!(bench.branch().await, "main");
    assert_eq!(bench.git(&["branch", "--list", "stale"]).await, "");
    bench.git(&["update-ref", "refs/heads/upstream", &newer]).await;
    assert!(bench.apply(Start, Some("topic")).await.succeeded);
    assert_eq!(bench.branch().await, "topic");
    assert_eq!(bench.repository.head().await, newer);
    // The new branch does not track the base's upstream.
    assert_eq!(bench.context().await.upstream, None);
    assert_reason(&bench.context().await.finish_reason, "upstream");
}

#[tokio::test]
async fn syncs_upstream_and_base_without_moving_tracking_refs_or_configured_dependent_branches() {
    let bench = Bench::new().await;
    bench.git(&["branch", "upstream"]).await;
    let old = bench.topic().await;
    bench.git(&["branch", "dependent"]).await;
    bench.git(&["config", "rebase.updateRefs", "true"]).await;
    bench.git(&["branch", "--set-upstream-to=upstream", "topic"]).await;
    bench.git(&["checkout", "-q", "upstream"]).await;
    let upstream = bench.commit("upstream.txt", "upstream").await;
    bench.git(&["checkout", "-q", "main"]).await;
    let base = bench.commit("base.txt", "base").await;
    bench.git(&["checkout", "-q", "topic"]).await;
    let synced = bench.apply(Sync, None).await;
    assert!(synced.succeeded);
    assert_eq!(synced.message, SYNCHRONIZED);
    assert_eq!(bench.git(&["merge-base", "main", "topic"]).await, base);
    assert_eq!(bench.git(&["rev-parse", "main"]).await, base);
    assert_eq!(bench.git(&["rev-parse", "upstream"]).await, upstream);
    assert_eq!(bench.git(&["rev-parse", "dependent"]).await, old);
    assert_eq!(bench.git(&["show", "HEAD:upstream.txt"]).await, "upstream");
    assert_eq!(bench.git(&["show", "HEAD:topic.txt"]).await, "topic");
    let state = bench.state().await;
    assert_eq!(
        (state.branch.as_deref(), state.status.as_str(), state.pending),
        (Some("topic"), "", None)
    );
    assert!(bench.apply(Finish, None).await.succeeded);
}

#[tokio::test]
async fn a_sync_that_is_already_up_to_date_runs_no_rebase() {
    let bench = Bench::new().await;
    bench.topic().await;
    let before = bench.state().await;
    let runner = InterferingRunner::recording(bench.repository.runner.clone());
    let action = bench.reviewed(Sync, None).await;
    let outcome = bench.run(&runner, &action).await.unwrap();
    assert!(outcome.succeeded);
    assert_eq!(outcome.message, SYNCHRONIZED);
    assert!(runner.with_argument("rebase").is_empty());
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn replays_plainly_whatever_the_rebase_configuration_says() {
    let bench = Bench::new().await;
    bench.topic().await;
    bench.commit("topic.txt", "fixup! topic").await;
    bench.git(&["checkout", "-q", "main"]).await;
    let base = bench.commit("base.txt", "base").await;
    bench.git(&["checkout", "-q", "topic"]).await;
    bench.git(&["config", "rebase.autoSquash", "true"]).await;
    bench.git(&["config", "rebase.rebaseMerges", "true"]).await;
    let runner = InterferingRunner::recording(bench.repository.runner.clone());
    let action = bench.reviewed(Sync, None).await;
    let job = Job::new(OperationKind::LeanBranching).await;
    let outcome = run_lean_action(&runner, &input(&bench.worktree()), &action, &job.handle)
        .await
        .unwrap();
    assert!(outcome.succeeded);
    let commands = runner.with_argument("rebase");
    assert_eq!(commands.len(), 1);
    let expected = git_args![
        "-c",
        "rebase.updateRefs=false",
        "-c",
        "rebase.autoSquash=false",
        "rebase",
        "--no-autostash",
        base.as_str(),
        "--no-rebase-merges",
    ];
    assert_eq!(commands[0].args, expected);
    assert_eq!(job.command(), quoted_command(&expected));
    assert_eq!(
        bench.git(&["log", "-3", "--format=%s"]).await,
        "fixup! topic\ntopic\nbase"
    );
}

#[tokio::test]
async fn stops_a_conflicting_sync_and_reconstructs_ordinary_recovery_for_abort() {
    let bench = Bench::new().await;
    assert!(bench.apply(Start, Some("topic")).await.succeeded);
    let topic = bench.commit("file.txt", "topic change").await;
    bench.git(&["checkout", "-q", "main"]).await;
    let base = bench.commit("file.txt", "base change").await;
    bench.git(&["checkout", "-q", "topic"]).await;
    let before = bench.state().await;
    let outcome = bench.apply(Sync, None).await;
    assert!(!outcome.succeeded);
    assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (None, &base));
    assert_eq!(
        (state.status.as_str(), state.pending),
        ("UU file.txt", Some(Pending::Rebase))
    );
    assert_eq!(state.branches, before.branches);
    assert_eq!(
        bench.worktree().recovery().await.pending_operation,
        Some(Pending::Rebase)
    );
    bench.worktree().recover(Recovery::Abort).await.unwrap();
    assert_eq!(bench.repository.head().await, topic);
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn blocks_dirty_detached_unborn_invalid_name_and_occupied_base_states() {
    let bench = Bench::new().await;
    assert!(!bench.apply(Start, Some("../bad")).await.succeeded);
    bench.repository.write("untracked", "keep");
    let before = bench.state().await;
    let blocked = bench.apply(Start, Some("blocked")).await;
    assert!(!blocked.succeeded);
    assert_eq!(blocked.failure_reason, Some(FailureReason::Other));
    assert_eq!(
        blocked.message,
        "Commit or stash local changes, including untracked files, first."
    );
    assert_eq!(bench.state().await, before);
    bench.git(&["add", "untracked"]).await;
    bench.git(&["commit", "-qm", "keep"]).await;
    bench.git(&["checkout", "--detach"]).await;
    assert_reason(&bench.context().await.sync_reason, "Check out");
    bench.git(&["checkout", "main"]).await;
    bench.topic().await;
    let linked = bench.repository.sibling("linked");
    bench.git(&["worktree", "add", linked.to_str().unwrap(), "main"]).await;
    assert_reason(&bench.context().await.finish_reason, "another worktree");
    let before = bench.state().await;
    assert!(!bench.apply(Finish, None).await.succeeded);
    assert_eq!(bench.state().await, before);
    bench.git(&["checkout", "--orphan", "empty"]).await;
    let unborn = bench.context().await;
    assert_reason(&unborn.start_reason, "Check out");
    assert_eq!((unborn.current, unborn.commit_count), (None, 0));
}

#[tokio::test]
async fn blocks_every_step_while_an_operation_or_a_saved_copy_is_pending() {
    let message = "Finish or abort the pending operation in Recovery first.";
    let bench = Bench::new().await;
    assert!(bench.apply(Start, Some("topic")).await.succeeded);
    bench.commit("file.txt", "topic change").await;
    bench.git(&["checkout", "-q", "main"]).await;
    bench.commit("file.txt", "base change").await;
    assert!(bench.repository.try_git(&["merge", "topic"]).await.is_err());
    let before = bench.state().await;
    for (kind, name) in [(Start, Some("next")), (Sync, None), (Finish, None)] {
        let outcome = bench.apply(kind, name).await;
        assert_eq!((outcome.succeeded, outcome.message.as_str()), (false, message));
    }
    assert_eq!(bench.state().await, before);
}

#[tokio::test]
async fn rejects_fetched_changes_missing_upstreams_and_divergent_bases_and_sync_on_the_base_reconciles_divergence() {
    let bench = Bench::new().await;
    let tracking = "refs/remotes/origin/main";
    let contacted = bench.repository.sibling("not-contacted");
    bench
        .git(&["remote", "add", "origin", contacted.to_str().unwrap()])
        .await;
    bench.git(&["update-ref", tracking, &bench.initial]).await;
    bench.git(&["branch", "--set-upstream-to=origin/main", "main"]).await;
    let old_review = bench.context().await;
    bench.git(&["checkout", "-qb", "remote-work"]).await;
    let remote = bench.commit("remote.txt", "remote").await;
    bench.git(&["checkout", "main"]).await;
    bench.git(&["branch", "-D", "remote-work"]).await;
    bench.git(&["update-ref", tracking, &remote]).await;
    // The local-reference snapshot is unchanged; the fetched remote target must still invalidate it.
    let before = bench.state().await;
    let stale = request(Sync, None, &old_review.snapshot);
    assert_stale(bench.run(&*bench.repository.runner, &stale).await);
    assert_eq!(bench.state().await, before);

    bench.commit("local.txt", "local").await;
    let diverged = bench.context().await;
    assert_reason(&diverged.start_reason, "diverged");
    assert_eq!(diverged.sync_reason, None);
    assert!(bench.apply(Sync, None).await.succeeded);
    assert_eq!(bench.git(&["merge-base", "HEAD", &remote]).await, remote);
    assert_eq!(bench.git(&["rev-parse", tracking]).await, remote);
    assert_eq!(bench.git(&["show", "HEAD:local.txt"]).await, "local");
    assert_eq!(bench.branch().await, "main");
    bench.git(&["update-ref", "-d", tracking]).await;
    let missing = bench.context().await;
    assert_reason(&missing.sync_reason, "current upstream is missing");
    assert_reason(&missing.start_reason, "base upstream is missing");
}

/// Sync works from what was fetched and leaves the remote alone.
#[tokio::test]
async fn syncs_with_a_fetched_remote_base_without_moving_the_local_base_or_the_remote() {
    let fixture = Fixture::published().await;
    let peer = fixture.peer("peer").await;
    let bench = Bench {
        initial: fixture.local.head().await,
        repository: fixture.local,
    };
    bench.topic().await;
    std::fs::write(peer.join("peer.txt"), "peer").unwrap();
    for args in [
        &["add", "--all"][..],
        &["commit", "--quiet", "-m", "peer"],
        &["push", "--quiet", "origin", "main"],
    ] {
        bench.repository.git_in(&peer, args).await;
    }
    // Not fetched yet: there is nothing to replay onto.
    let before = bench.state().await;
    assert!(bench.apply(Sync, None).await.succeeded);
    assert_eq!(bench.state().await, before);

    bench.git(&["fetch", "--quiet", "origin"]).await;
    let remote = bench.git(&["rev-parse", "refs/remotes/origin/main"]).await;
    assert_ne!(remote, bench.initial);
    assert_eq!(bench.context().await.start_target.as_deref(), Some(remote.as_str()));
    assert!(bench.apply(Sync, None).await.succeeded);
    assert_eq!(bench.git(&["show", "-s", "--format=%P"]).await, remote);
    assert_eq!(bench.git(&["rev-parse", "main"]).await, bench.initial);
    assert_eq!(
        bench
            .repository
            .git_in(&fixture.remote, &["for-each-ref", "--format=%(refname) %(objectname)"])
            .await,
        format!("refs/heads/main {remote}")
    );
    assert_reason(&bench.context().await.finish_reason, "Synchronize the base");
}

#[tokio::test]
async fn cancels_before_mutation_and_continues_a_conflicting_sync_using_durable_recovery() {
    let bench = Bench::new().await;
    let action = bench.reviewed(Start, Some("cancelled")).await;
    let job = Job::new(OperationKind::LeanBranching).await;
    job.handle.cancel.cancel();
    let cancelled = run_lean_action(
        &*bench.repository.runner,
        &input(&bench.worktree()),
        &action,
        &job.handle,
    )
    .await;
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(bench.git(&["branch", "--format=%(refname:short)"]).await, "main");

    assert!(bench.apply(Start, Some("topic")).await.succeeded);
    bench.commit("file.txt", "topic change").await;
    bench.git(&["checkout", "main"]).await;
    let base = bench.commit("file.txt", "base change").await;
    bench.git(&["checkout", "topic"]).await;
    assert!(!bench.apply(Sync, None).await.succeeded);
    bench.repository.write("file.txt", "resolved");
    bench.git(&["add", "file.txt"]).await;
    bench.worktree().recover(Recovery::Continue).await.unwrap();
    assert!(bench.apply(Sync, None).await.succeeded);
    assert_eq!(bench.git(&["merge-base", "HEAD", "main"]).await, base);
    assert_eq!(bench.git(&["show", "HEAD:file.txt"]).await, "resolved");
    assert!(bench.apply(Finish, None).await.succeeded);
    assert_eq!(bench.branch().await, "main");
    assert_eq!(bench.repository.read("file.txt"), "resolved");
}

#[tokio::test]
async fn a_finish_cancelled_after_its_checkout_leaves_the_base_checked_out_and_unmerged() {
    let bench = Bench::new().await;
    let topic = bench.topic().await;
    let action = bench.reviewed(Finish, None).await;
    let job = Job::new(OperationKind::LeanBranching).await;
    let cancel = job.handle.cancel.clone();
    let runner = InterferingRunner::after(bench.repository.runner.clone(), move |args| {
        if args.iter().any(|argument| argument == "checkout") {
            cancel.cancel();
        }
    });
    let result = run_lean_action(&runner, &input(&bench.worktree()), &action, &job.handle).await;
    assert!(result.unwrap_err().is_cancelled());
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.initial));
    assert_eq!((state.status.as_str(), state.pending), ("", None));
    assert_eq!(bench.git(&["rev-parse", "topic"]).await, topic);
}

#[tokio::test]
async fn a_topic_that_moves_during_finish_is_stale_and_not_merged() {
    let bench = Bench::new().await;
    bench.topic().await;
    let action = bench.reviewed(Finish, None).await;
    let topic = bench.repository.git_dir().join("refs/heads/topic");
    let initial = bench.initial.clone();
    let runner = InterferingRunner::after(bench.repository.runner.clone(), move |args| {
        if args.iter().any(|argument| argument == "checkout") {
            std::fs::write(&topic, format!("{initial}\n")).unwrap();
        }
    });
    assert_stale(bench.run(&runner, &action).await);
    assert!(runner.with_argument("merge").is_empty());
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.initial));
}

#[tokio::test]
async fn chooses_the_first_conventional_base_and_falls_back_to_the_current_branch() {
    let bench = Bench::new().await;
    let base = |name: Option<&'static str>| {
        let worktree = bench.worktree();
        async move { context_in(&worktree, name).await.base }
    };
    bench.git(&["branch", "develop"]).await;
    bench.git(&["branch", "master"]).await;
    bench.git(&["checkout", "-q", "-b", "work"]).await;
    assert_eq!(base(None).await.as_deref(), Some("main"));
    assert_eq!(base(Some("develop")).await.as_deref(), Some("develop"));
    bench.git(&["branch", "-D", "main"]).await;
    assert_eq!(base(None).await.as_deref(), Some("master"));
    bench.git(&["branch", "-D", "master"]).await;
    assert_eq!(base(None).await.as_deref(), Some("develop"));
    bench.git(&["branch", "-D", "develop"]).await;
    assert_eq!(base(None).await.as_deref(), Some("work"));

    let unknown = context_in(&bench.worktree(), Some("main")).await;
    assert_eq!(
        (unknown.base, unknown.base_target, unknown.start_target),
        (None, None, None)
    );
    for reason in [&unknown.start_reason, &unknown.sync_reason, &unknown.finish_reason] {
        assert_eq!(reason.as_deref(), Some("Select an existing local base branch."));
    }
}

#[tokio::test]
async fn explains_why_a_branch_cannot_be_finished() {
    let bench = Bench::new().await;
    assert!(bench.apply(Start, Some("topic")).await.succeeded);
    assert_eq!(
        bench.context().await.finish_reason.as_deref(),
        Some("This branch has no commits to finish.")
    );
    bench.commit("topic.txt", "topic").await;
    let ready = bench.context().await;
    assert_eq!((ready.finish_reason, ready.commit_count), (None, 1));
    bench.git(&["checkout", "-q", "main"]).await;
    bench.commit("base.txt", "base").await;
    bench.git(&["checkout", "-q", "topic"]).await;
    let behind = bench.context().await;
    assert_eq!(
        behind.finish_reason.as_deref(),
        Some("Sync this branch with the base before finishing.")
    );
    assert_eq!(behind.commit_count, 0);
}

/// Such a branch cannot be a base or a new name, but it can be the one that is checked out.
#[tokio::test]
async fn a_topic_named_like_an_option_can_be_synced_and_finished() {
    let bench = Bench::new().await;
    bench.commit("base.txt", "base").await;
    let dashed = "refs/heads/--quit";
    bench.git(&["update-ref", dashed, &bench.initial]).await;
    bench.git(&["checkout", "-q", "--detach", &bench.initial]).await;
    bench.git(&["symbolic-ref", "HEAD", dashed]).await;
    bench.commit("topic.txt", "topic").await;
    assert!(bench.apply(Sync, None).await.succeeded);
    let topic = bench.git(&["rev-parse", "--verify", dashed]).await;
    let finished = bench.apply(Finish, None).await;
    assert_eq!((finished.succeeded, finished.message.as_str()), (true, FINISHED));
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &topic));
    assert_eq!((state.status.as_str(), state.pending), ("", None));
}

#[tokio::test]
async fn works_in_a_linked_worktree() {
    let bench = Bench::new().await;
    let path = bench.repository.sibling("linked");
    bench
        .git(&["worktree", "add", "-q", "-b", "side", path.to_str().unwrap()])
        .await;
    let main = bench.state().await;
    let linked = Worktree::linked(&bench.repository, path).await;
    let context = context_in(&linked, Some("main")).await;
    let action = request(Start, Some("topic"), &context.snapshot);
    let job = Job::new(OperationKind::LeanBranching).await;
    let outcome = run_lean_action(&*bench.repository.runner, &input(&linked), &action, &job.handle)
        .await
        .unwrap();
    assert!(outcome.succeeded);
    assert_eq!(linked.state().await.branch.as_deref(), Some("topic"));
    assert_eq!(bench.state().await.head, main.head);
    assert_eq!(bench.branch().await, "main");
}

/// Git's checkout returns the status of a failing `post-checkout` hook although it is complete.
/// No step may stop halfway because of that.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_post_checkout_hook_does_not_stop_any_step() {
    use crate::repositories::merge_rebase::fixtures::hook;
    let bench = Bench::new().await;
    hook(&bench.repository, "post-checkout", "exit 1");
    let started = bench.apply(Start, Some("topic")).await;
    assert!(started.succeeded);
    assert!(
        started
            .message
            .ends_with("The checkout completed, but a hook reported a failure."),
        "{}",
        started.message
    );
    assert_eq!(bench.branch().await, "topic");
    bench.commit("topic.txt", "topic").await;

    let _ = bench.repository.try_git(&["checkout", "-q", "main"]).await;
    let base = bench.commit("base.txt", "base").await;
    let _ = bench.repository.try_git(&["checkout", "-q", "topic"]).await;
    assert!(bench.apply(Sync, None).await.succeeded);
    let topic = bench.repository.head().await;
    assert_eq!(bench.git(&["show", "-s", "--format=%P"]).await, base);

    let finished = bench.apply(Finish, None).await;
    assert_eq!((finished.succeeded, finished.message.as_str()), (true, FINISHED));
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &topic));
    assert_eq!((state.status.as_str(), state.pending), ("", None));
}

/// A hook can refuse the merge commit of a Finish: the base stays checked out with the merge
/// pending, for Recovery.
#[cfg(unix)]
#[tokio::test]
async fn a_finish_whose_merge_commit_a_hook_refuses_leaves_the_merge_pending() {
    use crate::repositories::merge_rebase::fixtures::hook;
    let bench = Bench::new().await;
    bench.topic().await;
    let topic = bench.commit("more.txt", "more").await;
    hook(&bench.repository, "pre-merge-commit", "exit 1");
    let outcome = bench.apply(Finish, None).await;
    assert!(!outcome.succeeded);
    assert_eq!(outcome.failure_reason, Some(FailureReason::Other));
    let state = bench.state().await;
    assert_eq!((state.branch.as_deref(), &state.head), (Some("main"), &bench.initial));
    assert_eq!(state.pending, Some(Pending::Merge));
    assert_eq!(bench.git(&["rev-parse", "topic"]).await, topic);
    bench.worktree().recover(Recovery::Abort).await.unwrap();
    assert_eq!(bench.state().await.status, "");
}

#[test]
fn requires_named_validated_requests() {
    fn accepted(value: Value) -> bool {
        serde_json::from_value::<RepositoryLeanAction>(value).is_ok_and(|action| action.validate().is_ok())
    }
    let request = |changes: Value| {
        let mut value = json!({
            "id": repository_id(), "kind": "sync", "base": "main", "snapshot": "a".repeat(64)
        });
        for (name, change) in changes.as_object().unwrap() {
            value[name.as_str()] = change.clone();
        }
        value
    };
    for changes in [
        json!({}),
        json!({ "kind": "finish" }),
        json!({ "kind": "start", "name": "topic/one" }),
        json!({ "base": "a".repeat(1_024) }),
    ] {
        assert!(accepted(request(changes.clone())), "{changes}");
        sample("repositoryLeanActionSchema", &request(changes));
    }
    for changes in [
        json!({ "args": ["reset", "--hard"] }),
        json!({ "name": "bad" }),
        json!({ "name": null }),
        json!({ "kind": "start" }),
        json!({ "kind": "start", "name": "a b" }),
        json!({ "kind": "start", "name": "a\u{a0}b" }),
        json!({ "kind": "start", "name": "a\u{7f}" }),
        json!({ "kind": "start", "name": "" }),
        json!({ "kind": "push" }),
        json!({ "base": "--all" }),
        json!({ "base": "a".repeat(1_025) }),
        json!({ "snapshot": "A".repeat(64) }),
        json!({ "id": "repo-1" }),
    ] {
        assert!(!accepted(request(changes.clone())), "{changes}");
    }

    let read =
        |value: Value| serde_json::from_value::<RepositoryLeanRead>(value).is_ok_and(|read| read.validate().is_ok());
    assert!(read(json!({ "id": repository_id() })));
    assert!(read(json!({ "id": repository_id(), "base": "main" })));
    assert!(!read(json!({ "id": repository_id(), "base": null })));
    assert!(!read(json!({ "id": repository_id(), "base": "-f" })));
    for base in [None, Some("main".to_owned())] {
        sample(
            "repositoryLeanReadSchema",
            &RepositoryLeanRead {
                id: repository_id(),
                base,
            },
        );
    }
}

#[test]
fn the_operation_can_run_on_any_thread() {
    fn is_send<T: Send>(value: T) -> T {
        value
    }
    #[allow(dead_code)]
    fn check(runner: Arc<dyn GitRun>, input: LeanInput, action: RepositoryLeanAction, handle: OperationHandle) {
        drop(is_send(async move {
            run_lean_action(&*runner, &input, &action, &handle).await
        }));
    }
}
