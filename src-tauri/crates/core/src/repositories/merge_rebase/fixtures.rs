//! Shared by the merge/rebase and Lean Branching tests: an operation handle outside a service, the
//! whole Git state of a worktree in one comparable value, and runners that interfere on purpose.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::dto::{OperationKind, OperationSource, RepositoryHead, RepositoryOperation};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome, OperationRegistry};
use crate::repositories::pending_operation::{detect_pending_operation, RepositoryCommitPendingOperation};
use crate::repositories::recovery::{
    read_recovery, recover, RecoveryContext, RepositoryRecoveryAction, RepositoryRecoveryRequest,
    RepositoryRecoveryState,
};
use crate::repositories::reference::ReferenceContextInput;
use crate::testing::contract::sample;
use crate::testing::TempRepo;
use crate::Result;

pub fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

/// An accepted operation whose work happens in the test, so the test sees the service's own
/// `Result` and not only the record the registry makes of it.
pub struct Job {
    registry: OperationRegistry,
    pub handle: OperationHandle,
    finished: oneshot::Sender<OperationOutcome>,
}

impl Job {
    pub async fn new(kind: OperationKind) -> Self {
        let registry = OperationRegistry::default();
        let (give, handle) = oneshot::channel();
        let (finished, outcome) = oneshot::channel();
        registry
            .start(
                OperationDescriptor {
                    owner_id: 1,
                    repository_id: repository_id(),
                    kind,
                    source: OperationSource::User,
                    title: "Test".to_owned(),
                    command: String::new(),
                },
                move |handle| async move {
                    let _ = give.send(handle);
                    Ok(outcome.await.unwrap_or_else(|_| OperationOutcome::failed("", "")))
                },
            )
            .expect("the operation is accepted");
        Self {
            registry,
            handle: handle.await.expect("the work has started"),
            finished,
        }
    }

    /// The command the activity list shows now.
    pub fn command(&self) -> String {
        self.registry
            .get(self.handle.id())
            .expect("a running operation")
            .command
    }

    /// Ends the operation with `outcome` and checks its record against the contract.
    pub async fn finish(self, outcome: OperationOutcome) -> RepositoryOperation {
        let _ = self.finished.send(outcome);
        self.registry.settled().await;
        let record = self
            .registry
            .get(self.handle.id())
            .expect("a finished operation is kept");
        sample("repositoryOperationSchema", &record);
        record
    }
}

/// Everything a merge or rebase could disturb, as Git reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitState {
    /// The checked-out branch, `None` while detached.
    pub branch: Option<String>,
    pub head: String,
    pub branches: String,
    pub index: String,
    pub status: String,
    pub stashes: String,
    pub pending: Option<RepositoryCommitPendingOperation>,
}

/// One worktree: the fixture's own, or a linked one.
pub struct Worktree<'a> {
    pub repository: &'a TempRepo,
    pub cwd: PathBuf,
    pub git_dir: PathBuf,
}

impl<'a> Worktree<'a> {
    pub fn main(repository: &'a TempRepo) -> Self {
        Self {
            repository,
            cwd: repository.path.clone(),
            git_dir: repository.git_dir(),
        }
    }

    pub async fn linked(repository: &'a TempRepo, cwd: PathBuf) -> Self {
        let git_dir = repository.git_in(&cwd, &["rev-parse", "--absolute-git-dir"]).await;
        Self {
            repository,
            cwd,
            git_dir: git_dir.into(),
        }
    }

    pub async fn git(&self, args: &[&str]) -> String {
        self.repository.git_in(&self.cwd, args).await
    }

    async fn optional(&self, args: &[&str]) -> Option<String> {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        let result = self
            .repository
            .runner
            .run(&args, RunOptions::new(&self.cwd))
            .await
            .ok()?;
        Some(result.text().trim().to_owned())
    }

