//! The credential channel end to end: the installed Git, the helper as a program of its own and
//! the broker, with a fake account as the source of credentials. Nothing here uses the network.

// Many tests need a POSIX shell and are not compiled elsewhere, which leaves some of their helpers
// without a use there.
#![cfg_attr(not(unix), allow(dead_code, unused_imports, unused_mut, unused_variables))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use git_workbench_core::error::{Error, ErrorCode, Result};
use git_workbench_core::git::credential_broker::{Credential, CredentialBroker, CredentialContext, CredentialSource};
use git_workbench_core::git::credential_helper::{HELPER_ARGUMENT, NONCE_VARIABLE, SOCKET_VARIABLE};
use git_workbench_core::git::{
    CommandResult, CredentialBridge, CredentialProgress, CredentialSession, Environment, GitLogEntry, GitRun,
    GitRunner, GitRunnerOptions, RunOptions,
};
use git_workbench_core::git_args;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

/// The helper program built from this crate.
const HELPER: &str = env!("CARGO_BIN_EXE_gw-credential-helper");
const TOKEN: &str = "synthetic_private_git_token";
const GITHUB_REQUEST: &str = "protocol=https\nhost=github.com\npath=org/private.git\n\n";

type Lookup = Box<dyn Fn(&CredentialContext) -> Result<Option<Credential>> + Send + Sync>;

/// A connected account that exists only in this test.
struct FakeSource {
    available: bool,
    scopes: Vec<String>,
    delay: Duration,
    lookup: Lookup,
    asked: Mutex<Vec<CredentialContext>>,
    sessions: AtomicUsize,
}

impl FakeSource {
    fn new(scopes: &[&str]) -> Self {
        Self {
            available: true,
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            delay: Duration::ZERO,
            lookup: Box::new(|_| Ok(Some(credential()))),
            asked: Mutex::new(Vec::new()),
            sessions: AtomicUsize::new(0),
        }
    }

    fn github() -> Self {
        Self::new(&["https://github.com"])
    }

    fn answering(
        mut self,
        lookup: impl Fn(&CredentialContext) -> Result<Option<Credential>> + Send + Sync + 'static,
    ) -> Self {
        self.lookup = Box::new(lookup);
        self
    }

