//! The Git LFS channels. The cases of `lfs-service.test.ts` need Git alone; those of
//! `p10-lfs.test.ts` run the installed Git LFS against a server on the loopback interface, and
//! skip themselves where it is missing (`GW_TEST_GIT_LFS_DIR` names its directory). Credentials
//! and TLS are covered by the crate's `tests/lfs.rs`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use super::*;
use crate::dto::FailureReason;
use crate::git::{GitRun, GitRunner, GitRunnerOptions, RunOptions};
use crate::git_args;
use crate::testing::{isolated_environment, temporary_root};

const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";

fn pointer_for(payload: &[u8]) -> (String, String) {
    let oid = hex::encode(Sha256::digest(payload));
    let size = payload.len();
    (
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n"),
        oid,
    )
}

fn object_path(objects: &Path, oid: &str) -> PathBuf {
    objects.join(&oid[..2]).join(&oid[2..4]).join(oid)
}

/// A repository whose only commit has a pointer to `payload` at `sample.bin`.
async fn pointer_repository(payload: &[u8]) -> (TempRepo, String, String) {
    let repository = TempRepo::init().await;
    let (pointer, oid) = pointer_for(payload);
    repository.write(".gitattributes", ATTRIBUTES);
    repository.write("sample.bin", &pointer);
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "LFS baseline"]).await;
    (repository, pointer, oid)
}

impl Fixture {
    async fn sample(&self) -> Value {
        json!({ "id": self.id, "commitId": self.repository.head().await, "path": "sample.bin" })
    }

    async fn lfs_file(&self) -> Value {
        self.ask(REPOSITORY_GET_LFS_FILE, self.sample().await).await
    }

    async fn lfs_context(&self) -> Value {
        self.ask(REPOSITORY_GET_LFS_CONTEXT, json!({ "id": self.id })).await
    }

    async fn start_save(&self, destination: &Path) -> RepositoryOperation {
        self.app.shell.reply_save(Some(destination.to_owned()));
        self.start(REPOSITORY_SAVE_LFS_PAYLOAD, self.sample().await).await
    }

    async fn act_on(&self, snapshot: &Value, action: Value) -> RepositoryOperation {
        let request = json!({ "id": self.id, "snapshot": snapshot, "action": action });
        let accepted = self.start(REPOSITORY_START_LFS_OPERATION, request).await;
        self.finish(&accepted).await
    }

    async fn act(&self, action: Value) -> RepositoryOperation {
        let context = self.lfs_context().await;
        self.act_on(&context["snapshot"], action).await
    }
}

#[track_caller]
fn succeeded(operation: &RepositoryOperation) {
    assert_eq!(operation.status, OperationStatus::Succeeded, "{operation:?}");
}

// lfs-service.test.ts: "identifies a committed pointer, reads the local payload, and leaves the
// checkout unchanged".
#[tokio::test]
async fn identifies_a_committed_pointer_and_saves_the_local_payload() {
    let payload = vec![0x5a_u8; 32_768];
    let (repository, pointer, oid) = pointer_repository(&payload).await;
    let object = object_path(&repository.git_dir().join("lfs/objects"), &oid);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, &payload).unwrap();
    let f = Fixture::over(repository).await;
    let file = f.lfs_file().await;
    assert_eq!(file["tracked"], true);
    assert_eq!(file["history"]["kind"], "lfs");
    assert_eq!(file["history"]["pointer"]["oid"], format!("sha256:{oid}"));
    assert_eq!(file["history"]["payloadState"], "available");
    assert_eq!(file["history"]["payloadByteLength"], 32_768);
    assert_eq!(
        file["worktree"],
        json!({ "state": "pointer", "byteLength": pointer.len() })
    );

    assert_eq!(f.ask(REPOSITORY_SAVE_LFS_PAYLOAD, f.sample().await).await, Value::Null);
    let (_, dialog) = f.app.shell.save_dialogs().pop().unwrap();
    assert_eq!(dialog.title.as_deref(), Some("Save LFS Payload"));
    assert_eq!(dialog.default_path.as_deref(), Some(Path::new("sample.bin")));

    let destination = f.repository.sibling("saved.bin");
    let accepted = f.start_save(&destination).await;
    assert_eq!(
        (accepted.title.as_str(), accepted.command.as_str()),
        ("Save historical LFS payload", "Git LFS Save As")
    );
    let result = f.finish(&accepted).await;
    succeeded(&result);
    assert_eq!(result.message, "Saved 32,768 bytes of LFS content.");
    assert_eq!(result.output, format!("SHA-256 {oid}"));
    let saved = result.result.unwrap();
    assert_eq!(saved.kind, "lfs");
    assert_eq!(
        saved.value,
        json!({ "path": text(&destination), "byteLength": 32_768, "sha256": oid })
    );
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    assert_eq!(f.repository.read("sample.bin"), pointer);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");

    // p10-lfs.test.ts: a destination inside the working tree is refused.
    let accepted = f.start_save(&f.repository.path.join("sample.bin")).await;
    let refusal = f.finish(&accepted).await;
    assert_eq!(refusal.status, OperationStatus::Failed);
    assert!(refusal.message.contains("outside"), "{refusal:?}");
}

