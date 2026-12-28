//! The hosting service as Git's source of credentials, end to end: the installed Git, the helper
//! as a program of its own, the broker, and the service with its accounts.
//!
//! Nothing here leaves this machine. Accounts are verified by providers that answer from the
//! test, the keyring is one that does not exist, and the "servers" Git talks to are one TLS
//! listener on the loopback address, reached through a proxy of the test that connects nowhere
//! else. The transfer tests skip themselves, with a printed line, when OpenSSL or Git's HTTP
//! backend is not installed.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use git_workbench_core::clock::system_clock;
use git_workbench_core::error::{Error, ErrorCode, Result};
use git_workbench_core::git::credential_broker::{Credential, CredentialBroker, CredentialContext, CredentialSource};
use git_workbench_core::git::credential_helper::{NONCE_VARIABLE, SOCKET_VARIABLE};
use git_workbench_core::git::{
    CommandResult, CredentialBridge, CredentialSession, Environment, GitLogEntry, GitRun, GitRunner, GitRunnerOptions,
    RunOptions,
};
use git_workbench_core::hosting::account_store::{HostingAccount, HostingAccountStore, HostingAuthentication};
use git_workbench_core::hosting::github_oauth::{encode_oauth_tokens, GitHubOAuth, GitHubOAuthTokens};
use git_workbench_core::hosting::github_provider::{
    HostedRepositories, HostingActivityPage, HostingActivityRequest, HostingIdentity, HostingProvider,
    HostingProviderId,
};
use git_workbench_core::hosting::preferences_store::HostingPreferencesStore;
use git_workbench_core::hosting::secrets::{SecretEncryption, SecretError};
use git_workbench_core::hosting::server_provider::{BitbucketProvider, HostingProviderFactory};
use git_workbench_core::hosting::service::{
    HostingCloneProtocol, HostingCloneSelection, HostingConnectRequest, HostingLogin, HostingRepositoriesRequest,
    HostingService, HostingServiceOptions, DEFAULT_NOTIFICATION_INTERVAL,
};
use git_workbench_core::http::{HttpError, HttpRequest, HttpResponse, HttpTransport};
use git_workbench_core::ipc::OwnerId;
use git_workbench_core::shell::{OpenDialog, SaveDialog, Shell};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{crypto, ServerConfig};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

/// The helper program built from this crate.
const HELPER: &str = env!("CARGO_BIN_EXE_gw-credential-helper");
const TOKEN: &str = "synthetic_private_git_token";

/// A machine without a credential store: nothing can be saved, so nothing is.
struct NoKeyring;

#[async_trait]
impl SecretEncryption for NoKeyring {
    async fn available(&self) -> bool {
        false
    }

    async fn encrypt(&self, _value: &str) -> std::result::Result<Vec<u8>, SecretError> {
        Err(SecretError::Unavailable)
    }

    async fn decrypt(&self, _value: &[u8]) -> std::result::Result<String, SecretError> {
        Err(SecretError::Unavailable)
    }
}

/// A provider that knows one user and asks no server about them.
struct OneUser(&'static str);

#[async_trait]
impl HostingProvider for OneUser {
    fn id(&self) -> HostingProviderId {
        HostingProviderId::GitHub
    }

    async fn identity(&self, _token: &str, _cancel: &CancellationToken) -> Result<HostingIdentity> {
        Ok(HostingIdentity {
            id: "42".to_owned(),
            login: self.0.to_owned(),
        })
    }

    async fn repositories(&self, _token: &str, _page: u32, _cancel: &CancellationToken) -> Result<HostedRepositories> {
        Err(Error::unavailable("This fixture lists no repositories."))
    }

    async fn activity(
        &self,
        _token: &str,
        _request: &HostingActivityRequest,
        _repository: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        Err(Error::unavailable("This fixture has no activity."))
    }
}

type Answer = Box<dyn Fn(&HttpRequest) -> Value + Send + Sync>;

/// An HTTP transport that answers from the test, after a pause: no request leaves the process.
struct Answers {
    delay: Duration,
    answer: Answer,
}

impl Answers {
    fn new(delay: Duration, answer: impl Fn(&HttpRequest) -> Value + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            delay,
            answer: Box::new(answer),
        })
    }

    /// A network on which every exchange fails.
    fn offline() -> Arc<dyn HttpTransport> {
        struct Offline;
        #[async_trait]
        impl HttpTransport for Offline {
            async fn send(&self, _request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
                Err(HttpError::Network("This fixture has no network.".to_owned()))
            }
        }
        Arc::new(Offline)
    }
}

