//! Where the backend's Git comes from.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::OnceCell;

use crate::error::Result;
use crate::git::instance_store::GitInstanceStore;
use crate::git::{CommandResult, GitRun, GitRunner, GitRunnerOptions, GitVersion, RunOptions};

/// The Git every repository of a backend runs.
pub enum GitSource {
    /// A runner the caller built: a test's isolated runner, or one that stands in for Git.
    Runner(Arc<dyn GitRun>),
    /// The installed Git with these options, exactly as given.
    Options(GitRunnerOptions),
    /// The installed Git with these options and the executable the user selected in Preferences,
    /// when there is one. The selection is read once, at the first Git command; a later change
    /// applies from the next start of the application.
    Selected(GitRunnerOptions),
}

impl GitSource {
    pub(super) fn into_runner(self, instance_path: PathBuf) -> Arc<dyn GitRun> {
        match self {
            GitSource::Runner(runner) => runner,
            GitSource::Options(options) => Arc::new(GitRunner::new(options)),
            GitSource::Selected(options) => Arc::new(SelectedGitRunner {
                options,
                instance_path,
                runner: OnceCell::new(),
            }),
        }
    }
}

/// Builds its runner at first use, from the stored Git instance.
struct SelectedGitRunner {
    options: GitRunnerOptions,
    instance_path: PathBuf,
    runner: OnceCell<GitRunner>,
}

impl SelectedGitRunner {
    async fn runner(&self) -> &GitRunner {
        self.runner
            .get_or_init(|| async {
                let mut options = self.options.clone();
                // A damaged setting must not keep the application from starting: Preferences
                // shows the read error, and the default Git is used meanwhile.
                let selected = GitInstanceStore::new(&self.instance_path)
                    .read()
                    .await
                    .ok()
                    .and_then(|instance| instance.executable)
                    .filter(|executable| !executable.is_empty());
                if let Some(executable) = selected {
                    options.executable = Some(executable);
                }
                GitRunner::new(options)
            })
            .await
    }
}

#[async_trait]
impl GitRun for SelectedGitRunner {
    fn executable(&self) -> String {
        match self.runner.get() {
            Some(runner) => runner.executable(),
            None => self.options.executable.clone().unwrap_or_else(|| "git".to_owned()),
        }
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.runner().await.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner().await.version().await
    }
}
