//! Git-flow against disposable repositories. Every outcome is checked in the repository itself:
//! the branches, the tag, HEAD, the index and files, a merge in progress and the journal.

mod conflicts;
mod context;
mod finish;
mod interruptions;
mod names;
mod start;
mod validation;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::dto::HeadState;
use crate::error::{GitCommandError, GitError};
use crate::git::runner::git_command_index;
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::repositories::gitflow_journal::{read_git_flow_journal, GitFlowJournal, GIT_FLOW_JOURNAL_FILE};
use crate::testing::contract::sample;
use crate::testing::{test_runner, TempRepo};
use crate::Result;

use RepositoryGitFlowFailureReason as Reason;
use RepositoryGitFlowType::{Feature, Hotfix, Release};

/// The branch a topic of this family is finished from in these fixtures.
fn topic_branch(topic: RepositoryGitFlowType) -> &'static str {
    match topic {
        Feature => "feature/one",
        Release => "release/one",
        Hotfix => "hotfix/one",
    }
}

fn configuration(tag_prefix: Option<&str>) -> Value {
    let mut value = json!({
        "productionBranch": "main",
        "developBranch": "develop",
        "featurePrefix": "feature/",
        "releasePrefix": "release/",
        "hotfixPrefix": "hotfix/",
    });
    if let Some(prefix) = tag_prefix {
        value["tagPrefix"] = json!(prefix);
    }
    value
}

fn start(topic: RepositoryGitFlowType, name: &str) -> Value {
    json!({ "kind": "start", "type": topic, "name": name })
}

/// A finish with the dialog's defaults: merge commits, both destinations, topic deleted.
fn finish(topic: RepositoryGitFlowType, name: &str) -> Value {
    json!({
        "kind": "finish",
        "type": topic,
        "name": name,
        "noFastForward": true,
        "mergeIntoDevelop": true,
        "tagMessage": "",
        "keepBranch": false,
    })
}

fn with(mut action: Value, changes: Value) -> Value {
    for (key, value) in changes.as_object().expect("an object") {
        action[key] = value.clone();
    }
    action
}

/// Everything an action could change, as Git reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    head: String,
    branches: BTreeMap<String, String>,
    /// Tag name to object type and peeled commit.
    tags: BTreeMap<String, (String, String)>,
    status: String,
    index: String,
    merge_head: Option<String>,
    journal: Option<GitFlowJournal>,
}

struct Flow {
    repository: TempRepo,
    cwd: PathBuf,
    git_dir: PathBuf,
}

impl Flow {
    /// `main` with one commit and no Git-flow configuration.
    async fn plain() -> Self {
        let repository = TempRepo::init().await;
        repository.commit_file("README.md", "baseline\n", "baseline").await;
        Self {
            cwd: repository.path.clone(),
            git_dir: repository.git_dir(),
            repository,
        }
    }

    /// Initialized through the service, with `develop` created at `main`.
    async fn initialized(tag_prefix: &str) -> Self {
        let flow = Self::plain().await;
        let result = flow
            .apply(json!({ "kind": "initialize", "config": configuration(Some(tag_prefix)) }))
            .await;
        assert_applied(&result);
        flow
    }

    /// A topic named `one` with one commit, started through the service and checked out.
    async fn with_topic(topic: RepositoryGitFlowType) -> Self {
        let flow = Self::initialized("v").await;
        assert_applied(&flow.apply(start(topic, "one")).await);
        flow.commit("topic.txt", "topic\n", "topic edit").await;
        flow
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git_in(&self.cwd, args).await
    }

    async fn rev(&self, name: &str) -> String {
        self.git(&["rev-parse", "--verify", name]).await
    }

    async fn commit(&self, file: &str, contents: &str, message: &str) -> String {
        std::fs::write(self.cwd.join(file), contents).unwrap();
        self.git(&["add", "--", file]).await;
        self.git(&["commit", "--quiet", "-m", message]).await;
        self.rev("HEAD").await
    }

    /// Commits on another branch and returns to the current one.
    async fn commit_on(&self, branch: &str, file: &str, contents: &str) -> String {
        let current = self.git(&["symbolic-ref", "--short", "HEAD"]).await;
        self.git(&["checkout", "--quiet", branch]).await;
        let commit = self.commit(file, contents, &format!("{branch} edit")).await;
        self.git(&["checkout", "--quiet", &current]).await;
        commit
    }

