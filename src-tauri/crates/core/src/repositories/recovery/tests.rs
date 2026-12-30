use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::repositories::interactive_rebase_artifacts::{
    create_interactive_rebase_artifacts, rebase_backup_ref, write_rebase_plan, InteractiveRebaseArtifacts,
};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::repositories::rebase_sequence_editor::SequencePlan;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const UNREADABLE: &str =
    "Recovery metadata could not be read. Saved changes remain in Git stashes and refs/git-workbench/recovery.";
const STALE: &str = "The recovery state changed. Review it again before continuing.";

use RepositoryCommitPendingOperation as Pending;
use RepositoryLocalChangesPolicy as Policy;
use RepositoryRecoveryAction as Action;

fn id() -> String {
    format!("repo-{}", "a".repeat(64))
}

fn message(error: &Error) -> String {
    error
        .as_expected()
        .map(|expected| expected.message.clone())
        .unwrap_or_else(|| format!("unexpected: {error:?}"))
}

#[track_caller]
fn assert_failure<T: std::fmt::Debug>(result: Result<T>, code: ErrorCode, text: &str) {
    let error = result.unwrap_err();
    assert_eq!(message(&error), text);
    assert_eq!(error.as_expected().unwrap().code, code);
}

async fn head_of(repository: &TempRepo) -> RepositoryHead {
    let read = |args: &'static [&'static str]| async move {
        let result = repository.try_git(args).await.ok()?;
        Some(result.text().trim().to_owned())
    };
    RepositoryHead::from_parts(
        read(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await,
        read(&["rev-parse", "--verify", "--quiet", "HEAD"]).await,
    )
}

/// The recovery functions bound to one worktree. `HEAD` is read again for every call, as the
/// facade does.
struct Bench<'a> {
    runner: &'a dyn GitRun,
    repository: &'a TempRepo,
    id: String,
    git_dir: PathBuf,
}

impl<'a> Bench<'a> {
    fn new(repository: &'a TempRepo) -> Self {
        Self::with_runner(repository, &*repository.runner)
    }

    fn with_runner(repository: &'a TempRepo, runner: &'a dyn GitRun) -> Self {
        Self {
            runner,
            repository,
            id: id(),
            git_dir: repository.git_dir(),
        }
    }

    fn context<'b>(&'b self, head: &'b RepositoryHead) -> RecoveryContext<'b> {
        RecoveryContext {
            id: &self.id,
            cwd: &self.repository.path,
            git_dir: &self.git_dir,
            head,
        }
    }

    async fn try_state(&self) -> Result<RepositoryRecoveryState> {
        let head = head_of(self.repository).await;
        read_recovery(self.runner, self.context(&head)).await
    }

    async fn state(&self) -> RepositoryRecoveryState {
        let state = self.try_state().await.unwrap();
        sample("repositoryRecoveryStateSchema", &state);
        state
    }

    async fn preview(&self) -> RepositoryLocalChangesPreview {
        let preview = self.try_preview().await.unwrap();
        sample("repositoryLocalChangesPreviewSchema", &preview);
        preview
    }

    async fn try_preview(&self) -> Result<RepositoryLocalChangesPreview> {
        let head = head_of(self.repository).await;
        preview_local_changes(self.runner, self.context(&head)).await
    }

    /// Reviews the state and performs the action on it.
    async fn act(&self, action: Action, copy: Option<&str>) -> Result<Option<String>> {
        let snapshot = self.state().await.snapshot;
        self.act_on(&snapshot, action, copy).await
    }

    async fn act_on(&self, snapshot: &str, action: Action, copy: Option<&str>) -> Result<Option<String>> {
        let head = head_of(self.repository).await;
        let request = RepositoryRecoveryRequest {
            id: self.id.clone(),
            snapshot: snapshot.to_owned(),
            action,
            copy_id: copy.map(str::to_owned),
        };
        assert!(request.validate().is_ok());
        sample("repositoryRecoveryRequestSchema", &request);
        recover(self.runner, self.context(&head), &request, &CancellationToken::new()).await
    }

    /// Runs Git commands as the work of an operation, after a fresh preview.
    async fn around(&self, policy: Policy, title: &str, commands: &[&[&str]]) -> Result<&'static str> {
        let preview = self.preview().await;
        let head = head_of(self.repository).await;
        with_local_changes(
            self.runner,
            self.context(&head),
            LocalChangesInput {
                policy,
                expected: Some(&preview.snapshot),
                title,
                cancel: None,
            },
            || self.commands(commands),
            None,
        )
        .await
    }

    async fn commands(&self, commands: &[&[&str]]) -> Result<&'static str> {
        for command in commands {
            self.repository.try_git(command).await?;
        }
        Ok("done")
    }

    async fn checkout(&self, branch: &str, policy: Policy, expected: &str) -> Result<&'static str> {
        let head = head_of(self.repository).await;
        with_local_changes(
            self.runner,
            self.context(&head),
            LocalChangesInput {
                policy,
                expected: Some(expected),
                title: "checkout-branch",
                cancel: None,
            },
            || async move { self.commands(&[&["checkout", "--quiet", branch, "--"]]).await },
            Some(Box::new(|result, outcome| {
                assert_eq!(result, "done");
                match outcome {
                    CheckoutRecoveryOutcome::Conflicted => "conflicted",
                    CheckoutRecoveryOutcome::IndexNotRestored => "index-not-restored",
                    CheckoutRecoveryOutcome::NotReapplied(_) => "not-reapplied",
                }
            })),
        )
        .await
    }

    async fn stash_and_checkout(&self, branch: &str) -> Result<&'static str> {
        let preview = self.preview().await;
        self.checkout(branch, Policy::Stash, &preview.snapshot).await
    }
}

/// The prefix of the command to run before, and the commands to run.
type Intervention = (&'static str, Vec<Vec<String>>);

/// Records every command. It can fail a command before Git runs it or after it has completed.
struct Observed {
    inner: Arc<GitRunner>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
    fail_before: Option<&'static str>,
    fail_after: Option<&'static str>,
    armed: AtomicBool,
    /// Another program's commands, run once just before the first command with this prefix.
    intervene: Mutex<Option<Intervention>>,
}

impl Observed {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: repository.runner.clone(),
            calls: Mutex::new(Vec::new()),
            fail_before: None,
            fail_after: None,
            armed: AtomicBool::new(true),
            intervene: Mutex::new(None),
        }
    }

    fn intervening(repository: &TempRepo, before: &'static str, commands: &[&[&str]]) -> Self {
        let commands = commands
            .iter()
            .map(|args| args.iter().map(|value| (*value).to_owned()).collect())
            .collect();
        let observed = Self::new(repository);
        *observed.intervene.lock().unwrap() = Some((before, commands));
        observed
    }

    fn commands(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(args, _)| args.join(" "))
            .collect()
    }

    /// The commands that can change something.
    fn mutations(&self) -> Vec<String> {
        const READS: [&str; 12] = [
            "check-attr",
            "config --get",
            "-c core.fsmonitor=false",
            "stash list",
            "rev-parse",
            "branch --show-current",
            "name-rev",
            "show ",
            "for-each-ref",
            "symbolic-ref",
            "diff-tree",
            "ls-files",
        ];
        self.commands()
            .into_iter()
            .filter(|command| !READS.iter().any(|read| command.starts_with(read)) && !command.starts_with("ls-tree"))
            .collect()
    }

    fn fires(&self, prefix: Option<&str>, command: &str) -> bool {
        prefix.is_some_and(|prefix| command.starts_with(prefix)) && self.armed.swap(false, Ordering::SeqCst)
    }
}

#[async_trait]
impl GitRun for Observed {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let command = args.join(" ");
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        if self.fires(self.fail_before, &command) {
            return Err(Error::internal("Simulated interruption."));
        }
        let intervention = {
            let mut intervene = self.intervene.lock().unwrap();
            if intervene
                .as_ref()
                .is_some_and(|(before, _)| command.starts_with(before))
            {
                intervene.take()
            } else {
                None
            }
        };
        for other in intervention.map(|(_, commands)| commands).unwrap_or_default() {
            self.inner.run(&other, RunOptions::new(&options.cwd)).await?;
        }
        let result = self.inner.run(args, options).await?;
        if self.fires(self.fail_after, &command) {
            return Err(Error::internal("Simulated interruption."));
        }
        Ok(result)
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn document(repository: &TempRepo) -> Value {
    serde_json::from_str(&std::fs::read_to_string(repository.git_dir().join(RECOVERY_FILE)).unwrap()).unwrap()
}

fn plant(repository: &TempRepo, copies: &[Value]) {
    std::fs::write(
        repository.git_dir().join(RECOVERY_FILE),
        json!({ "version": 1, "copies": copies }).to_string(),
    )
    .unwrap();
}

fn planted(index: usize, commit: Option<&str>, pending: bool) -> Value {
    json!({
        "id": format!("123e4567-e89b-42d3-a456-{index:012}"),
        "commitId": commit,
        "title": "planted",
        "createdAt": "2026-01-31T12:00:00.000Z",
        "pending": pending,
    })
}

async fn unmerged(repository: &TempRepo) -> String {
    repository.git(&["ls-files", "--unmerged"]).await
}

async fn status(repository: &TempRepo) -> String {
    repository.git(&["status", "--porcelain"]).await
}

async fn branch(repository: &TempRepo) -> String {
    repository.git(&["branch", "--show-current"]).await
}

/// Runs a command that must stop with a conflict (or another non-zero exit).
async fn stops(repository: &TempRepo, args: &[&str]) {
    assert!(repository.try_git(args).await.unwrap_err().is_git_command(), "{args:?}");
}

async fn base() -> TempRepo {
    let repository = TempRepo::init().await;
    repository.write("unrelated.txt", "unrelated\n");
    repository.git(&["add", "--all"]).await;
    repository.commit_file("base.txt", "base\n", "base").await;
    repository
}

/// `feature` and `main` both change `base.txt`; `main` is checked out.
async fn diverged() -> TempRepo {
    let repository = base().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("base.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("base.txt", "main\n", "main").await;
    repository
}

/// `topic` changes `base.txt`; `main` is checked out at the base.
async fn with_topic() -> TempRepo {
    let repository = base().await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("base.txt", "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository
}

// Reading the state

#[tokio::test]
async fn an_idle_repository_has_nothing_to_recover() {
    let repository = base().await;
    let state = Bench::new(&repository).state().await;
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        json!({
            "copies": [],
            "rebaseBackups": [],
            "operationLabel": "No operation in progress",
            "pendingOperation": null,
            "conflictedCount": 0,
            "rebaseEdit": "none",
            "snapshot": state.snapshot,
        })
    );
    assert!(is_snapshot(&state.snapshot));
    assert_eq!(Bench::new(&repository).state().await.snapshot, state.snapshot);

    let unborn = TempRepo::init().await;
    assert_eq!(Bench::new(&unborn).state().await.pending_operation, None);
}

#[tokio::test]
async fn an_idle_token_ignores_edits_and_an_active_one_covers_them() {
    let repository = diverged().await;
    let bench = Bench::new(&repository);
    let idle = bench.state().await.snapshot;
    repository.write("unrelated.txt", "edited\n");
    assert_eq!(bench.state().await.snapshot, idle);

    stops(&repository, &["merge", "--no-edit", "feature"]).await;
    let active = bench.state().await.snapshot;
    assert_ne!(active, idle);
    assert_eq!(bench.state().await.snapshot, active);
    repository.write("unrelated.txt", "changed\n");
    let edited = bench.state().await.snapshot;
    assert_ne!(edited, active, "content of equal length must count");

    // Too large to hash: the size and the change time stand in for the contents.
    let large = std::fs::File::create(repository.path.join("unrelated.txt")).unwrap();
    large.set_len(9 * MIB).unwrap();
    let sparse = bench.state().await.snapshot;
    assert_ne!(sparse, edited);
    assert_eq!(bench.state().await.snapshot, sparse);
    large.set_len(9 * MIB + 1).unwrap();
    assert_ne!(bench.state().await.snapshot, sparse);
}

#[tokio::test]
async fn every_state_file_of_git_takes_part_in_the_token() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let mut known = HashSet::from([bench.state().await.snapshot]);
    // The others would start an operation or need one; these two are inert.
    for name in ["ORIG_HEAD", "sequencer/head"] {
        let path = repository.git_dir().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, repository.head().await).unwrap();
        assert!(known.insert(bench.state().await.snapshot), "{name}");
        std::fs::remove_file(&path).unwrap();
        // Something that is there but cannot be read must not look like nothing.
        std::fs::create_dir(&path).unwrap();
        assert_failure(
            bench.try_state().await,
            ErrorCode::OperationFailed,
            "Git recovery state could not be inspected safely.",
        );
        std::fs::remove_dir(&path).unwrap();
    }
    let large = std::fs::File::create(repository.git_dir().join("ORIG_HEAD")).unwrap();
    large.set_len(ANCHOR_SIZE_LIMIT + 1).unwrap();
    assert!(bench.try_state().await.unwrap_err().is_expected());
}

#[tokio::test]
async fn an_unreadable_document_is_never_taken_for_an_empty_one() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let path = repository.git_dir().join(RECOVERY_FILE);
    let copy = |change: &dyn Fn(&mut Value)| {
        let mut value = planted(1, None, false);
        change(&mut value);
        json!({ "version": 1, "copies": [value] }).to_string()
    };
    for text in [
        String::new(),
        "null".into(),
        "{".into(),
        json!({ "version": 2, "copies": [] }).to_string(),
        json!({ "copies": [] }).to_string(),
        json!({ "version": 1, "copies": [], "more": 1 }).to_string(),
        copy(&|value| value["id"] = json!("not-a-uuid")),
        copy(&|value| value["commitId"] = json!("abc")),
        copy(&|value| drop(value.as_object_mut().unwrap().remove("commitId"))),
        copy(&|value| value["createdAt"] = json!("yesterday")),
        copy(&|value| value["pending"] = json!(null)),
        copy(&|value| value["extra"] = json!(true)),
        json!({ "version": 1, "copies": (0..101).map(|index| planted(index, None, false)).collect::<Vec<_>>() })
            .to_string(),
    ] {
        std::fs::write(&path, &text).unwrap();
        assert_failure(bench.try_state().await, ErrorCode::OperationFailed, UNREADABLE);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "the original stays");
    }
    std::fs::File::create(&path)
        .unwrap()
        .set_len(DOCUMENT_SIZE_LIMIT + 1)
        .unwrap();
    assert_failure(bench.try_state().await, ErrorCode::OperationFailed, UNREADABLE);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_failure(bench.try_state().await, ErrorCode::OperationFailed, UNREADABLE);

    // Nothing is saved or discarded either while the list is unreadable.
    repository.write("base.txt", "edit\n");
    assert_failure(
        bench.around(Policy::Stash, "work", &[]).await,
        ErrorCode::OperationFailed,
        UNREADABLE,
    );
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(repository.git(&["stash", "list"]).await, "");
}

// Previewing local changes

#[tokio::test]
async fn the_preview_lists_each_path_once_and_reacts_to_every_edit() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let clean = bench.preview().await;
    assert_eq!((clean.paths.len(), clean.untracked_paths.len()), (0, 0));
    repository.git(&["mv", "unrelated.txt", "renamed.txt"]).await;
    repository.write("base.txt", "staged\n");
    repository.git(&["add", "base.txt"]).await;
    repository.write("base.txt", "staged\nunstaged\n");
    repository.write("new file.txt", "new\n");
    let preview = bench.preview().await;
    assert_eq!(preview.paths, ["base.txt", "renamed.txt", "unrelated.txt"]);
    assert_eq!(preview.untracked_paths, ["new file.txt"]);
    assert_eq!(preview.pending_operation, None);
    assert_ne!(preview.snapshot, clean.snapshot);
    repository.write("new file.txt", "NEW\n");
    assert_ne!(bench.preview().await.snapshot, preview.snapshot);

    let conflicted = diverged().await;
    stops(&conflicted, &["merge", "feature"]).await;
    assert_eq!(
        Bench::new(&conflicted).preview().await.pending_operation,
        Some(Pending::Merge)
    );
}

