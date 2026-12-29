//! Application-managed credentials for network Git commands.
//!
//! For one Git invocation the broker opens a private channel: a socket in a directory only this
//! user can enter (a named pipe on Windows) and a random secret. Git is pointed at the application
//! executable as its credential helper for the hosts the connected accounts cover; the helper asks
//! over the channel and the answer comes from a [`CredentialSource`]. Neither argv, environment
//! nor temporary files contain a token.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::credential_helper::{HELPER_ARGUMENT, IDLE_TIMEOUT, MAX_MESSAGE_UNITS, NONCE_VARIABLE, SOCKET_VARIABLE};
use super::credentials::{CredentialBridge, CredentialSession};
use crate::error::{BackendError, Error, Result};
use crate::ipc::validate::{check, max_len, Validate, Validation};
use crate::text::utf16_len;

/// Connections one channel serves at the same time.
const MAX_CONNECTIONS: usize = 32;
/// Destinations one channel remembers as rejected. Beyond that it stops answering altogether.
const MAX_REJECTED: usize = 1024;
/// The answer that carries no credential.
const NO_CREDENTIAL: &str = "null\n";
/// Darwin's sockaddr_un has 104 bytes including NUL (Linux allows 108).
const MAX_SOCKET_PATH_BYTES: usize = 104;

/// What Git wants a credential for: `credentialContextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialContext {
    /// Always `https`.
    pub protocol: String,
    /// The host, with its port when the URL names one.
    pub host: String,
    /// The repository path, without a leading slash.
    pub path: String,
    /// The user name the remote URL pins, or empty.
    pub username: String,
}

fn pattern(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a valid built-in pattern"))
}

impl Validate for CredentialContext {
    fn validate(&self) -> Validation {
        static HOST: OnceLock<Regex> = OnceLock::new();
        static PATH: OnceLock<Regex> = OnceLock::new();
        static USERNAME: OnceLock<Regex> = OnceLock::new();
        check(self.protocol == "https", "protocol")?;
        max_len(&self.host, 260, "host")?;
        check(
            pattern(&HOST, r"^(?:[A-Za-z0-9.-]+|\[[A-Fa-f0-9:]+\])(?::[0-9]{1,5})?$").is_match(&self.host),
            "host",
        )?;
        max_len(&self.path, 512, "path")?;
        check(
            pattern(&PATH, r"^[A-Za-z0-9_~.-]+(?:/[A-Za-z0-9_~.-]+)+/?$").is_match(&self.path),
            "path",
        )?;
        check(self.path.split('/').all(|part| part != "." && part != ".."), "path")?;
        max_len(&self.username, 100, "username")?;
        check(
            pattern(&USERNAME, r"^[A-Za-z0-9_.-]*$").is_match(&self.username),
            "username",
        )
    }
}

impl CredentialContext {
    /// Whether this is a well-formed HTTPS repository destination.
    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }
}

/// A user name and the secret that goes with it.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Credential {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credential")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Where credentials come from: the accounts the user connected.
#[async_trait]
pub trait CredentialSource: Send + Sync {
    /// Whether any account could answer. When none can, Git runs without a channel.
    async fn available(&self) -> bool;

    /// The URL prefixes (`https://host[:port][/path]`) Git asks this source about. Destinations
    /// outside them keep the user's own credential helpers.
    async fn scopes(&self) -> Result<Vec<String>> {
        Ok(vec!["https://github.com".to_owned()])
    }

    /// The credential for `context`, or `None` when no account covers it. An expected failure is
    /// reported to the user in place of Git's own authentication error.
    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>>;
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    #[default]
    Get,
    Reject,
}

/// One line from the helper.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    nonce: String,
    context: CredentialContext,
    #[serde(default)]
    action: Action,
}

fn malformed() -> Error {
    Error::internal("The credential request was not valid.")
}

