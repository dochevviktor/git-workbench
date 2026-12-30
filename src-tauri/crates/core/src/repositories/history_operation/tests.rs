use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::dto::{OperationKind, OperationSource, OperationStatus, RepositoryOperation};
use crate::error::{ErrorCode, GitError};
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::operations::{OperationDescriptor, OperationRegistry};
use crate::repositories::recovery::{
    read_recovery, recover, RepositoryRecoveryAction, RepositoryRecoveryRequest, RepositoryRecoveryState, RECOVERY_FILE,
};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

use RepositoryCommitPendingOperation as Pending;
use RepositoryHistoryOperationAction as Action;
use RepositoryHistoryOperationKind as Kind;
use RepositoryHistoryOperationPreview as Preview;
use RepositoryHistoryOperationPreviewRequest as Request;
use RepositoryHistoryResetMode as Mode;

const OWNER: u32 = 1;
const STALE: &str = "The repository changed after the history operation was reviewed. Refresh and try again.";
const MODES: [Mode; 3] = [Mode::Soft, Mode::Mixed, Mode::Hard];

fn id() -> String {
    format!("repo-{}", "a".repeat(64))
}

fn pick(commit: &str) -> Request {
    Request::CherryPick {
        id: id(),
        commit_id: commit.to_owned(),
        mainline_parent: None,
    }
}

fn revert(commit: &str) -> Request {
    Request::Revert {
        id: id(),
        commit_id: commit.to_owned(),
        mainline_parent: None,
    }
}

fn of_kind(kind: Kind, commit: &str) -> Request {
    if kind == Kind::CherryPick {
        pick(commit)
    } else {
        revert(commit)
    }
}

fn reset(commit: &str, mode: Mode) -> Request {
    Request::Reset {
        id: id(),
        target_commit_id: commit.to_owned(),
        mode,
    }
}

/// The choices of the dialog.
#[derive(Clone, Copy, Default)]
struct Choice {
    no_commit: bool,
    append_origin: bool,
    mainline: Option<u32>,
    autostash: bool,
    confirm: bool,
}

const COMMIT: Choice = Choice {
    no_commit: false,
    append_origin: false,
    mainline: None,
    autostash: false,
    confirm: false,
};
const NO_COMMIT: Choice = Choice {
    no_commit: true,
    ..COMMIT
};
const AUTOSTASH: Choice = Choice {
    autostash: true,
    ..COMMIT
};
const CONFIRM: Choice = Choice {
    confirm: true,
    ..COMMIT
};

/// The action the dialog sends for a reviewed preview.
fn action(preview: &Preview, choice: Choice) -> Action {
    let commit_id = preview.target_commit_id.clone();
    let snapshot = preview.snapshot.clone();
    let changes = Some(preview.working_changes.snapshot.clone());
    match preview.kind {
        Kind::CherryPick => Action::CherryPick {
            commit_id,
            snapshot,
            commit_changes: !choice.no_commit,
            append_origin: choice.append_origin,
            mainline_parent: choice.mainline,
            autostash: choice.autostash,
            changes_snapshot: changes.filter(|_| choice.autostash),
        },
        Kind::Revert => Action::Revert {
            commit_id,
            snapshot,
            commit_changes: !choice.no_commit,
            mainline_parent: choice.mainline,
            autostash: choice.autostash,
            changes_snapshot: changes.filter(|_| choice.autostash),
        },
        Kind::Reset => Action::Reset {
            target_commit_id: commit_id,
            mode: preview.mode.unwrap(),
            snapshot,
            changes_snapshot: changes,
            confirm_discard: choice.confirm,
        },
    }
}

/// What Git itself says about the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    head: String,
    /// What `HEAD` names; empty when it is detached.
    branch: String,
    /// `git status --porcelain` with every untracked file.
    status: String,
    stashes: usize,
    /// Recovery references.
    copies: usize,
    /// The files that mark an operation of Git as in progress.
    markers: Vec<&'static str>,
}

async fn state(repository: &TempRepo) -> State {
    let lines = |text: String| text.lines().count();
    State {
        head: match repository
            .try_git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .await
        {
            Ok(result) => result.line(),
            Err(_) => String::new(),
        },
        branch: match repository.try_git(&["symbolic-ref", "--quiet", "HEAD"]).await {
            Ok(result) => result.line(),
            Err(_) => String::new(),
        },
        status: repository
            .git(&["--no-optional-locks", "status", "--porcelain", "--untracked-files=all"])
            .await,
        stashes: lines(repository.git(&["stash", "list"]).await),
        copies: lines(repository.git(&["for-each-ref", "refs/git-workbench/recovery"]).await),
        markers: [
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "MERGE_HEAD",
            "sequencer",
            "index.lock",
        ]
        .into_iter()
        .filter(|name| repository.git_dir().join(name).exists())
        .collect(),
    }
}

/// A finished operation on `main` with nothing left over.
fn settled(head: &str, status: &str) -> State {
    State {
        head: head.to_owned(),
        branch: "refs/heads/main".to_owned(),
        status: status.to_owned(),
        stashes: 0,
        copies: 0,
        markers: Vec::new(),
    }
}

async fn head_of(repository: &TempRepo) -> RepositoryHead {
    let read = |args: &'static [&'static str]| async move { Some(repository.try_git(args).await.ok()?.line()) };
    RepositoryHead::from_parts(
        read(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await,
        read(&["rev-parse", "--verify", "--quiet", "HEAD"]).await,
    )
}

type Hook = Box<dyn Fn(&str) -> Option<Error> + Send + Sync>;

/// Records every command. `before` sees each one first and can fail it without running it.
struct Observed {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
    before: Hook,
}

impl Observed {
    fn new(repository: &TempRepo, before: Hook) -> Arc<Self> {
        Arc::new(Self {
            inner: repository.runner.clone(),
            calls: Mutex::new(Vec::new()),
            before,
        })
    }

    /// The commands that change the branch, the index or the files.
    fn mutations(&self) -> Vec<Vec<String>> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .map(|(args, _)| args)
            .filter(|args| {
                ["cherry-pick", "revert", "reset", "update-ref"].contains(&args[0].as_str())
                    || (args[0] == "stash" && args[1] != "list")
            })
            .cloned()
            .collect()
    }

    fn options_of(&self, command: &str) -> RunOptions {
        let calls = self.calls.lock().unwrap();
        calls.iter().find(|(args, _)| args[0] == command).unwrap().1.clone()
    }
}

#[async_trait]
impl GitRun for Observed {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        match (self.before)(&args.join(" ")) {
            Some(error) => Err(error),
            None => self.inner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

struct Bench {
    repository: TempRepo,
    runner: Arc<dyn GitRun>,
}

impl Bench {
    fn new(repository: TempRepo) -> Self {
        let runner: Arc<dyn GitRun> = repository.runner.clone();
        Self { repository, runner }
    }

    fn observe(&mut self, before: Hook) -> Arc<Observed> {
        let observed = Observed::new(&self.repository, before);
        self.runner = observed.clone();
        observed
    }

    async fn state(&self) -> State {
        state(&self.repository).await
    }

    async fn context(&self) -> HistoryOperationContext {
        HistoryOperationContext {
            repository_id: id(),
            cwd: self.repository.path.clone(),
            git_dir: self.repository.git_dir(),
            worktree_path: self.repository.path.clone(),
            head: head_of(&self.repository).await,
        }
    }

    async fn try_preview(&self, request: &Request) -> Result<Preview> {
        assert!(request.validate().is_ok());
        sample("repositoryHistoryOperationPreviewRequestSchema", request);
        let before = self.state().await;
        let preview = read_history_operation_preview(&*self.runner, request, &self.context().await).await;
        assert_eq!(self.state().await, before, "a preview changes nothing");
        preview
    }

    async fn preview(&self, request: &Request) -> Preview {
        let preview = self.try_preview(request).await.unwrap();
        sample("repositoryHistoryOperationPreviewSchema", &preview);
        preview
    }

    /// Accepts the operation the way the facade does. The result arrives in the slot.
    async fn start(&self, registry: &OperationRegistry, action: &Action) -> (String, Slot) {
        assert!(action.validate().is_ok());
        sample("repositoryHistoryOperationActionSchema", action);
        let slot = Slot::default();
        let (result, runner, context, action) =
            (slot.clone(), self.runner.clone(), self.context().await, action.clone());
        let accepted = registry
            .start(
                OperationDescriptor {
                    owner_id: OWNER,
                    repository_id: id(),
                    kind: match action.kind() {
                        Kind::CherryPick => OperationKind::CherryPick,
                        Kind::Revert => OperationKind::Revert,
                        Kind::Reset => OperationKind::Reset,
                    },
                    source: OperationSource::User,
                    title: "History operation".to_owned(),
                    command: format!("git {}", action.kind().as_str()),
                },
                move |handle| async move {
                    let input = HistoryOperationInput {
                        context,
                        action,
                        handle,
                    };
                    let outcome = run_history_operation(&*runner, &input).await;
                    let reported = match &outcome {
                        Ok(outcome) => Ok(outcome.clone()),
                        Err(error) => Err(Error::internal(error.to_string())),
                    };
                    *result.lock().unwrap() = Some(outcome);
                    reported
                },
            )
            .unwrap();
        (accepted.id, slot)
    }

    async fn run(&self, action: &Action) -> (Result<OperationOutcome>, RepositoryOperation) {
        let registry = OperationRegistry::default();
        let (operation, slot) = self.start(&registry, action).await;
        // A Git process waiting for an editor would never end.
        tokio::time::timeout(Duration::from_secs(60), registry.settled())
            .await
            .expect("the operation ends");
        let record = registry.get(&operation).unwrap();
        sample("repositoryOperationSchema", &record);
        let result = slot.lock().unwrap().take().unwrap();
        (result, record)
    }

    async fn outcome(&self, action: &Action) -> OperationOutcome {
        self.run(action).await.0.unwrap()
    }

    /// Reviews the operation and runs it.
    async fn perform(&self, request: &Request, choice: Choice) -> OperationOutcome {
        let preview = self.preview(request).await;
        self.outcome(&action(&preview, choice)).await
    }

    async fn succeed(&self, request: &Request, choice: Choice) -> OperationOutcome {
        let outcome = self.perform(request, choice).await;
        assert!(outcome.succeeded, "{outcome:?}");
        assert_eq!(outcome.failure_reason, None);
        outcome
    }

    async fn recovery(&self) -> RepositoryRecoveryState {
        let context = self.context().await;
        read_recovery(&*self.repository.runner, recovery_context(&context))
            .await
            .unwrap()
    }

