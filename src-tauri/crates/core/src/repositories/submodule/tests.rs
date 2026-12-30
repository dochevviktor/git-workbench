use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::error::{GitCommandError, GitError};
use crate::git::{AuthPolicy, CommandResult, GitRun, GitRunner, GitRunnerOptions, GitVersion};
use crate::git_args;
use crate::testing::contract::sample;
use crate::testing::{isolated_environment, temporary_directory};
use RepositorySubmoduleFailureReason as Reason;
use RepositorySubmoduleState as State;

mod actions;
mod hostile;
mod limits;
mod outcomes;
mod overwritten;
mod reading;
mod safety;

fn repository_id() -> String {
    format!("repo-{}", "b".repeat(64))
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 fixture path")
}

/// Git's configuration in the fixtures: that of [`isolated_environment`], and the user's consent
/// to submodules from local paths. All recorded sources are repositories beside the fixture's own.
const CONFIGURATION: &str = "[core]\n\tautocrlf = false\n[commit]\n\tgpgsign = false\n\
    [maintenance]\n\tauto = false\n[protocol \"file\"]\n\tallow = always\n";

/// `parent` holds a submodule `modules/demo` cloned from the repository `source` beside it.
struct Fixture {
    root: TempDir,
    git: Arc<GitRunner>,
    source: PathBuf,
    parent: PathBuf,
    baseline: String,
}

impl Fixture {
    async fn new() -> Self {
        let fixture = Self::bare_parent().await;
        fixture.submodule_add(&fixture.parent, "modules/demo").await;
        fixture
            .git(&fixture.parent, &["commit", "--quiet", "-m", "add module"])
            .await;
        fixture
    }

    /// The same two repositories without a submodule.
    async fn bare_parent() -> Self {
        let root = temporary_directory("git-workbench-submodule-");
        std::fs::write(root.path().join("gitconfig"), CONFIGURATION).unwrap();
        let mut environment = isolated_environment();
        environment.set("GIT_CONFIG_GLOBAL", root.path().join("gitconfig").into_os_string());
        let mut fixture = Self {
            source: root.path().join("module-source"),
            parent: root.path().join("parent"),
            git: Arc::new(GitRunner::new(GitRunnerOptions {
                environment: Some(environment),
                ..GitRunnerOptions::default()
            })),
            baseline: String::new(),
            root,
        };
        fixture.baseline = fixture.init(&fixture.source.clone(), "module.txt", "baseline\n").await;
        fixture.init(&fixture.parent.clone(), "parent.txt", "parent\n").await;
        fixture
    }

    /// Git's own default for submodules from local paths: they are refused.
    fn withdraw_consent(&self) {
        let path = self.root.path().join("gitconfig");
        let configuration = CONFIGURATION.replace("allow = always", "allow = user");
        std::fs::write(path, configuration).unwrap();
    }

    async fn git(&self, cwd: &Path, args: &[&str]) -> String {
        match self.try_git(cwd, args).await {
            Ok(output) => output.text().trim_end().to_owned(),
            Err(error) => panic!(
                "git {args:?}: {}",
                error
                    .git_command()
                    .map_or_else(|| error.to_string(), |command| command.stderr.clone())
            ),
        }
    }

