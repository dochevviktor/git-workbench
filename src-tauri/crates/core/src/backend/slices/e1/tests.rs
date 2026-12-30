//! Tests of the read slice, through the router as a window calls it.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::backend::testing::TestBackend;
use crate::backend::{CommitDetailsTab, InspectionRequest, InspectorTheme};
use crate::error::{BackendError, ErrorCode, GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, WindowKind};
use crate::repositories::file_history::RepositoryHistoryScope;
use crate::testing::contract::sample;
use crate::testing::{test_runner, TempRepo};

type Answer = std::result::Result<Value, BackendError>;

const CANCELLED: &str = "The Git operation was cancelled.";
const HISTORY_GONE: &str = "That historical revision is no longer available.";
const REVISION_GONE: &str = "That commit is no longer available in this repository.";
const NOT_OPEN: &str = "That repository tab is not open in this window.";

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[track_caller]
fn refused(answer: Answer, code: ErrorCode, message: &str) {
    let error = answer.expect_err("a refusal");
    assert_eq!((error.code, error.message.as_str()), (code, message));
}

/// The installed Git. While `held` names a word, commands that contain it wait until they are
/// cancelled or released.
struct Probe {
    inner: Arc<dyn GitRun>,
    held: Mutex<Option<String>>,
    arrived: Mutex<usize>,
    cancelled: Mutex<usize>,
    release: Notify,
}

/// Counts a held command as cancelled when it ends before its release. A read runs several commands
/// at once, and the first one to see the cancellation ends the others without asking them.
struct Held<'a> {
    cancelled: &'a Mutex<usize>,
    released: bool,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if !self.released {
            *self.cancelled.lock().unwrap() += 1;
        }
    }
}

#[async_trait]
impl GitRun for Probe {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let word = self.held.lock().unwrap().clone();
        if word.is_some_and(|word| args.iter().any(|argument| argument.contains(&word))) {
            let released = self.release.notified();
            *self.arrived.lock().unwrap() += 1;
            let token = options.cancel.clone().unwrap_or_default();
            let mut held = Held {
                cancelled: &self.cancelled,
                released: false,
            };
            tokio::select! {
                () = token.cancelled() => return Err(GitError::Cancelled.into()),
                () = released => held.released = true,
            }
        }
        self.inner.run(args, options).await
    }
}

/// A backend over a probe, with one trusted repository open in window 1.
struct Fixture {
    app: Arc<TestBackend>,
    probe: Arc<Probe>,
    repository: TempRepo,
    id: String,
}

impl Fixture {
    async fn new() -> Self {
        let repository = TempRepo::with_commit().await;
        let probe = Arc::new(Probe {
            inner: test_runner(),
            held: Mutex::default(),
            arrived: Mutex::default(),
            cancelled: Mutex::default(),
            release: Notify::new(),
        });
        let runner: Arc<dyn GitRun> = probe.clone();
        let app = Arc::new(TestBackend::builder().runner(runner).build());
        let id = app.open_trusted(1, &repository).await.id;
        Self {
            app,
            probe,
            repository,
            id,
        }
    }

    async fn call(&self, channel: &str, payload: Value) -> Answer {
        self.app.call(1, channel, payload).await
    }

    /// Sends the request on a task of its own, as the shell does.
    fn send(&self, channel: &'static str, payload: Value) -> tokio::task::JoinHandle<Answer> {
        let app = Arc::clone(&self.app);
        tokio::spawn(async move { app.call(1, channel, payload).await })
    }

    fn hold(&self, word: Option<&str>) {
        *self.probe.held.lock().unwrap() = word.map(str::to_owned);
        if word.is_none() {
            self.probe.release.notify_waiters();
        }
    }

    /// Waits until the probe has held `count` commands in total.
    async fn arrived(&self, count: usize) {
        let probe = &self.probe;
        let arrived = || (*probe.arrived.lock().unwrap() >= count).then_some(());
        assert!(self.app.eventually(arrived).await.is_some(), "{count} commands");
    }

    fn cancelled(&self) -> usize {
        *self.probe.cancelled.lock().unwrap()
    }

    fn working(&self) -> Value {
        json!({ "id": self.id, "includeUntracked": true, "includeIgnored": false })
    }