    async fn recover(&self, action: RepositoryRecoveryAction, copy_id: Option<String>) {
        let request = RepositoryRecoveryRequest {
            id: id(),
            snapshot: self.recovery().await.snapshot,
            action,
            copy_id,
        };
        let context = self.context().await;
        recover(
            &*self.repository.runner,
            recovery_context(&context),
            &request,
            &Default::default(),
        )
        .await
        .unwrap();
    }
}

type Slot = Arc<Mutex<Option<Result<OperationOutcome>>>>;

#[track_caller]
fn assert_failed(outcome: &OperationOutcome, reason: FailureReason, message: &str) {
    assert_eq!(
        (outcome.succeeded, outcome.failure_reason, outcome.message.as_str()),
        (false, Some(reason), message),
        "{}",
        outcome.output
    );
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(result: Result<T>, message: &str) {
    let error = result.unwrap_err();
    let refusal = error
        .downcast_ref::<HistoryOperationRequestError>()
        .unwrap_or_else(|| panic!("{error:?}"));
    assert_eq!(refusal.message, message);
}

#[track_caller]
fn assert_stale<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.unwrap_err();
    assert!(
        error.downcast_ref::<StaleHistoryOperationError>().is_some(),
        "{error:?}"
    );
    assert_eq!(error.to_string(), STALE);
}

struct Fixture {
    bench: Bench,
    base: String,
    /// The tip of `feature`.
    source: String,
    /// The tip of `main`, which is checked out.
    before: String,
}

/// `main` and `feature` each add one commit to a common base: to different files, or both to
/// `value.txt`.
async fn fixture(conflict: bool) -> Fixture {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let file = |name: &'static str| if conflict { "value.txt" } else { name };
    repository.write(file("feature.txt"), "feature\n");
    repository.git(&["add", "--all"]).await;
    repository
        .git(&[
            "commit",
            "--quiet",
            "--author=Source Author <source@example.test>",
            "-m",
            "Feature change",
        ])
        .await;
    let source = repository.head().await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let before = repository.commit_file(file("main.txt"), "main\n", "Main change").await;
    Fixture {
        bench: Bench::new(repository),
        base,
        source,
        before,
    }
}

/// Three commits on `value.txt`; reverting the middle one conflicts.
async fn revert_conflict_fixture() -> (Bench, String, String) {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    let target = repository.commit_file("value.txt", "middle\n", "Middle change").await;
    let before = repository.commit_file("value.txt", "latest\n", "Latest change").await;
    (Bench::new(repository), target, before)
}

#[tokio::test]
async fn cherry_picks_a_selected_commit_and_preserves_the_source_author_and_message() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    let preview = f.bench.preview(&pick(&f.source)).await;
    assert_eq!(preview.kind, Kind::CherryPick);
    assert!(preview.can_start);
    assert_eq!(preview.target_subject, "Feature change");
    assert_eq!(preview.target_parents, [f.base.as_str()]);
    assert_eq!(preview.current_branch.as_deref(), Some("main"));
    assert_eq!(preview.message, "Ready to review and start.");
    let (outcome, record) = f.bench.run(&action(&preview, COMMIT)).await;
    let outcome = outcome.unwrap();
    assert!(outcome.succeeded);
    assert_eq!(outcome.message, "Cherry-picked 'Feature change'.");
    assert_eq!(record.status, OperationStatus::Succeeded);
    assert_eq!(
        record.command,
        format!("git \"cherry-pick\" \"--no-edit\" \"{}\"", f.source)
    );
    let head = repository.head().await;
    assert_eq!(f.bench.state().await, settled(&head, ""));
    assert_eq!(
        repository.git(&["show", "-s", "--format=%P|%s|%an|%cn", "HEAD"]).await,
        format!("{}|Feature change|Source Author|Test Author", f.before)
    );
    assert_eq!(repository.read("feature.txt"), "feature\n");
    assert_eq!(repository.read("main.txt"), "main\n");
}

#[tokio::test]
async fn reverts_a_selected_commit_and_supports_a_staged_no_commit_result() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    f.bench.succeed(&pick(&f.source), COMMIT).await;
    let picked = repository.head().await;
    let outcome = f.bench.succeed(&revert(&f.source), NO_COMMIT).await;
    assert_eq!(
        outcome.message,
        "Revert changes are staged. Review them in Local Changes, then commit."
    );
    assert_eq!(repository.head().await, picked);
    assert_eq!(f.bench.state().await.status, "D  feature.txt");
    assert!(!repository.path.join("feature.txt").exists());

    repository.git(&["revert", "--abort"]).await;
    assert_eq!(f.bench.state().await, settled(&picked, ""));
    let outcome = f.bench.succeed(&revert(&picked), COMMIT).await;
    assert_eq!(outcome.message, "Reverted 'Feature change'.");
    let head = repository.head().await;
    assert_eq!(f.bench.state().await, settled(&head, ""));
    assert_eq!(
        repository.git(&["show", "-s", "--format=%P|%s", "HEAD"]).await,
        format!("{picked}|Revert \"Feature change\"")
    );
    assert_eq!(
        repository.git(&["rev-parse", "HEAD^{tree}"]).await,
        repository.git(&["rev-parse", "HEAD~2^{tree}"]).await
    );
}

#[tokio::test]
async fn a_no_commit_cherry_pick_stages_the_change_and_leaves_no_operation() {
    let f = fixture(false).await;
    let outcome = f.bench.succeed(&pick(&f.source), NO_COMMIT).await;
    assert_eq!(
        outcome.message,
        "Cherry-pick changes are staged. Review them in Local Changes, then commit."
    );
    assert_eq!(f.bench.state().await, settled(&f.before, "A  feature.txt"));
}

#[tokio::test]
async fn leaves_a_cherry_pick_conflict_in_recovery_then_continues_it() {
    let f = fixture(true).await;
    let repository = &f.bench.repository;
    let preview = f.bench.preview(&pick(&f.source)).await;
    assert!(preview.can_start);
    assert_eq!(
        preview.integration.as_ref().unwrap().message,
        "Cherry-pick will cause conflicts."
    );
    let outcome = f.bench.outcome(&action(&preview, COMMIT)).await;
    assert_failed(
        &outcome,
        FailureReason::Conflict,
        "Cherry-pick stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.",
    );
    assert!(outcome.output.contains("CONFLICT (content)"), "{}", outcome.output);
    assert_eq!(
        f.bench.state().await,
        State {
            markers: vec!["CHERRY_PICK_HEAD"],
            ..settled(&f.before, "UU value.txt")
        }
    );
    assert_eq!(f.bench.recovery().await.pending_operation, Some(Pending::CherryPick));

    repository.write("value.txt", "feature\n");
    repository.git(&["add", "value.txt"]).await;
    f.bench.recover(RepositoryRecoveryAction::Continue, None).await;
    let head = repository.head().await;
    assert_eq!(f.bench.state().await, settled(&head, ""));
    assert_eq!(
        repository.git(&["show", "-s", "--format=%P|%s", "HEAD"]).await,
        format!("{}|Feature change", f.before)
    );
    assert_eq!(repository.read("value.txt"), "feature\n");
}

#[tokio::test]
async fn aborts_a_revert_conflict_and_restores_the_original_branch_and_worktree() {
    let (bench, target, before) = revert_conflict_fixture().await;
    let outcome = bench.perform(&revert(&target), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::Conflict,
        "Revert stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.",
    );
    assert_eq!(
        bench.state().await,
        State {
            markers: vec!["REVERT_HEAD"],
            ..settled(&before, "UU value.txt")
        }
    );
    bench.recover(RepositoryRecoveryAction::Abort, None).await;
    assert_eq!(bench.state().await, settled(&before, ""));
    assert_eq!(bench.repository.read("value.txt"), "latest\n");
}

#[tokio::test]
async fn no_commit_conflicts_keep_an_operation_recovery_can_continue_or_abort() {
    for continues in [true, false] {
        for kind in [Kind::CherryPick, Kind::Revert] {
            let (bench, request, before, taken, pending) = if kind == Kind::CherryPick {
                let f = fixture(true).await;
                (f.bench, pick(&f.source), f.before, "feature\n", Pending::CherryPick)
            } else {
                let (bench, target, before) = revert_conflict_fixture().await;
                (bench, revert(&target), before, "base\n", Pending::Revert)
            };
            let original = bench.repository.read("value.txt");
            let outcome = bench.perform(&request, NO_COMMIT).await;
            assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
            let stopped = bench.state().await;
            assert_eq!(
                (stopped.head.as_str(), stopped.status.as_str()),
                (before.as_str(), "UU value.txt")
            );
            assert!(stopped.markers.contains(&"sequencer"), "{stopped:?}");
            assert_eq!(bench.recovery().await.pending_operation, Some(pending));
            if continues {
                bench.repository.write("value.txt", taken);
                bench.repository.git(&["add", "value.txt"]).await;
                bench.recover(RepositoryRecoveryAction::Continue, None).await;
                assert_eq!(bench.state().await, settled(&before, "M  value.txt"));
                assert_eq!(bench.repository.read("value.txt"), taken);
            } else {
                bench.recover(RepositoryRecoveryAction::Abort, None).await;
                assert_eq!(bench.state().await, settled(&before, ""));
                assert_eq!(bench.repository.read("value.txt"), original);
            }
        }
    }
}

#[tokio::test]
async fn an_empty_cherry_pick_stops_and_can_be_skipped() {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let source = repository.commit_file("value.txt", "same\n", "Feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let head = repository.commit_file("value.txt", "same\n", "Already applied").await;
    let bench = Bench::new(repository);
    let outcome = bench.perform(&pick(&source), COMMIT).await;
    assert!(
        outcome.output.contains("The previous cherry-pick is now empty"),
        "{}",
        outcome.output
    );
    // Git's advice contains "possibly due to conflict resolution", but nothing conflicts.
    assert_failed(
        &outcome,
        FailureReason::Other,
        "The cherry-pick changed nothing: every change of 'Feature' is already on 'main'. Skip or abort it from Recovery.",
    );
    assert_eq!(
        bench.state().await,
        State {
            markers: vec!["CHERRY_PICK_HEAD"],
            ..settled(&head, "")
        }
    );
    bench.recover(RepositoryRecoveryAction::Skip, None).await;
    assert_eq!(bench.state().await, settled(&head, ""));

    // Without a commit there is nothing for Git to stop on.
    let outcome = bench.succeed(&pick(&source), NO_COMMIT).await;
    assert_eq!(
        outcome.message,
        "The cherry-pick changed nothing: every change of 'Feature' is already on 'main'."
    );
    assert_eq!(bench.state().await, settled(&head, ""));
}

#[tokio::test]
async fn an_empty_revert_commits_nothing_and_leaves_no_operation() {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    let target = repository.commit_file("value.txt", "changed\n", "Change").await;
    let head = repository.commit_file("value.txt", "base\n", "Back").await;
    let bench = Bench::new(repository);
    let outcome = bench.perform(&revert(&target), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::Other,
        "The revert changed nothing. Git's output is shown below.",
    );
    assert!(outcome.output.contains("nothing to commit"), "{}", outcome.output);
    assert_eq!(bench.state().await, settled(&head, ""));

    // Git leaves REVERT_HEAD after an empty no-commit revert. It would block the next operation
    // and keep the saved changes from coming back.
    bench.repository.write("note.txt", "untracked\n");
    let choice = Choice {
        autostash: true,
        ..NO_COMMIT
    };
    let outcome = bench.succeed(&revert(&target), choice).await;
    assert_eq!(
        outcome.message,
        "The revert changed nothing: every change of 'Change' is already undone on 'main'."
    );
    assert_eq!(
        bench.state().await,
        State {
            stashes: 1,
            copies: 1,
            ..settled(&head, "?? note.txt")
        }
    );
}

/// Git checks a skip-worktree file out again when it stops there because the commit deletes it.
#[tokio::test]
async fn a_pick_or_revert_that_deletes_a_file_keeps_a_hidden_edit_in_it() {
    for kind in [Kind::CherryPick, Kind::Revert] {
        for (mark, choice) in [
            ("--skip-worktree", COMMIT),
            ("--skip-worktree", NO_COMMIT),
            ("--assume-unchanged", COMMIT),
        ] {
            let repository = TempRepo::init().await;
            let target = if kind == Kind::Revert {
                repository.commit_file("other.txt", "other\n", "Base").await;
                repository.commit_file("value.txt", "added\n", "Adds it").await
            } else {
                repository.commit_file("value.txt", "base\n", "Base").await;
                repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
                repository.git(&["rm", "--quiet", "value.txt"]).await;
                repository.git(&["commit", "--quiet", "-m", "Deletes it"]).await;
                let target = repository.head().await;
                repository.git(&["checkout", "--quiet", "main"]).await;
                target
            };
            let before = repository.commit_file("value.txt", "main\n", "Changes it").await;
            repository.git(&["update-index", mark, "value.txt"]).await;
            // Of another length: Git may not see an edit of the same length in the same instant.
            repository.write("value.txt", "my own\n");
            let bench = Bench::new(repository);
            let outcome = bench.perform(&of_kind(kind, &target), choice).await;
            assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict), "{outcome:?}");
            let repository = &bench.repository;
            assert_eq!(repository.read("value.txt"), "my own\n", "{kind:?} {mark}");
            assert_eq!(repository.git(&["status", "--porcelain"]).await, "UD value.txt");
            let explained = outcome.output.contains("The edits there were put back.");
            assert_eq!(explained, mark == "--skip-worktree", "{}", outcome.output);

            bench.recover(RepositoryRecoveryAction::Abort, None).await;
            assert_eq!(repository.read("value.txt"), "my own\n", "{kind:?} {mark}");
            assert_eq!(repository.head().await, before);
        }
    }
}