    async fn try_git(&self, cwd: &Path, args: &[&str]) -> crate::Result<CommandResult> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        self.git.run(&args, RunOptions::new(cwd)).await
    }

    async fn init(&self, path: &Path, file: &str, content: &str) -> String {
        std::fs::create_dir_all(path).unwrap();
        self.git(path, &["init", "--quiet", "--initial-branch=main"]).await;
        self.git(path, &["config", "user.name", "Submodule Author"]).await;
        self.git(path, &["config", "user.email", "submodule@example.test"])
            .await;
        self.commit(path, file, content, "baseline").await
    }

    async fn commit(&self, cwd: &Path, file: &str, content: &str, message: &str) -> String {
        std::fs::write(cwd.join(file), content).unwrap();
        self.git(cwd, &["add", "--", file]).await;
        self.git(cwd, &["commit", "--quiet", "-m", message]).await;
        self.git(cwd, &["rev-parse", "HEAD"]).await
    }

    async fn submodule_add(&self, cwd: &Path, path: &str) {
        self.submodule_add_from(cwd, &self.source, path).await;
    }

    async fn submodule_add_from(&self, cwd: &Path, source: &Path, path: &str) {
        let source = text(source);
        self.git(
            cwd,
            &["--literal-pathspecs", "submodule", "add", "--quiet", "--", source, path],
        )
        .await;
    }

    /// Gives `source` a submodule `nested`, and returns the commit that records it.
    async fn nest(&self, path: &str) -> String {
        let deep = self.root.path().join("deep");
        self.init(&deep, "deep.txt", "deep\n").await;
        self.submodule_add_from(&self.source, &deep, path).await;
        self.git(&self.source, &["commit", "--quiet", "-am", "nested child"])
            .await;
        self.git(&self.source, &["rev-parse", "HEAD"]).await
    }

    /// Commits a hand-written `.gitmodules` with one section, and a gitlink at `gitlink`.
    async fn hostile(&self, name: &str, path: &str, url: &str, gitlink: Option<&str>) {
        for (key, value) in [("path", path), ("url", url)] {
            let key = format!("submodule.{name}.{key}");
            self.git(&self.parent, &["config", "--file", ".gitmodules", &key, value])
                .await;
        }
        if let Some(gitlink) = gitlink {
            self.point(gitlink, &self.baseline).await;
        }
        self.git(&self.parent, &["add", ".gitmodules"]).await;
        self.git(&self.parent, &["commit", "--quiet", "-m", "layout"]).await;
    }

    /// Records `commit` for the submodule at `path` in the parent's index.
    async fn point(&self, path: &str, commit: &str) {
        // Through standard input: a path can be longer than a command line of Windows.
        let options = RunOptions::new(&self.parent).stdin(format!("160000 {commit}\t{path}\n"));
        let args = git_args!["update-index", "--index-info"];
        self.git.run(&args, options).await.unwrap();
    }

    fn child(&self) -> PathBuf {
        self.parent.join("modules/demo")
    }

    async fn index(&self) -> String {
        self.git(&self.parent, &["ls-files", "--stage"]).await
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.root.path().join(relative)).unwrap()
    }

    fn input(&self) -> ReadSubmoduleContextInput {
        ReadSubmoduleContextInput::new(repository_id(), &self.parent)
    }

    async fn context(&self) -> RepositorySubmoduleContext {
        let context = read_submodule_context(&*self.git, &self.input()).await.unwrap();
        sample("repositorySubmoduleContextSchema", &context);
        context
    }

    async fn submodule(&self, path: &str) -> RepositorySubmodule {
        find(&self.context().await, path)
    }

    async fn apply(&self, action: RepositorySubmoduleAction) -> RepositorySubmoduleActionResult {
        self.apply_with(&*self.git, action).await.unwrap()
    }

    async fn apply_with(
        &self,
        runner: &dyn GitRun,
        action: RepositorySubmoduleAction,
    ) -> crate::Result<RepositorySubmoduleActionResult> {
        // Some tests hand the service what the request schema already refuses.
        let conforms = action.validate().is_ok();
        if conforms {
            sample("repositorySubmoduleActionSchema", &action);
        }
        let snapshot = self.context().await.snapshot;
        let input = ApplySubmoduleActionInput::new(self.input(), action, snapshot);
        let result = apply_submodule_action(runner, &input).await?;
        if conforms {
            sample("repositorySubmoduleActionResultSchema", &result);
        }
        Ok(result)
    }

    /// Asserts that `action` is refused before any command that changes something, and that every
    /// file of the fixture, all Git directories included, is unchanged.
    async fn refused(&self, action: RepositorySubmoduleAction, reason: Reason) -> String {
        let before = tree(self.root.path());
        let runner = Recorder::new(self);
        let result = self.apply_with(&runner, action).await.unwrap();
        assert_eq!(result.reason(), Some(reason), "{}", result.message());
        assert_eq!(runner.mutations(), Vec::<Vec<String>>::new());
        let after = tree(self.root.path());
        let differs = |(path, content): &(&PathBuf, &Vec<u8>)| before.get(*path) != Some(*content);
        let changed: Vec<_> = after.iter().filter(differs).map(|(path, _)| path).collect();
        assert!(after == before, "a refused action changed files: {changed:?}");
        result.message().to_owned()
    }
}