// lfs-service.test.ts: "reports a missing local object without treating a pointer as a regular
// binary"; and `mapLfsFailure`.
#[tokio::test]
async fn reports_a_missing_local_object_and_a_missing_commit() {
    let (repository, ..) = pointer_repository(b"payload that is not in the local cache").await;
    let f = Fixture::over(repository).await;
    let file = f.lfs_file().await;
    assert_eq!(file["history"]["payloadState"], "missing");
    assert_eq!(file["history"]["payloadByteLength"], Value::Null);
    assert_eq!(file["worktree"]["state"], "pointer");
    let mut gone = f.sample().await;
    gone["commitId"] = json!("1".repeat(40));
    refused(
        f.call(1, REPOSITORY_GET_LFS_FILE, gone.clone()).await,
        ErrorCode::OperationFailed,
        "That commit is no longer available in this repository.",
    );

    // What cannot be saved is refused before the user is asked where to.
    let mut plain = f.sample().await;
    plain["path"] = json!(".gitattributes");
    for (request, message) in [
        (gone, "That commit is no longer available in this repository."),
        (plain, "The selected historical file is not a Git LFS pointer."),
    ] {
        refused(
            f.call(1, REPOSITORY_SAVE_LFS_PAYLOAD, request).await,
            ErrorCode::OperationFailed,
            message,
        );
    }
    assert!(f.app.shell.save_dialogs().is_empty());
}

/// Only Git itself can say that there is no Git LFS. A hook manager or a script that Git LFS runs can
/// fail with the same words, and then the user has to see them.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_initialization_says_what_failed() {
    use std::os::unix::fs::PermissionsExt;
    let (repository, ..) = pointer_repository(b"payload").await;
    let programs = repository.sibling("programs");
    std::fs::create_dir(&programs).unwrap();
    let mut environment = isolated_environment();
    let inherited = environment.get("PATH").cloned().unwrap_or_default();
    environment.set(
        "PATH",
        std::env::join_paths(std::iter::once(programs.clone()).chain(std::env::split_paths(&inherited))).unwrap(),
    );
    let runner = Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    }));
    let app = TestBackend::builder().main_windows(&[1, 2, 3]).runner(runner).build();
    let id = app.open_trusted(1, &repository).await.id;
    let f = Fixture { app, repository, id };
    let program = programs.join("git-lfs");
    for (script, message) in [
        (
            "echo 'pre-push: husky: command not found' >&2; exit 2",
            "Git LFS could not be initialized. pre-push: husky: command not found",
        ),
        (
            "echo \"git: 'lfs' is not a git command. See 'git --help'.\" >&2; exit 1",
            "Git LFS is not installed. Install git-lfs and retry.",
        ),
    ] {
        // Written by another process: a file this one has open for writing could not be executed.
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\"", "sh", script])
            .arg(&program)
            .status()
            .unwrap();
        assert!(written.success());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let accepted = f
            .start(REPOSITORY_START_LFS_INITIALIZATION, json!({ "id": f.id }))
            .await;
        let failed = f.finish(&accepted).await;
        assert_eq!(failed.status, OperationStatus::Failed);
        assert_eq!(failed.message, message);
    }
}

