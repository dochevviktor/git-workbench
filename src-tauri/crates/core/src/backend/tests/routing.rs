//! The session core's request channels, called the way a window calls them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::support::{directory, move_folder, refused, text};
use crate::backend::testing::TestBackend;
use crate::dto::{OperationKind, OperationSource, RepositoryOperation, RepositorySummary};
use crate::error::{Error, ErrorCode, GitError, Result};
use crate::ipc::{channels, Caller, Envelope, InspectorKind, OwnerId, WindowKind};
use crate::operations::OperationDescriptor;
use crate::shell::{OpenDialog, SaveDialog, Shell};
use crate::testing::{FakeShell, TempRepo};

/// The channels the session core answers.
const SESSION_CORE: [&str; 38] = [
    channels::SETTINGS_GET_PRODUCTIVITY,
    channels::SETTINGS_SET_PRODUCTIVITY,
    channels::SETTINGS_GET_GIT_INSTANCE,
    channels::SETTINGS_SAVE_GIT_INSTANCE,
    channels::SETTINGS_PICK_GIT_INSTANCE,
    channels::GIT_GET_INFO,
    channels::WORKSPACE_LIST,
    channels::WORKSPACE_EDIT,
    channels::REPOSITORY_SET_TRUST,
    channels::REPOSITORY_PICK_DIRECTORY,
    channels::REPOSITORY_LIST_RECENT,
    channels::REPOSITORY_LIST_OPEN,
    channels::REPOSITORY_OPEN,
    channels::REPOSITORY_INITIALIZE,
    channels::REPOSITORY_GET_AUTOMATIC_FETCH,
    channels::REPOSITORY_SET_AUTOMATIC_FETCH,
    channels::REPOSITORY_CLOSE,
    channels::REPOSITORY_GET_TAB_PREFERENCES,
    channels::REPOSITORY_SET_TAB_ORIENTATION,
    channels::REPOSITORY_SELECT_TAB,
    channels::REPOSITORY_SET_LIST_VISIBLE,
    channels::REPOSITORY_REORDER_TABS,
    channels::REPOSITORY_REMOVE_RECENT,
    channels::REPOSITORY_MANAGER_LIST,
    channels::REPOSITORY_MANAGER_START_SCAN,
    channels::REPOSITORY_MANAGER_GET_SCAN,
    channels::REPOSITORY_MANAGER_CANCEL_SCAN,
    channels::REPOSITORY_MANAGER_EDIT,
    channels::REPOSITORY_MANAGER_OVERVIEW,
    channels::REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY,
    channels::REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY,
    channels::REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY,
    channels::REPOSITORY_GET_WORKSPACE_RECOVERY,
    channels::REPOSITORY_RECOVER_TAB,
    channels::REPOSITORY_REVEAL_WORKSPACE_STORAGE,
    channels::REPOSITORY_LIST_OPERATIONS,
    channels::REPOSITORY_CANCEL_OPERATION,
    channels::REPOSITORY_OPEN_IN_FILE_MANAGER,
];

/// The channels the shell answers itself, because they need its windows.
const SHELL: [&str; 12] = [
    channels::WORKSPACE_OPEN,
    channels::APP_GET_INFO,
    channels::WINDOW_GET_STATE,
    channels::WINDOW_COMMAND,
    channels::EDIT_COMMAND,
    channels::CLIPBOARD_WRITE_TEXT,
    channels::REPOSITORY_OPEN_COMMIT_DETAILS,
    channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
    channels::REPOSITORY_OPEN_FILE_HISTORY,
    channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT,
    channels::REPOSITORY_OPEN_BLAME,
    channels::REPOSITORY_GET_BLAME_CONTEXT,
];

/// A shell whose file manager cannot open anything while `failing` is set.
struct StubbornShell {
    inner: Arc<FakeShell>,
    failing: Arc<AtomicBool>,
}

#[async_trait]
impl Shell for StubbornShell {
    fn emit(&self, owner_id: OwnerId, channel: &'static str, payload: Value) {
        self.inner.emit(owner_id, channel, payload);
    }

    fn main_windows(&self) -> Vec<OwnerId> {
        self.inner.main_windows()
    }

    async fn pick_paths(&self, owner_id: OwnerId, dialog: OpenDialog) -> Result<Vec<PathBuf>> {
        self.inner.pick_paths(owner_id, dialog).await
    }