#[tokio::test]
async fn reverts_a_merge_against_either_parent_and_cherry_picks_it_back_with_its_origin() {
    for mainline in [1_u32, 2] {
        for no_commit in [false, true] {
            let f = fixture(false).await;
            let repository = &f.bench.repository;
            repository
                .git(&["merge", "--quiet", "--no-edit", "--no-ff", "feature"])
                .await;
            let merged = repository.head().await;
            let tree =
                |revision: String| async move { repository.git(&["rev-parse", &format!("{revision}^{{tree}}")]).await };
            let parent_tree = tree(format!("{merged}^{mainline}")).await;
            let choice = Choice {
                mainline: Some(mainline),
                no_commit,
                ..COMMIT
            };
            let request = Request::Revert {
                id: id(),
                commit_id: merged.clone(),
                mainline_parent: Some(mainline),
            };
            let preview = f.bench.preview(&request).await;
            assert_eq!(preview.target_parents, [f.before.clone(), f.source.clone()]);
            assert_eq!(
                preview.integration.as_ref().unwrap().message,
                "Revert can be done without conflicts."
            );
            assert!(f.bench.outcome(&action(&preview, choice)).await.succeeded);
            if no_commit {
                assert_eq!(repository.head().await, merged);
                assert_eq!(repository.git(&["write-tree"]).await, parent_tree);
                repository.git(&["commit", "--quiet", "-m", "Reverted"]).await;
            }
            assert_eq!(tree("HEAD".to_owned()).await, parent_tree);
            assert_eq!(repository.git(&["rev-parse", "HEAD^"]).await, merged);
            let reverted = repository.head().await;
            assert_eq!(f.bench.state().await, settled(&reverted, ""));

            let request = Request::CherryPick {
                id: id(),
                commit_id: merged.clone(),
                mainline_parent: Some(mainline),
            };
            f.bench
                .succeed(
                    &request,
                    Choice {
                        append_origin: true,
                        ..choice
                    },
                )
                .await;
            assert_eq!(repository.git(&["write-tree"]).await, tree(merged.clone()).await);
            if no_commit {
                assert_eq!(repository.head().await, reverted);
            } else {
                let body = repository.git(&["show", "-s", "--format=%P %B", "HEAD"]).await;
                assert!(body.starts_with(&reverted), "one parent: {body}");
                assert!(body.contains(&format!("(cherry picked from commit {merged})")));
            }
        }
    }
}

#[tokio::test]
async fn commits_are_picked_and_reverted_one_reviewed_operation_at_a_time() {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let first = repository.commit_file("one.txt", "one\n", "One").await;
    let second = repository.commit_file("two.txt", "two\n", "Two").await;
    let third = repository.commit_file("value.txt", "feature\n", "Three").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let start = repository.commit_file("value.txt", "main\n", "Main").await;
    let bench = Bench::new(repository);
    let repository = &bench.repository;

    // The review of the second commit is only valid for the branch it was made on.
    let early = bench.preview(&pick(&second)).await;
    bench.succeed(&pick(&first), COMMIT).await;
    let one = bench.state().await;
    assert_stale(bench.run(&action(&early, COMMIT)).await.0);
    assert_eq!(bench.state().await, one);
    bench.succeed(&pick(&second), COMMIT).await;
    let picked = repository.head().await;
    assert_eq!(
        repository.git(&["log", "--format=%s", &format!("{start}..HEAD")]).await,
        "Two\nOne"
    );

    // A conflict in a later commit keeps the earlier ones.
    let outcome = bench.perform(&pick(&third), COMMIT).await;
    assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
    assert_eq!(
        bench.state().await,
        State {
            markers: vec!["CHERRY_PICK_HEAD"],
            ..settled(&picked, "UU value.txt")
        }
    );
    let blocked = bench.preview(&revert(&second)).await;
    assert!(!blocked.can_start);
    assert_eq!(blocked.integration, None);
    bench.recover(RepositoryRecoveryAction::Abort, None).await;
    assert_eq!(bench.state().await, settled(&picked, ""));

    bench.succeed(&revert(&second), COMMIT).await;
    bench.succeed(&revert(&first), COMMIT).await;
    assert_eq!(
        repository.git(&["rev-parse", "HEAD^{tree}"]).await,
        repository.git(&["rev-parse", &format!("{start}^{{tree}}")]).await
    );
}

#[tokio::test]
async fn soft_and_mixed_resets_move_head_and_keep_the_worktree() {
    for (mode, status) in [
        (Mode::Soft, "A  main.txt\n M value.txt"),
        (Mode::Mixed, " M value.txt\n?? main.txt"),
    ] {
        let f = fixture(false).await;
        f.bench.repository.write("value.txt", "working\n");
        let outcome = f.bench.succeed(&reset(&f.base, mode), COMMIT).await;
        assert_eq!(outcome.message, format!("Reset 'main' ({}) to 'Base'.", mode.as_str()));
        assert_eq!(f.bench.state().await, settled(&f.base, status));
        assert_eq!(f.bench.repository.read("value.txt"), "working\n");
        assert_eq!(f.bench.repository.read("main.txt"), "main\n");
    }
}

#[tokio::test]
async fn hard_reset_saves_a_recovery_copy_before_discarding_tracked_changes() {
    let mut f = fixture(false).await;
    let observed = f.bench.observe(Box::new(|_| None));
    let repository = &f.bench.repository;
    repository.write("value.txt", "local staged\n");
    repository.git(&["add", "--all"]).await;
    repository.write("value.txt", "local unstaged\n");
    let outcome = f.bench.succeed(&reset(&f.base, Mode::Hard), CONFIRM).await;
    assert_eq!(
        outcome.message,
        "Reset 'main' (hard) to 'Base'. A Recovery copy preserves the discarded tracked changes."
    );
    assert_eq!(
        f.bench.state().await,
        State {
            copies: 1,
            ..settled(&f.base, "")
        }
    );
    assert_eq!(repository.read("value.txt"), "base\n");
    let order: Vec<String> = observed
        .mutations()
        .iter()
        .map(|args| args[..2.min(args.len())].join(" "))
        .collect();
    assert_eq!(order.first().map(String::as_str), Some("stash create"));
    assert_eq!(order.last().map(String::as_str), Some("reset --no-recurse-submodules"));

    let recovery = f.bench.recovery().await;
    let [copy] = &recovery.copies[..] else {
        panic!("one copy: {recovery:?}")
    };
    assert!(!copy.pending);
    assert_eq!(copy.title, format!("Before hard reset to {}", &f.base[..7]));
    let commit = copy.commit_id.clone().unwrap();
    assert_eq!(
        repository.git(&["show", &format!("{commit}:value.txt")]).await,
        "local unstaged"
    );
    assert_eq!(
        repository.git(&["show", &format!("{commit}^2:value.txt")]).await,
        "local staged"
    );
    f.bench
        .recover(RepositoryRecoveryAction::Apply, Some(copy.id.clone()))
        .await;
    assert_eq!(repository.read("value.txt"), "local unstaged\n");
}

#[tokio::test]
async fn recovers_a_reflog_only_commit_with_a_mixed_reset() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    let lost = repository
        .commit_file("recovered.txt", "recovered\n", "Lost main commit")
        .await;
    repository.git(&["reset", "--quiet", "--hard", &f.before]).await;
    assert_eq!(repository.git(&["branch", "--all", "--contains", &lost]).await, "");
    f.bench.succeed(&reset(&lost, Mode::Mixed), COMMIT).await;
    assert_eq!(f.bench.state().await, settled(&lost, " D recovered.txt"));
    assert_eq!(repository.git(&["show", ":recovered.txt"]).await, "recovered");
}

#[tokio::test]
async fn each_reset_mode_treats_staged_unstaged_and_untracked_changes_as_git_does() {
    for mode in MODES {
        for current in [true, false] {
            let f = fixture(false).await;
            let repository = &f.bench.repository;
            let target = if current { &f.before } else { &f.base };
            repository.write("value.txt", "staged\n");
            repository.write("added.txt", "added\n");
            repository.git(&["add", "--all"]).await;
            repository.write("value.txt", "working\n");
            repository.write("note.txt", "untracked\n");
            // The renderer may leave the changes token out.
            let preview = f.bench.preview(&reset(target, mode)).await;
            assert!(preview.can_start);
            assert_eq!(
                preview.message,
                "Local changes are present. Choose Stash and reapply, or review the reset mode carefully."
            );
            assert_eq!(preview.working_changes.untracked_paths, ["note.txt"]);
            let mut request = action(&preview, CONFIRM);
            if let Action::Reset { changes_snapshot, .. } = &mut request {
                *changes_snapshot = None;
            }
            assert!(f.bench.outcome(&request).await.succeeded);
            let main = if current { "" } else { "A  main.txt\n" };
            let (status, copies) = match mode {
                Mode::Soft => (format!("A  added.txt\n{main}MM value.txt\n?? note.txt"), 0),
                Mode::Mixed if current => (" M value.txt\n?? added.txt\n?? note.txt".to_owned(), 0),
                Mode::Mixed => (" M value.txt\n?? added.txt\n?? main.txt\n?? note.txt".to_owned(), 0),
                Mode::Hard => ("?? note.txt".to_owned(), 1),
            };
            assert_eq!(
                f.bench.state().await,
                State {
                    copies,
                    ..settled(target, &status)
                }
            );
            let hard = mode == Mode::Hard;
            assert_eq!(repository.read("value.txt"), if hard { "base\n" } else { "working\n" });
            assert_eq!(repository.path.join("added.txt").exists(), !hard);
            assert_eq!(repository.read("note.txt"), "untracked\n");
            if hard {
                let commit = f.bench.recovery().await.copies[0].commit_id.clone().unwrap();
                assert_eq!(repository.git(&["show", &format!("{commit}:added.txt")]).await, "added");
                assert_eq!(
                    repository.git(&["show", &format!("{commit}^2:value.txt")]).await,
                    "staged"
                );
            }
        }
    }
}

#[tokio::test]
async fn hard_reset_with_only_untracked_files_needs_no_confirmation_and_no_copy() {
    let f = fixture(false).await;
    f.bench.repository.write("note.txt", "untracked\n");
    let outcome = f.bench.succeed(&reset(&f.base, Mode::Hard), COMMIT).await;
    assert_eq!(outcome.message, "Reset 'main' (hard) to 'Base'.");
    assert_eq!(f.bench.state().await, settled(&f.base, "?? note.txt"));
    assert_eq!(f.bench.repository.read("note.txt"), "untracked\n");
}

#[tokio::test]
async fn an_unconfirmed_hard_reset_discards_nothing() {
    let mut f = fixture(false).await;
    f.bench.repository.write("value.txt", "working\n");
    let observed = f.bench.observe(Box::new(|_| None));
    let before = f.bench.state().await;
    let outcome = f.bench.perform(&reset(&f.base, Mode::Hard), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::LocalChanges,
        "Confirm Hard reset to save a Recovery copy and discard tracked local changes.",
    );
    assert_eq!(f.bench.state().await, before);
    assert_eq!(f.bench.repository.read("value.txt"), "working\n");
    assert!(observed.mutations().is_empty());
}

#[tokio::test]
async fn a_hard_reset_that_cannot_save_its_copy_does_not_run() {
    let full: Vec<Value> = (0..100)
        .map(|index| {
            json!({
                "id": format!("00000000-0000-4000-8000-{index:012}"),
                "commitId": null,
                "title": "Old",
                "createdAt": "2026-01-01T00:00:00.000Z",
                "pending": false,
            })
        })
        .collect();
    for obstacle in ["full", "unreadable", "intent-to-add", "interrupted", "unreferenced"] {
        let mut f = fixture(false).await;
        let repository = &f.bench.repository;
        repository.write("value.txt", "working\n");
        let document = repository.git_dir().join(RECOVERY_FILE);
        match obstacle {
            "full" => std::fs::write(&document, json!({ "version": 1, "copies": full }).to_string()).unwrap(),
            "unreadable" => std::fs::write(&document, "{").unwrap(),
            // Git cannot save an index that holds an entry without content.
            "intent-to-add" => {
                repository.write("new.txt", "new\n");
                repository.git(&["add", "--intent-to-add", "new.txt"]).await;
            }
            _ => {}
        }
        let preview = f.bench.preview(&reset(&f.base, Mode::Hard)).await;
        let observed = f.bench.observe(Box::new(move |command| {
            let failing = match obstacle {
                "interrupted" => "stash create",
                "unreferenced" => "update-ref",
                _ => return None,
            };
            command
                .starts_with(failing)
                .then(|| Error::internal("Simulated interruption."))
        }));
        let before = f.bench.state().await;
        let error = f.bench.run(&action(&preview, CONFIRM)).await.0.unwrap_err();
        if obstacle == "full" {
            assert_eq!(error.as_expected().unwrap().code, ErrorCode::OperationFailed);
            assert_eq!(
                error.to_string(),
                "Dismiss old recovery entries before discarding more changes."
            );
        }
        assert_eq!(f.bench.state().await, before, "{obstacle}");
        assert_eq!(f.bench.repository.read("value.txt"), "working\n");
        assert!(
            observed.mutations().iter().all(|args| args[0] != "reset"),
            "{obstacle}: no reset ran"
        );
    }
}