/// A repository with the submodules `one` and `two`, each at the first of its two commits, an
/// untracked nested repository, and the branch `topic`.
async fn with_repositories() -> TempRepo {
    let repository = base().await;
    let source = TempRepo::init().await;
    source.commit_file("inside.txt", "first\n", "First").await;
    source.commit_file("inside.txt", "second\n", "Second").await;
    let url = source.path.to_str().unwrap();
    for name in ["one", "two"] {
        repository
            .git(&[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "add",
                url,
                name,
            ])
            .await;
        repository
            .git_in(&repository.path.join(name), &["checkout", "--quiet", "HEAD~1"])
            .await;
    }
    repository.git(&["add", "one", "two"]).await;
    repository.git(&["commit", "--quiet", "-m", "Submodules"]).await;
    repository.git(&["branch", "topic"]).await;
    let nested = repository.path.join("nested");
    std::fs::create_dir(&nested).unwrap();
    repository.git_in(&nested, &["init", "--quiet"]).await;
    repository.write("nested/work.txt", "work\n");
    repository
}

#[tokio::test]
async fn saves_the_files_beside_submodules_and_nested_repositories() {
    for policy in [Policy::Stash, Policy::Discard] {
        let repository = with_repositories().await;
        let bench = Bench::new(&repository);
        let one = repository.path.join("one");
        let two = repository.path.join("two");
        // One is changed and not staged, the other staged and changed again inside.
        repository.git_in(&one, &["checkout", "--quiet", "-"]).await;
        repository.git_in(&two, &["checkout", "--quiet", "-"]).await;
        repository.git(&["add", "two"]).await;
        repository.write("two/inside.txt", "edited\n");
        repository.write("base.txt", "edited\n");
        repository.write("new.txt", "new\n");
        let preview = bench.preview().await;
        assert_eq!(preview.paths, ["base.txt"]);
        assert_eq!(preview.untracked_paths, ["new.txt"]);
        assert_eq!(preview.left_out, ["two", "one", "nested/"]);
        // What happens in those folders does not make the review out of date.
        repository.write("nested/more.txt", "more\n");
        assert_eq!(bench.preview().await.snapshot, preview.snapshot);

        let before = repository.git(&["status", "--porcelain"]).await;
        let staged = repository.git(&["ls-files", "--stage", "two"]).await;
        bench
            .around(policy, "Checkout topic", &[&["checkout", "--quiet", "topic"]])
            .await
            .unwrap();
        assert_eq!(branch(&repository).await, "topic");
        assert_eq!(repository.read("one/inside.txt"), "second\n");
        assert_eq!(repository.read("two/inside.txt"), "edited\n");
        assert_eq!(repository.read("nested/work.txt"), "work\n");
        if policy == Policy::Stash {
            assert_eq!(repository.git(&["status", "--porcelain"]).await, before);
            assert_eq!(repository.git(&["ls-files", "--stage", "two"]).await, staged);
            assert!(!bench.state().await.copies[0].pending);
        } else {
            assert_eq!(repository.read("base.txt"), "base\n");
            assert!(!repository.path.join("new.txt").exists());
            // The saved changes can be applied although the submodules still differ.
            let copy = bench.state().await.copies[0].id.clone();
            bench.act(Action::Apply, Some(&copy)).await.unwrap();
            assert_eq!(repository.git(&["status", "--porcelain"]).await, before);
        }
    }
}

/// Git would make an empty stash for the nested repository and none for the submodule.
#[tokio::test]
async fn makes_no_copy_when_only_submodules_and_nested_repositories_changed() {
    let repository = with_repositories().await;
    let bench = Bench::new(&repository);
    let one = repository.path.join("one");
    repository.git_in(&one, &["checkout", "--quiet", "-"]).await;
    let preview = bench.preview().await;
    assert_eq!((preview.paths.len(), preview.untracked_paths.len()), (0, 0));
    assert_eq!(preview.left_out, ["one", "nested/"]);
    bench
        .around(Policy::Stash, "Checkout topic", &[&["checkout", "--quiet", "topic"]])
        .await
        .unwrap();
    assert_eq!(branch(&repository).await, "topic");
    assert_eq!(repository.read("one/inside.txt"), "second\n");
    assert_eq!(bench.state().await.copies.len(), 0);
    assert_eq!(repository.git(&["stash", "list"]).await, "");
}

/// A deleted submodule whose folder is there again is no obstacle: Git leaves the folder alone.
#[tokio::test]
async fn saves_the_removal_of_a_submodule_with_its_folder_in_place() {
    let repository = with_repositories().await;
    let bench = Bench::new(&repository);
    repository.git(&["rm", "--quiet", "--cached", "one"]).await;
    repository.write("base.txt", "edited\n");
    let preview = bench.preview().await;
    assert_eq!(preview.paths, ["one", "base.txt"]);
    assert_eq!(preview.left_out, ["nested/", "one/"]);
    let before = repository.git(&["status", "--porcelain"]).await;
    bench
        .around(Policy::Stash, "Checkout topic", &[&["checkout", "--quiet", "topic"]])
        .await
        .unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, before);
    assert_eq!(repository.read("one/inside.txt"), "first\n");
}

#[tokio::test]
async fn aborts_a_conflict_beside_a_staged_submodule() {
    let repository = with_repositories().await;
    let bench = Bench::new(&repository);
    repository.git(&["checkout", "--quiet", "topic"]).await;
    repository.commit_file("base.txt", "topic\n", "Topic").await;
    repository.git(&["checkout", "--quiet", "-"]).await;
    let two = repository.path.join("two");
    repository.git_in(&two, &["checkout", "--quiet", "-"]).await;
    repository.git(&["add", "two"]).await;
    repository.write("base.txt", "local\n");
    let before = repository.git(&["status", "--porcelain"]).await;
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "conflicted");
    bench.act(Action::AbortCheckout, None).await.unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, before);
    assert_eq!(repository.read("two/inside.txt"), "second\n");
    assert_eq!(repository.read("base.txt"), "local\n");
}

#[tokio::test]
async fn refuses_to_preview_what_a_stash_cannot_hold() {
    let large = base().await;
    let file = std::fs::File::create(large.path.join("large.bin")).unwrap();
    file.set_len(PREVIEW_SIZE_LIMIT + 1).unwrap();
    assert_failure(
        Bench::new(&large).try_preview().await,
        ErrorCode::Unavailable,
        "Local changes exceed the safe preview size. Save them with Git first.",
    );

    let many = base().await;
    for index in 0..=10_000 {
        std::fs::write(many.path.join(format!("{index}.txt")), "").unwrap();
    }
    assert_failure(
        Bench::new(&many).try_preview().await,
        ErrorCode::Unavailable,
        "There are too many changes to preview safely. Commit or stash them with Git first.",
    );
}

// Local changes around an operation

#[tokio::test]
async fn stashes_and_reapplies_staged_unstaged_and_untracked_changes_on_checkout() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "staged\n");
    repository.git(&["add", "--all"]).await;
    repository.write("base.txt", "staged\nunstaged\n");
    repository.write("new.txt", "untracked\n");
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
    assert_eq!(branch(&repository).await, "topic");
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "staged");
    assert_eq!(repository.read("base.txt"), "staged\nunstaged\n");
    assert_eq!(repository.read("new.txt"), "untracked\n");
    assert_eq!(repository.git(&["stash", "list"]).await, "");
    let copies = bench.state().await.copies;
    assert_eq!(copies.len(), 1);
    assert!(!copies[0].pending);
    // The private reference keeps the commit although its stash entry is gone.
    assert_eq!(
        Some(repository.git(&["rev-parse", &recovery_ref(&copies[0].id)]).await),
        copies[0].commit_id
    );
    assert_eq!(copies[0].title, "checkout-branch");
}

#[tokio::test]
async fn drops_only_the_automatic_stash_after_a_one_shot_checkout() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "older saved work\n");
    repository
        .git(&["stash", "push", "--quiet", "-m", "Keep this older stash"])
        .await;
    let older = repository.git(&["rev-parse", "refs/stash"]).await;
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "current work\n");
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
    assert_eq!(repository.git(&["stash", "list", "--format=%H"]).await, older);
    assert_eq!(repository.read("base.txt"), "current work\n");
}

#[tokio::test]
async fn a_stash_that_cannot_be_dropped_does_not_undo_the_checkout() {
    let repository = base().await;
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "current work\n");
    let mut observed = Observed::new(&repository);
    observed.fail_before = Some("stash drop");
    let bench = Bench::with_runner(&repository, &observed);
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
    assert!(observed.commands().contains(&"stash drop stash@{0}".to_owned()));
    assert_eq!(repository.git(&["stash", "list", "--format=%gd"]).await, "stash@{0}");
    assert_eq!(repository.read("base.txt"), "current work\n");
}

#[tokio::test]
async fn retains_index_only_changes_for_recovery_when_an_index_fallback_merges_without_conflicts() {
    let repository = with_topic().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "index only\n");
    repository.git(&["add", "base.txt"]).await;
    repository.write("base.txt", "base\n");
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "index-not-restored");
    assert_eq!(unmerged(&repository).await, "");
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Stash));
    assert!(state.copies[0].pending);
    bench.act(Action::AbortCheckout, None).await.unwrap();
    assert_eq!(branch(&repository).await, "main");
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "index only");
    assert_eq!(repository.read("base.txt"), "base\n");
    assert_ne!(repository.git(&["stash", "list"]).await, "");
    let state = bench.state().await;
    assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
}

#[tokio::test]
async fn refuses_a_changed_discard_preview_and_retains_a_recoverable_copy_of_a_confirmed_discard() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "discard this\n");
    let old = bench.preview().await;
    repository.write("new.txt", "keep recoverable\n");
    assert_failure(
        bench.checkout("topic", Policy::Discard, &old.snapshot).await,
        ErrorCode::StaleSnapshot,
        "Local changes changed after the preview. Review them again.",
    );
    assert_eq!(branch(&repository).await, "main");
    assert_eq!(repository.read("base.txt"), "discard this\n");
    let preview = bench.preview().await;
    assert_eq!(preview.untracked_paths, ["new.txt"]);
    bench
        .checkout("topic", Policy::Discard, &preview.snapshot)
        .await
        .unwrap();
    assert_eq!(branch(&repository).await, "topic");
    assert_eq!(status(&repository).await, "");
    let copy = bench.state().await.copies.remove(0);
    assert!(!copy.pending);

    bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
    assert_eq!(repository.read("new.txt"), "keep recoverable\n");
    assert_eq!(repository.read("base.txt"), "discard this\n");
    let reviewed = bench.state().await;
    assert!(!reviewed.copies[0].pending);
    repository.git(&["checkout", "--quiet", "main"]).await;
    assert_failure(
        bench.act_on(&reviewed.snapshot, Action::Drop, Some(&copy.id)).await,
        ErrorCode::StaleSnapshot,
        STALE,
    );
    assert_eq!(bench.state().await.copies.len(), 1);
}

#[tokio::test]
async fn keeps_checkout_conflicts_resolvable_across_a_restart() {
    for staged in [false, true] {
        let repository = with_topic().await;
        let bench = Bench::new(&repository);
        repository.write("base.txt", "local\n");
        if staged {
            repository.git(&["add", "base.txt"]).await;
        }
        assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "conflicted");
        assert_eq!(branch(&repository).await, "topic");
        let state = bench.state().await;
        let copy = &state.copies[0];
        assert!(copy.pending);
        assert_eq!(state.checkout_return_branch.as_deref(), Some("main"));
        assert_eq!(state.conflicted_count, 1);
        assert!(state.operation_label.starts_with("Applying stash "));
        let saved = format!("{}:base.txt", copy.commit_id.as_ref().unwrap());
        assert_eq!(repository.git(&["show", &saved]).await, "local");
        assert_ne!(unmerged(&repository).await, "");

        assert_failure(
            bench.act(Action::Finish, Some(&copy.id)).await,
            ErrorCode::OperationFailed,
            "Finish or abort the Git operation before handling saved changes.",
        );
        repository.write("base.txt", "resolved\n");
        repository.git(&["add", "--", "base.txt"]).await;
        bench.act(Action::Finish, Some(&copy.id)).await.unwrap();
        assert_ne!(repository.git(&["stash", "list"]).await, "");
        assert_eq!(repository.git(&["show", ":base.txt"]).await, "resolved");
        let state = bench.state().await;
        assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
        assert_eq!(state.checkout_return_branch, None);
    }
}

#[tokio::test]
async fn aborts_checkout_conflicts_safely() {
    for case in ["return", "stay", "moved", "occupied"] {
        let repository = with_topic().await;
        let bench = Bench::new(&repository);
        let target = repository.git(&["rev-parse", "topic"]).await;
        repository.write("base.txt", "staged\n");
        repository.git(&["add", "base.txt"]).await;
        repository.write("base.txt", "staged\nunstaged\n");
        repository.write("new.txt", "untracked\n");
        // The index patch applies nowhere, so Git leaves the tree alone and the retry conflicts.
        assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "conflicted", "{case}");
        let saved = repository.git(&["rev-parse", "refs/stash"]).await;
        if case == "moved" {
            repository.git(&["update-ref", "refs/heads/main", &target]).await;
        }
        if case == "occupied" {
            let other = repository.sibling("other");
            repository
                .git(&["worktree", "add", "--quiet", other.to_str().unwrap(), "main"])
                .await;
        }
        // Independent edits outside the stash's rollback scope must survive either abort route.
        repository.write("independent.txt", "keep\n");
        let before = repository.git(&["ls-files", "--stage"]).await;
        let action = if case == "stay" {
            Action::Abort
        } else {
            Action::AbortCheckout
        };
        let result = bench.act(action, None).await;
        assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, saved);
        assert_eq!(repository.read("independent.txt"), "keep\n");
        if case == "moved" || case == "occupied" {
            assert_eq!(
                result.unwrap_err().as_expected().unwrap().code,
                ErrorCode::StaleSnapshot
            );
            assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
            assert_eq!(branch(&repository).await, "topic");
            let state = bench.state().await;
            assert_eq!(
                (state.pending_operation, state.copies[0].pending),
                (Some(Pending::Stash), true)
            );
            continue;
        }
        result.unwrap();
        assert_eq!(unmerged(&repository).await, "");
        let state = bench.state().await;
        assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
        if case == "return" {
            assert_eq!(branch(&repository).await, "main");
            assert_eq!(repository.git(&["show", ":base.txt"]).await, "staged");
            assert_eq!(repository.read("base.txt"), "staged\nunstaged\n");
            assert_eq!(repository.read("new.txt"), "untracked\n");
        } else {
            assert_eq!(branch(&repository).await, "topic");
            assert_eq!(repository.read("base.txt"), "topic\n");
            assert_eq!(repository.git(&["diff", "HEAD", "--", "base.txt"]).await, "");
        }
    }
}

