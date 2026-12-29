//! Git LFS end to end: the installed Git and Git LFS, the credential helper as a program of its
//! own, and an authenticated LFS server on the loopback interface. No hosting account is involved
//! and nothing leaves this machine.
//!
//! Every test skips itself, with a printed line, when Git LFS or OpenSSL is not installed.
//! `GW_TEST_GIT_LFS_DIR` names the directory of a `git-lfs` that is not on the search path.

// Many tests need a POSIX shell and are not compiled elsewhere, which leaves some of their helpers
// without a use there.
#![cfg_attr(not(unix), allow(dead_code, unused_imports, unused_mut, unused_variables))]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use git_workbench_core::clock::system_clock;
use git_workbench_core::dto::{
    FailureReason, OperationKind, OperationProgress, OperationSource, OperationStatus, RepositoryOperation,
};
use git_workbench_core::git::credential_broker::{Credential, CredentialBroker, CredentialContext, CredentialSource};
use git_workbench_core::git::{Environment, GitLogEntry, GitRun, GitRunner, GitRunnerOptions, RunOptions};
use git_workbench_core::operations::{OperationDescriptor, OperationHandle, OperationOutcome, OperationRegistry};
use git_workbench_core::repositories::lfs::{
    read_lfs_file, save_lfs_payload, LfsHistory, LfsPayloadError, LfsPayloadState, LfsProgressHandle, LfsSaveInput,
    ReadLfsFileInput, RepositoryLfsFile,
};
use git_workbench_core::repositories::lfs_management::{
    apply_lfs_operation, lfs_failure, read_lfs_context, LfsAction, LfsContext, LfsOperationRequest, LfsPattern,
};
use git_workbench_core::{Error, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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
const TOKEN: &str = "p10-synthetic-lfs-secret";
const OWNER: u32 = 1;

fn authorization() -> String {
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("alice:{TOKEN}"));
    format!("Basic {pair}")
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn pointer_for(bytes: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        sha256(bytes),
        bytes.len()
    )
}

#[derive(Debug, Clone)]
struct Lock {
    id: String,
    path: String,
    owner: String,
}

impl Lock {
    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "path": self.path,
            "locked_at": "2026-01-02T03:04:05Z",
            "owner": { "name": self.owner },
        })
    }
}

/// What the server holds and how it misbehaves.
#[derive(Default)]
struct ServerState {
    origin: Mutex<String>,
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    locks: Mutex<Vec<Lock>>,
    next_lock: AtomicUsize,
    requests: Mutex<Vec<String>>,
    /// Refuse every credential.
    reject: AtomicBool,
    /// Send one byte of an object and then nothing.
    slow: AtomicBool,
    /// Send other bytes of the right length.
    corrupt: AtomicBool,
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

enum Reply {
    Json(u16, Value),
    Bytes(Vec<u8>),
    /// The first byte of a body of this length; the connection then stays open.
    Stalled(usize, Vec<u8>),
}

async fn read_request(stream: &mut BufReader<TlsStream<TcpStream>>) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default().to_owned();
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
        path,
        headers,
        body,
    }))
}

