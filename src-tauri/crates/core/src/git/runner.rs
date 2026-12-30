//! A small, argument-array-only process boundary for Git.
//!
//! Nothing here accepts a command line. A caller names the arguments one by one, the working
//! directory, a deadline and an output budget; the runner supplies a controlled environment and
//! stops the whole process tree when the budget, the deadline or a cancellation is hit.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::auth::AuthPolicy;
use super::credentials::{CredentialBridge, CredentialProgress};
use super::environment::{controlled_environment, Environment};
use super::executable::resolve_git_executable_with_fallbacks;
use crate::error::{Error, GitCommandError, GitError, Result};
use crate::process::{program_invocation, supervise, ChunkCallback, Stopped, Supervised, STOP_GRACE};

const DEFAULT_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Builds an argument vector from anything string-like: `git_args!["rev-parse", "--verify", id]`.
#[macro_export]
macro_rules! git_args {
    ($($argument:expr),* $(,)?) => {
        <::std::vec::Vec<::std::string::String>>::from([$(::std::string::String::from($argument)),*])
    };
}

/// How one Git invocation runs.
#[derive(Clone, Default)]
pub struct RunOptions {
    pub cwd: PathBuf,
    /// Defaults to the runner's timeout (30 seconds).
    pub timeout_ms: Option<u64>,
    /// Applies to standard output and standard error separately. Defaults to 2 MiB.
    pub max_output_bytes: Option<usize>,
    pub cancel: Option<CancellationToken>,
    /// Extra environment, applied over the inherited one and under the runner's policy.
    pub env: Vec<(String, OsString)>,
    /// A backend-owned temporary index. An inherited `GIT_INDEX_FILE` is still rejected, and this
    /// value is never accepted over IPC.
    pub index_file: Option<PathBuf>,
    /// Only explicit user network operations may invoke configured native authentication prompts.
    pub authentication: AuthPolicy,
    /// Patch or message data supplied by a backend service, never by the renderer.
    pub stdin: Option<Vec<u8>>,
    /// Drain standard output without retaining or logging it (LFS transfers).
    pub discard_stdout: bool,
    /// Receives standard error as it arrives, for the progress Git reports there. The text is raw
    /// Git output: a caller that shows it must redact and bound it first.
    pub on_stderr: Option<ChunkCallback>,
}

impl RunOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            ..Self::default()
        }
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = Some(bytes);
        self
    }

    pub fn cancel(mut self, token: Option<CancellationToken>) -> Self {
        self.cancel = token;
        self
    }

    pub fn env(mut self, name: &str, value: impl Into<OsString>) -> Self {
        self.env.push((name.to_owned(), value.into()));
        self
    }

    pub fn index_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.index_file = Some(path.into());
        self
    }

    pub fn authentication(mut self, policy: AuthPolicy) -> Self {
        self.authentication = policy;
        self
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    pub fn discard_stdout(mut self) -> Self {
        self.discard_stdout = true;
        self
    }

    pub fn on_stderr(mut self, callback: ChunkCallback) -> Self {
        self.on_stderr = Some(callback);
        self
    }
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Environment values and standard input can hold secrets; only their presence is shown.
        formatter
            .debug_struct("RunOptions")
            .field("cwd", &self.cwd)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("env", &self.env.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .field("index_file", &self.index_file)
            .field("authentication", &self.authentication)
            .field("stdin", &self.stdin.as_ref().map(Vec::len))
            .field("discard_stdout", &self.discard_stdout)
            .finish_non_exhaustive()
    }
}

/// The output of a Git process that exited with status zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandResult {
    /// Raw bytes: blobs and non-UTF-8 paths survive unchanged.
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub exit_code: i32,
}