    fn history(&self) -> Value {
        json!({ "id": self.id, "offset": 0, "limit": 50 })
    }

    fn search(&self, read_id: &str) -> Value {
        let mut request = self.history();
        request["filter"] = json!({ "kind": "commit-search", "query": "slow-investigation" });
        request["readId"] = json!(read_id);
        request
    }

    fn diff(&self, target: Value) -> Value {
        json!({ "id": self.id, "target": target, "whitespace": "normal" })
    }

    fn commit_diff(&self, commit_id: &str, path: &str, previous_path: Option<&str>) -> Value {
        self.diff(json!({ "kind": "commit", "commitId": commit_id, "path": path, "previousPath": previous_path }))
    }

    fn working_diff(&self, area: &str, path: &str) -> Value {
        self.diff(json!({ "kind": "working", "area": area, "path": path, "previousPath": null }))
    }

    fn at(&self, commit_id: &str, path: &str) -> Value {
        json!({ "id": self.id, "commitId": commit_id, "path": path })
    }

    async fn save(&self, commit_id: &str, path: &str, destination: &Path) -> Answer {
        self.app.shell.reply_save(Some(destination.to_path_buf()));
        self.call(REPOSITORY_SAVE_REVISION_FILE, self.at(commit_id, path)).await
    }

    async fn context(&self, request: InspectionRequest) -> Answer {
        let context = self.app.backend.inspector_context(1_u32, &request).await;
        context.map_err(|error| error.as_expected().expect("an expected failure").clone())
    }
}

fn texts<'a>(list: &'a Value, key: &str) -> Vec<&'a str> {
    let list = list.as_array().unwrap().iter();
    list.map(|entry| entry[key].as_str().unwrap()).collect()
}

// history-service.test.ts

#[tokio::test]
async fn cancels_only_the_owning_search_including_immediate_cancellation_and_window_disposal() {
    let f = Fixture::new().await;
    f.hold(Some("slow-investigation"));
    let read_id = uuid();
    let pending = f.send(REPOSITORY_GET_HISTORY, f.search(&read_id));
    f.arrived(1).await;
    let cancel = json!({ "id": f.id, "readId": read_id });
    let elsewhere: Answer = f.app.call(2, REPOSITORY_CANCEL_INVESTIGATION, cancel.clone()).await;
    assert_eq!(elsewhere.unwrap(), Value::Null);
    assert_eq!(f.cancelled(), 0);
    f.call(REPOSITORY_CANCEL_INVESTIGATION, cancel).await.unwrap();
    refused(pending.await.unwrap(), ErrorCode::OperationFailed, CANCELLED);
    assert_eq!(f.cancelled(), 1);

    // Both requests start on this task, in this order: the search is entered before it waits.
    let read_id = uuid();
    let (immediate, cancelled) = tokio::join!(
        biased;
        f.call(REPOSITORY_GET_HISTORY, f.search(&read_id)),
        f.call(REPOSITORY_CANCEL_INVESTIGATION, json!({ "id": f.id, "readId": read_id })),
    );
    assert_eq!(cancelled.unwrap(), Value::Null);
    refused(immediate, ErrorCode::OperationFailed, CANCELLED);
    assert_eq!(*f.probe.arrived.lock().unwrap(), 1, "the search never reached Git");

    let closed = f.send(REPOSITORY_GET_HISTORY, f.search(&uuid()));
    f.arrived(2).await;
    f.app.backend.dispose_window(1);
    refused(closed.await.unwrap(), ErrorCode::OperationFailed, CANCELLED);
    assert_eq!(f.cancelled(), 2);
}

