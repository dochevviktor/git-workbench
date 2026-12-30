use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::dto::{OperationKind, OperationSource, OperationStatus};
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitVersion};
use crate::operations::{OperationDescriptor, OperationRegistry};
use crate::repositories::commit::{
    commit_changes, read_commit_context, CommitContextInput, RepositoryCommitContext, RepositoryCommitRequest,
    RepositoryCommitResult,
};
use crate::repositories::interactive_rebase_artifacts::INTERACTIVE_REBASE_ARTIFACT_ROOT;
use crate::repositories::pending_operation::RebaseEditState;
use crate::repositories::rebase_sequence_editor::{shell_quote, MERGE_PLACEHOLDER};
use crate::repositories::recovery::{
    recover, RepositoryRecoveryAction as Action, RepositoryRecoveryRequest, RepositoryRecoveryState,
};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

use RepositoryInteractiveRebaseCommand::{Drop, Edit, Fixup, Pick, Reword, Squash};

type Plan = RepositoryInteractiveRebasePlan;
type Row = RepositoryInteractiveRebaseRow;

const PAUSED: &str = "Interactive rebase paused. Review the repository state and continue or abort from Recovery.";
const CONFLICTS: &str =
    "Interactive rebase stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.";
const CANCELLED: &str =
    "Interactive rebase was cancelled. Refresh the repository and inspect Recovery before retrying.";
const NOT_COMPLETED: &str = "Git could not complete the interactive rebase. Its output is shown below.";
const STALE: &str = "The repository changed after the rebase plan was read. Review the plan again.";
const SAVED: &str = " The saved changes are available in Recovery.";
const NAMES: [&str; 6] = ["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta"];

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

/// A running operation, for the handle its work would receive.
async fn operation() -> (OperationRegistry, OperationHandle) {
    let registry = OperationRegistry::new(crate::clock::system_clock());
    let (sender, receiver) = tokio::sync::oneshot::channel();
    registry
        .start(
            OperationDescriptor {
                owner_id: 1,
                repository_id: repository_id(),
                kind: OperationKind::Rebase,
                source: OperationSource::User,
                title: "Interactive rebase".to_owned(),
                command: "git rebase --interactive".to_owned(),
            },
            |handle| async move {
                let _ = sender.send(handle);
                std::future::pending().await
            },
        )
        .unwrap();
    (registry, receiver.await.unwrap())
}

/// One worktree with the services an interactive rebase meets there.
struct Fixture {
    repository: TempRepo,
    git_dir: PathBuf,
    base: String,
}

impl Fixture {
    /// `main` with `Base` and six commits that each add a file.
    async fn new() -> Self {
        let repository = TempRepo::init().await;
        let base = repository.commit_file("base.txt", "base\n", "Base").await;
        for name in NAMES {
            let path = format!("{}.txt", name.to_lowercase());
            repository
                .commit_file(&path, format!("{name}\n"), &format!("Add {name}"))
                .await;
        }
        let git_dir = repository.git_dir();
        Self {
            repository,
            git_dir,
            base,
        }
    }

    /// `topic` from `Base` with two commits that write the same file.
    async fn colliding() -> Self {
        let f = Self::new().await;
        f.git(&["checkout", "--quiet", "-b", "topic", &f.base]).await;
        f.repository.commit_file("collision.txt", "one\n", "A").await;
        f.repository.commit_file("collision.txt", "two\n", "B").await;
        f
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    fn runner(&self) -> &dyn GitRun {
        &*self.repository.runner
    }

    fn context<'a>(&'a self, id: &'a str) -> InteractiveRebaseContext<'a> {
        InteractiveRebaseContext {
            repository_id: id,
            cwd: &self.repository.path,
            git_dir: &self.git_dir,
        }
    }

    async fn try_plan(&self, request: RepositoryInteractiveRebasePlanRequest) -> Result<Plan> {
        let request = RepositoryInteractiveRebasePlanRequest {
            id: repository_id(),
            ..request
        };
        if request.validate().is_ok() {
            sample("repositoryInteractiveRebasePlanRequestSchema", &request);
        }
        let plan = read_interactive_rebase_plan(self.runner(), self.context(&request.id), &request).await?;
        sample("repositoryInteractiveRebasePlanSchema", &plan);
        Ok(plan)
    }

    async fn plan(&self, onto: Option<&str>) -> Plan {
        self.try_plan(RepositoryInteractiveRebasePlanRequest {
            onto_commit_id: onto.map(str::to_owned),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    async fn start(&self, request: &RepositoryInteractiveRebaseRequest) -> Result<OperationOutcome> {
        self.start_with(self.runner(), request).await
    }

    async fn start_with(
        &self,
        runner: &dyn GitRun,
        request: &RepositoryInteractiveRebaseRequest,
    ) -> Result<OperationOutcome> {
        assert!(request.validate().is_ok());
        sample("repositoryInteractiveRebaseActionSchema", request);
        let (_registry, handle) = operation().await;
        run_interactive_rebase(runner, self.context(&request.id), request, &handle).await
    }

    async fn head(&self) -> RepositoryHead {
        let read = |args: &'static [&'static str]| async move {
            let result = self.repository.try_git(args).await.ok()?;
            Some(result.text().trim().to_owned())
        };
        RepositoryHead::from_parts(
            read(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await,
            read(&["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        )
    }

    async fn recovery(&self) -> RepositoryRecoveryState {
        let (id, head) = (repository_id(), self.head().await);
        let context = RecoveryContext {
            id: &id,
            cwd: &self.repository.path,
            git_dir: &self.git_dir,
            head: &head,
        };
        read_recovery(self.runner(), context).await.unwrap()
    }

    async fn act(&self, action: Action) -> Result<()> {
        let snapshot = self.recovery().await.snapshot;
        self.act_on(snapshot, action).await
    }

    async fn act_on(&self, snapshot: String, action: Action) -> Result<()> {
        let (id, head) = (repository_id(), self.head().await);
        let context = RecoveryContext {
            id: &id,
            cwd: &self.repository.path,
            git_dir: &self.git_dir,
            head: &head,
        };
        let request = RepositoryRecoveryRequest {
            id: id.clone(),
            snapshot,
            action,
            copy_id: None,
        };
        recover(self.runner(), context, &request, &CancellationToken::new())
            .await
            .map(drop)
    }

    async fn commit_input(&self) -> CommitContextInput {
        CommitContextInput {
            repository_id: repository_id(),
            cwd: self.repository.path.clone(),
            git_dir: self.git_dir.clone(),
            head: self.head().await,
        }
    }

    async fn commit_context(&self) -> RepositoryCommitContext {
        read_commit_context(self.runner(), &self.commit_input().await)
            .await
            .unwrap()
    }

    /// Amends the paused commit the way the composer does.
    async fn amend(&self, subject: &str, body: &str) {
        let request = RepositoryCommitRequest {
            id: repository_id(),
            signing: None,
            subject: subject.to_owned(),
            body: body.to_owned(),
            amend: true,
            snapshot: self.commit_context().await.snapshot,
            skip_hooks: false,
        };
        let result = commit_changes(self.runner(), &self.commit_input().await, &request, None, None)
            .await
            .unwrap();
        assert!(
            matches!(result.result, RepositoryCommitResult::Committed { .. }),
            "{result:?}"
        );
    }

    async fn subjects(&self, range: &str) -> String {
        self.git(&["log", "--reverse", "--format=%s", range]).await
    }

    async fn status(&self) -> String {
        self.git(&["status", "--porcelain"]).await
    }

    async fn branch(&self) -> String {
        self.git(&["branch", "--show-current"]).await
    }

    /// Every backup is a record and a reference to the same commit. Returns those commits,
    /// newest first.
    async fn backups(&self) -> Vec<String> {
        let mut commits = Vec::new();
        for backup in read_rebase_backups(&self.git_dir).await.unwrap() {
            assert_eq!(
                self.git(&["rev-parse", &rebase_backup_ref(&backup.id)]).await,
                backup.commit_id
            );
            commits.push(backup.commit_id);
        }
        commits
    }

    /// The names of the files kept for the rebases, without the backup records.
    fn rebase_files(&self) -> Vec<String> {
        let mut names = Vec::new();
        for directory in std::fs::read_dir(self.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT)).unwrap() {
            for file in std::fs::read_dir(directory.unwrap().path()).unwrap() {
                names.push(file.unwrap().file_name().into_string().unwrap());
            }
        }
        names.retain(|name| name != "backup.json");
        names.sort();
        names
    }

    /// Neither a record nor a reference nor a visible branch of a backup exists.
    async fn assert_no_backup(&self) {
        let root = self.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
        assert_eq!(std::fs::read_dir(root).map_or(0, |entries| entries.count()), 0);
        let patterns = ["refs/git-workbench/rebase-backup", "refs/heads/rebase-backup"];
        assert_eq!(self.git(&["for-each-ref", patterns[0], patterns[1]]).await, "");
    }

    /// Nothing a rebase could change is different from `original`, the branch's first commit list.
    async fn assert_untouched(&self, original: &str) {
        assert_eq!(self.repository.head().await, original);
        assert_eq!(self.branch().await, "main");
        assert_eq!(detect_pending_operation(&self.git_dir).await.unwrap(), None);
        assert_eq!(
            self.subjects("HEAD").await,
            "Base\nAdd Alpha\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Epsilon\nAdd Zeta"
        );
    }
}

fn row(plan: &Plan, name: &str, action: RepositoryInteractiveRebaseCommand) -> Row {
    let commit = plan
        .commits
        .iter()
        .find(|commit| commit.subject == format!("Add {name}") || commit.subject == name)
        .unwrap_or_else(|| panic!("no commit {name}"));
    Row {
        action,
        ..Row::from(commit)
    }
}

/// The plan's rows, newest first, with these actions; the others stay as they are.
fn with_actions(plan: &Plan, changes: &[(&str, RepositoryInteractiveRebaseCommand)]) -> Vec<Row> {
    plan.commits
        .iter()
        .map(|commit| {
            let change = changes
                .iter()
                .find(|(name, _)| commit.subject == format!("Add {name}") || commit.subject == *name);
            Row {
                action: change.map_or(commit.action, |(_, action)| *action),
                ..Row::from(commit)
            }
        })
        .collect()
}

fn request(plan: &Plan, actions: Vec<Row>) -> RepositoryInteractiveRebaseRequest {
    RepositoryInteractiveRebaseRequest {
        id: plan.repository_id.clone(),
        onto_commit_id: plan.onto_commit_id.clone(),
        snapshot: plan.snapshot.clone(),
        actions,
        autosquash: false,
        autostash: false,
        update_refs: None,
        backup_branch: None,
        acknowledge_published: None,
        changes_snapshot: None,
    }
}

fn stashing(plan: &Plan, actions: Vec<Row>) -> RepositoryInteractiveRebaseRequest {
    RepositoryInteractiveRebaseRequest {
        autostash: true,
        changes_snapshot: Some(plan.working_changes.snapshot.clone()),
        ..request(plan, actions)
    }
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(result: Result<T>, message: &str) {
    let error = result.unwrap_err();
    let refusal = error.downcast_ref::<InteractiveRebaseRequestError>();
    assert_eq!(
        refusal.map(|refusal| refusal.message.as_str()),
        Some(message),
        "{error:?}"
    );
}

#[track_caller]
fn assert_stale<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.unwrap_err();
    assert!(
        error.downcast_ref::<StaleInteractiveRebasePlanError>().is_some(),
        "{error:?}"
    );
    assert_eq!(error.to_string(), STALE);
}

#[track_caller]
fn assert_stopped(outcome: &OperationOutcome, reason: FailureReason, message: &str) {
    assert!(!outcome.succeeded);
    assert_eq!(
        (outcome.failure_reason, outcome.message.as_str()),
        (Some(reason), message),
        "{}",
        outcome.output
    );
}

#[track_caller]
fn assert_completed(outcome: &OperationOutcome) {
    assert!(outcome.succeeded, "{outcome:?}");
    assert_eq!(outcome.message, "Interactive rebase completed.");
    assert_eq!(outcome.failure_reason, None);
}

type Intercept = Box<dyn Fn(&[String], &RunOptions) -> Option<Result<CommandResult>> + Send + Sync>;

/// Runs Git, except for the commands `intercept` answers, and records what was asked for.
struct Interceptor<'a> {
    runner: &'a dyn GitRun,
    intercept: Intercept,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl<'a> Interceptor<'a> {
    fn new(
        f: &'a Fixture,
        intercept: impl Fn(&[String], &RunOptions) -> Option<Result<CommandResult>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runner: f.runner(),
            intercept: Box::new(intercept),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn called(&self, command: &str) -> bool {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(args, _)| args.iter().any(|argument| argument == command))
    }
}

#[async_trait]
impl GitRun for Interceptor<'_> {
    fn executable(&self) -> String {
        self.runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        match (self.intercept)(args, &options) {
            Some(result) => result,
            None => self.runner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner.version().await
    }
}

fn is_rebase(args: &[String]) -> bool {
    args.iter().any(|argument| argument == "--interactive")
}

fn disk_full() -> Result<CommandResult> {
    Err(std::io::Error::other("disk full").into())
}

// Whole rebases.

#[tokio::test]
async fn protects_a_dependent_branch_that_changes_while_the_rebase_is_paused() {
    for change in ["moved", "checked-out"] {
        let f = Fixture::new().await;
        f.git(&["branch", "dependent", "HEAD~3"]).await;
        let plan = f.plan(Some(&f.base)).await;
        let outcome = f
            .start(&RepositoryInteractiveRebaseRequest {
                update_refs: Some(true),
                ..request(&plan, with_actions(&plan, &[("Gamma", Edit)]))
            })
            .await
            .unwrap();
        assert_stopped(&outcome, FailureReason::Other, PAUSED);
        f.amend("Gamma changed", "").await;
        if change == "moved" {
            f.git(&["update-ref", "refs/heads/dependent", &f.base]).await;
        } else {
            let path = f.repository.sibling("dependent");
            f.git(&["worktree", "add", "--quiet", path.to_str().unwrap(), "dependent"])
                .await;
        }
        let dependent = f.git(&["rev-parse", "dependent"]).await;
        let error = f.act(Action::Continue).await.unwrap_err();
        assert!(error.to_string().contains("Dependent branch"), "{error}");
        assert_eq!(f.git(&["rev-parse", "dependent"]).await, dependent);
        f.act(Action::Abort).await.unwrap();
        f.assert_untouched(&plan.head_commit).await;
        assert_eq!(f.git(&["rev-parse", "dependent"]).await, dependent);
        assert_eq!(f.backups().await, [plan.head_commit]);
    }
}

#[tokio::test]
async fn rewrites_a_root_and_an_empty_commit_without_changing_their_trees_or_author_metadata() {
    let f = Fixture::new().await;
    let options = RunOptions::new(&f.repository.path).env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z");
    f.runner()
        .run(
            &git_args!["commit", "--quiet", "--allow-empty", "-m", "Empty marker"],
            options,
        )
        .await
        .unwrap();
    // An editor of the user's own would fail the rebase if Git ever started one.
    f.git(&["config", "sequence.editor", "false"]).await;
    f.git(&["config", "core.editor", "false"]).await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    let plan = f.plan(None).await;
    let mut actions = with_actions(&plan, &[("Empty marker", Reword), ("Base", Reword)]);
    for action in actions.iter_mut().filter(|action| action.action == Reword) {
        action.subject.push_str(" rewritten");
    }
    assert_completed(&f.start(&request(&plan, actions)).await.unwrap());
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]).await, "8");
    assert_eq!(f.git(&["show", "-s", "--format=%P", "HEAD~7"]).await, "");
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD~7"]).await, "Base rewritten");
    assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
    assert_eq!(f.git(&["diff", "HEAD^", "HEAD"]).await, "");
    assert_eq!(f.git(&["show", "-s", "--format=%at", "HEAD"]).await, "978307200");
    assert_ne!(f.git(&["show", "-s", "--format=%ct", "HEAD"]).await, "978307200");
    assert_eq!(f.branch().await, "main");
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn keeps_the_amended_message_when_an_edit_target_is_subsequently_squashed() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let actions = with_actions(&plan, &[("Alpha", Edit), ("Beta", Fixup), ("Gamma", Squash)]);
    let outcome = f.start(&request(&plan, actions)).await.unwrap();
    assert_stopped(&outcome, FailureReason::Other, PAUSED);
    // The remaining steps still need the message file.
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));
    assert_eq!(f.rebase_files(), ["message-0.txt", "plan.json"]);
    f.amend("User amendment", "Preserved at Edit").await;
    f.act(Action::Continue).await.unwrap();
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~3"]).await,
        "User amendment\n\nPreserved at Edit\n\nAdd Gamma"
    );
    assert_eq!(
        f.git(&["rev-parse", "HEAD^{tree}"]).await,
        f.git(&["rev-parse", &format!("{}^{{tree}}", plan.head_commit)]).await
    );
    assert_eq!(f.rebase_files(), Vec::<String>::new());
}

