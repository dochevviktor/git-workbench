//! Fixtures for tests: an isolated Git configuration and disposable repositories.
//!
//! Mutating Git tests run only inside temporary directories created here, never in the repository
//! the tests are started from.

pub mod contract;
pub mod http;
pub mod shell;

pub use http::FakeHttp;
pub use shell::FakeShell;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use tempfile::TempDir;

use crate::error::Result;
use crate::git::{CommandResult, Environment, GitRun, GitRunner, GitRunnerOptions, RunOptions};

struct Isolation {
    _directory: TempDir,
    configuration: PathBuf,
    temporary: PathBuf,
}

fn isolation() -> &'static Isolation {
    static ISOLATION: OnceLock<Isolation> = OnceLock::new();
    ISOLATION.get_or_init(|| {
        let directory = tempfile::Builder::new()
            .prefix("workbench-test-config-")
            .tempdir()
            .expect("a temporary directory");
        let configuration = directory.path().join("gitconfig");
        std::fs::write(
            &configuration,
            "[core]\n\tautocrlf = false\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n",
        )
        .expect("a writable test configuration");
        // Git expands Windows 8.3 names and macOS /var aliases. Use that identity in fixtures too.
        let temporary =
            crate::process::canonicalize_blocking(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        Isolation {
            _directory: directory,
            configuration,
            temporary,
        }
    })
}

/// The process environment without the developer's Git configuration: fixture repositories must
/// not inherit line-ending, signing or credential-helper settings.
pub fn isolated_environment() -> Environment {
    let isolation = isolation();
    let mut environment = Environment::from_process();
    environment.set("GIT_CONFIG_GLOBAL", isolation.configuration.clone().into_os_string());
    environment.set("GIT_CONFIG_NOSYSTEM", "1");
    for name in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ] {
        environment.remove(name);
    }
    if cfg!(windows) {
        environment.set("TEMP", isolation.temporary.clone().into_os_string());
        environment.set("TMP", isolation.temporary.clone().into_os_string());
    } else {
        environment.set("TMPDIR", isolation.temporary.clone().into_os_string());
    }
    environment
}

/// The canonical temporary directory fixtures are created in.
pub fn temporary_root() -> &'static Path {
    &isolation().temporary
}

/// A runner over the installed Git with the isolated configuration.
pub fn test_runner() -> Arc<GitRunner> {
    Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(isolated_environment()),
        ..GitRunnerOptions::default()
    }))
}

/// A new temporary directory under the canonical temporary root.
pub fn temporary_directory(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(temporary_root())
        .expect("a temporary directory")
}

/// A disposable repository with one configured author.
pub struct TempRepo {
    /// Owns the directory tree; dropping the fixture removes it.
    pub root: TempDir,
    /// The canonical working tree (or the bare repository directory).
    pub path: PathBuf,
    pub runner: Arc<GitRunner>,
}

impl TempRepo {
    /// An empty repository on an unborn `main` branch.
    pub async fn init() -> Self {
        Self::create("repository", &["init", "--quiet", "--initial-branch=main"]).await
    }

    /// An empty bare repository whose default branch is `main`.
    pub async fn init_bare() -> Self {
        Self::create("remote.git", &["init", "--quiet", "--bare", "--initial-branch=main"]).await
    }

    /// A repository with one commit that adds `file.txt` containing `one\n`.
    pub async fn with_commit() -> Self {
        let repository = Self::init().await;
        repository.commit_file("file.txt", "one\n", "first").await;
        repository
    }

    async fn create(name: &str, init: &[&str]) -> Self {
        let root = temporary_directory("git-workbench-test-");
        let path = root.path().join(name);
        std::fs::create_dir(&path).expect("a repository directory");
        let repository = Self {
            root,
            path,
            runner: test_runner(),
        };
        repository.git(init).await;
        repository.git(&["config", "user.name", "Test Author"]).await;
        repository.git(&["config", "user.email", "author@example.test"]).await;
        repository
    }

    /// Runs Git in the repository and returns standard output without trailing whitespace.
    /// Panics with Git's diagnostics when the command fails: a fixture step must not fail silently.
    pub async fn git(&self, args: &[&str]) -> String {
        match self.try_git(args).await {
            Ok(result) => result.text().trim_end().to_owned(),
            Err(error) => {
                let detail = error
                    .git_command()
                    .map(|command| command.stderr.clone())
                    .unwrap_or_else(|| error.to_string());
                panic!("git {args:?} failed in {}: {detail}", self.path.display())
            }
        }
    }

    pub async fn try_git(&self, args: &[&str]) -> Result<CommandResult> {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        self.runner.run(&args, RunOptions::new(&self.path)).await
    }

    /// Like [`TempRepo::git`], in another directory (a clone, a linked worktree).
    pub async fn git_in(&self, directory: &Path, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        match self.runner.run(&args, RunOptions::new(directory)).await {
            Ok(result) => result.text().trim_end().to_owned(),
            Err(error) => {
                let detail = error
                    .git_command()
                    .map(|command| command.stderr.clone())
                    .unwrap_or_else(|| error.to_string());
                panic!("git {args:?} failed in {}: {detail}", directory.display())
            }
        }
    }

    /// Writes a file relative to the repository, creating parent directories.
    pub fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("a parent directory");
        }
        std::fs::write(&path, content).expect("a writable fixture file");
        path
    }

    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path.join(relative)).expect("a readable fixture file")
    }

    /// Writes, stages and commits one file. Returns the new commit ID.
    pub async fn commit_file(&self, relative: &str, content: impl AsRef<[u8]>, message: &str) -> String {
        self.write(relative, content);
        self.git(&["add", "--", relative]).await;
        self.git(&["commit", "--quiet", "-m", message]).await;
        self.head().await
    }

    /// The commit ID of `HEAD`.
    pub async fn head(&self) -> String {
        self.git(&["rev-parse", "--verify", "HEAD"]).await
    }

    /// The canonical `.git` directory of a non-bare fixture.
    pub fn git_dir(&self) -> PathBuf {
        self.path.join(".git")
    }

    /// A sibling directory inside the fixture's temporary root.
    pub fn sibling(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixtures_commit_without_the_developers_configuration() {
        let repository = TempRepo::with_commit().await;
        assert_eq!(
            repository.git(&["log", "--format=%an <%ae> %s"]).await,
            "Test Author <author@example.test> first"
        );
        assert_eq!(repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
        assert_eq!(repository.read("file.txt"), "one\n");
        assert_eq!(repository.git(&["config", "--get", "commit.gpgsign"]).await, "false");
        assert!(repository.path.starts_with(temporary_root()));
    }
}