#[tokio::test]
async fn a_bare_repository_has_no_lfs_working_tree() {
    let f = Fixture::over(TempRepo::init_bare().await).await;
    refused(
        f.call(1, REPOSITORY_START_LFS_INITIALIZATION, json!({ "id": f.id }))
            .await,
        ErrorCode::Unavailable,
        "A bare repository has no Git LFS working tree.",
    );
    refused(
        f.call(1, REPOSITORY_GET_LFS_CONTEXT, json!({ "id": f.id })).await,
        ErrorCode::Unavailable,
        "This repository has no working tree.",
    );
}

/// What the LFS server holds and how it misbehaves.
#[derive(Default)]
struct ServerState {
    origin: Mutex<String>,
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Path and owner of each lock; its identifier is 100 plus its position when it was made.
    locks: Mutex<Vec<(String, String, String)>>,
    requests: Mutex<Vec<String>>,
    /// Ask for credentials nobody has.
    reject: AtomicBool,
    /// Send one byte of an object and then nothing.
    slow: AtomicBool,
    /// Send other bytes of the right length.
    corrupt: AtomicBool,
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct Reply {
    status: u16,
    /// The length that is announced, which a stalled answer does not reach.
    length: usize,
    body: Vec<u8>,
}

impl Reply {
    fn bytes(body: Vec<u8>) -> Self {
        let length = body.len();
        Self {
            status: 200,
            length,
            body,
        }
    }

    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            ..Self::bytes(value.to_string().into_bytes())
        }
    }
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace().map(str::to_owned);
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default().to_owned();
    let (mut length, mut chunked) = (0, false);
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().map_err(std::io::Error::other)?,
            "transfer-encoding" => chunked = value.trim().eq_ignore_ascii_case("chunked"),
            _ => {}
        }
    }
    let mut body = Vec::new();
    while chunked {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let size = usize::from_str_radix(line.trim(), 16).map_err(std::io::Error::other)?;
        let mut chunk = vec![0; size + 2];
        stream.read_exact(&mut chunk).await?;
        body.extend_from_slice(&chunk[..size]);
        chunked = size > 0;
    }
    if length > 0 {
        body.resize(length, 0);
        stream.read_exact(&mut body).await?;
    }
    Ok(Some(Request { method, path, body }))
}

