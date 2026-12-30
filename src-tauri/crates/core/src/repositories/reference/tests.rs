//! Reference listing and actions against disposable repositories. Every change is checked in the
//! repository itself, not only in the returned value.

mod branches;
mod checkout;
mod listing;
mod remotes;
mod tags;
mod validation;

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::read::read_head;
use super::*;
use crate::git::{AuthPolicy, CommandResult, GitRun, GitVersion, RunOptions};
use crate::testing::contract::sample;
use crate::testing::TempRepo;
use crate::Result;

fn repository_id() -> String {
    format!("repo-{}", "e".repeat(64))
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 fixture path")
}

/// The same action the renderer would send: parsed, validated and recorded against the contract.
fn action(value: Value) -> RepositoryReferenceAction {
    let action: RepositoryReferenceAction = serde_json::from_value(value.clone()).expect("a contract action");
    action.validate().expect("a valid action");
    assert_eq!(sample("repositoryReferenceActionSchema", &action), value);
    action
}

async fn input_at(runner: &dyn GitRun, cwd: &Path) -> ReferenceContextInput {
    ReferenceContextInput {
        repository_id: repository_id(),
        cwd: cwd.to_owned(),
        git_dir: cwd.join(".git"),
        worktree_path: cwd.to_owned(),
        head: read_head(runner, cwd).await.unwrap(),
    }
}

async fn read_with(runner: &dyn GitRun, cwd: &Path, purpose: ReferencePurpose) -> RepositoryReferenceContext {
    let input = input_at(runner, cwd).await;
    let context = read_reference_context(runner, &input, purpose).await.unwrap();
    sample("repositoryReferenceContextSchema", &context);
    context
}

async fn context(repository: &TempRepo) -> RepositoryReferenceContext {
    read_with(&*repository.runner, &repository.path, ReferencePurpose::Display).await
}

async fn request(runner: &dyn GitRun, cwd: &Path, value: Value) -> ReferenceActionInput {
    let input = input_at(runner, cwd).await;
    let snapshot = read_reference_context(runner, &input, ReferencePurpose::Display)
        .await
        .unwrap()
        .snapshot;
    ReferenceActionInput::new(input, action(value), snapshot)
}

async fn apply_input(runner: &dyn GitRun, input: &ReferenceActionInput) -> RepositoryReferenceActionResult {
    let result = apply_reference_action(runner, input).await.unwrap();
    sample("repositoryReferenceActionResultSchema", &result);
    result
}

/// Reads the current state and applies the action to it.
async fn apply(repository: &TempRepo, value: Value) -> RepositoryReferenceActionResult {
    let input = request(&*repository.runner, &repository.path, value).await;
    apply_input(&*repository.runner, &input).await
}

#[track_caller]
fn assert_applied(result: &RepositoryReferenceActionResult) -> &RepositoryHead {
    match result {
        RepositoryReferenceActionResult::Applied { head, .. } => head,
        blocked => panic!("expected an applied action: {blocked:?}"),
    }
}

/// Asserts a refusal and returns its message and the paths it names.
#[track_caller]
fn assert_blocked(
    result: &RepositoryReferenceActionResult,
    expected: RepositoryReferenceFailureReason,
    force: bool,
) -> (&str, &[String]) {
    match result {
        RepositoryReferenceActionResult::Blocked {
            reason,
            can_force,
            message,
            paths,
            ..
        } => {
            assert_eq!((*reason, *can_force), (expected, force), "{message}");
            (message, paths)
        }
        applied => panic!("expected a refusal: {applied:?}"),
    }
}

/// Output of a Git command, or `None` when it fails or prints nothing.
async fn output(repository: &TempRepo, args: &[&str]) -> Option<String> {
    let result = repository.try_git(args).await.ok()?;
    let text = crate::text::strip_final_newline(&result.text()).to_owned();
    (!text.is_empty()).then_some(text)
}

async fn current_branch(repository: &TempRepo) -> Option<String> {
    // `--short` would print `heads/topic` beside a tag of the same name.
    let full_name = output(repository, &["symbolic-ref", "--quiet", "HEAD"]).await?;
    full_name.strip_prefix("refs/heads/").map(str::to_owned)
}

/// Everything an action could disturb: HEAD, the index, the state of the working files, the stash
/// list and every reference.
#[derive(Debug, PartialEq, Eq)]
struct State {
    symbolic_head: Option<String>,
    commit: Option<String>,
    index: Option<String>,
    status: Option<String>,
    unstaged: Option<String>,
    stashes: Option<String>,
    references: Option<String>,
}

async fn state(repository: &TempRepo) -> State {
    State {
        symbolic_head: output(repository, &["symbolic-ref", "--quiet", "HEAD"]).await,
        commit: output(repository, &["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        index: output(repository, &["ls-files", "--stage"]).await,
        status: output(repository, &["status", "--porcelain", "--untracked-files=all"]).await,
        unstaged: output(repository, &["diff", "--binary"]).await,
        stashes: output(repository, &["stash", "list", "--format=%H %gs"]).await,
        references: output(repository, &["for-each-ref"]).await,
    }
}

/// A second commit on a second branch, so merged and unmerged deletions can be distinguished.
async fn add_branch_commit(repository: &TempRepo, branch: &str, content: &str) {
    repository.git(&["checkout", "--quiet", "-b", branch]).await;
    repository
        .commit_file(&format!("{branch}.txt"), content, &format!("{branch} commit"))
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
}

/// `other` changes `file.txt`, so checking it out collides with a local edit of that file.
async fn add_conflicting_branch(repository: &TempRepo) {
    repository.git(&["checkout", "--quiet", "-b", "other"]).await;
    repository.commit_file("file.txt", "branch content\n", "other").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
}

type Interceptor = Box<dyn Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync>;

/// One recorded command: its arguments, deadline, output budget and authentication policy.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    args: Vec<String>,
    timeout_ms: Option<u64>,
    max_output_bytes: Option<usize>,
    authentication: AuthPolicy,
    stdin: Option<String>,
}

/// Records every command and lets a test answer some of them itself.
struct RecordingRunner {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Call>>,
    intercept: Interceptor,
}

impl RecordingRunner {
    fn new(repository: &TempRepo) -> Self {
        Self::intercepting(repository, |_| None)
    }

    fn intercepting(
        repository: &TempRepo,
        intercept: impl Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: repository.runner.clone(),
            calls: Mutex::new(Vec::new()),
            intercept: Box::new(intercept),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }

    /// The recorded commands that change something: everything but the reads around an action.
    fn mutations(&self) -> Vec<Call> {
        const READS: [&str; 10] = [
            "cat-file",
            "diff-tree",
            "ls-files",
            "for-each-ref",
            "remote",
            "worktree",
            "symbolic-ref",
            "rev-parse",
            "check-ref-format",
            "status",
        ];
        self.calls()
            .into_iter()
            .filter(|call| {
                let index = crate::git::runner::git_command_index(&call.args);
                !READS.contains(&call.args[index].as_str())
                    // The configuration of a deleted branch is removed with it.
                    && !call.args.iter().any(|argument| argument == "status" || argument == "--remove-section")
            })
            .collect()
    }
}

#[async_trait]
impl GitRun for RecordingRunner {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(Call {
            args: args.to_vec(),
            timeout_ms: options.timeout_ms,
            max_output_bytes: options.max_output_bytes,
            authentication: options.authentication,
            stdin: options
                .stdin
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        });
        match (self.intercept)(args) {
            Some(result) => result,
            None => self.inner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}