#[async_trait]
impl HttpTransport for Answers {
    async fn send(&self, request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
        tokio::time::sleep(self.delay).await;
        Ok(HttpResponse::new(200).with_json(&(self.answer)(&request)))
    }
}

/// An application without windows.
struct NoWindows;

#[async_trait]
impl Shell for NoWindows {
    fn emit(&self, _owner_id: OwnerId, _channel: &'static str, _payload: Value) {}

    fn main_windows(&self) -> Vec<OwnerId> {
        Vec::new()
    }

    async fn pick_paths(&self, _owner_id: OwnerId, _dialog: OpenDialog) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    async fn pick_save_path(&self, _owner_id: OwnerId, _dialog: SaveDialog) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    async fn open_external(&self, _url: &str) -> Result<()> {
        Err(Error::unavailable("This fixture has no browser."))
    }

    async fn open_path(&self, _path: &Path) -> Result<()> {
        Err(Error::unavailable("This fixture has no file manager."))
    }

    async fn read_clipboard_text(&self) -> Result<String> {
        Ok(String::new())
    }

    async fn write_clipboard_text(&self, _text: &str) -> Result<()> {
        Ok(())
    }
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn context(host: &str, path: &str, username: &str) -> CredentialContext {
    CredentialContext {
        protocol: "https".to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        username: username.to_owned(),
    }
}

fn token_request(
    provider: HostingProviderId,
    server_url: Option<&str>,
    username: Option<&str>,
) -> HostingConnectRequest {
    HostingConnectRequest {
        account_id: None,
        remember: false,
        provider,
        server_url: server_url.map(str::to_owned),
        username: username.map(str::to_owned),
        token: TOKEN.to_owned(),
    }
}

/// A temporary directory, a Git environment without the developer's configuration, proxies or
/// credential channel, and the parts of a hosting service that keeps everything in memory.
struct Profile {
    root: TempDir,
    environment: Environment,
}

impl Profile {
    fn new() -> Self {
        let root = tempfile::Builder::new().prefix("gw-hosting-e2e-").tempdir().unwrap();
        let configuration = root.path().join("global-config");
        std::fs::write(&configuration, "").unwrap();
        let mut environment = Environment::from_process();
        environment.set("GIT_CONFIG_GLOBAL", configuration.into_os_string());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        for (name, value) in [
            ("GIT_AUTHOR_NAME", "Fixture"),
            ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
            ("GIT_COMMITTER_NAME", "Fixture"),
            ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ] {
            environment.set(name, value);
        }
        for inherited in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "GIT_SSL_NO_VERIFY",
            "GIT_CURL_VERBOSE",
            "GIT_TRACE_CURL",
            // These tests may themselves be started by a Git operation that has a channel.
            SOCKET_VARIABLE,
            NONCE_VARIABLE,
        ] {
            environment.remove(inherited);
        }
        Self { root, environment }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn global_configuration(&self) -> String {
        std::fs::read_to_string(self.path().join("global-config")).unwrap()
    }

    /// A service without a keyring, whose accounts `github` and `provider_factory` verify.
    fn service(
        &self,
        github: Arc<dyn HostingProvider>,
        provider_factory: HostingProviderFactory,
        oauth: GitHubOAuth,
    ) -> HostingService {
        HostingService::new(HostingServiceOptions {
            store: HostingAccountStore::new(self.path().join("credentials.json"), Arc::new(NoKeyring)),
            github,
            provider_factory,
            oauth,
            preferences: HostingPreferencesStore::new(None),
            notification_interval: DEFAULT_NOTIFICATION_INTERVAL,
            clock: system_clock(),
            shell: Arc::new(NoWindows),
        })
    }

    /// A service whose every account is the user `login`.
    fn service_of(&self, login: &'static str) -> HostingService {
        let provider: Arc<dyn HostingProvider> = Arc::new(OneUser(login));
        let every = Arc::clone(&provider);
        self.service(
            provider,
            Arc::new(move |_, _| Ok(Arc::clone(&every))),
            GitHubOAuth::new("", Answers::offline()),
        )
    }

    fn broker(&self, source: Arc<dyn CredentialSource>) -> Arc<CredentialBroker> {
        Arc::new(CredentialBroker::new(source, HELPER).with_temporary_directory(self.path()))
    }

    /// A runner that knows nothing about the broker.
    fn plain(&self) -> GitRunner {
        GitRunner::new(GitRunnerOptions {
            environment: Some(self.environment.clone()),
            ..GitRunnerOptions::default()
        })
    }

    async fn git(&self, arguments: &[&str], cwd: &Path) -> CommandResult {
        self.plain()
            .run(&args(arguments), RunOptions::new(cwd))
            .await
            .unwrap_or_else(|error| panic!("git {arguments:?}: {error:?}"))
    }

    /// `git credential fill` as Git itself would ask during a transfer served by `session`.
    async fn fill(&self, session: &dyn CredentialSession, input: &str) -> Result<CommandResult> {
        let mut arguments = session.args();
        arguments.extend(args(&["credential", "fill"]));
        let mut options = RunOptions::new(self.path()).stdin(input);
        options.env.extend(session.env());
        self.plain().run(&arguments, options).await
    }
}

/// Everything a finished or failed command can show.
fn shown(outcome: &Result<CommandResult>) -> String {
    match outcome {
        Ok(result) => format!("{}{}", result.text(), result.stderr),
        Err(error) => format!("{error} {error:?}"),
    }
}

#[tokio::test]
async fn passes_self_hosted_credentials_through_the_real_git_helper_preserving_native_helpers_on_unrelated_hosts() {
    let profile = Profile::new();
    let service = profile.service_of("example");
    service
        .connect_token(
            1,
            token_request(
                HostingProviderId::GitLabServer,
                Some("https://git.example:8443/lab"),
                None,
            ),
        )
        .await
        .unwrap();
    let broker = profile.broker(service.git_credentials());
    let session = broker.session().await.unwrap();
    let options = session.args().join(" ");
    assert!(
        options.contains("credential.https://git.example:8443/lab.helper="),
        "{options}"
    );
    assert!(!options.contains("credential.helper="), "{options}");
    let filled = profile
        .fill(
            session.as_ref(),
            "protocol=https\nhost=git.example:8443\npath=lab/group/subgroup/project.git\n\n",
        )
        .await
        .unwrap();
    assert!(
        filled.text().contains(&format!("password={TOKEN}")),
        "{}",
        filled.text()
    );
    assert!(!session.redact(&filled.text()).contains(TOKEN));

    // Git and the helper together release nothing for a destination that is not the account's.
    for input in [
        "protocol=https\nhost=git.example:8443\npath=labs/group/project.git\n\n",
        "protocol=https\nhost=git.example:8443\npath=group/project.git\n\n",
        "protocol=https\nhost=git.example:8443\npath=lab/project.git\n\n",
        "protocol=https\nhost=git.example\npath=lab/group/project.git\n\n",
        "protocol=https\nhost=git.example:8444\npath=lab/group/project.git\n\n",
        "protocol=https\nhost=git.example.evil.test:8443\npath=lab/group/project.git\n\n",
        "protocol=http\nhost=git.example:8443\npath=lab/group/project.git\n\n",
        "protocol=https\nhost=github.com\npath=lab/group/project.git\n\n",
    ] {
        let outcome = profile.fill(session.as_ref(), input).await;
        assert!(outcome.is_err(), "{input}");
        assert!(!shown(&outcome).contains(TOKEN), "{input}");
    }
    session.close().await;
    assert!(!profile.path().join("credentials.json").exists());
    assert_eq!(profile.global_configuration(), "");
}

#[tokio::test]
async fn allows_a_bounded_oauth_renewal_longer_than_the_old_helper_deadline_during_real_git_credential_fill() {
    let profile = Profile::new();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&exchanges);
    let github = Answers::new(Duration::from_millis(5200), move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        json!({
            "access_token": "gho_slow_synthetic_token",
            "refresh_token": "ghr_slow_synthetic_token",
            "expires_in": 28_800,
            "refresh_token_expires_in": 15_897_600,
            "token_type": "bearer",
        })
    });
    let provider: Arc<dyn HostingProvider> = Arc::new(OneUser("example"));
    let every = Arc::clone(&provider);
    let service = profile.service(
        provider,
        Arc::new(move |_, _| Ok(Arc::clone(&every))),
        GitHubOAuth::new("registered_public_client", github),
    );
    let now = (system_clock())().unix_timestamp() * 1000;
    let pair = encode_oauth_tokens(&GitHubOAuthTokens {
        access_token: "gho_expired_synthetic_token".to_owned(),
        refresh_token: "ghr_previous_synthetic_token".to_owned(),
        expires_at: now - 1000,
        refresh_expires_at: now + 1_000_000,
        client_id: "registered_public_client".to_owned(),
    })
    .unwrap();
    let login = HostingLogin {
        authentication: Some(HostingAuthentication::OAuth),
        ..HostingLogin::default()
    };
    service
        .login(1, login, move |_| async move { Ok(Some(pair)) })
        .await
        .unwrap();
    let broker = profile.broker(service.git_credentials());
    let session = broker.session().await.unwrap();
    let started = Instant::now();
    let filled = profile
        .fill(
            session.as_ref(),
            "protocol=https\nhost=github.com\npath=example/project.git\n\n",
        )
        .await
        .unwrap();
    assert!(
        filled.text().contains("password=gho_slow_synthetic_token"),
        "{}",
        filled.text()
    );
    assert!(started.elapsed() >= Duration::from_millis(5200));
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    session.close().await;
    assert!(!profile.path().join("credentials.json").exists());
}