#[tokio::test]
async fn refuses_a_hard_reset_that_would_destroy_an_ignored_or_untracked_obstacle() {
    // What the target commit has, and what lies in its way untracked.
    for (committed, private, ignored) in [
        ("private.txt", "private.txt", true),
        ("private.txt", "private.txt", false),
        // A file where the commit has a directory, and the other way round.
        ("private/file.txt", "private", true),
        ("private", "private/deep/file.txt", true),
    ] {
        let repository = TempRepo::init().await;
        repository.commit_file("value.txt", "base\n", "Base").await;
        repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
        let target = repository.commit_file(committed, "committed\n", "Target").await;
        repository.git(&["checkout", "--quiet", "main"]).await;
        let ignore = if ignored { "private*\n" } else { "other\n" };
        repository.commit_file(".gitignore", ignore, "Ignore").await;
        repository.write(private, "untracked personal data\n");
        let mut bench = Bench::new(repository);
        let before = bench.state().await;
        let preview = bench.preview(&reset(&target, Mode::Hard)).await;
        assert!(!preview.can_start);
        assert_eq!(
            preview.message,
            format!("Hard reset would overwrite untracked or ignored files: {private}. Move or save them first.")
        );
        let observed = bench.observe(Box::new(|_| None));
        assert_refused(
            bench.run(&action(&preview, CONFIRM)).await.0,
            "Hard reset would overwrite untracked or ignored files. Move or save them before resetting.",
        );
        assert!(observed.mutations().is_empty());
        assert_eq!(bench.state().await, before);
        assert_eq!(bench.repository.read(private), "untracked personal data\n");
        // The other modes leave files alone.
        assert!(bench.preview(&reset(&target, Mode::Mixed)).await.can_start);
    }
}

/// Three such names are too much for a message. Git for Windows opens no path beyond 260 characters.
const LONG_NAME: usize = if cfg!(windows) { 165 } else { 200 };

#[tokio::test]
async fn an_obstacle_message_names_three_files_and_fits_the_contract() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("value.txt", "base\n", "Base").await;
    let names: Vec<String> = (0..4)
        .map(|index| format!("{index}{}", "n".repeat(LONG_NAME)))
        .collect();
    for name in &names {
        repository.write(name, "committed\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Target"]).await;
    let target = repository.head().await;
    repository.git(&["reset", "--quiet", "--hard", &base]).await;
    for name in &names {
        repository.write(name, "mine\n");
    }
    let bench = Bench::new(repository);
    let preview = bench.preview(&reset(&target, Mode::Hard)).await;
    assert_eq!(utf16_len(&preview.message), 512);
    assert!(preview.message.contains(&names[1]));
    assert!(!preview.message.contains(&names[3]));
}

#[tokio::test]
async fn local_changes_stop_a_pick_or_revert_that_may_not_stash_them() {
    for kind in [Kind::CherryPick, Kind::Revert] {
        for untracked in [false, true] {
            let mut f = fixture(false).await;
            let file = if untracked { "note.txt" } else { "value.txt" };
            f.bench.repository.write(file, "mine\n");
            let observed = f.bench.observe(Box::new(|_| None));
            let before = f.bench.state().await;
            let commit = if kind == Kind::CherryPick { &f.source } else { &f.before };
            for choice in [COMMIT, NO_COMMIT] {
                let outcome = f.bench.perform(&of_kind(kind, commit), choice).await;
                assert_failed(
                    &outcome,
                    FailureReason::LocalChanges,
                    "Local changes would be overwritten. Choose Stash and reapply, or commit them first.",
                );
            }
            assert_eq!(f.bench.state().await, before);
            assert_eq!(f.bench.repository.read(file), "mine\n");
            assert!(observed.mutations().is_empty());
        }
    }
}

/// Leaves a staged edit, a later unstaged edit and an untracked file.
async fn edit(repository: &TempRepo, path: &str) -> &'static str {
    repository.write(path, "staged edit\n");
    repository.git(&["add", "--", path]).await;
    repository.write(path, "unstaged edit\n");
    repository.write("note.txt", "untracked\n");
    "MM"
}

#[tokio::test]
async fn stashes_and_reapplies_local_changes_around_a_pick_and_a_revert() {
    for kind in [Kind::CherryPick, Kind::Revert] {
        let f = fixture(false).await;
        let repository = &f.bench.repository;
        let changed = edit(repository, "value.txt").await;
        let commit = if kind == Kind::CherryPick { &f.source } else { &f.before };
        f.bench.succeed(&of_kind(kind, commit), AUTOSTASH).await;
        let head = repository.head().await;
        assert_eq!(repository.git(&["rev-parse", "HEAD^"]).await, f.before);
        // The stash entry and the recovery reference stay as copies.
        assert_eq!(
            f.bench.state().await,
            State {
                stashes: 1,
                copies: 1,
                ..settled(&head, &format!("{changed} value.txt\n?? note.txt"))
            }
        );
        assert_eq!(repository.git(&["show", ":value.txt"]).await, "staged edit");
        assert_eq!(repository.read("value.txt"), "unstaged edit\n");
        assert_eq!(repository.read("note.txt"), "untracked\n");
        let recovery = f.bench.recovery().await;
        assert!(!recovery.copies[0].pending);
        let title = if kind == Kind::CherryPick {
            "Cherry-pick 'Feature change'"
        } else {
            "Revert 'Main change'"
        };
        assert_eq!(recovery.copies[0].title, title);
    }
}

#[tokio::test]
async fn autostash_without_changes_saves_nothing() {
    let f = fixture(false).await;
    f.bench.succeed(&pick(&f.source), AUTOSTASH).await;
    let head = f.bench.repository.head().await;
    assert_eq!(f.bench.state().await, settled(&head, ""));
}

#[tokio::test]
async fn a_conflict_under_autostash_keeps_the_changes_pending_until_recovery_ends_it() {
    for aborts in [true, false] {
        let f = fixture(true).await;
        let repository = &f.bench.repository;
        repository.write("note.txt", "untracked\n");
        let outcome = f.bench.perform(&pick(&f.source), AUTOSTASH).await;
        assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
        assert_eq!(
            f.bench.state().await,
            State {
                stashes: 1,
                copies: 1,
                markers: vec!["CHERRY_PICK_HEAD"],
                ..settled(&f.before, "UU value.txt")
            }
        );
        assert!(f.bench.recovery().await.copies[0].pending);
        if aborts {
            f.bench.recover(RepositoryRecoveryAction::Abort, None).await;
            assert_eq!(repository.head().await, f.before);
        } else {
            repository.write("value.txt", "both\n");
            repository.git(&["add", "value.txt"]).await;
            f.bench.recover(RepositoryRecoveryAction::Continue, None).await;
            assert_eq!(repository.git(&["rev-parse", "HEAD^"]).await, f.before);
        }
        let finished = f.bench.state().await;
        assert_eq!((finished.status.as_str(), finished.markers.len()), ("?? note.txt", 0));
        assert_eq!(repository.read("note.txt"), "untracked\n");
        assert!(!f.bench.recovery().await.copies[0].pending);
    }
}

#[tokio::test]
async fn a_no_commit_result_is_not_mixed_with_the_saved_changes() {
    for (kind, ending) in [
        (Kind::CherryPick, None),
        (Kind::Revert, Some(RepositoryRecoveryAction::Continue)),
        (Kind::Revert, Some(RepositoryRecoveryAction::Abort)),
    ] {
        let f = fixture(false).await;
        let repository = &f.bench.repository;
        edit(repository, "value.txt").await;
        let (commit, status, message) = if kind == Kind::CherryPick {
            (
                &f.source,
                "A  feature.txt",
                "Cherry-pick changes are staged. Review them in Local Changes, then commit. \
                 Your saved changes are kept in Recovery. Apply them there after the commit.",
            )
        } else {
            (
                &f.before,
                "D  main.txt",
                "Revert changes are staged. Review them in Local Changes, then commit. \
                 Your saved changes are kept in Recovery and will be reapplied when the revert is continued or aborted there.",
            )
        };
        let choice = Choice {
            autostash: true,
            ..NO_COMMIT
        };
        let outcome = f.bench.succeed(&of_kind(kind, commit), choice).await;
        assert_eq!(outcome.message, message);
        let state = f.bench.state().await;
        assert_eq!(
            (state.head.as_str(), state.status.as_str(), state.stashes, state.copies),
            (f.before.as_str(), status, 1, 1)
        );
        let recovery = f.bench.recovery().await;
        assert!(recovery.copies[0].pending);

        // What the message promises is what happens.
        if let Some(ending) = ending {
            f.bench.recover(ending, None).await;
        } else {
            repository.git(&["commit", "--quiet", "-m", "Picked"]).await;
            f.bench
                .recover(RepositoryRecoveryAction::Apply, Some(recovery.copies[0].id.clone()))
                .await;
        }
        let state = f.bench.state().await;
        assert_eq!(state.head == f.before, ending == Some(RepositoryRecoveryAction::Abort));
        assert_eq!(state.status, "MM value.txt\n?? note.txt");
        assert!(!f.bench.recovery().await.copies[0].pending);
    }
}

#[tokio::test]
async fn changes_that_no_longer_apply_stay_in_recovery_after_the_pick() {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let source = repository.commit_file("value.txt", "feature\n", "Feature change").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("value.txt", "mine\n");
    let bench = Bench::new(repository);
    let preview = bench.preview(&pick(&source)).await;
    let (outcome, record) = bench.run(&action(&preview, AUTOSTASH)).await;
    let outcome = outcome.unwrap();
    assert_eq!(record.status, OperationStatus::Succeeded);
    assert_eq!(outcome.failure_reason, None);
    assert_eq!(
        outcome.message,
        "Cherry-picked 'Feature change'. The saved changes could not be reapplied and are kept in Recovery."
    );
    assert!(
        outcome
            .output
            .contains("\nSaved changes need attention in Recovery. The recovery copy is retained."),
        "{}",
        outcome.output
    );
    assert!(outcome.output.contains("CONFLICT"), "{}", outcome.output);
    let state = bench.state().await;
    assert_eq!(
        bench.repository.git(&["show", "HEAD:value.txt"]).await,
        "feature",
        "the pick itself is complete"
    );
    assert_eq!((state.stashes, state.copies), (1, 1));
    let copy = bench.recovery().await.copies[0].clone();
    assert!(copy.pending);
    let saved = format!("{}:value.txt", copy.commit_id.unwrap());
    assert_eq!(bench.repository.git(&["show", &saved]).await, "mine");
}

#[tokio::test]
async fn a_subject_of_two_thousand_characters_completes_and_recovery_stays_readable() {
    let subject = "s".repeat(2_000);
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let source = repository.commit_file("feature.txt", "feature\n", &subject).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("value.txt", "mine\n");
    let bench = Bench::new(repository);
    let preview = bench.preview(&pick(&source)).await;
    assert_eq!(preview.target_subject, subject);
    let (outcome, record) = bench.run(&action(&preview, AUTOSTASH)).await;
    assert_eq!(outcome.unwrap().message, format!("Cherry-picked '{subject}'."));
    assert_eq!(utf16_len(&record.message), 512);
    let head = bench.repository.head().await;
    assert_eq!(
        bench.state().await,
        State {
            stashes: 1,
            copies: 1,
            ..settled(&head, " M value.txt")
        }
    );
    assert_eq!(bench.repository.read("value.txt"), "mine\n");
    let recovery = bench.recovery().await;
    assert!(!recovery.copies[0].pending);
    assert_eq!(utf16_len(&recovery.copies[0].title), 512);
    assert!(recovery.copies[0].title.starts_with("Cherry-pick 'sss"));

    // The same worktree can save changes again, here before a revert and a hard reset.
    bench.succeed(&revert(&head), AUTOSTASH).await;
    bench.succeed(&reset(&source, Mode::Hard), CONFIRM).await;
    assert_eq!(bench.recovery().await.copies.len(), 3);
    assert_eq!(bench.repository.head().await, source);
}

/// Edits files itself, or returns the Git commands that make the change. Receives the tip of `main`.
type Change = fn(&TempRepo, &str) -> Vec<Vec<String>>;

#[tokio::test]
async fn an_action_is_refused_when_anything_reviewed_has_changed() {
    let changes: [(&str, Change); 4] = [
        ("branch moved", |_, _| {
            vec![git_args!["commit", "--quiet", "--allow-empty", "-m", "Later"]]
        }),
        ("reference added", |_, _| vec![git_args!["branch", "other"]]),
        ("branch switched", |_, commit| {
            vec![git_args!["checkout", "--quiet", "-B", "other", commit]]
        }),
        ("file edited", |repository, _| {
            repository.write("value.txt", "later edit\n");
            Vec::new()
        }),
    ];
    for (name, change) in changes {
        for index in 0..3 {
            let mut f = fixture(false).await;
            let request = match index {
                0 => pick(&f.source),
                1 => revert(&f.before),
                _ => reset(&f.base, Mode::Hard),
            };
            let preview = f.bench.preview(&request).await;
            for command in change(&f.bench.repository, &f.before) {
                f.bench
                    .repository
                    .runner
                    .run(&command, RunOptions::new(&f.bench.repository.path))
                    .await
                    .unwrap();
            }
            let observed = f.bench.observe(Box::new(|_| None));
            let before = f.bench.state().await;
            let choice = Choice {
                autostash: true,
                confirm: true,
                ..COMMIT
            };
            assert_stale(f.bench.run(&action(&preview, choice)).await.0);
            assert_eq!(f.bench.state().await, before, "{name}");
            assert!(observed.mutations().is_empty(), "{name}");
        }
    }
}