#[tokio::test]
async fn slow_reads_of_one_tab_leave_the_other_tabs_their_places() {
    let f = Fixture::new().await;
    let other = TempRepo::with_commit().await;
    let other_id = f.app.open_trusted(1, &other).await.id;
    f.hold(Some("slow-investigation"));
    let slow: Vec<_> = (0..4)
        .map(|_| f.send(REPOSITORY_GET_HISTORY, f.search(&uuid())))
        .collect();
    f.arrived(4).await;
    refused(
        f.call(REPOSITORY_GET_HISTORY, f.history()).await,
        ErrorCode::Unavailable,
        "Cancel an investigation before starting another.",
    );
    let request = json!({ "id": other_id, "offset": 0, "limit": 50 });
    let page = f.call(REPOSITORY_GET_HISTORY, request).await.unwrap();
    assert_eq!(page["commits"].as_array().unwrap().len(), 1);
    f.hold(None);
    for read in slow {
        read.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn an_investigation_that_takes_too_long_is_not_called_cancelled() {
    for (channel, request) in [
        (REPOSITORY_GET_HISTORY, None),
        (REPOSITORY_GET_FILE_HISTORY, Some("file.txt")),
        (REPOSITORY_GET_BLAME, Some("file.txt")),
    ] {
        let f = Fixture::new().await;
        let commit = f.repository.head().await;
        f.hold(Some(if request.is_some() { "file.txt" } else { "for-each-ref" }));
        let request = request.map_or_else(|| f.history(), |path| f.at(&commit, path));
        let slow = f.send(channel, request);
        f.arrived(1).await;
        // The clock stands still for everything but this limit.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(21)).await;
        tokio::time::resume();
        refused(
            slow.await.unwrap(),
            ErrorCode::OperationFailed,
            "Git took too long to respond.",
        );
        assert!(f.cancelled() > 0, "{channel}");
    }
}

#[tokio::test]
async fn an_expired_reflog_invents_no_lost_revision() {
    let f = Fixture::new().await;
    let base = f.repository.head().await;
    let lost = f.repository.commit_file("file.txt", "lost\n", "lost").await;
    f.repository.git(&["reset", "--quiet", "--hard", &base]).await;
    f.repository
        .git(&["reflog", "expire", "--expire=now", "--expire-unreachable=now", "--all"])
        .await;
    f.repository.git(&["prune", "--expire=now"]).await;
    let mut request = f.history();
    request["mode"] = json!("reflog");
    let page = f.call(REPOSITORY_GET_HISTORY, request).await.unwrap();
    assert_eq!(texts(&page["commits"], "id"), [base.as_str()]);
    refused(
        f.call(REPOSITORY_GET_FILE_HISTORY, f.at(&lost, "file.txt")).await,
        ErrorCode::OperationFailed,
        HISTORY_GONE,
    );
    assert_eq!(f.repository.head().await, base);
}

// revision-service.test.ts

#[tokio::test]
async fn refuses_a_revision_path_that_is_not_a_committed_directory_or_blob() {
    let f = Fixture::new().await;
    let commit = f.repository.head().await;
    // The contract refuses `../` before the service sees it.
    refused(
        f.call(REPOSITORY_GET_REVISION_TREE, f.at(&commit, "../")).await,
        ErrorCode::InvalidRequest,
        "The request was not valid.",
    );
    for (channel, path, message) in [
        (
            REPOSITORY_GET_REVISION_TREE,
            "file.txt",
            "The selected revision path is not a folder.",
        ),
        (
            REPOSITORY_GET_REVISION_BLOB,
            "missing.txt",
            "The selected revision path is not available.",
        ),
    ] {
        refused(
            f.call(channel, f.at(&commit, path)).await,
            ErrorCode::OperationFailed,
            message,
        );
    }
}

#[tokio::test]
async fn a_merge_is_compared_with_its_first_parent_and_keeps_both_parents() {
    let f = Fixture::new().await;
    let repository = &f.repository;
    repository.git(&["switch", "--quiet", "-c", "feature"]).await;
    let feature = repository.commit_file("feature.txt", "feature\n", "feature").await;
    repository.git(&["switch", "--quiet", "main"]).await;
    let main = repository.commit_file("main.txt", "main\n", "main").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "merge", "feature"])
        .await;
    let merge = repository.head().await;
    let request = json!({ "id": f.id, "commitId": merge });
    let changes = f.call(REPOSITORY_GET_COMMIT_CHANGES, request).await.unwrap();
    assert_eq!(texts(&changes["changes"], "path"), ["feature.txt"]);
    let tree = f.call(REPOSITORY_GET_REVISION_TREE, f.at(&merge, "")).await.unwrap();
    assert_eq!(texts(&tree["entries"], "path"), ["feature.txt", "file.txt", "main.txt"]);
    let page = f.call(REPOSITORY_GET_HISTORY, f.history()).await.unwrap();
    assert_eq!(page["commits"][0]["parents"], json!([main, feature]));
    assert_eq!(page["head"]["commit"], json!(merge));
}