#[tokio::test]
async fn delivers_the_correct_bitbucket_git_password_through_a_username_pinned_real_credential_helper() {
    let profile = Profile::new();
    let bitbucket = Answers::new(Duration::ZERO, |request| {
        if request.url.ends_with("/user") {
            json!({ "uuid": "user-id", "nickname": "example" })
        } else if request.url.contains("/user/workspaces") {
            json!({ "values": [{ "workspace": { "slug": "team" } }] })
        } else {
            json!({ "values": [{ "uuid": "repo-id", "full_name": "team/project", "is_private": true }] })
        }
    });
    let service = profile.service(
        Arc::new(OneUser("example")),
        Arc::new(move |_, _| {
            let transport: Arc<dyn HttpTransport> = bitbucket.clone();
            Ok(
                Arc::new(BitbucketProvider::new(HostingProviderId::Bitbucket, None, transport)?)
                    as Arc<dyn HostingProvider>,
            )
        }),
        GitHubOAuth::new("", Answers::offline()),
    );
    let account: HostingAccount = service
        .connect_token(
            1,
            token_request(HostingProviderId::Bitbucket, None, Some("email@example.test")),
        )
        .await
        .unwrap()
        .unwrap();
    let repositories = service
        .list_repositories(
            1,
            HostingRepositoriesRequest {
                account_id: account.id.clone(),
                page: 1,
            },
        )
        .await
        .unwrap();
    let target = service
        .clone_target(
            1,
            &HostingCloneSelection {
                account_id: account.id.clone(),
                repository_id: repositories.repositories[0].id.clone(),
                protocol: HostingCloneProtocol::Https,
            },
        )
        .unwrap();
    assert!(!target.url.contains(TOKEN));
    let broker = profile.broker(service.git_credentials());
    let session = broker.session().await.unwrap();
    let filled = profile
        .fill(session.as_ref(), &format!("url={}\n\n", target.url))
        .await
        .unwrap();
    assert!(
        filled.text().contains("username=x-bitbucket-api-token-auth"),
        "{}",
        session.redact(&filled.text())
    );
    assert!(filled.text().contains(&format!("password={TOKEN}")));
    // The same repository under another user's name gets nothing.
    let other = profile
        .fill(
            session.as_ref(),
            "url=https://someone-else@bitbucket.org/team/project.git\n\n",
        )
        .await;
    assert!(other.is_err());
    assert!(!shown(&other).contains(TOKEN));
    service.disconnect(&account.id).await.unwrap();
    assert_eq!(
        service
            .git_credentials()
            .get(&context("bitbucket.org", "team/project.git", &account.id))
            .await
            .unwrap(),
        None
    );
    session.close().await;
}

