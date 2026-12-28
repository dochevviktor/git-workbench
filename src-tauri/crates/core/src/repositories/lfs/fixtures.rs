//! Shared by the tests of the LFS modules.

use std::sync::{Arc, Mutex};

use super::*;
use crate::dto::OperationKind;
use crate::error::GitCommandError;
use crate::git::{GitRunner, GitRunnerOptions};
use crate::operations::{OperationDescriptor, OperationOutcome, OperationRegistry};
use crate::testing::{isolated_environment, TempRepo};

/// Names a directory that holds a `git-lfs` program which is not on the search path.
const LFS_DIRECTORY_VARIABLE: &str = "GW_TEST_GIT_LFS_DIR";

type Reaction = Box<dyn Fn(&OperationProgress, &CancellationToken) + Send + Sync>;

/// Records progress and may react to it.
pub(in crate::repositories) struct Handle {
    pub token: CancellationToken,
    progress: Mutex<Vec<OperationProgress>>,
    reaction: Option<Reaction>,
}

impl Handle {
    pub fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            progress: Mutex::new(Vec::new()),
            reaction: None,
        }
    }

    pub fn reacting(reaction: impl Fn(&OperationProgress, &CancellationToken) + Send + Sync + 'static) -> Self {
        Self {
            reaction: Some(Box::new(reaction)),
            ..Self::new()
        }
    }

    pub fn reported(&self) -> Vec<OperationProgress> {
        self.progress.lock().unwrap().clone()
    }

    pub fn percents(&self) -> Vec<u8> {
        self.reported().iter().filter_map(|progress| progress.percent).collect()
    }
}

impl LfsProgressHandle for Handle {
    fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    fn set_progress(&self, progress: Option<OperationProgress>) {
        if let Some(progress) = progress {
            if let Some(reaction) = &self.reaction {
                reaction(&progress, &self.token);
            }
            self.progress.lock().unwrap().push(progress);
        }
    }
}

type Answer = Box<dyn Fn(&[String], &RunOptions) -> Result<CommandResult> + Send + Sync>;

/// Runs Git for real, except that the `lfs` commands are answered by the test, which gets their
/// arguments after `lfs`. Every call is recorded.
pub(in crate::repositories) struct FakeLfs {
    runner: Arc<GitRunner>,
    answer: Answer,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl FakeLfs {
    pub fn new(
        repository: &TempRepo,
        answer: impl Fn(&[String], &RunOptions) -> Result<CommandResult> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runner: Arc::clone(&repository.runner),
            answer: Box::new(answer),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> Vec<(Vec<String>, RunOptions)> {
        self.calls.lock().unwrap().clone()
    }

    /// The arguments after `lfs` of every LFS command so far.
    pub fn lfs_calls(&self) -> Vec<Vec<String>> {
        self.calls()
            .iter()
            .filter_map(|(args, _)| lfs_command(args).map(<[String]>::to_vec))
            .collect()
    }
}

/// The arguments after `lfs`, when this is an LFS command.
pub(in crate::repositories) fn lfs_command(args: &[String]) -> Option<&[String]> {
    let index = crate::git::runner::git_command_index(args);
    (args.get(index)? == "lfs").then(|| &args[index + 1..])
}

#[async_trait]
impl GitRun for FakeLfs {
    fn executable(&self) -> String {
        self.runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        match lfs_command(args) {
            Some(command) => {
                if options.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    return Err(GitError::Cancelled.into());
                }
                (self.answer)(command, &options)
            }
            None => self.runner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner.version().await
    }
}

pub(in crate::repositories) fn succeed(stdout: &str) -> Result<CommandResult> {
    Ok(CommandResult {
        stdout: stdout.as_bytes().to_vec(),
        ..CommandResult::default()
    })
}

pub(in crate::repositories) fn command_error(stderr: &str) -> GitCommandError {
    GitCommandError {
        args: Vec::new(),
        exit_code: Some(2),
        signal: None,
        stdout: Vec::new(),
        stderr: stderr.to_owned(),
    }
}

/// The pointer file for `payload` and the payload's hash.
pub(in crate::repositories) fn pointer_for(payload: &[u8]) -> (String, String) {
    let hash = hex::encode(Sha256::digest(payload));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{hash}\nsize {}\n",
        payload.len()
    );
    (pointer, hash)
}

pub(in crate::repositories) fn object_path(objects: &Path, hash: &str) -> PathBuf {
    objects.join(&hash[..2]).join(&hash[2..4]).join(hash)
}

/// A runner that finds the installed Git LFS, or `None` after saying that the test is skipped.
pub(in crate::repositories) async fn installed_lfs_runner(test: &str) -> Option<GitRunner> {
    let mut environment = isolated_environment();
    if let Some(directory) = std::env::var_os(LFS_DIRECTORY_VARIABLE) {
        let inherited = environment.get("PATH").cloned().unwrap_or_default();
        let path = std::env::join_paths(std::iter::once(directory.into()).chain(std::env::split_paths(&inherited)));
        environment.set("PATH", path.unwrap());
    }
    environment.set("GIT_LFS_SKIP_SMUDGE", "1");
    let runner = GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    });
    let directory = crate::testing::temporary_root();
    if probe_git_lfs(&runner, directory).await.available {
        return Some(runner);
    }
    eprintln!("skipped {test}: Git LFS is not installed (set {LFS_DIRECTORY_VARIABLE} to its directory)");
    None
}

/// Records an LFS operation that ended with `outcome`, as the registry publishes it.
pub(in crate::repositories) async fn sample_operation(outcome: OperationOutcome) {
    let registry = OperationRegistry::new(crate::clock::system_clock());
    let descriptor = OperationDescriptor {
        owner_id: 1,
        repository_id: format!("repo-{}", "4".repeat(64)),
        kind: OperationKind::Lfs,
        source: crate::dto::OperationSource::User,
        title: "Git LFS".to_owned(),
        command: "git lfs".to_owned(),
    };
    let accepted = registry
        .start(descriptor, |_| async move { Ok(outcome) })
        .expect("an idle registry");
    registry.settled().await;
    let operation = registry.get(&accepted.id).expect("a finished operation");
    crate::testing::contract::sample("repositoryOperationSchema", &operation);
}