impl ServerState {
    fn answer(&self, request: &Request) -> Reply {
        let path = request.path.as_str();
        self.requests.lock().unwrap().push(format!("{} {path}", request.method));
        if self.reject.load(Ordering::SeqCst) || request.headers.get("authorization") != Some(&authorization()) {
            return Reply::Json(401, json!({ "message": "Authentication required" }));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if path.ends_with("/objects/batch") {
            return Reply::Json(200, self.batch(&body));
        }
        if let Some(oid) = path.strip_prefix("/objects/") {
            let mut objects = self.objects.lock().unwrap();
            if request.method == "PUT" {
                objects.insert(oid.to_owned(), request.body.clone());
                return Reply::Bytes(Vec::new());
            }
            let Some(bytes) = objects.get(oid).cloned() else {
                return Reply::Json(404, json!({ "message": "Object not found" }));
            };
            if self.slow.load(Ordering::SeqCst) {
                return Reply::Stalled(bytes.len(), bytes[..bytes.len().min(1)].to_vec());
            }
            return Reply::Bytes(if self.corrupt.load(Ordering::SeqCst) {
                vec![0x19; bytes.len()]
            } else {
                bytes
            });
        }
        let mut locks = self.locks.lock().unwrap();
        if path.ends_with("/locks/verify") {
            let (ours, theirs): (Vec<&Lock>, Vec<&Lock>) = locks.iter().partition(|lock| lock.owner == "alice");
            let list = |locks: Vec<&Lock>| locks.into_iter().map(Lock::json).collect::<Vec<_>>();
            return Reply::Json(
                200,
                json!({ "ours": list(ours), "theirs": list(theirs), "next_cursor": "" }),
            );
        }
        if path.ends_with("/locks") {
            if request.method == "GET" {
                let list: Vec<Value> = locks.iter().map(Lock::json).collect();
                return Reply::Json(200, json!({ "locks": list, "next_cursor": "" }));
            }
            let wanted = body["path"].as_str().unwrap_or_default();
            if locks.iter().any(|lock| lock.path == wanted) {
                return Reply::Json(409, json!({ "message": "Already locked" }));
            }
            let lock = Lock {
                id: (self.next_lock.fetch_add(1, Ordering::SeqCst) + 100).to_string(),
                path: wanted.to_owned(),
                owner: "alice".to_owned(),
            };
            locks.push(lock.clone());
            return Reply::Json(201, json!({ "lock": lock.json() }));
        }
        if let Some((_, id)) = path
            .strip_suffix("/unlock")
            .and_then(|path| path.rsplit_once("/locks/"))
        {
            let position = locks.iter().position(|lock| lock.id == id && lock.owner == "alice");
            return match position {
                Some(position) if body["force"] != true => {
                    Reply::Json(200, json!({ "lock": locks.remove(position).json() }))
                }
                _ => Reply::Json(403, json!({ "message": "Not your lock" })),
            };
        }
        Reply::Json(404, json!({ "message": "Unknown fixture endpoint" }))
    }

    fn batch(&self, body: &Value) -> Value {
        let upload = body["operation"] == "upload";
        let origin = self.origin.lock().unwrap().clone();
        let stored = self.objects.lock().unwrap();
        let objects: Vec<Value> = body["objects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                let oid = item["oid"].as_str().unwrap_or_default();
                let mut answer = json!({ "oid": oid, "size": item["size"], "authenticated": true });
                if !upload && !stored.contains_key(oid) {
                    answer["error"] = json!({ "code": 404, "message": "Object not found" });
                } else {
                    let action = if upload { "upload" } else { "download" };
                    answer["actions"] = json!({
                        action: {
                            "href": format!("{origin}/objects/{oid}"),
                            "header": { "Authorization": authorization() },
                        }
                    });
                }
                answer
            })
            .collect();
        json!({ "transfer": "basic", "objects": objects })
    }
}

/// Serves one connection. Each answer closes it, except a stalled one, which waits for the client.
async fn serve(stream: TlsStream<TcpStream>, state: Arc<ServerState>) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let (status, kind, length, body, stalled) = match state.answer(&request) {
        Reply::Json(status, value) => {
            let body = value.to_string().into_bytes();
            (status, "application/vnd.git-lfs+json", body.len(), body, false)
        }
        Reply::Bytes(body) => (200, "application/octet-stream", body.len(), body, false),
        Reply::Stalled(length, first) => (200, "application/octet-stream", length, first, true),
    };
    let challenge = if status == 401 {
        "WWW-Authenticate: Basic realm=\"fixture\"\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nConnection: close\r\n{challenge}\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    if stalled {
        let mut rest = [0; 64];
        while stream.read(&mut rest).await? > 0 {}
    }
    stream.shutdown().await
}

struct Account {
    host: String,
    origin: String,
    used: AtomicUsize,
}

#[async_trait]
impl CredentialSource for Account {
    async fn available(&self) -> bool {
        true
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        Ok(vec![self.origin.clone()])
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        if context.host != self.host || !context.path.starts_with("org/repo.git") {
            return Ok(None);
        }
        self.used.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Credential {
            username: "alice".to_owned(),
            password: TOKEN.to_owned(),
        }))
    }
}