#[tokio::test]
async fn preserves_external_todo_edits_and_accepts_a_message_identical_amendment() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    f.start(&request(&plan, with_actions(&plan, &[("Alpha", Edit)])))
        .await
        .unwrap();
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));
    f.amend("Add Alpha", "").await;
    let state = f.recovery().await;
    assert_eq!(state.rebase_edit, RebaseEditState::ReadyToContinue);
    let todo = f.git_dir.join("rebase-merge/git-rebase-todo");
    let beta = row(&plan, "Beta", Pick).commit_id;
    let text = std::fs::read_to_string(&todo).unwrap();
    assert!(text.contains(&format!("pick {beta}")), "{text}");
    std::fs::write(&todo, text.replace(&format!("pick {beta}"), &format!("drop {beta}"))).unwrap();
    let error = f.act_on(state.snapshot, Action::Continue).await.unwrap_err();
    assert!(error.to_string().contains("recovery state changed"), "{error}");
    f.act(Action::Continue).await.unwrap();
    assert_eq!(
        f.subjects(&format!("{}..HEAD", f.base)).await,
        "Add Alpha\nAdd Gamma\nAdd Delta\nAdd Epsilon\nAdd Zeta"
    );
    let files = f.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await;
    assert!(!files.contains("beta.txt"));
}

#[tokio::test]
async fn an_interactive_conflict_is_continued_with_the_staged_resolution() {
    let f = Fixture::colliding().await;
    let plan = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&request(&plan, with_actions(&plan, &[("A", Drop)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Conflict, CONFLICTS);
    assert!(outcome.output.contains("CONFLICT"), "{}", outcome.output);
    assert_eq!(f.git(&["rev-parse", "topic"]).await, plan.head_commit);
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));
    assert_eq!(f.recovery().await.conflicted_count, 1);
    f.repository.write("collision.txt", "resolved\n");
    f.git(&["add", "collision.txt"]).await;
    f.act(Action::Continue).await.unwrap();
    assert_eq!(f.git(&["show", "HEAD:collision.txt"]).await, "resolved");
    assert_eq!(f.subjects(&format!("{}..HEAD", f.base)).await, "B");
    assert_eq!(f.status().await, "");
    assert_eq!(f.branch().await, "topic");
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn matches_independently_prepared_commits_and_updates_only_reviewed_eligible_branches() {
    let f = Fixture::new().await;
    let original = f.repository.head().await;
    f.git(&["branch", "beta-tip", "HEAD~4"]).await;
    f.git(&["branch", "gamma-tip", "HEAD~3"]).await;
    f.git(&["branch", "held", "HEAD~2"]).await;
    let held = f.git(&["rev-parse", "held"]).await;
    let worktree = f.repository.sibling("held");
    f.git(&["worktree", "add", "--quiet", worktree.to_str().unwrap(), "held"])
        .await;

    // The expected result, built with ordinary index and commit operations in another repository.
    let expected = f.repository.sibling("expected");
    let in_expected = |args: Vec<String>| {
        let (f, expected) = (&f, &expected);
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            f.repository.git_in(expected, &args).await
        }
    };
    let source = f.repository.path.to_str().unwrap();
    f.git(&["clone", "--quiet", source, expected.to_str().unwrap()]).await;
    in_expected(git_args!["config", "user.name", "Test Author"]).await;
    in_expected(git_args!["config", "user.email", "author@example.test"]).await;
    in_expected(git_args!["checkout", "--quiet", "--detach", f.base.as_str()]).await;
    let message = "Reviewed Alpha\n\nOnly the reviewed combined body";
    for (names, message) in [
        (&["Alpha", "Beta", "Gamma"][..], message),
        (&["Zeta"], "Add Zeta"),
        (&["Delta"], "Add Delta"),
    ] {
        for name in names {
            std::fs::write(
                expected.join(format!("{}.txt", name.to_lowercase())),
                format!("{name}\n"),
            )
            .unwrap();
        }
        in_expected(git_args!["add", "--all"]).await;
        in_expected(git_args!["commit", "--quiet", "-m", message]).await;
    }

    let plan = f.plan(Some(&f.base)).await;
    let branches: Vec<_> = plan
        .dependent_branches
        .iter()
        .map(|branch| (branch.name.as_str(), branch.checked_out))
        .collect();
    assert_eq!(branches, [("beta-tip", false), ("gamma-tip", false), ("held", true)]);
    let actions = vec![
        row(&plan, "Delta", Pick),
        row(&plan, "Epsilon", Drop),
        row(&plan, "Zeta", Pick),
        row(&plan, "Gamma", Squash),
        row(&plan, "Beta", Fixup),
        Row {
            combined_message: Some(message.to_owned()),
            ..row(&plan, "Alpha", Reword)
        },
    ];
    let outcome = f
        .start(&RepositoryInteractiveRebaseRequest {
            update_refs: Some(true),
            backup_branch: Some(true),
            ..request(&plan, actions)
        })
        .await
        .unwrap();
    assert_completed(&outcome);
    let range = format!("{}..HEAD", f.base);
    let signature = ["log", "--reverse", "--format=%T%n%s%n%b%n%an%n%ae", &range];
    assert_eq!(
        f.git(&signature).await,
        in_expected(signature.iter().map(|value| (*value).to_owned()).collect()).await
    );
    assert_eq!(f.git(&["rev-parse", "HEAD~3"]).await, f.base);
    assert_eq!(f.git(&["rev-list", "--min-parents=2", &range]).await, "");
    let combined = f.git(&["rev-parse", "HEAD~2"]).await;
    assert_eq!(f.git(&["rev-parse", "beta-tip"]).await, combined);
    assert_eq!(f.git(&["rev-parse", "gamma-tip"]).await, combined);
    assert_eq!(f.git(&["rev-parse", "held"]).await, held);
    let backups = f.recovery().await.rebase_backups;
    let branch = backups[0].backup_branch.clone().unwrap();
    assert_eq!(branch, format!("rebase-backup/main-{}", &backups[0].id[..8]));
    assert_eq!(f.git(&["rev-parse", &branch]).await, original);
    assert_eq!(f.backups().await, [original]);
}

#[tokio::test]
async fn preserves_merge_topology_and_every_message() {
    let f = Fixture::new().await;
    f.git(&["checkout", "--quiet", "-b", "side", "HEAD~3"]).await;
    f.repository.commit_file("side.txt", "side\n", "Side change").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.git(&["merge", "--no-ff", "--quiet", "-m", "Merge side", "side"])
        .await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    let plan = f.plan(Some(&f.base)).await;
    assert_eq!(plan.merge_commit_count, 1);
    let actions = plan
        .commits
        .iter()
        .map(|commit| Row {
            action: Reword,
            subject: format!("Reviewed {}", commit.subject),
            ..Row::from(commit)
        })
        .collect();
    let outcome = f
        .start(&RepositoryInteractiveRebaseRequest {
            update_refs: Some(true),
            backup_branch: Some(true),
            ..request(&plan, actions)
        })
        .await
        .unwrap();
    assert_completed(&outcome);
    assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
    assert_eq!(
        f.git(&["show", "-s", "--format=%s", "HEAD"]).await,
        "Reviewed Merge side"
    );
    let parents = f.git(&["show", "-s", "--format=%P", "HEAD"]).await;
    assert_eq!(parents.split(' ').count(), 2);
    assert_eq!(
        f.git(&["show", "-s", "--format=%s", "HEAD^2"]).await,
        "Reviewed Side change"
    );
    assert_eq!(
        f.git(&["rev-parse", "side"]).await,
        f.git(&["rev-parse", "HEAD^2"]).await
    );
    assert_eq!(
        f.git(&["rev-parse", "HEAD^1~3"]).await,
        f.git(&["rev-parse", "HEAD^2~1"]).await
    );
    let branch = f.recovery().await.rebase_backups[0].backup_branch.clone().unwrap();
    assert_eq!(f.git(&["rev-parse", &branch]).await, plan.head_commit);
}