/// The service's credential source, with a record of what Git asked it.
struct Watched {
    source: Arc<dyn CredentialSource>,
    asked: Mutex<Vec<CredentialContext>>,
}

impl Watched {
    fn asked(&self) -> Vec<CredentialContext> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl CredentialSource for Watched {
    async fn available(&self) -> bool {
        self.source.available().await
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        self.source.scopes().await
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        self.asked.lock().unwrap().push(context.clone());
        self.source.get(context).await
    }
}

struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn read_request<S: AsyncBufRead + Unpin>(stream: &mut S) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let size = usize::from_str_radix(line.trim(), 16).map_err(std::io::Error::other)?;
            let mut chunk = vec![0; size + 2];
            stream.read_exact(&mut chunk).await?;
            if size == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..size]);
        }
    } else if let Some(length) = headers.get("content-length") {
        body.resize(length.parse().map_err(std::io::Error::other)?, 0);
        stream.read_exact(&mut body).await?;
    }
    Ok(Some(Request {
        method,
        target,
        headers,
        body,
    }))
}

/// The private repository behind HTTP Basic authentication, served by Git's own HTTP backend.
struct Upstream {
    /// The directory the bare repository is in.
    root: PathBuf,
    backend: PathBuf,
    /// The path in front of the repository, as the server's users see it.
    prefix: &'static str,
    /// The only `Authorization` value the server accepts.
    expected: String,
    valid: AtomicBool,
    authenticated: AtomicUsize,
    /// Every `Authorization` value any request carried.
    presented: Mutex<Vec<String>>,
    environment: Environment,
}