    async fn pick_save_path(&self, owner_id: OwnerId, dialog: SaveDialog) -> Result<Option<PathBuf>> {
        self.inner.pick_save_path(owner_id, dialog).await
    }

    async fn open_external(&self, url: &str) -> Result<()> {
        self.inner.open_external(url).await
    }

    async fn open_path(&self, path: &Path) -> Result<()> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::internal("No application is associated with this folder."));
        }
        self.inner.open_path(path).await
    }

    async fn read_clipboard_text(&self) -> Result<String> {
        self.inner.read_clipboard_text().await
    }

    async fn write_clipboard_text(&self, text: &str) -> Result<()> {
        self.inner.write_clipboard_text(text).await
    }
}

fn stubborn() -> (TestBackend, Arc<AtomicBool>) {
    let failing = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&failing);
    let app = TestBackend::builder()
        .shell_with(move |inner| Arc::new(StubbornShell { inner, failing: flag }))
        .build();
    (app, failing)
}

#[tokio::test]
async fn registers_every_session_core_channel_once_and_leaves_the_rest_to_the_shell_and_the_slices() {
    let app = TestBackend::new();
    for channel in SESSION_CORE {
        assert!(app.router.has(channel), "{channel} is not registered");
    }
    // With every slice in the build, the shell's channels are exactly what is left.
    let mut missing = app.router.missing();
    missing.sort_unstable();
    let mut shell = SHELL.to_vec();
    shell.sort_unstable();
    assert_eq!(
        missing, shell,
        "a contract channel has no handler, or the backend took one of the shell's"
    );
    // Without the slices, the session core's channels are all that is registered.
    let core = TestBackend::builder().session_core_only().build();
    let registered = channels::REQUESTS.len() - core.router.missing().len();
    assert_eq!(registered, SESSION_CORE.len());
}