    fn input(&self) -> GitFlowContextInput {
        GitFlowContextInput {
            repository_id: format!("repo-{}", "f".repeat(64)),
            cwd: self.cwd.clone(),
            git_dir: self.git_dir.clone(),
            worktree_path: self.cwd.clone(),
        }
    }

    /// Read with a new runner: only the files on disk carry anything over from earlier calls.
    async fn context(&self) -> RepositoryGitFlowContext {
        let context = read_git_flow_context(&*test_runner(), &self.input()).await.unwrap();
        sample("repositoryGitFlowContextSchema", &context);
        context
    }

    /// The same action the renderer would send: parsed, validated and checked with the contract.
    async fn request(&self, action: Value) -> GitFlowActionInput {
        let action = with(action, json!({ "snapshot": self.context().await.snapshot }));
        let parsed: RepositoryGitFlowAction = serde_json::from_value(action.clone()).unwrap();
        parsed.validate().unwrap();
        assert_eq!(sample("repositoryGitFlowActionSchema", &parsed), action);
        GitFlowActionInput::new(self.input(), parsed)
    }

    async fn apply(&self, action: Value) -> RepositoryGitFlowActionResult {
        self.apply_with(&*test_runner(), action).await
    }

    async fn apply_with(&self, runner: &dyn GitRun, action: Value) -> RepositoryGitFlowActionResult {
        let input = self.request(action).await;
        let result = apply_git_flow_action(runner, &input).await.unwrap();
        sample("repositoryGitFlowActionResultSchema", &result);
        // The state reported to the user is the state of the repository.
        assert_eq!(*result.context(), self.context().await);
        result
    }