// file-history-service.test.ts

#[tokio::test]
async fn follows_a_committed_rename_through_history_diff_and_blame() {
    let f = Fixture::new().await;
    f.repository.git(&["mv", "--", "file.txt", "renamed café.txt"]).await;
    f.repository.git(&["commit", "--quiet", "-m", "rename"]).await;
    let rename = f.repository.head().await;
    let path = "renamed café.txt";
    let history = f.call(REPOSITORY_GET_FILE_HISTORY, f.at(&rename, path)).await.unwrap();
    assert_eq!(texts(&history["revisions"], "path"), [path, "file.txt"]);
    let request = f.commit_diff(&rename, path, Some("file.txt"));
    assert_eq!(f.call(REPOSITORY_GET_DIFF, request).await.unwrap()["state"], "text");
    let blame = f.call(REPOSITORY_GET_BLAME, f.at(&rename, path)).await.unwrap();
    assert_eq!(texts(&blame["lines"], "originalPath"), ["file.txt"]);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn saves_exact_historical_bytes_outside_the_checkout_and_refuses_linked_destinations() {
    let f = Fixture::new().await;
    let bytes = [0xff, 0, 13, 10, 97, 13, 10];
    let commit = f.repository.commit_file("dir/bytes.dat", bytes, "bytes").await;
    let local = f.repository.write("dir/bytes.dat", "local work");
    let sibling = |name: &str| f.repository.sibling(name);
    let target = sibling("export.dat");
    let saved = f.save(&commit, "dir/bytes.dat", &target).await.unwrap();
    assert_eq!(
        saved,
        json!({ "status": "saved", "path": target.to_string_lossy(), "byteLength": 7, "message": "Historical file saved." })
    );
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    let (_, dialog) = f.app.shell.save_dialogs()[0].clone();
    assert_eq!(dialog.title.as_deref(), Some("Save Historical File"));
    assert_eq!(dialog.default_path.as_deref(), Some(Path::new("bytes.dat")));

    // Another worktree of the repository is somebody's work as well.
    let linked = sibling("linked");
    f.repository
        .git(&["worktree", "add", "--quiet", "--detach", linked.to_str().unwrap()])
        .await;
    std::fs::write(linked.join("dir/bytes.dat"), "linked work").unwrap();
    std::fs::hard_link(&local, sibling("hard")).unwrap();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut destinations = vec![
        (
            local.clone(),
            "Save the historical file outside this repository and its worktrees.",
        ),
        (sibling("hard"), "Choose a regular destination file without links."),
    ];
    destinations.push((linked.join("dir/bytes.dat"), destinations[0].1));
    destinations.push((linked.join("new"), destinations[0].1));
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&f.repository.path, sibling("alias")).unwrap();
        symlink(&local, sibling("symbolic")).unwrap();
        destinations.push((sibling("alias/dir/bytes.dat"), destinations[0].1));
        destinations.push((sibling("symbolic"), destinations[1].1));
    }
    for (destination, message) in destinations {
        refused(
            f.save(&commit, "dir/bytes.dat", &destination).await,
            ErrorCode::InvalidRequest,
            message,
        );
    }
    assert_eq!(f.repository.read("dir/bytes.dat"), "local work");
    let kept = std::fs::read_to_string(linked.join("dir/bytes.dat")).unwrap();
    assert_eq!(kept, "linked work");

    f.app.shell.reply_save(None);
    let cancelled = f
        .call(REPOSITORY_SAVE_REVISION_FILE, f.at(&commit, "dir/bytes.dat"))
        .await;
    assert_eq!(
        cancelled.unwrap(),
        json!({ "status": "cancelled", "path": null, "byteLength": 0, "message": "Save cancelled." })
    );
    f.app.backend.close(1_u32, &f.id).await.unwrap();
    refused(
        f.save(&commit, "dir/bytes.dat", &sibling("closed")).await,
        ErrorCode::RepositoryNotOpen,
        NOT_OPEN,
    );
    assert!(!sibling("closed").exists());
}