#[tokio::test]
async fn resumes_an_interrupted_return_after_checkout_without_losing_the_saved_index() {
    let repository = with_topic().await;
    repository.write("base.txt", "saved index\n");
    repository.git(&["add", "base.txt"]).await;
    let bench = Bench::new(&repository);
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "conflicted");
    let mut observed = Observed::new(&repository);
    observed.fail_after = Some("checkout --no-recurse-submodules");
    let interrupted = Bench::with_runner(&repository, &observed);
    assert!(interrupted.act(Action::AbortCheckout, None).await.is_err());
    assert_eq!(branch(&repository).await, "main");
    assert!(bench.state().await.copies[0].pending);
    bench.act(Action::AbortCheckout, None).await.unwrap();
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "saved index");
    assert_ne!(repository.git(&["stash", "list"]).await, "");
    assert!(!bench.state().await.copies[0].pending);
}

#[tokio::test]
async fn reapplies_local_edits_around_a_merge_with_their_staged_state() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("feature.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("base.txt", "staged\n");
    repository.git(&["add", "--", "base.txt"]).await;
    repository.write("base.txt", "staged and edited\n");
    repository.write("untracked.txt", "untracked\n");
    bench
        .around(Policy::Stash, "Merge feature", &[&["merge", "--quiet", "feature"]])
        .await
        .unwrap();
    assert_eq!(repository.git(&["show", "HEAD:feature.txt"]).await, "feature");
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "staged");
    assert_eq!(repository.read("base.txt"), "staged and edited\n");
    assert_eq!(repository.read("untracked.txt"), "untracked\n");
    assert!(!bench.state().await.copies[0].pending);
    // Only a checkout drops its automatic stash.
    let listed = repository.git(&["stash", "list", "--format=%gs"]).await;
    assert!(listed.starts_with("On main: Git Workbench recovery "), "{listed}");
    assert!(listed.ends_with(": Merge feature"), "{listed}");
}

#[tokio::test]
async fn records_the_copy_before_the_stash_and_the_reference_before_the_work() {
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let observed = Observed::new(&repository);
    let bench = Bench::with_runner(&repository, &observed);
    bench.around(Policy::Discard, "Title", &[]).await.unwrap();
    let id = document(&repository)["copies"][0]["id"].as_str().unwrap().to_owned();
    let commit = repository.git(&["rev-parse", "refs/stash"]).await;
    assert_eq!(
        observed.mutations(),
        [
            format!("stash push --include-untracked --message Git Workbench recovery {id}: Title"),
            format!("update-ref refs/git-workbench/recovery/{id} {commit}"),
        ]
    );
    let created = document(&repository)["copies"][0]["createdAt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        std::fs::read_to_string(repository.git_dir().join(RECOVERY_FILE)).unwrap(),
        format!(
            "{{\"version\":1,\"copies\":[{{\"id\":\"{id}\",\"commitId\":\"{commit}\",\"title\":\"Title\",\"createdAt\":\"{created}\",\"pending\":false}}]}}\n"
        )
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let details = std::fs::metadata(repository.git_dir().join(RECOVERY_FILE)).unwrap();
        assert_eq!(details.permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn an_application_that_stops_while_saving_finds_the_work_again() {
    // Stopped before the stash: the edit is still in place and only the entry is left.
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let mut observed = Observed::new(&repository);
    observed.fail_before = Some("stash push");
    assert!(Bench::with_runner(&repository, &observed)
        .around(Policy::Stash, "work", &[])
        .await
        .is_err());
    let bench = Bench::new(&repository);
    let state = bench.state().await;
    let copy = &state.copies[0];
    assert_eq!((copy.commit_id.as_ref(), copy.pending), (None, true));
    assert_eq!(repository.read("base.txt"), "edit\n");
    repository.git(&["commit", "--quiet", "-am", "edit"]).await;
    assert_failure(
        bench.act(Action::Apply, Some(&copy.id)).await,
        ErrorCode::OperationFailed,
        "No completed stash was found for this entry. Inspect Git stashes before dismissing it.",
    );
    assert_failure(
        bench.act(Action::Drop, Some(&copy.id)).await,
        ErrorCode::OperationFailed,
        "Handle the pending saved changes before dismissing their entry.",
    );
    bench.act(Action::Finish, Some(&copy.id)).await.unwrap();
    bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
    assert_eq!(bench.state().await.copies, []);

    // Stopped after the stash: the entry's name leads to the commit, below a newer stash too.
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let mut observed = Observed::new(&repository);
    observed.fail_after = Some("stash push");
    assert!(Bench::with_runner(&repository, &observed)
        .around(Policy::Stash, "work", &[])
        .await
        .is_err());
    let commit = repository.git(&["rev-parse", "refs/stash"]).await;
    assert_eq!(document(&repository)["copies"][0]["commitId"], Value::Null);
    repository.write("unrelated.txt", "newer\n");
    repository.git(&["stash", "push", "--quiet", "-m", "newer"]).await;
    let bench = Bench::new(&repository);
    let state = bench.state().await;
    assert_eq!(state.copies[0].commit_id.as_ref(), Some(&commit));
    bench.act(Action::Apply, Some(&state.copies[0].id)).await.unwrap();
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(document(&repository)["copies"][0]["commitId"], json!(commit));
}

#[tokio::test]
async fn a_failed_operation_leaves_the_copy_pending_only_after_it_changed_something() {
    let missing: &[&str] = &["checkout", "--quiet", "missing"];
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let bench = Bench::new(&repository);
    let error = bench.around(Policy::Stash, "work", &[missing]).await.unwrap_err();
    assert!(error.is_git_command());
    assert!(!bench.state().await.copies[0].pending);
    assert_eq!(status(&repository).await, " M base.txt");
    assert_eq!(repository.read("base.txt"), "edit\n");

    let moving: &[&str] = &["commit", "--quiet", "--allow-empty", "-m", "moved"];
    let error = bench
        .around(Policy::Stash, "work", &[moving, missing])
        .await
        .unwrap_err();
    let (cause, kept) = ChangesKeptInRecovery::cause(&error);
    assert!(kept && cause.is_git_command());
    assert_eq!(
        ChangesKeptInRecovery::explain(error, "The work").to_string(),
        "The work did not complete. Saved changes are available in Recovery."
    );
    let state = bench.state().await;
    assert!(state.copies.iter().any(|copy| copy.pending));
    assert_eq!(status(&repository).await, "");
    // The next operation must not pile a second copy on the unhandled one.
    repository.write("unrelated.txt", "more\n");
    assert_failure(
        bench.around(Policy::Discard, "again", &[]).await,
        ErrorCode::OperationFailed,
        "Resolve the pending saved changes in Recovery first.",
    );
    assert_eq!(repository.read("unrelated.txt"), "more\n");
}

/// A cancellation that arrives when the work is done stops nothing.
#[tokio::test]
async fn puts_the_changes_back_although_the_operation_was_cancelled() {
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let bench = Bench::new(&repository);
    let preview = bench.preview().await;
    let head = head_of(&repository).await;
    let cancel = CancellationToken::new();
    let input = LocalChangesInput {
        policy: Policy::Stash,
        expected: Some(&preview.snapshot),
        title: "work",
        cancel: Some(&cancel),
    };
    let result = with_local_changes(
        bench.runner,
        bench.context(&head),
        input,
        || async {
            cancel.cancel();
            Ok(())
        },
        None,
    )
    .await;
    result.unwrap();
    assert!(!bench.state().await.copies[0].pending);
    assert_eq!(repository.read("base.txt"), "edit\n");
    repository.git(&["stash", "drop", "--quiet"]).await;

    // Cancelled while the changes were saved.
    repository.write("new.txt", "new\n");
    repository.git(&["add", "base.txt"]).await;
    let before = status(&repository).await;
    let preview = bench.preview().await;
    for policy in [Policy::Stash, Policy::Discard] {
        let saving = CancellationToken::new();
        let stop = saving.clone();
        let stopping = InterferingRunner::after(repository.runner.clone(), move |args| {
            if args.starts_with(&git_args!["stash", "push"]) {
                stop.cancel();
            }
        });
        let result: Result<()> = with_local_changes(
            &stopping,
            bench.context(&head),
            LocalChangesInput {
                policy,
                expected: Some(&preview.snapshot),
                title: "work",
                cancel: Some(&saving),
            },
            || async { panic!("must not run") },
            None,
        )
        .await;
        assert!(result.unwrap_err().is_cancelled());
        assert_eq!(status(&repository).await, before);
        assert_eq!(repository.read("base.txt"), "edit\n");
        assert_eq!(repository.read("new.txt"), "new\n");
        assert_eq!(repository.git(&["stash", "list"]).await, "");
        assert!(!bench.state().await.copies.last().unwrap().pending);
    }
    // Already cancelled: not even a kept working tree is worked on.
    for policy in [Policy::Keep, Policy::Stash] {
        let result: Result<()> = with_local_changes(
            bench.runner,
            bench.context(&head),
            LocalChangesInput { policy, ..input },
            || async { panic!("must not run") },
            None,
        )
        .await;
        assert!(result.unwrap_err().is_cancelled());
    }
}

/// The files as they are on disk, byte for byte.
fn on_disk(repository: &TempRepo, names: &[&str]) -> Vec<Vec<u8>> {
    names
        .iter()
        .map(|name| std::fs::read(repository.path.join(name)).unwrap())
        .collect()
}

/// Git stores one kind of line ending and checks out one kind. What was on disk is neither.
#[tokio::test]
async fn gives_back_the_line_endings_that_were_on_disk() {
    // Git quotes the last name. Windows has no file with a quotation mark in its name.
    let odd = if cfg!(windows) {
        "new fïle.txt"
    } else {
        "new \"file\".txt"
    };
    let names = ["crlf.txt", "lf.txt", "mixed.txt", odd];
    for setting in ["input", "true"] {
        let repository = base().await;
        repository.git(&["config", "core.autocrlf", setting]).await;
        for name in &names[..3] {
            repository.write(name, "one\ntwo\n");
        }
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "files"]).await;
        repository.git(&["branch", "other"]).await;
        repository.write("crlf.txt", "one\r\ntwo\r\nthree\r\n");
        repository.write("lf.txt", "one\ntwo\nthree\n");
        repository.write("mixed.txt", "one\r\ntwo\nthree\r\n");
        repository.write(names[3], "new\r\nfile\n");
        let before = on_disk(&repository, &names);
        let state = status(&repository).await;
        let bench = Bench::new(&repository);

        // Around a checkout, and from the copy that is kept.
        assert_eq!(bench.stash_and_checkout("other").await.unwrap(), "done");
        assert_eq!(on_disk(&repository, &names), before, "{setting}");
        assert_eq!(status(&repository).await, state);

        repository.git(&["reset", "--quiet", "--hard"]).await;
        repository.git(&["clean", "--quiet", "--force"]).await;
        let copy = bench.state().await.copies.remove(0);
        bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
        assert_eq!(on_disk(&repository, &names), before, "{setting}");

        let kept = exact_files::exact_files_ref(&copy.id);
        assert!(reference_exists(&*repository.runner, &repository.path, &kept)
            .await
            .unwrap());
        bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
        assert_eq!(repository.git(&["for-each-ref", "refs/git-workbench"]).await, "");
    }
}

/// Work that was done after the stash was applied is not replaced.
#[tokio::test]
async fn exact_files_replace_only_what_the_stash_wrote() {
    let repository = base().await;
    repository.git(&["config", "core.autocrlf", "input"]).await;
    repository.write("base.txt", "saved\r\n");
    let paths = ["base.txt".to_owned()];
    let head = head_of(&repository).await;
    let bench = Bench::new(&repository);
    save_discard_recovery(bench.runner, bench.context(&head), "discard", &paths)
        .await
        .unwrap();
    let copy = bench.state().await.copies.remove(0);
    let commit = copy.commit_id.unwrap();
    for (now, afterwards) in [("saved\n", "saved\r\n"), ("newer work\n", "newer work\n")] {
        repository.write("base.txt", now);
        exact_files::write_back(bench.runner, &repository.path, &copy.id, &commit)
            .await
            .unwrap();
        assert_eq!(repository.read("base.txt"), afterwards);
    }
    std::fs::remove_file(repository.path.join("base.txt")).unwrap();
    exact_files::write_back(bench.runner, &repository.path, &copy.id, &commit)
        .await
        .unwrap();
    assert!(!repository.path.join("base.txt").exists());
}

/// A filter such as one that strips the output of a notebook takes something away for good.
#[cfg(unix)]
#[tokio::test]
async fn gives_back_what_a_filter_leaves_out() {
    use std::os::unix::fs::PermissionsExt;
    let repository = base().await;
    repository.git(&["config", "filter.strip.clean", "sed /output/d"]).await;
    repository.git(&["config", "filter.upper.clean", "tr a-z A-Z"]).await;
    repository.git(&["config", "filter.upper.smudge", "tr A-Z a-z"]).await;
    repository.write(".gitattributes", "*.strip filter=strip\n*.upper filter=upper\n");
    repository.write("a.strip", "input\n");
    repository.write("b.upper", "text\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "files"]).await;
    let notebook = repository.write("a.strip", "input 2\noutput 2\n");
    std::fs::set_permissions(&notebook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repository.write("b.upper", "text 2\n");
    let bench = Bench::new(&repository);
    bench.around(Policy::Stash, "work", &[]).await.unwrap();
    assert_eq!(repository.read("a.strip"), "input 2\noutput 2\n");
    let mode = std::fs::metadata(&notebook).unwrap().permissions().mode();
    assert_eq!(mode & 0o100, 0o100);
    // The other filter gives everything back by itself, so its files have no second copy.
    let copy = bench.state().await.copies.remove(0);
    let kept = exact_files::exact_files_ref(&copy.id);
    let kept = repository.git(&["ls-tree", "-r", "--name-only", &kept]).await;
    assert_eq!(kept, "a.strip");
}

#[tokio::test]
async fn saves_nothing_when_there_is_nothing_to_save_or_nothing_was_asked() {
    let repository = base().await;
    let observed = Observed::new(&repository);
    let bench = Bench::with_runner(&repository, &observed);
    assert_eq!(bench.around(Policy::Stash, "clean", &[]).await.unwrap(), "done");
    repository.write("base.txt", "edit\n");
    assert_eq!(bench.checkout("main", Policy::Keep, "").await.unwrap(), "done");
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(observed.mutations(), [] as [&str; 0]);
    assert!(!repository.git_dir().join(RECOVERY_FILE).exists());

    let head = head_of(&repository).await;
    for expected in [None, Some("")] {
        let result = with_local_changes(
            bench.runner,
            bench.context(&head),
            LocalChangesInput {
                policy: Policy::Stash,
                expected,
                title: "unreviewed",
                cancel: None,
            },
            || async { Ok(()) },
            None,
        )
        .await;
        assert_failure(
            result,
            ErrorCode::StaleSnapshot,
            "Local changes changed after the preview. Review them again.",
        );
    }
}

/// Git deletes an ignored file to put a deleted one back, and no stash holds an ignored file.
#[tokio::test]
async fn saves_nothing_while_an_ignored_file_is_in_the_place_of_a_deleted_one() {
    for policy in [Policy::Stash, Policy::Discard] {
        let repository = with_topic().await;
        repository.write(".git/info/exclude", "*.ignored\nfolder\n");
        repository.write("folder/tracked.txt", "tracked\n");
        repository.git(&["add", "--force", "folder/tracked.txt"]).await;
        repository.git(&["commit", "--quiet", "-m", "folder"]).await;
        std::fs::remove_file(repository.path.join("unrelated.txt")).unwrap();
        repository.write("unrelated.txt/mine.ignored", "mine\n");
        std::fs::remove_dir_all(repository.path.join("folder")).unwrap();
        repository.write("folder", "mine\n");
        let before = status(&repository).await;
        let bench = Bench::new(&repository);
        assert_failure(
            bench.around(policy, "work", &[&["checkout", "--quiet", "topic"]]).await,
            ErrorCode::OperationFailed,
            "'folder', 'unrelated.txt/mine.ignored' are in the place of a deleted file, and a stash could not give \
             them back. Nothing was saved. Move them elsewhere first.",
        );
        assert_eq!(repository.read("unrelated.txt/mine.ignored"), "mine\n");
        assert_eq!(repository.read("folder"), "mine\n");
        assert_eq!(
            (status(&repository).await, branch(&repository).await),
            (before, "main".into())
        );
        assert_eq!(repository.git(&["stash", "list"]).await, "");
        assert!(bench.state().await.copies.is_empty());

        // An untracked file in the place of the folder is saved with the others and comes back.
        std::fs::remove_dir_all(repository.path.join("unrelated.txt")).unwrap();
        repository.write(".git/info/exclude", "");
        bench.around(policy, "work", &[]).await.unwrap();
        let copy = bench.state().await.copies[0].commit_id.clone().unwrap();
        assert_eq!(repository.git(&["show", &format!("{copy}^3:folder")]).await, "mine");
        assert_eq!(repository.path.join("folder").is_file(), policy == Policy::Stash);
    }
}

#[tokio::test]
async fn refuses_to_save_during_an_operation_or_beyond_the_limit() {
    let repository = diverged().await;
    let bench = Bench::new(&repository);
    stops(&repository, &["cherry-pick", "feature"]).await;
    assert_failure(
        bench.around(Policy::Stash, "work", &[]).await,
        ErrorCode::OperationFailed,
        "Finish or abort the cherry-pick first.",
    );
    assert_ne!(unmerged(&repository).await, "");

    let repository = base().await;
    let bench = Bench::new(&repository);
    let commit = repository.head().await;
    let copies: Vec<Value> = (0..100).map(|index| planted(index, Some(&commit), false)).collect();
    plant(&repository, &copies);
    repository.write("base.txt", "edit\n");
    assert_failure(
        bench.around(Policy::Stash, "work", &[]).await,
        ErrorCode::OperationFailed,
        "Dismiss old recovery entries before saving more changes.",
    );
    let head = head_of(&repository).await;
    assert_failure(
        save_discard_recovery(bench.runner, bench.context(&head), "discard", &[]).await,
        ErrorCode::OperationFailed,
        "Dismiss old recovery entries before discarding more changes.",
    );
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(repository.git(&["stash", "list"]).await, "");
}

#[tokio::test]
async fn does_not_apply_over_changes_an_operation_left_staged() {
    let repository = with_topic().await;
    let bench = Bench::new(&repository);
    repository.write("unrelated.txt", "saved\n");
    bench
        .around(
            Policy::Stash,
            "Cherry-pick without a commit",
            &[&["cherry-pick", "--no-commit", "topic"]],
        )
        .await
        .unwrap();
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "topic");
    assert_eq!(repository.read("unrelated.txt"), "unrelated\n");
    let state = bench.state().await;
    assert!(state.copies[0].pending);
    assert_failure(
        bench.act(Action::Apply, Some(&state.copies[0].id)).await,
        ErrorCode::OperationFailed,
        "Commit or save current changes before applying a recovery copy.",
    );
    repository.git(&["commit", "--quiet", "-m", "picked"]).await;
    bench.act(Action::Apply, Some(&state.copies[0].id)).await.unwrap();
    assert_eq!(repository.read("unrelated.txt"), "saved\n");
    assert!(!bench.state().await.copies[0].pending);
}

#[tokio::test]
async fn a_conflicting_reapplication_outside_a_checkout_is_a_failure_that_keeps_the_copy() {
    let repository = with_topic().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "local\n");
    let error = bench
        .around(Policy::Stash, "Merge", &[&["merge", "--quiet", "topic"]])
        .await
        .unwrap_err();
    let text = message(&error);
    assert!(
        text.starts_with("Saved changes need attention in Recovery. The recovery copy is retained. "),
        "{text}"
    );
    assert!(text.contains("CONFLICT"), "{text}");
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Stash));
    assert_eq!((state.conflicted_count, state.checkout_return_branch), (1, None));
    assert!(state.copies[0].pending);
    assert_failure(
        bench.act(Action::AbortCheckout, None).await,
        ErrorCode::OperationFailed,
        "There is no interrupted checkout to return from.",
    );
    assert_failure(
        bench.act(Action::Skip, None).await,
        ErrorCode::OperationFailed,
        "Git does not support skipping a stash from Recovery.",
    );
    assert_failure(
        bench.act(Action::Continue, None).await,
        ErrorCode::OperationFailed,
        "Resolve and stage all conflicted files before continuing.",
    );
    repository.write("base.txt", "resolved\n");
    repository.git(&["add", "base.txt"]).await;
    bench.act(Action::Continue, None).await.unwrap();
    let state = bench.state().await;
    assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "resolved");
    assert_ne!(repository.git(&["stash", "list"]).await, "");
}