impl ServerState {
    fn answer(&self, request: &Request) -> Reply {
        let path = request.path.as_str();
        self.requests.lock().unwrap().push(format!("{} {path}", request.method));
        if self.reject.load(Ordering::SeqCst) {
            return Reply::json(401, &json!({ "message": "Authentication required" }));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if path.ends_with("/objects/batch") {
            return Reply::json(200, &self.batch(&body));
        }
        if let Some(oid) = path.strip_prefix("/objects/") {
            let mut objects = self.objects.lock().unwrap();
            if request.method == "PUT" {
                objects.insert(oid.to_owned(), request.body.clone());
                return Reply::bytes(Vec::new());
            }
            let Some(bytes) = objects.get(oid).cloned() else {
                return Reply::json(404, &json!({ "message": "Object not found" }));
            };
            let length = bytes.len();
            if self.slow.load(Ordering::SeqCst) {
                return Reply {
                    length,
                    ..Reply::bytes(bytes[..1].to_vec())
                };
            }
            return Reply::bytes(if self.corrupt.load(Ordering::SeqCst) {
                vec![0x19; length]
            } else {
                bytes
            });
        }
        self.locks(request, &body)
    }

    fn locks(&self, request: &Request, body: &Value) -> Reply {
        let path = request.path.as_str();
        let mut locks = self.locks.lock().unwrap();
        let shown = |(id, path, owner): &(String, String, String)| {
            json!({
                "id": id, "path": path, "locked_at": "2026-01-02T03:04:05Z", "owner": { "name": owner },
            })
        };
        if path.ends_with("/locks/verify") {
            let list = |ours: bool| -> Vec<Value> {
                locks
                    .iter()
                    .filter(|lock| (lock.2 == "alice") == ours)
                    .map(shown)
                    .collect()
            };
            let both = json!({ "ours": list(true), "theirs": list(false), "next_cursor": "" });
            return Reply::json(200, &both);
        }
        if path.ends_with("/locks") && request.method == "GET" {
            let list: Vec<Value> = locks.iter().map(shown).collect();
            return Reply::json(200, &json!({ "locks": list, "next_cursor": "" }));
        }
        if path.ends_with("/locks") {
            let wanted = body["path"].as_str().unwrap_or_default().to_owned();
            let lock = ((locks.len() + 100).to_string(), wanted, "alice".to_owned());
            let answer = json!({ "lock": shown(&lock) });
            locks.push(lock);
            return Reply::json(201, &answer);
        }
        let owned = locks
            .iter()
            .position(|(id, _, owner)| path.ends_with(&format!("/locks/{id}/unlock")) && owner == "alice");
        match owned {
            Some(position) if body["force"] != true => {
                Reply::json(200, &json!({ "lock": shown(&locks.remove(position)) }))
            }
            _ => Reply::json(403, &json!({ "message": "Not your lock" })),
        }
    }

    fn batch(&self, body: &Value) -> Value {
        let action = if body["operation"] == "upload" {
            "upload"
        } else {
            "download"
        };
        let origin = self.origin.lock().unwrap().clone();
        let stored = self.objects.lock().unwrap();
        let answer = |item: &Value| {
            let oid = item["oid"].as_str().unwrap_or_default();
            let mut answer = json!({ "oid": oid, "size": item["size"], "authenticated": true });
            if action == "download" && !stored.contains_key(oid) {
                answer["error"] = json!({ "code": 404, "message": "Object not found" });
            } else {
                answer["actions"] = json!({ action: { "href": format!("{origin}/objects/{oid}") } });
            }
            answer
        };
        let objects: Vec<Value> = body["objects"].as_array().into_iter().flatten().map(answer).collect();
        json!({ "transfer": "basic", "objects": objects })
    }
}

/// Answers one request and closes the connection; a stalled answer waits for the client.
async fn serve(stream: TcpStream, state: Arc<ServerState>) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let reply = state.answer(&request);
    let challenge = if reply.status == 401 {
        "WWW-Authenticate: Basic realm=\"fixture\"\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {} Fixture\r\nContent-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\nConnection: close\r\n{challenge}\r\n",
        reply.status, reply.length
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&reply.body).await?;
    stream.flush().await?;
    if reply.body.len() < reply.length {
        let mut rest = [0; 64];
        while stream.read(&mut rest).await? > 0 {}
    }
    stream.shutdown().await
}

/// Runs Git with the installed Git LFS. `None`, after saying so, when there is none.
async fn lfs_runner(test: &str) -> Option<Arc<GitRunner>> {
    let mut environment = isolated_environment();
    if let Some(directory) = std::env::var_os("GW_TEST_GIT_LFS_DIR") {
        let inherited = environment.get("PATH").cloned().unwrap_or_default();
        let directories = std::iter::once(directory.into()).chain(std::env::split_paths(&inherited));
        environment.set("PATH", std::env::join_paths(directories).unwrap());
    }
    environment.set("GIT_LFS_SKIP_SMUDGE", "1");
    environment.set("NO_PROXY", "127.0.0.1");
    environment.set("no_proxy", "127.0.0.1");
    let runner = Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    }));
    let version = git_args!["lfs", "version"];
    if runner.run(&version, RunOptions::new(temporary_root())).await.is_err() {
        eprintln!("skipped {test}: Git LFS is not installed (set GW_TEST_GIT_LFS_DIR to its directory)");
        return None;
    }
    Some(runner)
}