#[tokio::test]
async fn says_why_an_old_version_of_a_file_cannot_be_saved() {
    let f = Fixture::new().await;
    let commit = f
        .repository
        .commit_file("dir/large.bin", vec![b'x'; 8 * 1024 * 1024 + 1], "large")
        .await;
    let target = f.repository.sibling("export.dat");
    for (commit, path, message) in [
        (
            "0".repeat(commit.len()),
            "file.txt",
            "That historical revision is no longer available.",
        ),
        (commit.clone(), "dir", "The selected path is not a file."),
        (
            commit.clone(),
            "dir/large.bin",
            "Historical Save As supports files up to 8 MiB.",
        ),
        (
            commit,
            "missing.txt",
            "Git could not read that version of the file. It may not be in the selected commit.",
        ),
    ] {
        refused(
            f.save(&commit, path, &target).await,
            ErrorCode::OperationFailed,
            message,
        );
        assert!(!target.exists());
    }
}

// repository-service.test.ts, p14-performance.test.ts, review-regressions.test.ts

#[tokio::test]
async fn a_working_diff_carries_the_snapshot_that_staging_checks() {
    let f = Fixture::new().await;
    f.repository.write("file.txt", "one changed\ntwo\n");
    let diff = f
        .call(REPOSITORY_GET_DIFF, f.working_diff("unstaged", "file.txt"))
        .await;
    let diff = diff.unwrap();
    let snapshot = diff["snapshot"].as_str().unwrap();
    assert!(snapshot.len() == 64 && snapshot.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let changes = f.call(REPOSITORY_GET_WORKING_CHANGES, f.working()).await.unwrap();
    assert_eq!(texts(&changes["unstaged"], "path"), ["file.txt"]);
}

#[tokio::test]
async fn a_large_diff_is_loaded_only_when_asked_for() {
    let f = Fixture::new().await;
    let lines: String = (0..60_000).map(|index| format!("new line {index}\n")).collect();
    f.repository.write("file.txt", lines);
    let mut request = f.working_diff("unstaged", "file.txt");
    let diff = f.call(REPOSITORY_GET_DIFF, request.clone()).await.unwrap();
    assert_eq!(diff["state"], "too-large");
    request["options"] = json!({ "loadLarge": true });
    let diff = f.call(REPOSITORY_GET_DIFF, request).await.unwrap();
    assert_eq!(diff["state"], "text");
    assert!(diff["content"].as_str().unwrap().contains("+new line 59999"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_name_that_looks_like_a_pattern_is_diffed_alone() {
    let f = Fixture::new().await;
    let names = ["note*.txt", "notes.txt", "[ab].txt", "a.txt", ":(glob)*.txt"];
    for name in names {
        f.repository.write(name, "original\n");
    }
    f.repository.git(&["add", "--all"]).await;
    f.repository.git(&["commit", "--quiet", "-m", "paths"]).await;
    for name in names {
        f.repository.write(name, format!("edited {name}\n"));
    }
    for name in ["note*.txt", "[ab].txt", ":(glob)*.txt"] {
        let diff = f.call(REPOSITORY_GET_DIFF, f.working_diff("unstaged", name)).await;
        let content = diff.unwrap()["content"].as_str().unwrap().to_owned();
        assert_eq!(content.matches("diff --git ").count(), 1, "{name}");
    }
}

// p01-infrastructure.test.ts

#[cfg(unix)]
#[tokio::test]
async fn an_untrusted_repository_shows_its_history_and_runs_none_of_its_programs() {
    let repository = TempRepo::with_commit().await;
    let marker = repository.sibling("program-ran");
    let program = format!("sh -c 'echo ran > {}; cat'", marker.display());
    repository.git(&["config", "core.fsmonitor", &program]).await;
    repository.git(&["config", "filter.fixture.clean", &program]).await;
    repository.write(".gitattributes", "*.txt filter=fixture\n");
    // Of the committed size, so that Git has to compare the filtered content.
    repository.write("file.txt", "two\n");
    let app = TestBackend::new();
    let id = app.open(1, &repository).await.id;
    let history = json!({ "id": id, "offset": 0, "limit": 50 });
    let page: Value = app.call(1, REPOSITORY_GET_HISTORY, history).await.unwrap();
    assert_eq!(page["commits"].as_array().unwrap().len(), 1);
    let working = json!({ "id": id, "includeUntracked": true, "includeIgnored": false });
    let answer: Answer = app.call(1, REPOSITORY_GET_WORKING_CHANGES, working.clone()).await;
    assert_eq!(answer.unwrap_err().code, ErrorCode::RepositoryUntrusted);
    assert!(!marker.exists());
    app.trust(1, &id).await;
    let _: Value = app.call(1, REPOSITORY_GET_WORKING_CHANGES, working).await.unwrap();
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "ran");
}

// p02-sessions.test.ts

#[tokio::test]
async fn never_answers_for_a_closed_repository_when_a_delayed_head_read_completes() {
    let f = Fixture::new().await;
    f.hold(Some("symbolic-ref"));
    let pending = f.send(REPOSITORY_GET_HISTORY, f.history());
    f.arrived(1).await;
    f.app.backend.close(1_u32, &f.id).await.unwrap();
    // Opening the tab again reads HEAD too: hold nothing but what is already held.
    *f.probe.held.lock().unwrap() = None;
    let reopened = f.app.open(1, &f.repository).await;
    f.hold(None);
    refused(
        pending.await.unwrap(),
        ErrorCode::RepositoryNotOpen,
        "That repository tab was closed while it was being read.",
    );
    let open = f.app.backend.list_open_cached(1_u32);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, reopened.id);
}

// One accepted and one refused sample per channel and per inspector context.

#[tokio::test]
async fn a_named_diff_is_superseded_by_name_and_cancelled_by_name() {
    let f = Fixture::new().await;
    let commit = f.repository.head().await;
    let read_id = uuid();
    let mut request = f.commit_diff(&commit, "file.txt", None);
    request["options"] = json!({ "readId": read_id });
    f.hold(Some("diff-tree"));
    let older = f.send(REPOSITORY_GET_DIFF, request.clone());
    f.arrived(1).await;
    let newer = f.send(REPOSITORY_GET_DIFF, request.clone());
    refused(older.await.unwrap(), ErrorCode::OperationFailed, CANCELLED);
    f.arrived(2).await;
    assert_eq!(f.cancelled(), 1);
    let cancel = json!({ "id": f.id, "readId": read_id });
    assert_eq!(f.call(REPOSITORY_CANCEL_DIFF, cancel).await.unwrap(), Value::Null);
    refused(newer.await.unwrap(), ErrorCode::OperationFailed, CANCELLED);
    f.hold(None);
    assert_eq!(f.call(REPOSITORY_GET_DIFF, request).await.unwrap()["state"], "text");
}

/// The commands before and after the patch itself, the lookup of an LFS object included.
#[tokio::test]
async fn a_cancelled_diff_ends_every_command_it_runs() {
    let f = Fixture::new().await;
    let pointer = |digit: &str| {
        let oid = digit.repeat(64);
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 10\n")
    };
    f.repository.commit_file("image.png", pointer("a"), "one").await;
    let commit = f.repository.commit_file("image.png", pointer("b"), "two").await;
    for word in ["^{commit}", "diff-tree", "lfs.storage", "--git-common-dir"] {
        let read_id = uuid();
        let mut request = f.commit_diff(&commit, "image.png", None);
        request["options"] = json!({ "readId": read_id, "includeImages": true });
        f.hold(Some(word));
        let (arrived, cancelled) = (*f.probe.arrived.lock().unwrap(), f.cancelled());
        let pending = f.send(REPOSITORY_GET_DIFF, request);
        f.arrived(arrived + 1).await;
        f.call(REPOSITORY_CANCEL_DIFF, json!({ "id": f.id, "readId": read_id }))
            .await
            .unwrap();
        refused(pending.await.unwrap(), ErrorCode::OperationFailed, CANCELLED);
        assert_eq!(f.cancelled(), cancelled + 1, "{word}");
        f.hold(None);
    }
}

#[tokio::test]
async fn every_channel_accepts_a_contract_request_and_refuses_one_that_cannot_be_answered() {
    let f = Fixture::new().await;
    let commit = f.repository.head().await;
    let gone = "1".repeat(40);
    let blob = f.call(REPOSITORY_GET_REVISION_BLOB, f.at(&commit, "file.txt")).await;
    assert_eq!(blob.unwrap()["content"], "one\n");
    let changes = |commit: &str| json!({ "id": f.id, "commitId": commit });
    for (channel, accepted, refusal, message) in [
        (
            REPOSITORY_GET_COMMIT_CHANGES,
            changes(&commit),
            changes(&gone),
            REVISION_GONE,
        ),
        (
            REPOSITORY_GET_DIFF,
            f.commit_diff(&commit, "file.txt", None),
            f.commit_diff(&gone, "file.txt", None),
            REVISION_GONE,
        ),
        (
            REPOSITORY_GET_REVISION_TREE,
            f.at(&commit, ""),
            f.at(&gone, ""),
            REVISION_GONE,
        ),
        (
            REPOSITORY_GET_REVISION_BLOB,
            f.at(&commit, "file.txt"),
            f.at(&gone, "file.txt"),
            REVISION_GONE,
        ),
        (
            REPOSITORY_GET_FILE_HISTORY,
            f.at(&commit, "file.txt"),
            f.at(&gone, "file.txt"),
            HISTORY_GONE,
        ),
        (
            REPOSITORY_GET_BLAME,
            f.at(&commit, "file.txt"),
            f.at(&gone, "file.txt"),
            HISTORY_GONE,
        ),
    ] {
        assert!(f.call(channel, accepted).await.is_ok(), "{channel}");
        refused(f.call(channel, refusal).await, ErrorCode::OperationFailed, message);
    }
    for (channel, request) in [
        (REPOSITORY_GET_HISTORY, f.history()),
        (REPOSITORY_GET_WORKING_CHANGES, f.working()),
    ] {
        assert!(f.call(channel, request.clone()).await.is_ok(), "{channel}");
        let mut unknown = request;
        unknown["id"] = json!(format!("repo-{}", "0".repeat(64)));
        refused(f.call(channel, unknown).await, ErrorCode::RepositoryNotOpen, NOT_OPEN);
    }
    for channel in [REPOSITORY_CANCEL_DIFF, REPOSITORY_CANCEL_INVESTIGATION] {
        let request = json!({ "id": f.id, "readId": "not-a-uuid" });
        assert_eq!(
            f.call(channel, request).await.unwrap_err().code,
            ErrorCode::InvalidRequest
        );
    }
}

#[tokio::test]
async fn each_inspector_starts_from_the_context_of_its_kind_or_does_not_open() {
    let f = Fixture::new().await;
    let commit = f.repository.head().await;
    let details = |commit_id: &str, path: Option<&str>| InspectionRequest::CommitDetails {
        id: f.id.clone(),
        commit_id: commit_id.to_owned(),
        tab: CommitDetailsTab::Changes,
        path: path.map(str::to_owned),
        theme: InspectorTheme::Dark,
    };
    for path in [None, Some("file.txt")] {
        let context = f.context(details(&commit, path)).await.unwrap();
        sample("repositoryCommitDetailsContextSchema", &context);
        assert_eq!(context["commit"]["id"], json!(commit));
        assert_eq!(context["references"][0]["name"], "main");
        assert_eq!(context.get("path"), path.map(|path| json!(path)).as_ref());
    }
    // The history of a tag object starts at the commit behind it, which is another identifier.
    f.repository.git(&["tag", "-a", "-m", "tag", "annotated"]).await;
    let tag = f.repository.git(&["rev-parse", "annotated"]).await;
    refused(
        f.context(details(&tag, None)).await,
        ErrorCode::InvalidRequest,
        "That commit is no longer available.",
    );

    let file = |commit_id: &str, scope: Option<RepositoryHistoryScope>| InspectionRequest::FileHistory {
        id: f.id.clone(),
        commit_id: commit_id.to_owned(),
        path: "file.txt".to_owned(),
        scope,
        read_id: Some(uuid()),
        theme: InspectorTheme::Light,
    };
    for scope in [None, Some(RepositoryHistoryScope::Lines { start: 1, end: 1 })] {
        let context = f.context(file(&commit, scope)).await.unwrap();
        sample("repositoryFileHistoryContextSchema", &context);
        assert_eq!(context.get("scope").is_some(), scope.is_some());
    }
    let gone = "1".repeat(40);
    refused(
        f.context(file(&gone, None)).await,
        ErrorCode::OperationFailed,
        HISTORY_GONE,
    );

    let blame = |commit_id: &str| InspectionRequest::Blame {
        id: f.id.clone(),
        commit_id: commit_id.to_owned(),
        path: "file.txt".to_owned(),
        read_id: None,
        theme: InspectorTheme::System,
    };
    let context = f.context(blame(&commit)).await.unwrap();
    sample("repositoryBlameContextSchema", &context);
    assert_eq!(
        context,
        json!({ "repositoryId": f.id, "commitId": commit, "path": "file.txt", "theme": "system" })
    );
    refused(f.context(blame(&gone)).await, ErrorCode::OperationFailed, HISTORY_GONE);
}

#[tokio::test]
async fn the_read_before_a_blame_inspector_opens_is_cancelled_by_its_name() {
    let f = Fixture::new().await;
    let read_id = uuid();
    let request = InspectionRequest::Blame {
        id: f.id.clone(),
        commit_id: f.repository.head().await,
        path: "file.txt".to_owned(),
        read_id: Some(read_id.clone()),
        theme: InspectorTheme::System,
    };
    f.hold(Some("blame"));
    let cancel = async {
        f.arrived(1).await;
        f.call(
            REPOSITORY_CANCEL_INVESTIGATION,
            json!({ "id": f.id, "readId": read_id }),
        )
        .await
        .unwrap();
    };
    let (opened, ()) = tokio::join!(f.context(request), cancel);
    refused(opened, ErrorCode::OperationFailed, CANCELLED);
}

#[tokio::test]
async fn an_inspector_reads_committed_content_of_its_repository_and_nothing_else() {
    let f = Fixture::new().await;
    let commit = f.repository.head().await;
    f.repository.write("file.txt", "changed\n");
    f.app
        .backend
        .attach_inspection_session(7_u32, 1_u32, &f.id)
        .await
        .unwrap();
    use InspectorKind::{Blame, CommitDetails, FileHistory};
    let cancel = json!({ "id": f.id, "readId": uuid() });
    let changes = json!({ "id": f.id, "commitId": commit });
    let file = f.at(&commit, "file.txt");
    let every = [CommitDetails, FileHistory, Blame].as_slice();
    for (channel, request, allowed) in [
        (REPOSITORY_GET_HISTORY, f.history(), every),
        (REPOSITORY_GET_COMMIT_CHANGES, changes, every),
        (REPOSITORY_GET_REVISION_TREE, f.at(&commit, ""), every),
        (REPOSITORY_GET_REVISION_BLOB, file.clone(), every),
        (REPOSITORY_GET_DIFF, f.commit_diff(&commit, "file.txt", None), every),
        (REPOSITORY_GET_DIFF, f.working_diff("unstaged", "file.txt"), &[]),
        (REPOSITORY_CANCEL_DIFF, cancel.clone(), every),
        (REPOSITORY_CANCEL_INVESTIGATION, cancel, every),
        (REPOSITORY_SAVE_REVISION_FILE, file.clone(), every),
        (REPOSITORY_GET_FILE_HISTORY, file.clone(), &[FileHistory, Blame]),
        (REPOSITORY_GET_BLAME, file, &[Blame]),
        (REPOSITORY_GET_WORKING_CHANGES, f.working(), &[]),
    ] {
        for kind in every {
            let caller = Caller {
                owner_id: 7,
                kind: WindowKind::Inspector(*kind),
            };
            match f.app.call_as(caller, channel, request.clone()).await {
                Envelope::Success { .. } => assert!(allowed.contains(kind), "{channel} answered {kind:?}"),
                Envelope::Failure { error, .. } => {
                    assert!(!allowed.contains(kind), "{channel} refused {kind:?}: {error:?}");
                    assert_eq!(error.code, ErrorCode::Forbidden);
                }
            }
        }
    }
}