// Discards

#[tokio::test]
async fn saves_tracked_work_before_a_discard_without_moving_anything() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "local staged\n");
    repository.git(&["add", "--all"]).await;
    repository.write("base.txt", "local unstaged\n");
    repository.write("untracked.txt", "keep untracked\n");
    let before = (status(&repository).await, repository.head().await);
    let head = head_of(&repository).await;
    save_discard_recovery(bench.runner, bench.context(&head), "Discard base.txt", &[])
        .await
        .unwrap();
    assert_eq!((status(&repository).await, repository.head().await), before);
    assert_eq!(repository.read("base.txt"), "local unstaged\n");
    assert_eq!(repository.git(&["stash", "list"]).await, "");
    let copy = bench.state().await.copies.remove(0);
    assert_eq!((copy.title.as_str(), copy.pending), ("Discard base.txt", false));
    let commit = copy.commit_id.clone().unwrap();
    assert_eq!(repository.git(&["rev-parse", &recovery_ref(&copy.id)]).await, commit);
    assert_eq!(
        repository.git(&["show", &format!("{commit}:base.txt")]).await,
        "local unstaged"
    );
    assert_eq!(
        repository.git(&["show", &format!("{commit}^2:base.txt")]).await,
        "local staged"
    );

    repository.git(&["reset", "--quiet", "--hard", "HEAD~0"]).await;
    std::fs::remove_file(repository.path.join("untracked.txt")).unwrap();
    bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
    assert_eq!(repository.read("base.txt"), "local unstaged\n");
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "local staged");
}

#[tokio::test]
async fn refuses_a_discard_git_cannot_save() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let head = head_of(&repository).await;
    assert_failure(
        save_discard_recovery(bench.runner, bench.context(&head), "nothing", &[]).await,
        ErrorCode::OperationFailed,
        "Git could not save a recovery copy; no changes were discarded.",
    );
    assert!(!repository.git_dir().join(RECOVERY_FILE).exists());
}

// Saved copies

#[tokio::test]
async fn dismissing_a_copy_removes_its_reference_and_keeps_the_stash() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "edit\n");
    bench.around(Policy::Discard, "first", &[]).await.unwrap();
    repository.write("base.txt", "second edit\n");
    bench.around(Policy::Discard, "second", &[]).await.unwrap();
    let copies = bench.state().await.copies;
    assert_failure(
        bench
            .act(Action::Drop, Some("123e4567-e89b-42d3-a456-426614174000"))
            .await,
        ErrorCode::OperationFailed,
        "That saved recovery entry no longer exists.",
    );
    assert_failure(
        bench.act(Action::Apply, None).await,
        ErrorCode::OperationFailed,
        "That saved recovery entry no longer exists.",
    );
    bench.act(Action::Drop, Some(&copies[0].id)).await.unwrap();
    assert_eq!(bench.state().await.copies, copies[1..]);
    assert_eq!(
        repository
            .git(&["for-each-ref", "--format=%(refname)", "refs/git-workbench/recovery"])
            .await,
        recovery_ref(&copies[1].id)
    );
    assert_eq!(repository.git(&["stash", "list"]).await.lines().count(), 2);

    // A reference that moved is not deleted, and then the entry stays as well.
    let head = repository.head().await;
    repository
        .git(&["update-ref", &recovery_ref(&copies[1].id), &head])
        .await;
    assert!(bench
        .act(Action::Drop, Some(&copies[1].id))
        .await
        .unwrap_err()
        .is_git_command());
    assert_eq!(bench.state().await.copies, copies[1..]);
}

#[tokio::test]
async fn handles_a_copy_only_when_no_conflict_or_operation_is_in_the_way() {
    let repository = diverged().await;
    let bench = Bench::new(&repository);
    let commit = repository.head().await;
    plant(&repository, &[planted(1, Some(&commit), true)]);
    let copy = "123e4567-e89b-42d3-a456-000000000001";
    stops(&repository, &["merge", "feature"]).await;
    for action in [Action::Apply, Action::Finish, Action::Drop] {
        assert_failure(
            bench.act(action, Some(copy)).await,
            ErrorCode::OperationFailed,
            "Finish or abort the Git operation before handling saved changes.",
        );
    }
    // Conflicts without an operation, as an external `stash apply` leaves them.
    std::fs::remove_file(repository.git_dir().join("MERGE_HEAD")).unwrap();
    let state = bench.state().await;
    assert_eq!((state.pending_operation, state.conflicted_count), (None, 1));
    assert_eq!(state.operation_label, "Unfinished conflict");
    assert_failure(
        bench.act(Action::Apply, Some(copy)).await,
        ErrorCode::OperationFailed,
        "Resolve and stage conflicted files, then mark the saved changes resolved.",
    );
    assert_failure(
        bench.act(Action::Finish, Some(copy)).await,
        ErrorCode::OperationFailed,
        "Resolve and stage the remaining conflicted files first.",
    );
    assert!(bench.state().await.copies[0].pending);
    repository.git(&["add", "base.txt"]).await;
    bench.act(Action::Finish, Some(copy)).await.unwrap();
    assert!(!bench.state().await.copies[0].pending);
}

#[tokio::test]
async fn an_apply_that_conflicts_marks_the_copy_pending_again() {
    let repository = with_topic().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "local\n");
    bench.around(Policy::Discard, "discard", &[]).await.unwrap();
    repository.git(&["merge", "--quiet", "topic"]).await;
    let copy = bench.state().await.copies.remove(0);
    let error = bench.act(Action::Apply, Some(&copy.id)).await.unwrap_err();
    assert!(message(&error).starts_with("Saved changes need attention in Recovery."));
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Stash));
    assert!(state.copies[0].pending);
    bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.read("base.txt"), "topic\n");
    assert_eq!(status(&repository).await, "");
    assert!(!bench.state().await.copies[0].pending);
    assert_ne!(repository.git(&["stash", "list"]).await, "");
}

// Operations in progress

#[tokio::test]
async fn refuses_a_way_out_when_nothing_is_in_progress_or_the_state_changed() {
    let repository = diverged().await;
    let observed = Observed::new(&repository);
    let bench = Bench::with_runner(&repository, &observed);
    for action in [Action::Continue, Action::Skip, Action::Abort, Action::AbortCheckout] {
        assert_failure(
            bench.act(action, None).await,
            ErrorCode::OperationFailed,
            "No Git operation is waiting for recovery.",
        );
    }
    let idle = bench.state().await.snapshot;
    stops(&repository, &["merge", "feature"]).await;
    assert_failure(
        bench.act_on(&idle, Action::Abort, None).await,
        ErrorCode::StaleSnapshot,
        STALE,
    );
    let head = head_of(&repository).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let request = RepositoryRecoveryRequest {
        id: id(),
        snapshot: bench.state().await.snapshot,
        action: Action::Abort,
        copy_id: None,
    };
    let result = recover(bench.runner, bench.context(&head), &request, &cancel).await;
    assert!(result.unwrap_err().is_cancelled());
    assert_eq!(observed.mutations(), [] as [&str; 0]);
    assert_ne!(unmerged(&repository).await, "");
}

#[tokio::test]
async fn continues_a_merge_conflict_after_a_fresh_state_read() {
    let repository = diverged().await;
    let parents = format!(
        "{} {}",
        repository.head().await,
        repository.git(&["rev-parse", "feature"]).await
    );
    stops(&repository, &["merge", "feature"]).await;
    let observed = Observed::new(&repository);
    let bench = Bench::with_runner(&repository, &observed);
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Merge));
    assert_eq!(state.operation_label, "Merging branch 'feature' into 'main'");
    assert_failure(
        bench.act(Action::Continue, None).await,
        ErrorCode::OperationFailed,
        "Resolve and stage all conflicted files before continuing.",
    );
    assert_failure(
        bench.act(Action::Skip, None).await,
        ErrorCode::OperationFailed,
        "Git does not support skipping a merge from Recovery.",
    );
    assert_failure(
        bench.act(Action::AbortCheckout, None).await,
        ErrorCode::OperationFailed,
        "There is no interrupted checkout to return from.",
    );
    repository.write("base.txt", "resolved\n");
    repository.git(&["add", "--", "base.txt"]).await;
    repository.git(&["config", "core.editor", "false"]).await;
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(bench.state().await.pending_operation, None);
    assert_eq!(repository.git(&["show", "HEAD:base.txt"]).await, "resolved");
    assert_eq!(repository.git(&["show", "-s", "--format=%P", "HEAD"]).await, parents);
    assert_eq!(status(&repository).await, "");
    assert_eq!(observed.mutations(), ["merge --continue"]);

    let calls = observed.calls.lock().unwrap();
    let (_, options) = calls.iter().find(|(args, _)| args[0] == "merge").unwrap();
    assert_eq!(
        options.env,
        [
            ("GIT_EDITOR".to_owned(), ":".into()),
            ("GIT_SEQUENCE_EDITOR".to_owned(), ":".into())
        ]
    );
    assert_eq!(options.timeout_ms, Some(120_000));
    assert_eq!(options.max_output_bytes, Some(4 * 1024 * 1024));
    assert!(options.cancel.is_some());
}

/// Leaves `main` in a conflicting merge of `feature`.
async fn conflicting_merge(kind: &str) -> TempRepo {
    let repository = TempRepo::init().await;
    repository.write("unrelated.txt", "base\n");
    repository.write("value.txt", if kind == "binary" { &b"\0\x01"[..] } else { b"base\n" });
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    let change = |side: &'static str| {
        let repository = &repository;
        async move {
            match kind {
                "delete" if side == "feature" => drop(repository.git(&["rm", "--quiet", "value.txt"]).await),
                "rename" => {
                    let name = format!("{side}-name.txt");
                    repository.git(&["mv", "value.txt", &name]).await;
                }
                "add" => drop(repository.write("added.txt", format!("{side}\n"))),
                "binary" => drop(repository.write("value.txt", if side == "feature" { b"\0\x02" } else { b"\0\x03" })),
                _ => drop(repository.write("value.txt", format!("{side}\n"))),
            }
            repository.git(&["add", "--all"]).await;
            repository.git(&["commit", "--quiet", "-m", side]).await;
        }
    };
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    change("feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    change("main").await;
    stops(&repository, &["merge", "--no-edit", "feature"]).await;
    repository
}

#[tokio::test]
async fn aborts_an_external_merge_and_retains_unrelated_edits() {
    for kind in ["binary", "delete", "add", "rename"] {
        let repository = conflicting_merge(kind).await;
        let head = repository.head().await;
        repository.write("unrelated.txt", "keep this edit\n");
        repository.write("note.txt", "keep this untracked file\n");
        Bench::new(&repository).act(Action::Abort, None).await.unwrap();
        assert_eq!(repository.head().await, head, "{kind}");
        assert_eq!(repository.git(&["diff", "--cached"]).await, "", "{kind}");
        assert_eq!(unmerged(&repository).await, "", "{kind}");
        assert_eq!(repository.read("unrelated.txt"), "keep this edit\n");
        assert_eq!(repository.read("note.txt"), "keep this untracked file\n");
        assert_eq!(Bench::new(&repository).state().await.pending_operation, None);
    }
}