#[tokio::test]
async fn answers_every_session_core_request_through_the_router() {
    let (root, first_path) = directory("first");
    let second_path = root.path().join("second");
    let third_path = root.path().join("third");
    std::fs::create_dir(&second_path).unwrap();
    std::fs::create_dir(&third_path).unwrap();
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    app.backend.main_window_opened(1, "default").unwrap();

    // Application-wide settings.
    let info: Value = app.call(1, channels::GIT_GET_INFO, Value::Null).await.unwrap();
    assert_eq!(info["status"], "available");
    assert_eq!(info["minimumVersion"], "2.43.0");
    assert_eq!(info["capabilities"]["supported"], true);
    let executable = info["executable"].as_str().unwrap().to_owned();
    let instance: Value = app
        .call(1, channels::SETTINGS_GET_GIT_INSTANCE, Value::Null)
        .await
        .unwrap();
    assert_eq!(instance, json!({ "executable": null, "revision": "initial" }));
    let saved: Value = app
        .call(
            1,
            channels::SETTINGS_SAVE_GIT_INSTANCE,
            json!({ "executable": executable, "revision": "initial" }),
        )
        .await
        .unwrap();
    assert_eq!(saved["executable"], executable.as_str());
    let stale = refused(
        app.call::<Value>(
            1,
            channels::SETTINGS_SAVE_GIT_INSTANCE,
            json!({ "executable": null, "revision": "initial" }),
        )
        .await,
        ErrorCode::StaleSnapshot,
    );
    assert_eq!(stale.message, "Git instance settings changed. Reopen Preferences.");
    app.shell.reply_open(vec![PathBuf::from(&executable)]);
    let picked: Value = app
        .call(1, channels::SETTINGS_PICK_GIT_INSTANCE, Value::Null)
        .await
        .unwrap();
    assert_eq!(picked, executable.as_str());
    let cancelled: Value = app
        .call(1, channels::SETTINGS_PICK_GIT_INSTANCE, Value::Null)
        .await
        .unwrap();
    assert_eq!(cancelled, Value::Null);
    let productivity: Value = app
        .call(1, channels::SETTINGS_GET_PRODUCTIVITY, Value::Null)
        .await
        .unwrap();
    assert_eq!(
        productivity,
        json!({
            "version": 1,
            "revision": 0,
            "fetchAllTags": true,
            "verboseGitOutput": false,
            "updateSubmodulesOnCheckout": false,
        })
    );
    let _: Value = app
        .call(
            1,
            channels::SETTINGS_SET_PRODUCTIVITY,
            json!({
                "version": 1,
                "revision": 0,
                "fetchAllTags": true,
                "verboseGitOutput": false,
                "updateSubmodulesOnCheckout": true,
            }),
        )
        .await
        .unwrap();

    // Sessions and tabs.
    app.shell.reply_open(vec![first_path.clone()]);
    let directory_picked: Value = app
        .call(1, channels::REPOSITORY_PICK_DIRECTORY, Value::Null)
        .await
        .unwrap();
    assert_eq!(directory_picked, text(&first_path).as_str());
    let dialogs = app.shell.open_dialogs();
    assert_eq!(dialogs.len(), 3);
    assert_eq!(dialogs[0].1.title.as_deref(), Some("Select Git executable"));
    assert!(!dialogs[0].1.directories);
    assert_eq!(dialogs[2].0, 1);
    assert_eq!(dialogs[2].1.title.as_deref(), Some("Choose a directory"));
    assert!(dialogs[2].1.directories);

    let first: RepositorySummary = app
        .call(
            1,
            channels::REPOSITORY_INITIALIZE,
            json!({ "path": text(&first_path), "bare": false }),
        )
        .await
        .unwrap();
    let second: RepositorySummary = app
        .call(
            1,
            channels::REPOSITORY_INITIALIZE,
            json!({ "path": text(&second_path), "bare": true }),
        )
        .await
        .unwrap();
    assert!(second.bare);
    let opened: RepositorySummary = app
        .call(1, channels::REPOSITORY_OPEN, json!({ "path": text(&repository.path) }))
        .await
        .unwrap();
    assert_eq!(opened.trusted, Some(false));
    let none: Value = app
        .call(
            1,
            channels::REPOSITORY_SET_TRUST,
            json!({ "id": opened.id, "trusted": true }),
        )
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let open: Vec<RepositorySummary> = app.call(1, channels::REPOSITORY_LIST_OPEN, Value::Null).await.unwrap();
    assert_eq!(open[2].trusted, Some(true));
    assert_eq!(
        open.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        [first.id.as_str(), second.id.as_str(), opened.id.as_str()]
    );
    let recent: Value = app
        .call(1, channels::REPOSITORY_LIST_RECENT, Value::Null)
        .await
        .unwrap();
    assert_eq!(recent.as_array().unwrap().len(), 3);
    assert_eq!(recent[0]["id"], opened.id.as_str());
    assert_eq!(recent[0]["status"], "available");
    assert_eq!(recent[0]["open"], true);

    let fetch: Value = app
        .call(1, channels::REPOSITORY_GET_AUTOMATIC_FETCH, Value::Null)
        .await
        .unwrap();
    assert_eq!(fetch, json!({ "enabled": true }));
    let fetch: Value = app
        .call(1, channels::REPOSITORY_SET_AUTOMATIC_FETCH, json!({ "enabled": false }))
        .await
        .unwrap();
    assert_eq!(fetch, json!({ "enabled": false }));

    let preferences: Value = app
        .call(1, channels::REPOSITORY_GET_TAB_PREFERENCES, Value::Null)
        .await
        .unwrap();
    assert_eq!(preferences["tabOrientation"], "horizontal");
    assert_eq!(preferences["activeRepositoryId"], opened.id.as_str());
    let preferences: Value = app
        .call(
            1,
            channels::REPOSITORY_SET_TAB_ORIENTATION,
            json!({ "tabOrientation": "vertical" }),
        )
        .await
        .unwrap();
    assert_eq!(preferences["tabOrientation"], "vertical");
    assert_eq!(preferences["repositoryListVisible"], true);
    let preferences: Value = app
        .call(1, channels::REPOSITORY_SET_LIST_VISIBLE, json!({ "visible": false }))
        .await
        .unwrap();
    assert_eq!(preferences["repositoryListVisible"], false);
    let preferences: Value = app
        .call(1, channels::REPOSITORY_SELECT_TAB, json!({ "id": first.id }))
        .await
        .unwrap();
    assert_eq!(preferences["activeRepositoryId"], first.id.as_str());
    let reordered: Vec<RepositorySummary> = app
        .call(
            1,
            channels::REPOSITORY_REORDER_TABS,
            json!({ "ids": [opened.id, first.id, second.id] }),
        )
        .await
        .unwrap();
    assert_eq!(reordered[0].id, opened.id);

    // Workspaces.
    let workspaces: Value = app.call(1, channels::WORKSPACE_LIST, Value::Null).await.unwrap();
    assert_eq!(workspaces["activeId"], "default");
    assert_eq!(workspaces["entries"][0]["open"], true);
    let workspaces: Value = app
        .call(
            1,
            channels::WORKSPACE_EDIT,
            json!({ "kind": "create", "name": "Review", "revision": workspaces["revision"] }),
        )
        .await
        .unwrap();
    assert_eq!(workspaces["entries"][1]["name"], "Review");
    assert_eq!(workspaces["entries"][1]["open"], false);
    let workspaces: Value = app
        .call(
            1,
            channels::WORKSPACE_EDIT,
            json!({
                "kind": "color",
                "repositoryId": first.id,
                "color": "green",
                "revision": workspaces["revision"],
            }),
        )
        .await
        .unwrap();
    assert_eq!(workspaces["entries"][0]["tabColors"][first.id.as_str()], "green");

    // The repository manager.
    let none: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_EDIT,
            json!({ "kind": "add-group", "name": "Work", "parentId": null }),
        )
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let manager: Value = app
        .call(1, channels::REPOSITORY_MANAGER_LIST, Value::Null)
        .await
        .unwrap();
    let group = manager["groups"][0]["id"].as_str().unwrap().to_owned();
    let _: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_EDIT,
            json!({
                "kind": "edit-repository",
                "location": { "kind": "recent", "id": first.id },
                "name": "First",
                "groupId": group,
            }),
        )
        .await
        .unwrap();
    let manager: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY,
            json!({ "path": text(root.path()) }),
        )
        .await
        .unwrap();
    let source = manager["sourceDirectories"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(manager["sourceDirectories"][0]["repositoryCount"], 2);
    let manager: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY,
            json!({ "id": source }),
        )
        .await
        .unwrap();
    assert_eq!(manager["sourceDirectories"][0]["status"], "available");
    let manager: Value = app
        .call(1, channels::REPOSITORY_MANAGER_LIST, Value::Null)
        .await
        .unwrap();
    let listed = manager["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == first.path.as_str())
        .unwrap();
    assert_eq!(listed["name"], "First");
    assert_eq!(listed["groupId"], group.as_str());
    assert_eq!(listed["sessionId"], first.id.as_str());
    let listed_id = listed["id"].as_str().unwrap().to_owned();
    let scan: Value = app
        .call(1, channels::REPOSITORY_MANAGER_START_SCAN, Value::Null)
        .await
        .unwrap();
    assert_eq!(scan["state"], "scanning");
    let none: Value = app
        .call(1, channels::REPOSITORY_MANAGER_CANCEL_SCAN, Value::Null)
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let scan: Value = app
        .call(1, channels::REPOSITORY_MANAGER_GET_SCAN, Value::Null)
        .await
        .unwrap();
    assert_eq!(scan["state"], "cancelled");
    let overview: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_OVERVIEW,
            json!({ "kind": "recent", "id": opened.id }),
        )
        .await
        .unwrap();
    assert_eq!(overview["commitCount"], 1);
    assert_eq!(overview["branches"][0]["name"], "main");
    let overview: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_OVERVIEW,
            json!({ "kind": "manager-repository", "id": listed_id }),
        )
        .await
        .unwrap();
    assert_eq!(overview["commitCount"], 0);
    assert_eq!(overview["firstCommitAt"], Value::Null);

    // Locations the backend issued.
    for location in [
        json!({ "kind": "open", "id": first.id }),
        json!({ "kind": "recent", "id": opened.id }),
        json!({ "kind": "manager-repository", "id": listed_id }),
        json!({ "kind": "source-directory", "id": source }),
    ] {
        let none: Value = app
            .call(1, channels::REPOSITORY_OPEN_IN_FILE_MANAGER, location)
            .await
            .unwrap();
        assert_eq!(none, Value::Null);
    }
    assert_eq!(
        app.shell.opened_paths(),
        [
            first_path.clone(),
            repository.path.clone(),
            first_path.clone(),
            root.path().to_owned()
        ]
    );
    let none: Value = app
        .call(1, channels::REPOSITORY_REVEAL_WORKSPACE_STORAGE, Value::Null)
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    assert_eq!(
        app.shell.opened_paths().last().map(PathBuf::as_path),
        Some(app.profile())
    );

    // Operations.
    let operation = app
        .backend
        .start_operation(
            OperationDescriptor {
                owner_id: 1,
                repository_id: opened.id.clone(),
                kind: OperationKind::Fetch,
                source: OperationSource::User,
                title: "Fetch".to_owned(),
                command: "git fetch".to_owned(),
            },
            |handle| async move {
                handle.cancel.cancelled().await;
                Err(Error::from(GitError::Cancelled))
            },
        )
        .unwrap();
    let operations: Vec<RepositoryOperation> = app
        .call(1, channels::REPOSITORY_LIST_OPERATIONS, Value::Null)
        .await
        .unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, operation.id);
    let cancelled: Option<RepositoryOperation> = app
        .call(
            1,
            channels::REPOSITORY_CANCEL_OPERATION,
            json!({ "operationId": operation.id }),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.unwrap().id, operation.id);
    let unknown: Value = app
        .call(
            1,
            channels::REPOSITORY_CANCEL_OPERATION,
            json!({ "operationId": format!("op-{}", "0".repeat(32)) }),
        )
        .await
        .unwrap();
    assert_eq!(unknown, Value::Null);
    app.finished(1, &operation.id).await;
    assert!(!app.events(1, channels::EVENT_REPOSITORY_OPERATION_CHANGED).is_empty());

    // Closing, forgetting and recovering.
    let none: Value = app
        .call(1, channels::REPOSITORY_CLOSE, json!({ "id": second.id }))
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let none: Value = app
        .call(1, channels::REPOSITORY_REMOVE_RECENT, json!({ "id": second.id }))
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let recent: Value = app
        .call(1, channels::REPOSITORY_LIST_RECENT, Value::Null)
        .await
        .unwrap();
    assert_eq!(recent.as_array().unwrap().len(), 2);
    let recovery: Value = app
        .call(1, channels::REPOSITORY_GET_WORKSPACE_RECOVERY, Value::Null)
        .await
        .unwrap();
    assert_eq!(recovery, json!({ "tabs": [], "settings": [] }));
    let unknown = refused(
        app.call::<Value>(
            1,
            channels::REPOSITORY_RECOVER_TAB,
            json!({ "id": second.id, "path": text(&third_path) }),
        )
        .await,
        ErrorCode::InvalidRequest,
    );
    assert_eq!(unknown.message, "That saved tab is no longer listed.");
    let none: Value = app
        .call(
            1,
            channels::REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY,
            json!({ "id": source }),
        )
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let manager: Value = app
        .call(1, channels::REPOSITORY_MANAGER_LIST, Value::Null)
        .await
        .unwrap();
    assert_eq!(manager["sourceDirectories"], json!([]));
}