impl CommandResult {
    /// Standard output as text. Invalid UTF-8 becomes U+FFFD.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Standard output as text without one final line ending.
    pub fn line(&self) -> String {
        let text = self.text();
        match text.strip_suffix('\n') {
            Some(rest) => rest.strip_suffix('\r').unwrap_or(rest).to_owned(),
            None => text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitVersion {
    pub executable: String,
    pub version: String,
}

/// One command as it is about to run, already redacted for a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitLogEntry {
    pub command: String,
    pub cwd: String,
}

pub type GitLogger = Arc<dyn Fn(&GitLogEntry) + Send + Sync>;

/// Anything that can run Git: the process runner itself, and the trust and read-coordination
/// layers that wrap it. Services depend on this trait, never on a concrete runner.
#[async_trait]
pub trait GitRun: Send + Sync {
    /// The resolved executable once known, otherwise the configured name.
    fn executable(&self) -> String;
    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult>;
    async fn version(&self) -> Result<GitVersion>;
}

pub type SharedRunner = Arc<dyn GitRun>;

fn compiled(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a valid built-in pattern"))
}

/// Keeps a command diagnostic useful while ensuring URL credentials cannot reach logs or the UI.
pub fn redact_url_credentials(value: &str) -> String {
    static USER_INFO: OnceLock<Regex> = OnceLock::new();
    static QUERY: OnceLock<Regex> = OnceLock::new();
    static HEADER: OnceLock<Regex> = OnceLock::new();
    static ASSIGNMENT: OnceLock<Regex> = OnceLock::new();
    let value = compiled(&USER_INFO, r"(?i)(\b[a-z][a-z\d+.-]*://)([^\s/]+)@").replace_all(value, "${1}<redacted>@");
    let value = compiled(
        &QUERY,
        r"(?i)([?&](?:access_token|private_token|token|password|api_key)=)[^&#\s]+",
    )
    .replace_all(&value, "${1}<redacted>");
    let value = compiled(
        &HEADER,
        r#"(?i)(\b(?:authorization|proxy-authorization)\s*[:=]\s*)(?:(?:basic|bearer)\s+)?[^\r\n"']+"#,
    )
    .replace_all(&value, "${1}<redacted>");
    compiled(
        &ASSIGNMENT,
        r#"(?i)(\b(?:password|passwd|access_token|private_token|api_key|client_secret)\s*[:=]\s*)[^\s"']+"#,
    )
    .replace_all(&value, "${1}<redacted>")
    .into_owned()
}

/// One final display boundary, including output produced by hooks and extensions: terminal control
/// sequences and non-printable characters are removed, then credentials are redacted.
pub fn sanitize_git_output(value: &str) -> String {
    static ESCAPES: OnceLock<Regex> = OnceLock::new();
    static CONTROLS: OnceLock<Regex> = OnceLock::new();
    let value = compiled(&ESCAPES, r"\x1b\][^\x07]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]").replace_all(value, "");
    let value = compiled(&CONTROLS, r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]").replace_all(&value, "");
    redact_url_credentials(&value)
}

/// The Git command as shown to the user: each argument quoted, credentials redacted.
pub fn display_command(executable: &str, args: &[String]) -> String {
    std::iter::once(executable)
        .chain(args.iter().map(String::as_str))
        .map(|value| serde_json::to_string(&redact_url_credentials(value)).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Index of the Git command within `args`, after global options such as `-c name=value`.
pub fn git_command_index(args: &[String]) -> usize {
    let mut index = 0;
    while args.get(index).is_some_and(|argument| argument.starts_with('-')) {
        index += if args[index] == "-c" { 2 } else { 1 };
    }
    index
}

fn uses_network_credentials(args: &[String], index: usize) -> bool {
    let command = args.get(index).map(String::as_str).unwrap_or_default();
    if ["clone", "ls-remote", "fetch", "pull", "push", "submodule"].contains(&command) {
        return true;
    }
    command == "lfs"
        && ["fetch", "push", "smudge", "locks", "lock", "unlock"]
            .contains(&args.get(index + 1).map(String::as_str).unwrap_or_default())
}

#[derive(Clone, Default)]
pub struct GitRunnerOptions {
    /// A path or a bare program name. Defaults to `GIT_EXECUTABLE`, then `git`.
    pub executable: Option<String>,
    pub max_output_bytes: Option<usize>,
    pub default_timeout_ms: Option<u64>,
    pub logger: Option<GitLogger>,
    pub credentials: Option<Arc<dyn CredentialBridge>>,
    /// The environment children inherit. Defaults to this process's environment; tests pass an
    /// isolated one instead of changing process-wide state.
    pub environment: Option<Environment>,
    /// Locations tried when the default `git` is not on the search path (Git for Windows installs
    /// and a bundled copy).
    pub fallback_executables: Vec<PathBuf>,
}

/// Runs the installed Git with an explicit argument array.
pub struct GitRunner {
    configured_executable: String,
    max_output_bytes: usize,
    default_timeout_ms: u64,
    logger: Option<GitLogger>,
    credentials: Option<Arc<dyn CredentialBridge>>,
    environment: Environment,
    fallback_executables: Vec<PathBuf>,
    resolved_executable: OnceCell<Option<String>>,
}

impl Default for GitRunner {
    fn default() -> Self {
        Self::new(GitRunnerOptions::default())
    }
}

impl GitRunner {
    pub fn new(options: GitRunnerOptions) -> Self {
        let environment = options.environment.unwrap_or_else(Environment::from_process);
        let configured_executable = options
            .executable
            .or_else(|| {
                environment
                    .get("GIT_EXECUTABLE")
                    .and_then(|value| value.to_str().map(str::to_owned))
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_else(|| "git".to_owned());
        Self {
            configured_executable,
            max_output_bytes: options.max_output_bytes.unwrap_or(DEFAULT_OUTPUT_LIMIT),
            default_timeout_ms: options.default_timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            logger: options.logger,
            credentials: options.credentials,
            environment,
            fallback_executables: options.fallback_executables,
            resolved_executable: OnceCell::new(),
        }
    }

    async fn resolve_executable(&self) -> Option<String> {
        self.resolved_executable
            .get_or_init(|| async {
                let search_path = self.environment.get("PATH").cloned();
                resolve_git_executable_with_fallbacks(
                    &self.configured_executable,
                    search_path.as_deref(),
                    &self.fallback_executables,
                )
                .await
                .map(|path| path.to_string_lossy().into_owned())
            })
            .await
            .clone()
    }

    async fn run_process(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let cancelled = |options: &RunOptions| options.cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
        if cancelled(&options) {
            return Err(GitError::Cancelled.into());
        }
        if let Some(index_file) = &options.index_file {
            if !index_file.is_absolute() || index_file.to_string_lossy().contains('\0') {
                return Err(Error::invalid_request(
                    "A temporary Git index needs an absolute backend-owned path.",
                ));
            }
        }
        let executable = self.resolve_executable().await;
        if cancelled(&options) {
            return Err(GitError::Cancelled.into());
        }
        let Some(executable) = executable else {
            return Err(GitError::Executable {
                executable: self.configured_executable.clone(),
            }
            .into());
        };
        let limit = options.max_output_bytes.unwrap_or(self.max_output_bytes);
        let timeout_ms = options.timeout_ms.unwrap_or(self.default_timeout_ms);
        let command_index = git_command_index(args);
        // Apply the policy only to file-oriented commands. Exporting it to `stash` changes the
        // interpretation of pathspecs Git constructs internally when cleaning saved untracked files.
        let literal = ["add", "reset", "rm", "diff", "diff-tree", "diff-index", "ls-tree"]
            .contains(&args.get(command_index).map(String::as_str).unwrap_or_default());
        let mut command_args: Vec<String> = Vec::with_capacity(args.len() + 1);
        if literal {
            command_args.push("--literal-pathspecs".to_owned());
        }
        command_args.extend(args.iter().cloned());
        if let Some(logger) = &self.logger {
            logger(&GitLogEntry {
                command: display_command(&executable, &command_args),
                cwd: redact_url_credentials(&options.cwd.to_string_lossy()),
            });
        }
        let invocation = program_invocation(&executable, &command_args)
            .await
            .map_err(|_| GitError::Spawn)?;
        #[cfg(test)]
        assert_fits_windows(&invocation.args);
        if cancelled(&options) {
            return Err(GitError::Cancelled.into());
        }
        let mut environment = controlled_environment(&self.environment, &options.env, options.authentication);
        if let Some(index_file) = &options.index_file {
            environment.set("GIT_INDEX_FILE", index_file.clone().into_os_string());
        }
        let cwd = options.cwd.clone();
        let output = supervise(Supervised {
            program: invocation.executable,
            args: invocation.args,
            cwd: options.cwd,
            env: environment.into_pairs(),
            stdin: options.stdin,
            timeout: Duration::from_millis(timeout_ms),
            stdout_limit: limit,
            stderr_limit: limit,
            discard_stdout: options.discard_stdout,
            cancel: options.cancel,
            on_stdout: None,
            on_stderr: options.on_stderr,
            grace: STOP_GRACE,
            combined_limit: None,
            read_while_stopping: false,
            end_group_after_exit: false,
            drop_incomplete_text: false,
        })
        .await
        .map_err(|stopped| match stopped {
            // No program starts in a folder that is gone, such as that of a worktree while it is being
            // removed. That says nothing about Git.
            Stopped::Spawn if !cwd.is_dir() => Error::from(std::io::Error::from(std::io::ErrorKind::NotFound)),
            Stopped::Spawn => GitError::Spawn.into(),
            Stopped::Timeout => GitError::Timeout.into(),
            Stopped::Cancelled => GitError::Cancelled.into(),
            Stopped::OutputLimit(stream) => GitError::OutputLimit(stream).into(),
        })?;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.exit_code == Some(0) {
            Ok(CommandResult {
                stdout: output.stdout,
                stderr,
                exit_code: 0,
            })
        } else {
            Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: output.exit_code,
                signal: output.signal,
                stdout: output.stdout,
                stderr,
            }))
            .into())
        }
    }
}

fn redact_bytes(bytes: Vec<u8>, redact: impl Fn(&str) -> String) -> Vec<u8> {
    let text = String::from_utf8_lossy(&bytes);
    let redacted = redact(&text);
    // Keep the original bytes (which may not be UTF-8) unless a secret was actually replaced.
    if redacted == text {
        bytes
    } else {
        redacted.into_bytes()
    }
}

#[async_trait]
impl GitRun for GitRunner {
    fn executable(&self) -> String {
        match self.resolved_executable.get() {
            Some(Some(resolved)) => resolved.clone(),
            _ => self.configured_executable.clone(),
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        let result = self
            .run(
                &git_args!["--version"],
                RunOptions::new(std::env::temp_dir()).timeout_ms(5_000),
            )
            .await?;
        let line = result.line();
        let version = line
            .strip_prefix("git version ")
            .filter(|version| !version.is_empty() && !version.contains(char::is_whitespace))
            .ok_or(GitError::Spawn)?;
        Ok(GitVersion {
            executable: self.executable(),
            version: version.to_owned(),
        })
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let index = git_command_index(args);
        let Some(credentials) = &self.credentials else {
            return self.run_process(args, options).await;
        };
        if !uses_network_credentials(args, index) || !credentials.available().await {
            return self.run_process(args, options).await;
        }
        if options.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(GitError::Cancelled.into());
        }
        let session = credentials.open().await?;
        let progress = Arc::new(CredentialProgress::new(Arc::clone(&session), options.on_stderr.clone()));
        let mut brokered_args: Vec<String> = args[..index].to_vec();
        brokered_args.extend(session.args());
        brokered_args.extend(args[index..].iter().cloned());
        let mut brokered = options;
        brokered.env.extend(session.env());
        let sink = Arc::clone(&progress);
        brokered.on_stderr = Some(Arc::new(move |value: &str| sink.write(value)));
        let outcome = self.run_process(&brokered_args, brokered).await;
        progress.flush();
        let failure = session.failure();
        session.close().await;
        match outcome {
            Ok(result) => Ok(CommandResult {
                stdout: redact_bytes(result.stdout, |text| session.redact(text)),
                stderr: session.redact(&result.stderr),
                exit_code: result.exit_code,
            }),
            Err(Error::Git(GitError::Command(error))) => match failure {
                Some(expected) => Err(expected.into()),
                None => Err(GitError::Command(Box::new(GitCommandError {
                    args: args.to_vec(),
                    exit_code: error.exit_code,
                    signal: error.signal,
                    stdout: redact_bytes(error.stdout, |text| session.redact(text)),
                    stderr: session.redact(&error.stderr),
                }))
                .into()),
            },
            Err(error) => Err(error),
        }
    }
}

/// Windows starts no program whose command line is longer than 32,767 characters. Every test looks out
/// for that, because other systems allow far more.
#[cfg(test)]
fn assert_fits_windows(args: &[String]) {
    // A space and the quotes that Windows needs, and room for the path of the program.
    let length: usize = args.iter().map(|arg| crate::text::utf16_len(arg) + 3).sum();
    let shown: Vec<&String> = args.iter().take(8).collect();
    assert!(
        length < 32_000,
        "Windows cannot start this command of {length} characters: {shown:?}"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::error::OutputStream;
    use crate::git::CredentialSession;
    use crate::testing::{isolated_environment, test_runner};

    #[test]
    fn redacts_credentials_in_urls_headers_and_assignments() {
        assert_eq!(
            redact_url_credentials("https://user:secret@example.test/repo.git"),
            "https://<redacted>@example.test/repo.git"
        );
        assert_eq!(
            redact_url_credentials("https://example.test/x?token=abc123&ref=main"),
            "https://example.test/x?token=<redacted>&ref=main"
        );
        // A named secret assignment is redacted to the end of the word, which errs on the safe side.
        assert_eq!(
            redact_url_credentials("https://example.test/x?access_token=abc123&ref=main"),
            "https://example.test/x?access_token=<redacted>"
        );
        assert_eq!(
            redact_url_credentials("Authorization: Basic dXNlcjpwYXNz"),
            "Authorization: <redacted>"
        );
        assert_eq!(
            redact_url_credentials("password=hunter2 next"),
            "password=<redacted> next"
        );
        assert_eq!(
            redact_url_credentials("ssh://git@example.test/repo"),
            "ssh://<redacted>@example.test/repo"
        );
        assert_eq!(redact_url_credentials("plain text stays"), "plain text stays");
    }

    #[test]
    fn strips_terminal_control_sequences() {
        assert_eq!(
            sanitize_git_output("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}done\u{0}\u{8}"),
            "red done"
        );
        assert_eq!(
            sanitize_git_output("keeps\ttabs\nand lines\r\n"),
            "keeps\ttabs\nand lines\r\n"
        );
    }

    #[test]
    fn finds_the_command_after_global_options() {
        assert_eq!(git_command_index(&git_args!["status"]), 0);
        assert_eq!(
            git_command_index(&git_args![
                "-c",
                "core.fsmonitor=false",
                "--no-optional-locks",
                "status"
            ]),
            3
        );
        assert!(uses_network_credentials(&git_args!["-c", "a=b", "fetch", "origin"], 2));
        assert!(uses_network_credentials(&git_args!["lfs", "push", "origin"], 0));
        assert!(!uses_network_credentials(&git_args!["lfs", "status"], 0));
        assert!(!uses_network_credentials(&git_args!["status"], 0));
    }

    #[test]
    fn quotes_and_redacts_the_displayed_command() {
        assert_eq!(
            display_command("git", &git_args!["clone", "https://me:pw@example.test/a b.git"]),
            r#""git" "clone" "https://<redacted>@example.test/a b.git""#
        );
    }

    #[tokio::test]
    async fn reports_the_installed_version() {
        let version = test_runner().version().await.unwrap();
        assert!(version
            .version
            .starts_with(|character: char| character.is_ascii_digit()));
        assert!(std::path::Path::new(&version.executable).is_absolute());
    }

    #[tokio::test]
    async fn a_missing_executable_is_its_own_failure() {
        let runner = GitRunner::new(GitRunnerOptions {
            executable: Some("/nonexistent/git-workbench-git".into()),
            environment: Some(isolated_environment()),
            ..GitRunnerOptions::default()
        });
        let error = runner.version().await.unwrap_err();
        assert!(error.is_git_executable());
        assert_eq!(runner.executable(), "/nonexistent/git-workbench-git");
    }

    #[tokio::test]
    async fn a_non_zero_exit_carries_the_output() {
        let directory = tempfile::tempdir().unwrap();
        let error = test_runner()
            .run(
                &git_args!["rev-parse", "--verify", "HEAD"],
                RunOptions::new(directory.path()),
            )
            .await
            .unwrap_err();
        let command = error.git_command().expect("a command failure");
        assert_eq!(command.args, git_args!["rev-parse", "--verify", "HEAD"]);
        assert_eq!(command.exit_code, Some(128));
        assert!(command.stderr.contains("not a git repository"));
    }

    /// Hands out sessions and remembers them without keeping them.
    #[derive(Default)]
    struct Sessions(Mutex<Vec<std::sync::Weak<OneSecret>>>);

    struct OneSecret;

    #[async_trait]
    impl CredentialBridge for Sessions {
        async fn available(&self) -> bool {
            true
        }
        async fn open(&self) -> Result<Arc<dyn CredentialSession>> {
            let session = Arc::new(OneSecret);
            self.0.lock().unwrap().push(Arc::downgrade(&session));
            Ok(session)
        }
    }

    #[async_trait]
    impl CredentialSession for OneSecret {
        fn args(&self) -> Vec<String> {
            Vec::new()
        }
        fn env(&self) -> Vec<(String, std::ffi::OsString)> {
            Vec::new()
        }
        fn redact(&self, value: &str) -> String {
            value.replace("missing", "<redacted>")
        }
        fn retain(&self, _value: &str) -> usize {
            0
        }
        fn failure(&self) -> Option<crate::error::BackendError> {
            None
        }
        async fn close(&self) {}
    }

    /// The session holds the secrets it handed out, so nothing may keep it once Git's output has
    /// been cleaned with it, however the command ended.
    #[tokio::test]
    async fn the_secrets_of_a_session_are_gone_when_the_command_returns() {
        let sessions = Arc::new(Sessions::default());
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(isolated_environment()),
            credentials: Some(sessions.clone()),
            ..GitRunnerOptions::default()
        });
        let repository = crate::testing::TempRepo::with_commit().await;
        let options = || RunOptions::new(&repository.path).on_stderr(Arc::new(|_: &str| {}));
        runner.run(&git_args!["ls-remote", "."], options()).await.unwrap();
        let error = runner
            .run(&git_args!["ls-remote", "./missing"], options())
            .await
            .unwrap_err();
        assert!(error.git_command().unwrap().stderr.contains("<redacted>"));
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let stopped = options()
            .on_stderr(Arc::new(move |_: &str| stop.cancel()))
            .cancel(Some(cancel));
        let error = runner
            .run(&git_args!["ls-remote", "./missing"], stopped)
            .await
            .unwrap_err();
        assert!(error.is_cancelled() || error.is_git_command());
        let sessions = sessions.0.lock().unwrap();
        assert_eq!(sessions.len(), 3);
        assert!(sessions.iter().all(|session| session.upgrade().is_none()));
    }

    #[tokio::test]
    async fn output_over_the_limit_stops_the_command() {
        let directory = tempfile::tempdir().unwrap();
        let error = test_runner()
            .run(
                &git_args!["help", "-a"],
                RunOptions::new(directory.path()).max_output_bytes(64),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Git(GitError::OutputLimit(OutputStream::Stdout))));
    }

