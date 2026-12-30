//! The trust gate in front of Git.
//!
//! A repository can name programs for Git to run: hooks, filters, a file-system monitor, external
//! diff and credential helpers. Until the user trusts a repository, only commands that read
//! objects, topology and configuration are allowed, and they run with every such program
//! disabled. The privilege decision stays in the backend; no trust flag or command line is
//! accepted from the renderer.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use super::auth::AuthPolicy;
use super::runner::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use super::trust_store::RepositoryTrustStore;
use crate::error::{Error, ErrorCode, Result};
use crate::git_args;
use crate::process::canonicalize;
use crate::text::strip_final_newline;

tokio::task_local! {
    /// The runners whose gate is open for the work the current task is doing, in ascending order.
    static AUTHORIZED: Arc<[u64]>;
}

/// The runners whose gate is open for the current task. The value depends only on which gates
/// are open, not on how the scopes that opened them are nested, so two requests run under the
/// same restrictions exactly when their values are equal. A result obtained under one value must
/// not be handed to a request made under another.
pub(super) fn authorized_runners() -> Arc<[u64]> {
    AUTHORIZED.try_with(Arc::clone).unwrap_or_else(|_| Arc::from([]))
}

/// Carries the authorization of the calling task into `future`.
///
/// An authorized scope belongs to the task that entered it and does not follow work into
/// `tokio::spawn`. Work that is started inside a scope and must keep its authorization on another
/// task is wrapped with this function at the point where it is created.
pub fn inherit_scope<F: Future>(future: F) -> impl Future<Output = F::Output> {
    AUTHORIZED.scope(authorized_runners(), future)
}

/// Only object, topology and configuration reads are allowed before trust. Filtered working-tree
/// bytes are never inspected. Returns the command with repository programs disabled.
fn restricted_arguments(args: &[String]) -> Result<Vec<String>> {
    let index = git_command_index(args);
    let command = args.get(index).map(String::as_str).unwrap_or_default();
    let tail = args.get(index + 1..).unwrap_or_default();
    let first = tail.first().map(String::as_str);
    let any = |options: &[&str]| tail.iter().any(|argument| options.contains(&argument.as_str()));
    let allowed = [
        "rev-parse",
        "for-each-ref",
        "show-ref",
        "ls-tree",
        "ls-files",
        "rev-list",
        "merge-base",
        "check-ref-format",
        "check-attr",
    ]
    .contains(&command)
        || (command == "symbolic-ref"
            && tail.split_last().is_some_and(|(last, flags)| {
                last == "HEAD" && flags.iter().all(|flag| flag == "--quiet" || flag == "--short")
            }))
        || (command == "remote" && (tail.is_empty() || first == Some("get-url")))
        || (command == "worktree" && first == Some("list"))
        || (command == "stash" && first == Some("list"))
        || (command == "config" && any(&["--get", "--get-all", "--get-regexp", "--list"]))
        || (command == "cat-file" && !any(&["--filters", "--textconv"]))
        || ["log", "diff-tree", "blame"].contains(&command);
    if !allowed {
        return Err(Error::expected(
            ErrorCode::RepositoryUntrusted,
            "Trust this repository to inspect working changes, run Git operations or launch configured programs.",
        ));
    }
    let mut restricted = git_args![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "log.showSignature=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
    ];
    restricted.extend_from_slice(&args[..(index + 1).min(args.len())]);
    match command {
        "log" | "diff-tree" => restricted.extend(git_args!["--no-ext-diff", "--no-textconv"]),
        "blame" => restricted.push("--no-textconv".to_owned()),
        _ => {}
    }
    restricted.extend_from_slice(tail);
    Ok(restricted)
}