#[tokio::test]
async fn a_merge_plan_drops_a_commit_on_a_branch_and_leaves_unreviewed_branches_alone() {
    let f = Fixture::new().await;
    f.git(&["checkout", "--quiet", "-b", "side", "HEAD~3"]).await;
    f.repository.commit_file("side.txt", "side\n", "Side one").await;
    f.repository.commit_file("more.txt", "more\n", "Side two").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.git(&["merge", "--no-ff", "--quiet", "-m", "Merge side", "side"])
        .await;
    let side = f.git(&["rev-parse", "side"]).await;
    let plan = f.plan(Some(&f.base)).await;
    let actions = with_actions(&plan, &[("Side one", Drop), ("Epsilon", Drop)]);
    assert_completed(&f.start(&request(&plan, actions)).await.unwrap());
    assert_eq!(
        f.subjects(&format!("{}..HEAD^1", f.base)).await,
        "Add Alpha\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Zeta"
    );
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD^2"]).await, "Side two");
    let files = f.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await;
    assert!(files.contains("more.txt") && !files.contains("side.txt") && !files.contains("epsilon.txt"));
    assert_eq!(f.git(&["rev-parse", "side"]).await, side);
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn requires_published_history_acknowledgement_and_refuses_moved_references() {
    let f = Fixture::new().await;
    f.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]).await;
    f.git(&["branch", "dependent", "HEAD~2"]).await;
    let plan = f.plan(Some(&f.base)).await;
    assert_eq!(plan.published_commit_count, 6);
    assert_refused(
        f.start(&request(&plan, with_actions(&plan, &[]))).await,
        "This plan contains published commits. Acknowledge the history rewrite after reviewing the warning.",
    );
    f.git(&["update-ref", "refs/remotes/origin/main", &f.base]).await;
    assert_stale(
        f.start(&RepositoryInteractiveRebaseRequest {
            acknowledge_published: Some(true),
            ..request(&plan, with_actions(&plan, &[]))
        })
        .await,
    );
    let reread = f.plan(Some(&f.base)).await;
    f.git(&["branch", "--force", "dependent", "HEAD~1"]).await;
    assert_stale(
        f.start(&RepositoryInteractiveRebaseRequest {
            update_refs: Some(true),
            ..request(&reread, with_actions(&reread, &[]))
        })
        .await,
    );
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.backups().await, Vec::<String>::new());

    // With the acknowledgement, published commits are rewritten.
    f.git(&["update-ref", "refs/remotes/origin/main", "HEAD~3"]).await;
    let plan = f.plan(Some(&f.base)).await;
    assert_eq!(plan.published_commit_count, 3);
    let outcome = f
        .start(&RepositoryInteractiveRebaseRequest {
            acknowledge_published: Some(true),
            ..request(&plan, with_actions(&plan, &[("Alpha", Drop)]))
        })
        .await
        .unwrap();
    assert_completed(&outcome);
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]).await, "6");
}

#[tokio::test]
async fn previews_autosquash_without_losing_edited_messages_and_ignores_rebase_defaults() {
    let f = Fixture::new().await;
    let alpha = f.git(&["rev-parse", "HEAD~5"]).await;
    for message in [format!("fixup! {}", &alpha[..10]), "squash! Add Alpha".to_owned()] {
        f.git(&["commit", "--quiet", "--allow-empty", "-m", &message]).await;
    }
    f.git(&["branch", "untouched", "HEAD~4"]).await;
    let untouched = f.git(&["rev-parse", "untouched"]).await;
    for name in ["rebase.updateRefs", "rebase.autoSquash", "rebase.rebaseMerges"] {
        f.git(&["config", name, "true"]).await;
    }
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[("Zeta", Reword)]);
    actions[2].subject = "Manual Zeta".to_owned();
    let preview = f
        .try_plan(RepositoryInteractiveRebasePlanRequest {
            onto_commit_id: Some(f.base.clone()),
            autosquash: Some(true),
            snapshot: Some(plan.snapshot.clone()),
            actions: Some(actions),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(preview.snapshot, plan.snapshot);
    let shown: Vec<_> = preview
        .commits
        .iter()
        .rev()
        .map(|commit| (commit.action, commit.subject.as_str()))
        .collect();
    let fixup = format!("fixup! {}", &alpha[..10]);
    assert_eq!(
        shown,
        [
            (Pick, "Add Alpha"),
            (Fixup, fixup.as_str()),
            (Squash, "squash! Add Alpha"),
            (Pick, "Add Beta"),
            (Pick, "Add Gamma"),
            (Pick, "Add Delta"),
            (Pick, "Add Epsilon"),
            (Reword, "Manual Zeta"),
        ]
    );
    let outcome = f.start(&request(&plan, with_actions(&preview, &[]))).await.unwrap();
    assert_completed(&outcome);
    assert_eq!(
        f.subjects(&format!("{}..HEAD", f.base)).await,
        "Add Alpha\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Epsilon\nManual Zeta"
    );
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~5"]).await,
        "Add Alpha\n\nsquash! Add Alpha"
    );
    assert_eq!(f.git(&["rev-parse", "untouched"]).await, untouched);
}

#[tokio::test]
async fn edit_amend_and_continue_preserve_author_dates_and_staged_and_untracked_local_work() {
    let f = Fixture::new().await;
    let gamma = f.git(&["rev-parse", "HEAD~3"]).await;
    let author = f.git(&["show", "-s", "--format=%an%n%ae%n%aI", &gamma]).await;
    f.git(&["config", "user.name", "New Committer"]).await;
    f.repository.write("base.txt", "staged local work\n");
    f.git(&["add", "base.txt"]).await;
    f.repository.write("base.txt", "unstaged local work\n");
    f.repository.write("local.txt", "untracked local work\n");
    let plan = f
        .try_plan(RepositoryInteractiveRebasePlanRequest {
            onto_commit_id: Some(gamma.clone()),
            quick_action: Some(RepositoryInteractiveRebaseQuickAction {
                commit_id: gamma.clone(),
                action: Edit,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(plan.commits.len(), 4);
    assert_eq!(plan.commits.last().unwrap().action, Edit);
    assert_eq!(plan.working_changes.paths, ["base.txt"]);
    let outcome = f.start(&stashing(&plan, with_actions(&plan, &[]))).await.unwrap();
    assert_stopped(&outcome, FailureReason::Other, &format!("{PAUSED}{SAVED}"));
    assert_eq!(f.git(&["stash", "list"]).await.lines().count(), 1);
    assert_eq!(f.recovery().await.rebase_edit, RebaseEditState::NeedsAmend);
    assert_eq!(f.status().await, "");
    assert!(f.act(Action::Continue).await.is_err());
    f.repository.write("gamma.txt", "Gamma amended content\n");
    f.git(&["add", "gamma.txt"]).await;
    f.amend("Gamma amended", "").await;
    assert_eq!(f.recovery().await.rebase_edit, RebaseEditState::ReadyToContinue);
    f.act(Action::Continue).await.unwrap();
    assert_eq!(f.git(&["show", "-s", "--format=%an%n%ae%n%aI", "HEAD~3"]).await, author);
    assert_eq!(f.git(&["show", "-s", "--format=%cn", "HEAD~3"]).await, "New Committer");
    assert_eq!(f.git(&["show", "HEAD:gamma.txt"]).await, "Gamma amended content");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "staged local work");
    assert_eq!(f.repository.read("base.txt"), "unstaged local work\n");
    assert_eq!(f.repository.read("local.txt"), "untracked local work\n");
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn executes_reorder_reword_squash_fixup_and_drop() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let subjects: Vec<_> = plan.commits.iter().map(|commit| commit.subject.as_str()).collect();
    assert_eq!(
        subjects,
        [
            "Add Zeta",
            "Add Epsilon",
            "Add Delta",
            "Add Gamma",
            "Add Beta",
            "Add Alpha"
        ]
    );
    let actions = vec![
        row(&plan, "Zeta", Pick),
        row(&plan, "Epsilon", Drop),
        Row {
            subject: "Delta revised".to_owned(),
            body: "Changed body".to_owned(),
            ..row(&plan, "Delta", Reword)
        },
        row(&plan, "Gamma", Squash),
        row(&plan, "Beta", Fixup),
        row(&plan, "Alpha", Pick),
    ];
    let (registry, handle) = operation().await;
    let id = repository_id();
    let outcome = run_interactive_rebase(f.runner(), f.context(&id), &request(&plan, actions), &handle)
        .await
        .unwrap();
    assert_completed(&outcome);
    let shown = registry.get(handle.id()).unwrap();
    assert_eq!(shown.status, OperationStatus::Running);
    assert_eq!(
        shown.command,
        format!(
            r#"git "-c" "rebase.abbreviateCommands=false" "-c" "rebase.instructionFormat=%s" "rebase" "--interactive" "--empty=keep" "--keep-empty" "--reapply-cherry-picks" "--no-autostash" "--no-autosquash" "--no-fork-point" "--reschedule-failed-exec" "--no-rebase-merges" "--no-update-refs" "--onto" "{0}" "{0}" "main""#,
            f.base
        )
    );
    assert_eq!(f.status().await, "");
    assert_eq!(
        f.subjects(&format!("{}..HEAD", f.base)).await,
        "Add Alpha\nDelta revised\nAdd Zeta"
    );
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~2"]).await,
        "Add Alpha\n\nAdd Gamma"
    );
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~1"]).await,
        "Delta revised\n\nChanged body"
    );
    assert_eq!(
        f.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await,
        "alpha.txt\nbase.txt\nbeta.txt\ndelta.txt\ngamma.txt\nzeta.txt"
    );
    assert_eq!(f.rebase_files(), Vec::<String>::new());
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn pauses_an_edit_detached_exposes_amend_and_resumes_through_continue() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&request(&plan, with_actions(&plan, &[("Gamma", Edit)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Other, PAUSED);
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));
    assert_eq!(f.head().await.state, HeadState::Detached);
    assert_eq!(f.git(&["rev-parse", "main"]).await, plan.head_commit);
    let context = f.commit_context().await;
    assert_eq!(
        context.pending_operation,
        Some(RepositoryCommitPendingOperation::Rebase)
    );
    assert_eq!(context.rebase_edit, RebaseEditState::NeedsAmend);
    assert_eq!(context.amend.unwrap().subject, "Add Gamma");
    assert_refused(
        f.try_plan(Default::default()).await,
        "Finish or abort the rebase before opening an interactive rebase plan.",
    );
    f.amend("Gamma amended", "Amended during rebase").await;
    assert_eq!(f.recovery().await.rebase_edit, RebaseEditState::ReadyToContinue);
    f.act(Action::Continue).await.unwrap();
    assert_eq!(f.branch().await, "main");
    assert_eq!(
        f.subjects(&format!("{}..HEAD", f.base)).await,
        "Add Alpha\nAdd Beta\nGamma amended\nAdd Delta\nAdd Epsilon\nAdd Zeta"
    );
    assert_eq!(f.recovery().await.pending_operation, None);
}

#[tokio::test]
async fn a_root_plan_preserves_local_work_with_an_explicit_recovery_stash() {
    let f = Fixture::new().await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "Empty marker"])
        .await;
    f.repository.write("later.txt", "keep me\n");
    let plan = f.plan(None).await;
    assert!(plan.root);
    assert_eq!((plan.onto_commit_id.as_ref(), plan.onto_subject.as_ref()), (None, None));
    assert_eq!(plan.working_changes.untracked_paths, ["later.txt"]);
    let outcome = f.start(&stashing(&plan, with_actions(&plan, &[]))).await.unwrap();
    assert_completed(&outcome);
    assert_eq!(f.repository.read("later.txt"), "keep me\n");
    assert_eq!(f.status().await, "?? later.txt");
    assert_eq!(
        f.subjects("HEAD").await,
        "Base\nAdd Alpha\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Epsilon\nAdd Zeta\nEmpty marker"
    );
    // The stash stays as a copy; it is no longer pending.
    let copies = f.recovery().await.copies;
    assert_eq!(copies.len(), 1);
    assert_eq!(
        (copies[0].pending, copies[0].title.as_str()),
        (false, "Interactive rebase 'main' from root")
    );
    assert_eq!(f.git(&["stash", "list"]).await.lines().count(), 1);
}