#[tokio::test]
async fn completes_a_resolved_merge_without_touching_unrelated_changes() {
    for kind in ["binary", "delete", "add", "rename"] {
        let repository = conflicting_merge(kind).await;
        let head = repository.head().await;
        let source = repository.git(&["rev-parse", "feature"]).await;
        repository.write("unrelated.txt", "keep unstaged\n");
        repository.write("note.txt", "keep untracked\n");
        // Take the other side's version of everything that conflicts.
        let paths = repository.git(&["diff", "--name-only", "--diff-filter=U"]).await;
        for path in paths.lines() {
            if repository.try_git(&["checkout", "feature", "--", path]).await.is_err() {
                repository.git(&["rm", "--quiet", "--force", "--", path]).await;
            }
        }
        assert_eq!(unmerged(&repository).await, "", "{kind}");
        Bench::new(&repository).act(Action::Continue, None).await.unwrap();
        assert_eq!(
            repository.git(&["show", "-s", "--format=%P", "HEAD"]).await,
            format!("{head} {source}")
        );
        assert_eq!(repository.git(&["rev-parse", "HEAD^{tree}"]).await, {
            repository.git(&["rev-parse", "feature^{tree}"]).await
        });
        assert_eq!(repository.read("unrelated.txt"), "keep unstaged\n");
        assert_eq!(repository.read("note.txt"), "keep untracked\n");
    }
}

#[tokio::test]
async fn a_command_git_refuses_is_returned_with_its_output() {
    let repository = diverged().await;
    let bench = Bench::new(&repository);
    stops(&repository, &["cherry-pick", "feature"]).await;
    // An empty result: Git asks for a skip or an explicit empty commit.
    repository.write("base.txt", "main\n");
    repository.git(&["add", "base.txt"]).await;
    let error = bench.act(Action::Continue, None).await.unwrap_err();
    assert!(error.is_git_command());
    assert_eq!(bench.state().await.pending_operation, Some(Pending::CherryPick));
}

#[tokio::test]
async fn continues_a_resolved_cherry_pick_and_aborts_a_revert() {
    let repository = diverged().await;
    let bench = Bench::new(&repository);
    let before = repository.head().await;
    stops(&repository, &["cherry-pick", "feature"]).await;
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::CherryPick));
    assert_eq!(state.operation_label, "Cherry-pick conflict on 'main'");
    repository.write("base.txt", "feature\n");
    repository.git(&["add", "base.txt"]).await;
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(bench.state().await.pending_operation, None);
    assert_eq!(repository.git(&["show", "-s", "--format=%s %P", "HEAD"]).await, {
        format!("feature {before}")
    });
    assert_eq!(repository.read("base.txt"), "feature\n");

    let head = repository.head().await;
    stops(&repository, &["revert", "--no-edit", "HEAD~1"]).await;
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Revert));
    assert_eq!(state.operation_label, "Revert conflict on 'main'");
    bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.read("base.txt"), "feature\n");
    assert_eq!(status(&repository).await, "");
    assert_eq!(bench.state().await.pending_operation, None);
}

#[tokio::test]
async fn skips_an_empty_cherry_pick_and_preserves_the_current_tree() {
    let repository = base().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("base.txt", "same\n", "Feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let head = repository.commit_file("base.txt", "same\n", "Already applied").await;
    stops(&repository, &["cherry-pick", "feature"]).await;
    let bench = Bench::new(&repository);
    bench.act(Action::Skip, None).await.unwrap();
    assert_eq!(repository.head().await, head);
    assert_eq!(status(&repository).await, "");
    assert_eq!(bench.state().await.pending_operation, None);
}

#[tokio::test]
async fn ends_a_no_commit_operation_without_replaying_it_over_the_resolution() {
    for command in ["cherry-pick", "revert"] {
        for action in [Action::Continue, Action::Abort] {
            let repository = diverged().await;
            // The revision-set form, as the application runs it, makes Git keep its sequencer state.
            // The cherry-pick takes `feature`; the revert undoes a commit that has a successor.
            let (source, taken) = if command == "revert" {
                repository.commit_file("base.txt", "latest\n", "latest").await;
                ("HEAD~1^!", "base\n")
            } else {
                ("feature^!", "feature\n")
            };
            let current = repository.read("base.txt");
            let head = repository.head().await;
            stops(&repository, &[command, "--no-commit", source]).await;
            let observed = Observed::new(&repository);
            let bench = Bench::with_runner(&repository, &observed);
            let state = bench.state().await;
            assert_eq!(state.pending_operation.unwrap().as_str(), command);
            // A saved copy stays pending: the staged result is still to be committed.
            let copy = planted(1, Some(&head), true);
            if action == Action::Continue {
                plant(&repository, &[copy]);
                repository.write("base.txt", taken);
                repository.git(&["add", "base.txt"]).await;
            }
            bench.act(action, None).await.unwrap();
            assert_eq!(repository.head().await, head);
            let state = bench.state().await;
            assert_eq!(state.pending_operation, None);
            let (expected, option) = match action {
                Action::Continue => (taken, "--quit"),
                _ => (current.as_str(), "--abort"),
            };
            assert_eq!(repository.git(&["show", ":base.txt"]).await, expected.trim_end());
            assert_eq!(repository.read("base.txt"), expected);
            assert_eq!(observed.mutations(), [format!("{command} {option}")]);
            assert!(state.copies.iter().all(|copy| copy.pending));
        }
    }
}

#[tokio::test]
async fn aborts_a_squash_and_preserves_a_later_unrelated_edit() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let before = repository.head().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository
        .commit_file("feature.txt", "feature\n", "feature addition")
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git(&["merge", "--quiet", "--squash", "feature"]).await;
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Squash));
    assert_eq!(state.operation_label, "Squashing commits into 'main'");
    assert_failure(
        bench.act(Action::Skip, None).await,
        ErrorCode::OperationFailed,
        "Git does not support skipping a squash from Recovery.",
    );
    repository.write("base.txt", "unrelated later edit\n");
    bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.head().await, before);
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
    assert_eq!(repository.read("base.txt"), "unrelated later edit\n");
    assert!(!repository.path.join("feature.txt").exists());
    assert!(!repository.git_dir().join("SQUASH_MSG").exists());
    assert_eq!(bench.state().await.pending_operation, None);
}

#[tokio::test]
async fn defers_saved_local_changes_until_the_squash_is_continued() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository
        .commit_file("feature.txt", "feature\n", "feature addition")
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let before = repository.head().await;
    repository.write("base.txt", "saved edit\n");
    bench
        .around(Policy::Stash, "Squash", &[&["merge", "--quiet", "--squash", "feature"]])
        .await
        .unwrap();
    assert_eq!(repository.read("base.txt"), "base\n");
    assert!(bench.state().await.copies[0].pending);
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(repository.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
    assert!(repository
        .git(&["show", "-s", "--format=%B", "HEAD"])
        .await
        .contains("feature addition"));
    assert_eq!(repository.read("base.txt"), "saved edit\n");
    let state = bench.state().await;
    assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
}

#[tokio::test]
async fn reapplies_the_saved_state_once_a_conflicting_merge_or_rebase_is_left() {
    for command in ["merge", "rebase"] {
        for action in [Action::Abort, Action::Continue] {
            let repository = diverged().await;
            let bench = Bench::new(&repository);
            let before = repository.head().await;
            repository.write("saved.txt", "saved\n");
            repository.git(&["add", "--", "saved.txt"]).await;
            let error = bench
                .around(Policy::Stash, "Pull", &[&[command, "feature"]])
                .await
                .unwrap_err();
            let (cause, kept) = ChangesKeptInRecovery::cause(&error);
            assert!(kept && cause.is_git_command());
            let state = bench.state().await;
            assert_eq!(state.pending_operation.unwrap().as_str(), command);
            assert!(!repository.path.join("saved.txt").exists());
            if action == Action::Continue {
                repository.write("base.txt", "resolved result\n");
                repository.git(&["add", "base.txt"]).await;
            }
            bench.act(action, None).await.unwrap();
            let state = bench.state().await;
            assert_eq!((state.pending_operation, state.copies[0].pending), (None, false));
            assert_eq!(branch(&repository).await, "main");
            assert_eq!(repository.git(&["show", ":saved.txt"]).await, "saved");
            assert_eq!(repository.read("saved.txt"), "saved\n");
            assert_ne!(repository.git(&["stash", "list"]).await, "");
            if action == Action::Abort {
                assert_eq!(repository.head().await, before);
            } else {
                assert_eq!(repository.git(&["show", "HEAD:base.txt"]).await, "resolved result");
                assert_eq!(repository.git(&["rev-list", "--count", "--merges", "HEAD"]).await, {
                    if command == "merge" {
                        "1"
                    } else {
                        "0"
                    }
                });
            }
        }
    }
}

#[tokio::test]
async fn retains_stash_provenance_and_an_abort_only_restores_affected_paths() {
    let repository = base().await;
    repository.write("base.txt", "saved\n");
    repository.git(&["stash", "push", "--quiet", "-m", "Saved value"]).await;
    let stash = repository.git(&["rev-parse", "refs/stash"]).await;
    let head = repository.commit_file("base.txt", "main\n", "Main value").await;
    repository.write("note.txt", "keep\n");
    begin_stash_application(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        &stash,
        None,
    )
    .await
    .unwrap();
    stops(&repository, &["stash", "apply", &stash]).await;
    let bench = Bench::new(&repository);
    let state = bench.state().await;
    assert_eq!(
        state.operation_label,
        format!("Applying stash {} to 'main'", &stash[..7])
    );
    assert_eq!(state.conflicted_count, 1);
    repository.write("unrelated.txt", "new unrelated work\n");
    repository.git(&["add", "unrelated.txt"]).await;
    bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.git(&["show", ":unrelated.txt"]).await, "new unrelated work");
    assert_eq!(repository.read("base.txt"), "main\n");
    assert_eq!(repository.read("note.txt"), "keep\n");
    assert_eq!(repository.git(&["stash", "list", "--format=%H"]).await, stash);
}

// Rebases

#[tokio::test]
async fn skips_a_conflicted_rebase_commit() {
    let repository = diverged().await;
    let feature = repository.git(&["rev-parse", "feature"]).await;
    stops(&repository, &["rebase", "feature"]).await;
    let bench = Bench::new(&repository);
    let state = bench.state().await;
    assert_eq!(state.pending_operation, Some(Pending::Rebase));
    assert_eq!(state.operation_label, "Rebase conflict while replaying 'main'");
    bench.act(Action::Skip, None).await.unwrap();
    assert_eq!(bench.state().await.pending_operation, None);
    assert_eq!(repository.head().await, feature);
    assert_eq!(branch(&repository).await, "main");
    assert_eq!(status(&repository).await, "");
}

#[tokio::test]
async fn leaves_a_conflicting_sync_from_its_detached_head() {
    let repository = diverged().await;
    let topic = repository.head().await;
    let bench = Bench::new(&repository);
    stops(&repository, &["rebase", "feature"]).await;
    assert_eq!(head_of(&repository).await.state, HeadState::Detached);
    bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.head().await, topic);
    assert_eq!(status(&repository).await, "");

    stops(&repository, &["rebase", "feature"]).await;
    repository.write("base.txt", "resolved");
    repository.git(&["add", "base.txt"]).await;
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(repository.git(&["show", "HEAD:base.txt"]).await, "resolved");
    assert_eq!(
        repository.git(&["rev-parse", "HEAD~1"]).await,
        repository.git(&["rev-parse", "feature"]).await
    );
}

/// `main` with the commits `alpha`, `beta` and `gamma` on the tagged `start`, each adding a file.
async fn series() -> TempRepo {
    let repository = base().await;
    repository.git(&["tag", "start"]).await;
    for name in ["alpha", "beta", "gamma"] {
        repository.commit_file(&format!("{name}.txt"), name, name).await;
    }
    repository
}

/// Starts a real interactive rebase onto `start` with the application's own plan and artifacts.
async fn interactive(repository: &TempRepo, todo: &str, extra: &[&str]) -> InteractiveRebaseArtifacts {
    let backup = RepositoryRebaseBackup {
        id: uuid::Uuid::new_v4().to_string(),
        commit_id: repository.head().await,
        branch_name: "main".to_owned(),
        backup_branch: None,
        created_at: now_iso(),
    };
    let artifacts = create_interactive_rebase_artifacts(&repository.git_dir(), &backup, &["message".to_owned()])
        .await
        .unwrap();
    repository
        .git(&["update-ref", &artifacts.backup_ref, &backup.commit_id])
        .await;
    write_rebase_plan(&artifacts, &SequencePlan::new(todo)).await.unwrap();
    let mut args = git_args!["rebase", "--interactive"];
    args.extend(extra.iter().map(|value| (*value).to_owned()));
    args.push("start".to_owned());
    let options = RunOptions::new(&repository.path).env("GIT_SEQUENCE_EDITOR", &artifacts.sequence_editor);
    // Whether a stop at `edit` is a failure depends on the way Git stops; the state tells.
    let _ = repository.runner.run(&args, options).await;
    artifacts
}

async fn todo(repository: &TempRepo, steps: &[(&str, &str)]) -> String {
    let mut text = String::new();
    for (command, revision) in steps {
        if *command == "update-ref" {
            text += &format!("update-ref {revision}\n");
        } else {
            let commit = repository.git(&["rev-parse", revision]).await;
            text += &format!("{command} {commit}\n");
        }
    }
    text
}

#[tokio::test]
async fn an_edit_stop_continues_only_after_the_commit_was_amended() {
    let repository = series().await;
    let original = repository.head().await;
    let plan = todo(&repository, &[("edit", "main~2"), ("pick", "main~1"), ("pick", "main")]).await;
    let artifacts = interactive(&repository, &plan, &[]).await;
    let bench = Bench::new(&repository);
    let state = bench.state().await;
    assert_eq!(
        (state.pending_operation, state.rebase_edit),
        (Some(Pending::Rebase), RebaseEditState::NeedsAmend)
    );
    assert_eq!(state.rebase_backups.len(), 1);
    assert_failure(
        bench.act(Action::Continue, None).await,
        ErrorCode::OperationFailed,
        "Amend the paused interactive-rebase commit in Local Changes before continuing.",
    );
    let backup = state.rebase_backups[0].id.clone();
    assert_failure(
        bench.act(Action::DismissRebaseBackup, Some(&backup)).await,
        ErrorCode::OperationFailed,
        "Finish or abort the operation before dismissing a history backup.",
    );
    repository
        .git(&["commit", "--quiet", "--amend", "-m", "alpha amended"])
        .await;
    let reviewed = bench.state().await;
    assert_eq!(reviewed.rebase_edit, RebaseEditState::ReadyToContinue);

    // An edit of the remaining list from outside is honoured, but only after a new review.
    let list = repository.git_dir().join("rebase-merge/git-rebase-todo");
    let beta = repository.git(&["rev-parse", &format!("{original}~1")]).await;
    let text = std::fs::read_to_string(&list).unwrap();
    assert!(text.contains(&format!("pick {beta}")), "{text}");
    std::fs::write(&list, text.replace(&format!("pick {beta}"), &format!("drop {beta}"))).unwrap();
    assert_failure(
        bench.act_on(&reviewed.snapshot, Action::Continue, None).await,
        ErrorCode::StaleSnapshot,
        STALE,
    );
    assert!(artifacts.plan_file.exists());
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(branch(&repository).await, "main");
    assert_eq!(
        repository
            .git(&["log", "--reverse", "--format=%s", "start..HEAD"])
            .await,
        "alpha amended\ngamma"
    );
    // The plan and messages are gone; the original history is not.
    assert!(!artifacts.plan_file.exists());
    assert!(!Path::new(&artifacts.message_files[0]).exists());
    let state = bench.state().await;
    assert_eq!(
        (state.pending_operation, state.rebase_edit),
        (None, RebaseEditState::None)
    );
    assert_eq!(
        repository.git(&["rev-parse", &rebase_backup_ref(&backup)]).await,
        original
    );

    assert_failure(
        bench.act(Action::DismissRebaseBackup, None).await,
        ErrorCode::OperationFailed,
        "Finish or abort the operation before dismissing a history backup.",
    );
    bench.act(Action::DismissRebaseBackup, Some(&backup)).await.unwrap();
    assert_eq!(bench.state().await.rebase_backups, []);
    assert!(repository
        .try_git(&["rev-parse", "--verify", "--quiet", &rebase_backup_ref(&backup)])
        .await
        .is_err());
}