/// Compares without stopping at the first difference.
fn same_secret(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// The key of the destination when one of `scopes` covers it.
fn covered(scopes: &[String], context: &CredentialContext) -> Result<Option<String>> {
    let destination = Url::parse(&format!("https://{}/{}", context.host, context.path)).map_err(Error::other)?;
    let origin = destination.origin().ascii_serialization();
    for scope in scopes {
        let server = Url::parse(scope).map_err(Error::other)?;
        let base = server.path().strip_suffix('/').unwrap_or(server.path());
        if origin == server.origin().ascii_serialization() && destination.path().starts_with(&format!("{base}/")) {
            return Ok(Some(format!("{origin}{}", destination.path())));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct Ledger {
    /// Every secret handed out, in the order it was first handed out. None of them is empty.
    secrets: Vec<String>,
    /// Destinations whose credential Git reported as refused.
    rejected: HashSet<String>,
    /// A failure while answering: the first expected one, or else the most recent one.
    failure: Option<Error>,
}

impl Ledger {
    /// Marks `secret` for redaction. An empty string is not a secret: it occurs between any two
    /// characters, so replacing it would put the marker throughout the output.
    fn remember(&mut self, secret: String) {
        if !secret.is_empty() && !self.secrets.contains(&secret) {
            self.secrets.push(secret);
        }
    }

    /// Records a failure met while answering. The first expected failure carries the account's
    /// own message for the user and stays; any other failure is recorded only while no expected
    /// one is.
    fn fail(&mut self, error: Error) {
        let expected = self
            .failure
            .as_ref()
            .is_some_and(|failure| failure.as_expected().is_some());
        if !expected {
            self.failure = Some(error);
        }
    }
}

/// The state the connections of one channel share.
struct Channel {
    source: Arc<dyn CredentialSource>,
    scopes: Vec<String>,
    nonce: String,
    closing: CancellationToken,
    ledger: Mutex<Ledger>,
}

impl Channel {
    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The line that answers `input`, or `None` when the channel closed or the wait became too
    /// long and nothing may be said any more.
    async fn respond(&self, input: &str) -> Result<Option<String>> {
        let request: Request = serde_json::from_str(input).map_err(|_| malformed())?;
        if !same_secret(&request.nonce, &self.nonce) || !request.context.is_valid() {
            return Err(malformed());
        }
        let Some(scope) = covered(&self.scopes, &request.context)? else {
            return Ok(Some(NO_CREDENTIAL.to_owned()));
        };
        if request.action == Action::Reject {
            let mut ledger = self.ledger();
            if ledger.rejected.len() < MAX_REJECTED {
                ledger.rejected.insert(scope);
            }
            return Ok(Some(NO_CREDENTIAL.to_owned()));
        }
        let refused = |ledger: &Ledger| ledger.rejected.len() >= MAX_REJECTED || ledger.rejected.contains(&scope);
        // Older Git LFS repeats fill after erase. Do not keep returning the same refused credential.
        if refused(&self.ledger()) {
            return Ok(Some(NO_CREDENTIAL.to_owned()));
        }
        // The lookup may renew a token. It runs to its end even when nobody waits for it any more.
        let lookup = tokio::spawn({
            let source = Arc::clone(&self.source);
            let context = request.context;
            async move { source.get(&context).await }
        });
        let credential = tokio::select! {
            biased;
            () = self.closing.cancelled() => return Ok(None),
            () = tokio::time::sleep(IDLE_TIMEOUT) => return Ok(None),
            found = lookup => found.map_err(|_| Error::internal("The credential source stopped before answering."))??,
        };
        if self.closing.is_cancelled() {
            return Ok(None);
        }
        let mut ledger = self.ledger();
        if refused(&ledger) {
            return Ok(Some(NO_CREDENTIAL.to_owned()));
        }
        if let Some(credential) = &credential {
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", credential.username, credential.password));
            ledger.remember(credential.password.clone());
            ledger.remember(basic);
        }
        Ok(Some(format!("{}\n", serde_json::to_string(&credential)?)))
    }
}

/// The request line, or `None` when the peer sent too much, went silent or left.
async fn receive<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut input = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = timeout(IDLE_TIMEOUT, stream.read(&mut chunk)).await.ok()?.ok()?;
        if read == 0 {
            return None;
        }
        input.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&input);
        if utf16_len(&text) > MAX_MESSAGE_UNITS {
            return None;
        }
        if text.contains('\n') {
            return Some(text.into_owned());
        }
    }
}

/// Serves one helper connection: one request, one answer.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(channel: Arc<Channel>, mut stream: S) {
    let Some(input) = receive(&mut stream).await else {
        return;
    };
    let mut ignored = [0_u8; 256];
    let reply = {
        let answer = channel.respond(&input);
        tokio::pin!(answer);
        loop {
            tokio::select! {
                biased;
                reply = &mut answer => break reply,
                read = stream.read(&mut ignored) => match read {
                    // Anything after the request line is ignored.
                    Ok(count) if count > 0 => {}
                    // The helper left. Its answer would reach nobody.
                    _ => return,
                },
            }
        }
    };
    let reply = match reply {
        Ok(Some(reply)) => reply,
        Ok(None) => return,
        Err(error) => {
            channel.ledger().fail(error);
            NO_CREDENTIAL.to_owned()
        }
    };
    let sent = timeout(IDLE_TIMEOUT, async {
        stream.write_all(reply.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        return;
    }
    // The answer has arrived once the helper has read it and closed its end.
    while let Ok(Ok(count)) = timeout(IDLE_TIMEOUT, stream.read(&mut ignored)).await {
        if count == 0 {
            break;
        }
    }
}

/// The connections of a channel that are being served.
struct Connections {
    channel: Arc<Channel>,
    serving: JoinSet<()>,
    slots: Arc<Semaphore>,
}

impl Connections {
    fn new(channel: Arc<Channel>) -> Self {
        Self {
            channel,
            serving: JoinSet::new(),
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        }
    }

    /// Serves `stream`, or drops it when the channel already serves as many as it may.
    fn admit<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(&mut self, stream: S) {
        let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
            return;
        };
        let channel = Arc::clone(&self.channel);
        self.serving.spawn(async move {
            let _slot = slot;
            serve(channel, stream).await;
        });
    }

    /// Forgets connections that have ended.
    async fn reap(&mut self) {
        if self.serving.join_next().await.is_none() {
            std::future::pending::<()>().await;
        }
    }

    async fn shut_down(mut self) {
        self.serving.shutdown().await;
    }
}

/// How long the listener rests after the operating system refused a connection.
const ACCEPT_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg(unix)]
async fn accept(listener: tokio::net::UnixListener, channel: Arc<Channel>) {
    let closing = channel.closing.clone();
    let mut connections = Connections::new(channel);
    loop {
        tokio::select! {
            biased;
            () = closing.cancelled() => break,
            () = connections.reap() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => connections.admit(stream),
                Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
            },
        }
    }
    connections.shut_down().await;
}

#[cfg(unix)]
fn listen(directory: &Path, channel: Arc<Channel>) -> std::io::Result<(OsString, JoinHandle<()>)> {
    let address = directory.join("socket");
    let listener = tokio::net::UnixListener::bind(&address)?;
    Ok((address.into_os_string(), tokio::spawn(accept(listener, channel))))
}

/// A new name for the pipe of one channel. Every local user can list pipe names, so the name is
/// random on its own and tells nothing about the secret that authenticates a request.
#[cfg(any(windows, test))]
fn pipe_address() -> String {
    let mut name = [0_u8; 16];
    rand::fill(&mut name);
    format!(r"\\.\pipe\gw-credentials-{}", hex::encode(name))
}

#[cfg(windows)]
async fn accept(mut server: tokio::net::windows::named_pipe::NamedPipeServer, address: String, channel: Arc<Channel>) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let closing = channel.closing.clone();
    let mut connections = Connections::new(channel);
    loop {
        tokio::select! {
            biased;
            () = closing.cancelled() => break,
            () = connections.reap() => {}
            connected = server.connect() => {
                // The next instance exists before this one is handed over, so the name never
                // disappears between two helpers.
                let next = match ServerOptions::new().reject_remote_clients(true).create(&address) {
                    Ok(next) => next,
                    Err(_) => {
                        tokio::time::sleep(ACCEPT_RETRY).await;
                        continue;
                    }
                };
                let stream = std::mem::replace(&mut server, next);
                if connected.is_ok() {
                    connections.admit(stream);
                }
            }
        }
    }
    connections.shut_down().await;
}

#[cfg(windows)]
fn listen(_directory: &Path, channel: Arc<Channel>) -> std::io::Result<(OsString, JoinHandle<()>)> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let address = pipe_address();
    // The name must be new, so no other program is already listening under it, and only programs
    // on this computer may connect.
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&address)?;
    Ok((address.clone().into(), tokio::spawn(accept(server, address, channel))))
}

#[cfg(not(any(unix, windows)))]
fn listen(_directory: &Path, _channel: Arc<Channel>) -> std::io::Result<(OsString, JoinHandle<()>)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "The credential channel is not available on this platform.",
    ))
}

/// The directory the private socket directory is created in. `TMPDIR` can exceed the limit of a
/// socket address, especially beneath a repository or a macOS runner profile.
fn socket_parent(temporary: &Path) -> PathBuf {
    let template = temporary.join("gw-credentials-XXXXXX").join("socket");
    if !cfg!(windows) && template.as_os_str().len() >= MAX_SOCKET_PATH_BYTES {
        PathBuf::from("/tmp")
    } else {
        temporary.to_owned()
    }
}

/// A new directory that only this user can enter.
fn private_directory(parent: &Path) -> std::io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("gw-credentials-").rand_bytes(6);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Opens a credential channel for each network Git command.
pub struct CredentialBroker {
    source: Arc<dyn CredentialSource>,
    executable: PathBuf,
    temporary: Option<PathBuf>,
}

impl CredentialBroker {
    /// `executable` is the application executable, which serves as Git's credential helper when
    /// it is started with [`HELPER_ARGUMENT`].
    pub fn new(source: Arc<dyn CredentialSource>, executable: impl Into<PathBuf>) -> Self {
        Self {
            source,
            executable: executable.into(),
            temporary: None,
        }
    }