#[tokio::test]
async fn aborting_an_interactive_conflict_returns_the_original_branch_tree() {
    let f = Fixture::colliding().await;
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[]);
    actions.reverse();
    let outcome = f.start(&request(&plan, actions)).await.unwrap();
    assert_stopped(&outcome, FailureReason::Conflict, CONFLICTS);
    assert_eq!(
        f.recovery().await.pending_operation,
        Some(RepositoryCommitPendingOperation::Rebase)
    );
    f.act(Action::Abort).await.unwrap();
    assert_eq!(f.branch().await, "topic");
    assert_eq!(f.repository.head().await, plan.head_commit);
    assert_eq!(f.git(&["show", "HEAD:collision.txt"]).await, "two");
    assert_eq!(f.status().await, "");
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn refuses_a_plan_after_the_branch_tip_changed() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "Changed upstream"])
        .await;
    let head = f.repository.head().await;
    assert_stale(f.start(&request(&plan, with_actions(&plan, &[]))).await);
    assert_eq!(f.repository.head().await, head);
    assert_eq!(f.backups().await, Vec::<String>::new());
}

#[tokio::test]
async fn hostile_messages_survive_a_rebase_byte_for_byte() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[("Zeta", Reword), ("Epsilon", Squash), ("Delta", Reword)]);
    actions[0].subject = "exec touch /tmp/x; $(id) `id` 'q' \"d\" #1".to_owned();
    actions[0].body = "# not a comment\n\n\n  indented  \n$HOME\n".to_owned();
    actions[1].subject = "squashed\nsecond line".to_owned();
    actions[1].body = "\n\n# also kept".to_owned();
    actions[2].subject = "  Ünï 码 😀  ".to_owned();
    assert_completed(&f.start(&request(&plan, actions)).await.unwrap());
    let raw = |revision: &'static str| async {
        let text = f
            .repository
            .try_git(&["cat-file", "commit", revision])
            .await
            .unwrap()
            .text();
        text.split_once("\n\n").unwrap().1.to_owned()
    };
    assert_eq!(
        raw("HEAD").await,
        "exec touch /tmp/x; $(id) `id` 'q' \"d\" #1\n\n# not a comment\n\n\n  indented  \n$HOME\n"
    );
    assert_eq!(raw("HEAD~1").await, "Ünï 码 😀\n\nsquashed\n\n# also kept\n");
}

// Failures. The backup outlives each of them.