/// The environment of every command, or `None` after saying that the test is skipped.
async fn environment(root: &Path, test: &str) -> Option<Environment> {
    let mut environment = Environment::from_process();
    if let Some(directory) = std::env::var_os("GW_TEST_GIT_LFS_DIR") {
        let inherited = environment.get("PATH").cloned().unwrap_or_default();
        let path = std::env::join_paths(std::iter::once(directory.into()).chain(std::env::split_paths(&inherited)));
        environment.set("PATH", path.unwrap());
    }
    environment.set("GIT_CONFIG_NOSYSTEM", "1");
    environment.set("GIT_CONFIG_GLOBAL", root.join("global").into_os_string());
    environment.set("GIT_LFS_SKIP_SMUDGE", "1");
    environment.set("NO_PROXY", "127.0.0.1");
    environment.set("no_proxy", "127.0.0.1");
    let probe = GitRunner::new(GitRunnerOptions {
        environment: Some(environment.clone()),
        ..GitRunnerOptions::default()
    });
    let arguments = ["lfs", "version"].map(str::to_owned);
    if probe.run(&arguments, RunOptions::new(root)).await.is_err() {
        eprintln!("skipped {test}: Git LFS is not installed (set GW_TEST_GIT_LFS_DIR to its directory)");
        return None;
    }
    Some(environment)
}