    fn asked(&self) -> Vec<CredentialContext> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl CredentialSource for FakeSource {
    async fn available(&self) -> bool {
        self.available
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        self.sessions.fetch_add(1, Ordering::SeqCst);
        Ok(self.scopes.clone())
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        self.asked.lock().unwrap().push(context.clone());
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        (self.lookup)(context)
    }
}

fn credential() -> Credential {
    Credential {
        username: "fixture-user".to_owned(),
        password: TOKEN.to_owned(),
    }
}

fn context(host: &str, path: &str, username: &str) -> CredentialContext {
    CredentialContext {
        protocol: "https".to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        username: username.to_owned(),
    }
}

/// A temporary directory, a Git environment without the developer's configuration, and a broker
/// whose helper is the program built from this crate.
struct Fixture {
    root: TempDir,
    environment: Environment,
    source: Arc<FakeSource>,
    broker: Arc<CredentialBroker>,
}

impl Fixture {
    fn new(source: FakeSource) -> Self {
        let root = tempfile::Builder::new().prefix("gw-credential-e2e-").tempdir().unwrap();
        let configuration = root.path().join("gitconfig");
        std::fs::write(&configuration, "").unwrap();
        let mut environment = Environment::from_process();
        environment.set("GIT_CONFIG_GLOBAL", configuration.into_os_string());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        // These tests may themselves be started by a Git operation that has a channel.
        environment.remove(SOCKET_VARIABLE);
        environment.remove(NONCE_VARIABLE);
        let source = Arc::new(source);
        let broker = Arc::new(
            CredentialBroker::new(Arc::clone(&source) as Arc<dyn CredentialSource>, HELPER)
                .with_temporary_directory(root.path()),
        );
        Self {
            root,
            environment,
            source,
            broker,
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    /// A runner that knows nothing about the broker: channels are wired by hand.
    fn plain(&self) -> GitRunner {
        GitRunner::new(GitRunnerOptions {
            environment: Some(self.environment.clone()),
            ..GitRunnerOptions::default()
        })
    }

    /// `git credential <action>` as Git itself would ask during a transfer served by `session`.
    async fn credential(&self, session: &dyn CredentialSession, action: &str, input: &str) -> Result<CommandResult> {
        let mut args = session.args();
        args.extend(git_args!["credential", action]);
        let mut options = RunOptions::new(self.path()).stdin(input);
        options.env.extend(session.env());
        self.plain().run(&args, options).await
    }
}

fn variable(session: &dyn CredentialSession, name: &str) -> OsString {
    session
        .env()
        .into_iter()
        .find(|(variable, _)| variable == name)
        .map(|(_, value)| value)
        .unwrap()
}

struct HelperOutput {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Starts the helper program the way Git does, with nothing in its environment but the channel.
async fn helper(action: &str, socket: &OsString, nonce: &OsString, input: &str) -> HelperOutput {
    let mut child = tokio::process::Command::new(HELPER)
        .arg(HELPER_ARGUMENT)
        .arg(action)
        .env_clear()
        .env(SOCKET_VARIABLE, socket)
        .env(NONCE_VARIABLE, nonce)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A helper that has nothing to do ("store") exits without reading its input. On a busy machine
    // it can be gone before this write, which then fails with a broken pipe; Git ignores that too.
    match stdin.write_all(input.as_bytes()).await {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => panic!("{error}"),
        _ => {}
    }
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    HelperOutput {
        status: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

#[tokio::test]
async fn feeds_git_through_a_private_helper_refuses_hostile_contexts_redacts_split_output_and_removes_its_socket() {
    let fixture = Fixture::new(FakeSource::github());
    let session = fixture.broker.session().await.unwrap();
    let result = fixture
        .credential(
            session.as_ref(),
            "fill",
            "capability[]=authtype\ncapability[]=state\nprotocol=https\nhost=github.com\npath=org/private.git\n\n",
        )
        .await
        .unwrap();
    assert!(
        result.text().contains(&format!("password={TOKEN}")),
        "{}",
        result.text()
    );
    assert!(result.text().contains("username=fixture-user"));
    assert_eq!(fixture.source.asked(), [context("github.com", "org/private.git", "")]);

    let progress = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&progress);
    let stream = CredentialProgress::new(
        Arc::clone(&session) as Arc<dyn CredentialSession>,
        Some(Arc::new(move |value: &str| sink.lock().unwrap().push_str(value))),
    );
    stream.write(&format!("progress\n{}", &TOKEN[..10]));
    assert_eq!(*progress.lock().unwrap(), "progress\n");
    stream.write(&format!("{}\n", &TOKEN[10..]));
    stream.flush();
    assert_eq!(*progress.lock().unwrap(), "progress\n<redacted>\n");
    stream.write(&TOKEN[..10]);
    stream.flush();
    assert_eq!(*progress.lock().unwrap(), "progress\n<redacted>\n<redacted>");
    // `fixture-user:synthetic_private_git_token` as an Authorization header carries it.
    assert_eq!(
        session.redact("Zml4dHVyZS11c2VyOnN5bnRoZXRpY19wcml2YXRlX2dpdF90b2tlbg=="),
        "<redacted>"
    );

    // Even possession of the helper session cannot request a credential for another origin.
    #[cfg(unix)]
    {
        use tokio::io::AsyncReadExt;
        let mut socket = tokio::net::UnixStream::connect(variable(session.as_ref(), SOCKET_VARIABLE))
            .await
            .unwrap();
        let request = serde_json::json!({
            "nonce": variable(session.as_ref(), NONCE_VARIABLE).to_str().unwrap(),
            "context": { "protocol": "http", "host": "evil.example", "path": "org/private.git", "username": "" },
        });
        socket.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let mut denied = String::new();
        socket.read_to_string(&mut denied).await.unwrap();
        assert_eq!(denied, "null\n");
    }
    let hostile = helper(
        "get",
        &variable(session.as_ref(), SOCKET_VARIABLE),
        &variable(session.as_ref(), NONCE_VARIABLE),
        "protocol=https\nhost=evil.example\npath=org/private.git\n\n",
    )
    .await;
    assert_eq!(hostile.stdout, "quit=true\n\n");
    assert_eq!(fixture.source.asked().len(), 1);
    let exposed = format!("{:?}{:?}", session.args(), session.env());
    assert!(!exposed.contains(TOKEN));

    let socket = PathBuf::from(variable(session.as_ref(), SOCKET_VARIABLE));
    session.close().await;
    if cfg!(unix) {
        assert!(!socket.exists());
        assert!(!socket.parent().unwrap().exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn keeps_its_private_socket_usable_with_a_long_multibyte_temporary_path() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(FakeSource::github());
    let temporary = fixture.path().join("é".repeat(50));
    std::fs::create_dir(&temporary).unwrap();
    let broker = CredentialBroker::new(Arc::clone(&fixture.source) as Arc<dyn CredentialSource>, HELPER)
        .with_temporary_directory(&temporary);
    let session = broker.session().await.unwrap();
    let socket = PathBuf::from(variable(session.as_ref(), SOCKET_VARIABLE));
    // A socket address holds fewer than 104 bytes on macOS, so the directory moved to /tmp.
    assert!(socket.as_os_str().len() < 104, "{socket:?}");
    let directory = socket.parent().unwrap().to_owned();
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let result = fixture
        .credential(session.as_ref(), "fill", GITHUB_REQUEST)
        .await
        .unwrap();
    assert!(result.text().contains(&format!("password={TOKEN}")));
    session.close().await;
    assert!(!directory.exists());
}

#[tokio::test]
async fn stops_reusing_a_rejected_credential_within_one_operation_without_deleting_its_account() {
    let fixture = Fixture::new(FakeSource::github());
    let session = fixture.broker.session().await.unwrap();
    let filled = fixture
        .credential(session.as_ref(), "fill", GITHUB_REQUEST)
        .await
        .unwrap();
    assert!(filled.text().contains(&format!("password={TOKEN}")));
    fixture
        .credential(
            session.as_ref(),
            "reject",
            &format!(
                "protocol=https\nhost=github.com\npath=org/private.git\nusername=fixture-user\npassword={TOKEN}\n\n"
            ),
        )
        .await
        .unwrap();
    let refused = fixture
        .credential(session.as_ref(), "fill", GITHUB_REQUEST)
        .await
        .unwrap_err();
    assert!(refused.is_git_command(), "{refused:?}");
    assert_eq!(fixture.source.asked().len(), 1);
    let other = fixture
        .credential(
            session.as_ref(),
            "fill",
            "protocol=https\nhost=github.com\npath=org/other.git\n\n",
        )
        .await
        .unwrap();
    assert!(other.text().contains(&format!("password={TOKEN}")));
    session.close().await;

    // The rejection belonged to that operation. The account answers the next one.
    let next = fixture.broker.session().await.unwrap();
    let again = fixture.credential(next.as_ref(), "fill", GITHUB_REQUEST).await.unwrap();
    assert!(again.text().contains(&format!("password={TOKEN}")));
    next.close().await;
}

#[tokio::test]
async fn passes_self_hosted_credentials_through_the_real_git_helper_preserving_native_helpers_on_unrelated_hosts() {
    let fixture = Fixture::new(FakeSource::new(&["https://git.example:8443/lab"]));
    let session = fixture.broker.session().await.unwrap();
    let joined = session.args().join(" ");
    assert!(joined.contains("credential.https://git.example:8443/lab.helper="));
    assert!(!joined.contains("credential.helper="));
    let result = fixture
        .credential(
            session.as_ref(),
            "fill",
            "protocol=https\nhost=git.example:8443\npath=lab/group/subgroup/project.git\n\n",
        )
        .await
        .unwrap();
    assert!(result.text().contains(&format!("password={TOKEN}")));
    assert!(!session.redact(&result.text()).contains(TOKEN));
    assert_eq!(
        fixture.source.asked(),
        [context("git.example:8443", "lab/group/subgroup/project.git", "")]
    );

    // A helper the user configured still answers for every other destination, and it is not
    // consulted for the account's own.
    let native = "!f() { echo username=native-user; echo password=native-helper-secret; }; f";
    let fill = |input: &'static str| {
        let mut args = git_args!["-c", format!("credential.helper={native}")];
        args.extend(session.args());
        args.extend(git_args!["credential", "fill"]);
        let mut options = RunOptions::new(fixture.path()).stdin(input);
        options.env.extend(session.env());
        let runner = fixture.plain();
        async move { runner.run(&args, options).await.unwrap().text() }
    };
    let unrelated = fill("protocol=https\nhost=other.example\npath=group/project.git\n\n").await;
    assert!(unrelated.contains("password=native-helper-secret"), "{unrelated}");
    let outside = fill("protocol=https\nhost=git.example:8443\npath=elsewhere/project.git\n\n").await;
    assert!(outside.contains("password=native-helper-secret"), "{outside}");
    assert_eq!(fixture.source.asked().len(), 1);
    let covered = fill("protocol=https\nhost=git.example:8443\npath=lab/group/project.git\n\n").await;
    assert!(covered.contains(&format!("password={TOKEN}")), "{covered}");
    assert!(!covered.contains("native"));
    session.close().await;
}

#[tokio::test]
async fn allows_a_bounded_renewal_longer_than_the_old_helper_deadline_during_real_git_credential_fill() {
    let mut source = FakeSource::github().answering(|_| {
        Ok(Some(Credential {
            username: "fixture-user".to_owned(),
            password: "gho_slow_synthetic_token".to_owned(),
        }))
    });
    source.delay = Duration::from_millis(5200);
    let fixture = Fixture::new(source);
    let session = fixture.broker.session().await.unwrap();
    let result = fixture
        .credential(
            session.as_ref(),
            "fill",
            "protocol=https\nhost=github.com\npath=example/project.git\n\n",
        )
        .await
        .unwrap();
    assert!(result.text().contains("password=gho_slow_synthetic_token"));
    session.close().await;
}

#[tokio::test]
async fn delivers_the_account_password_through_a_username_pinned_real_credential_helper() {
    let source = FakeSource::new(&["https://bitbucket.org"]).answering(|context| {
        Ok((context.username == "account-7").then(|| Credential {
            username: "x-bitbucket-api-token-auth".to_owned(),
            password: TOKEN.to_owned(),
        }))
    });
    let fixture = Fixture::new(source);
    let session = fixture.broker.session().await.unwrap();
    let url = "https://account-7@bitbucket.org/team/project.git";
    let result = fixture
        .credential(session.as_ref(), "fill", &format!("url={url}\n\n"))
        .await
        .unwrap();
    assert!(
        result.text().contains("username=x-bitbucket-api-token-auth"),
        "{}",
        result.text()
    );
    assert!(result.text().contains(&format!("password={TOKEN}")));
    assert_eq!(
        fixture.source.asked(),
        [context("bitbucket.org", "team/project.git", "account-7")]
    );
    // A user name no account answers for gets nothing, and Git is told to stop asking.
    let unknown = fixture
        .credential(
            session.as_ref(),
            "fill",
            "url=https://someone-else@bitbucket.org/team/project.git\n\n",
        )
        .await
        .unwrap_err();
    assert!(unknown.is_git_command());
    session.close().await;
}

#[cfg(unix)]
mod through_the_runner {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Escapes a path for the command of an `ext::` remote, where spaces separate arguments.
    fn ext_argument(path: &Path) -> String {
        path.to_string_lossy().replace('%', "%%").replace(' ', "% ")
    }

    /// A remote reached through a program that asks Git for the credential of
    /// `https://github.com/org/private.git` before it serves the repository, as an HTTPS transfer
    /// would. It leaves what Git answered, and the channel it saw, in the fixture directory, and
    /// repeats the answer on standard error.
    async fn remote(fixture: &Fixture) -> String {
        let root = fixture.path();
        let origin = root.join("origin.git");
        let seed = root.join("seed");
        let git = fixture.plain();
        let run = |args: Vec<String>, cwd: PathBuf| {
            let git = &git;
            async move { git.run(&args, RunOptions::new(cwd)).await.unwrap() }
        };
        run(
            git_args!["init", "--quiet", "--initial-branch=main", seed.to_string_lossy()],
            root.to_owned(),
        )
        .await;
        run(
            git_args![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial"
            ],
            seed.clone(),
        )
        .await;
        run(
            git_args![
                "clone",
                "--quiet",
                "--bare",
                seed.to_string_lossy(),
                origin.to_string_lossy()
            ],
            root.to_owned(),
        )
        .await;
        let script = root.join("ask.sh");
        std::fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n%s\\n' \"$GW_CREDENTIAL_SOCKET\" \"$GW_CREDENTIAL_NONCE\" > \"$1/session\"\n",
                "printf 'protocol=https\\nhost=github.com\\npath=org/private.git\\n\\n' |\n",
                "  git credential fill > \"$1/filled\" 2> \"$1/refused\" || { cat \"$1/refused\" >&2; exit 1; }\n",
                "cat \"$1/filled\" >&2\n",
                "exec git upload-pack \"$2\"\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!(
            "ext::sh {} {} {}",
            ext_argument(&script),
            ext_argument(root),
            ext_argument(&origin)
        )
    }

    fn list(url: &str) -> Vec<String> {
        git_args!["-c", "protocol.ext.allow=always", "ls-remote", url]
    }

    /// The socket path and the secret the remote program saw.
    fn seen_channel(root: &Path) -> (OsString, OsString) {
        let seen = std::fs::read_to_string(root.join("session")).unwrap();
        let mut lines = seen.lines();
        (
            lines.next().unwrap_or_default().into(),
            lines.next().unwrap_or_default().into(),
        )
    }

    #[tokio::test]
    async fn a_network_command_gets_the_secret_through_a_channel_that_ends_with_it_and_its_output_is_redacted() {
        let fixture = Fixture::new(FakeSource::github());
        let url = remote(&fixture).await;
        let logged = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&logged);
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(fixture.environment.clone()),
            credentials: Some(Arc::clone(&fixture.broker) as Arc<dyn CredentialBridge>),
            logger: Some(Arc::new(move |entry: &GitLogEntry| {
                log.lock().unwrap().push(entry.command.clone())
            })),
            ..GitRunnerOptions::default()
        });
        let progress = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&progress);
        let result = runner
            .run(
                &list(&url),
                RunOptions::new(fixture.path())
                    .on_stderr(Arc::new(move |value: &str| sink.lock().unwrap().push_str(value))),
            )
            .await
            .unwrap();
        assert!(result.text().contains("refs/heads/main"), "{}", result.text());

        // The secret reached Git: this is what `git credential fill` printed inside the transfer.
        let filled = std::fs::read_to_string(fixture.path().join("filled")).unwrap();
        assert!(filled.contains("username=fixture-user"), "{filled}");
        assert!(filled.contains(&format!("password={TOKEN}")), "{filled}");
        assert_eq!(fixture.source.asked(), [context("github.com", "org/private.git", "")]);
        assert_eq!(fixture.source.sessions.load(Ordering::SeqCst), 1);

        // What the transfer wrote reaches the caller with the secret replaced, live and at the end.
        assert!(result.stderr.contains("password=<redacted>"), "{}", result.stderr);
        assert!(!result.stderr.contains(TOKEN));
        let progress = progress.lock().unwrap().clone();
        assert!(progress.contains("password=<redacted>"), "{progress}");
        assert!(!progress.contains(TOKEN));
        let logged = logged.lock().unwrap().join("\n");
        assert!(logged.contains(HELPER_ARGUMENT), "{logged}");
        assert!(!logged.contains(TOKEN));
        // Nothing about the channel was written to Git's configuration.
        assert_eq!(std::fs::read_to_string(fixture.path().join("gitconfig")).unwrap(), "");
        let origin = std::fs::read_to_string(fixture.path().join("origin.git").join("config")).unwrap();
        for trace in ["[credential", "helper", HELPER_ARGUMENT, TOKEN] {
            assert!(!origin.contains(trace), "{trace}: {origin}");
        }

        // The channel ended with the command: its directory is gone, and its secret opens nothing.
        let (socket, nonce) = seen_channel(fixture.path());
        assert_eq!(nonce.len(), 64);
        let directory = PathBuf::from(&socket).parent().unwrap().to_owned();
        assert_eq!(directory.parent().unwrap(), fixture.path());
        assert!(!directory.exists());
        let expired = helper("get", &socket, &nonce, GITHUB_REQUEST).await;
        assert_eq!(expired.status, Some(0));
        assert_eq!(expired.stdout, "quit=true\n\n");
        assert_eq!(expired.stderr, "");

        // Against a channel that is open, the secret of the ended one is as wrong as any other.
        let live = fixture.broker.session().await.unwrap();
        let live_socket = variable(live.as_ref(), SOCKET_VARIABLE);
        for wrong in [nonce, OsString::from("0".repeat(64)), OsString::from("x")] {
            let refused = helper("get", &live_socket, &wrong, GITHUB_REQUEST).await;
            assert_eq!(refused.stdout, "quit=true\n\n");
            let erased = helper("erase", &live_socket, &wrong, GITHUB_REQUEST).await;
            assert_eq!(erased.stdout, "");
        }
        assert_eq!(fixture.source.asked().len(), 1);
        assert_eq!(live.failure(), None);
        // The wrong secret did not reject anything either: the right one is still answered.
        let answered = helper(
            "get",
            &live_socket,
            &variable(live.as_ref(), NONCE_VARIABLE),
            GITHUB_REQUEST,
        )
        .await;
        assert_eq!(answered.stdout, format!("username=fixture-user\npassword={TOKEN}\n\n"));
        assert_eq!(fixture.source.asked().len(), 2);
        live.close().await;
        let closed = helper(
            "get",
            &live_socket,
            &variable(live.as_ref(), NONCE_VARIABLE),
            GITHUB_REQUEST,
        )
        .await;
        assert_eq!(closed.stdout, "quit=true\n\n");
        assert_eq!(fixture.source.asked().len(), 2);
    }