#[tokio::test]
async fn recovers_and_forgets_a_saved_tab_through_the_router() {
    let (root, path) = directory("project");
    let app = TestBackend::new();
    let summary = app.backend.initialize(1, &text(&path), false).await.unwrap();
    let guard = app.shutdown().await;
    let moved = root.path().join("moved");
    move_folder(&path, &moved).await;

    let app = TestBackend::builder().profile(guard.path()).build();
    let recovery: Value = app
        .call(1, channels::REPOSITORY_GET_WORKSPACE_RECOVERY, Value::Null)
        .await
        .unwrap();
    assert_eq!(recovery["tabs"][0]["id"], summary.id.as_str());
    assert_eq!(recovery["tabs"][0]["name"], "project");
    let recovered: RepositorySummary = app
        .call(
            1,
            channels::REPOSITORY_RECOVER_TAB,
            json!({ "id": summary.id, "path": text(&moved) }),
        )
        .await
        .unwrap();
    assert_eq!(recovered.path, text(&moved));
    refused(
        app.call::<Value>(1, channels::REPOSITORY_RECOVER_TAB, json!({ "id": recovered.id }))
            .await,
        ErrorCode::InvalidRequest,
    );
    let forgotten: Value = app
        .call(
            1,
            channels::REPOSITORY_RECOVER_TAB,
            json!({ "id": recovered.id, "path": null }),
        )
        .await
        .unwrap();
    assert_eq!(forgotten, Value::Null);
    let open: Value = app.call(1, channels::REPOSITORY_LIST_OPEN, Value::Null).await.unwrap();
    assert_eq!(open, json!([]));
}