#[tokio::test]
async fn aborting_an_interactive_conflict_restores_the_branch_and_keeps_the_backup() {
    for action in [Action::Abort, Action::Continue] {
        let repository = base().await;
        repository.git(&["tag", "start"]).await;
        repository.commit_file("collision.txt", "one\n", "A").await;
        let head = repository.commit_file("collision.txt", "two\n", "B").await;
        let plan = todo(&repository, &[("drop", "main~1"), ("pick", "main")]).await;
        let artifacts = interactive(&repository, &plan, &[]).await;
        let bench = Bench::new(&repository);
        let state = bench.state().await;
        assert_eq!(
            (state.pending_operation, state.conflicted_count),
            (Some(Pending::Rebase), 1)
        );
        if action == Action::Continue {
            repository.write("collision.txt", "resolved\n");
            repository.git(&["add", "collision.txt"]).await;
        }
        bench.act(action, None).await.unwrap();
        assert_eq!(branch(&repository).await, "main");
        assert_eq!(status(&repository).await, "");
        if action == Action::Abort {
            assert_eq!(repository.head().await, head);
            assert_eq!(repository.read("collision.txt"), "two\n");
        } else {
            assert_eq!(repository.git(&["show", "HEAD:collision.txt"]).await, "resolved");
            assert_eq!(repository.git(&["rev-list", "--count", "start..HEAD"]).await, "1");
        }
        assert_eq!(bench.state().await.rebase_backups.len(), 1);
        assert_eq!(repository.git(&["rev-parse", &artifacts.backup_ref]).await, head);
        assert!(!artifacts.plan_file.exists());
    }
}

#[tokio::test]
async fn protects_a_dependent_branch_while_the_rebase_is_paused() {
    for change in ["moved", "checked-out", "removed", "unreadable", "unchanged"] {
        let repository = series().await;
        let original = repository.head().await;
        repository.git(&["branch", "dependent", "main~1"]).await;
        let plan = todo(
            &repository,
            &[
                ("pick", "main~2"),
                ("pick", "main~1"),
                ("update-ref", "refs/heads/dependent"),
                ("edit", "main"),
            ],
        )
        .await;
        interactive(&repository, &plan, &["--update-refs"]).await;
        repository
            .git(&["commit", "--quiet", "--amend", "-m", "gamma changed"])
            .await;
        let record = repository.git_dir().join("rebase-merge/update-refs");
        match change {
            "moved" => drop(repository.git(&["update-ref", "refs/heads/dependent", "start"]).await),
            "checked-out" => {
                let path = repository.sibling("dependent");
                repository
                    .git(&["worktree", "add", "--quiet", path.to_str().unwrap(), "dependent"])
                    .await;
            }
            "removed" => drop(repository.git(&["update-ref", "-d", "refs/heads/dependent"]).await),
            "unreadable" => {
                let file = std::fs::OpenOptions::new().write(true).open(&record).unwrap();
                assert!(file.metadata().unwrap().len() > 0);
                // A sparse file over the limit is refused by the state itself.
                file.set_len(ANCHOR_SIZE_LIMIT + 1).unwrap();
            }
            _ => {}
        }
        let bench = Bench::new(&repository);
        let dependent = repository.git(&["for-each-ref", "refs/heads/dependent"]).await;
        let head = repository.head().await;
        if change == "unreadable" {
            assert!(bench.try_state().await.is_err());
            #[cfg(unix)]
            {
                let copy = repository.sibling("copy");
                std::fs::write(&copy, "refs/heads/dependent\n").unwrap();
                std::fs::remove_file(&record).unwrap();
                std::os::unix::fs::symlink(&copy, &record).unwrap();
                assert_failure(
                    bench.act(Action::Skip, None).await,
                    ErrorCode::OperationFailed,
                    "The dependent branch state could not be read safely.",
                );
            }
            continue;
        }
        let result = bench.act(Action::Continue, None).await;
        if change == "unchanged" {
            result.unwrap();
            assert_eq!(bench.state().await.pending_operation, None);
            assert_eq!(repository.git(&["log", "-1", "--format=%s"]).await, "gamma changed");
            continue;
        }
        assert_failure(
            result,
            ErrorCode::StaleSnapshot,
            if change == "removed" {
                "A dependent branch was removed. Restore it or abort this rebase."
            } else {
                "Dependent branch 'dependent' changed or was checked out in another worktree. Restore its reviewed state or abort this rebase."
            },
        );
        assert_eq!(repository.head().await, head);
        assert_eq!(
            repository.git(&["for-each-ref", "refs/heads/dependent"]).await,
            dependent
        );
        // An abort never moves the dependent branch, so it stays available.
        bench.act(Action::Abort, None).await.unwrap();
        assert_eq!(repository.head().await, original);
        assert_eq!(
            repository.git(&["for-each-ref", "refs/heads/dependent"]).await,
            dependent
        );
    }
}

#[tokio::test]
async fn preserves_untracked_work_around_a_rebase() {
    let repository = series().await;
    let bench = Bench::new(&repository);
    repository.write("later.txt", "keep me\n");
    bench
        .around(
            Policy::Stash,
            "Rebase",
            &[&["rebase", "--quiet", "--force-rebase", "--root"]],
        )
        .await
        .unwrap();
    assert_eq!(repository.read("later.txt"), "keep me\n");
    assert_eq!(status(&repository).await, "?? later.txt");
}

#[tokio::test]
async fn works_on_a_linked_worktree_through_its_own_git_directory() {
    let repository = diverged().await;
    let path = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", path.to_str().unwrap()])
        .await;
    let git_dir = PathBuf::from(repository.git_in(&path, &["rev-parse", "--absolute-git-dir"]).await);
    let merge = git_args!["merge", "feature"];
    assert!(repository.runner.run(&merge, RunOptions::new(&path)).await.is_err());
    let commit = repository.git_in(&path, &["rev-parse", "HEAD"]).await;
    let head = RepositoryHead::from_parts(Some("linked".into()), Some(commit.clone()));
    let id = id();
    let context = RecoveryContext {
        id: &id,
        cwd: &path,
        git_dir: &git_dir,
        head: &head,
    };
    let state = read_recovery(&*repository.runner, context).await.unwrap();
    assert_eq!(state.pending_operation, Some(Pending::Merge));
    assert_eq!(Bench::new(&repository).state().await.pending_operation, None);
    let request = RepositoryRecoveryRequest {
        id: id.clone(),
        snapshot: state.snapshot,
        action: Action::Abort,
        copy_id: None,
    };
    recover(&*repository.runner, context, &request, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(repository.git_in(&path, &["status", "--porcelain"]).await, "");
    assert_eq!(repository.git_in(&path, &["rev-parse", "HEAD"]).await, commit);
}

// Contract

#[test]
fn requests_and_policies_match_the_contract() {
    let request = |action: &str| json!({ "id": id(), "snapshot": "b".repeat(64), "action": action });
    for action in [
        Action::Continue,
        Action::Skip,
        Action::Abort,
        Action::AbortCheckout,
        Action::Apply,
        Action::Finish,
        Action::Drop,
        Action::DismissRebaseBackup,
    ] {
        let parsed: RepositoryRecoveryRequest = serde_json::from_value(request(action.as_str())).unwrap();
        assert_eq!(parsed.action, action);
        assert!(parsed.validate().is_ok());
        assert_eq!(
            sample("repositoryRecoveryRequestSchema", &parsed),
            request(action.as_str())
        );
    }
    for policy in [Policy::Keep, Policy::Stash, Policy::Discard] {
        sample("repositoryLocalChangesPolicySchema", &policy);
    }
    let with = |key: &str, value: Value| {
        let mut request = request("drop");
        request[key] = value;
        request
    };
    for malformed in [
        with("copyId", Value::Null),
        with("action", json!("reset")),
        with("extra", json!(1)),
    ] {
        assert!(serde_json::from_value::<RepositoryRecoveryRequest>(malformed).is_err());
    }
    for invalid in [
        with("copyId", json!("x")),
        with("id", json!("repo-1")),
        with("snapshot", json!("B".repeat(64))),
    ] {
        let parsed: RepositoryRecoveryRequest = serde_json::from_value(invalid).unwrap();
        assert!(parsed.validate().is_err());
    }
}

/// The facade runs these in spawned tasks.
#[test]
fn the_futures_can_move_between_threads() {
    fn assert_send<T: Send>(_: &T) {}
    async fn all(repository: &TempRepo, request: &RepositoryRecoveryRequest) {
        let head = RepositoryHead::unknown();
        let bench = Bench::new(repository);
        let context = bench.context(&head);
        let cancel = CancellationToken::new();
        let input = LocalChangesInput {
            policy: Policy::Keep,
            expected: None,
            title: "",
            cancel: Some(&cancel),
        };
        assert_send(&read_recovery(bench.runner, context));
        assert_send(&preview_local_changes(bench.runner, context));
        assert_send(&save_discard_recovery(bench.runner, context, "", &[]));
        assert_send(&recover(bench.runner, context, request, &cancel));
        assert_send(&with_local_changes(
            bench.runner,
            context,
            input,
            || async { Ok(String::new()) },
            Some(Box::new(|value, _| value)),
        ));
    }
    let _ = all;
}

#[tokio::test]
async fn continues_a_merge_of_nested_renames_after_the_old_directory_has_disappeared() {
    let repository = TempRepo::init().await;
    repository.commit_file("old/value.txt", "base\n", "Nested base").await;
    let rename = |directory: &'static str| {
        let repository = &repository;
        async move {
            std::fs::create_dir(repository.path.join(directory)).unwrap();
            let target = format!("{directory}/value.txt");
            repository.git(&["mv", "old/value.txt", &target]).await;
            repository.git(&["commit", "--quiet", "-am", directory]).await;
        }
    };
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    rename("feature-dir").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    rename("main-dir").await;
    stops(&repository, &["merge", "--no-edit", "feature"]).await;
    let _ = std::fs::remove_dir_all(repository.path.join("old"));
    let bench = Bench::new(&repository);
    assert!(bench.state().await.conflicted_count > 0);
    repository
        .git(&["rm", "--quiet", "--cached", "old/value.txt", "main-dir/value.txt"])
        .await;
    repository.git(&["add", "feature-dir/value.txt"]).await;
    std::fs::remove_dir_all(repository.path.join("main-dir")).unwrap();
    bench.act(Action::Continue, None).await.unwrap();
    assert_eq!(
        repository.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await,
        "feature-dir/value.txt"
    );
    assert_eq!(status(&repository).await, "");
}

#[tokio::test]
async fn continues_a_resolved_submodule_conflict_without_changing_its_dirty_checkout() {
    let child = base().await;
    child.git(&["checkout", "--quiet", "-b", "side"]).await;
    let theirs = child.commit_file("base.txt", "side\n", "Side").await;
    child.git(&["checkout", "--quiet", "main"]).await;
    let ours = child.commit_file("base.txt", "main\n", "Main").await;
    let repository = base().await;
    let url = child.path.to_str().unwrap();
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            url,
            "module",
        ])
        .await;
    let module = repository.path.join("module");
    repository
        .git_in(&module, &["checkout", "--quiet", &format!("{ours}~1")])
        .await;
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Submodule base"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.git_in(&module, &["checkout", "--quiet", &theirs]).await;
    repository.git(&["commit", "--quiet", "-am", "Submodule feature"]).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git_in(&module, &["checkout", "--quiet", &ours]).await;
    repository.git(&["commit", "--quiet", "-am", "Submodule main"]).await;
    stops(&repository, &["merge", "--no-edit", "feature"]).await;
    repository.write("module/base.txt", "keep child work\n");
    let entry = format!("160000,{theirs},module");
    repository.git(&["update-index", "--cacheinfo", &entry]).await;
    Bench::new(&repository).act(Action::Continue, None).await.unwrap();
    assert_eq!(repository.git(&["rev-parse", "HEAD:module"]).await, theirs);
    assert_eq!(repository.git_in(&module, &["rev-parse", "HEAD"]).await, ours);
    assert_eq!(repository.read("module/base.txt"), "keep child work\n");
}

#[tokio::test]
async fn continuing_never_starts_a_configured_editor() {
    let repository = series().await;
    let tree = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    repository.git(&["config", "core.editor", "false"]).await;
    repository.git(&["config", "sequence.editor", "false"]).await;
    let plan = todo(
        &repository,
        &[("edit", "main~2"), ("fixup", "main~1"), ("squash", "main")],
    )
    .await;
    interactive(&repository, &plan, &[]).await;
    repository
        .git(&[
            "commit",
            "--quiet",
            "--amend",
            "-m",
            "User amendment",
            "-m",
            "Preserved at Edit",
        ])
        .await;
    // The squash step opens an editor for the combined message.
    Bench::new(&repository).act(Action::Continue, None).await.unwrap();
    assert_eq!(
        repository.git(&["show", "-s", "--format=%B", "HEAD"]).await,
        "User amendment\n\nPreserved at Edit\n\ngamma"
    );
    assert_eq!(repository.git(&["rev-list", "--count", "start..HEAD"]).await, "1");
    assert_eq!(repository.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
}

/// 2,000 characters, with a two-unit character across the 512-unit bound.
fn long_title() -> (String, String) {
    let kept = format!("Cherry-pick 'é{}", "x".repeat(511 - 14));
    assert_eq!(crate::text::utf16_len(&kept), 511);
    (format!("{kept}{}", "😀ü".repeat(750)), kept)
}

#[tokio::test]
async fn an_overlong_title_is_cut_before_anything_is_saved() {
    let (title, kept) = long_title();
    let repository = base().await;
    let bench = Bench::new(&repository);
    repository.write("base.txt", "edit\n");
    repository.write("new.txt", "new\n");
    bench.around(Policy::Stash, &title, &[]).await.unwrap();
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(repository.read("new.txt"), "new\n");
    let head = head_of(&repository).await;
    save_discard_recovery(bench.runner, bench.context(&head), &title, &[])
        .await
        .unwrap();
    let copies = bench.state().await.copies;
    assert_eq!(copies.len(), 2);
    for copy in &copies {
        assert_eq!((copy.title.as_str(), copy.pending), (kept.as_str(), false));
        assert_eq!(
            Some(repository.git(&["rev-parse", &recovery_ref(&copy.id)]).await),
            copy.commit_id
        );
    }
}

#[tokio::test]
async fn a_document_with_an_overlong_title_still_leads_to_the_saved_work() {
    let (title, kept) = long_title();
    let repository = base().await;
    let bench = Bench::new(&repository);
    // What an earlier version left: the stash is made, the entry has no commit and no bound.
    let mut entry = planted(1, None, true);
    entry["title"] = json!(title);
    let copy = entry["id"].as_str().unwrap().to_owned();
    plant(&repository, &[entry]);
    repository.write("base.txt", "edit\n");
    let message = format!("Git Workbench recovery {copy}: {title}");
    repository.git(&["stash", "push", "--quiet", "-m", &message]).await;
    let commit = repository.git(&["rev-parse", "refs/stash"]).await;

    let state = bench.state().await;
    assert_eq!(state.copies[0].title, kept);
    assert_eq!(state.copies[0].commit_id, Some(commit));
    assert_eq!(
        document(&repository)["copies"][0]["title"],
        json!(title),
        "reading writes nothing"
    );
    bench.act(Action::Apply, Some(&copy)).await.unwrap();
    assert_eq!(repository.read("base.txt"), "edit\n");
    assert_eq!(document(&repository)["copies"][0]["title"], json!(kept));
}

/// The user's own stash, and a local edit on top.
async fn with_older_stash() -> (TempRepo, String) {
    let repository = base().await;
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "the user's older stash\n");
    repository.git(&["stash", "push", "--quiet", "-m", "My own"]).await;
    let older = repository.git(&["stash", "list", "--format=%H %gs"]).await;
    repository.write("base.txt", "edit\n");
    (repository, older)
}