    /// Creates the private socket directories in `directory` instead of the system's temporary
    /// directory.
    pub fn with_temporary_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.temporary = Some(directory.into());
        self
    }

    /// Opens a channel. The caller closes it when the Git process it serves has ended.
    pub async fn session(&self) -> Result<Arc<BrokerSession>> {
        let scopes = self.source.scopes().await?;
        let temporary = self.temporary.clone().unwrap_or_else(std::env::temp_dir);
        let directory = private_directory(&socket_parent(&temporary))?;
        let mut secret = [0_u8; 32];
        rand::fill(&mut secret);
        let channel = Arc::new(Channel {
            source: Arc::clone(&self.source),
            scopes,
            nonce: hex::encode(secret),
            closing: CancellationToken::new(),
            ledger: Mutex::new(Ledger::default()),
        });
        let (address, server) = listen(directory.path(), Arc::clone(&channel))?;
        let helper = format!("!{} {HELPER_ARGUMENT}", quote(&self.executable.to_string_lossy()));
        let args = channel
            .scopes
            .iter()
            .flat_map(|scope| {
                [
                    "-c".to_owned(),
                    format!("credential.{scope}.helper="),
                    "-c".to_owned(),
                    format!("credential.{scope}.helper={helper}"),
                    "-c".to_owned(),
                    format!("credential.{scope}.useHttpPath=true"),
                    "-c".to_owned(),
                    format!("credential.{scope}.username="),
                    // Do not follow a redirect with account credentials, including same-host path redirects.
                    "-c".to_owned(),
                    format!("http.{scope}.followRedirects=false"),
                ]
            })
            .collect();
        Ok(Arc::new(BrokerSession {
            channel,
            args,
            address,
            server: Mutex::new(Some(server)),
            directory: Mutex::new(Some(directory)),
        }))
    }
}

#[async_trait]
impl CredentialBridge for CredentialBroker {
    async fn available(&self) -> bool {
        self.source.available().await
    }

    async fn open(&self) -> Result<Arc<dyn CredentialSession>> {
        Ok(self.session().await?)
    }
}

/// One open channel.
///
/// Closing it stops the listener and removes the socket directory. The secrets it handed out stay
/// known for redaction until the session is dropped, because the output of the command it served
/// is redacted after the channel has been closed. The runner drops it right after that.
pub struct BrokerSession {
    channel: Arc<Channel>,
    args: Vec<String>,
    address: OsString,
    server: Mutex<Option<JoinHandle<()>>>,
    directory: Mutex<Option<TempDir>>,
}

#[async_trait]
impl CredentialSession for BrokerSession {
    fn args(&self) -> Vec<String> {
        self.args.clone()
    }

    fn env(&self) -> Vec<(String, OsString)> {
        vec![
            (SOCKET_VARIABLE.to_owned(), self.address.clone()),
            (NONCE_VARIABLE.to_owned(), self.channel.nonce.clone().into()),
        ]
    }

    fn redact(&self, value: &str) -> String {
        let mut result = value.to_owned();
        for secret in &self.channel.ledger().secrets {
            result = result.replace(secret.as_str(), "<redacted>");
        }
        result
    }

    fn retain(&self, value: &str) -> usize {
        let mut length = 0;
        for secret in &self.channel.ledger().secrets {
            let longest = value.len().min(secret.len().saturating_sub(1));
            let prefix = (length + 1..=longest)
                .rev()
                .find(|size| secret.is_char_boundary(*size) && value.ends_with(&secret[..*size]));
            if let Some(size) = prefix {
                length = size;
            }
        }
        length
    }

    fn failure(&self) -> Option<BackendError> {
        self.channel
            .ledger()
            .failure
            .as_ref()
            .and_then(Error::as_expected)
            .cloned()
    }

    async fn close(&self) {
        self.channel.closing.cancel();
        let server = self.server.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(server) = server {
            let _ = server.await;
        }
        let directory = self.directory.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(directory) = directory {
            let _ = directory.close();
        }
        self.channel.ledger().rejected.clear();
    }
}