impl Upstream {
    async fn serve(self: Arc<Self>, stream: TlsStream<TcpStream>) -> std::io::Result<()> {
        let mut stream = BufReader::new(stream);
        let Some(request) = read_request(&mut stream).await? else {
            return Ok(());
        };
        let presented = request.headers.get("authorization").cloned();
        if let Some(value) = &presented {
            self.presented.lock().unwrap().push(value.clone());
        }
        let (status, headers, body) =
            if !self.valid.load(Ordering::SeqCst) || presented.as_deref() != Some(self.expected.as_str()) {
                (
                    401,
                    "WWW-Authenticate: Basic realm=\"fixture\"\r\n".to_owned(),
                    b"Authentication required".to_vec(),
                )
            } else {
                self.authenticated.fetch_add(1, Ordering::SeqCst);
                self.run_backend(&request).await?
            };
        let head = format!(
            "HTTP/1.1 {status} Fixture\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.flush().await?;
        stream.shutdown().await
    }

    /// Runs `git http-backend` as a CGI program for one request.
    async fn run_backend(&self, request: &Request) -> std::io::Result<(u16, String, Vec<u8>)> {
        let (path, query) = request.target.split_once('?').unwrap_or((&request.target, ""));
        let header = |name: &str| request.headers.get(name).cloned().unwrap_or_default();
        let mut command = tokio::process::Command::new(&self.backend);
        command.env_clear();
        for (name, value) in self.environment.iter() {
            command.env(name, value);
        }
        command
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REMOTE_USER", "fixture-user")
            .env("PATH_INFO", path.replacen(&format!("/{}/", self.prefix), "/", 1))
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", &request.method)
            .env("CONTENT_TYPE", header("content-type"))
            .env("CONTENT_LENGTH", request.body.len().to_string())
            .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let mut input = child.stdin.take().expect("the backend has standard input");
        let body = request.body.clone();
        let feed = tokio::spawn(async move {
            // A backend that answers without reading everything closes its input early.
            let _ = input.write_all(&body).await;
        });
        let output = child.wait_with_output().await?;
        let _ = feed.await;
        let end = output
            .stdout
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| std::io::Error::other("the backend sent no header"))?;
        let mut status = 200;
        let mut headers = String::new();
        for line in String::from_utf8_lossy(&output.stdout[..end]).split("\r\n") {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("status") {
                status = value
                    .split_whitespace()
                    .next()
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(500);
            } else if !name.eq_ignore_ascii_case("content-length") {
                headers.push_str(&format!("{name}: {}\r\n", value.trim()));
            }
        }
        Ok((status, headers, output.stdout[end + 4..].to_vec()))
    }
}