#[tokio::test]
async fn a_token_is_bound_to_the_operation_its_target_and_its_mode() {
    let mut f = fixture(false).await;
    f.bench.repository.write("value.txt", "mine\n");
    let observed = f.bench.observe(Box::new(|_| None));
    let before = f.bench.state().await;
    let soft = f.bench.preview(&reset(&f.base, Mode::Soft)).await;
    let mut mismatched = Vec::new();
    for (request, choice) in [
        (reset(&f.base, Mode::Hard), CONFIRM),
        (reset(&f.source, Mode::Soft), CONFIRM),
        (revert(&f.base), AUTOSTASH),
    ] {
        let mut wrong = action(&f.bench.preview(&request).await, choice);
        match &mut wrong {
            Action::CherryPick { snapshot, .. } | Action::Revert { snapshot, .. } | Action::Reset { snapshot, .. } => {
                *snapshot = soft.snapshot.clone();
            }
        }
        mismatched.push(wrong);
    }
    // The separate token of the local changes counts too.
    for request in [
        pick(&f.source),
        revert(&f.before),
        reset(&f.base, Mode::Hard),
        reset(&f.base, Mode::Soft),
    ] {
        let mut wrong = action(
            &f.bench.preview(&request).await,
            Choice {
                autostash: true,
                ..CONFIRM
            },
        );
        match &mut wrong {
            Action::CherryPick { changes_snapshot, .. }
            | Action::Revert { changes_snapshot, .. }
            | Action::Reset { changes_snapshot, .. } => *changes_snapshot = Some("0".repeat(64)),
        }
        mismatched.push(wrong);
    }
    for wrong in &mismatched {
        assert_stale(f.bench.run(wrong).await.0);
    }
    assert_eq!(f.bench.state().await, before);
    assert!(observed.mutations().is_empty());
}

/// Each operation is previewed as impossible and refused with the same reason, and nothing changes.
async fn assert_blocked(bench: &mut Bench, requests: &[Request], message: &str) {
    let before = bench.state().await;
    let observed = bench.observe(Box::new(|_| None));
    for request in requests {
        let preview = bench.preview(request).await;
        assert!(!preview.can_start);
        assert_eq!(preview.message, message);
        for choice in [
            CONFIRM,
            Choice {
                autostash: true,
                ..CONFIRM
            },
        ] {
            assert_refused(bench.run(&action(&preview, choice)).await.0, message);
        }
    }
    assert_eq!(bench.state().await, before);
    assert!(observed.mutations().is_empty());
}

#[tokio::test]
async fn refuses_to_start_while_another_operation_is_in_progress() {
    for (args, name) in [
        (["merge", "feature"], "merge"),
        (["cherry-pick", "feature"], "cherry-pick"),
        (["rebase", "feature"], "rebase"),
    ] {
        let mut f = fixture(true).await;
        assert!(f.bench.repository.try_git(&args).await.is_err());
        let message = format!("Finish or abort the {name} in progress before starting this operation.");
        let requests = [pick(&f.source), revert(&f.before), reset(&f.base, Mode::Hard)];
        assert_blocked(&mut f.bench, &requests, &message).await;
    }
}

#[tokio::test]
async fn refuses_to_start_with_unresolved_conflicts() {
    let mut f = fixture(true).await;
    // A squash merge without its message file leaves conflicts and no operation.
    let repository = &f.bench.repository;
    assert!(repository.try_git(&["merge", "--squash", "feature"]).await.is_err());
    for name in ["SQUASH_MSG", "MERGE_MSG", "AUTO_MERGE"] {
        let _ = std::fs::remove_file(repository.git_dir().join(name));
    }
    assert_eq!(f.bench.state().await.status, "UU value.txt");
    let requests = [pick(&f.source), revert(&f.before), reset(&f.base, Mode::Hard)];
    assert_blocked(&mut f.bench, &requests, FINISH_CONFLICTS).await;
}

#[tokio::test]
async fn refuses_a_detached_head_and_a_branch_without_a_commit() {
    let mut f = fixture(false).await;
    f.bench.repository.git(&["checkout", "--quiet", "--detach"]).await;
    let requests = [
        pick(&f.source),
        revert(&f.before),
        reset(&f.base, Mode::Soft),
        reset(&f.base, Mode::Hard),
    ];
    assert_blocked(&mut f.bench, &requests, NEEDS_BRANCH).await;
    let preview = f.bench.preview(&pick(&f.source)).await;
    assert_eq!(preview.current_branch, None);

    let mut f = fixture(false).await;
    f.bench
        .repository
        .git(&["switch", "--quiet", "--orphan", "empty"])
        .await;
    let requests = [
        pick(&f.source),
        revert(&f.before),
        reset(&f.base, Mode::Soft),
        reset(&f.base, Mode::Hard),
    ];
    assert_blocked(&mut f.bench, &requests, NEEDS_BRANCH).await;
    let preview = f.bench.preview(&pick(&f.source)).await;
    assert_eq!(preview.current_branch, None);
    assert_eq!(preview.integration, None);
}

#[tokio::test]
async fn refuses_to_cherry_pick_the_current_commit_onto_itself() {
    let mut f = fixture(false).await;
    let requests = [pick(&f.before)];
    assert_blocked(&mut f.bench, &requests, PICKS_ITSELF).await;
}

#[tokio::test]
async fn a_bare_repository_is_never_changed() {
    let f = fixture(false).await;
    let bare = f.bench.repository.sibling("bare.git");
    let source = f.bench.repository.path.to_string_lossy().into_owned();
    f.bench
        .repository
        .git(&["clone", "--quiet", "--bare", &source, &bare.to_string_lossy()])
        .await;
    let preview = f.bench.preview(&reset(&f.base, Mode::Hard)).await;
    let mut context = f.bench.context().await;
    (context.cwd, context.git_dir, context.worktree_path) = (bare.clone(), bare.clone(), bare.clone());
    let runner = f.bench.repository.runner.clone();
    assert!(
        read_history_operation_preview(&*runner, &reset(&f.base, Mode::Hard), &context)
            .await
            .is_err()
    );
    let registry = OperationRegistry::default();
    let request = action(&preview, CONFIRM);
    let accepted = registry
        .start(
            OperationDescriptor {
                owner_id: OWNER,
                repository_id: id(),
                kind: OperationKind::Reset,
                source: OperationSource::User,
                title: "Reset".to_owned(),
                command: "git reset".to_owned(),
            },
            move |handle| async move {
                let input = HistoryOperationInput {
                    context,
                    action: request,
                    handle,
                };
                run_history_operation(&*runner, &input).await
            },
        )
        .unwrap();
    registry.settled().await;
    assert_eq!(registry.get(&accepted.id).unwrap().status, OperationStatus::Failed);
    assert_eq!(
        f.bench
            .repository
            .git_in(&bare, &["rev-parse", "refs/heads/main"])
            .await,
        f.before
    );
}

#[tokio::test]
async fn mainline_choices_must_fit_the_commit() {
    let mut f = fixture(false).await;
    f.bench
        .repository
        .git(&["merge", "--quiet", "--no-edit", "--no-ff", "feature"])
        .await;
    let merged = f.bench.repository.head().await;
    f.bench.repository.git(&["checkout", "--quiet", "feature"]).await;
    let observed = f.bench.observe(Box::new(|_| None));
    let before = f.bench.state().await;
    let mainline = |parent| Choice {
        mainline: Some(parent),
        ..COMMIT
    };
    for (commit, choice, message) in [
        (
            &f.before,
            mainline(1),
            "Mainline parent selection is only valid for a merge commit.",
        ),
        (
            &merged,
            mainline(3),
            "Choose an existing parent of the selected merge commit.",
        ),
        (
            &merged,
            COMMIT,
            "The selected commit is a merge. Choose which parent is the mainline before continuing.",
        ),
    ] {
        for kind in [Kind::CherryPick, Kind::Revert] {
            let preview = f.bench.preview(&of_kind(kind, commit)).await;
            assert_refused(f.bench.run(&action(&preview, choice)).await.0, message);
        }
    }
    // A parent that does not exist only makes the prediction impossible.
    let preview = f
        .bench
        .preview(&Request::CherryPick {
            id: id(),
            commit_id: merged,
            mainline_parent: Some(3),
        })
        .await;
    assert_eq!(
        preview.integration.unwrap().message,
        "Cherry-pick conflicts will be checked when the operation starts."
    );
    assert_eq!(f.bench.state().await, before);
    assert!(observed.mutations().is_empty());
}

#[tokio::test]
async fn an_unknown_commit_is_reported_and_other_objects_are_not_commits() {
    let f = fixture(false).await;
    let tree = f.bench.repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    for unknown in ["0".repeat(40), "a".repeat(64), tree] {
        for request in [pick(&unknown), revert(&unknown), reset(&unknown, Mode::Hard)] {
            assert_refused(
                f.bench.try_preview(&request).await,
                "That commit is no longer available in this repository.",
            );
        }
        let mut vanished = action(&f.bench.preview(&reset(&f.base, Mode::Hard)).await, CONFIRM);
        if let Action::Reset { target_commit_id, .. } = &mut vanished {
            *target_commit_id = unknown;
        }
        assert_refused(
            f.bench.run(&vanished).await.0,
            "That commit is no longer available in this repository.",
        );
    }
    assert_eq!(f.bench.state().await, settled(&f.before, ""));
}

#[tokio::test]
async fn previews_describe_root_commits_and_commits_without_a_subject() {
    let f = fixture(false).await;
    let root = f.bench.preview(&revert(&f.base)).await;
    assert!(root.can_start);
    assert!(root.target_parents.is_empty());
    assert_eq!(
        root.integration.unwrap().message,
        "Revert conflicts will be checked when the operation starts."
    );
    let repository = &f.bench.repository;
    repository.write("silent.txt", "silent\n");
    repository.git(&["add", "--all"]).await;
    repository
        .git(&["commit", "--quiet", "--allow-empty-message", "-m", ""])
        .await;
    let silent = repository.head().await;
    let preview = f.bench.preview(&reset(&silent, Mode::Soft)).await;
    assert_eq!(preview.target_subject, "");
    assert_eq!(
        f.bench.outcome(&action(&preview, COMMIT)).await.message,
        format!("'main' is already at '{}'. Nothing was changed.", &silent[..7])
    );
    // The contract allows subjects of 16,384 units.
    let limit = repository.commit_file("long.txt", "a\n", &"s".repeat(16_384)).await;
    assert!(f.bench.preview(&reset(&limit, Mode::Soft)).await.can_start);
    let over = repository.commit_file("long.txt", "b\n", &"s".repeat(16_385)).await;
    let error = f.bench.try_preview(&reset(&over, Mode::Soft)).await.unwrap_err();
    assert!(matches!(error, Error::Internal(_)), "{error:?}");
}