    #[tokio::test]
    async fn an_already_cancelled_request_never_starts() {
        let token = CancellationToken::new();
        token.cancel();
        let logged = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logged);
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(isolated_environment()),
            logger: Some(Arc::new(move |entry: &GitLogEntry| {
                sink.lock().unwrap().push(entry.clone())
            })),
            ..GitRunnerOptions::default()
        });
        let error = runner
            .run(
                &git_args!["--version"],
                RunOptions::new(std::env::temp_dir()).cancel(Some(token)),
            )
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
        assert!(logged.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_a_relative_temporary_index() {
        let error = test_runner()
            .run(
                &git_args!["status"],
                RunOptions::new(std::env::temp_dir()).index_file("relative/index"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.as_expected().unwrap().code,
            crate::error::ErrorCode::InvalidRequest
        );
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_is_not_a_git_that_cannot_start() {
        let directory = tempfile::tempdir().unwrap();
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(isolated_environment()),
            ..GitRunnerOptions::default()
        });
        let removed = directory.path().join("removed");
        let error = runner
            .run(&git_args!["status"], RunOptions::new(removed))
            .await
            .unwrap_err();
        assert!(!error.is_git_spawn());
        assert_eq!(
            error.shown().message,
            "A file or folder this needs does not exist any more."
        );
    }

    #[tokio::test]
    async fn inherited_redirection_does_not_reach_git_and_stdin_does() {
        let directory = tempfile::tempdir().unwrap();
        let mut environment = isolated_environment();
        environment.set("GIT_DIR", "/nonexistent/elsewhere.git");
        let logged = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logged);
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(environment),
            logger: Some(Arc::new(move |entry: &GitLogEntry| {
                sink.lock().unwrap().push(entry.clone())
            })),
            ..GitRunnerOptions::default()
        });
        runner
            .run(
                &git_args!["init", "--quiet", "--initial-branch=main"],
                RunOptions::new(directory.path()),
            )
            .await
            .unwrap();
        assert!(directory.path().join(".git").is_dir());
        let hashed = runner
            .run(
                &git_args!["hash-object", "--stdin"],
                RunOptions::new(directory.path()).stdin("hello\n"),
            )
            .await
            .unwrap();
        assert_eq!(hashed.line(), "ce013625030ba8dba906f756967f9e9ca394464a");
        // File-oriented commands always treat paths literally.
        runner
            .run(&git_args!["add", "--", "."], RunOptions::new(directory.path()))
            .await
            .unwrap();
        let entries = logged.lock().unwrap();
        assert!(entries
            .last()
            .unwrap()
            .command
            .contains(r#""--literal-pathspecs" "add""#));
        assert!(!entries[0].command.contains("--literal-pathspecs"));
    }
}
