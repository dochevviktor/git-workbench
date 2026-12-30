//! Fixtures shared by the network, remote and push-preview tests: a working repository beside a
//! local bare remote, and a way to run a plan through a real operation registry.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{
    plan_network_operation, run_network_operation, run_pull, NetworkDeleteRemoteBranchRequest, NetworkFetchRequest,
    NetworkPlan, NetworkPushRequest, PushForce, RepositoryNetworkRequest, RepositoryPushTarget,
};
use crate::dto::{HeadState, OperationSource, OperationStatus, RepositoryHead, RepositoryOperation};
use crate::git::{AuthPolicy, CommandResult, GitRun, GitVersion, RunOptions};
use crate::operations::{OperationDescriptor, OperationRegistry};
use crate::testing::TempRepo;
use crate::Result;

pub const OWNER: u32 = 1;

pub fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

/// `HEAD` on the branch `main`.
pub fn branch_head() -> RepositoryHead {
    RepositoryHead {
        state: HeadState::Branch,
        name: Some("main".to_owned()),
        commit: Some("a".repeat(40)),
    }
}

pub fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 fixture path")
}

pub fn target(full_name: &str, remote_branch: &str) -> RepositoryPushTarget {
    RepositoryPushTarget {
        full_name: full_name.to_owned(),
        remote_branch: remote_branch.to_owned(),
        set_upstream: None,
    }
}

pub fn fetch(remote: Option<&str>, prune: bool, tags: bool) -> RepositoryNetworkRequest {
    RepositoryNetworkRequest::Fetch(NetworkFetchRequest {
        remote: remote.map(str::to_owned),
        prune,
        tags,
    })
}

/// An ordinary push of `targets` to `origin`.
pub fn push(targets: &[(&str, &str)], set_upstream: bool, tags: bool) -> RepositoryNetworkRequest {
    RepositoryNetworkRequest::Push(push_request(targets, set_upstream, tags, PushForce::None, None))
}

pub fn push_request(
    targets: &[(&str, &str)],
    set_upstream: bool,
    tags: bool,
    force: PushForce,
    preview_token: Option<&str>,
) -> NetworkPushRequest {
    NetworkPushRequest {
        remote: "origin".to_owned(),
        targets: targets
            .iter()
            .map(|(full_name, remote_branch)| target(full_name, remote_branch))
            .collect(),
        set_upstream,
        force,
        tags,
        preview_token: preview_token.map(str::to_owned),
    }
}

pub fn delete_remote_branch(remote_branch: &str) -> RepositoryNetworkRequest {
    RepositoryNetworkRequest::DeleteRemoteBranch(NetworkDeleteRemoteBranchRequest {
        remote: "origin".to_owned(),
        remote_branch: remote_branch.to_owned(),
    })
}

fn descriptor(plan: &NetworkPlan) -> OperationDescriptor {
    OperationDescriptor {
        owner_id: OWNER,
        repository_id: repository_id(),
        kind: plan.kind,
        source: OperationSource::User,
        title: plan.title.clone(),
        command: plan.command.clone(),
    }
}

/// Starts `plan` in `registry` the way the repository service does.
pub fn start_operation(
    registry: &OperationRegistry,
    runner: Arc<dyn GitRun>,
    plan: NetworkPlan,
    cwd: PathBuf,
    authentication: AuthPolicy,
) -> RepositoryOperation {
    let accepted = registry
        .start(descriptor(&plan), move |handle| async move {
            run_network_operation(&*runner, &plan, &cwd, &handle, authentication).await
        })
        .expect("the operation is accepted");
    assert_eq!(accepted.status, OperationStatus::Running);
    accepted
}

/// Runs `plan` to its terminal record and checks that record against the contract.
pub async fn run_operation(
    runner: Arc<dyn GitRun>,
    plan: NetworkPlan,
    cwd: &Path,
    authentication: AuthPolicy,
) -> RepositoryOperation {
    let registry = OperationRegistry::default();
    let accepted = start_operation(&registry, runner, plan, cwd.to_owned(), authentication);
    registry.settled().await;
    let finished = registry.get(&accepted.id).expect("a finished operation is kept");
    assert_ne!(finished.status, OperationStatus::Running);
    crate::testing::contract::sample("repositoryOperationSchema", &finished);
    finished
}