#[tokio::test]
async fn opens_only_backend_resolved_repository_locations_in_the_file_manager() {
    let repository = TempRepo::with_commit().await;
    let (app, failing) = stubborn();
    let summary = app.open(4, &repository).await;
    let location = json!({ "kind": "open", "id": summary.id });

    let opened: Value = app
        .call(4, channels::REPOSITORY_OPEN_IN_FILE_MANAGER, location.clone())
        .await
        .unwrap();
    assert_eq!(opened, Value::Null);
    assert_eq!(app.shell.opened_paths(), std::slice::from_ref(&repository.path));

    failing.store(true, Ordering::SeqCst);
    let failed = refused(
        app.call::<Value>(4, channels::REPOSITORY_OPEN_IN_FILE_MANAGER, location.clone())
            .await,
        ErrorCode::OperationFailed,
    );
    assert_eq!(failed.message, "The file manager could not open that folder.");
    let settings = refused(
        app.call::<Value>(4, channels::REPOSITORY_REVEAL_WORKSPACE_STORAGE, Value::Null)
            .await,
        ErrorCode::OperationFailed,
    );
    assert_eq!(settings.message, "The settings folder could not be opened.");
    failing.store(false, Ordering::SeqCst);

    for forged in [
        json!({ "kind": "open", "path": "/etc" }),
        json!({ "kind": "open", "id": summary.id, "path": "/etc" }),
        json!({ "kind": "path", "id": summary.id }),
        json!({ "kind": "worktree", "repositoryId": summary.id, "worktreeId": "../../etc" }),
        json!({ "kind": "recent", "id": "/etc" }),
    ] {
        refused(
            app.call::<Value>(4, channels::REPOSITORY_OPEN_IN_FILE_MANAGER, forged)
                .await,
            ErrorCode::InvalidRequest,
        );
    }
    // Another window was not issued this identifier.
    refused(
        app.call::<Value>(
            5,
            channels::REPOSITORY_OPEN_IN_FILE_MANAGER,
            json!({ "kind": "open", "id": format!("repo-{}", "a".repeat(64)) }),
        )
        .await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(app.shell.opened_paths().len(), 1);
}

#[tokio::test]
async fn rejects_inspector_requests_for_the_session_core_except_its_own_operations() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let summary = app.open(1, &repository).await;
    let allowed = [
        channels::REPOSITORY_LIST_OPERATIONS,
        channels::REPOSITORY_CANCEL_OPERATION,
    ];
    let payload = |channel: &str| match channel {
        channels::REPOSITORY_CANCEL_OPERATION => json!({ "operationId": format!("op-{}", "0".repeat(32)) }),
        channels::REPOSITORY_SET_TRUST => json!({ "id": summary.id, "trusted": true }),
        channels::REPOSITORY_CLOSE | channels::REPOSITORY_SELECT_TAB | channels::REPOSITORY_REMOVE_RECENT => {
            json!({ "id": summary.id })
        }
        channels::REPOSITORY_OPEN => json!({ "path": summary.path }),
        channels::REPOSITORY_OPEN_IN_FILE_MANAGER => json!({ "kind": "open", "id": summary.id }),
        _ => Value::Null,
    };
    for kind in [
        InspectorKind::CommitDetails,
        InspectorKind::FileHistory,
        InspectorKind::Blame,
    ] {
        let inspector = Caller {
            owner_id: 9,
            kind: WindowKind::Inspector(kind),
        };
        for channel in SESSION_CORE {
            let envelope = app.call_as(inspector, channel, payload(channel)).await;
            if allowed.contains(&channel) {
                assert!(envelope.is_ok(), "{kind:?} {channel}: {envelope:?}");
                continue;
            }
            match envelope {
                Envelope::Failure { error, .. } => {
                    assert_eq!(error.code, ErrorCode::Forbidden, "{kind:?} {channel}");
                    assert_eq!(error.message, "The request is not available in this window.");
                }
                Envelope::Success { .. } => panic!("{kind:?} must not call {channel}"),
            }
        }
    }
    // Nothing the inspectors asked for happened.
    assert_eq!(app.backend.list_open(1).await.unwrap()[0].trusted, Some(false));
    assert_eq!(app.shell.opened_paths(), Vec::<PathBuf>::new());
    assert!(!app.backend.has_window(9));
}