/// A trusted repository with one committed pointer whose payload only the server has.
struct Remote {
    f: Fixture,
    server: Arc<ServerState>,
    accept: JoinHandle<()>,
    origin: String,
    payload: Vec<u8>,
    pointer: String,
    oid: String,
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Remote {
    async fn new(test: &str) -> Option<Self> {
        let runner = lfs_runner(test).await?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = Arc::new(ServerState::default());
        *server.origin.lock().unwrap() = origin.clone();
        let accept = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                // Connections end with this task: aborting it drops them.
                let mut connections = JoinSet::new();
                while let Ok((stream, _)) = listener.accept().await {
                    // A client may go away at any time.
                    connections.spawn(serve(stream, Arc::clone(&server)));
                }
            }
        });
        let payload = vec![0x5a_u8; 32_768];
        let (repository, pointer, oid) = pointer_repository(&payload).await;
        server.objects.lock().unwrap().insert(oid.clone(), payload.clone());
        let url = format!("{origin}/org/repo.git");
        repository.git(&["remote", "add", "origin", &url]).await;
        repository.git(&["config", "lfs.url", &format!("{url}/info/lfs")]).await;
        let app = TestBackend::builder().main_windows(&[1, 2, 3]).runner(runner).build();
        app.backend.set_automatic_fetch(false).await.unwrap();
        let id = app.open_trusted(1, &repository).await.id;
        Some(Self {
            f: Fixture { app, repository, id },
            server,
            accept,
            origin,
            payload,
            pointer,
            oid,
        })
    }

    fn requests(&self) -> Vec<String> {
        self.server.requests.lock().unwrap().clone()
    }

    fn hooks(&self) -> Vec<String> {
        let hooks = std::fs::read_dir(self.f.repository.git_dir().join("hooks"));
        let mut names: Vec<String> = hooks
            .into_iter()
            .flatten()
            .map(|entry| text(&entry.unwrap().path()))
            .collect();
        names.sort();
        names
    }

    async fn configuration(&self) -> String {
        self.f.repository.git(&["config", "--local", "--list"]).await
    }
}

fn fetch() -> Value {
    json!({ "kind": "fetch", "remote": "origin" })
}

#[tokio::test]
async fn retrieves_one_missing_historical_payload_and_preserves_pointers_refs_hooks_and_index() {
    let Some(r) = Remote::new("the payload retrieval test").await else {
        return;
    };
    let f = &r.f;
    let before = f.repository.git(&["status", "--porcelain=v2"]).await;
    let head = f.repository.head().await;
    let hooks = r.hooks();
    assert_eq!(f.lfs_file().await["history"]["payloadState"], "missing");
    assert!(r.requests().is_empty());
    let destination = f.repository.sibling("saved.bin");
    let result = f.finish(&f.start_save(&destination).await).await;
    succeeded(&result);
    assert_eq!(result.result.unwrap().value["sha256"], r.oid.as_str());
    assert_eq!(std::fs::read(&destination).unwrap(), r.payload);
    assert_eq!(f.repository.read("sample.bin"), r.pointer);
    assert_eq!(f.repository.git(&["status", "--porcelain=v2"]).await, before);
    assert_eq!(f.repository.head().await, head);
    assert_eq!(r.hooks(), hooks);
}