    async fn state(&self) -> State {
        let lines = |text: String| -> Vec<Vec<String>> {
            text.lines()
                .map(|line| line.split('\t').map(str::to_owned).collect())
                .collect()
        };
        let branches = self
            .git(&[
                "for-each-ref",
                "--format=%(refname:lstrip=2)%09%(objectname)",
                "refs/heads",
            ])
            .await;
        let tags = self
            .git(&[
                "for-each-ref",
                "--format=%(refname:lstrip=2)%09%(objecttype)%09%(*objectname)",
                "refs/tags",
            ])
            .await;
        State {
            head: self.git(&["symbolic-ref", "HEAD"]).await,
            branches: lines(branches)
                .into_iter()
                .map(|line| (line[0].clone(), line[1].clone()))
                .collect(),
            tags: lines(tags)
                .into_iter()
                .map(|line| {
                    // A lightweight tag has nothing to peel.
                    let peeled = line.get(2).cloned().unwrap_or_default();
                    (line[0].clone(), (line[1].clone(), peeled))
                })
                .collect(),
            status: self.git(&["status", "--porcelain", "--untracked-files=all"]).await,
            index: self.git(&["ls-files", "--stage"]).await,
            merge_head: std::fs::read_to_string(self.git_dir.join("MERGE_HEAD"))
                .ok()
                .map(|text| text.trim().to_owned()),
            journal: read_git_flow_journal(&self.git_dir).await.unwrap(),
        }
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.cwd.join(file)).unwrap()
    }

    async fn parents(&self, commit: &str) -> Vec<String> {
        self.git(&["show", "-s", "--format=%P", commit])
            .await
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    fn hook(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let directory = self.repository.git_dir().join("hooks");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn remove_hook(&self, name: &str) {
        std::fs::remove_file(self.repository.git_dir().join("hooks").join(name)).unwrap();
    }

    fn journal_exists(&self) -> bool {
        self.git_dir.join(GIT_FLOW_JOURNAL_FILE).exists()
    }

    /// Asserts that a finish of `topic` took every step exactly once, given the state before it:
    /// the destinations, the untouched branches, the tag, HEAD, the files and no leftovers.
    async fn assert_finished(&self, before: &State, topic: RepositoryGitFlowType, options: &Options) {
        let after = self.state().await;
        let branch = topic_branch(topic);
        let source = &before.branches[branch];
        let targets: &[&str] = match (topic, options.merge_into_develop) {
            (Feature, _) => &["develop"],
            (_, true) => &["main", "develop"],
            (_, false) => &["main"],
        };
        let mut expected = before.branches.clone();
        for target in targets {
            let tip = &after.branches[*target];
            let old = &before.branches[*target];
            let can_fast_forward = self
                .repository
                .try_git(&["merge-base", "--is-ancestor", old, source])
                .await
                .is_ok();
            if can_fast_forward && !options.no_fast_forward {
                assert_eq!(tip, source, "{target} is fast-forwarded");
            } else {
                assert_eq!(
                    self.parents(tip).await,
                    [old.as_str(), source.as_str()],
                    "{target} has one merge"
                );
            }
            expected.insert((*target).to_owned(), tip.clone());
        }
        if !options.keep_branch {
            expected.remove(branch);
        }
        assert_eq!(after.branches, expected);
        if topic == Feature {
            assert_eq!(after.tags, before.tags);
        } else {
            let tag = ("tag".to_owned(), after.branches["main"].clone());
            assert_eq!(after.tags, BTreeMap::from([("vone".to_owned(), tag)]));
        }
        assert_eq!(after.head, format!("refs/heads/{}", targets.last().unwrap()));
        assert_eq!(after.status, "", "the index and the files are those of HEAD");
        assert_eq!((after.merge_head, after.journal), (None, None));
        assert!(!self.journal_exists());
        assert_eq!(self.read("topic.txt"), "topic\n");
    }
}

/// The options of a finish that change its steps.
#[derive(Debug, Clone, Copy)]
struct Options {
    no_fast_forward: bool,
    keep_branch: bool,
    merge_into_develop: bool,
}

const DEFAULTS: Options = Options {
    no_fast_forward: true,
    keep_branch: false,
    merge_into_develop: true,
};

#[track_caller]
fn assert_applied(result: &RepositoryGitFlowActionResult) {
    assert!(result.is_applied(), "expected an applied action: {result:?}");
}

#[track_caller]
fn assert_blocked(result: &RepositoryGitFlowActionResult, reason: Reason, message: &str) {
    assert_eq!(
        (result.reason(), result.message()),
        (Some(reason), message),
        "{result:?}"
    );
}

/// The branches an action says it created and deleted, and the tag it created.
fn changes(result: &RepositoryGitFlowActionResult) -> [Option<&str>; 3] {
    let (RepositoryGitFlowActionResult::Applied {
        created_branch,
        deleted_branch,
        tag,
        ..
    }
    | RepositoryGitFlowActionResult::Blocked {
        created_branch,
        deleted_branch,
        tag,
        ..
    }) = result;
    [created_branch.as_deref(), deleted_branch.as_deref(), tag.as_deref()]
}

/// What happens to the nth command that changes something.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    CancelBefore,
    CancelAfter,
    /// The command completes, but Git reports a failure.
    FailAfter,
}

/// Records the commands and interrupts one of them.
struct Probe {
    inner: Arc<dyn GitRun>,
    fault: Option<(usize, Fault)>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Probe {
    fn new() -> Self {
        Self {
            inner: test_runner(),
            fault: None,
            calls: Mutex::default(),
        }
    }

    fn failing(position: usize, fault: Fault) -> Self {
        Self {
            fault: Some((position, fault)),
            ..Self::new()
        }
    }

    /// The commands that change something, in order.
    fn writes(&self) -> Vec<Vec<String>> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .map(|(args, _)| args.clone())
            .filter(|args| is_write(args))
            .collect()
    }
}

fn is_write(args: &[String]) -> bool {
    match args[git_command_index(args)].as_str() {
        "checkout" | "merge" | "tag" | "branch" | "update-ref" => true,
        // The configuration of a deleted topic is removed with it.
        "config" => !args
            .iter()
            .any(|argument| argument == "--get" || argument == "--remove-section"),
        _ => false,
    }
}

#[async_trait]
impl GitRun for Probe {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        let fault = self
            .fault
            .filter(|(position, _)| is_write(args) && self.writes().len() == position + 1)
            .map(|(_, fault)| fault);
        if fault == Some(Fault::CancelBefore) {
            return Err(GitError::Cancelled.into());
        }
        let result = self.inner.run(args, options).await?;
        match fault {
            Some(Fault::FailAfter) => Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(1),
                signal: None,
                stdout: result.stdout,
                stderr: "reported failure".into(),
            }))
            .into()),
            Some(_) => Err(GitError::Cancelled.into()),
            None => Ok(result),
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}