    #[tokio::test]
    async fn an_account_failure_replaces_gits_authentication_error() {
        let fixture = Fixture::new(
            FakeSource::github()
                .answering(|_| Err(Error::expected(ErrorCode::HostingAuth, "Sign in to GitHub again."))),
        );
        let url = remote(&fixture).await;
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(fixture.environment.clone()),
            credentials: Some(Arc::clone(&fixture.broker) as Arc<dyn CredentialBridge>),
            ..GitRunnerOptions::default()
        });
        let error = runner
            .run(&list(&url), RunOptions::new(fixture.path()))
            .await
            .unwrap_err();
        let expected = error.as_expected().expect("the account's failure");
        assert_eq!(expected.code, ErrorCode::HostingAuth);
        assert_eq!(expected.message, "Sign in to GitHub again.");
        assert_eq!(fixture.source.asked().len(), 1);
        assert!(!fixture
            .path()
            .join("filled")
            .metadata()
            .is_ok_and(|filled| filled.len() > 0));
    }

    #[tokio::test]
    async fn without_a_connected_account_git_runs_without_a_channel() {
        let mut source = FakeSource::github();
        source.available = false;
        let fixture = Fixture::new(source);
        let url = remote(&fixture).await;
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(fixture.environment.clone()),
            credentials: Some(Arc::clone(&fixture.broker) as Arc<dyn CredentialBridge>),
            ..GitRunnerOptions::default()
        });
        let error = runner
            .run(&list(&url), RunOptions::new(fixture.path()))
            .await
            .unwrap_err();
        assert!(error.is_git_command(), "{error:?}");
        assert_eq!(seen_channel(fixture.path()), (OsString::new(), OsString::new()));
        assert_eq!(fixture.source.sessions.load(Ordering::SeqCst), 0);
        assert!(fixture.source.asked().is_empty());
    }

    #[tokio::test]
    async fn commands_that_do_not_use_the_network_get_no_channel() {
        let fixture = Fixture::new(FakeSource::github());
        let runner = GitRunner::new(GitRunnerOptions {
            environment: Some(fixture.environment.clone()),
            credentials: Some(Arc::clone(&fixture.broker) as Arc<dyn CredentialBridge>),
            ..GitRunnerOptions::default()
        });
        // Asked directly, outside a transfer, Git has no helper for the destination.
        let error = runner
            .run(
                &git_args!["credential", "fill"],
                RunOptions::new(fixture.path()).stdin(GITHUB_REQUEST),
            )
            .await
            .unwrap_err();
        assert!(error.is_git_command(), "{error:?}");
        assert_eq!(fixture.source.sessions.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn the_helper_program_does_nothing_unless_it_is_started_as_a_helper_with_a_channel() {
    let fixture = Fixture::new(FakeSource::github());
    let session = fixture.broker.session().await.unwrap();
    let socket = variable(session.as_ref(), SOCKET_VARIABLE);
    let nonce = variable(session.as_ref(), NONCE_VARIABLE);

    // Storing is never forwarded: the application's accounts are not Git's to change.
    let stored = helper("store", &socket, &nonce, GITHUB_REQUEST).await;
    assert_eq!((stored.status, stored.stdout.as_str()), (Some(0), ""));
    // Erasing prints nothing, and other protocols are not this helper's business.
    let erased = helper("erase", &socket, &nonce, GITHUB_REQUEST).await;
    assert_eq!((erased.status, erased.stdout.as_str()), (Some(0), ""));
    let plain = helper(
        "get",
        &socket,
        &nonce,
        "protocol=http\nhost=github.com\npath=org/private.git\n\n",
    )
    .await;
    assert_eq!((plain.status, plain.stdout.as_str()), (Some(0), ""));
    assert!(fixture.source.asked().is_empty());

    // Without the hidden argument the program is not a helper at all.
    let output = tokio::process::Command::new(HELPER)
        .arg("get")
        .env_clear()
        .env(SOCKET_VARIABLE, &socket)
        .env(NONCE_VARIABLE, &nonce)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());

    // Without a channel in its environment it stays silent.
    let output = tokio::process::Command::new(HELPER)
        .args([HELPER_ARGUMENT, "get"])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    session.close().await;
}