#[tokio::test]
async fn tracks_patterns_transfers_objects_and_verifies_lock_ownership_before_unlocking() {
    let Some(r) = Remote::new("the tracking, transfer and lock test").await else {
        return;
    };
    let f = &r.f;
    let head = f.repository.head().await;
    let context = f.lfs_context().await;
    let rule = json!({ "pattern": "*.bin", "source": ".gitattributes", "lockable": false });
    assert!(context["patterns"].as_array().unwrap().contains(&rule));
    assert!(r.requests().is_empty());
    let endpoint = format!("{}/org/repo.git/info/lfs", r.origin);
    assert_eq!(context["remotes"][0]["endpoint"], endpoint);
    assert_eq!(context["remotes"][0]["pushUrl"], endpoint);

    let accepted = f
        .start(REPOSITORY_START_LFS_INITIALIZATION, json!({ "id": f.id }))
        .await;
    assert_eq!(
        (accepted.title.as_str(), accepted.command.as_str()),
        ("Initialize Git LFS", "git lfs install --local")
    );
    let initialized = f.finish(&accepted).await;
    succeeded(&initialized);
    assert_eq!(initialized.message, "Initialized Git LFS for this repository.");
    let hook = std::fs::read_to_string(f.repository.git_dir().join("hooks/pre-push")).unwrap();
    assert!(hook.contains("git lfs pre-push"));

    let tracked = f
        .act(json!({ "kind": "track", "pattern": "*.psd", "lockable": true }))
        .await;
    succeeded(&tracked);
    assert_eq!(tracked.title, "Git LFS track");
    let stale = f
        .act_on(&context["snapshot"], json!({ "kind": "untrack", "pattern": "*.bin" }))
        .await;
    assert_eq!(stale.status, OperationStatus::Failed);
    assert!(stale.message.contains("changed"));
    succeeded(&f.act(json!({ "kind": "untrack", "pattern": "*.psd" })).await);

    succeeded(&f.act(fetch()).await);
    let cached = object_path(&f.repository.git_dir().join("lfs/objects"), &r.oid);
    let damaged = vec![1_u8; r.payload.len()];
    std::fs::write(&cached, &damaged).unwrap();
    let can_refetch = f.lfs_context().await["supportsRefetch"] == true;
    let before = r.requests().len();
    let refetched = f
        .act(json!({ "kind": "fetch", "remote": "origin", "refetch": true }))
        .await;
    if can_refetch {
        succeeded(&refetched);
        assert_eq!(std::fs::read(&cached).unwrap(), r.payload);
    } else {
        assert_eq!(refetched.status, OperationStatus::Failed);
        assert!(refetched.message.contains("does not support"));
        assert_eq!(r.requests().len(), before);
        assert_eq!(std::fs::read(&cached).unwrap(), damaged);
        std::fs::write(&cached, &r.payload).unwrap();
    }

    r.server.objects.lock().unwrap().clear();
    succeeded(&f.act(json!({ "kind": "push", "remote": "origin" })).await);
    assert_eq!(r.server.objects.lock().unwrap().get(&r.oid), Some(&r.payload));

    succeeded(
        &f.act(json!({ "kind": "lock", "remote": "origin", "path": "sample.bin" }))
            .await,
    );
    let (id, path, _) = r.server.locks.lock().unwrap()[0].clone();
    assert_eq!(path, "sample.bin");
    let result = f.act(json!({ "kind": "locks", "remote": "origin" })).await;
    succeeded(&result);
    let listed = result.result.unwrap();
    assert_eq!(listed.kind, "lfs-locks");
    assert_eq!(listed.value["locks"].as_array().unwrap().len(), 1);
    assert_eq!(listed.value["locks"][0]["ours"], true);
    assert_eq!(listed.value["locks"][0]["path"], "sample.bin");

    let unlock = json!({ "kind": "unlock", "remote": "origin", "path": path, "lockId": id });
    r.server.locks.lock().unwrap()[0].2 = "bob".to_owned();
    assert_eq!(f.act(unlock.clone()).await.status, OperationStatus::Failed);
    assert_eq!(r.server.locks.lock().unwrap().len(), 1);
    r.server.locks.lock().unwrap()[0].2 = "alice".to_owned();
    succeeded(&f.act(unlock).await);
    assert!(r.server.locks.lock().unwrap().is_empty());
    assert_eq!(f.repository.head().await, head);
    assert_eq!(f.repository.read("sample.bin"), r.pointer);
}