    /// `HEAD` as the facade reads it before each call.
    pub async fn head(&self) -> RepositoryHead {
        RepositoryHead::from_parts(
            self.optional(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await,
            self.optional(&["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        )
    }

    pub async fn context(&self) -> ReferenceContextInput {
        ReferenceContextInput {
            repository_id: repository_id(),
            cwd: self.cwd.clone(),
            git_dir: self.git_dir.clone(),
            worktree_path: self.cwd.clone(),
            head: self.head().await,
        }
    }

    pub async fn state(&self) -> GitState {
        let head = self.head().await;
        GitState {
            branch: head.name,
            head: head.commit.unwrap_or_default(),
            branches: self
                .git(&["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"])
                .await,
            index: self.git(&["ls-files", "--stage"]).await,
            status: self.git(&["status", "--porcelain", "--untracked-files=all"]).await,
            stashes: self.git(&["stash", "list", "--format=%H"]).await,
            pending: detect_pending_operation(&self.git_dir)
                .await
                .expect("a readable Git directory"),
        }
    }

    pub async fn recovery(&self) -> RepositoryRecoveryState {
        let (id, head) = (repository_id(), self.head().await);
        read_recovery(&*self.repository.runner, self.recovery_context(&id, &head))
            .await
            .expect("a readable recovery state")
    }

    fn recovery_context<'b>(&'b self, id: &'b str, head: &'b RepositoryHead) -> RecoveryContext<'b> {
        RecoveryContext {
            id,
            cwd: &self.cwd,
            git_dir: &self.git_dir,
            head,
        }
    }

    /// Reviews Recovery and performs `action` there.
    pub async fn recover(&self, action: RepositoryRecoveryAction) -> Result<()> {
        let request = RepositoryRecoveryRequest {
            id: repository_id(),
            snapshot: self.recovery().await.snapshot,
            action,
            copy_id: None,
        };
        let (id, head) = (repository_id(), self.head().await);
        recover(
            &*self.repository.runner,
            self.recovery_context(&id, &head),
            &request,
            &Default::default(),
        )
        .await
        .map(drop)
    }
}

/// Installs a hook. POSIX only: Git runs it through its `#!` line.
#[cfg(unix)]
pub fn hook(repository: &TempRepo, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = repository.write(&format!(".git/hooks/{name}"), format!("#!/bin/sh\n{script}\n"));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("an executable hook");
}

/// Waits for a file another process creates.
pub async fn appears(path: &Path) {
    for _ in 0..200 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} was not created", path.display());
}

/// One recorded command.
#[derive(Clone)]
pub struct Recorded {
    pub args: Vec<String>,
    pub options: RunOptions,
}

/// What an [`InterferingRunner`] does with a command: `None` passes it on.
type Answer = Box<dyn Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync>;
type Transform = Box<dyn Fn(&[String], Result<CommandResult>) -> Result<CommandResult> + Send + Sync>;

/// Records commands, may answer them itself, and may act on how one ended.
pub struct InterferingRunner {
    inner: Arc<dyn GitRun>,
    pub commands: Mutex<Vec<Recorded>>,
    answer: Answer,
    after: Transform,
    /// Replaces the deadline of commands with this name.
    pub deadline: Option<(&'static str, u64)>,
}

impl InterferingRunner {
    pub fn recording(inner: Arc<dyn GitRun>) -> Self {
        Self {
            inner,
            commands: Mutex::new(Vec::new()),
            answer: Box::new(|_| None),
            after: Box::new(|_, result| result),
            deadline: None,
        }
    }

    pub fn answering(
        inner: Arc<dyn GitRun>,
        answer: impl Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            answer: Box::new(answer),
            ..Self::recording(inner)
        }
    }

    pub fn after(inner: Arc<dyn GitRun>, after: impl Fn(&[String]) + Send + Sync + 'static) -> Self {
        Self {
            after: Box::new(move |args, result| {
                after(args);
                result
            }),
            ..Self::recording(inner)
        }
    }

    /// Lets commands run and changes how they ended.
    pub fn transforming(
        inner: Arc<dyn GitRun>,
        transform: impl Fn(&[String], Result<CommandResult>) -> Result<CommandResult> + Send + Sync + 'static,
    ) -> Self {
        Self {
            after: Box::new(transform),
            ..Self::recording(inner)
        }
    }

    /// The recorded commands that contain `argument`.
    pub fn with_argument(&self, argument: &str) -> Vec<Recorded> {
        self.commands
            .lock()
            .expect("an unpoisoned record")
            .iter()
            .filter(|command| command.args.iter().any(|value| value == argument))
            .cloned()
            .collect()
    }
}

#[async_trait]
impl GitRun for InterferingRunner {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.commands.lock().expect("an unpoisoned record").push(Recorded {
            args: args.to_vec(),
            options: options.clone(),
        });
        if let Some(answer) = (self.answer)(args) {
            return answer;
        }
        let options = match self.deadline {
            Some((name, timeout)) if args[0] == name => options.timeout_ms(timeout),
            _ => options,
        };
        (self.after)(args, self.inner.run(args, options).await)
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}