#[tokio::test]
async fn refuses_malformed_session_core_payloads_before_any_backend_work() {
    let app = TestBackend::new();
    let id = format!("repo-{}", "a".repeat(64));
    let source = format!("source-{}", "a".repeat(64));
    let long = "x".repeat(33_000);
    let cases: Vec<(&str, Value)> = vec![
        (channels::REPOSITORY_LIST_OPEN, json!({})),
        (channels::REPOSITORY_LIST_OPEN, json!([])),
        (channels::GIT_GET_INFO, json!("now")),
        (channels::REPOSITORY_OPEN, Value::Null),
        (channels::REPOSITORY_OPEN, json!({ "path": "" })),
        (channels::REPOSITORY_OPEN, json!({ "path": "/a\u{0}b" })),
        (channels::REPOSITORY_OPEN, json!({ "path": long })),
        (
            channels::REPOSITORY_OPEN,
            json!({ "path": "/repository", "trusted": true }),
        ),
        (channels::REPOSITORY_INITIALIZE, json!({ "path": "/repository" })),
        (
            channels::REPOSITORY_INITIALIZE,
            json!({ "path": "/repository", "bare": "no" }),
        ),
        (
            channels::REPOSITORY_SET_TRUST,
            json!({ "id": "repo-1", "trusted": true }),
        ),
        (channels::REPOSITORY_SET_TRUST, json!({ "id": id, "trusted": 1 })),
        (channels::REPOSITORY_CLOSE, json!({ "id": id.to_uppercase() })),
        (channels::REPOSITORY_CLOSE, json!({ "id": id, "force": true })),
        (channels::REPOSITORY_SELECT_TAB, json!({})),
        (
            channels::REPOSITORY_SET_TAB_ORIENTATION,
            json!({ "tabOrientation": "diagonal" }),
        ),
        (channels::REPOSITORY_SET_LIST_VISIBLE, json!({ "visible": "yes" })),
        (channels::REPOSITORY_SET_AUTOMATIC_FETCH, json!({ "enabled": null })),
        (channels::REPOSITORY_REORDER_TABS, json!({ "ids": [id, id] })),
        (channels::REPOSITORY_REORDER_TABS, json!({ "ids": ["first"] })),
        (
            channels::REPOSITORY_REORDER_TABS,
            json!({ "ids": vec![id.clone(); 21] }),
        ),
        (channels::REPOSITORY_REMOVE_RECENT, json!({ "id": source })),
        (
            channels::REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY,
            json!({ "id": id }),
        ),
        (
            channels::REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY,
            json!({ "id": "source-1" }),
        ),
        (channels::REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY, json!({ "path": 7 })),
        (
            channels::REPOSITORY_MANAGER_OVERVIEW,
            json!({ "kind": "path", "path": "/etc" }),
        ),
        (
            channels::REPOSITORY_MANAGER_OVERVIEW,
            json!({ "kind": "recent", "id": id, "path": "/etc" }),
        ),
        (
            channels::REPOSITORY_MANAGER_EDIT,
            json!({ "kind": "add-group", "name": "", "parentId": null }),
        ),
        (
            channels::REPOSITORY_MANAGER_EDIT,
            json!({ "kind": "run", "command": "rm -rf /" }),
        ),
        (
            channels::REPOSITORY_MANAGER_EDIT,
            json!({ "kind": "add-group", "name": "Work", "parentId": null, "path": "/etc" }),
        ),
        (channels::REPOSITORY_RECOVER_TAB, json!({ "id": id })),
        (channels::REPOSITORY_RECOVER_TAB, json!({ "id": id, "path": "" })),
        (channels::REPOSITORY_CANCEL_OPERATION, json!({ "operationId": "1" })),
        (channels::REPOSITORY_CANCEL_OPERATION, json!({ "id": id })),
        (channels::REPOSITORY_OPEN_IN_FILE_MANAGER, Value::Null),
        (channels::WORKSPACE_EDIT, json!({ "kind": "create", "name": "Review" })),
        (
            channels::WORKSPACE_EDIT,
            json!({ "kind": "create", "name": "", "revision": 0 }),
        ),
        (
            channels::WORKSPACE_EDIT,
            json!({ "kind": "create", "name": "Review", "revision": -1 }),
        ),
        (
            channels::WORKSPACE_EDIT,
            json!({ "kind": "color", "repositoryId": id, "color": "pink", "revision": 0 }),
        ),
        (
            channels::SETTINGS_SET_PRODUCTIVITY,
            json!({ "version": 1, "revision": 0.5, "fetchAllTags": true, "verboseGitOutput": false }),
        ),
        (
            channels::SETTINGS_SET_PRODUCTIVITY,
            json!({ "version": 1, "revision": 0, "fetchAllTags": true }),
        ),
        (channels::SETTINGS_SAVE_GIT_INSTANCE, json!({ "revision": "initial" })),
        (channels::SETTINGS_SAVE_GIT_INSTANCE, json!({ "executable": null })),
    ];
    for (channel, payload) in cases {
        let error = refused(
            app.call::<Value>(1, channel, payload.clone()).await,
            ErrorCode::InvalidRequest,
        );
        assert_eq!(error.message, "The request was not valid.", "{channel} {payload}");
    }
    // Nothing was stored, shown or opened.
    assert!(!app.paths().storage.exists());
    assert!(!app.paths().manager.exists());
    assert_eq!(app.shell.open_dialogs().len(), 0);
    assert!(!app.backend.has_window(1));
}