#[tokio::test]
async fn never_takes_the_users_own_stash_for_the_saved_copy() {
    for policy in [Policy::Stash, Policy::Discard] {
        for older_stash in [true, false] {
            let (repository, older) = with_older_stash().await;
            if !older_stash {
                repository.git(&["stash", "clear"]).await;
            }
            // The edit disappears after the preview, so Git finds nothing to save and succeeds.
            let observed = Observed::intervening(&repository, "stash push", &[&["checkout", "--", "base.txt"]]);
            let bench = Bench::with_runner(&repository, &observed);
            let preview = bench.preview().await;
            assert_failure(
                bench.checkout("topic", policy, &preview.snapshot).await,
                ErrorCode::StaleSnapshot,
                "Local changes changed after the preview. Review them again.",
            );
            assert_eq!(branch(&repository).await, "main", "the work must not run");
            assert_eq!(repository.read("base.txt"), "base\n");
            assert_eq!(status(&repository).await, "");
            assert_eq!(
                repository.git(&["stash", "list", "--format=%H %gs"]).await,
                if older_stash { older.as_str() } else { "" }
            );
            assert_eq!(bench.state().await.copies, []);
            assert_eq!(
                repository.git(&["for-each-ref", "refs/git-workbench/recovery"]).await,
                ""
            );
            // Nothing is left behind that would block the next attempt.
            repository.write("base.txt", "again\n");
            assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
            assert_eq!(repository.read("base.txt"), "again\n");
        }
    }
}

#[tokio::test]
async fn identifies_the_saved_copy_among_stashes_made_at_the_same_time() {
    // Another program stashes the very changes first: that stash is new, but not this copy's.
    let (repository, older) = with_older_stash().await;
    let observed = Observed::intervening(&repository, "stash push", &[&["stash", "push", "-m", "Other"]]);
    let bench = Bench::with_runner(&repository, &observed);
    assert_failure(
        bench.stash_and_checkout("topic").await,
        ErrorCode::StaleSnapshot,
        "Local changes changed after the preview. Review them again.",
    );
    assert_eq!(bench.state().await.copies, []);
    assert_eq!(repository.git(&["show", "stash@{0}:base.txt"]).await, "edit");
    assert_eq!(
        repository.git(&["stash", "list", "--format=%gs"]).await,
        "On main: Other\nOn main: My own"
    );
    assert!(older.ends_with("On main: My own"));

    // Another program adds a stash on top of the copy's before it is looked up.
    let (repository, older) = with_older_stash().await;
    let own = older.split(' ').next().unwrap();
    let observed = Observed::intervening(
        &repository,
        "stash list --format=%H%x00%gs",
        &[&["stash", "store", "-m", "Other", own]],
    );
    let bench = Bench::with_runner(&repository, &observed);
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
    assert_eq!(repository.read("base.txt"), "edit\n");
    let copy = bench.state().await.copies.remove(0);
    assert!(!copy.pending);
    let saved = format!("{}:base.txt", copy.commit_id.unwrap());
    assert_eq!(repository.git(&["show", &saved]).await, "edit");
    // Only the copy's own entry was dropped.
    assert_eq!(
        repository.git(&["stash", "list", "--format=%H %gs"]).await,
        format!("{own} Other\n{older}")
    );
}

#[tokio::test]
async fn puts_back_a_stash_that_took_the_place_of_the_dropped_one() {
    let (repository, older) = with_older_stash().await;
    let own = older.split(' ').next().unwrap().to_owned();
    // The list shifts between reading it and dropping: position 0 is now another stash.
    let other = {
        let args = [
            "commit-tree",
            "-p",
            &format!("{own}^1"),
            "-p",
            &format!("{own}^2"),
            "-m",
            "On main: Other",
        ];
        let tree = format!("{own}^{{tree}}");
        let mut all = args.to_vec();
        all.push(&tree);
        repository.git(&all).await
    };
    let observed = Observed::intervening(
        &repository,
        "stash drop",
        &[&["stash", "store", "-m", "On main: Other", &other]],
    );
    let bench = Bench::with_runner(&repository, &observed);
    assert_eq!(bench.stash_and_checkout("topic").await.unwrap(), "done");
    assert_eq!(repository.read("base.txt"), "edit\n");
    let copy = bench.state().await.copies.remove(0);
    let listed = repository.git(&["stash", "list", "--format=%H %gs"]).await;
    let listed: Vec<&str> = listed.lines().collect();
    assert_eq!(listed[0], format!("{other} On main: Other"));
    assert!(listed[1].starts_with(copy.commit_id.as_deref().unwrap()));
    assert_eq!(listed[2..], [older]);
}

#[tokio::test]
async fn the_preview_never_lists_more_paths_than_the_contract_allows() {
    let repository = TempRepo::init().await;
    let name = |index: usize| repository.path.join(format!("{index}.txt"));
    for index in 0..4_001 {
        std::fs::write(name(index), "").unwrap();
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    for index in 4_001..10_001 {
        std::fs::write(name(index), "").unwrap();
    }
    repository.git(&["add", "--all"]).await;
    for index in 0..4_000 {
        std::fs::write(name(index), "x").unwrap();
    }
    let bench = Bench::new(&repository);
    assert_eq!(bench.preview().await.paths.len(), 10_000);
    std::fs::write(name(4_000), "x").unwrap();
    assert_failure(
        bench.try_preview().await,
        ErrorCode::Unavailable,
        "There are too many changes to preview safely. Commit or stash them with Git first.",
    );
}

#[tokio::test]
async fn a_document_that_cannot_be_replaced_leaves_no_temporary_file() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let head = head_of(&repository).await;
    std::fs::create_dir(repository.git_dir().join(RECOVERY_FILE)).unwrap();
    assert!(save(bench.context(&head), &[]).await.is_err());
    let left: Vec<_> = std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert_eq!(left, [] as [&str; 0]);
}

#[tokio::test]
async fn dismisses_a_rebase_backup_whatever_became_of_its_reference() {
    for case in ["present", "missing", "moved"] {
        let repository = series().await;
        let commit = repository.head().await;
        let backup = RepositoryRebaseBackup {
            id: uuid::Uuid::new_v4().to_string(),
            commit_id: commit.clone(),
            branch_name: "main".to_owned(),
            backup_branch: None,
            created_at: now_iso(),
        };
        create_interactive_rebase_artifacts(&repository.git_dir(), &backup, &[])
            .await
            .unwrap();
        let reference = rebase_backup_ref(&backup.id);
        let target = if case == "moved" { "main~1" } else { "main" };
        if case != "missing" {
            repository.git(&["update-ref", &reference, target]).await;
        }
        let bench = Bench::new(&repository);
        let result = bench.act(Action::DismissRebaseBackup, Some(&backup.id)).await;
        let left = repository
            .git(&["for-each-ref", "refs/git-workbench/rebase-backup"])
            .await;
        let backups = bench.state().await.rebase_backups;
        if case == "moved" {
            let error = result.unwrap_err();
            let command = error.git_command().unwrap();
            let shown = display_output(&command.stdout, &command.stderr);
            assert!(shown.contains(&format!("but expected {commit}")), "{shown}");
            assert_ne!(left, "");
            assert_eq!(backups, [backup]);
        } else {
            result.unwrap();
            assert_eq!(left, "", "{case}");
            assert_eq!(backups, [], "{case}");
        }
    }
}

/// Saves an edit of `base.txt` as a discarded copy.
async fn saved_copy(repository: &TempRepo) -> RepositoryRecoveryCopy {
    let bench = Bench::new(repository);
    repository.write("base.txt", "edit\n");
    bench.around(Policy::Discard, "saved", &[]).await.unwrap();
    bench.state().await.copies.pop().unwrap()
}

#[tokio::test]
async fn drops_a_copy_whatever_became_of_its_reference() {
    for case in ["present", "missing", "moved", "lookup fails"] {
        let repository = base().await;
        let copy = saved_copy(&repository).await;
        let reference = recovery_ref(&copy.id);
        let commit = copy.commit_id.clone().unwrap();
        match case {
            "missing" => drop(repository.git(&["update-ref", "-d", &reference]).await),
            "moved" => drop(repository.git(&["update-ref", &reference, "HEAD"]).await),
            _ => {}
        }
        let mut observed = Observed::new(&repository);
        if case == "lookup fails" {
            observed.fail_before = Some("for-each-ref");
        }
        let before = repository.git(&["for-each-ref", "refs/git-workbench"]).await;
        let bench = Bench::with_runner(&repository, &observed);
        let result = bench.act(Action::Drop, Some(&copy.id)).await;
        let after = repository.git(&["for-each-ref", "refs/git-workbench"]).await;
        let copies = bench.state().await.copies;
        match case {
            "present" | "missing" => {
                result.unwrap();
                assert_eq!((after.as_str(), copies.len()), ("", 0), "{case}");
            }
            _ => {
                let error = result.unwrap_err();
                if case == "moved" {
                    let stderr = &error.git_command().unwrap().stderr;
                    assert!(stderr.contains(&format!("but expected {commit}")), "{stderr}");
                }
                assert_eq!(after, before, "{case}");
                assert_eq!(copies, [copy], "{case}");
            }
        }
        // The Git stash is never touched.
        assert_eq!(
            repository.git(&["stash", "list", "--format=%H"]).await,
            commit,
            "{case}"
        );
    }
}

#[tokio::test]
async fn dropping_copies_without_a_reference_makes_room_at_the_limit() {
    let repository = base().await;
    let commit = repository.head().await;
    let entries: Vec<Value> = (0..100).map(|index| planted(index, Some(&commit), false)).collect();
    plant(&repository, &entries);
    let id = |index: usize| entries[index]["id"].as_str().unwrap();
    // The first three have lost their reference.
    for index in 3..100 {
        repository.git(&["update-ref", &recovery_ref(id(index)), &commit]).await;
    }
    let bench = Bench::new(&repository);
    repository.write("base.txt", "edit\n");
    let refused = bench.around(Policy::Discard, "one more", &[]).await;
    assert_failure(
        refused,
        ErrorCode::OperationFailed,
        "Dismiss old recovery entries before saving more changes.",
    );
    for index in 0..3 {
        bench.act(Action::Drop, Some(id(index))).await.unwrap();
    }
    assert_eq!(bench.state().await.copies.len(), 97);
    bench.around(Policy::Discard, "one more", &[]).await.unwrap();
    assert_eq!(status(&repository).await, "");
    let copies = bench.state().await.copies;
    assert_eq!((copies.len(), copies[97].title.as_str()), (98, "one more"));
    assert_eq!(copies[0].id, id(3));
}

#[tokio::test]
async fn no_action_strands_a_copy_without_a_reference() {
    // The commit still exists: the copy can be applied, finished and dropped as usual.
    let repository = base().await;
    let copy = saved_copy(&repository).await;
    let bench = Bench::new(&repository);
    repository.git(&["update-ref", "-d", &recovery_ref(&copy.id)]).await;
    bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
    assert_eq!(repository.read("base.txt"), "edit\n");
    bench.act(Action::Finish, Some(&copy.id)).await.unwrap();
    bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
    assert_eq!(bench.state().await.copies, []);

    // Reference, stash and commit are gone: applying fails and changes no file, and the entry can
    // still be finished and dropped.
    let repository = base().await;
    let copy = saved_copy(&repository).await;
    let bench = Bench::new(&repository);
    repository.git(&["update-ref", "-d", &recovery_ref(&copy.id)]).await;
    repository.git(&["stash", "clear"]).await;
    repository.git(&["prune", "--expire=now"]).await;
    let commit = copy.commit_id.clone().unwrap();
    assert!(repository.try_git(&["cat-file", "-e", &commit]).await.is_err());
    let error = bench.act(Action::Apply, Some(&copy.id)).await.unwrap_err();
    assert!(message(&error).starts_with("Saved changes need attention in Recovery."));
    let state = bench.state().await;
    assert_eq!((state.pending_operation, state.copies[0].pending), (None, true));
    assert_eq!(status(&repository).await, "");
    bench.act(Action::Finish, Some(&copy.id)).await.unwrap();
    bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
    assert_eq!(bench.state().await.copies, []);
}

#[tokio::test]
async fn a_copy_whose_reference_was_never_written_can_be_dropped() {
    let repository = base().await;
    repository.write("base.txt", "edit\n");
    let mut observed = Observed::new(&repository);
    observed.fail_after = Some("stash push");
    let stopped = Bench::with_runner(&repository, &observed);
    assert!(stopped.around(Policy::Stash, "work", &[]).await.is_err());
    let bench = Bench::new(&repository);
    let copy = bench.state().await.copies.remove(0);
    assert!(copy.commit_id.is_some(), "found through the stash list");
    bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
    bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
    assert_eq!(bench.state().await.copies, []);
    assert_eq!(
        repository.git(&["stash", "list", "--format=%H"]).await,
        copy.commit_id.unwrap()
    );
}

#[tokio::test]
async fn the_automatic_stash_drop_does_not_depend_on_the_reference() {
    let repository = base().await;
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "edit\n");
    // Another program deletes the reference while the checkout runs.
    let wipe = "refs/git-workbench/recovery";
    let bench = Bench::new(&repository);
    let preview = bench.preview().await;
    let head = head_of(&repository).await;
    let result = with_local_changes(
        bench.runner,
        bench.context(&head),
        LocalChangesInput {
            policy: Policy::Stash,
            expected: Some(&preview.snapshot),
            title: "checkout",
            cancel: None,
        },
        || async {
            let reference = repository.git(&["for-each-ref", "--format=%(refname)", wipe]).await;
            repository.git(&["update-ref", "-d", &reference]).await;
            repository.git(&["checkout", "--quiet", "topic"]).await;
            Ok("done")
        },
        Some(Box::new(|_, _| "unfinished")),
    )
    .await;
    assert_eq!(result.unwrap(), "done");
    assert_eq!(repository.read("base.txt"), "edit\n");
    let copy = bench.state().await.copies.remove(0);
    assert!(!copy.pending);
    bench.act(Action::Drop, Some(&copy.id)).await.unwrap();
    assert_eq!(bench.state().await.copies, []);
}

// Edits Git was told to ignore