/// An HTTP proxy that tunnels one destination, and that one to the local fixture only.
struct Proxy {
    /// The `host:port` a client may ask for.
    accepts: String,
    upstream: SocketAddr,
    /// Every request line any client sent.
    asked: Mutex<Vec<String>>,
}

impl Proxy {
    async fn tunnel(self: Arc<Self>, client: TcpStream) -> std::io::Result<()> {
        let mut client = BufReader::new(client);
        let mut line = String::new();
        client.read_line(&mut line).await?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        loop {
            let mut header = String::new();
            if client.read_line(&mut header).await? == 0 || header.trim_end().is_empty() {
                break;
            }
        }
        self.asked.lock().unwrap().push(format!("{method} {target}"));
        // The proxy connects ONLY to this local fixture, never to the destination a client names.
        if method != "CONNECT" || target != self.accepts {
            return Ok(());
        }
        let mut remote = TcpStream::connect(self.upstream).await?;
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        // Either side may go away at any time.
        let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
        Ok(())
    }
}

/// A certificate for `host`, made the way a developer would with OpenSSL.
async fn certificate(root: &Path, host: &str, test: &str) -> Option<(PathBuf, PathBuf)> {
    let (key, certificate) = (root.join("key.pem"), root.join("cert.pem"));
    let output = tokio::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1"])
        .args(["-subj", &format!("/CN={host}")])
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&certificate)
        .output()
        .await;
    match output {
        Ok(output) => {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            Some((key, certificate))
        }
        Err(_) => {
            eprintln!("skipped {test}: OpenSSL is not installed");
            None
        }
    }
}

/// Stops the fixture's servers, and with them every connection, when the test ends.
struct Servers(Vec<JoinHandle<()>>);

impl Drop for Servers {
    fn drop(&mut self) {
        for server in &self.0 {
            server.abort();
        }
    }
}