#[tokio::test]
async fn handles_authentication_missing_and_corrupt_objects_and_cancellation_without_a_partial_destination() {
    let Some(r) = Remote::new("the failure and cancellation test").await else {
        return;
    };
    let f = &r.f;
    r.server.objects.lock().unwrap().clear();
    assert_eq!(f.act(fetch()).await.status, OperationStatus::Failed);
    r.server
        .objects
        .lock()
        .unwrap()
        .insert(r.oid.clone(), r.payload.clone());

    r.server.corrupt.store(true, Ordering::SeqCst);
    let destination = f.repository.sibling("save.bin");
    let corrupt = f.finish(&f.start_save(&destination).await).await;
    assert_eq!(corrupt.status, OperationStatus::Failed);
    assert!(!destination.exists());
    r.server.corrupt.store(false, Ordering::SeqCst);

    r.server.slow.store(true, Ordering::SeqCst);
    let already = r.requests().len();
    let accepted = f.start_save(&destination).await;
    f.eventually("the download starts", || {
        r.requests()[already..]
            .iter()
            .any(|request| request.starts_with("GET /objects/"))
    })
    .await;
    // The download can take as long as it likes: the repository is free for other work meanwhile.
    assert_eq!(accepted.shares_repository, Some(true));
    let beside = f
        .start(REPOSITORY_START_LFS_INITIALIZATION, json!({ "id": f.id }))
        .await;
    succeeded(&f.finish(&beside).await);
    assert_eq!(f.find(1, &accepted).unwrap().status, OperationStatus::Running);
    f.ask(REPOSITORY_CANCEL_OPERATION, json!({ "operationId": accepted.id }))
        .await;
    assert_eq!(f.finish(&accepted).await.status, OperationStatus::Cancelled);
    assert!(!destination.exists());
    assert_eq!(f.repository.read("sample.bin"), r.pointer);

    // Last, because Git LFS remembers in the repository that the server asked for credentials.
    r.server.reject.store(true, Ordering::SeqCst);
    let configuration = r.configuration().await;
    let first = f.lfs_context().await;
    assert_eq!(r.configuration().await, configuration);
    assert_eq!(f.lfs_context().await, first);
    let rejected = f.act(json!({ "kind": "locks", "remote": "origin" })).await;
    assert_eq!(rejected.status, OperationStatus::Failed);
    assert_eq!(
        rejected.failure_reason,
        Some(FailureReason::Authentication),
        "{rejected:?}"
    );
    assert_eq!(f.act(fetch()).await.status, OperationStatus::Failed);
}

#[tokio::test]
async fn honors_custom_storage_and_refuses_attributes_symlinks_and_externally_retargeted_remotes() {
    let Some(r) = Remote::new("the custom storage test").await else {
        return;
    };
    let f = &r.f;
    let storage = f.repository.sibling("cache");
    let object = object_path(&storage.join("objects"), &r.oid);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, &r.payload).unwrap();
    f.repository.git(&["config", "lfs.storage", &text(&storage)]).await;
    assert_eq!(f.lfs_file().await["history"]["payloadState"], "available");
    let context = f.lfs_context().await;
    f.repository
        .git(&["remote", "set-url", "origin", &format!("{}/org/other.git", r.origin)])
        .await;
    assert_eq!(
        f.act_on(&context["snapshot"], fetch()).await.status,
        OperationStatus::Failed
    );
    assert!(r.requests().is_empty());
    #[cfg(unix)]
    {
        let external = f.repository.sibling("attributes");
        std::fs::write(&external, "retained\n").unwrap();
        let attributes = f.repository.path.join(".gitattributes");
        std::fs::remove_file(&attributes).unwrap();
        std::os::unix::fs::symlink(&external, &attributes).unwrap();
        refused(
            f.call(1, REPOSITORY_GET_LFS_CONTEXT, json!({ "id": f.id })).await,
            ErrorCode::Unavailable,
            "regular file",
        );
        assert_eq!(std::fs::read_to_string(&external).unwrap(), "retained\n");
    }
}

#[tokio::test]
async fn reads_nested_global_and_info_tracking_rules_without_changing_config_or_hooks() {
    let Some(r) = Remote::new("the tracking rules test").await else {
        return;
    };
    let f = &r.f;
    f.repository
        .write("assets/.gitattributes", "*.wav filter=lfs diff=lfs merge=lfs -text\n");
    let info = f.repository.git_dir().join("info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), "*.raw filter=lfs -text\n").unwrap();
    let global = f.repository.sibling("global-attributes");
    std::fs::write(&global, "*.global filter=lfs -text\n").unwrap();
    f.repository
        .git(&["config", "core.attributesFile", &text(&global)])
        .await;
    let (configuration, hooks) = (r.configuration().await, r.hooks());
    let context = f.lfs_context().await;
    let patterns: Vec<&str> = context["patterns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["pattern"].as_str().unwrap())
        .collect();
    for pattern in ["*.bin", "assets/*.wav", "*.raw", "*.global"] {
        assert!(patterns.contains(&pattern), "{pattern} in {patterns:?}");
    }
    assert_eq!(f.lfs_context().await, context);
    assert_eq!(r.configuration().await, configuration);
    assert_eq!(r.hooks(), hooks);
    assert!(r.requests().is_empty());
}