impl Drop for BrokerSession {
    fn drop(&mut self) {
        // A session that was never closed still stops listening; its directory goes with it.
        self.channel.closing.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::io::DuplexStream;

    use super::*;
    use crate::error::ErrorCode;
    use crate::git::credentials::CredentialProgress;

    const TOKEN: &str = "synthetic_private_git_token";
    const NONCE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    type Lookup = Box<dyn Fn(&CredentialContext) -> Result<Option<Credential>> + Send + Sync>;

    /// A source that records what it was asked and answers through a closure, after a delay.
    struct FakeSource {
        scopes: Vec<String>,
        delay: Duration,
        asked: Mutex<Vec<CredentialContext>>,
        finished: AtomicUsize,
        lookup: Lookup,
    }

    impl FakeSource {
        fn new(scopes: &[&str]) -> Self {
            Self {
                scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
                delay: Duration::ZERO,
                asked: Mutex::new(Vec::new()),
                finished: AtomicUsize::new(0),
                lookup: Box::new(|_| Ok(Some(credential()))),
            }
        }

        fn answering(
            mut self,
            lookup: impl Fn(&CredentialContext) -> Result<Option<Credential>> + Send + Sync + 'static,
        ) -> Self {
            self.lookup = Box::new(lookup);
            self
        }

        fn after(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn asked(&self) -> Vec<CredentialContext> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CredentialSource for FakeSource {
        async fn available(&self) -> bool {
            true
        }

        async fn scopes(&self) -> Result<Vec<String>> {
            Ok(self.scopes.clone())
        }

        async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
            self.asked.lock().unwrap().push(context.clone());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.finished.fetch_add(1, Ordering::SeqCst);
            (self.lookup)(context)
        }
    }

    fn credential() -> Credential {
        Credential {
            username: "fixture-user".to_owned(),
            password: TOKEN.to_owned(),
        }
    }

    fn context(host: &str, path: &str) -> CredentialContext {
        CredentialContext {
            protocol: "https".to_owned(),
            host: host.to_owned(),
            path: path.to_owned(),
            username: String::new(),
        }
    }

    fn channel(source: FakeSource) -> (Arc<FakeSource>, Arc<Channel>) {
        let source = Arc::new(source);
        let channel = Arc::new(Channel {
            source: Arc::clone(&source) as Arc<dyn CredentialSource>,
            scopes: source.scopes.clone(),
            nonce: NONCE.to_owned(),
            closing: CancellationToken::new(),
            ledger: Mutex::new(Ledger::default()),
        });
        (source, channel)
    }

    /// The session interface over a channel that has no listener.
    fn session_over(channel: &Arc<Channel>) -> BrokerSession {
        BrokerSession {
            channel: Arc::clone(channel),
            args: Vec::new(),
            address: OsString::new(),
            server: Mutex::new(None),
            directory: Mutex::new(None),
        }
    }

    fn request(context: &CredentialContext, action: Option<&str>) -> String {
        let mut request = serde_json::json!({ "nonce": NONCE, "context": context });
        if let Some(action) = action {
            request["action"] = action.into();
        }
        format!("{request}\n")
    }

    /// Sends `input` over a new connection and returns everything the channel answers.
    async fn exchange(channel: &Arc<Channel>, input: &str) -> String {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(serve(Arc::clone(channel), server));
        client.write_all(input.as_bytes()).await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        drop(client);
        serving.await.unwrap();
        answer
    }

    fn secrets(channel: &Channel) -> Vec<String> {
        channel.ledger().secrets.clone()
    }

    #[test]
    fn contexts_are_https_repository_destinations() {
        for (host, path, username) in [
            ("github.com", "org/private.git", ""),
            ("git.example:8443", "lab/group/subgroup/project.git", "fixture_user"),
            ("GitHub.com", "org/private.git/", "a.b-c"),
            ("[2001:db8::1]:443", "org/private", ""),
            ("127.0.0.1:65535", "~user/repo_1.git", ""),
        ] {
            let mut valid = context(host, path);
            valid.username = username.to_owned();
            assert!(valid.is_valid(), "{valid:?}");
        }
        let long = "a".repeat(261);
        let deep = format!("org/{}", "p".repeat(509));
        let name = "u".repeat(101);
        for (protocol, host, path, username) in [
            ("http", "github.com", "org/private.git", ""),
            ("ssh", "github.com", "org/private.git", ""),
            ("https", "", "org/private.git", ""),
            ("https", "evil.example/x", "org/private.git", ""),
            ("https", "user@github.com", "org/private.git", ""),
            ("https", "github.com:", "org/private.git", ""),
            ("https", "github.com:123456", "org/private.git", ""),
            ("https", "[::1", "org/private.git", ""),
            ("https", "[fe80::1%eth0]", "org/private.git", ""),
            ("https", "github.com\n", "org/private.git", ""),
            ("https", long.as_str(), "org/private.git", ""),
            ("https", "github.com", "", ""),
            ("https", "github.com", "private.git", ""),
            ("https", "github.com", "/org/private.git", ""),
            ("https", "github.com", "org//private.git", ""),
            ("https", "github.com", "org/../private.git", ""),
            ("https", "github.com", "./org/private.git", ""),
            ("https", "github.com", "org/private.git?x=1", ""),
            ("https", "github.com", "org/private.git\n", ""),
            ("https", "github.com", "org/pri vate.git", ""),
            ("https", "github.com", "org/é.git", ""),
            ("https", "github.com", deep.as_str(), ""),
            ("https", "github.com", "org/private.git", "user name"),
            ("https", "github.com", "org/private.git", "user:secret"),
            ("https", "github.com", "org/private.git", "user@host"),
            ("https", "github.com", "org/private.git", name.as_str()),
        ] {
            let invalid = CredentialContext {
                protocol: protocol.to_owned(),
                host: host.to_owned(),
                path: path.to_owned(),
                username: username.to_owned(),
            };
            assert!(!invalid.is_valid(), "{invalid:?}");
        }
        // The bounds themselves are allowed.
        assert!(context(&"a".repeat(260), &format!("org/{}", "p".repeat(508))).is_valid());
        let parsed: std::result::Result<CredentialContext, _> = serde_json::from_value(serde_json::json!({
            "protocol": "https", "host": "github.com", "path": "org/private.git", "username": "", "password": "x",
        }));
        assert!(parsed.is_err(), "unknown members are refused");
        let parsed: std::result::Result<CredentialContext, _> = serde_json::from_value(
            serde_json::json!({ "protocol": "https", "path": "org/private.git", "username": "" }),
        );
        assert!(parsed.is_err(), "the host is required");
    }

    #[test]
    fn a_credential_does_not_print_its_secret() {
        let shown = format!("{:?}", credential());
        assert!(shown.contains("fixture-user"));
        assert!(!shown.contains(TOKEN));
        assert_eq!(
            serde_json::to_string(&credential()).unwrap(),
            format!(r#"{{"username":"fixture-user","password":"{TOKEN}"}}"#)
        );
    }

    #[test]
    fn destinations_are_matched_against_scopes_by_origin_and_path_prefix() {
        let scopes = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect::<Vec<_>>();
        let github = scopes(&["https://github.com"]);
        assert_eq!(
            covered(&github, &context("github.com", "org/private.git"))
                .unwrap()
                .as_deref(),
            Some("https://github.com/org/private.git")
        );
        // Host names compare without case; the default port is the same origin.
        assert_eq!(
            covered(&github, &context("GitHub.com:443", "org/private.git"))
                .unwrap()
                .as_deref(),
            Some("https://github.com/org/private.git")
        );
        assert_eq!(
            covered(&github, &context("github.com:8443", "org/private.git")).unwrap(),
            None
        );
        assert_eq!(
            covered(&github, &context("github.com.evil.example", "org/private.git")).unwrap(),
            None
        );
        assert_eq!(
            covered(&github, &context("evil.example", "github.com/private.git")).unwrap(),
            None
        );

        let lab = scopes(&["https://other.example", "https://git.example:8443/lab/"]);
        assert_eq!(
            covered(&lab, &context("git.example:8443", "lab/group/project.git"))
                .unwrap()
                .as_deref(),
            Some("https://git.example:8443/lab/group/project.git")
        );
        assert_eq!(
            covered(&lab, &context("git.example:8443", "laboratory/project.git")).unwrap(),
            None
        );
        assert_eq!(
            covered(&lab, &context("git.example:8443", "other/lab/project.git")).unwrap(),
            None
        );
        assert_eq!(
            covered(&lab, &context("git.example", "lab/group/project.git")).unwrap(),
            None
        );
        assert_eq!(
            covered(&scopes(&[]), &context("github.com", "org/private.git")).unwrap(),
            None
        );
        // A destination or a scope that is not a URL is a failure, not a silent mismatch.
        assert!(covered(&github, &context("github.com:99999", "org/private.git")).is_err());
        assert!(covered(&scopes(&["not a url"]), &context("github.com", "org/private.git")).is_err());
    }

    #[tokio::test]
    async fn answers_the_holder_of_the_secret_for_covered_destinations_only() {
        let (source, channel) = channel(FakeSource::new(&["https://github.com"]));
        let wanted = context("github.com", "org/private.git");
        assert_eq!(
            exchange(&channel, &request(&wanted, None)).await,
            format!("{{\"username\":\"fixture-user\",\"password\":\"{TOKEN}\"}}\n")
        );
        assert_eq!(source.asked(), std::slice::from_ref(&wanted));
        assert_eq!(
            secrets(&channel),
            [
                TOKEN.to_owned(),
                "Zml4dHVyZS11c2VyOnN5bnRoZXRpY19wcml2YXRlX2dpdF90b2tlbg==".to_owned()
            ]
        );
        assert!(channel.ledger().failure.is_none());
        // An explicit `get` is the same request, and the same secrets are recorded once.
        exchange(&channel, &request(&wanted, Some("get"))).await;
        assert_eq!(secrets(&channel).len(), 2);
        assert_eq!(source.asked().len(), 2);

        // Another origin is not this channel's business: no credential and no failure.
        assert_eq!(
            exchange(&channel, &request(&context("evil.example", "org/private.git"), None)).await,
            NO_CREDENTIAL
        );
        assert!(channel.ledger().failure.is_none());

        // Everything else is refused before the source hears of it.
        let mut plain = wanted.clone();
        plain.protocol = "http".to_owned();
        let wrong_secret = request(&wanted, None).replace(NONCE, &"f".repeat(64));
        let extra = request(&wanted, None).replacen('{', "{\"extra\":1,", 1);
        for hostile in [
            request(&plain, None),
            request(&context("evil.example/x", "org/private.git"), None),
            request(&context("github.com", "org/../private.git"), None),
            request(&wanted, Some("store")),
            wrong_secret,
            extra.clone(),
            format!("{}{{}}\n", request(&wanted, None)),
            "{}\n".to_owned(),
            "null\n".to_owned(),
            "not json\n".to_owned(),
            "\n".to_owned(),
        ] {
            channel.ledger().failure = None;
            assert_eq!(exchange(&channel, &hostile).await, NO_CREDENTIAL, "{hostile}");
            assert!(channel.ledger().failure.is_some(), "{hostile}");
        }
        assert!(extra.contains("\"extra\":1"));
        assert_eq!(source.asked().len(), 2);
        // None of those is a failure the user is told about.
        let session = session_over(&channel);
        assert_eq!(session.failure(), None);
    }

    #[tokio::test]
    async fn a_rejected_destination_is_not_answered_again() {
        let (source, channel) = channel(FakeSource::new(&["https://github.com"]));
        let private = context("github.com", "org/private.git");
        let other = context("github.com", "org/other.git");
        assert_ne!(exchange(&channel, &request(&private, None)).await, NO_CREDENTIAL);
        assert_eq!(
            exchange(&channel, &request(&private, Some("reject"))).await,
            NO_CREDENTIAL
        );
        assert_eq!(exchange(&channel, &request(&private, None)).await, NO_CREDENTIAL);
        assert_eq!(source.asked().len(), 1);
        // The same destination written differently is still the rejected one.
        assert_eq!(
            exchange(&channel, &request(&context("GITHUB.com:443", "org/private.git"), None)).await,
            NO_CREDENTIAL
        );
        assert_ne!(exchange(&channel, &request(&other, None)).await, NO_CREDENTIAL);
        assert_eq!(source.asked().len(), 2);
        // Rejecting a destination outside the scopes records nothing.
        exchange(
            &channel,
            &request(&context("evil.example", "org/private.git"), Some("reject")),
        )
        .await;
        assert_eq!(channel.ledger().rejected.len(), 1);

        // Once the list of rejections is full nothing is answered any more.
        {
            let mut ledger = channel.ledger();
            for index in ledger.rejected.len()..MAX_REJECTED {
                ledger.rejected.insert(format!("https://github.com/org/{index}.git"));
            }
        }
        assert_eq!(exchange(&channel, &request(&other, None)).await, NO_CREDENTIAL);
        exchange(&channel, &request(&other, Some("reject"))).await;
        assert_eq!(channel.ledger().rejected.len(), MAX_REJECTED);
        assert_eq!(source.asked().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejection_that_arrives_during_a_lookup_withholds_its_result() {
        let (source, channel) = channel(FakeSource::new(&["https://github.com"]).after(Duration::from_secs(2)));
        let private = context("github.com", "org/private.git");
        let pending = tokio::spawn({
            let (channel, input) = (Arc::clone(&channel), request(&private, None));
            async move { exchange(&channel, &input).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            exchange(&channel, &request(&private, Some("reject"))).await,
            NO_CREDENTIAL
        );
        assert_eq!(pending.await.unwrap(), NO_CREDENTIAL);
        assert_eq!(source.asked().len(), 1);
        assert!(secrets(&channel).is_empty());
    }

    /// A source whose accounts fail in the ways the cases need.
    fn failing() -> FakeSource {
        FakeSource::new(&["https://github.com"]).answering(|context| match context.path.as_str() {
            "org/revoked.git" => Err(Error::expected(ErrorCode::HostingAuth, "Sign in again.")),
            "org/limited.git" => Err(Error::expected(ErrorCode::HostingRateLimit, "Try again later.")),
            "org/broken.git" => Err(Error::internal("The account store is damaged.")),
            _ => Ok(None),
        })
    }

    #[tokio::test]
    async fn the_first_expected_failure_of_the_source_stays_the_failure_of_the_session() {
        let (_, channel) = channel(failing());
        let session = session_over(&channel);
        let ask = |path: &'static str| {
            let channel = Arc::clone(&channel);
            async move { exchange(&channel, &request(&context("github.com", path), None)).await }
        };
        // No account covers the destination: an answer without a credential, and no failure.
        assert_eq!(ask("org/unknown.git").await, NO_CREDENTIAL);
        assert_eq!(session.failure(), None);
        assert!(secrets(&channel).is_empty());

        assert_eq!(ask("org/revoked.git").await, NO_CREDENTIAL);
        let failure = session.failure().expect("the expected failure");
        assert_eq!(failure.code, ErrorCode::HostingAuth);
        assert_eq!(failure.message, "Sign in again.");

        // Nothing that fails afterwards takes the account's message away: neither a failure the
        // user is not told about, nor a malformed request, nor another expected failure.
        assert_eq!(ask("org/broken.git").await, NO_CREDENTIAL);
        assert_eq!(session.failure(), Some(failure.clone()));
        assert_eq!(exchange(&channel, "not json\n").await, NO_CREDENTIAL);
        let wrong_secret = request(&context("github.com", "org/private.git"), None).replace(NONCE, &"f".repeat(64));
        assert_eq!(exchange(&channel, &wrong_secret).await, NO_CREDENTIAL);
        assert_eq!(session.failure(), Some(failure.clone()));
        assert_eq!(ask("org/limited.git").await, NO_CREDENTIAL);
        assert_eq!(session.failure(), Some(failure.clone()));
        // The failure outlives the channel.
        session.close().await;
        session.close().await;
        assert_eq!(session.failure(), Some(failure));
    }

    #[tokio::test]
    async fn an_expected_failure_replaces_one_the_user_is_not_told_about() {
        let (_, channel) = channel(failing());
        let session = session_over(&channel);
        // Only expected failures are reported, and until one occurs the most recent failure is
        // the recorded one.
        exchange(&channel, "not json\n").await;
        assert_eq!(session.failure(), None);
        assert!(channel
            .ledger()
            .failure
            .as_ref()
            .unwrap()
            .to_string()
            .contains("request"));
        exchange(&channel, &request(&context("github.com", "org/broken.git"), None)).await;
        assert_eq!(session.failure(), None);
        assert!(channel
            .ledger()
            .failure
            .as_ref()
            .unwrap()
            .to_string()
            .contains("damaged"));

        exchange(&channel, &request(&context("github.com", "org/limited.git"), None)).await;
        let failure = session.failure().expect("the expected failure");
        assert_eq!(failure.code, ErrorCode::HostingRateLimit);
        assert_eq!(failure.message, "Try again later.");
        exchange(&channel, &request(&context("github.com", "org/broken.git"), None)).await;
        assert_eq!(session.failure(), Some(failure));
    }

    #[tokio::test]
    async fn an_empty_password_is_answered_unchanged_but_is_never_a_secret() {
        let (_, channel) = channel(FakeSource::new(&["https://github.com"]).answering(|context| {
            Ok(Some(Credential {
                username: if context.path == "org/nameless.git" {
                    String::new()
                } else {
                    "fixture-user".to_owned()
                },
                password: String::new(),
            }))
        }));
        let session: Arc<dyn CredentialSession> = Arc::new(session_over(&channel));
        // What the helper is told does not change; it is the helper that declines such an answer.
        assert_eq!(
            exchange(&channel, &request(&context("github.com", "org/private.git"), None)).await,
            "{\"username\":\"fixture-user\",\"password\":\"\"}\n"
        );
        assert_eq!(
            exchange(&channel, &request(&context("github.com", "org/nameless.git"), None)).await,
            "{\"username\":\"\",\"password\":\"\"}\n"
        );
        // Only the encoded pairs are recorded, never the empty password itself.
        let encoded = |pair: &str| base64::engine::general_purpose::STANDARD.encode(pair);
        assert_eq!(secrets(&channel), [encoded("fixture-user:"), encoded(":")]);

        let output = "remote: Counting objects: 3, done.\nfatal: Authentication failed\n";
        assert_eq!(session.redact(output), output);
        assert_eq!(session.redact(""), "");
        assert_eq!(session.retain(output), 0);
        assert_eq!(
            session.redact(&format!("Authorization: Basic {}", encoded("fixture-user:"))),
            "Authorization: Basic <redacted>"
        );
        // Progress arrives as it was written, in pieces or at once.
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&seen);
        let stream = CredentialProgress::new(
            Arc::clone(&session),
            Some(Arc::new(move |value: &str| sink.lock().unwrap().push_str(value))),
        );
        for piece in output.split_inclusive(' ') {
            stream.write(piece);
        }
        stream.flush();
        assert_eq!(*seen.lock().unwrap(), output);

        // The rule is the ledger's, whoever records a secret.
        let mut ledger = Ledger::default();
        ledger.remember(String::new());
        assert!(ledger.secrets.is_empty());
        ledger.remember("x".to_owned());
        ledger.remember(String::new());
        ledger.remember("x".to_owned());
        assert_eq!(ledger.secrets, ["x"]);
    }

    async fn silent(channel: &Arc<Channel>, input: &[u8]) -> (DuplexStream, tokio::task::JoinHandle<()>) {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(serve(Arc::clone(channel), server));
        client.write_all(input).await.unwrap();
        (client, serving)
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_unfinished_and_idle_connections_get_no_answer() {
        let (source, channel) = channel(FakeSource::new(&["https://github.com"]));
        let wanted = request(&context("github.com", "org/private.git"), None);

        // More than a request may hold, with or without a line end.
        for oversized in [
            "x".repeat(MAX_MESSAGE_UNITS + 1),
            format!("{}{}\n", " ".repeat(MAX_MESSAGE_UNITS), wanted.trim_end()),
        ] {
            let (mut client, serving) = silent(&channel, oversized.as_bytes()).await;
            serving.await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            assert_eq!(answer, "");
        }
        // Padding up to the limit is still a request.
        let padded = format!("{}{wanted}", " ".repeat(MAX_MESSAGE_UNITS - wanted.len()));
        assert_ne!(exchange(&channel, &padded).await, NO_CREDENTIAL);

        // A helper that leaves before finishing its line.
        let (client, serving) = silent(&channel, wanted.trim_end().as_bytes()).await;
        drop(client);
        serving.await.unwrap();

        // A helper that never finishes its line is dropped when the idle time is over.
        let started = tokio::time::Instant::now();
        let (mut client, serving) = silent(&channel, wanted.trim_end().as_bytes()).await;
        serving.await.unwrap();
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "");
        assert_eq!(source.asked().len(), 1);
        assert!(channel.ledger().failure.is_none());

        // An answered helper that never leaves is dropped as well.
        let started = tokio::time::Instant::now();
        let (mut client, serving) = silent(&channel, wanted.as_bytes()).await;
        let mut line = vec![0_u8; 256];
        let read = client.read(&mut line).await.unwrap();
        assert!(line[..read].ends_with(b"\n"));
        serving.await.unwrap();
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_may_take_longer_than_ten_seconds_but_not_longer_than_the_idle_time() {
        let wanted = request(&context("github.com", "org/private.git"), None);
        let (_, patient) = channel(FakeSource::new(&["https://github.com"]).after(Duration::from_millis(10_500)));
        assert_ne!(exchange(&patient, &wanted).await, NO_CREDENTIAL);

        let (source, slow) = channel(FakeSource::new(&["https://github.com"]).after(Duration::from_secs(20)));
        let started = tokio::time::Instant::now();
        assert_eq!(exchange(&slow, &wanted).await, "");
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
        // The lookup still runs to its end, and its late result is not recorded.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(source.finished.load(Ordering::SeqCst), 1);
        assert!(secrets(&slow).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_handed_out_once_the_helper_has_left_or_the_channel_has_closed() {
        let wanted = request(&context("github.com", "org/private.git"), None);
        let (source, channel) = channel(FakeSource::new(&["https://github.com"]).after(Duration::from_secs(3)));

        let (client, serving) = silent(&channel, wanted.as_bytes()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(client);
        serving.await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(source.finished.load(Ordering::SeqCst), 1);
        assert!(secrets(&channel).is_empty());

        let (mut client, serving) = silent(&channel, wanted.as_bytes()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        channel.closing.cancel();
        serving.await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(source.finished.load(Ordering::SeqCst), 2);
        assert!(secrets(&channel).is_empty());
    }

    #[tokio::test]
    async fn redacts_every_secret_and_holds_back_text_that_may_begin_one() {
        let (_, channel) = channel(FakeSource::new(&["https://github.com"]).answering(|context| {
            Ok(Some(Credential {
                username: "fixture-user".to_owned(),
                password: if context.path == "org/second.git" {
                    "second-synthetic-secret".to_owned()
                } else {
                    TOKEN.to_owned()
                },
            }))
        }));
        let session: Arc<dyn CredentialSession> = Arc::new(session_over(&channel));
        // Before anything was handed out there is nothing to redact or hold back.
        assert_eq!(session.redact(TOKEN), TOKEN);
        assert_eq!(session.retain(TOKEN), 0);
        exchange(&channel, &request(&context("github.com", "org/private.git"), None)).await;

        let seen = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&seen);
        let stream = CredentialProgress::new(
            Arc::clone(&session),
            Some(Arc::new(move |value: &str| sink.lock().unwrap().push_str(value))),
        );
        stream.write(&format!("progress\n{}", &TOKEN[..10]));
        assert_eq!(*seen.lock().unwrap(), "progress\n");
        stream.write(&format!("{}\n", &TOKEN[10..]));
        stream.flush();
        assert_eq!(*seen.lock().unwrap(), "progress\n<redacted>\n");
        stream.write(&TOKEN[..10]);
        stream.flush();
        assert_eq!(*seen.lock().unwrap(), "progress\n<redacted>\n<redacted>");
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("fixture-user:{TOKEN}"));
        assert_eq!(session.redact(&basic), "<redacted>");
        assert_eq!(
            session.redact(&format!("Authorization: Basic {basic}\nremote: {TOKEN} {TOKEN}")),
            "Authorization: Basic <redacted>\nremote: <redacted> <redacted>"
        );

        // Only a proper beginning of a secret at the very end is held back.
        assert_eq!(session.retain("fatal: synth"), 5);
        assert_eq!(session.retain("fatal: synth "), 0);
        assert_eq!(
            session.retain(&format!("x{}", &TOKEN[..TOKEN.len() - 1])),
            TOKEN.len() - 1
        );
        assert_eq!(session.retain(TOKEN), 0);
        assert_eq!(session.retain(""), 0);
        assert_eq!(session.retain(&format!("Basic {}", &basic[..7])), 7);

        // With two credentials the longest held-back beginning of any secret counts.
        exchange(&channel, &request(&context("github.com", "org/second.git"), None)).await;
        assert_eq!(secrets(&channel).len(), 4);
        assert_eq!(session.retain("abc s"), 1);
        assert_eq!(session.retain("abc se"), 2);
        assert_eq!(session.retain("abc sy"), 2);
        assert_eq!(
            session.redact(&format!("{TOKEN}/second-synthetic-secret")),
            "<redacted>/<redacted>"
        );

        // Closing forgets rejections but not what must stay redacted.
        exchange(
            &channel,
            &request(&context("github.com", "org/private.git"), Some("reject")),
        )
        .await;
        session.close().await;
        assert!(channel.ledger().rejected.is_empty());
        assert_eq!(session.redact(TOKEN), "<redacted>");
    }

    #[test]
    fn long_temporary_paths_fall_back_to_the_short_system_directory() {
        if cfg!(windows) {
            let long = PathBuf::from(format!(r"C:\Temp\{}", "é".repeat(200)));
            assert_eq!(socket_parent(&long), long);
            return;
        }
        assert_eq!(socket_parent(Path::new("/var/tmp")), Path::new("/var/tmp"));
        // "/gw-credentials-XXXXXX/socket" adds 29 bytes: 74 bytes are the longest usable parent.
        let fits = PathBuf::from(format!("/{}", "a".repeat(73)));
        assert_eq!(socket_parent(&fits), fits);
        assert_eq!(
            socket_parent(&PathBuf::from(format!("/{}", "a".repeat(74)))),
            Path::new("/tmp")
        );
        // The limit is in bytes, not characters.
        assert_eq!(
            socket_parent(&PathBuf::from(format!("/{}", "é".repeat(37)))),
            Path::new("/tmp")
        );
    }

    #[test]
    fn a_pipe_name_is_random_and_says_nothing_about_the_secret() {
        let first = pipe_address();
        let second = pipe_address();
        assert_ne!(first, second);
        for address in [&first, &second] {
            let name = address
                .strip_prefix(r"\\.\pipe\gw-credentials-")
                .unwrap_or_else(|| panic!("{address}"));
            assert_eq!(name.len(), 32, "{address}");
            assert!(
                name.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "{address}"
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn the_address_of_a_channel_does_not_contain_its_secret() {
        let root = crate::testing::temporary_directory("gw-broker-");
        let broker = CredentialBroker::new(Arc::new(FakeSource::new(&["https://github.com"])), "/app")
            .with_temporary_directory(root.path());
        let mut addresses = Vec::new();
        for _ in 0..2 {
            let session = broker.session().await.unwrap();
            let variables: std::collections::HashMap<String, OsString> = session.env().into_iter().collect();
            let address = variables[SOCKET_VARIABLE].to_string_lossy().into_owned();
            let nonce = variables[NONCE_VARIABLE].to_string_lossy().into_owned();
            assert_eq!(nonce.len(), 64);
            assert!(!address.contains(&nonce), "{address}");
            // Not even a part of the secret that would make guessing the rest easier.
            assert!(
                nonce.as_bytes().windows(8).all(|part| {
                    let part = std::str::from_utf8(part).unwrap();
                    !address.contains(part)
                }),
                "{address}"
            );
            if cfg!(windows) {
                assert!(address.starts_with(r"\\.\pipe\gw-credentials-"), "{address}");
            }
            assert!(!format!("{:?}", session.args()).contains(&nonce));
            session.close().await;
            addresses.push(address);
        }
        assert_ne!(addresses[0], addresses[1]);
    }

    #[test]
    fn the_helper_command_survives_quotes_and_spaces_in_the_executable_path() {
        assert_eq!(quote("/opt/Git Workbench/app"), "'/opt/Git Workbench/app'");
        assert_eq!(quote("/home/o'neil/app"), r"'/home/o'\''neil/app'");
        assert_eq!(
            quote(r"C:\Program Files\App\app.exe"),
            r"'C:\Program Files\App\app.exe'"
        );
    }

    #[cfg(unix)]
    mod sockets {
        use std::os::unix::fs::PermissionsExt;

        use tokio::net::UnixStream;

        use super::*;
        use crate::testing::temporary_directory;

        fn broker(source: FakeSource, root: &Path) -> (Arc<FakeSource>, CredentialBroker) {
            let source = Arc::new(source);
            let broker = CredentialBroker::new(
                Arc::clone(&source) as Arc<dyn CredentialSource>,
                "/opt/o'neil app/workbench",
            )
            .with_temporary_directory(root);
            (source, broker)
        }

        fn variable(session: &BrokerSession, name: &str) -> OsString {
            session
                .env()
                .into_iter()
                .find(|(variable, _)| variable == name)
                .map(|(_, value)| value)
                .unwrap()
        }

        async fn ask(session: &BrokerSession, context: &CredentialContext) -> String {
            let mut stream = UnixStream::connect(variable(session, SOCKET_VARIABLE)).await.unwrap();
            let line =
                serde_json::json!({ "nonce": variable(session, NONCE_VARIABLE).to_str().unwrap(), "context": context });
            // A connection the channel turned away or ended may fail instead of reading as empty.
            let mut answer = String::new();
            if stream.write_all(format!("{line}\n").as_bytes()).await.is_ok() {
                let _ = stream.read_to_string(&mut answer).await;
            }
            answer
        }

        #[tokio::test]
        async fn a_session_points_git_at_a_private_socket_and_removes_it_when_closed() {
            let root = temporary_directory("gw-broker-");
            let (source, broker) = broker(
                FakeSource::new(&["https://github.com", "https://git.example:8443/lab"]),
                root.path(),
            );
            assert!(broker.available().await);
            let session = broker.session().await.unwrap();
            let helper = format!(r"!'/opt/o'\''neil app/workbench' {HELPER_ARGUMENT}");
            let scoped = |scope: &str| {
                vec![
                    "-c".to_owned(),
                    format!("credential.{scope}.helper="),
                    "-c".to_owned(),
                    format!("credential.{scope}.helper={helper}"),
                    "-c".to_owned(),
                    format!("credential.{scope}.useHttpPath=true"),
                    "-c".to_owned(),
                    format!("credential.{scope}.username="),
                    "-c".to_owned(),
                    format!("http.{scope}.followRedirects=false"),
                ]
            };
            assert_eq!(
                session.args(),
                [scoped("https://github.com"), scoped("https://git.example:8443/lab")].concat()
            );
            // Native helpers on unrelated hosts are not replaced.
            assert!(!session.args().join(" ").contains("credential.helper="));

            let names: Vec<String> = session.env().into_iter().map(|(name, _)| name).collect();
            assert_eq!(names, [SOCKET_VARIABLE, NONCE_VARIABLE]);
            let nonce = variable(&session, NONCE_VARIABLE).into_string().unwrap();
            assert_eq!(nonce.len(), 64);
            assert!(nonce.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
            let socket = PathBuf::from(variable(&session, SOCKET_VARIABLE));
            let directory = socket.parent().unwrap().to_owned();
            assert_eq!(socket.file_name().unwrap(), "socket");
            assert_eq!(directory.parent().unwrap(), socket_parent(root.path()));
            let name = directory.file_name().unwrap().to_str().unwrap();
            assert!(
                name.starts_with("gw-credentials-") && name.len() == "gw-credentials-".len() + 6,
                "{name}"
            );
            assert_eq!(
                std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
                0o700
            );

            assert_ne!(
                ask(&session, &context("github.com", "org/private.git")).await,
                NO_CREDENTIAL
            );
            assert_ne!(
                ask(&session, &context("git.example:8443", "lab/group/project.git")).await,
                NO_CREDENTIAL
            );
            assert_eq!(
                ask(&session, &context("git.example:8443", "other/project.git")).await,
                NO_CREDENTIAL
            );
            assert_eq!(source.asked().len(), 2);
            let exposed = format!("{:?}{:?}", session.args(), session.env());
            assert!(!exposed.contains(TOKEN));

            // Every session has its own directory and secret.
            let second = broker.session().await.unwrap();
            assert_ne!(variable(&second, SOCKET_VARIABLE), variable(&session, SOCKET_VARIABLE));
            assert_ne!(variable(&second, NONCE_VARIABLE), variable(&session, NONCE_VARIABLE));

            session.close().await;
            assert!(!directory.exists());
            assert!(UnixStream::connect(&socket).await.is_err());
            session.close().await;
            assert_eq!(session.redact(TOKEN), "<redacted>");
            // The other session is unaffected, and dropping it without closing removes it as well.
            assert_ne!(
                ask(&second, &context("github.com", "org/private.git")).await,
                NO_CREDENTIAL
            );
            let other = PathBuf::from(variable(&second, SOCKET_VARIABLE));
            drop(second);
            assert!(!other.parent().unwrap().exists());
        }

        #[tokio::test]
        async fn closing_ends_open_connections_and_lets_a_running_lookup_finish_unrecorded() {
            let root = temporary_directory("gw-broker-");
            let (source, broker) = broker(
                FakeSource::new(&["https://github.com"]).after(Duration::from_millis(300)),
                root.path(),
            );
            let session = broker.session().await.unwrap();
            let asking = tokio::spawn({
                let session = Arc::clone(&session);
                async move { ask(&session, &context("github.com", "org/private.git")).await }
            });
            let mut idle = UnixStream::connect(variable(&session, SOCKET_VARIABLE)).await.unwrap();
            // Close once the lookup is under way.
            for _ in 0..500 {
                if !source.asked().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(source.asked().len(), 1);
            session.close().await;
            assert_eq!(asking.await.unwrap(), "");
            let mut rest = Vec::new();
            assert_eq!(idle.read_to_end(&mut rest).await.unwrap_or(0), 0);
            for _ in 0..500 {
                if source.finished.load(Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(source.finished.load(Ordering::SeqCst), 1);
            assert_eq!(session.redact(TOKEN), TOKEN);
        }

        #[tokio::test]
        async fn serves_a_bounded_number_of_connections_at_once() {
            let root = temporary_directory("gw-broker-");
            let (_, broker) = broker(FakeSource::new(&["https://github.com"]), root.path());
            let session = broker.session().await.unwrap();
            let address = variable(&session, SOCKET_VARIABLE);
            let mut held = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                held.push(UnixStream::connect(&address).await.unwrap());
            }
            // One more is turned away without an answer.
            let wanted = context("github.com", "org/private.git");
            assert_eq!(ask(&session, &wanted).await, "");
            // A place that becomes free is used again.
            held.pop();
            let mut answer = String::new();
            for _ in 0..500 {
                answer = ask(&session, &wanted).await;
                if !answer.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(answer, NO_CREDENTIAL);
            assert!(!answer.is_empty());
            session.close().await;
        }

        #[tokio::test]
        async fn keeps_its_private_socket_usable_with_a_long_multibyte_temporary_path() {
            let root = temporary_directory("workbench-long-temp-");
            let temporary = root.path().join("é".repeat(50));
            std::fs::create_dir(&temporary).unwrap();
            let (_, broker) = broker(FakeSource::new(&["https://github.com"]), &temporary);
            let session = broker.session().await.unwrap();
            let socket = PathBuf::from(variable(&session, SOCKET_VARIABLE));
            assert!(socket.as_os_str().len() < MAX_SOCKET_PATH_BYTES);
            assert_eq!(socket.parent().unwrap().parent().unwrap(), Path::new("/tmp"));
            assert_eq!(
                std::fs::metadata(socket.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_ne!(
                ask(&session, &context("github.com", "org/private.git")).await,
                NO_CREDENTIAL
            );
            session.close().await;
            assert!(!socket.parent().unwrap().exists());
        }

        #[tokio::test]
        async fn a_session_cannot_open_without_scopes_or_a_directory() {
            struct Unreachable;
            #[async_trait]
            impl CredentialSource for Unreachable {
                async fn available(&self) -> bool {
                    false
                }
                async fn scopes(&self) -> Result<Vec<String>> {
                    Err(Error::unavailable("Accounts could not be read."))
                }
                async fn get(&self, _: &CredentialContext) -> Result<Option<Credential>> {
                    Ok(None)
                }
            }
            let root = temporary_directory("gw-broker-");
            let broker = CredentialBroker::new(Arc::new(Unreachable), "/app").with_temporary_directory(root.path());
            assert!(!broker.available().await);
            let error = broker.open().await.err().expect("the source's failure");
            assert_eq!(error.as_expected().unwrap().code, ErrorCode::Unavailable);
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

            let (_, broker) = broker_in_missing_directory(root.path());
            assert!(broker.session().await.is_err());

            // A source that names no scopes of its own is asked about GitHub.
            struct Plain;
            #[async_trait]
            impl CredentialSource for Plain {
                async fn available(&self) -> bool {
                    true
                }
                async fn get(&self, _: &CredentialContext) -> Result<Option<Credential>> {
                    Ok(None)
                }
            }
            let broker = CredentialBroker::new(Arc::new(Plain), "/app").with_temporary_directory(root.path());
            let session = broker.session().await.unwrap();
            assert_eq!(session.args().len(), 10);
            assert_eq!(session.args()[1], "credential.https://github.com.helper=");
            session.close().await;
        }

        fn broker_in_missing_directory(root: &Path) -> (Arc<FakeSource>, CredentialBroker) {
            broker(FakeSource::new(&["https://github.com"]), &root.join("missing"))
        }
    }
}