async fn authenticates_real_clone_fetch_pull_and_push_using_only_a_local_tls_fixture(
    kind: HostingProviderId,
    host: &'static str,
    prefix: &'static str,
    test: &str,
) {
    let profile = Profile::new();
    let root = profile.path().to_owned();
    let (bare, seed, checkout) = (root.join("private.git"), root.join("seed"), root.join("checkout"));
    let exec_path = profile.git(&["--exec-path"], &root).await.text();
    let backend = Path::new(exec_path.trim()).join(format!("git-http-backend{}", std::env::consts::EXE_SUFFIX));
    if !backend.is_file() {
        eprintln!("skipped {test}: Git's HTTP backend is not installed");
        return;
    }
    let Some((key, certificate)) = certificate(&root, host, test).await else {
        return;
    };

    let service = profile.service_of("fixture-user");
    let source = Arc::new(Watched {
        source: service.git_credentials(),
        asked: Mutex::new(Vec::new()),
    });
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let commands = Arc::clone(&logs);
    let runner = GitRunner::new(GitRunnerOptions {
        environment: Some(profile.environment.clone()),
        credentials: Some(profile.broker(Arc::clone(&source) as Arc<dyn CredentialSource>) as Arc<dyn CredentialBridge>),
        logger: Some(Arc::new(move |entry: &GitLogEntry| {
            commands.lock().unwrap().push(entry.command.clone())
        })),
        ..GitRunnerOptions::default()
    });
    let server_url = (kind == HostingProviderId::GitLabServer).then(|| format!("https://{host}/lab"));
    let account = service
        .connect_token(1, token_request(kind, server_url.as_deref(), None))
        .await
        .unwrap()
        .unwrap();

    let (bare_text, seed_text) = (bare.to_string_lossy(), seed.to_string_lossy());
    profile.git(&["init", "--quiet", "--bare", &bare_text], &root).await;
    profile
        .git(&["--git-dir", &bare_text, "config", "http.receivepack", "true"], &root)
        .await;
    profile.git(&["init", "--quiet", "-b", "main", &seed_text], &root).await;
    std::fs::write(seed.join("readme.txt"), "initial\n").unwrap();
    profile.git(&["add", "."], &seed).await;
    profile.git(&["commit", "--quiet", "-m", "initial"], &seed).await;
    profile.git(&["push", "--quiet", &bare_text, "main"], &seed).await;
    profile
        .git(
            &["--git-dir", &bare_text, "symbolic-ref", "HEAD", "refs/heads/main"],
            &root,
        )
        .await;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream = Arc::new(Upstream {
        root: root.clone(),
        backend,
        prefix,
        expected: format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("fixture-user:{TOKEN}"))
        ),
        valid: AtomicBool::new(true),
        authenticated: AtomicUsize::new(0),
        presented: Mutex::new(Vec::new()),
        environment: profile.environment.clone(),
    });
    let chain = vec![CertificateDer::from_pem_file(&certificate).unwrap()];
    let configuration = ServerConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, PrivateKeyDer::from_pem_file(&key).unwrap())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(configuration));
    let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy = Arc::new(Proxy {
        accepts: format!("{host}:443"),
        upstream: listener.local_addr().unwrap(),
        asked: Mutex::new(Vec::new()),
    });
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let _servers = Servers(vec![
        tokio::spawn({
            let upstream = Arc::clone(&upstream);
            async move {
                // Connections end with this task: aborting it drops them.
                let mut connections = tokio::task::JoinSet::new();
                while let Ok((stream, _)) = listener.accept().await {
                    let (acceptor, upstream) = (acceptor.clone(), Arc::clone(&upstream));
                    connections.spawn(async move {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            // A client may go away at any time.
                            let _ = upstream.serve(stream).await;
                        }
                    });
                }
            }
        }),
        tokio::spawn({
            let proxy = Arc::clone(&proxy);
            async move {
                let mut connections = tokio::task::JoinSet::new();
                while let Ok((client, _)) = proxy_listener.accept().await {
                    let proxy = Arc::clone(&proxy);
                    connections.spawn(async move {
                        let _ = proxy.tunnel(client).await;
                    });
                }
            }
        }),
    ]);

    // Certificate verification is disabled only for this synthetic TLS server, in this test's
    // argv. Should Git ever ignore the proxy, the name resolves to this machine and nowhere else.
    let through_fixture = [
        "-c".to_owned(),
        format!("http.proxy=http://127.0.0.1:{proxy_port}"),
        "-c".to_owned(),
        format!("http.curloptResolve={host}:443:127.0.0.1"),
        "-c".to_owned(),
        "http.sslVerify=false".to_owned(),
        "-c".to_owned(),
        "credential.helper=".to_owned(),
    ];
    let network = |arguments: &[&str], cwd: &Path| {
        let mut all = through_fixture.to_vec();
        all.extend(args(arguments));
        let progress = Arc::clone(&logs);
        let options = RunOptions::new(cwd).on_stderr(Arc::new(move |value: &str| {
            progress.lock().unwrap().push(value.to_owned())
        }));
        let (runner, logs) = (&runner, Arc::clone(&logs));
        async move {
            let outcome = runner.run(&all, options).await;
            logs.lock().unwrap().push(shown(&outcome));
            outcome
        }
    };
    let repository = format!("https://{host}/{prefix}/private.git");
    let listed = network(&["ls-remote", "--symref", &repository], &root).await.unwrap();
    assert!(listed.text().contains("refs/heads/main"), "{}", listed.text());
    // The transfer went through the proxy to the local fixture.
    assert!(upstream.authenticated.load(Ordering::SeqCst) >= 1);
    assert!(!proxy.asked.lock().unwrap().is_empty());

    let pinned = format!("https://fixture-user@{host}/{prefix}/private.git");
    network(&["clone", "--quiet", &pinned, &checkout.to_string_lossy()], &root)
        .await
        .unwrap();
    profile
        .git(&["commit", "--quiet", "--allow-empty", "-m", "upstream"], &seed)
        .await;
    profile.git(&["push", "--quiet", &bare_text, "main"], &seed).await;
    network(&["fetch", "--quiet", "origin"], &checkout).await.unwrap();
    assert_eq!(
        profile
            .git(&["rev-list", "--count", "HEAD..origin/main"], &checkout)
            .await
            .text()
            .trim(),
        "1"
    );
    network(&["pull", "--quiet", "--ff-only"], &checkout).await.unwrap();
    profile
        .git(&["commit", "--quiet", "--allow-empty", "-m", "from app"], &checkout)
        .await;
    network(&["push", "--quiet", "origin", "main"], &checkout)
        .await
        .unwrap();
    assert_eq!(
        profile
            .git(&["--git-dir", &bare_text, "rev-parse", "main"], &root)
            .await
            .text(),
        profile.git(&["rev-parse", "HEAD"], &checkout).await.text()
    );
    assert!(upstream.authenticated.load(Ordering::SeqCst) >= 4);
    let asked = source.asked();
    assert!(!asked.is_empty());
    assert!(asked
        .iter()
        .all(|context| context.protocol == "https" && context.host == host));
    assert!(asked.contains(&context(host, &format!("{prefix}/private.git"), "")));
    assert!(asked.contains(&context(host, &format!("{prefix}/private.git"), "fixture-user")));
    let configuration = std::fs::read_to_string(checkout.join(".git/config")).unwrap();
    assert!(
        !configuration.contains("credential") && !configuration.contains(TOKEN),
        "{configuration}"
    );
    assert_eq!(profile.global_configuration(), "");
    assert!(!logs.lock().unwrap().join("").contains(TOKEN));

    // Another user's name in the remote gets no credential, and the server is offered none.
    let transfers = upstream.authenticated.load(Ordering::SeqCst);
    let stranger = network(
        &[
            "ls-remote",
            &format!("https://someone-else@{host}/{prefix}/private.git"),
        ],
        &root,
    )
    .await
    .unwrap_err();
    assert_eq!(
        stranger.as_expected().map(|expected| expected.code),
        Some(ErrorCode::HostingAuth),
        "{stranger:?}"
    );
    if kind == HostingProviderId::GitLabServer {
        // A repository of the same host outside the account's server path gets none either.
        let before = source.asked().len();
        let outside = network(&["ls-remote", &format!("https://{host}/other/private.git")], &root).await;
        assert!(outside.is_err());
        assert!(source.asked()[before..]
            .iter()
            .all(|context| !context.path.starts_with("lab/")));
    }
    assert_eq!(upstream.authenticated.load(Ordering::SeqCst), transfers);
    // Git names the remote's user with an empty password before it asks for a credential. A
    // password was sent only as the account's own credential.
    for value in upstream.presented.lock().unwrap().iter() {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(value.strip_prefix("Basic ").expect("Basic authentication"))
            .unwrap();
        let decoded = String::from_utf8(decoded).unwrap();
        let (user, password) = decoded.split_once(':').expect("a user name and a password");
        assert!(password.is_empty() || *value == upstream.expected, "{user}");
    }

    // A credential the server stops accepting fails the transfer, and a signed-out account is
    // not asked again.
    upstream.valid.store(false, Ordering::SeqCst);
    let refused = network(&["fetch", "origin"], &checkout).await;
    assert!(
        matches!(&refused, Err(error) if error.as_expected().is_none()),
        "{}",
        shown(&refused)
    );
    service.disconnect(&account.id).await.unwrap();
    let calls = source.asked().len();
    let signed_out = network(&["fetch", "origin"], &checkout).await;
    assert!(
        matches!(&signed_out, Err(error) if error.as_expected().is_none()),
        "{}",
        shown(&signed_out)
    );
    assert_eq!(source.asked().len(), calls);
    assert!(!logs.lock().unwrap().join("").contains(TOKEN));
    // Git asked the proxy for the fixture's name and for nothing else.
    let accepted = format!("CONNECT {host}:443");
    assert!(proxy.asked.lock().unwrap().iter().all(|line| *line == accepted));
    assert!(!root.join("credentials.json").exists());
}

#[tokio::test]
async fn authenticates_real_github_clone_fetch_pull_and_push_using_only_a_local_tls_fixture() {
    authenticates_real_clone_fetch_pull_and_push_using_only_a_local_tls_fixture(
        HostingProviderId::GitHub,
        "github.com",
        "org",
        "authenticates_real_github_clone_fetch_pull_and_push_using_only_a_local_tls_fixture",
    )
    .await;
}

#[tokio::test]
async fn authenticates_real_gitlab_server_clone_fetch_pull_and_push_using_only_a_local_tls_fixture() {
    authenticates_real_clone_fetch_pull_and_push_using_only_a_local_tls_fixture(
        HostingProviderId::GitLabServer,
        "git.example",
        "lab/org",
        "authenticates_real_gitlab_server_clone_fetch_pull_and_push_using_only_a_local_tls_fixture",
    )
    .await;
}