#[tokio::test]
async fn local_changes_are_refused_without_a_choice_to_stash_them() {
    let f = Fixture::new().await;
    f.repository.write("base.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&request(&plan, with_actions(&plan, &[("Zeta", Drop)])))
        .await
        .unwrap();
    assert_stopped(
        &outcome,
        FailureReason::LocalChanges,
        "Local changes would be overwritten. Choose Stash and reapply, or commit them first.",
    );
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    assert_eq!(f.backups().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_plan_the_editor_cannot_install_leaves_the_history_and_the_backup() {
    for autostash in [false, true] {
        let f = Fixture::new().await;
        if autostash {
            f.repository.write("base.txt", "mine\n");
        }
        let plan = f.plan(Some(&f.base)).await;
        let root = f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
        let runner = Interceptor::new(&f, move |args, _| {
            if is_rebase(args) {
                let directory = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
                std::fs::write(directory.join("plan.json"), "{").unwrap();
            }
            None
        });
        let actions = with_actions(&plan, &[("Zeta", Drop)]);
        let input = if autostash {
            stashing(&plan, actions)
        } else {
            request(&plan, actions)
        };
        let outcome = f.start_with(&runner, &input).await.unwrap();
        assert_stopped(&outcome, FailureReason::Other, NOT_COMPLETED);
        assert!(
            outcome
                .output
                .contains("The reviewed rebase plan could not be installed. The original history is retained."),
            "{}",
            outcome.output
        );
        f.assert_untouched(&plan.head_commit).await;
        assert_eq!(f.backups().await, [plan.head_commit]);
        if autostash {
            // Nothing happened, so the saved changes are back.
            assert_eq!(f.status().await, " M base.txt");
            assert_eq!(f.repository.read("base.txt"), "mine\n");
            assert!(!f.recovery().await.copies[0].pending);
        }
    }
}

#[tokio::test]
async fn a_conflict_with_saved_changes_returns_them_after_abort() {
    let f = Fixture::colliding().await;
    f.repository.write("base.txt", "mine\n");
    f.repository.write("new.txt", "new\n");
    let plan = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&stashing(&plan, with_actions(&plan, &[("A", Drop)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Conflict, &format!("{CONFLICTS}{SAVED}"));
    assert!(outcome.output.contains("CONFLICT"));
    assert_eq!(f.repository.read("base.txt"), "base\n");
    let state = f.recovery().await;
    let title = format!("Interactive rebase 'topic' to {}", &f.base[..7]);
    assert_eq!(
        (state.copies[0].pending, state.copies[0].title.as_str()),
        (true, title.as_str())
    );
    f.act(Action::Abort).await.unwrap();
    assert_eq!(f.repository.head().await, plan.head_commit);
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    assert_eq!(f.repository.read("new.txt"), "new\n");
    assert!(!f.recovery().await.copies[0].pending);
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn saved_changes_are_mentioned_only_when_this_start_saved_some() {
    let f = Fixture::colliding().await;
    let not_installed = |f: &Fixture| {
        let root = f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
        move |args: &[String], _: &RunOptions| {
            if is_rebase(args) {
                for directory in std::fs::read_dir(&root).unwrap() {
                    std::fs::write(directory.unwrap().path().join("plan.json"), "{").unwrap();
                }
            }
            None
        }
    };

    // Nothing to save, although stashing was chosen.
    let plan = f.plan(Some(&f.base)).await;
    for (change, reason, message) in [
        (("A", Edit), FailureReason::Other, PAUSED),
        (("A", Drop), FailureReason::Conflict, CONFLICTS),
    ] {
        let outcome = f.start(&stashing(&plan, with_actions(&plan, &[change]))).await.unwrap();
        assert_stopped(&outcome, reason, message);
        assert_eq!(f.recovery().await.copies, []);
        f.act(Action::Abort).await.unwrap();
    }
    let runner = Interceptor::new(&f, not_installed(&f));
    let input = stashing(&plan, with_actions(&plan, &[("B", Drop)]));
    let outcome = f.start_with(&runner, &input).await.unwrap();
    assert_stopped(&outcome, FailureReason::Other, NOT_COMPLETED);

    // This start saves a copy, and a file changes before it could be put back.
    f.repository.write("base.txt", "mine\n");
    let changed = f.plan(Some(&f.base)).await;
    let input = stashing(&changed, with_actions(&changed, &[("B", Drop)]));
    let (fail, path) = (not_installed(&f), f.repository.path.join("base.txt"));
    let edited = Interceptor::new(&f, move |args, options| {
        if is_rebase(args) {
            std::fs::write(&path, "formatted\n").unwrap();
        }
        fail(args, options)
    });
    let outcome = f.start_with(&edited, &input).await.unwrap();
    assert_stopped(&outcome, FailureReason::Other, &format!("{NOT_COMPLETED}{SAVED}"));
    let copies = f.recovery().await.copies;
    assert!(copies.len() == 1 && copies[0].pending);
    f.git(&["checkout", "--quiet", "--", "base.txt"]).await;

    // That copy still waits, but the next start saves nothing of its own.
    let clean = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&stashing(&clean, with_actions(&clean, &[("A", Drop)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Conflict, CONFLICTS);
    assert_eq!(f.repository.head().await, f.base);
    assert_eq!(f.recovery().await.copies, copies);
    assert_eq!(f.git(&["show", "refs/stash:base.txt"]).await, "mine");
    assert_eq!(f.git(&["rev-parse", "topic"]).await, plan.head_commit);
    assert_eq!(f.backups().await, vec![plan.head_commit; 5]);
}

#[tokio::test]
async fn saved_changes_that_no_longer_apply_are_kept_after_a_complete_rebase() {
    let f = Fixture::new().await;
    f.repository.write("zeta.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let outcome = f
        .start(&stashing(&plan, with_actions(&plan, &[("Zeta", Drop)])))
        .await
        .unwrap();
    assert!(outcome.succeeded);
    assert_eq!(outcome.failure_reason, None);
    assert_eq!(
        outcome.message,
        "Interactive rebase completed. The saved changes could not be reapplied and are kept in Recovery."
    );
    let (rebase, reapplication) = outcome
        .output
        .split_once("Saved changes need attention in Recovery. The recovery copy is retained. ")
        .unwrap_or_else(|| panic!("{}", outcome.output));
    assert!(rebase.contains("Successfully rebased"), "{rebase}");
    assert!(reapplication.contains("zeta.txt"), "{reapplication}");
    // The renderer opens Local Changes for this state, whatever the operation's status.
    let state = f.recovery().await;
    assert!(state.pending_operation == Some(RepositoryCommitPendingOperation::Stash) || state.conflicted_count > 0);
    assert_eq!(state.checkout_return_branch, None);
    assert_eq!(f.rebase_files(), Vec::<String>::new());
    assert_eq!(f.branch().await, "main");
    assert_eq!(
        f.subjects(&format!("{}..HEAD", f.base)).await,
        "Add Alpha\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Epsilon"
    );
    assert_eq!(f.git(&["show", "refs/stash:zeta.txt"]).await, "mine");
    assert!(f.recovery().await.copies[0].pending);
    assert_eq!(f.backups().await, [plan.head_commit]);
}

#[tokio::test]
async fn local_changes_that_moved_on_after_the_review_stop_the_rebase() {
    let f = Fixture::new().await;
    f.repository.write("base.txt", "reviewed\n");
    let plan = f.plan(Some(&f.base)).await;
    f.repository.write("base.txt", "newer\n");
    let error = f
        .start(&stashing(&plan, with_actions(&plan, &[("Zeta", Drop)])))
        .await
        .unwrap_err();
    assert_eq!(error.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.repository.read("base.txt"), "newer\n");
    assert_eq!(f.git(&["stash", "list"]).await, "");
    f.assert_no_backup().await;
}

fn deletes_backup(args: &[String]) -> bool {
    args[0] == "update-ref" && args[1] == "-d"
}

/// Where the record of the backup that `args` creates the reference for will be.
fn record_directory(root: &Path, args: &[String]) -> Option<PathBuf> {
    let id = args.get(1)?.strip_prefix("refs/git-workbench/rebase-backup/")?;
    std::fs::create_dir_all(root).unwrap();
    (args[0] == "update-ref").then(|| root.join(id))
}

#[tokio::test]
async fn a_backup_that_cannot_be_written_is_taken_back_and_nothing_moves() {
    for step in ["reference", "record", "branch"] {
        let f = Fixture::new().await;
        f.git(&["branch", "dependent", "HEAD~1"]).await;
        let plan = f.plan(Some(&f.base)).await;
        let root = f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
        let runner = Interceptor::new(&f, move |args, _| {
            match step {
                "record" => {
                    if let Some(directory) = record_directory(&root, args) {
                        // The record needs a new directory of its own.
                        std::fs::create_dir(directory).unwrap();
                    }
                    None
                }
                "reference" => (args[0] == "update-ref" && !deletes_backup(args)).then(disk_full),
                _ => (args[0] == "branch").then(disk_full),
            }
        });
        let input = RepositoryInteractiveRebaseRequest {
            backup_branch: Some(true),
            ..request(&plan, with_actions(&plan, &[("Zeta", Reword)]))
        };
        let error = f.start_with(&runner, &input).await.unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{step}: {error:?}");
        assert!(!runner.called("--interactive"));
        f.assert_untouched(&plan.head_commit).await;
        f.assert_no_backup().await;
        assert_eq!(
            f.git(&["for-each-ref", "--format=%(refname)", "refs/heads"]).await,
            "refs/heads/dependent\nrefs/heads/main"
        );
        // The reviewed plan still holds, so the user can simply try again.
        assert_completed(&f.start(&input).await.unwrap());
        assert_eq!(f.backups().await, [plan.head_commit]);
    }
}

#[tokio::test]
async fn an_error_names_what_is_left_of_a_backup() {
    let not_started = "The interactive rebase did not start, and part of its backup could not be removed: ";
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let input = request(&plan, with_actions(&plan, &[("Zeta", Reword)]));
    let root = f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);

    // The record cannot be written, and the reference cannot be removed again.
    let blocked = root.clone();
    let runner = Interceptor::new(&f, move |args, _| {
        if let Some(directory) = record_directory(&blocked, args) {
            std::fs::create_dir(directory).unwrap();
        }
        deletes_backup(args).then(disk_full)
    });
    let error = f.start_with(&runner, &input).await.unwrap_err();
    let reference = f
        .git(&["for-each-ref", "--format=%(refname)", "refs/git-workbench"])
        .await;
    assert!(
        reference.starts_with("refs/git-workbench/rebase-backup/"),
        "{reference}"
    );
    let expected = error.as_expected().unwrap();
    assert_eq!(expected.code, ErrorCode::OperationFailed);
    assert_eq!(expected.message, format!("{not_started}the reference {reference}."));
    assert_eq!(read_rebase_backups(&f.git_dir).await.unwrap(), []);
    f.git(&["update-ref", "-d", &reference]).await;

    // Something else takes the place of the record's directory.
    let blocked = root.clone();
    let runner = Interceptor::new(&f, move |args, _| {
        if let Some(directory) = record_directory(&blocked, args) {
            std::fs::write(directory, "").unwrap();
        }
        None
    });
    let error = f.start_with(&runner, &input).await.unwrap_err();
    let left = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    assert_eq!(
        error.as_expected().unwrap().message,
        format!("{not_started}the folder {}.", left.display())
    );
    std::fs::remove_file(left).unwrap();
    f.assert_no_backup().await;

    // A refusal keeps its own code and message.
    f.repository.write("base.txt", "newer\n");
    let plan = f.plan(Some(&f.base)).await;
    let stale = RepositoryInteractiveRebaseRequest {
        changes_snapshot: Some("0".repeat(64)),
        ..stashing(&plan, with_actions(&plan, &[]))
    };
    let runner = Interceptor::new(&f, |args, _| deletes_backup(args).then(disk_full));
    let error = f.start_with(&runner, &stale).await.unwrap_err();
    let expected = error.as_expected().unwrap();
    assert_eq!(expected.code, ErrorCode::StaleSnapshot);
    assert!(
        expected.message.starts_with(&format!(
            "Local changes changed after the preview. Review them again. {not_started}the reference "
        )),
        "{}",
        expected.message
    );
    f.assert_untouched(&plan.head_commit).await;
}

#[tokio::test]
async fn refused_starts_do_not_use_up_the_backups() {
    let f = Fixture::new().await;
    f.repository.write("base.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let stale = RepositoryInteractiveRebaseRequest {
        changes_snapshot: Some("0".repeat(64)),
        backup_branch: Some(true),
        ..stashing(&plan, with_actions(&plan, &[("Zeta", Reword)]))
    };
    for _ in 0..101 {
        let error = f.start(&stale).await.unwrap_err();
        assert_eq!(error.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    }
    f.assert_untouched(&plan.head_commit).await;
    f.assert_no_backup().await;
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    // The visible branches are gone too: each would have made the reviewed plan stale.
    assert_eq!(f.plan(Some(&f.base)).await, plan);
}

#[tokio::test]
async fn a_start_cancelled_while_changes_are_saved_puts_them_back_and_leaves_no_backup() {
    let f = Fixture::new().await;
    f.repository.write("base.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let (_registry, handle) = operation().await;
    let cancel = handle.cancel.clone();
    let runner = Interceptor::new(&f, move |args, _| {
        if args[0] == "stash" {
            cancel.cancel();
        }
        None
    });
    let id = repository_id();
    let input = stashing(&plan, with_actions(&plan, &[("Zeta", Drop)]));
    let error = run_interactive_rebase(&runner, f.context(&id), &input, &handle)
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert!(!runner.called("--interactive"));
    f.assert_untouched(&plan.head_commit).await;
    f.assert_no_backup().await;
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    assert!(!f.recovery().await.copies[0].pending);
    assert_eq!(f.git(&["stash", "list"]).await, "");
}

/// Runs Git and replaces everything the rebase printed.
struct Translated<'a>(&'a dyn GitRun, &'static str);

#[async_trait]
impl GitRun for Translated<'_> {
    fn executable(&self) -> String {
        self.0.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let result = self.0.run(args, options).await;
        if !is_rebase(args) {
            return result;
        }
        match result {
            Ok(result) => Ok(CommandResult {
                stdout: Vec::new(),
                stderr: self.1.to_owned(),
                ..result
            }),
            Err(Error::Git(GitError::Command(mut command))) => {
                command.stdout.clear();
                command.stderr = self.1.to_owned();
                Err(Error::Git(GitError::Command(command)))
            }
            Err(error) => Err(error),
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.0.version().await
    }
}

#[tokio::test]
async fn the_repository_and_not_gits_words_tell_how_a_rebase_ended() {
    let f = Fixture::colliding().await;
    let plan = f.plan(Some(&f.base)).await;
    let translated = Translated(f.runner(), "KONFLIKT: Zusammenfuehrung nicht moeglich");
    let outcome = f
        .start_with(&translated, &request(&plan, with_actions(&plan, &[("A", Drop)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Conflict, CONFLICTS);
    assert_eq!(outcome.output, "KONFLIKT: Zusammenfuehrung nicht moeglich");
    f.act(Action::Abort).await.unwrap();

    let misleading = "CONFLICT (content): could not apply; fix conflicts and resolve all conflicts";
    let translated = Translated(f.runner(), misleading);
    let outcome = f
        .start_with(&translated, &request(&plan, with_actions(&plan, &[("A", Edit)])))
        .await
        .unwrap();
    assert_stopped(&outcome, FailureReason::Other, PAUSED);
    f.act(Action::Abort).await.unwrap();
    let outcome = f
        .start_with(&translated, &request(&plan, with_actions(&plan, &[("B", Drop)])))
        .await
        .unwrap();
    assert_completed(&outcome);
}

#[cfg(unix)]
#[tokio::test]
async fn a_failing_hook_changes_only_what_it_really_stops() {
    for name in [
        "post-checkout",
        "post-rewrite",
        "post-commit",
        "pre-rebase",
        "prepare-commit-msg",
    ] {
        let f = Fixture::new().await;
        let plan = f.plan(Some(&f.base)).await;
        let ran = f.repository.sibling("ran");
        write_hook(
            &f,
            name,
            &format!(
                "echo ran > {}\necho 'CONFLICT: could not apply' >&2\nexit 1",
                shell_quote(ran.to_str().unwrap())
            ),
        );
        let actions = with_actions(&plan, &[("Alpha", Drop), ("Delta", Reword)]);
        let outcome = f.start(&request(&plan, actions)).await.unwrap();
        assert!(ran.exists(), "{name} never ran");
        assert!(
            outcome.output.contains("CONFLICT: could not apply"),
            "{name}: {}",
            outcome.output
        );
        match name {
            // Git reports this refusal before it changes anything.
            "pre-rebase" => {
                assert_stopped(&outcome, FailureReason::Other, NOT_COMPLETED);
                f.assert_untouched(&plan.head_commit).await;
            }
            // Git cannot make the commit, and the rebase stops there.
            "prepare-commit-msg" => {
                assert_stopped(&outcome, FailureReason::Other, PAUSED);
                std::fs::remove_file(f.git_dir.join("hooks").join(name)).unwrap();
                f.act(Action::Abort).await.unwrap();
                f.assert_untouched(&plan.head_commit).await;
            }
            _ => {
                assert_completed(&outcome);
                assert_eq!(
                    f.subjects("HEAD").await,
                    "Base\nAdd Beta\nAdd Gamma\nAdd Delta\nAdd Epsilon\nAdd Zeta"
                );
                assert_eq!(f.branch().await, "main");
                assert_eq!(f.status().await, "");
            }
        }
        assert_eq!(f.backups().await, [plan.head_commit]);
    }
}

#[tokio::test]
async fn the_backup_and_the_plan_are_complete_when_git_starts() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let (git_dir, head) = (f.git_dir.clone(), plan.head_commit.clone());
    let runner = Interceptor::new(&f, move |args, options| {
        if !is_rebase(args) {
            return None;
        }
        let directory = std::fs::read_dir(git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let id = directory.file_name().unwrap().to_str().unwrap();
        let reference = std::fs::read_to_string(git_dir.join(rebase_backup_ref(id))).unwrap();
        assert_eq!(reference.trim_end(), head);
        for name in ["backup.json", "plan.json", "message-0.txt"] {
            assert!(directory.join(name).is_file(), "{name}");
        }
        // The runner's controlled environment turns off every other editor.
        let names: Vec<_> = options.env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["GIT_SEQUENCE_EDITOR"]);
        assert_eq!(options.timeout_ms, Some(900_000));
        assert_eq!(options.max_output_bytes, Some(8 * 1024 * 1024));
        assert!(options.cancel.is_some());
        Some(Err(GitError::Timeout.into()))
    });
    let outcome = f
        .start_with(&runner, &request(&plan, with_actions(&plan, &[("Zeta", Reword)])))
        .await
        .unwrap();
    assert!(runner.called("--interactive"));
    assert_stopped(
        &outcome,
        FailureReason::Timeout,
        "Git stopped responding during interactive rebase. Inspect Recovery before retrying.",
    );
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.backups().await, [plan.head_commit]);
    // Git may have stopped half way, so what Recovery could need is kept.
    assert_eq!(f.rebase_files(), ["message-0.txt", "plan.json"]);
}

#[tokio::test]
async fn an_unexpected_failure_to_run_git_is_an_error_and_keeps_the_backup() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let runner = Interceptor::new(&f, |args, _| is_rebase(args).then(disk_full));
    let error = f
        .start_with(&runner, &request(&plan, with_actions(&plan, &[("Zeta", Reword)])))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "disk full");
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.backups().await, [plan.head_commit]);
    assert_eq!(f.rebase_files(), Vec::<String>::new());
}

#[tokio::test]
async fn an_operation_cancelled_before_it_starts_writes_nothing() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let (_registry, handle) = operation().await;
    handle.cancel.cancel();
    let id = repository_id();
    let input = request(&plan, with_actions(&plan, &[("Zeta", Drop)]));
    let error = run_interactive_rebase(f.runner(), f.context(&id), &input, &handle)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    f.assert_untouched(&plan.head_commit).await;
    assert!(!f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT).exists());
}

#[cfg(unix)]
fn write_hook(f: &Fixture, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hook = f.git_dir.join("hooks").join(name);
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    hook
}

/// Starts the rebase, waits until the hook `name` runs, cancels, and returns the outcome.
#[cfg(unix)]
async fn cancel_in_hook(f: &Fixture, name: &str, input: &RepositoryInteractiveRebaseRequest) -> OperationOutcome {
    let marker = f.repository.sibling("entered");
    let hook = write_hook(
        f,
        name,
        &format!("echo entered > {}\nsleep 60", shell_quote(marker.to_str().unwrap())),
    );
    let (_registry, handle) = operation().await;
    let id = repository_id();
    let started = std::time::Instant::now();
    let (outcome, ()) = tokio::join!(
        run_interactive_rebase(f.runner(), f.context(&id), input, &handle),
        async {
            while !marker.exists() {
                assert!(started.elapsed().as_secs() < 30, "the hook never ran");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            handle.cancel.cancel();
        }
    );
    assert!(started.elapsed().as_secs() < 45, "the cancelled hook was waited for");
    std::fs::remove_file(&hook).unwrap();
    std::fs::remove_file(&marker).unwrap();
    outcome.unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_before_the_first_commit_leaves_the_branch_and_the_backup() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let outcome = cancel_in_hook(&f, "pre-rebase", &request(&plan, with_actions(&plan, &[]))).await;
    assert_stopped(&outcome, FailureReason::Cancelled, CANCELLED);
    assert_eq!(outcome.output, "");
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));

    // The repository is ready for another rebase, with a backup of its own.
    let edit = f.plan(Some(&f.base)).await;
    f.start(&request(&edit, with_actions(&edit, &[("Alpha", Edit)])))
        .await
        .unwrap();
    f.act(Action::Abort).await.unwrap();
    assert_eq!(f.backups().await, [plan.head_commit.clone(), plan.head_commit.clone()]);
    f.assert_untouched(&plan.head_commit).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_in_the_middle_leaves_a_rebase_that_recovery_aborts() {
    let f = Fixture::new().await;
    f.git(&["branch", "dependent", "HEAD~3"]).await;
    let dependent = f.git(&["rev-parse", "dependent"]).await;
    f.repository.write("base.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[("Alpha", Drop), ("Delta", Reword)]);
    actions[2].subject = "Delta reworded".to_owned();
    let input = RepositoryInteractiveRebaseRequest {
        update_refs: Some(true),
        ..stashing(&plan, actions)
    };
    // The hook runs for a commit the rebase makes, so some of the plan is done by then.
    let outcome = cancel_in_hook(&f, "prepare-commit-msg", &input).await;
    assert_stopped(&outcome, FailureReason::Cancelled, &format!("{CANCELLED}{SAVED}"));
    let state = f.recovery().await;
    assert_eq!(state.pending_operation, Some(RepositoryCommitPendingOperation::Rebase));
    assert!(state.copies[0].pending);
    assert_eq!(f.git(&["rev-parse", "main"]).await, plan.head_commit);
    assert_eq!(f.git(&["rev-parse", "dependent"]).await, dependent);
    assert_eq!(f.backups().await, std::slice::from_ref(&plan.head_commit));
    assert_eq!(f.rebase_files(), ["message-0.txt", "plan.json"]);

    f.act(Action::Abort).await.unwrap();
    f.assert_untouched(&plan.head_commit).await;
    assert_eq!(f.git(&["rev-parse", "dependent"]).await, dependent);
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    assert_eq!(f.status().await, " M base.txt");
    assert_eq!(f.backups().await, [plan.head_commit]);
    assert_eq!(f.rebase_files(), Vec::<String>::new());
}

#[tokio::test]
async fn cleanup_that_fails_is_reported_with_the_completed_rebase() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let root = f.git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
    let stubborn = root.join("00000000-0000-4000-8000-000000000001");
    let created = stubborn.clone();
    let runner = Interceptor::new(&f, move |args, _| {
        if is_rebase(args) {
            // A folder in the place of the plan is not removed.
            std::fs::create_dir_all(created.join("plan.json/folder")).unwrap();
        }
        None
    });
    let outcome = f
        .start_with(&runner, &request(&plan, with_actions(&plan, &[("Zeta", Drop)])))
        .await
        .unwrap();
    assert!(outcome.succeeded);
    assert_eq!(
        outcome.message,
        "Interactive rebase completed. Recovery files were retained because they could not be cleaned up."
    );
    std::fs::remove_dir_all(stubborn).unwrap();
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]).await, "6");
    assert_eq!(f.backups().await, [plan.head_commit]);
    // That of this rebase was, although the other comes first.
    assert_eq!(f.rebase_files(), Vec::<String>::new());
}

// Reading a plan.

#[tokio::test]
async fn reads_rows_branches_and_messages_newest_first() {
    let f = Fixture::new().await;
    f.repository.write("eta.txt", "eta\n");
    f.git(&["add", "--all"]).await;
    f.git(&["commit", "--quiet", "-m", "Add Eta\n\nBody\n\nmore\n\n\n"])
        .await;
    f.git(&["branch", "nested/tip"]).await;
    f.git(&["branch", "outside", &f.base]).await;
    let plan = f.plan(Some(&f.git(&["rev-parse", "HEAD~2"]).await)).await;
    let head = f.repository.head().await;
    assert_eq!((plan.branch_name.as_str(), &plan.head_commit), ("main", &head));
    assert_eq!(plan.onto_subject.as_deref(), Some("Add Epsilon"));
    assert!(!plan.root);
    let [eta, zeta] = &plan.commits[..] else {
        panic!("{:?}", plan.commits)
    };
    assert_eq!((eta.subject.as_str(), eta.body.as_str()), ("Add Eta", "Body\n\nmore"));
    assert_eq!((&eta.commit_id, &eta.parents), (&head, &vec![zeta.commit_id.clone()]));
    assert_eq!(eta.author.email, "author@example.test");
    assert_eq!(zeta.action, Pick);
    assert_eq!(
        plan.dependent_branches,
        [RepositoryInteractiveRebaseBranch {
            name: "nested/tip".to_owned(),
            full_name: "refs/heads/nested/tip".to_owned(),
            commit_id: head,
            checked_out: false,
        }]
    );
    assert_eq!((plan.published_commit_count, plan.merge_commit_count), (0, 0));
}

#[tokio::test]
async fn a_quick_action_selects_the_smallest_range_for_it() {
    let f = Fixture::new().await;
    let quick = |commit: &str, action| RepositoryInteractiveRebasePlanRequest {
        quick_action: Some(RepositoryInteractiveRebaseQuickAction {
            commit_id: commit.to_owned(),
            action,
        }),
        ..Default::default()
    };
    let gamma = f.git(&["rev-parse", "HEAD~3"]).await;
    for (action, count) in [(Pick, 4), (Reword, 4), (Edit, 4), (Drop, 4), (Squash, 5), (Fixup, 5)] {
        let plan = f.try_plan(quick(&gamma, action)).await.unwrap();
        assert_eq!(plan.commits.len(), count);
        assert_eq!(plan.commits[3].commit_id, gamma);
        for (index, commit) in plan.commits.iter().enumerate() {
            assert_eq!(commit.action, if index == 3 { action } else { Pick });
        }
    }
    let alpha = f.git(&["rev-parse", "HEAD~5"]).await;
    assert!(f.try_plan(quick(&alpha, Squash)).await.unwrap().root);
    assert!(f.try_plan(quick(&f.base, Edit)).await.unwrap().root);
    assert_refused(
        f.try_plan(quick(&f.base, Fixup)).await,
        "The root commit has no parent to combine with.",
    );
    assert_refused(
        f.try_plan(quick(&"d".repeat(40), Edit)).await,
        "The selected commit is not in this branch history.",
    );
}

#[tokio::test]
async fn refuses_ranges_and_repositories_that_cannot_be_rebased() {
    let f = Fixture::new().await;
    let onto = |onto: &str| RepositoryInteractiveRebasePlanRequest {
        onto_commit_id: Some(onto.to_owned()),
        ..Default::default()
    };
    let head = f.repository.head().await;
    assert_refused(f.try_plan(onto("main")).await, "The rebase base is not a valid commit.");
    assert_refused(
        f.try_plan(onto(&"d".repeat(40))).await,
        "The selected commit is not an ancestor of the current branch.",
    );
    assert_refused(
        f.try_plan(onto(&head)).await,
        "There are no commits after the selected base.",
    );
    let plan = f.plan(Some(&f.base)).await;
    let edited = |snapshot: Option<&str>, actions| RepositoryInteractiveRebasePlanRequest {
        snapshot: snapshot.map(str::to_owned),
        actions: Some(actions),
        ..onto(&f.base)
    };
    assert_stale(f.try_plan(edited(None, with_actions(&plan, &[]))).await);
    let mut repeated = with_actions(&plan, &[]);
    repeated[1] = repeated[0].clone();
    for actions in [repeated, with_actions(&plan, &[])[1..].to_vec()] {
        assert_refused(
            f.try_plan(edited(Some(&plan.snapshot), actions)).await,
            "The plan must contain each reviewed commit once.",
        );
    }
    f.git(&["checkout", "--quiet", "--detach"]).await;
    let unnamed = "Check out a named branch with a commit before rebasing it.";
    assert_refused(f.try_plan(Default::default()).await, unnamed);
    f.git(&["checkout", "--quiet", "--orphan", "empty"]).await;
    assert_refused(f.try_plan(Default::default()).await, unnamed);
    f.git(&["checkout", "--quiet", "--force", "main"]).await;

    // Recovery holds at most 100 backups; the next rebase waits for the user.
    for index in 0..100 {
        let backup = RepositoryRebaseBackup {
            id: format!("00000000-0000-4000-8000-{index:012}"),
            commit_id: head.clone(),
            branch_name: "main".to_owned(),
            backup_branch: None,
            created_at: now_iso(),
        };
        create_interactive_rebase_artifacts(&f.git_dir, &backup, &[])
            .await
            .unwrap();
    }
    let full = "Review and dismiss older rebase backups in Recovery before starting another rebase.";
    assert_refused(f.try_plan(onto(&f.base)).await, full);
    assert_refused(f.start(&request(&plan, with_actions(&plan, &[]))).await, full);
    assert_eq!(f.repository.head().await, head);
}

#[tokio::test]
async fn a_plan_holds_at_most_500_commits() {
    let repository = TempRepo::init().await;
    let mut stream = String::new();
    for index in 1..=501 {
        stream += &format!(
            "commit refs/heads/main\nmark :{index}\ncommitter A <a@example.test> {} +0000\ndata 2\nc\n",
            1_700_000_000 + index
        );
        if index > 1 {
            stream += &format!("from :{}\n", index - 1);
        }
        stream.push('\n');
    }
    let options = RunOptions::new(&repository.path).stdin(stream);
    repository
        .runner
        .run(&git_args!["fast-import", "--quiet"], options)
        .await
        .unwrap();
    let base = repository.git(&["rev-parse", "HEAD~500"]).await;
    let git_dir = repository.git_dir();
    let f = Fixture {
        repository,
        git_dir,
        base,
    };
    assert_eq!(f.plan(Some(&f.base)).await.commits.len(), 500);
    assert_refused(
        f.try_plan(Default::default()).await,
        "This interactive rebase contains more than 500 commits; narrow the selected range first.",
    );
}

#[tokio::test]
async fn malformed_metadata_is_an_error_and_not_a_plan() {
    let f = Fixture::new().await;
    for (command, output, message) in [
        (
            "rev-list",
            "nonsense\n",
            "Git returned invalid interactive rebase commit metadata.",
        ),
        (
            "log",
            "nonsense\0",
            "Git returned invalid interactive rebase commit metadata.",
        ),
        ("log", "", "Git did not return metadata for every rebase commit."),
    ] {
        let runner = Interceptor::new(&f, move |args, _| {
            (args[0] == command).then(|| {
                Ok(CommandResult {
                    stdout: output.into(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
        });
        let id = repository_id();
        let result = read_interactive_rebase_plan(&runner, f.context(&id), &Default::default()).await;
        assert!(matches!(result, Err(Error::Internal(text)) if text == message));
    }
}

#[tokio::test]
async fn messages_may_contain_every_old_separator() {
    let f = Fixture::new().await;
    let base = f.repository.head().await;
    let messages: [(&str, &str); 4] = [
        ("One \u{1e} two \u{1f} three", "body \u{1e}\nnext \u{1f} line\u{1e}"),
        ("\u{1e}leading", ""),
        ("%x00 %x1e \\0", "a\rb\r\n\n\u{1e}\n\u{1f}"),
        ("Plain", "text"),
    ];
    for (subject, body) in messages {
        let options = RunOptions::new(&f.repository.path).stdin(format!("{subject}\n\n{body}\n"));
        let args = git_args!["commit", "--quiet", "--allow-empty", "--cleanup=verbatim", "--file=-"];
        f.runner().run(&args, options).await.unwrap();
    }
    let plan = f.plan(Some(&base)).await;
    let read: Vec<_> = plan
        .commits
        .iter()
        .rev()
        .map(|commit| (commit.subject.as_str(), commit.body.as_str()))
        .collect();
    assert_eq!(read, messages);
    // They survive a rebase that rewrites the commits, and one through a message file.
    let actions = with_actions(&plan, &[(messages[0].0, Reword)]);
    assert_completed(&f.start(&request(&plan, actions)).await.unwrap());
    let rewritten = f.plan(Some(&base)).await;
    let subjects: Vec<_> = rewritten
        .commits
        .iter()
        .rev()
        .map(|commit| commit.subject.as_str())
        .collect();
    assert_eq!(subjects, messages.map(|(subject, _)| subject));
    assert_eq!(rewritten.commits[3].body, messages[0].1);
}

/// A repository whose object IDs are the same on every run.
async fn reproducible() -> Fixture {
    let repository = TempRepo::init().await;
    for (index, (branch, message)) in [
        ("main", "Base"),
        ("main", "One \"quoted\" \\ \t\u{1}\n\nBody ü\u{2028}\nline"),
        ("main", "Two 😀"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("{index}.txt");
        repository.write(&name, format!("{index}\n"));
        repository.git(&["add", "--all"]).await;
        let date = format!("{} +0230", 1_700_000_000 + index);
        let options = RunOptions::new(&repository.path)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .stdin(message);
        let args = git_args!["commit", "--quiet", "--cleanup=verbatim", "--file=-"];
        repository.runner.run(&args, options).await.unwrap();
        assert_eq!(repository.git(&["branch", "--show-current"]).await, branch);
    }
    repository.git(&["branch", "dependent", "HEAD~1"]).await;
    repository.git(&["branch", "--set-upstream-to=main", "dependent"]).await;
    let base = repository.git(&["rev-parse", "HEAD~2"]).await;
    let git_dir = repository.git_dir();
    Fixture {
        repository,
        git_dir,
        base,
    }
}

#[tokio::test]
async fn the_snapshot_is_the_one_the_electron_backend_computes() {
    let f = reproducible().await;
    assert_eq!(f.repository.head().await, "e1c7030d68360d1072f00e307b910a6a0eb94345");
    assert_eq!(
        f.plan(Some(&f.base)).await.snapshot,
        "620b1700065a501b4b62a9b1aaf35e34ec492275324bd4507784d2330b17c2d4"
    );
    assert_eq!(
        f.plan(None).await.snapshot,
        "3ede7a93033d6f81f17fb7aa26f3717a3337a87d72ac6f57ec46b269205c069e"
    );
}

#[tokio::test]
async fn the_futures_can_be_spawned() {
    fn send<T: Send>(value: T) -> T {
        value
    }
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let id = repository_id();
    let plan_request = RepositoryInteractiveRebasePlanRequest::default();
    drop(send(read_interactive_rebase_plan(
        f.runner(),
        f.context(&id),
        &plan_request,
    )));
    let input = request(&plan, with_actions(&plan, &[]));
    let (_registry, handle) = operation().await;
    drop(send(run_interactive_rebase(
        f.runner(),
        f.context(&id),
        &input,
        &handle,
    )));
}

// The rules of a plan, without a repository.

fn object(digit: char) -> String {
    digit.to_string().repeat(40)
}

/// A commit in replay order, named by the digit its ID repeats.
fn commit(digit: char, action: RepositoryInteractiveRebaseCommand, subject: &str) -> RepositoryInteractiveRebaseCommit {
    let person = RepositoryHistoryPerson {
        name: "A".to_owned(),
        email: "a@example.test".to_owned(),
        date: "2026-01-01T00:00:00Z".to_owned(),
    };
    RepositoryInteractiveRebaseCommit {
        commit_id: object(digit),
        parents: vec![object('0')],
        subject: subject.to_owned(),
        body: String::new(),
        author: person.clone(),
        committer: person,
        action,
        combined_message: None,
    }
}

fn plan_of(rows: &[RepositoryInteractiveRebaseCommit], branches: &[(&str, char, bool)]) -> Plan {
    Plan {
        repository_id: repository_id(),
        branch_name: "main".to_owned(),
        head_commit: rows.last().unwrap().commit_id.clone(),
        onto_commit_id: Some(object('0')),
        onto_subject: Some("Base".to_owned()),
        root: false,
        commits: rows.iter().rev().cloned().collect(),
        working_changes: RepositoryLocalChangesPreview {
            snapshot: "f".repeat(64),
            paths: Vec::new(),
            untracked_paths: Vec::new(),
            left_out: Vec::new(),
            pending_operation: None,
        },
        merge_commit_count: rows.iter().filter(|row| row.parents.len() > 1).count() as u32,
        dependent_branches: branches
            .iter()
            .map(|(name, digit, checked_out)| RepositoryInteractiveRebaseBranch {
                name: (*name).to_owned(),
                full_name: format!("refs/heads/{name}"),
                commit_id: object(*digit),
                checked_out: *checked_out,
            })
            .collect(),
        published_commit_count: 0,
        snapshot: "e".repeat(64),
    }
}

#[track_caller]
fn refusal<T: std::fmt::Debug>(result: std::result::Result<T, InteractiveRebaseRequestError>) -> String {
    result.unwrap_err().message
}

#[test]
fn a_reviewed_plan_names_every_commit_of_its_range_once() {
    let rows = [commit('1', Pick, "One"), commit('2', Pick, "Two")];
    let plan = plan_of(&rows, &[]);
    let input = request(&plan, with_actions(&plan, &[("One", Edit)]));
    let validated = validate_rows(&plan, &input).unwrap();
    assert_eq!(
        validated
            .iter()
            .map(|row| (row.subject.as_str(), row.action))
            .collect::<Vec<_>>(),
        [("One", Edit), ("Two", Pick)]
    );
    let changed = "The interactive rebase target changed. Review the plan again.";
    for other in [
        RepositoryInteractiveRebaseRequest {
            id: format!("repo-{}", "b".repeat(64)),
            ..input.clone()
        },
        RepositoryInteractiveRebaseRequest {
            onto_commit_id: None,
            ..input.clone()
        },
    ] {
        assert_eq!(refusal(validate_rows(&plan, &other)), changed);
    }
    let with = |actions: Vec<Row>| RepositoryInteractiveRebaseRequest {
        actions,
        ..input.clone()
    };
    let mut unknown = input.actions.clone();
    unknown[0].commit_id = object('9');
    let repeated = vec![
        input.actions[0].clone(),
        input.actions[1].clone(),
        input.actions[0].clone(),
    ];
    for actions in [unknown, repeated] {
        assert_eq!(
            refusal(validate_rows(&plan, &with(actions))),
            "The rebase plan contains an unknown or duplicate commit."
        );
    }
    assert_eq!(
        refusal(validate_rows(&plan, &with(input.actions[..1].to_vec()))),
        "The rebase plan must retain every reviewed commit as pick or drop."
    );
}

#[test]
fn the_first_retained_commit_cannot_be_combined_with_anything() {
    let rows = |actions: [RepositoryInteractiveRebaseCommand; 3]| {
        let [a, b, c] = actions;
        [commit('1', a, "One"), commit('2', b, "Two"), commit('3', c, "Three")]
    };
    for actions in [
        [Pick, Squash, Fixup],
        [Reword, Fixup, Squash],
        [Edit, Squash, Drop],
        [Drop, Drop, Pick],
        [Drop, Edit, Fixup],
        [Pick, Drop, Squash],
    ] {
        assert_eq!(validate_actions(&rows(actions)), Ok(()), "{actions:?}");
    }
    for actions in [
        [Squash, Pick, Pick],
        [Fixup, Pick, Pick],
        [Drop, Squash, Pick],
        [Drop, Drop, Fixup],
    ] {
        assert_eq!(
            refusal(validate_actions(&rows(actions))),
            "The first retained commit must be Pick, Reword, or Edit.",
            "{actions:?}"
        );
    }
    assert_eq!(
        refusal(validate_actions(&rows([Drop, Drop, Drop]))),
        "Keep at least one commit in the rebase plan."
    );
    assert_eq!(
        refusal(collect_message_contents(&rows([Drop, Squash, Pick]))),
        "A squash or fixup needs an earlier retained commit."
    );
}

#[test]
fn a_merge_plan_keeps_its_order_and_its_merges() {
    let mut rows = vec![
        commit('1', Pick, "One"),
        commit('2', Pick, "Two"),
        commit('3', Pick, "Merge"),
    ];
    rows[2].parents.push(object('2'));
    let plan = plan_of(&rows, &[]);
    let check = |change: &dyn Fn(&mut Vec<RepositoryInteractiveRebaseCommit>)| {
        let mut rows = rows.clone();
        change(&mut rows);
        validate_merge_plan(&plan, &rows, false)
    };
    assert_eq!(check(&|_| {}), Ok(()));
    for action in [Reword, Edit, Drop] {
        assert_eq!(check(&|rows| rows[1].action = action), Ok(()));
    }
    assert_eq!(check(&|rows| rows[2].action = Reword), Ok(()));
    let topology =
        "Merge plans preserve their topology: use Pick, Reword, Edit or Drop without reordering or combining commits.";
    assert_eq!(refusal(validate_merge_plan(&plan, &rows, true)), topology);
    assert_eq!(refusal(check(&|rows| rows.swap(0, 1))), topology);
    for action in [Squash, Fixup] {
        assert_eq!(refusal(check(&|rows| rows[1].action = action)), topology);
    }
    for action in [Edit, Drop] {
        assert_eq!(
            refusal(check(&|rows| rows[2].action = action)),
            "A merge node must be kept. Its message can be reworded; edit or drop individual commits on its branches."
        );
    }
}

#[test]
fn autosquash_moves_marked_picks_behind_their_target() {
    let squashed = |rows: &[RepositoryInteractiveRebaseCommit], originals: &[RepositoryInteractiveRebaseCommit]| {
        apply_autosquash(rows, originals)
            .iter()
            .map(|row| (row.commit_id.chars().next().unwrap(), row.action))
            .collect::<Vec<_>>()
    };
    let rows = [
        commit('1', Pick, "One"),
        commit('2', Pick, "Two and more"),
        commit('3', Pick, "fixup! One"),
        commit('4', Pick, "squash!\u{feff} Two"),
        commit('5', Pick, &format!("fixup! {}", "1".repeat(7))),
        commit('6', Pick, "fixup! Later"),
        commit('7', Edit, "fixup! One"),
        commit('8', Pick, "fixup! line\nbreak"),
        commit('9', Pick, "fixup! squash! One"),
    ];
    assert_eq!(
        squashed(&rows, &rows),
        [
            ('1', Pick),
            ('3', Fixup),
            ('5', Fixup),
            ('2', Pick),
            ('4', Squash),
            ('6', Pick),
            ('7', Edit),
            ('8', Pick),
            ('9', Pick),
        ]
    );
    // A reworded target is still found by its original subject; a dropped one is not a target.
    let mut reworded = rows[..3].to_vec();
    reworded[0].subject = "Renamed".to_owned();
    reworded[0].action = Reword;
    assert_eq!(squashed(&reworded, &rows), [('1', Reword), ('3', Fixup), ('2', Pick)]);
    reworded[0].action = Drop;
    assert_eq!(squashed(&reworded, &rows), [('1', Drop), ('2', Pick), ('3', Pick)]);
}

#[test]
fn writes_the_todo_of_a_linear_plan() {
    let mut rows = vec![
        commit('1', Reword, "One"),
        commit('2', Pick, "  Two\r\n  lines\t'q' "),
        commit('3', Fixup, "Three"),
        commit('4', Squash, "Four"),
        commit('5', Drop, "Five"),
        commit('6', Edit, "Six"),
        commit('7', Squash, "Seven"),
        commit('8', Edit, "Eight"),
        commit('9', Squash, "Nine"),
        commit('a', Edit, ""),
    ];
    rows[0].body = "\r\n\r\nBody\r\nmore  \n\n".to_owned();
    rows[1].body = "Two's body".to_owned();
    rows[6].body = "Seven's body\n".to_owned();
    rows[7].combined_message = Some("Reviewed\n\ntogether \n\n".to_owned());
    // Only a squash uses the combined message.
    rows[0].combined_message = Some("unused".to_owned());
    assert_eq!(
        collect_message_contents(&rows).unwrap(),
        [
            "One\n\nBody\nmore\n",
            "Two\n\nTwo's body\n\nFour\n",
            "Seven\n\nSeven's body",
            "Reviewed\n\ntogether\n",
        ]
    );
    let plan = plan_of(
        &rows,
        &[
            ("two", '2', false),
            ("held", '3', true),
            ("four", '4', false),
            ("five", '5', false),
            ("tip", 'a', false),
        ],
    );
    let files: Vec<String> = (0..4).map(|index| format!("/it's/message-{index}.txt")).collect();
    let amend =
        "exec git commit --amend --allow-empty --allow-empty-message --cleanup=verbatim --no-verify --file '/it'\\''s/message-";
    let lines = |references: bool| {
        let mut lines = vec![
            "# Git Workbench writes this reviewed plan.".to_owned(),
            format!("pick {} One", object('1')),
            format!("{amend}0.txt'"),
            format!("pick {} Two lines 'q'", object('2')),
            format!("fixup {} Three", object('3')),
            format!("fixup {} Four", object('4')),
            format!("{amend}1.txt'"),
        ];
        if references {
            lines.extend([
                "update-ref refs/heads/two".to_owned(),
                "update-ref refs/heads/four".to_owned(),
            ]);
        }
        lines.extend([
            format!("drop {} Five", object('5')),
            format!("edit {} Six", object('6')),
            format!("fixup {} Seven", object('7')),
            "exec 'editor' '--append-message' '/it'\\''s/message-2.txt'".to_owned(),
            format!("edit {} Eight", object('8')),
            format!("fixup {} Nine", object('9')),
            format!("{amend}3.txt'"),
            format!("edit {} ", object('a')),
        ]);
        if references {
            lines.push("update-ref refs/heads/tip".to_owned());
        }
        lines.join("\n") + "\n"
    };
    for references in [true, false] {
        let document = build_plan(&rows, &files, &plan, references, "'editor' '--append-message'").unwrap();
        assert_eq!(document.todo, lines(references));
        assert_eq!((document.replacements, document.update_refs), (None, None));
    }
}

#[test]
fn describes_a_merge_plan_commit_by_commit() {
    let mut rows = vec![
        commit('1', Edit, "One"),
        commit('2', Drop, "Two"),
        commit('3', Reword, "Merge"),
    ];
    rows[2].parents.push(object('2'));
    let plan = plan_of(
        &rows,
        &[
            ("one", '1', false),
            ("two", '2', false),
            ("held", '3', true),
            ("tip", '3', false),
        ],
    );
    let files = ["/m".to_owned()];
    let document = build_plan(&rows, &files, &plan, true, "editor").unwrap();
    let lines: Vec<_> = document
        .replacements
        .as_ref()
        .unwrap()
        .iter()
        .map(|row| &row.lines)
        .collect();
    assert_eq!(
        lines,
        [
            &vec![format!("edit {} One", object('1'))],
            &vec![format!("drop {} Two", object('2'))],
            &vec![
                MERGE_PLACEHOLDER.to_owned(),
                "exec git commit --amend --allow-empty --allow-empty-message --cleanup=verbatim --no-verify --file '/m'"
                    .to_owned()
            ],
        ]
    );
    assert_eq!(document.update_refs.unwrap(), ["refs/heads/one", "refs/heads/tip"]);
    let document = build_plan(&rows, &files, &plan, false, "editor").unwrap();
    assert_eq!(document.update_refs, Some(Vec::new()));
}

#[test]
fn an_empty_message_is_written_as_an_empty_line() {
    let mut rows = vec![commit('1', Reword, " \n ignored"), commit('2', Squash, "")];
    assert_eq!(collect_message_contents(&rows).unwrap(), ["\n"]);
    rows[0].body = "only a body".to_owned();
    assert_eq!(collect_message_contents(&rows).unwrap(), ["only a body\n"]);
}

#[test]
fn chooses_the_command_for_the_range() {
    let mut rows = vec![commit('1', Pick, "One"), commit('2', Pick, "Two")];
    let tail = |plan: &Plan, references| rebase_args(plan, references)[13..].join(" ");
    let mut plan = plan_of(&rows, &[]);
    assert_eq!(
        tail(&plan, true),
        format!("--no-rebase-merges --update-refs --onto {0} {0} main", object('0'))
    );
    rows[1].parents.push(object('1'));
    plan = plan_of(&rows, &[]);
    plan.onto_commit_id = None;
    plan.root = true;
    assert_eq!(
        tail(&plan, false),
        "--rebase-merges=no-rebase-cousins --no-update-refs --root main"
    );
}

// The contract of the two requests.

#[test]
fn requests_accept_exactly_what_the_contract_allows() {
    let id = repository_id();
    let action = json!({ "commitId": object('b'), "action": "pick", "subject": "s", "body": "" });
    let start = json!({
        "id": id, "ontoCommitId": null, "snapshot": "c".repeat(64), "actions": [action],
        "autosquash": false, "autostash": false,
    });
    let accepted = |value: &Value| {
        serde_json::from_value::<RepositoryInteractiveRebaseRequest>(value.clone())
            .is_ok_and(|request| request.validate().is_ok())
    };
    let changed = |key: &str, value: Value| {
        let mut changed = start.clone();
        changed[key] = value;
        changed
    };
    assert!(accepted(&start));
    let mut exec = action.clone();
    exec["action"] = json!("exec");
    let mut long = action.clone();
    long["subject"] = json!("x".repeat(16_385));
    let mut nulled = action.clone();
    nulled["combinedMessage"] = Value::Null;
    for refused in [
        changed("actions", json!([])),
        changed("actions", json!([exec])),
        changed("actions", json!([long])),
        changed("actions", json!([nulled])),
        changed("actions", json!(vec![action.clone(); 501])),
        changed("autostash", json!(true)),
        changed("updateRefs", Value::Null),
        changed("ontoCommitId", json!("HEAD")),
        changed("snapshot", json!("c")),
        changed("sequenceEditor", json!("sh")),
        changed("id", json!("repo-1")),
    ] {
        assert!(
            !accepted(&refused),
            "{}",
            refused.to_string().get(..200).unwrap_or_default()
        );
    }
    let mut stash = changed("autostash", json!(true));
    stash["changesSnapshot"] = json!("d".repeat(64));
    assert!(accepted(&stash));

    let read = |value: Value| {
        serde_json::from_value::<RepositoryInteractiveRebasePlanRequest>(value)
            .is_ok_and(|request| request.validate().is_ok())
    };
    let quick = json!({ "commitId": object('c'), "action": "edit" });
    assert!(read(
        json!({ "id": id, "ontoCommitId": object('b'), "quickAction": quick })
    ));
    assert!(!read(json!({ "id": id, "quickAction": quick })));
    assert!(!read(
        json!({ "id": id, "ontoCommitId": null, "quickAction": quick, "sequenceEditor": "sh" })
    ));
    assert!(!read(json!({ "id": id, "ontoCommitId": null, "actions": [] })));
    assert!(!read(
        json!({ "id": id, "ontoCommitId": null, "quickAction": { "commitId": "c", "action": "edit" } })
    ));
}

/// Git writes the files of every commit it applies again over ignored ones, without a word.
#[tokio::test]
async fn an_ignored_file_in_the_way_stops_the_rebase_only_when_its_commit_is_applied_again() {
    let f = Fixture::new().await;
    f.git(&["rm", "--quiet", "alpha.txt"]).await;
    f.git(&["commit", "--quiet", "-m", "Stop tracking alpha.txt"]).await;
    f.repository.commit_file("last.txt", "last\n", "Last").await;
    f.repository.ignore("alpha.txt");
    f.repository.write("alpha.txt", "mine\n");
    let before = f.head().await;

    let plan = f.plan(Some(&f.base)).await;
    let mut rows: Vec<Row> = plan.commits.iter().map(Row::from).collect();
    // Rows are newest first: this rewords the first commit after the one that added the file.
    let beta = rows.len() - 2;
    rows[beta].action = Reword;
    rows[beta].subject = "Add Beta again".to_owned();
    let outcome = f.start(&request(&plan, rows)).await.unwrap();
    assert_stopped(
        &outcome,
        FailureReason::LocalChanges,
        "Git ignores 'alpha.txt' here, and the rebase would overwrite it, so it was not started. Move or rename it \
         first, then try again.",
    );
    assert_eq!(f.head().await, before);
    assert_eq!(f.repository.read("alpha.txt"), "mine\n");
    assert!(f.git(&["for-each-ref", "refs/git-workbench"]).await.is_empty());

    // Git leaves everything before the first changed commit alone.
    let mut rows: Vec<Row> = plan.commits.iter().map(Row::from).collect();
    rows[0].action = Reword;
    rows[0].subject = "The last one".to_owned();
    assert_completed(&f.start(&request(&plan, rows)).await.unwrap());
    assert_eq!(f.repository.read("alpha.txt"), "mine\n");
}

/// Git writes no ISO date for such a commit, or none that is a date.
#[tokio::test]
async fn plans_commits_with_dates_outside_the_usual_range() {
    let f = Fixture::new().await;
    let parent = f.git(&["rev-parse", "HEAD"]).await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    for seconds in ["-300000000", "99999999999999"] {
        let person = format!("Old <old@example.test> {seconds} +0000");
        let file = f.repository.sibling("commit");
        let content = format!("tree {tree}\nparent {parent}\nauthor {person}\ncommitter {person}\n\nOld\n");
        std::fs::write(&file, content).unwrap();
        let old = f
            .git(&[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                file.to_str().unwrap(),
            ])
            .await;
        f.git(&["update-ref", "refs/heads/main", &old]).await;
        let plan = f.plan(Some(&f.base)).await;
        assert_eq!((plan.commits.len(), plan.commits[0].subject.as_str()), (7, "Old"));
    }
}

/// Git rewrites the checked-out branch first. When it cannot move the other one, it stops with a
/// rebase that has nothing left to do and that it refuses to continue.
#[tokio::test]
async fn a_dependent_branch_that_is_locked_at_the_end_does_not_leave_the_rebase_open() {
    let f = Fixture::new().await;
    f.git(&["branch", "dependent", "HEAD~3"]).await;
    let former = f.git(&["rev-parse", "dependent"]).await;
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[("Alpha", Reword)]);
    actions.last_mut().unwrap().subject = "Alpha reworded".to_owned();
    f.repository.write(".git/refs/heads/dependent.lock", "");
    let outcome = f
        .start(&RepositoryInteractiveRebaseRequest {
            update_refs: Some(true),
            ..request(&plan, actions)
        })
        .await
        .unwrap();
    assert!(outcome.succeeded, "{outcome:?}");
    let target = f.git(&["rev-parse", "HEAD~3"]).await;
    assert_eq!(
        outcome.message,
        format!(
            "Interactive rebase completed. Git could not move 'dependent' (to {}) along. It still has its former \
             commits. Reset it once no other Git process uses the repository.",
            &target[..7]
        )
    );
    assert_eq!(f.recovery().await.pending_operation, None);
    assert_eq!(f.git(&["show", "-s", "--format=%s", "main~5"]).await, "Alpha reworded");
    assert_eq!(f.branch().await, "main");
    assert_eq!(f.git(&["rev-parse", "dependent"]).await, former);
    assert_eq!(f.rebase_files(), Vec::<String>::new());
}

#[tokio::test]
async fn continuing_to_a_locked_dependent_branch_completes_the_rebase() {
    let f = Fixture::new().await;
    f.git(&["branch", "dependent", "HEAD~3"]).await;
    let plan = f.plan(Some(&f.base)).await;
    let input = RepositoryInteractiveRebaseRequest {
        update_refs: Some(true),
        ..request(&plan, with_actions(&plan, &[("Alpha", Edit)]))
    };
    assert!(!f.start(&input).await.unwrap().succeeded);
    f.amend("Alpha amended", "").await;
    f.repository.write(".git/refs/heads/dependent.lock", "");
    f.act(Action::Continue).await.unwrap();
    assert_eq!(f.recovery().await.pending_operation, None);
    assert_eq!(f.git(&["show", "-s", "--format=%s", "main~5"]).await, "Alpha amended");
    assert_eq!(f.branch().await, "main");
}

#[tokio::test]
async fn an_edit_after_a_dropped_commit_waits_for_the_amend() {
    let f = Fixture::new().await;
    let plan = f.plan(Some(&f.base)).await;
    let actions = with_actions(&plan, &[("Alpha", Drop), ("Beta", Edit)]);
    assert!(!f.start(&request(&plan, actions)).await.unwrap().succeeded);
    assert_eq!(f.recovery().await.rebase_edit, RebaseEditState::NeedsAmend);
    assert_eq!(f.commit_context().await.rebase_edit, RebaseEditState::NeedsAmend);
    f.amend("Beta amended", "").await;
    assert_eq!(f.recovery().await.rebase_edit, RebaseEditState::ReadyToContinue);
    f.act(Action::Continue).await.unwrap();
    assert_eq!(f.subjects(&format!("{}..HEAD~4", f.base)).await, "Beta amended",);
}

/// Rebuilding a merge of several branches can fail, and Git then resets hard.
#[tokio::test]
async fn a_plan_with_a_merge_of_several_branches_keeps_edits_git_was_told_to_ignore() {
    let f = Fixture::new().await;
    f.git(&["checkout", "--quiet", "-b", "one", &f.base]).await;
    f.repository.commit_file("shared.txt", "one\n", "One").await;
    f.git(&["checkout", "--quiet", "-b", "two", &f.base]).await;
    f.repository.commit_file("two.txt", "two\n", "Two").await;
    f.git(&["checkout", "--quiet", "-b", "topic", &f.base]).await;
    f.repository.commit_file("shared.txt", "topic\n", "Topic").await;
    let octopus = f
        .git(&[
            "commit-tree",
            "-m",
            "Octopus",
            "-p",
            "HEAD",
            "-p",
            "one",
            "-p",
            "two",
            "HEAD^{tree}",
        ])
        .await;
    f.git(&["reset", "--quiet", "--hard", &octopus]).await;
    f.git(&["update-index", "--assume-unchanged", "base.txt"]).await;
    f.repository.write("base.txt", "mine\n");
    let plan = f.plan(Some(&f.base)).await;
    let mut actions = with_actions(&plan, &[("Topic", Reword)]);
    let topic = actions.iter_mut().find(|row| row.action == Reword).unwrap();
    topic.subject = "Topic reworded".to_owned();
    let outcome = f.start(&request(&plan, actions)).await.unwrap();
    assert!(!outcome.succeeded);
    assert!(outcome.output.contains("octopus"), "{}", outcome.output);
    assert_eq!(f.repository.read("base.txt"), "mine\n");
    f.act(Action::Abort).await.unwrap();
    assert_eq!(f.repository.read("base.txt"), "mine\n");

    // The merge can also come after a stop.
    let plan = f.plan(Some(&f.base)).await;
    let actions = with_actions(&plan, &[("Topic", Edit)]);
    assert!(!f.start(&request(&plan, actions)).await.unwrap().succeeded);
    f.amend("Topic amended", "").await;
    let error = f.act(Action::Continue).await.unwrap_err();
    assert!(error.git_command().unwrap().stderr.contains("octopus"), "{error:?}");
    assert_eq!(f.repository.read("base.txt"), "mine\n");
}