/// A certificate for the loopback address, made the way a developer would with OpenSSL.
async fn certificate(root: &Path, test: &str) -> Option<(PathBuf, PathBuf)> {
    let (key, certificate) = (root.join("key.pem"), root.join("cert.pem"));
    let output = tokio::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1"])
        .args(["-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1"])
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

/// A repository with one committed pointer whose payload only the server has.
struct Fixture {
    root: TempDir,
    cwd: PathBuf,
    runner: Arc<GitRunner>,
    registry: OperationRegistry,
    server: Arc<ServerState>,
    accept: JoinHandle<()>,
    account: Arc<Account>,
    logs: Arc<Mutex<Vec<String>>>,
    repository_id: String,
    payload: Vec<u8>,
    oid: String,
    pointer: String,
    head: String,
    origin: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Fixture {
    async fn new(test: &str) -> Option<Self> {
        let root = tempfile::Builder::new()
            .prefix("workbench-lfs-network-")
            .tempdir()
            .unwrap();
        let environment = environment(root.path(), test).await?;
        let (key, certificate) = certificate(root.path(), test).await?;
        let cwd = root.path().join("repo");
        std::fs::create_dir(&cwd).unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        let origin = format!("https://{host}");
        let server = Arc::new(ServerState::default());
        *server.origin.lock().unwrap() = origin.clone();
        let chain = vec![CertificateDer::from_pem_file(&certificate).unwrap()];
        let configuration = ServerConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, PrivateKeyDer::from_pem_file(&key).unwrap())
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(configuration));
        let accept = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                // Connections end with this task: aborting it drops them.
                let mut connections = tokio::task::JoinSet::new();
                while let Ok((stream, _)) = listener.accept().await {
                    let (acceptor, server) = (acceptor.clone(), Arc::clone(&server));
                    connections.spawn(async move {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            // A client may go away at any time.
                            let _ = serve(stream, server).await;
                        }
                    });
                }
            }
        });

        let account = Arc::new(Account {
            host,
            origin: origin.clone(),
            used: AtomicUsize::new(0),
        });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let broker = CredentialBroker::new(Arc::clone(&account) as Arc<dyn CredentialSource>, HELPER)
            .with_temporary_directory(root.path());
        let runner = Arc::new(GitRunner::new(GitRunnerOptions {
            environment: Some(environment),
            credentials: Some(Arc::new(broker)),
            logger: Some(Arc::new({
                let logs = Arc::clone(&logs);
                move |entry: &GitLogEntry| logs.lock().unwrap().push(entry.command.clone())
            })),
            ..GitRunnerOptions::default()
        }));
        let payload = vec![0x5a_u8; 32_768];
        let oid = sha256(&payload);
        server.objects.lock().unwrap().insert(oid.clone(), payload.clone());
        let mut fixture = Self {
            root,
            cwd,
            runner,
            registry: OperationRegistry::new(system_clock()),
            server,
            accept,
            account,
            logs,
            repository_id: format!("repo-{}", "a".repeat(64)),
            pointer: pointer_for(&payload),
            payload,
            oid,
            head: String::new(),
            origin: origin.clone(),
        };
        fixture.git(&["init", "-q", "-b", "main"]).await;
        fixture.git(&["config", "user.name", "LFS Fixture"]).await;
        fixture.git(&["config", "user.email", "lfs@example.invalid"]).await;
        fixture
            .git(&["config", "http.sslCAInfo", &certificate.to_string_lossy()])
            .await;
        fixture
            .git(&["remote", "add", "origin", &format!("{origin}/org/repo.git")])
            .await;
        fixture
            .git(&["config", "lfs.url", &format!("{origin}/org/repo.git/info/lfs")])
            .await;
        std::fs::write(
            fixture.cwd.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(fixture.cwd.join("sample.bin"), &fixture.pointer).unwrap();
        fixture.git(&["add", "."]).await;
        fixture.git(&["commit", "-qm", "LFS baseline"]).await;
        fixture.head = fixture.git(&["rev-parse", "HEAD"]).await;
        Some(fixture)
    }

    async fn git(&self, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        match self.runner.run(&args, RunOptions::new(&self.cwd)).await {
            Ok(result) => result.text().trim().to_owned(),
            Err(error) => panic!("git {args:?}: {:?}", error.git_command()),
        }
    }

    fn hooks(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.cwd.join(".git/hooks"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn working_file(&self) -> String {
        std::fs::read_to_string(self.cwd.join("sample.bin")).unwrap()
    }

    fn requests(&self) -> Vec<String> {
        self.server.requests.lock().unwrap().clone()
    }

    async fn context(&self) -> Result<LfsContext> {
        read_lfs_context(&*self.runner, &self.cwd, &self.repository_id).await
    }

    fn selection(&self) -> ReadLfsFileInput {
        ReadLfsFileInput {
            repository_id: self.repository_id.clone(),
            cwd: self.cwd.clone(),
            worktree_path: Some(self.cwd.clone()),
            commit_id: self.head.clone(),
            path: "sample.bin".to_owned(),
        }
    }

    async fn file(&self) -> RepositoryLfsFile {
        read_lfs_file(&*self.runner, &self.selection()).await.unwrap()
    }

    fn start<Work, Fut>(&self, work: Work) -> RepositoryOperation
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        let descriptor = OperationDescriptor {
            owner_id: OWNER,
            repository_id: self.repository_id.clone(),
            kind: OperationKind::Lfs,
            source: OperationSource::User,
            title: "Git LFS".to_owned(),
            command: "git lfs".to_owned(),
        };
        self.registry.start(descriptor, work).expect("one operation at a time")
    }

    async fn wait(&self, accepted: &RepositoryOperation) -> RepositoryOperation {
        tokio::time::timeout(Duration::from_secs(20), self.registry.settled())
            .await
            .expect("the operation ends");
        self.registry.get(&accepted.id).unwrap()
    }

    async fn act_on(&self, snapshot: &str, action: LfsAction) -> RepositoryOperation {
        let request = LfsOperationRequest {
            id: self.repository_id.clone(),
            snapshot: snapshot.to_owned(),
            action,
        };
        let (runner, cwd) = (Arc::clone(&self.runner), self.cwd.clone());
        let accepted =
            self.start(move |handle| async move { apply_lfs_operation(&*runner, &cwd, &request, &handle).await });
        self.wait(&accepted).await
    }

    async fn act(&self, action: LfsAction) -> RepositoryOperation {
        let snapshot = self.context().await.unwrap().snapshot;
        self.act_on(&snapshot, action).await
    }

    /// Saves the payload the way the application does, with its mapping of expected failures.
    fn start_save(&self, destination: &Path) -> RepositoryOperation {
        let input = LfsSaveInput {
            file: self.selection(),
            remote: None,
        };
        let (runner, destination) = (Arc::clone(&self.runner), destination.to_owned());
        self.start(move |handle| async move {
            match save_lfs_payload(&*runner, &input, &destination, &handle).await {
                Ok(saved) => Ok(OperationOutcome::succeeded("Saved.", "")
                    .result(git_workbench_core::dto::OperationResult::new("lfs", &saved)?)),
                Err(error) => match error.git_command().map(lfs_failure) {
                    Some(failure) => Ok(OperationOutcome::failed(failure.message, "").reason(failure.reason)),
                    None => Err(error),
                },
            }
        })
    }
}