fn find(context: &RepositorySubmoduleContext, path: &str) -> RepositorySubmodule {
    context
        .submodules
        .iter()
        .find(|item| item.path == path)
        .unwrap_or_else(|| panic!("no submodule at {path}"))
        .clone()
}

fn add(source: &str, path: &str, recursive: bool) -> RepositorySubmoduleAction {
    RepositorySubmoduleAction::Add {
        path: path.to_owned(),
        url: source.to_owned(),
        branch: None,
        recursive,
    }
}

fn init(submodule: &RepositorySubmodule, recursive: bool) -> RepositorySubmoduleAction {
    RepositorySubmoduleAction::Init {
        submodule_id: submodule.id.clone(),
        recursive,
    }
}

fn update(submodule: &RepositorySubmodule, recursive: bool) -> RepositorySubmoduleAction {
    RepositorySubmoduleAction::Update {
        submodule_id: submodule.id.clone(),
        recursive,
    }
}

fn sync(submodule: &RepositorySubmodule, recursive: bool) -> RepositorySubmoduleAction {
    RepositorySubmoduleAction::Sync {
        submodule_id: submodule.id.clone(),
        recursive,
    }
}

fn remove(submodule: &RepositorySubmodule, force: bool) -> RepositorySubmoduleAction {
    RepositorySubmoduleAction::Remove {
        submodule_id: submodule.id.clone(),
        force,
    }
}

/// Every entry below `root` with its content; a link with its target, never followed.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut entries = BTreeMap::new();
    let mut queue = vec![root.to_owned()];
    while let Some(directory) = queue.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let details = std::fs::symlink_metadata(&path).unwrap();
            let content = if details.is_symlink() {
                std::fs::read_link(&path)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes()
            } else if details.is_dir() {
                queue.push(path.clone());
                Vec::new()
            } else {
                std::fs::read(&path).unwrap()
            };
            entries.insert(path, content);
        }
    }
    entries
}

struct Call {
    args: Vec<String>,
    cwd: PathBuf,
    authentication: AuthPolicy,
    timeout_ms: Option<u64>,
    max_output_bytes: Option<usize>,
}

type Interception = Box<dyn Fn(&[String]) -> Option<GitError> + Send + Sync>;

/// Runs Git and keeps what it was asked to run. `intercept` can fail a command instead.
struct Recorder {
    git: Arc<GitRunner>,
    calls: Mutex<Vec<Call>>,
    intercept: Interception,
}

impl Recorder {
    fn new(fixture: &Fixture) -> Self {
        Self::intercepting(fixture, |_| None)
    }

    fn intercepting(
        fixture: &Fixture,
        intercept: impl Fn(&[String]) -> Option<GitError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            git: Arc::clone(&fixture.git),
            calls: Mutex::new(Vec::new()),
            intercept: Box::new(intercept),
        }
    }

    /// The commands that change something.
    fn mutations(&self) -> Vec<Vec<String>> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| changes_something(&call.args))
            .map(|call| call.args.clone())
            .collect()
    }
}

/// Git ran `args` and failed with status 1.
fn git_failure(args: &[String], stderr: &str) -> GitError {
    GitError::Command(Box::new(GitCommandError {
        args: args.to_vec(),
        exit_code: Some(1),
        signal: None,
        stdout: Vec::new(),
        stderr: stderr.to_owned(),
    }))
}

fn changes_something(args: &[String]) -> bool {
    args.iter().any(|argument| argument == "submodule" || argument == "rm")
}

#[async_trait]
impl GitRun for Recorder {
    fn executable(&self) -> String {
        self.git.executable()
    }

    async fn version(&self) -> crate::Result<GitVersion> {
        self.git.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> crate::Result<CommandResult> {
        self.calls.lock().unwrap().push(Call {
            args: args.to_vec(),
            cwd: options.cwd.clone(),
            authentication: options.authentication,
            timeout_ms: options.timeout_ms,
            max_output_bytes: options.max_output_bytes,
        });
        if let Some(error) = (self.intercept)(args) {
            return Err(error.into());
        }
        self.git.run(args, options).await
    }
}

#[cfg(unix)]
fn hook(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