#[tokio::test]
async fn command_lines_put_only_resolved_ids_after_fixed_options() {
    let choices = [
        COMMIT,
        NO_COMMIT,
        Choice {
            append_origin: true,
            mainline: Some(2),
            ..COMMIT
        },
        Choice {
            append_origin: true,
            mainline: Some(2),
            ..NO_COMMIT
        },
    ];
    for kind in [Kind::CherryPick, Kind::Revert] {
        for choice in choices {
            let mut f = fixture(false).await;
            let repository = &f.bench.repository;
            let commit = if choice.mainline.is_some() {
                repository.git(&["checkout", "--quiet", "-b", "merged"]).await;
                repository
                    .git(&["merge", "--quiet", "--no-edit", "--no-ff", "feature"])
                    .await;
                let merged = repository.head().await;
                repository.git(&["checkout", "--quiet", "main"]).await;
                merged
            } else {
                f.source.clone()
            };
            let preview = f.bench.preview(&of_kind(kind, &commit)).await;
            let observed = f.bench.observe(Box::new(|command| {
                (command.starts_with("cherry-pick") || command.starts_with("revert"))
                    .then(|| Error::internal("Not run."))
            }));
            let (_, record) = f.bench.run(&action(&preview, choice)).await;
            let command = if kind == Kind::CherryPick {
                "cherry-pick"
            } else {
                "revert"
            };
            let mut expected = vec![command, if choice.no_commit { "--no-commit" } else { "--no-edit" }];
            if choice.append_origin && kind == Kind::CherryPick {
                expected.push("-x");
            }
            if choice.mainline.is_some() {
                expected.extend(["-m", "2"]);
            }
            let revision = if choice.no_commit {
                format!("{commit}^!")
            } else {
                commit
            };
            expected.push(&revision);
            assert_eq!(observed.mutations(), [expected.clone()]);
            let shown: Vec<String> = expected
                .iter()
                .map(|argument| serde_json::to_string(argument).unwrap())
                .collect();
            assert_eq!(record.command, format!("git {}", shown.join(" ")));
            let options = observed.options_of(command);
            assert_eq!(
                options.env,
                [
                    ("GIT_EDITOR".to_owned(), ":".into()),
                    ("GIT_SEQUENCE_EDITOR".to_owned(), ":".into())
                ]
            );
            assert_eq!(options.timeout_ms, Some(600_000));
            assert_eq!(options.max_output_bytes, Some(8 * 1024 * 1024));
            assert!(options.cancel.is_some());
        }
    }
    for mode in MODES {
        let mut f = fixture(false).await;
        let observed = f.bench.observe(Box::new(|_| None));
        f.bench.succeed(&reset(&f.base, mode), COMMIT).await;
        assert_eq!(
            observed.mutations(),
            [git_args![
                "reset",
                "--no-recurse-submodules",
                format!("--{}", mode.as_str()),
                f.base.as_str()
            ]]
        );
        assert!(observed.options_of("reset").cancel.is_some());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn no_configured_editor_is_ever_started() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    let marker = repository.sibling("editor-started");
    let editor = format!("touch '{}'; sleep 600; :", marker.display());
    repository.git(&["config", "core.editor", &editor]).await;
    repository.git(&["config", "sequence.editor", &editor]).await;
    f.bench.succeed(&pick(&f.source), COMMIT).await;
    let picked = repository.head().await;
    f.bench.succeed(&revert(&picked), COMMIT).await;
    f.bench.succeed(&revert(&f.before), NO_COMMIT).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn a_failure_of_git_itself_is_classified_and_other_errors_are_returned() {
    for (request, failing) in [(0, "cherry-pick"), (1, "revert"), (2, "reset")] {
        let mut f = fixture(false).await;
        let request = match request {
            0 => pick(&f.source),
            1 => revert(&f.before),
            _ => reset(&f.base, Mode::Mixed),
        };
        let preview = f.bench.preview(&request).await;
        let before = f.bench.state().await;
        f.bench.observe(Box::new(move |command| {
            command.starts_with(failing).then(|| GitError::Timeout.into())
        }));
        let outcome = f.bench.outcome(&action(&preview, COMMIT)).await;
        assert_failed(
            &outcome,
            FailureReason::Timeout,
            &if failing == "reset" {
                "Git took too long to reset. Nothing was changed.".to_owned()
            } else {
                format!("Git stopped responding during {failing}. Refresh the repository to see what it changed.")
            },
        );
        f.bench.observe(Box::new(move |command| {
            command.starts_with(failing).then(|| Error::internal("Something else."))
        }));
        let error = f.bench.run(&action(&preview, COMMIT)).await.0.unwrap_err();
        assert_eq!(error.to_string(), "Something else.");
        assert_eq!(f.bench.state().await, before);
    }
}

#[cfg(unix)]
fn hook(repository: &TempRepo, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = repository.git_dir().join("hooks").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_refuses_the_commit_leaves_the_pick_in_progress() {
    // The hook's words must not turn its refusal into a conflict or into blocked local changes.
    for words in [
        "commit refused",
        "CONFLICT: could not apply",
        "local changes would be overwritten",
    ] {
        let f = fixture(false).await;
        hook(
            &f.bench.repository,
            "prepare-commit-msg",
            &format!("echo '{words}' >&2; exit 1"),
        );
        f.bench.repository.write("note.txt", "untracked\n");
        let outcome = f.bench.perform(&pick(&f.source), AUTOSTASH).await;
        assert_failed(
            &outcome,
            FailureReason::Other,
            "Git could not complete the cherry-pick. Its output is shown below. It is still in progress. Continue or abort it from Recovery. Your saved changes are kept in Recovery and will be reapplied when the cherry-pick is continued or aborted there.",
        );
        assert!(outcome.output.contains(words));
        assert_eq!(
            f.bench.state().await,
            State {
                stashes: 1,
                copies: 1,
                markers: vec!["CHERRY_PICK_HEAD"],
                ..settled(&f.before, "A  feature.txt")
            }
        );
        // The saved changes come back when the operation ends.
        f.bench.recover(RepositoryRecoveryAction::Abort, None).await;
        assert_eq!(f.bench.repository.read("note.txt"), "untracked\n");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_revert_commit_is_rolled_back_because_git_leaves_nothing_to_abort() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    // While the operation runs, somebody edits another file and creates one.
    hook(
        repository,
        "prepare-commit-msg",
        "echo 'later edit' > value.txt; echo later > later.txt; exit 1",
    );
    let outcome = f.bench.perform(&revert(&f.before), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::Other,
        "Git could not complete the revert. Its output is shown below. What it had already applied was rolled back.",
    );
    assert_eq!(f.bench.state().await, settled(&f.before, " M value.txt\n?? later.txt"));
    assert_eq!(repository.read("main.txt"), "main\n");
    assert_eq!(repository.read("value.txt"), "later edit\n");

    // Saved local changes come back after the rollback.
    repository.git(&["checkout", "--quiet", "value.txt"]).await;
    std::fs::remove_file(repository.path.join("later.txt")).unwrap();
    hook(repository, "prepare-commit-msg", "exit 1");
    edit(repository, "value.txt").await;
    let outcome = f.bench.perform(&revert(&f.before), AUTOSTASH).await;
    assert_eq!(outcome.failure_reason, Some(FailureReason::Other));
    assert_eq!(
        f.bench.state().await,
        State {
            stashes: 1,
            copies: 1,
            ..settled(&f.before, "MM value.txt\n?? note.txt")
        }
    );
    assert_eq!(repository.read("value.txt"), "unstaged edit\n");
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_is_rolled_back_when_somebody_else_staged_a_file_meanwhile() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    hook(
        repository,
        "prepare-commit-msg",
        "echo theirs > theirs.txt; git add theirs.txt; exit 1",
    );
    let outcome = f.bench.perform(&revert(&f.before), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::Other,
        "Git could not complete the revert. Its output is shown below. Its partial changes are still staged. Review them in Local Changes.",
    );
    assert_eq!(f.bench.state().await, settled(&f.before, "D  main.txt\nA  theirs.txt"));
    assert_eq!(repository.read("theirs.txt"), "theirs\n");
}

/// Git whose words say nothing, as an unknown language would.
struct Speechless(Arc<GitRunner>);

#[async_trait]
impl GitRun for Speechless {
    fn executable(&self) -> String {
        self.0.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.0.run(args, options).await.map_err(|error| match error {
            Error::Git(GitError::Command(mut command)) => {
                command.stdout = b"???".to_vec();
                command.stderr = "???".to_owned();
                GitError::Command(command).into()
            }
            error => error,
        })
    }

    async fn version(&self) -> Result<GitVersion> {
        self.0.version().await
    }
}

#[tokio::test]
async fn conflicts_are_recognised_whatever_git_says() {
    for choice in [COMMIT, NO_COMMIT] {
        let mut f = fixture(true).await;
        f.bench.runner = Arc::new(Speechless(f.bench.repository.runner.clone()));
        let outcome = f.bench.perform(&pick(&f.source), choice).await;
        assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
        assert_eq!(outcome.output, "???\n???");

        let (mut bench, target, _) = revert_conflict_fixture().await;
        bench.runner = Arc::new(Speechless(bench.repository.runner.clone()));
        let outcome = bench.perform(&revert(&target), choice).await;
        assert_eq!(outcome.failure_reason, Some(FailureReason::Conflict));
    }
}

#[tokio::test]
async fn a_reset_that_changes_nothing_says_so() {
    for mode in MODES {
        let f = fixture(false).await;
        let repository = &f.bench.repository;
        repository.write("note.txt", "untracked\n");
        let outcome = f.bench.succeed(&reset(&f.before, mode), COMMIT).await;
        assert_eq!(
            outcome.message,
            "'main' is already at 'Main change'. Nothing was changed."
        );
        assert_eq!(f.bench.state().await, settled(&f.before, "?? note.txt"));

        // Unstaged edits are nothing to a soft or mixed reset, and discarded by a hard one.
        repository.write("value.txt", "working\n");
        let outcome = f.bench.succeed(&reset(&f.before, mode), CONFIRM).await;
        assert_eq!(outcome.message.contains("Nothing was changed."), mode != Mode::Hard);
        assert_eq!(outcome.message.contains("A Recovery copy"), mode == Mode::Hard);
        if mode == Mode::Hard {
            continue;
        }
        // Unstaging is a change, that of an intent-to-add entry included.
        for args in [["add", "value.txt"], ["add", "-Nnote.txt"]] {
            let args = if args[1].starts_with('-') {
                vec!["add", "--intent-to-add", "note.txt"]
            } else {
                args.to_vec()
            };
            repository.git(&args).await;
            let outcome = f.bench.succeed(&reset(&f.before, mode), COMMIT).await;
            assert_eq!(outcome.message.contains("Nothing was changed."), mode == Mode::Soft);
            repository.git(&["reset", "--quiet"]).await;
        }
    }
}

#[test]
fn a_note_survives_the_limit_of_an_operation_message() {
    assert_eq!(with_note("Done.", " Note."), "Done. Note.");
    let long = with_note(&"é".repeat(2_000), " Note.");
    assert_eq!(utf16_len(&long), 512);
    assert!(long.ends_with("é… Note."));
    assert_eq!(utf16_len(&with_note(&"s".repeat(506), " Note.")), 512);
}

/// Starts the action, waits until a hook has created `.git/held`, and cancels it.
#[cfg(unix)]
async fn cancel_midway(bench: &Bench, action: &Action) -> (Result<OperationOutcome>, RepositoryOperation) {
    let registry = OperationRegistry::default();
    let (operation, slot) = bench.start(&registry, action).await;
    let held = bench.repository.git_dir().join("held");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !held.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Git reaches the hook");
    registry.cancel(OWNER, &operation).unwrap();
    tokio::time::timeout(Duration::from_secs(30), registry.settled())
        .await
        .expect("cancelling ends the operation");
    let record = registry.get(&operation).unwrap();
    sample("repositoryOperationSchema", &record);
    let result = slot.lock().unwrap().take().unwrap();
    (result, record)
}

/// Runs the operation until the hook holds it, cancels it there and removes the hook.
#[cfg(unix)]
async fn cancel_in(bench: &mut Bench, hook_name: &str, request: &Request, choice: Choice) -> OperationOutcome {
    let git_dir = bench.repository.git_dir();
    hook(
        &bench.repository,
        hook_name,
        "if [ -e .git/hold ]; then mv .git/hold .git/held; sleep 60; fi",
    );
    let preview = bench.preview(request).await;
    // Other commands write the index too; only the operation itself is held.
    let hold = git_dir.join("hold");
    bench.observe(Box::new(move |command| {
        if command.starts_with("cherry-pick --no") || command.starts_with("revert --no") {
            std::fs::write(&hold, "").unwrap();
        }
        None
    }));
    let (result, record) = cancel_midway(bench, &action(&preview, choice)).await;
    assert_eq!(record.status, OperationStatus::Cancelled);
    bench.runner = bench.repository.runner.clone();
    std::fs::remove_file(git_dir.join("held")).unwrap();
    std::fs::remove_file(git_dir.join("hooks").join(hook_name)).unwrap();
    let outcome = result.unwrap();
    assert_eq!(outcome.failure_reason, Some(FailureReason::Cancelled));
    assert!(!outcome.succeeded);
    outcome
}

#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_pick_git_can_abort_is_left_to_recovery() {
    for (hook_name, no_commit) in [("prepare-commit-msg", false), ("post-index-change", true)] {
        for autostash in [false, true] {
            let mut f = fixture(false).await;
            if autostash {
                f.bench.repository.write("value.txt", "mine\n");
            }
            let choice = Choice {
                autostash,
                no_commit,
                ..COMMIT
            };
            let outcome = cancel_in(&mut f.bench, hook_name, &pick(&f.source), choice).await;
            let mut message = "The cherry-pick was cancelled. Refresh the repository to see what Git changed. \
                It is still in progress. Continue or abort it from Recovery."
                .to_owned();
            if autostash {
                message.push_str(
                    " Your saved changes are kept in Recovery and will be reapplied when the cherry-pick is \
                     continued or aborted there.",
                );
            }
            assert_eq!(outcome.message, message);
            let state = f.bench.state().await;
            let saved = usize::from(autostash);
            assert_eq!(
                (state.head.as_str(), state.status.as_str(), state.stashes, state.copies),
                (f.before.as_str(), "A  feature.txt", saved, saved)
            );
            assert_eq!(f.bench.recovery().await.pending_operation, Some(Pending::CherryPick));
            f.bench.recover(RepositoryRecoveryAction::Abort, None).await;
            let expected = State {
                stashes: saved,
                copies: saved,
                ..settled(&f.before, if autostash { " M value.txt" } else { "" })
            };
            assert_eq!(f.bench.state().await, expected);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_operation_git_cannot_abort_is_rolled_back() {
    for (hook_name, kind) in [
        ("post-index-change", Kind::CherryPick),
        ("post-index-change", Kind::Revert),
        ("prepare-commit-msg", Kind::Revert),
    ] {
        for autostash in [false, true] {
            let mut f = fixture(false).await;
            if autostash {
                edit(&f.bench.repository, "value.txt").await;
            }
            let commit = if kind == Kind::CherryPick { &f.source } else { &f.before };
            let choice = Choice { autostash, ..COMMIT };
            let outcome = cancel_in(&mut f.bench, hook_name, &of_kind(kind, commit), choice).await;
            assert!(
                outcome.message.contains("What it had already applied was rolled back."),
                "{}",
                outcome.message
            );
            assert!(outcome
                .output
                .starts_with("What it had already applied was rolled back."));
            let saved = usize::from(autostash);
            assert_eq!(
                f.bench.state().await,
                State {
                    stashes: saved,
                    copies: saved,
                    ..settled(&f.before, if autostash { "MM value.txt\n?? note.txt" } else { "" })
                },
                "{hook_name} {kind:?}"
            );
            assert_eq!(f.bench.repository.read("main.txt"), "main\n");
            if autostash {
                assert!(!f.bench.recovery().await.copies[0].pending);
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_after_the_commit_was_made_says_so_and_leaves_no_operation() {
    for kind in [Kind::CherryPick, Kind::Revert] {
        let mut f = fixture(false).await;
        let commit = if kind == Kind::CherryPick { &f.source } else { &f.before };
        let outcome = cancel_in(&mut f.bench, "post-commit", &of_kind(kind, commit), COMMIT).await;
        assert!(outcome.message.ends_with(" The commit had already been made."));
        let head = f.bench.repository.head().await;
        assert_eq!(f.bench.state().await, settled(&head, ""));
        assert_eq!(f.bench.repository.git(&["rev-parse", "HEAD^"]).await, f.before);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_hard_reset_cancelled_midway_is_completed_and_keeps_the_recovery_copy() {
    let mut f = fixture(false).await;
    f.bench.repository.write("value.txt", "mine\n");
    hook(
        &f.bench.repository,
        "post-index-change",
        "if [ -e .git/hold ]; then mv .git/hold .git/held; sleep 60; fi",
    );
    let preview = f.bench.preview(&reset(&f.base, Mode::Hard)).await;
    let hold = f.bench.repository.git_dir().join("hold");
    // Only the first reset is held.
    f.bench.observe(Box::new(move |command| {
        if command.starts_with("reset") && !hold.with_file_name("held").exists() {
            std::fs::write(&hold, "").unwrap();
        }
        None
    }));
    let (result, record) = cancel_midway(&f.bench, &action(&preview, CONFIRM)).await;
    // Git had already replaced the files, but not moved the branch.
    let outcome = result.unwrap();
    assert!(outcome.succeeded);
    assert_eq!(
        outcome.message,
        "Reset 'main' (hard) to 'Base'. The reset was cancelled after Git had begun to change the repository, so it \
         was completed. A Recovery copy preserves the discarded tracked changes."
    );
    assert_eq!(record.status, OperationStatus::Succeeded);
    let state = f.bench.state().await;
    assert_eq!(
        (state.head.as_str(), state.status.as_str(), state.copies),
        (f.base.as_str(), "", 1)
    );
    assert_eq!(f.bench.repository.read("value.txt"), "base\n");
    let commit = f.bench.recovery().await.copies[0].commit_id.clone().unwrap();
    assert_eq!(
        f.bench.repository.git(&["show", &format!("{commit}:value.txt")]).await,
        "mine"
    );
}

const HIDDEN: &str = ", so a hard reset could overwrite them without a Recovery copy. Clear that setting with \
    git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them.";

/// The hard reset is previewed as impossible, refused with `message`, and changes nothing.
async fn assert_hard_reset_refused(bench: &mut Bench, target: &str, message: &str) {
    let before = bench.state().await;
    let preview = bench.preview(&reset(target, Mode::Hard)).await;
    assert!(!preview.can_start);
    assert_eq!(preview.message, message);
    let observed = bench.observe(Box::new(|_| None));
    assert_refused(bench.run(&action(&preview, CONFIRM)).await.0, message);
    assert!(observed.mutations().is_empty());
    assert_eq!(bench.state().await, before);
    bench.runner = bench.repository.runner.clone();
}

/// What Git itself does on a hard reset with an edit in `value.txt`, which status hides:
/// `None` when it refuses, otherwise the content left in the file.
async fn plain_hard_reset(repository: &TempRepo, target: &str) -> Option<String> {
    match repository.try_git(&["reset", "--hard", target]).await {
        Ok(_) => Some(repository.read("value.txt")),
        Err(_) => None,
    }
}

#[tokio::test]
async fn hard_reset_refuses_edits_git_was_told_to_ignore() {
    let assume: &[&str] = &["--assume-unchanged"];
    let skip: &[&str] = &["--skip-worktree"];
    let both: &[&str] = &["--assume-unchanged", "--skip-worktree"];
    for (marks, entry_changes, git_does) in [
        (assume, false, Some("base\n")),
        (assume, true, None),
        (skip, false, Some("hidden edit\n")),
        (skip, true, None),
        (both, false, Some("hidden edit\n")),
        (both, true, None),
    ] {
        let mut f = fixture(entry_changes).await;
        let repository = &f.bench.repository;
        for mark in marks {
            repository.git(&["update-index", mark, "value.txt"]).await;
        }
        let refused = marks == assume || entry_changes;
        // Without an edit the marked file is no obstacle.
        assert!(f.bench.preview(&reset(&f.base, Mode::Hard)).await.can_start);
        repository.write("value.txt", "hidden edit\n");
        assert_eq!(f.bench.state().await, settled(&f.before, ""), "status hides the edit");
        if refused {
            let message = format!("Git is set to ignore changes to 'value.txt'{HIDDEN}");
            let base = f.base.clone();
            assert_hard_reset_refused(&mut f.bench, &base, &message).await;
            assert_eq!(f.bench.repository.read("value.txt"), "hidden edit\n");
            // The modes that write no files are free to run.
            assert!(f.bench.preview(&reset(&f.base, Mode::Mixed)).await.can_start);
            // The refusal is needed: Git replaces the edit, or fails halfway through the operation.
            assert_eq!(
                plain_hard_reset(&f.bench.repository, &f.base).await.as_deref(),
                git_does,
                "{marks:?} {entry_changes}"
            );
        } else {
            f.bench.succeed(&reset(&f.base, Mode::Hard), COMMIT).await;
            assert_eq!(f.bench.repository.head().await, f.base);
            assert_eq!(Some(f.bench.repository.read("value.txt").as_str()), git_does);
        }
    }
}

#[tokio::test]
async fn a_marked_file_without_an_edit_does_not_stop_a_hard_reset() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        // Unedited, and missing as in a sparse checkout.
        for missing in [false, true] {
            let f = fixture(false).await;
            let repository = &f.bench.repository;
            repository.git(&["update-index", mark, "value.txt"]).await;
            if missing {
                std::fs::remove_file(repository.path.join("value.txt")).unwrap();
            }
            f.bench.succeed(&reset(&f.base, Mode::Hard), COMMIT).await;
            assert_eq!(f.bench.state().await, settled(&f.base, ""));
        }
    }
}

#[tokio::test]
async fn a_hidden_edit_refusal_names_three_files_and_fits_the_contract() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("value.txt", "base\n", "Base").await;
    let mut bench = Bench::new(repository);
    for (length, whole) in [(1, true), (LONG_NAME, false)] {
        for index in 0..5 {
            let name = format!("{index}{}", "n".repeat(length));
            bench.repository.commit_file(&name, "committed\n", "File").await;
            bench
                .repository
                .git(&["update-index", "--assume-unchanged", &name])
                .await;
            bench.repository.write(&name, "mine\n");
        }
        let head = bench.repository.head().await;
        let preview = bench.preview(&reset(&head, Mode::Hard)).await;
        assert!(preview.message.ends_with(HIDDEN), "{}", preview.message);
        if whole {
            assert!(preview.message.contains(" '0n', '1n', '2n' and 2 more, so"));
        } else {
            assert_eq!(utf16_len(&preview.message), 512);
        }
        let message = preview.message.clone();
        assert_hard_reset_refused(&mut bench, &head, &message).await;
        for index in 0..5 {
            let name = format!("{index}{}", "n".repeat(length));
            bench
                .repository
                .git(&["update-index", "--no-assume-unchanged", &name])
                .await;
        }
        bench.repository.git(&["reset", "--quiet", "--hard", &base]).await;
    }
}

#[tokio::test]
async fn a_hard_reset_is_refused_when_the_marked_files_cannot_be_checked() {
    const UNCHECKED: &str = "The files Git is set to ignore changes to could not be checked for edits, \
        so a hard reset could overwrite them without a Recovery copy.";
    for failing in ["ls-files -v", "cat-file --batch-check", "hash-object"] {
        for error in [
            GitError::Timeout,
            GitError::OutputLimit(crate::error::OutputStream::Stdout),
        ] {
            let mut f = fixture(false).await;
            f.bench
                .repository
                .git(&["update-index", "--assume-unchanged", "value.txt"])
                .await;
            let before = f.bench.state().await;
            let reviewed = f.bench.preview(&reset(&f.base, Mode::Hard)).await;
            let observed = f.bench.observe(Box::new(move |command| {
                command.starts_with(failing).then(|| error.clone().into())
            }));
            let preview = f.bench.preview(&reset(&f.base, Mode::Hard)).await;
            assert_eq!(
                (preview.can_start, preview.message.as_str()),
                (false, UNCHECKED),
                "{failing}"
            );
            assert_refused(f.bench.run(&action(&reviewed, CONFIRM)).await.0, UNCHECKED);
            assert!(observed.mutations().is_empty());
            assert_eq!(f.bench.state().await, before);
        }
    }
}

async fn hidden(repository: &TempRepo) -> Vec<(String, bool)> {
    read_hidden_edits(&*repository.runner, &repository.path, read_options(&repository.path))
        .await
        .unwrap()
        .into_iter()
        .map(|edit| (edit.path, edit.skip_worktree))
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn hidden_edits_are_compared_the_way_git_stores_content() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let link = |target: &str, name: &str| {
        let path = repository.path.join(name);
        let _ = std::fs::remove_file(&path);
        symlink(target, path).unwrap();
    };
    repository.write(".gitattributes", "*.crlf text eol=crlf\n");
    let names = [
        "plain",
        "line\nbreak",
        "quo\"te \\ é",
        "text.crlf",
        "dir/deep",
        "same.crlf",
        "becomes-link",
        "becomes-directory",
    ];
    for name in names {
        repository.write(name, "stored\n");
    }
    link("plain", "link");
    link("plain", "same-link");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Files"]).await;
    for name in names.iter().chain(&["link", "same-link"]) {
        repository
            .git(&["update-index", "--assume-unchanged", "--", name])
            .await;
    }
    repository
        .git(&["update-index", "--skip-worktree", "--", "dir/deep"])
        .await;
    // The line endings a checkout writes are not an edit, and neither are the stored ones.
    repository.write("text.crlf", "stored\r\n");
    assert_eq!(hidden(&repository).await, []);

    for name in ["plain", "line\nbreak", "quo\"te \\ é", "text.crlf", "dir/deep"] {
        repository.write(name, "edited\n");
    }
    link("elsewhere", "link");
    link("plain", "becomes-link");
    std::fs::remove_file(repository.path.join("becomes-directory")).unwrap();
    repository.write("becomes-directory/file", "mine\n");
    let mut found = hidden(&repository).await;
    found.sort();
    let mut expected: Vec<(String, bool)> = [
        "plain",
        "line\nbreak",
        "quo\"te \\ é",
        "text.crlf",
        "link",
        "becomes-link",
        "becomes-directory",
        "dir/deep",
    ]
    .iter()
    .map(|name| ((*name).to_owned(), *name == "dir/deep"))
    .collect();
    expected.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn only_the_marked_files_are_read_to_find_hidden_edits() {
    let mut f = fixture(false).await;
    let observed = f.bench.observe(Box::new(|_| None));
    f.bench.preview(&reset(&f.base, Mode::Hard)).await;
    let commands = |observed: &Observed| -> Vec<String> {
        let calls = observed.calls.lock().unwrap();
        calls.iter().map(|(args, _)| args.join(" ")).collect()
    };
    let count =
        |commands: &[String], prefix: &str| commands.iter().filter(|command| command.starts_with(prefix)).count();
    let unmarked = commands(&observed);
    assert_eq!(count(&unmarked, "ls-files -v"), 1);
    assert_eq!(count(&unmarked, "hash-object") + count(&unmarked, "cat-file"), 0);
}

#[tokio::test]
async fn obstacles_ignore_case_where_the_repository_says_so() {
    for (committed, private) in [
        ("private.txt", "Private.TXT"),
        ("private/file.txt", "PRIVATE"),
        ("private", "Private/deep/file.txt"),
        // Git folds ASCII letters only. The file system folds these too.
        ("änderung.txt", "Änderung.txt"),
    ] {
        let repository = TempRepo::init().await;
        repository.commit_file("value.txt", "base\n", "Base").await;
        repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
        let target = repository.commit_file(committed, "committed\n", "Target").await;
        repository.git(&["checkout", "--quiet", "main"]).await;
        repository.write(private, "untracked personal data\n");
        let mut bench = Bench::new(repository);
        for setting in ["false", "true"] {
            bench.repository.git(&["config", "core.ignorecase", setting]).await;
            let preview = bench.preview(&reset(&target, Mode::Hard)).await;
            assert_eq!(preview.can_start, setting == "false", "{private}");
            if setting == "true" {
                assert!(
                    preview.message.contains(&format!("files: {private}. Move")),
                    "the name as it is on disk: {}",
                    preview.message
                );
                let observed = bench.observe(Box::new(|_| None));
                assert_refused(
                    bench.run(&action(&preview, CONFIRM)).await.0,
                    "Hard reset would overwrite untracked or ignored files. Move or save them before resetting.",
                );
                assert!(observed.mutations().is_empty());
            }
        }
        bench.runner = bench.repository.runner.clone();
        bench.repository.git(&["config", "--unset", "core.ignorecase"]).await;
        assert!(bench.preview(&reset(&target, Mode::Hard)).await.can_start);
    }
}

#[test]
fn output_tells_why_a_reset_was_refused() {
    let failure = |output: &str| -> Error {
        GitError::Command(Box::new(crate::error::GitCommandError {
            args: Vec::new(),
            signal: None,
            exit_code: Some(1),
            stdout: Vec::new(),
            stderr: output.to_owned(),
        }))
        .into()
    };
    for (output, reset) in [
        (
            "error: Your local changes to the following files would be overwritten by merge:",
            FailureReason::LocalChanges,
        ),
        ("error: Cannot reset with unmerged paths", FailureReason::LocalChanges),
        ("fatal: bad object", FailureReason::Other),
    ] {
        let outcome = reset_failure(failure(output)).unwrap();
        assert_failed(
            &outcome,
            reset,
            "Git could not complete the reset. Its output is shown below.",
        );
    }
}

fn parse<T: serde::de::DeserializeOwned + Validate>(value: &Value) -> bool {
    serde_json::from_value::<T>(value.clone()).is_ok_and(|parsed| parsed.validate().is_ok())
}

fn with(value: &Value, key: &str, replacement: Value) -> Value {
    let mut changed = value.clone();
    changed[key] = replacement;
    changed
}

fn without(value: &Value, key: &str) -> Value {
    let mut changed = value.clone();
    changed.as_object_mut().unwrap().remove(key);
    changed
}

#[test]
fn requests_are_validated_like_the_contract() {
    let commit = "d".repeat(40);
    let token = "e".repeat(64);
    let previews = [
        json!({ "kind": "cherry-pick", "id": id(), "commitId": commit, "mainlineParent": 128 }),
        json!({ "kind": "revert", "id": id(), "commitId": "d".repeat(64), "mainlineParent": 1 }),
        json!({ "kind": "reset", "id": id(), "targetCommitId": commit, "mode": "mixed" }),
    ];
    for value in &previews {
        assert!(parse::<Request>(value));
        sample("repositoryHistoryOperationPreviewRequestSchema", value);
        let target = if value["kind"] == "reset" {
            "targetCommitId"
        } else {
            "commitId"
        };
        for (key, wrong) in [
            ("id", json!("repo-1")),
            (target, json!("HEAD")),
            (target, json!("--hard")),
            (target, json!("D".repeat(40))),
            ("kind", json!("rebase")),
            ("force", json!(true)),
        ] {
            assert!(!parse::<Request>(&with(value, key, wrong)), "{key}");
        }
    }
    for wrong in [json!(0), json!(129), json!(-1), json!(1.5), json!("1"), Value::Null] {
        assert!(!parse::<Request>(&with(&previews[0], "mainlineParent", wrong)));
    }
    assert!(parse::<Request>(&without(&previews[1], "mainlineParent")));
    assert!(!parse::<Request>(&with(&previews[2], "mode", json!("keep"))));
    assert!(!parse::<Request>(&with(&previews[2], "mainlineParent", json!(1))));

    let actions = [
        json!({ "kind": "cherry-pick", "commitId": commit, "snapshot": token, "commitChanges": true,
            "appendOrigin": false, "mainlineParent": 2, "autostash": true, "changesSnapshot": token }),
        json!({ "kind": "revert", "commitId": commit, "snapshot": token, "commitChanges": false,
            "mainlineParent": 1, "autostash": true, "changesSnapshot": token }),
        json!({ "kind": "reset", "targetCommitId": commit, "mode": "hard", "snapshot": token,
            "changesSnapshot": token, "confirmDiscard": true }),
    ];
    for value in &actions {
        assert!(parse::<Action>(value));
        sample("repositoryHistoryOperationActionSchema", value);
        let request = json!({ "id": id(), "action": value });
        assert!(parse::<RepositoryHistoryOperationRequest>(&request));
        for (key, wrong) in [("id", json!("x")), ("extra", json!(1))] {
            assert!(!parse::<RepositoryHistoryOperationRequest>(&with(&request, key, wrong)));
        }
        let target = if value["kind"] == "reset" {
            "targetCommitId"
        } else {
            "commitId"
        };
        for (key, wrong) in [
            (target, json!("HEAD")),
            (target, json!("-n")),
            ("snapshot", json!("d".repeat(40))),
            ("changesSnapshot", json!("")),
            ("changesSnapshot", Value::Null),
            ("extra", json!(1)),
        ] {
            let wrong = with(value, key, wrong);
            assert!(!parse::<Action>(&wrong), "{key}");
            assert!(!parse::<RepositoryHistoryOperationRequest>(
                &json!({ "id": id(), "action": wrong })
            ));
        }
        assert!(!parse::<Action>(&without(value, "snapshot")));
    }
    for value in &actions[..2] {
        // Stashing needs the token of what will be stashed; without it the token is optional.
        let unreviewed = without(value, "changesSnapshot");
        assert!(!parse::<Action>(&unreviewed));
        assert!(parse::<Action>(&with(&unreviewed, "autostash", json!(false))));
        for parent in [json!(0), json!(129)] {
            assert!(!parse::<Action>(&with(value, "mainlineParent", parent)));
        }
        assert!(!parse::<Action>(&without(value, "commitChanges")));
    }
    assert!(!parse::<Action>(&without(&actions[0], "appendOrigin")));
    assert!(!parse::<Action>(&with(&actions[1], "appendOrigin", json!(true))));
    assert!(!parse::<Action>(&without(&actions[2], "confirmDiscard")));
    assert!(parse::<Action>(&without(&actions[2], "changesSnapshot")));
}

/// Git replaces an ignored file without a word when the change adds a file of that name.
#[tokio::test]
async fn an_ignored_file_in_the_way_stops_a_pick_and_a_revert_before_they_start() {
    let repository = TempRepo::with_commit().await;
    let added = repository.commit_file("built", "tracked\n", "track built").await;
    repository.git(&["rm", "--quiet", "built"]).await;
    let removed = repository.commit_file("other", "other\n", "stop tracking built").await;
    repository.ignore("built");
    repository.write("built", "mine\n");
    let bench = Bench::new(repository);
    let before = bench.state().await;
    for (request, what) in [(pick(&added), "cherry-pick"), (revert(&removed), "revert")] {
        for choice in [COMMIT, NO_COMMIT] {
            let outcome = bench.perform(&request, choice).await;
            assert_failed(
                &outcome,
                FailureReason::LocalChanges,
                &format!(
                    "Git ignores 'built' here, and the {what} would overwrite it, so it was not started. Move or \
                     rename it first, then try again."
                ),
            );
            assert_eq!(bench.state().await, before);
            assert_eq!(bench.repository.read("built"), "mine\n");
        }
    }
}

/// Nothing is said to be changed when the reset did not get that far, and it is not repeated.
#[tokio::test]
async fn a_reset_that_was_stopped_before_it_changed_anything_says_so() {
    type Failure = fn() -> GitError;
    let errors: [(Failure, FailureReason, &str); 2] = [
        (
            || GitError::Cancelled,
            FailureReason::Cancelled,
            "The reset was cancelled. Nothing was changed.",
        ),
        (
            || GitError::Timeout,
            FailureReason::Timeout,
            "Git took too long to reset. Nothing was changed.",
        ),
    ];
    for mode in [Mode::Soft, Mode::Mixed, Mode::Hard] {
        for (error, reason, message) in &errors {
            let mut f = fixture(false).await;
            f.bench.repository.write("value.txt", "mine\n");
            let preview = f.bench.preview(&reset(&f.base, mode)).await;
            let error = *error;
            let observed = f.bench.observe(Box::new(move |command| {
                command.starts_with("reset").then(|| error().into())
            }));
            let outcome = f.bench.outcome(&action(&preview, CONFIRM)).await;
            assert_failed(&outcome, *reason, message);
            let resets = observed.mutations().iter().filter(|args| args[0] == "reset").count();
            assert_eq!(resets, 1);
            assert_eq!(f.bench.repository.read("value.txt"), "mine\n");
            assert_eq!(f.bench.repository.head().await, f.before);
        }
    }
}

/// The folder of a submodule stays, so there is no copy of it. What was staged for it is told.
#[tokio::test]
async fn a_hard_reset_names_the_staged_commit_of_a_submodule() {
    let f = fixture(false).await;
    let repository = &f.bench.repository;
    let staged = "1234567890abcdef1234567890abcdef12345678";
    std::fs::create_dir_all(repository.path.join("libs/module")).unwrap();
    let entry = format!("160000,{},libs/module", f.base);
    repository.git(&["update-index", "--add", "--cacheinfo", &entry]).await;
    repository
        .git(&["commit", "--quiet", "--message", "Add a submodule"])
        .await;
    let head = repository.head().await;
    let entry = format!("160000,{staged},libs/module");
    repository.git(&["update-index", "--cacheinfo", &entry]).await;
    let outcome = f.bench.succeed(&reset(&head, Mode::Hard), CONFIRM).await;
    assert!(
        outcome
            .message
            .ends_with(" No longer staged: 1234567 for 'libs/module'. The folders of submodules stay as they are."),
        "{}",
        outcome.message
    );
    assert!(outcome.output.contains(&format!("libs/module: {staged} was staged")));
    assert!(repository.path.join("libs/module").is_dir());
}

#[tokio::test]
async fn a_pick_that_stops_at_conflicts_git_resolved_itself_says_so() {
    let repository = TempRepo::init().await;
    repository.commit_file("value.txt", "base\n", "Base").await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let source = repository.commit_file("value.txt", "feature\n", "Feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let before = repository.commit_file("value.txt", "main\n", "Main").await;
    repository.git(&["config", "rerere.enabled", "true"]).await;
    repository.git(&["config", "rerere.autoUpdate", "true"]).await;
    assert!(repository.try_git(&["cherry-pick", &source]).await.is_err());
    repository.write("value.txt", "both\n");
    repository.git(&["add", "value.txt"]).await;
    repository.git(&["commit", "--quiet", "--message", "Picked"]).await;
    repository.git(&["reset", "--quiet", "--hard", &before]).await;
    let bench = Bench::new(repository);
    let outcome = bench.perform(&pick(&source), COMMIT).await;
    assert_failed(
        &outcome,
        FailureReason::Conflict,
        "Cherry-pick stopped. Git resolved and staged the conflicts as they were resolved before. Review them in Local \
         Changes, then continue or abort from Recovery.",
    );
    bench.recover(RepositoryRecoveryAction::Continue, None).await;
    assert_eq!(bench.repository.read("value.txt"), "both\n");
}