fn fetch(refetch: Option<bool>) -> LfsAction {
    LfsAction::Fetch {
        remote: "origin".to_owned(),
        refetch,
    }
}

fn assert_succeeded(operation: &RepositoryOperation) {
    assert_eq!(operation.status, OperationStatus::Succeeded, "{}", operation.message);
}

struct Quiet(CancellationToken);

impl LfsProgressHandle for Quiet {
    fn cancellation(&self) -> &CancellationToken {
        &self.0
    }

    fn set_progress(&self, _progress: Option<OperationProgress>) {}
}

#[tokio::test]
async fn retrieves_one_missing_historical_payload_verifies_it_and_preserves_pointers_refs_hooks_and_index() {
    let Some(f) = Fixture::new("the payload retrieval test").await else {
        return;
    };
    let before = f.git(&["status", "--porcelain=v2"]).await;
    let hooks = f.hooks();
    assert!(matches!(
        f.file().await.history,
        LfsHistory::Lfs {
            payload_state: LfsPayloadState::Missing,
            ..
        }
    ));
    assert!(f.requests().is_empty());
    let destination = f.root.path().join("saved.bin");
    let result = f.wait(&f.start_save(&destination)).await;
    assert_succeeded(&result);
    let saved = result.result.as_ref().unwrap();
    assert_eq!(saved.kind, "lfs");
    assert_eq!(saved.value["sha256"], f.oid.as_str());
    assert_eq!(std::fs::read(&destination).unwrap(), f.payload);
    assert_eq!(f.working_file(), f.pointer);
    assert_eq!(f.git(&["status", "--porcelain=v2"]).await, before);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, f.head);
    assert_eq!(f.hooks(), hooks);
    assert!(f.account.used.load(Ordering::SeqCst) > 0);
    let published = serde_json::to_string(&result).unwrap() + &f.logs.lock().unwrap().join("");
    assert!(!published.contains(TOKEN));

    let input = LfsSaveInput {
        file: f.selection(),
        remote: None,
    };
    let error = save_lfs_payload(
        &*f.runner,
        &input,
        &f.cwd.join("sample.bin"),
        &Quiet(CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(error.downcast_ref::<LfsPayloadError>().unwrap().0.contains("outside"));
}

#[tokio::test]
async fn tracks_patterns_with_a_stale_guard_transfers_objects_and_verifies_lock_ownership_before_unlocking() {
    let Some(f) = Fixture::new("the tracking, transfer and lock test").await else {
        return;
    };
    let context = f.context().await.unwrap();
    assert!(context.patterns.contains(&LfsPattern {
        pattern: "*.bin".to_owned(),
        source: ".gitattributes".to_owned(),
        lockable: false,
    }));
    assert!(f.requests().is_empty());
    let endpoint = format!("{}/org/repo.git/info/lfs", f.origin);
    assert_eq!(context.remotes[0].endpoint.as_ref(), Some(&endpoint));
    assert_eq!(context.remotes[0].push_url, endpoint);

    // Installed hooks must not run during the transfers below.
    f.git(&["lfs", "install", "--local"]).await;
    let hook = std::fs::read_to_string(f.cwd.join(".git/hooks/pre-push")).unwrap();
    assert!(hook.contains("git lfs pre-push"));

    let track = LfsAction::Track {
        pattern: "*.psd".to_owned(),
        lockable: true,
    };
    assert_succeeded(&f.act(track).await);
    let untrack = |pattern: &str| LfsAction::Untrack {
        pattern: pattern.to_owned(),
    };
    let stale = f.act_on(&context.snapshot, untrack("*.bin")).await;
    assert_eq!(stale.status, OperationStatus::Failed);
    assert!(stale.message.contains("changed"));
    assert_succeeded(&f.act(untrack("*.psd")).await);

    assert_succeeded(&f.act(fetch(None)).await);
    let cached = f
        .cwd
        .join(".git/lfs/objects")
        .join(&f.oid[..2])
        .join(&f.oid[2..4])
        .join(&f.oid);
    let damaged = vec![1_u8; f.payload.len()];
    std::fs::write(&cached, &damaged).unwrap();
    let can_refetch = f.context().await.unwrap().supports_refetch;
    let before_refetch = f.requests().len();
    let refetched = f.act(fetch(Some(true))).await;
    if can_refetch {
        assert_succeeded(&refetched);
        assert_eq!(std::fs::read(&cached).unwrap(), f.payload);
    } else {
        assert_eq!(refetched.status, OperationStatus::Failed);
        assert!(refetched.message.contains("does not support"));
        assert_eq!(f.requests().len(), before_refetch);
        assert_eq!(std::fs::read(&cached).unwrap(), damaged);
        // Restore only the disposable fixture cache before the unrelated push and lock workflow.
        std::fs::write(&cached, &f.payload).unwrap();
    }

    f.server.objects.lock().unwrap().clear();
    let push = LfsAction::Push {
        remote: "origin".to_owned(),
    };
    assert_succeeded(&f.act(push).await);
    assert_eq!(f.server.objects.lock().unwrap().get(&f.oid), Some(&f.payload));

    let lock = LfsAction::Lock {
        remote: "origin".to_owned(),
        path: "sample.bin".to_owned(),
    };
    assert_succeeded(&f.act(lock).await);
    let lock = f.server.locks.lock().unwrap()[0].clone();
    assert_eq!(lock.path, "sample.bin");
    let list = LfsAction::Locks {
        remote: "origin".to_owned(),
    };
    let result = f.act(list).await;
    assert_succeeded(&result);
    let listed = result.result.unwrap();
    assert_eq!(listed.kind, "lfs-locks");
    assert_eq!(listed.value["locks"].as_array().unwrap().len(), 1);
    assert_eq!(listed.value["locks"][0]["ours"], true);
    assert_eq!(listed.value["locks"][0]["path"], "sample.bin");

    let unlock = || LfsAction::Unlock {
        remote: "origin".to_owned(),
        path: lock.path.clone(),
        lock_id: lock.id.clone(),
    };
    f.server.locks.lock().unwrap()[0].owner = "bob".to_owned();
    assert_eq!(f.act(unlock()).await.status, OperationStatus::Failed);
    assert_eq!(f.server.locks.lock().unwrap().len(), 1);
    f.server.locks.lock().unwrap()[0].owner = "alice".to_owned();
    assert_succeeded(&f.act(unlock()).await);
    assert!(f.server.locks.lock().unwrap().is_empty());
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, f.head);
    assert_eq!(f.working_file(), f.pointer);
}