/// Runs a planned pull in the worktree `cwd` in the steps the repository service takes.
pub async fn run_pull_in(local: &TempRepo, cwd: &Path, plan: NetworkPlan) -> RepositoryOperation {
    let git_dir = PathBuf::from(local.git_in(cwd, &["rev-parse", "--absolute-git-dir"]).await);
    let registry = OperationRegistry::default();
    let (runner, cwd) = (local.runner.clone(), cwd.to_owned());
    let accepted = registry
        .start(descriptor(&plan), move |handle| async move {
            run_pull(&*runner, &plan, &cwd, &git_dir, &handle, AuthPolicy::Prompt).await
        })
        .expect("the operation is accepted");
    registry.settled().await;
    registry.get(&accepted.id).expect("a finished operation is kept")
}

/// A working repository with one commit on `main` and an empty bare remote `origin` beside it.
pub struct Fixture {
    pub local: TempRepo,
    pub remote: PathBuf,
}

impl Fixture {
    pub async fn new() -> Self {
        let local = TempRepo::with_commit().await;
        let remote = local.sibling("remote.git");
        local
            .git_in(
                local.root.path(),
                &["init", "--quiet", "--bare", "--initial-branch=main", text(&remote)],
            )
            .await;
        local.git(&["remote", "add", "origin", text(&remote)]).await;
        Self { local, remote }
    }

    /// Like [`Fixture::new`], with `main` already pushed and tracking `origin/main`.
    pub async fn published() -> Self {
        let fixture = Self::new().await;
        fixture
            .local
            .git(&["push", "--quiet", "--set-upstream", "origin", "main"])
            .await;
        fixture
    }

    pub fn runner(&self) -> Arc<dyn GitRun> {
        self.local.runner.clone()
    }

    pub fn cwd(&self) -> &Path {
        &self.local.path
    }

    /// Runs Git in the bare remote.
    pub async fn remote_git(&self, args: &[&str]) -> String {
        self.local.git_in(&self.remote, args).await
    }

    /// Plans the request for a `HEAD` on `main` and runs it as the user.
    pub async fn network(&self, request: RepositoryNetworkRequest) -> RepositoryOperation {
        let plan = plan_network_operation(&branch_head(), &request).expect("a plannable request");
        self.run_plan(plan).await
    }

    pub async fn run_plan(&self, plan: NetworkPlan) -> RepositoryOperation {
        run_operation(self.runner(), plan, self.cwd(), AuthPolicy::Prompt).await
    }

    /// A second clone of the remote with its own author, for commits that arrive from elsewhere.
    pub async fn peer(&self, name: &str) -> PathBuf {
        let peer = self.local.sibling(name);
        self.local
            .git_in(
                self.local.root.path(),
                &["clone", "--quiet", text(&self.remote), text(&peer)],
            )
            .await;
        self.local.git_in(&peer, &["config", "user.name", "Other Author"]).await;
        self.local
            .git_in(&peer, &["config", "user.email", "other@example.test"])
            .await;
        peer
    }

    /// Commits `relative` in `directory` and pushes the branch there to its `origin`.
    pub async fn peer_commit(&self, directory: &Path, relative: &str, content: &str, message: &str) {
        std::fs::write(directory.join(relative), content).expect("a writable peer file");
        self.local.git_in(directory, &["add", "--all"]).await;
        self.local
            .git_in(directory, &["commit", "--quiet", "-m", message])
            .await;
        self.local
            .git_in(directory, &["push", "--quiet", "origin", "HEAD"])
            .await;
    }
}

/// Wraps a runner so one kind of command takes long enough to observe while it runs.
pub struct DelayedRunner {
    pub inner: Arc<dyn GitRun>,
    pub matches: fn(&[String]) -> bool,
    pub delay: Duration,
}

#[async_trait]
impl GitRun for DelayedRunner {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if (self.matches)(args) {
            tokio::time::sleep(self.delay).await;
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}