/// `h1.txt` to `h4.txt` beside the files of [`base`], and an older stash of the user.
async fn with_ignorable_files() -> TempRepo {
    let repository = base().await;
    for index in 1..=4 {
        repository.write(&format!("h{index}.txt"), "committed\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "files"]).await;
    repository.git(&["branch", "topic"]).await;
    repository.write("base.txt", "older\n");
    repository.git(&["stash", "push", "--quiet", "-m", "mine"]).await;
    repository
}

async fn hide(repository: &TempRepo, mark: &str, path: &str) {
    repository.git(&["update-index", mark, path]).await;
    repository.write(path, "hidden\n");
}

/// Everything a refusal must leave alone.
async fn whole_state(repository: &TempRepo) -> Vec<String> {
    let mut state = Vec::new();
    for file in [
        "base.txt",
        "unrelated.txt",
        "h1.txt",
        "h2.txt",
        "h3.txt",
        "h4.txt",
        "new.txt",
    ] {
        state.push(std::fs::read_to_string(repository.path.join(file)).unwrap_or_else(|_| "missing".to_owned()));
    }
    for name in [RECOVERY_FILE, "git-workbench-stash-apply.json"] {
        state.push(std::fs::read_to_string(repository.git_dir().join(name)).unwrap_or_else(|_| "missing".to_owned()));
    }
    for args in [
        &["ls-files", "-v", "--stage"][..],
        &["stash", "list", "--format=%H %gs"],
        &["for-each-ref"],
        &["symbolic-ref", "HEAD"],
    ] {
        state.push(repository.git(args).await);
    }
    state
}

fn unsaved(named: &str) -> String {
    format!("Git is set to ignore changes to {named}, so saving the local changes could overwrite them without a Recovery copy. Clear that setting with git update-index --no-assume-unchanged, then commit, stash, or restore them.")
}

#[tokio::test]
async fn refuses_to_save_over_an_edit_marked_assume_unchanged() {
    for policy in [Policy::Stash, Policy::Discard] {
        let repository = with_ignorable_files().await;
        hide(&repository, "--assume-unchanged", "h1.txt").await;
        repository.write("base.txt", "staged\n");
        repository.git(&["add", "base.txt"]).await;
        repository.write("base.txt", "edit\n");
        repository.write("new.txt", "untracked\n");
        let bench = Bench::new(&repository);
        let before = whole_state(&repository).await;
        let result = bench
            .around(policy, "checkout", &[&["checkout", "--quiet", "topic"]])
            .await;
        assert_failure(result, ErrorCode::OperationFailed, &unsaved("'h1.txt'"));
        assert_eq!(whole_state(&repository).await, before);
        assert!(!repository.git_dir().join(RECOVERY_FILE).exists());

        // The advice of the message leads on, and then the edit is part of the copy.
        repository
            .git(&["update-index", "--no-assume-unchanged", "h1.txt"])
            .await;
        bench
            .around(policy, "checkout", &[&["checkout", "--quiet", "topic"]])
            .await
            .unwrap();
        assert_eq!(branch(&repository).await, "topic");
        let copy = bench.state().await.copies.pop().unwrap().commit_id.unwrap();
        assert_eq!(repository.git(&["show", &format!("{copy}:h1.txt")]).await, "hidden");
    }
}

#[tokio::test]
async fn an_edit_git_leaves_alone_does_not_stop_the_saving() {
    for policy in [Policy::Stash, Policy::Discard] {
        let repository = with_ignorable_files().await;
        hide(&repository, "--skip-worktree", "h1.txt").await;
        // With both marks Git leaves the file alone too.
        hide(&repository, "--skip-worktree", "h2.txt").await;
        repository.git(&["update-index", "--assume-unchanged", "h2.txt"]).await;
        // A mark without an edit, and one on a file that is not there, protect nothing.
        repository.git(&["update-index", "--assume-unchanged", "h3.txt"]).await;
        repository.git(&["update-index", "--skip-worktree", "h4.txt"]).await;
        std::fs::remove_file(repository.path.join("h4.txt")).unwrap();
        repository.write("base.txt", "edit\n");
        Bench::new(&repository)
            .around(policy, "checkout", &[&["checkout", "--quiet", "topic"]])
            .await
            .unwrap();
        assert_eq!(branch(&repository).await, "topic");
        assert_eq!(repository.read("h1.txt"), "hidden\n");
        assert_eq!(repository.read("h2.txt"), "hidden\n");
        let marks = repository.git(&["ls-files", "-v", "h1.txt", "h2.txt"]).await;
        assert_eq!(marks, "S h1.txt\ns h2.txt");
        let expected = if policy == Policy::Stash { "edit\n" } else { "base\n" };
        assert_eq!(repository.read("base.txt"), expected);
    }
}

// Edits Git was told to ignore, in the ways out of an operation

#[tokio::test]
async fn leaving_a_rebase_keeps_an_assume_unchanged_edit() {
    for action in [Action::Abort, Action::Skip] {
        let repository = diverged().await;
        stops(&repository, &["rebase", "feature"]).await;
        hide(&repository, "--assume-unchanged", "unrelated.txt").await;
        let bench = Bench::new(&repository);

        let mut observed = Observed::new(&repository);
        observed.fail_before = Some("ls-files -v");
        assert_failure(
            Bench::with_runner(&repository, &observed).act(action, None).await,
            ErrorCode::OperationFailed,
            "The files Git is set to ignore changes to could not be checked for edits, so nothing was done.",
        );
        assert_eq!(bench.state().await.pending_operation, Some(Pending::Rebase));

        bench.act(action, None).await.unwrap();
        assert_eq!(bench.state().await.pending_operation, None);
        assert_eq!(repository.read("unrelated.txt"), "hidden\n", "{action:?}");
        assert!(repository.git(&["ls-files", "-v"]).await.contains("h unrelated.txt"));
        assert_eq!(status(&repository).await, "");
    }
}

/// The rest of a skipped rebase can change the very file. The edit then stays the working content.
#[tokio::test]
async fn skipping_keeps_an_edit_of_a_file_that_a_later_commit_changes() {
    let repository = diverged().await;
    repository.commit_file("unrelated.txt", "later\n", "later").await;
    stops(&repository, &["rebase", "feature"]).await;
    hide(&repository, "--assume-unchanged", "unrelated.txt").await;
    let bench = Bench::new(&repository);
    bench.act(Action::Skip, None).await.unwrap();
    assert_eq!(bench.state().await.pending_operation, None);
    assert_eq!(repository.git(&["show", "HEAD:unrelated.txt"]).await, "later");
    assert_eq!(repository.read("unrelated.txt"), "hidden\n");
}

/// The rest of a skipped rebase can also stop in the very file, which then holds the conflict.
#[tokio::test]
async fn an_edit_that_cannot_be_put_back_is_kept_and_named() {
    let repository = base().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.write("unrelated.txt", "feature\n");
    repository.git(&["add", "unrelated.txt"]).await;
    repository.commit_file("base.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("base.txt", "main\n", "main").await;
    repository.commit_file("unrelated.txt", "later\n", "later").await;
    stops(&repository, &["rebase", "feature"]).await;
    hide(&repository, "--assume-unchanged", "unrelated.txt").await;

    let error = Bench::new(&repository).act(Action::Skip, None).await.unwrap_err();
    let shown = error.git_command().unwrap().stderr.clone();
    let folder = std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains("git-workbench-kept-edits-"))
        .unwrap();
    let left = format!(
        "The edits in 'unrelated.txt', which Git is set to ignore, could not be put back. They are kept in '{}'.",
        folder.display()
    );
    assert!(shown.ends_with(&left), "{shown}");
    assert_eq!(
        std::fs::read_to_string(folder.join("unrelated.txt")).unwrap(),
        "hidden\n"
    );
    assert!(repository.read("unrelated.txt").contains("<<<<<<<"));
}

/// The ways out that need no check of their own.
#[tokio::test]
async fn the_other_ways_out_leave_ignored_edits_alone() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        for (command, action) in [
            ("merge", Action::Abort),
            ("cherry-pick", Action::Abort),
            ("cherry-pick", Action::Skip),
            ("merge", Action::Continue),
            ("cherry-pick", Action::Continue),
            ("rebase", Action::Continue),
        ] {
            let repository = diverged().await;
            stops(&repository, &[command, "feature"]).await;
            hide(&repository, mark, "unrelated.txt").await;
            if action == Action::Continue {
                repository.write("base.txt", "resolved\n");
                repository.git(&["add", "base.txt"]).await;
            }
            let bench = Bench::new(&repository);
            bench.act(action, None).await.unwrap();
            assert_eq!(bench.state().await.pending_operation, None);
            assert_eq!(
                repository.read("unrelated.txt"),
                "hidden\n",
                "{mark} {command} {action:?}"
            );
        }
    }
}

/// `main` changed `notes.txt` and `feature` removed it, so Git leaves the file of `main` in the
/// working tree and stops. `added` on `main` can be reverted with the same result.
async fn removed_elsewhere() -> TempRepo {
    let repository = base().await;
    repository.commit_file("notes.txt", "added\n", "added").await;
    repository.git(&["tag", "added"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.git(&["rm", "--quiet", "notes.txt"]).await;
    repository.commit_file("base.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("notes.txt", "changed\n", "changed").await;
    repository
}

#[tokio::test]
async fn leaving_an_operation_keeps_an_edit_in_a_file_the_other_side_deleted() {
    // Git replaces a file marked skip-worktree already when it stops.
    for mark in [None, Some("--assume-unchanged")] {
        for (command, action) in [
            (&["merge", "feature"][..], Action::Abort),
            (&["merge", "--squash", "feature"], Action::Abort),
            (&["cherry-pick", "feature"], Action::Abort),
            (&["cherry-pick", "feature"], Action::Skip),
            (&["revert", "--no-edit", "added"], Action::Abort),
        ] {
            let repository = removed_elsewhere().await;
            repository.write("notes.txt", "mine\n");
            if let Some(mark) = mark {
                repository.git(&["update-index", mark, "notes.txt"]).await;
            }
            stops(&repository, command).await;
            let bench = Bench::new(&repository);
            assert_eq!(bench.state().await.conflicted_count, 1, "{command:?}");
            bench.act(action, None).await.unwrap();
            assert_eq!(bench.state().await.pending_operation, None);
            assert_eq!(repository.read("notes.txt"), "mine\n", "{mark:?} {command:?}");
            // Git dropped the mark with the conflict, so the edit is no longer hidden either.
            assert_eq!(status(&repository).await.trim(), "M notes.txt");
            assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
        }
    }
}

/// The application was killed while Git reset the working tree.
#[tokio::test]
async fn names_a_folder_with_edits_that_were_never_put_back() {
    let repository = base().await;
    let bench = Bench::new(&repository);
    let before = bench.state().await;
    assert!(before.kept_edits.is_empty());
    let folder = repository.git_dir().join("git-workbench-kept-edits-8f14e45f");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("base.txt"), "mine\n").unwrap();
    let state = bench.state().await;
    assert_eq!(state.kept_edits, [folder.to_string_lossy()]);
    assert_eq!(state.snapshot, before.snapshot, "it is no part of what is reviewed");
}

/// What was done about the conflict is what leaving the operation is for.
#[tokio::test]
async fn aborting_discards_what_was_written_after_the_merge_stopped() {
    let repository = removed_elsewhere().await;
    stops(&repository, &["merge", "feature"]).await;
    repository.write("notes.txt", "half a resolution\n");
    let later = SystemTime::now() + std::time::Duration::from_secs(2);
    let file = std::fs::File::options()
        .append(true)
        .open(repository.path.join("notes.txt"))
        .unwrap();
    file.set_modified(later).unwrap();
    Bench::new(&repository).act(Action::Abort, None).await.unwrap();
    assert_eq!(repository.read("notes.txt"), "changed\n");
    assert_eq!(status(&repository).await, "");
}

#[tokio::test]
async fn an_abort_does_not_start_when_older_edits_cannot_be_checked() {
    let repository = removed_elsewhere().await;
    repository.write("notes.txt", "mine\n");
    stops(&repository, &["merge", "feature"]).await;
    let mut observed = Observed::new(&repository);
    observed.fail_before = Some("ls-files --unmerged");
    assert_failure(
        Bench::with_runner(&repository, &observed)
            .act(Action::Abort, None)
            .await,
        ErrorCode::OperationFailed,
        "The conflicted files could not be checked for older edits, so nothing was done.",
    );
    assert_eq!(
        Bench::new(&repository).state().await.pending_operation,
        Some(Pending::Merge)
    );
    assert_eq!(repository.read("notes.txt"), "mine\n");
}

#[tokio::test]
async fn does_not_apply_a_copy_over_an_ignored_edit() {
    for (mark, clear) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        let repository = with_ignorable_files().await;
        let copy = saved_copy(&repository).await;
        let bench = Bench::new(&repository);
        // An ignored edit of a file the copy does not contain is not in the way.
        hide(&repository, mark, "h1.txt").await;
        bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
        assert_eq!(repository.read("base.txt"), "edit\n");
        assert_eq!(repository.read("h1.txt"), "hidden\n");
        repository.git(&["restore", "base.txt"]).await;

        hide(&repository, mark, "base.txt").await;
        let before = whole_state(&repository).await;
        assert_failure(
            bench.act(Action::Apply, Some(&copy.id)).await,
            ErrorCode::OperationFailed,
            "Git is set to ignore changes to 'base.txt', which the saved changes also contain, so they were not applied. Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them. The saved changes are retained.",
        );
        assert_eq!(whole_state(&repository).await, before);
        assert_eq!(bench.state().await.pending_operation, None);

        repository.git(&["update-index", clear, "base.txt"]).await;
        repository.git(&["restore", "base.txt"]).await;
        bench.act(Action::Apply, Some(&copy.id)).await.unwrap();
        assert_eq!(repository.read("base.txt"), "edit\n");
    }
}

#[tokio::test]
async fn does_not_reapply_over_an_edit_that_became_ignored_during_the_work() {
    let repository = with_ignorable_files().await;
    repository.write("base.txt", "edit\n");
    let bench = Bench::new(&repository);
    let preview = bench.preview().await;
    let head = head_of(&repository).await;
    let result = with_local_changes(
        &*repository.runner,
        bench.context(&head),
        LocalChangesInput {
            policy: Policy::Stash,
            expected: Some(&preview.snapshot),
            title: "work",
            cancel: None,
        },
        || async {
            hide(&repository, "--assume-unchanged", "base.txt").await;
            Ok("done")
        },
        None,
    )
    .await;
    assert!(message(&result.unwrap_err()).contains("The saved changes are retained."));
    assert_eq!(repository.read("base.txt"), "hidden\n");
    let state = bench.state().await;
    assert_eq!(state.pending_operation, None);
    assert!(state.copies[0].pending);
    let copy = state.copies[0].commit_id.clone().unwrap();
    assert_eq!(repository.git(&["show", &format!("{copy}:base.txt")]).await, "edit");
}

/// Git was stopped while it wrote the files of a commit: one is there, but not in the index.
#[tokio::test]
async fn aborting_a_rebase_names_the_new_files_it_does_not_remove() {
    let repository = with_topic().await;
    repository.write("written.txt", "from main\n");
    repository.git(&["add", "written.txt"]).await;
    repository.commit_file("base.txt", "main\n", "main").await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    let original = repository.head().await;
    assert!(repository.try_git(&["rebase", "main"]).await.is_err());
    repository
        .git(&["rm", "--quiet", "--cached", "--force", "written.txt"])
        .await;
    repository.write("mine.txt", "made during the stop\n");
    let bench = Bench::new(&repository);
    let note = bench.act(Action::Abort, None).await.unwrap();
    assert_eq!(
        note.as_deref(),
        Some(
            "Git may have written 'written.txt' before the rebase stopped, and the abort does not remove new files. \
             Delete them if you do not need them."
        )
    );
    assert_eq!(repository.head().await, original);
    assert_eq!(repository.read("written.txt"), "from main\n");
    assert_eq!(repository.read("mine.txt"), "made during the stop\n");
}