#[tokio::test]
async fn handles_authentication_missing_and_corrupt_objects_and_cancellation_without_a_partial_destination() {
    let Some(f) = Fixture::new("the failure and cancellation test").await else {
        return;
    };
    f.server.reject.store(true, Ordering::SeqCst);
    let before = f.git(&["config", "--local", "--list"]).await;
    let first = f.context().await.unwrap();
    assert_eq!(f.git(&["config", "--local", "--list"]).await, before);
    assert_eq!(f.context().await.unwrap(), first);
    let rejected = f
        .act(LfsAction::Locks {
            remote: "origin".to_owned(),
        })
        .await;
    assert_eq!(rejected.status, OperationStatus::Failed);
    assert_eq!(
        rejected.failure_reason,
        Some(FailureReason::Authentication),
        "{}",
        rejected.message
    );
    assert!(f.account.used.load(Ordering::SeqCst) <= 2);
    let denied = f.act(fetch(None)).await;
    assert_eq!(denied.status, OperationStatus::Failed);
    assert!(!serde_json::to_string(&denied).unwrap().contains(TOKEN));

    f.server.reject.store(false, Ordering::SeqCst);
    f.server.objects.lock().unwrap().clear();
    assert_eq!(f.act(fetch(None)).await.status, OperationStatus::Failed);
    f.server
        .objects
        .lock()
        .unwrap()
        .insert(f.oid.clone(), f.payload.clone());

    f.server.corrupt.store(true, Ordering::SeqCst);
    let destination = f.root.path().join("save.bin");
    assert_eq!(
        f.wait(&f.start_save(&destination)).await.status,
        OperationStatus::Failed
    );
    assert!(!destination.exists());
    f.server.corrupt.store(false, Ordering::SeqCst);

    f.server.slow.store(true, Ordering::SeqCst);
    let already = f.requests().len();
    let accepted = f.start_save(&destination);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.requests()[already..]
            .iter()
            .any(|request| request.starts_with("GET /objects/"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the download starts");
    f.registry.cancel(OWNER, &accepted.id);
    assert_eq!(f.wait(&accepted).await.status, OperationStatus::Cancelled);
    assert!(!destination.exists());
    let leftovers = std::fs::read_dir(f.root.path())
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
    assert_eq!(f.working_file(), f.pointer);
}

#[tokio::test]
async fn honors_custom_storage_and_refuses_attributes_symlinks_and_externally_retargeted_remotes() {
    let Some(f) = Fixture::new("the custom storage test").await else {
        return;
    };
    let storage = f.root.path().join("cache");
    let directory = storage.join("objects").join(&f.oid[..2]).join(&f.oid[2..4]);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(&f.oid), &f.payload).unwrap();
    f.git(&["config", "lfs.storage", &storage.to_string_lossy()]).await;
    assert!(matches!(
        f.file().await.history,
        LfsHistory::Lfs {
            payload_state: LfsPayloadState::Available,
            ..
        }
    ));
    let context = f.context().await.unwrap();
    f.git(&["remote", "set-url", "origin", &format!("{}/org/other.git", f.origin)])
        .await;
    assert_eq!(
        f.act_on(&context.snapshot, fetch(None)).await.status,
        OperationStatus::Failed
    );
    assert!(f.requests().is_empty());
    // The storage and remote guards above run on every platform.
    #[cfg(unix)]
    {
        let external = f.root.path().join("attributes");
        std::fs::write(&external, "retained\n").unwrap();
        std::fs::remove_file(f.cwd.join(".gitattributes")).unwrap();
        std::os::unix::fs::symlink(&external, f.cwd.join(".gitattributes")).unwrap();
        let error: Error = f.context().await.unwrap_err();
        assert!(error.to_string().contains("regular file"));
        assert_eq!(std::fs::read_to_string(&external).unwrap(), "retained\n");
    }
}

#[tokio::test]
async fn reads_nested_global_and_info_tracking_rules_without_changing_config_or_hooks() {
    let Some(f) = Fixture::new("the tracking rules test").await else {
        return;
    };
    std::fs::create_dir(f.cwd.join("assets")).unwrap();
    std::fs::write(
        f.cwd.join("assets/.gitattributes"),
        "*.wav filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(f.cwd.join(".git/info/attributes"), "*.raw filter=lfs -text\n").unwrap();
    let global = f.root.path().join("global-attributes");
    std::fs::write(&global, "*.global filter=lfs -text\n").unwrap();
    f.git(&["config", "core.attributesFile", &global.to_string_lossy()])
        .await;
    let before = f.git(&["config", "--local", "--list"]).await;
    let hooks = f.hooks();
    let context = f.context().await.unwrap();
    for pattern in ["*.bin", "assets/*.wav", "*.raw", "*.global"] {
        assert!(
            context.patterns.iter().any(|entry| entry.pattern == pattern),
            "{pattern} in {:?}",
            context.patterns
        );
    }
    assert_eq!(f.context().await.unwrap(), context);
    assert_eq!(f.git(&["config", "--local", "--list"]).await, before);
    assert_eq!(f.hooks(), hooks);
    assert!(f.requests().is_empty());
}