/// Resolves `value` against `base` without consulting the file system: `.` and `..` are applied
/// to the text of the path, and an absolute `value` replaces `base`.
fn resolve(base: &Path, value: &str) -> PathBuf {
    let joined = base.join(value);
    let absolute = if joined.is_absolute() {
        joined
    } else {
        std::env::current_dir()
            .map(|current| current.join(&joined))
            .unwrap_or(joined)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(resolved.components().next_back(), Some(Component::Normal(_))) {
                    resolved.pop();
                }
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

/// Runs Git for repositories, unrestricted only for trusted ones and inside an authorized scope.
pub struct RepositoryGitRunner {
    runner: Arc<dyn GitRun>,
    trust: Arc<RepositoryTrustStore>,
    /// Working directory → common Git directory, for the directories of open repositories.
    directories: Mutex<HashMap<PathBuf, PathBuf>>,
    /// Tells this runner's scopes apart from those of any other runner.
    id: u64,
}

impl RepositoryGitRunner {
    pub fn new(runner: Arc<dyn GitRun>, trust: Arc<RepositoryTrustStore>) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            runner,
            trust,
            directories: Mutex::new(HashMap::new()),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// The store that decides which repositories are trusted.
    pub fn trust(&self) -> &Arc<RepositoryTrustStore> {
        &self.trust
    }

    /// Records that Git commands run in any of `paths` belong to the repository whose common
    /// directory is `common_dir`, so its trust is known without asking Git first.
    pub fn register<P: Into<PathBuf>>(&self, common_dir: impl Into<PathBuf>, paths: impl IntoIterator<Item = P>) {
        let common_dir = common_dir.into();
        let mut directories = self.directories.lock().unwrap_or_else(PoisonError::into_inner);
        for path in paths {
            directories.insert(path.into(), common_dir.clone());
        }
    }

    fn in_scope(&self) -> bool {
        AUTHORIZED
            .try_with(|runners| runners.contains(&self.id))
            .unwrap_or(false)
    }

    async fn scoped<T, F, Fut>(&self, work: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let mut runners = authorized_runners().to_vec();
        if let Err(position) = runners.binary_search(&self.id) {
            runners.insert(position, self.id);
        }
        AUTHORIZED.scope(Arc::from(runners), async move { work().await }).await
    }

    /// Runs `work` with the gate open, after checking that the repository whose common directory
    /// is `common_dir` is trusted. Every Git command `work` runs through this runner on the
    /// current task is unrestricted, whatever its working directory.
    pub async fn authorized<T, F, Fut>(&self, common_dir: impl AsRef<Path>, work: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if !self.trust.is_trusted(common_dir).await {
            return Err(Error::expected(
                ErrorCode::RepositoryUntrusted,
                "Trust this repository before running operations or configured programs.",
            ));
        }
        self.scoped(work).await
    }

    /// Runs `work` with the gate open and no trust check. New destinations and global settings
    /// are explicit application actions, not repository-supplied execution.
    pub async fn application_action<T, F, Fut>(&self, work: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        self.scoped(work).await
    }

    /// The common directory of the repository that contains `cwd`, as Git reports it.
    async fn discover(&self, options: &RunOptions) -> Option<PathBuf> {
        let topology = self
            .runner
            .run(
                &git_args!["rev-parse", "--git-common-dir"],
                RunOptions::new(&options.cwd)
                    .cancel(options.cancel.clone())
                    .timeout_ms(5000)
                    .max_output_bytes(32768),
            )
            .await
            .ok()?;
        let text = topology.text();
        // Git answers relative to where a symbolic link to the directory leads, not to the link.
        let cwd = canonicalize(&options.cwd).await.ok()?;
        canonicalize(resolve(&cwd, strip_final_newline(&text))).await.ok()
    }
}

#[async_trait]
impl GitRun for RepositoryGitRunner {
    fn executable(&self) -> String {
        self.runner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner.version().await
    }

    async fn run(&self, args: &[String], mut options: RunOptions) -> Result<CommandResult> {
        let scoped = self.in_scope();
        let mut common = self
            .directories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&options.cwd)
            .cloned();
        if common.is_none() && !scoped {
            // Non-repository and global reads still use the restricted command policy.
            common = self.discover(&options).await;
        }
        let trusted = match &common {
            _ if scoped => true,
            Some(common) => self.trust.is_trusted(common).await,
            None => false,
        };
        if trusted {
            return self.runner.run(args, options).await;
        }
        let restricted = restricted_arguments(args)?;
        options.authentication = AuthPolicy::Silent;
        for (name, value) in [
            ("GIT_NO_LAZY_FETCH", "1"),
            ("GIT_ALLOW_PROTOCOL", ""),
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_NO_REPLACE_OBJECTS", "1"),
        ] {
            options.env.push((name.to_owned(), value.into()));
        }
        self.runner.run(&restricted, options).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{temporary_directory, test_runner, TempRepo};

    fn code(error: &Error) -> ErrorCode {
        error.as_expected().expect("an expected failure").code
    }

    /// Records what reaches the wrapped runner and answers like an empty successful command.
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
        /// Standard output of `rev-parse --git-common-dir`, or `None` to fail it.
        common_dir: Option<String>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<(Vec<String>, RunOptions)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl GitRun for Recorder {
        fn executable(&self) -> String {
            "/fixture/git".to_owned()
        }

        async fn version(&self) -> Result<GitVersion> {
            Ok(GitVersion {
                executable: "/fixture/git".to_owned(),
                version: "2.55.0".to_owned(),
            })
        }

        async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
            self.calls.lock().unwrap().push((args.to_vec(), options));
            if args == git_args!["rev-parse", "--git-common-dir"] {
                return match &self.common_dir {
                    Some(common_dir) => Ok(CommandResult {
                        stdout: common_dir.clone().into_bytes(),
                        ..CommandResult::default()
                    }),
                    None => Err(crate::error::GitError::Spawn.into()),
                };
            }
            Ok(CommandResult::default())
        }
    }

    struct Gate {
        _root: tempfile::TempDir,
        common: PathBuf,
        work: PathBuf,
        recorder: Arc<Recorder>,
        trust: Arc<RepositoryTrustStore>,
        runner: RepositoryGitRunner,
    }

    /// A runner over a recorder, with a directory that stands for a repository's common directory.
    fn gate(common_dir: Option<&str>) -> Gate {
        let root = temporary_directory("git-workbench-gate-");
        let work = root.path().join("work");
        let common = work.join(".git");
        std::fs::create_dir_all(&common).unwrap();
        let recorder = Arc::new(Recorder {
            common_dir: common_dir.map(str::to_owned),
            ..Recorder::default()
        });
        let trust = Arc::new(RepositoryTrustStore::new(root.path().join("trust")));
        let runner = RepositoryGitRunner::new(Arc::clone(&recorder) as Arc<dyn GitRun>, Arc::clone(&trust));
        Gate {
            _root: root,
            common,
            work,
            recorder,
            trust,
            runner,
        }
    }

    const RESTRICTED_PREFIX: [&str; 12] = [
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "log.showSignature=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
    ];

    fn restricted(rest: &[&str]) -> Vec<String> {
        RESTRICTED_PREFIX
            .iter()
            .chain(rest)
            .map(|value| (*value).to_owned())
            .collect()
    }

    #[tokio::test]
    async fn refuses_lazy_fetching_of_missing_objects_before_trust_including_on_the_minimum_git_version() {
        // The shared fixture family: unusual paths, a merge, a bare remote and a linked worktree.
        let root = temporary_directory("git-workbench-p01-");
        let cwd = root.path().join(if cfg!(windows) {
            "-space café repository"
        } else {
            "-space café\nrepository"
        });
        let unusual_file = if cfg!(windows) {
            "-file café.txt"
        } else {
            "-file café\n.txt"
        };
        std::fs::create_dir(&cwd).unwrap();
        let git = test_runner();
        let run = |args: Vec<String>| {
            let git = Arc::clone(&git);
            let cwd = cwd.clone();
            async move {
                match git.run(&args, RunOptions::new(&cwd)).await {
                    Ok(result) => result.text().trim().to_owned(),
                    Err(error) => panic!("git {args:?} failed: {:?}", error.git_command().map(|c| &c.stderr)),
                }
            }
        };
        run(git_args!["init", "--quiet", "--initial-branch=main"]).await;
        run(git_args!["config", "user.name", "Operation Fixture"]).await;
        run(git_args!["config", "user.email", "operations@example.test"]).await;
        run(git_args!["config", "commit.gpgsign", "false"]).await;
        std::fs::write(cwd.join(unusual_file), "base\n").unwrap();
        run(git_args!["add", "--", unusual_file]).await;
        run(git_args!["commit", "--quiet", "-m", "base"]).await;
        run(git_args!["checkout", "--quiet", "-b", "topic"]).await;
        std::fs::write(cwd.join("topic.txt"), "topic\n").unwrap();
        run(git_args!["add", "--", "topic.txt"]).await;
        run(git_args!["commit", "--quiet", "-m", "topic"]).await;
        run(git_args!["checkout", "--quiet", "main"]).await;
        run(git_args!["merge", "--quiet", "--no-ff", "-m", "merge", "topic"]).await;
        let bare = root.path().join("remote.git").to_string_lossy().into_owned();
        run(git_args!["init", "--quiet", "--bare", "--initial-branch=main", &bare]).await;
        run(git_args!["remote", "add", "origin", &bare]).await;
        run(git_args!["push", "--quiet", "--set-upstream", "origin", "main"]).await;
        let linked = root.path().join("linked").to_string_lossy().into_owned();
        run(git_args!["worktree", "add", "--quiet", "-b", "linked", &linked]).await;

        let oid = run(git_args!["rev-parse", "HEAD:topic.txt"]).await;
        let object = cwd.join(".git").join("objects").join(&oid[..2]).join(&oid[2..]);
        assert!(object.is_file());
        run(git_args!["config", "remote.origin.promisor", "true"]).await;
        run(git_args!["config", "extensions.partialClone", "origin"]).await;
        run(git_args!["config", "protocol.file.allow", "always"]).await;
        std::fs::remove_file(&object).unwrap();
        let runner = RepositoryGitRunner::new(
            Arc::clone(&git) as Arc<dyn GitRun>,
            Arc::new(RepositoryTrustStore::new(root.path().join("trust"))),
        );
        runner.register(cwd.join(".git"), [&cwd]);
        let error = runner
            .run(&git_args!["cat-file", "-p", &oid], RunOptions::new(&cwd))
            .await
            .unwrap_err();
        assert!(error.is_git_command(), "{error:?}");
        assert!(!object.exists());
        let error = runner
            .run(&git_args!["fetch", "origin"], RunOptions::new(&cwd))
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        assert_eq!(
            error.to_string(),
            "Trust this repository to inspect working changes, run Git operations or launch configured programs."
        );

        // Once trusted, the same read may fetch the missing object from the promisor remote.
        runner.trust().set(cwd.join(".git"), true).await.unwrap();
        let restored = runner
            .run(&git_args!["cat-file", "-p", &oid], RunOptions::new(&cwd))
            .await
            .unwrap();
        assert_eq!(restored.text(), "topic\n");
    }

    #[tokio::test]
    async fn an_untrusted_repository_runs_only_reads_and_with_its_programs_disabled() {
        let gate = gate(None);
        gate.runner.register(&gate.common, [&gate.work]);
        let options = || {
            RunOptions::new(&gate.work)
                .authentication(AuthPolicy::Prompt)
                .env("GIT_OPTIONAL_LOCKS", "1")
                .env("KEPT", "yes")
        };
        gate.runner
            .run(&git_args!["-c", "core.quotePath=false", "log", "-1"], options())
            .await
            .unwrap();
        gate.runner
            .run(&git_args!["blame", "--porcelain", "file"], options())
            .await
            .unwrap();
        gate.runner
            .run(&git_args!["rev-parse", "HEAD"], options())
            .await
            .unwrap();
        let calls = gate.recorder.calls();
        assert_eq!(calls.len(), 3, "a registered directory needs no discovery");
        assert_eq!(
            calls[0].0,
            restricted(&[
                "-c",
                "core.quotePath=false",
                "log",
                "--no-ext-diff",
                "--no-textconv",
                "-1"
            ])
        );
        assert_eq!(
            calls[1].0,
            restricted(&["blame", "--no-textconv", "--porcelain", "file"])
        );
        assert_eq!(calls[2].0, restricted(&["rev-parse", "HEAD"]));
        for (_, sent) in &calls {
            assert_eq!(sent.authentication, AuthPolicy::Silent);
            assert_eq!(sent.cwd, gate.work);
            let env: Vec<(&str, &str)> = sent
                .env
                .iter()
                .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
                .collect();
            // The policy comes last, so it overrides what the caller asked for.
            assert_eq!(
                env,
                [
                    ("GIT_OPTIONAL_LOCKS", "1"),
                    ("KEPT", "yes"),
                    ("GIT_NO_LAZY_FETCH", "1"),
                    ("GIT_ALLOW_PROTOCOL", ""),
                    ("GIT_OPTIONAL_LOCKS", "0"),
                    ("GIT_NO_REPLACE_OBJECTS", "1"),
                ]
            );
        }

        for refused in [
            git_args!["status", "--porcelain=v2"],
            git_args!["diff"],
            git_args!["fetch", "origin"],
            git_args!["cat-file", "--filters", "HEAD:file"],
            git_args!["cat-file", "--textconv", "HEAD:file"],
            git_args!["config", "user.name", "Name"],
            git_args!["remote", "add", "origin", "url"],
            git_args!["symbolic-ref", "HEAD", "refs/heads/other"],
            git_args!["stash", "pop"],
            git_args!["worktree", "add", "path"],
            git_args![],
        ] {
            let error = gate.runner.run(&refused, options()).await.unwrap_err();
            assert_eq!(code(&error), ErrorCode::RepositoryUntrusted, "{refused:?}");
        }
        assert_eq!(gate.recorder.calls().len(), 3, "a refused command never reaches Git");

        for allowed in [
            git_args!["for-each-ref"],
            git_args!["show-ref"],
            git_args!["ls-tree", "HEAD"],
            git_args!["ls-files", "-z"],
            git_args!["rev-list", "--count", "HEAD"],
            git_args!["merge-base", "a", "b"],
            git_args!["check-ref-format", "--branch", "name"],
            git_args!["check-attr", "-a", "--", "file"],
            git_args!["symbolic-ref", "--quiet", "--short", "HEAD"],
            git_args!["remote"],
            git_args!["remote", "get-url", "origin"],
            git_args!["worktree", "list", "--porcelain"],
            git_args!["stash", "list"],
            git_args!["config", "--get", "user.name"],
            git_args!["config", "--list"],
            git_args!["cat-file", "-p", "HEAD"],
            git_args!["diff-tree", "-r", "HEAD"],
        ] {
            gate.runner.run(&allowed, options()).await.unwrap();
        }
        let calls = gate.recorder.calls();
        assert_eq!(
            calls.last().unwrap().0,
            restricted(&["diff-tree", "--no-ext-diff", "--no-textconv", "-r", "HEAD"])
        );
    }

    #[tokio::test]
    async fn a_trusted_repository_runs_commands_unchanged() {
        let gate = gate(None);
        gate.runner.register(&gate.common, [&gate.work]);
        gate.trust.set(&gate.common, true).await.unwrap();
        let args = git_args!["status", "--porcelain=v2"];
        gate.runner
            .run(&args, RunOptions::new(&gate.work).authentication(AuthPolicy::Prompt))
            .await
            .unwrap();
        let calls = gate.recorder.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, args);
        assert_eq!(calls[0].1.authentication, AuthPolicy::Prompt);
        assert!(calls[0].1.env.is_empty());
        // Revoking trust closes the gate for the very next command.
        gate.trust.set(&gate.common, false).await.unwrap();
        let error = gate.runner.run(&args, RunOptions::new(&gate.work)).await.unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        assert_eq!(gate.runner.executable(), "/fixture/git");
        assert_eq!(gate.runner.version().await.unwrap().version, "2.55.0");
    }

    #[tokio::test]
    async fn an_unregistered_directory_is_identified_by_asking_git() {
        // Git answers relative to the working directory; `..` is applied to the text of the path.
        let gate = gate(Some("../.git\n"));
        let nested = gate.work.join("nested");
        std::fs::create_dir(&nested).unwrap();
        gate.trust.set(&gate.common, true).await.unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let args = git_args!["status"];
        gate.runner
            .run(&args, RunOptions::new(&nested).cancel(Some(token.clone())))
            .await
            .unwrap();
        let calls = gate.recorder.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, git_args!["rev-parse", "--git-common-dir"]);
        assert_eq!(calls[0].1.cwd, nested);
        assert_eq!(calls[0].1.timeout_ms, Some(5000));
        assert_eq!(calls[0].1.max_output_bytes, Some(32768));
        assert!(calls[0].1.cancel.is_some());
        assert_eq!(calls[1].0, args);

        // Outside a repository the restricted policy still applies.
        let outside = self::gate(None);
        let error = outside
            .runner
            .run(&args, RunOptions::new(&outside.work))
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        outside
            .runner
            .run(
                &git_args!["config", "--get", "user.name"],
                RunOptions::new(&outside.work),
            )
            .await
            .unwrap();
        let calls = outside.recorder.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].0, restricted(&["config", "--get", "user.name"]));
    }

    /// A link in a trusted repository to a folder of another one must not lend it the trust.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_reached_through_a_link_is_judged_by_where_the_link_leads() {
        let gate = gate(Some("../.git\n"));
        gate.trust.set(&gate.common, true).await.unwrap();
        let other = temporary_directory("git-workbench-gate-other-");
        let (common, folder) = (other.path().join(".git"), other.path().join("folder"));
        std::fs::create_dir(&common).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let link = gate.work.join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        let status = git_args!["status"];
        let error = gate.runner.run(&status, RunOptions::new(&link)).await.unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        gate.trust.set(&common, true).await.unwrap();
        gate.runner.run(&status, RunOptions::new(&link)).await.unwrap();
        assert_eq!(gate.recorder.calls().last().unwrap().0, status);
    }

    #[tokio::test]
    async fn an_authorized_scope_requires_trust_and_opens_the_gate_for_its_work_only() {
        let gate = gate(None);
        let args = git_args!["status"];
        let elsewhere = gate.work.join("elsewhere");
        let refused = gate
            .runner
            .authorized(&gate.common, || async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(code(&refused), ErrorCode::RepositoryUntrusted);
        assert_eq!(
            refused.to_string(),
            "Trust this repository before running operations or configured programs."
        );

        gate.trust.set(&gate.common, true).await.unwrap();
        let value = gate
            .runner
            .authorized(&gate.common, || async {
                // Inside the scope every directory is unrestricted, and Git is not asked about it.
                gate.runner.run(&args, RunOptions::new(&elsewhere)).await?;
                Ok(7)
            })
            .await
            .unwrap();
        assert_eq!(value, 7);
        let calls = gate.recorder.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, args);

        // Outside the scope the same command in the same directory is refused again.
        let error = gate.runner.run(&args, RunOptions::new(&elsewhere)).await.unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        // A failure inside the scope is the caller's failure.
        let failed = gate
            .runner
            .authorized(&gate.common, || async { Err::<(), _>(Error::operation_failed("No.")) })
            .await
            .unwrap_err();
        assert_eq!(code(&failed), ErrorCode::OperationFailed);
    }

    #[tokio::test]
    async fn an_application_action_opens_the_gate_without_trust_and_only_for_its_own_runner() {
        let gate = gate(None);
        let other = self::gate(None);
        let args = git_args!["init", "--quiet"];
        gate.runner
            .application_action(|| async {
                gate.runner.run(&args, RunOptions::new(&gate.work)).await.unwrap();
                // Another runner keeps its own gate closed.
                let error = other.runner.run(&args, RunOptions::new(&other.work)).await.unwrap_err();
                assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
                // Scopes nest across runners without losing the outer one.
                other
                    .runner
                    .application_action(|| async {
                        other.runner.run(&args, RunOptions::new(&other.work)).await.unwrap();
                        gate.runner.run(&args, RunOptions::new(&gate.work)).await.unwrap();
                    })
                    .await;
            })
            .await;
        assert_eq!(gate.recorder.calls().len(), 2);
        assert!(gate.recorder.calls().iter().all(|(sent, _)| *sent == args));
        let error = gate.runner.run(&args, RunOptions::new(&gate.work)).await.unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
    }

    #[tokio::test]
    async fn the_open_gates_of_a_task_do_not_depend_on_how_its_scopes_are_nested() {
        let first = gate(None);
        let second = gate(None);
        assert!(authorized_runners().is_empty());
        let one_way = first
            .runner
            .application_action(|| async {
                let alone = authorized_runners();
                assert_eq!(alone.len(), 1);
                // Entering the same scope again opens nothing new.
                let again = first.runner.application_action(|| async { authorized_runners() }).await;
                assert_eq!(again, alone);
                // Work on another task that inherits the scope has the same gates open.
                let inherited = tokio::spawn(inherit_scope(async { authorized_runners() }))
                    .await
                    .unwrap();
                assert_eq!(inherited, alone);
                second
                    .runner
                    .application_action(|| async { authorized_runners() })
                    .await
            })
            .await;
        let other_way = second
            .runner
            .application_action(|| async {
                let alone = authorized_runners();
                let both = first.runner.application_action(|| async { authorized_runners() }).await;
                assert_ne!(both, alone);
                // Leaving the inner scope closes its gate again.
                assert_eq!(authorized_runners(), alone);
                both
            })
            .await;
        assert_eq!(one_way.len(), 2);
        assert_eq!(one_way, other_way);
        assert!(authorized_runners().is_empty());
    }

    #[tokio::test]
    async fn a_scope_follows_spawned_work_only_when_it_is_inherited() {
        let gate = gate(None);
        let runner = Arc::new(RepositoryGitRunner::new(
            Arc::clone(&gate.recorder) as Arc<dyn GitRun>,
            Arc::clone(&gate.trust),
        ));
        let work = gate.work.clone();
        let attempt = |runner: &Arc<RepositoryGitRunner>| {
            let (runner, work) = (Arc::clone(runner), work.clone());
            async move { runner.run(&git_args!["status"], RunOptions::new(work)).await }
        };
        let (plain, inherited) = runner
            .application_action(|| async {
                let plain = tokio::spawn(attempt(&runner));
                let inherited = tokio::spawn(inherit_scope(attempt(&runner)));
                (plain.await.unwrap(), inherited.await.unwrap())
            })
            .await;
        assert_eq!(code(&plain.unwrap_err()), ErrorCode::RepositoryUntrusted);
        inherited.unwrap();
        // Inheriting outside any scope grants nothing.
        let outside = tokio::spawn(inherit_scope(attempt(&runner))).await.unwrap();
        assert_eq!(code(&outside.unwrap_err()), ErrorCode::RepositoryUntrusted);
    }

    #[tokio::test]
    async fn authorized_work_can_be_started_on_another_task() {
        let gate = gate(None);
        gate.trust.set(&gate.common, true).await.unwrap();
        let runner = Arc::new(RepositoryGitRunner::new(
            Arc::clone(&gate.recorder) as Arc<dyn GitRun>,
            Arc::clone(&gate.trust),
        ));
        let (common, work) = (gate.common.clone(), gate.work.join("elsewhere"));
        let outcome = tokio::spawn(async move {
            runner
                .authorized(&common, || async {
                    runner.run(&git_args!["status"], RunOptions::new(&work)).await
                })
                .await
        })
        .await
        .unwrap();
        outcome.unwrap();
        assert_eq!(gate.recorder.calls().len(), 1);
    }

    #[tokio::test]
    async fn real_repositories_are_gated_by_their_common_directory() {
        let repository = TempRepo::with_commit().await;
        repository.write("file.txt", "changed\n");
        let trust = Arc::new(RepositoryTrustStore::new(repository.sibling("trust")));
        let runner = RepositoryGitRunner::new(Arc::clone(&repository.runner) as Arc<dyn GitRun>, Arc::clone(&trust));
        let status = git_args!["status", "--porcelain"];
        // Not registered: the common directory is discovered, and the repository is not trusted.
        let error = runner
            .run(&status, RunOptions::new(&repository.path))
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryUntrusted);
        let head = runner
            .run(
                &git_args!["log", "-1", "--format=%s"],
                RunOptions::new(&repository.path),
            )
            .await
            .unwrap();
        assert_eq!(head.line(), "first");
        trust.set(repository.git_dir(), true).await.unwrap();
        let changed = runner.run(&status, RunOptions::new(&repository.path)).await.unwrap();
        assert_eq!(changed.line(), " M file.txt");
        // A subdirectory belongs to the same repository.
        std::fs::create_dir(repository.path.join("nested")).unwrap();
        let nested = runner
            .run(&status, RunOptions::new(repository.path.join("nested")))
            .await
            .unwrap();
        assert_eq!(nested.line(), " M file.txt");
    }

    #[test]
    fn resolves_paths_as_text() {
        if cfg!(windows) {
            assert_eq!(
                resolve(Path::new(r"C:\work\nested"), r"..\.git"),
                PathBuf::from(r"C:\work\.git")
            );
            assert_eq!(
                resolve(Path::new(r"C:\work"), r"D:\other\.git"),
                PathBuf::from(r"D:\other\.git")
            );
        } else {
            assert_eq!(
                resolve(Path::new("/work/nested"), "../.git"),
                PathBuf::from("/work/.git")
            );
            assert_eq!(resolve(Path::new("/work"), ".git"), PathBuf::from("/work/.git"));
            assert_eq!(resolve(Path::new("/work"), "/other/.git"), PathBuf::from("/other/.git"));
            assert_eq!(resolve(Path::new("/work"), "./a/./b/../c"), PathBuf::from("/work/a/c"));
            assert_eq!(resolve(Path::new("/work"), "../../../.git"), PathBuf::from("/.git"));
            assert_eq!(resolve(Path::new("/work"), ""), PathBuf::from("/work"));
        }
    }
}