#[tokio::test]
async fn keeps_requests_and_events_with_the_window_that_made_them() {
    let first = TempRepo::with_commit().await;
    let second = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    app.backend.bind_workspace(1, "default").unwrap();
    let created: Value = app
        .call(
            1,
            channels::WORKSPACE_EDIT,
            json!({ "kind": "create", "name": "Second", "revision": 0 }),
        )
        .await
        .unwrap();
    app.backend
        .bind_workspace(2, created["entries"][1]["id"].as_str().unwrap())
        .unwrap();
    let one = app.open_trusted(1, &first).await;
    let two = app.open_trusted(2, &second).await;

    // A window can neither see nor close the other window's tab.
    let open: Vec<RepositorySummary> = app.call(2, channels::REPOSITORY_LIST_OPEN, Value::Null).await.unwrap();
    assert_eq!(
        open.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        [two.id.as_str()]
    );
    let foreign = refused(
        app.call::<Value>(2, channels::REPOSITORY_CLOSE, json!({ "id": one.id }))
            .await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(foreign.message, "That repository is not open in this window.");
    assert_eq!(app.backend.list_open(1).await.unwrap().len(), 1);
    refused(
        app.call::<Value>(2, channels::REPOSITORY_SELECT_TAB, json!({ "id": one.id }))
            .await,
        ErrorCode::RepositoryNotOpen,
    );
    refused(
        app.call::<Value>(
            2,
            channels::REPOSITORY_SET_TRUST,
            json!({ "id": one.id, "trusted": false }),
        )
        .await,
        ErrorCode::RepositoryNotOpen,
    );

    app.shell.clear_events();
    let operation = app
        .backend
        .start_operation(
            OperationDescriptor {
                owner_id: 2,
                repository_id: two.id.clone(),
                kind: OperationKind::Fetch,
                source: OperationSource::User,
                title: "Fetch".to_owned(),
                command: "git fetch".to_owned(),
            },
            |handle| async move {
                handle.cancel.cancelled().await;
                Err(Error::from(GitError::Cancelled))
            },
        )
        .unwrap();
    // The other window cannot cancel or list it.
    let foreign: Value = app
        .call(
            1,
            channels::REPOSITORY_CANCEL_OPERATION,
            json!({ "operationId": operation.id }),
        )
        .await
        .unwrap();
    assert_eq!(foreign, Value::Null);
    let listed: Value = app
        .call(1, channels::REPOSITORY_LIST_OPERATIONS, Value::Null)
        .await
        .unwrap();
    assert_eq!(listed, json!([]));
    let own: Value = app
        .call(
            2,
            channels::REPOSITORY_CANCEL_OPERATION,
            json!({ "operationId": operation.id }),
        )
        .await
        .unwrap();
    assert_eq!(own["id"], operation.id.as_str());
    app.finished(2, &operation.id).await;
    assert!(!app.events(2, channels::EVENT_REPOSITORY_OPERATION_CHANGED).is_empty());
    assert_eq!(
        app.events(1, channels::EVENT_REPOSITORY_OPERATION_CHANGED),
        Vec::<Value>::new()
    );

    app.backend.publish_repository_invalidation(1, &one.id);
    let invalidated = app.events(1, channels::EVENT_REPOSITORY_INVALIDATED);
    assert_eq!(invalidated.len(), 1);
    assert_eq!(invalidated[0]["kind"], "repository");
    assert_eq!(invalidated[0]["id"], one.id.as_str());
    assert_eq!(
        app.events(2, channels::EVENT_REPOSITORY_INVALIDATED),
        Vec::<Value>::new()
    );
}
