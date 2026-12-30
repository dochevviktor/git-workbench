//! What the shell asks of the backend.
//!
//! The shell owns windows and their lifetimes; the backend owns repositories, workspaces,
//! operations and accounts. Wherever the Electron main process called `RepositoryService` or
//! `HostingService` because of something a window did, the shell calls [`ShellBackend`] instead.
//! Requests from the renderer do not go through this trait: they are handlers the backend
//! registers in the IPC router.

use std::path::Path;

use async_trait::async_trait;
use git_workbench_core::dto::RepositorySummary;
use git_workbench_core::ipc::strict;
use git_workbench_core::ipc::validate::{check, is_object_id, is_repository_id, is_uuid, Validate, Validation};
use git_workbench_core::ipc::{InspectorKind, OwnerId};
use git_workbench_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `DEFAULT_WORKSPACE_ID` is the workspace every profile has: a window shows it when nothing else is
/// known. `is_workspace_id` is the contract's `workspaceIdSchema`.
pub use git_workbench_core::stores::named_workspaces::{is_workspace_id, DEFAULT_WORKSPACE_ID};

/// What [`PendingBackend`] answers to every request.
pub const PENDING_MESSAGE: &str = "This part of the application is not available yet.";

/// The saved workspaces, as far as the shell needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownWorkspaces {
    /// The workspace that was shown last. The first window of a launch opens it.
    pub last_active_id: String,
    /// The identifier of every workspace that exists.
    pub ids: Vec<String>,
}

/// The calls the shell makes into the backend. One implementation serves the whole application.
///
/// `owner_id` always identifies a window: the shell gives each window a number that is never
/// reused, and the same number is the `Caller::owner_id` of that window's IPC requests. Methods
/// that return nothing are notifications: they must not block and cannot fail. The others answer
/// with the contract's expected errors, which the shell passes on to the renderer unchanged.
#[async_trait]
pub trait ShellBackend: Send + Sync + 'static {
    /// A main window was created for the workspace `workspace_id` and is about to load. The window
    /// keeps that workspace until it closes, and no two open windows show the same one.
    ///
    /// The backend records the binding (it decides which tabs the window restores and what
    /// `workspace:list` reports as `activeId` and `open`) and starts whatever it keeps per main
    /// window, such as hosting notifications. Called exactly once per main window, before any
    /// request from it; never called for an inspector.
    fn main_window_opened(&self, owner_id: OwnerId, workspace_id: &str);

    /// The window's document started loading: at first load and on every reload. Requests the
    /// previous document left running, such as AI and hosting requests, have no receiver any more
    /// and are cancelled. Called for main and inspector windows.
    fn document_loading(&self, owner_id: OwnerId);

    /// A main window got the focus. The backend looks once more at the repositories it shows.
    fn main_window_focused(&self, owner_id: OwnerId);

    /// The window is gone. Everything it owned is released: its repository sessions, watches,
    /// reads, previews, AI and hosting work, and for a main window its workspace binding.
    ///
    /// Called exactly once per window, after the shell has unregistered it (so no event is
    /// delivered to it any more) and asked its inspectors to close. Also called for an inspector
    /// whose opening failed after [`ShellBackend::attach_inspection_session`] was called.
    fn window_closed(&self, owner_id: OwnerId);

    /// The saved workspaces: which exist and which was shown last.
    async fn known_workspaces(&self) -> Result<KnownWorkspaces>;

    /// Records `workspace_id` as the workspace shown last, so the next launch opens it. Fails
    /// with `INVALID_REQUEST` "That workspace no longer exists." when it does not exist.
    async fn activate_workspace(&self, workspace_id: &str) -> Result<()>;

    /// Whether the window has an operation whose status is `running`. A window with running work
    /// is not replaced by another workspace.
    fn has_running_operation(&self, owner_id: OwnerId) -> Result<bool>;

    /// Opens the repository at `path` in the window, as `repository:open` would: adds or selects
    /// its tab and returns its summary. The shell then publishes `repository:activated`. Used for
    /// paths given on the command line, forwarded by a second launch or opened from the system.
    async fn open_repository(&self, owner_id: OwnerId, path: &Path) -> Result<RepositorySummary>;

    /// Checks that `request` names something the window `source_owner_id` can inspect, and returns
    /// the context the new inspector window starts from, exactly as the contract's
    /// `repositoryCommitDetailsContextSchema`, `repositoryFileHistoryContextSchema` or
    /// `repositoryBlameContextSchema` describes it.
    ///
    /// The check is the read the inspector will make first, so a request that cannot succeed
    /// fails here, before a window appears:
    ///
    /// - commit details: one page of history at the commit; when the commit is not in it the
    ///   error is `INVALID_REQUEST` "That commit is no longer available.". The context is
    ///   `{ repositoryId, commit, references, tab, path?, theme }`.
    /// - file history: the file history read with the request's scope and read id. The context is
    ///   `{ repositoryId, commitId, path, theme, scope? }`.
    /// - blame: the blame read. The context is `{ repositoryId, commitId, path, theme }`.
    async fn inspector_context(&self, source_owner_id: OwnerId, request: &InspectorRequest) -> Result<Value>;

    /// Gives the inspector window `inspector_owner_id` its own read-only session of the repository
    /// `repository_id`, taken from the window `source_owner_id` that opened it. No tab is stored
    /// and nothing is scheduled for it. Fails when the source no longer has the repository open.
    async fn attach_inspection_session(
        &self,
        inspector_owner_id: OwnerId,
        source_owner_id: OwnerId,
        repository_id: &str,
    ) -> Result<()>;

    /// The application is quitting. The backend stops what can be stopped (watchers, scans, reads,
    /// queued work) and the returned future completes when nothing is running or being written
    /// any more: operations, Git processes, AI requests, watcher shutdowns and pending profile
    /// writes. The shell keeps the process alive until then. Called once; after it the shell only
    /// calls [`ShellBackend::window_closed`] and [`ShellBackend::dispose`].
    async fn drain(&self);

    /// The process is about to exit and every window has been closed. Releases what is still held
    /// (accounts, credential sources, timers). Called once, last, on the main thread; it must not
    /// wait for anything.
    fn dispose(&self);
}

/// The backend before the services are connected.
///
/// Notifications do nothing and every request is answered with the expected error `UNAVAILABLE`,
/// so the application starts, shows its window and says truthfully that a part is missing.
#[derive(Debug, Default, Clone, Copy)]
pub struct PendingBackend;

fn pending<T>() -> Result<T> {
    Err(Error::unavailable(PENDING_MESSAGE))
}

#[async_trait]
impl ShellBackend for PendingBackend {
    fn main_window_opened(&self, _owner_id: OwnerId, _workspace_id: &str) {}

    fn document_loading(&self, _owner_id: OwnerId) {}

    fn main_window_focused(&self, _owner_id: OwnerId) {}

    fn window_closed(&self, _owner_id: OwnerId) {}

    async fn known_workspaces(&self) -> Result<KnownWorkspaces> {
        pending()
    }

    async fn activate_workspace(&self, _workspace_id: &str) -> Result<()> {
        pending()
    }

    fn has_running_operation(&self, _owner_id: OwnerId) -> Result<bool> {
        pending()
    }

    async fn open_repository(&self, _owner_id: OwnerId, _path: &Path) -> Result<RepositorySummary> {
        pending()
    }

    async fn inspector_context(&self, _source_owner_id: OwnerId, _request: &InspectorRequest) -> Result<Value> {
        pending()
    }

    async fn attach_inspection_session(
        &self,
        _inspector_owner_id: OwnerId,
        _source_owner_id: OwnerId,
        _repository_id: &str,
    ) -> Result<()> {
        pending()
    }

    async fn drain(&self) {}

    fn dispose(&self) {}
}

/// `theme` of the inspector requests: what the opening window is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Light,
    Dark,
}

/// `tab` of `repositoryCommitDetailsRequestSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitDetailsTab {
    Commit,
    Changes,
    Tree,
}

/// `repositoryHistoryScopeSchema`: what a file history follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ScopeFields", into = "ScopeFields")]
pub enum HistoryScope {
    File,
    Directory,
    /// An inclusive range of lines, counted from 1.
    Lines {
        start: u32,
        end: u32,
    },
}

/// The scope as it is written: a strict object whose `kind` decides which fields it has.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeFields {
    kind: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    start: Option<u32>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    end: Option<u32>,
}

impl TryFrom<ScopeFields> for HistoryScope {
    type Error = &'static str;

    fn try_from(fields: ScopeFields) -> std::result::Result<Self, Self::Error> {
        match (fields.kind.as_str(), fields.start, fields.end) {
            ("file", None, None) => Ok(HistoryScope::File),
            ("directory", None, None) => Ok(HistoryScope::Directory),
            ("lines", Some(start), Some(end)) => Ok(HistoryScope::Lines { start, end }),
            _ => Err("a history scope is a file, a directory or a range of lines"),
        }
    }
}

impl From<HistoryScope> for ScopeFields {
    fn from(scope: HistoryScope) -> Self {
        let (kind, start, end) = match scope {
            HistoryScope::File => ("file", None, None),
            HistoryScope::Directory => ("directory", None, None),
            HistoryScope::Lines { start, end } => ("lines", Some(start), Some(end)),
        };
        Self {
            kind: kind.to_owned(),
            start,
            end,
        }
    }
}

impl Validate for HistoryScope {
    fn validate(&self) -> Validation {
        match *self {
            HistoryScope::File | HistoryScope::Directory => Ok(()),
            HistoryScope::Lines { start, end } => check(
                (1..=1_000_000).contains(&start)
                    && (1..=1_000_000).contains(&end)
                    && end >= start
                    && end - start < 100_000,
                "line range",
            ),
        }
    }
}

/// `repositoryCommitDetailsRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitDetailsRequest {
    /// The repository, as the opening window knows it.
    pub id: String,
    pub commit_id: String,
    pub tab: CommitDetailsTab,
    /// The file to select, when the window opens on one.
    #[serde(default, deserialize_with = "strict::optional")]
    pub path: Option<String>,
    pub theme: Theme,
}

impl Validate for CommitDetailsRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.commit_id), "commit id")?;
        check(self.path.as_deref().is_none_or(is_revision_path), "revision path")
    }
}

/// `repositoryFileHistoryOpenRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileHistoryRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(default, deserialize_with = "strict::optional")]
    pub scope: Option<HistoryScope>,
    /// Lets the opening window cancel the validating read.
    #[serde(default, deserialize_with = "strict::optional")]
    pub read_id: Option<String>,
    pub theme: Theme,
}

impl Validate for FileHistoryRequest {
    fn validate(&self) -> Validation {
        historical_file(&self.id, &self.commit_id, &self.path, self.read_id.as_deref())?;
        self.scope.validate()
    }
}

/// `repositoryBlameOpenRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlameRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(default, deserialize_with = "strict::optional")]
    pub read_id: Option<String>,
    pub theme: Theme,
}

impl Validate for BlameRequest {
    fn validate(&self) -> Validation {
        historical_file(&self.id, &self.commit_id, &self.path, self.read_id.as_deref())
    }
}

fn historical_file(id: &str, commit_id: &str, path: &str, read_id: Option<&str>) -> Validation {
    check(is_repository_id(id), "repository id")?;
    check(is_object_id(commit_id), "commit id")?;
    check(!path.is_empty() && is_revision_path(path), "historical file path")?;
    check(read_id.is_none_or(is_uuid), "read id")
}

/// `repositoryRevisionPathSchema`: at most 32,768 code points (as `z.string().max` counts), no
/// NUL, and either empty or relative and normalized.
pub fn is_revision_path(value: &str) -> bool {
    value.chars().count() <= 32_768
        && !value.contains('\0')
        && (value.is_empty()
            || (!value.starts_with('/')
                && !value.ends_with('/')
                && !value.contains("//")
                && !value.split('/').any(|part| part == "." || part == "..")))
}

/// A validated request to open an inspector window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorRequest {
    CommitDetails(CommitDetailsRequest),
    FileHistory(FileHistoryRequest),
    Blame(BlameRequest),
}

impl InspectorRequest {
    pub fn kind(&self) -> InspectorKind {
        match self {
            InspectorRequest::CommitDetails(_) => InspectorKind::CommitDetails,
            InspectorRequest::FileHistory(_) => InspectorKind::FileHistory,
            InspectorRequest::Blame(_) => InspectorKind::Blame,
        }
    }

    /// The repository the inspector reads, as the opening window knows it.
    pub fn repository_id(&self) -> &str {
        match self {
            InspectorRequest::CommitDetails(request) => &request.id,
            InspectorRequest::FileHistory(request) => &request.id,
            InspectorRequest::Blame(request) => &request.id,
        }
    }
}

#[cfg(test)]
mod tests {
    use git_workbench_core::ErrorCode;
    use serde_json::json;

    use super::*;

    fn repository() -> String {
        format!("repo-{}", "a".repeat(64))
    }

    fn commit() -> String {
        "b".repeat(40)
    }

    fn parse<T: serde::de::DeserializeOwned + Validate>(value: Value) -> Option<T> {
        let parsed: T = serde_json::from_value(value).ok()?;
        parsed.validate().ok()?;
        Some(parsed)
    }

    fn unavailable<T: std::fmt::Debug>(result: Result<T>) {
        let error = result.unwrap_err();
        let expected = error.as_expected().expect("an expected error");
        assert_eq!(expected.code, ErrorCode::Unavailable);
        assert_eq!(expected.message, "This part of the application is not available yet.");
    }

    /// The core crate reads the same two requests for its own channels. The shell's types must
    /// accept and refuse exactly what those do, until they are replaced by them.
    #[test]
    fn file_history_and_blame_requests_are_read_as_the_core_crate_reads_them() {
        use git_workbench_core::repositories::file_history::{
            RepositoryBlameOpenRequest, RepositoryFileHistoryOpenRequest,
        };

        let base = json!({ "id": repository(), "commitId": commit(), "path": "src/main.rs", "theme": "dark" });
        let with = |changes: Value| {
            let mut value = base.clone();
            for (name, change) in changes.as_object().unwrap() {
                value[name] = change.clone();
            }
            value
        };
        let without = |name: &str| {
            let mut value = base.clone();
            value.as_object_mut().unwrap().remove(name);
            value
        };
        let samples = [
            base.clone(),
            with(json!({ "theme": "system" })),
            with(json!({ "theme": "Dark" })),
            with(json!({ "theme": null })),
            without("theme"),
            without("path"),
            with(json!({ "id": "repo-abc" })),
            with(json!({ "id": 7 })),
            with(json!({ "commitId": "HEAD" })),
            with(json!({ "commitId": "B".repeat(40) })),
            with(json!({ "commitId": "c".repeat(64) })),
            with(json!({ "path": "" })),
            with(json!({ "path": "/etc/passwd" })),
            with(json!({ "path": "a/../b" })),
            with(json!({ "path": "a/./b" })),
            with(json!({ "path": "a//b" })),
            with(json!({ "path": "a/" })),
            with(json!({ "path": "a\u{0}b" })),
            with(json!({ "path": "x".repeat(32_769) })),
            with(json!({ "path": "x".repeat(32_768) })),
            with(json!({ "readId": "3f2b8c1e-5d4a-4b6c-9e7f-1a2b3c4d5e6f" })),
            with(json!({ "readId": "not-a-uuid" })),
            with(json!({ "readId": null })),
            with(json!({ "scope": { "kind": "file" } })),
            with(json!({ "scope": { "kind": "directory" } })),
            with(json!({ "scope": { "kind": "lines", "start": 3, "end": 9 } })),
            with(json!({ "scope": { "kind": "lines", "start": 9, "end": 3 } })),
            with(json!({ "scope": { "kind": "lines", "start": 0, "end": 3 } })),
            with(json!({ "scope": { "kind": "lines", "start": 1, "end": 100_000 } })),
            with(json!({ "scope": { "kind": "lines", "start": 1, "end": 100_001 } })),
            with(json!({ "scope": { "kind": "lines", "start": 1.5, "end": 3 } })),
            with(json!({ "scope": { "kind": "file", "start": 1 } })),
            with(json!({ "scope": { "kind": "tree" } })),
            with(json!({ "scope": null })),
            with(json!({ "extra": true })),
        ];
        let mut accepted = 0;
        for sample in samples {
            let history = parse::<FileHistoryRequest>(sample.clone()).is_some();
            assert_eq!(
                history,
                parse::<RepositoryFileHistoryOpenRequest>(sample.clone()).is_some(),
                "file history: {sample}"
            );
            assert_eq!(
                parse::<BlameRequest>(sample.clone()).is_some(),
                parse::<RepositoryBlameOpenRequest>(sample.clone()).is_some(),
                "blame: {sample}"
            );
            accepted += usize::from(history);
        }
        // The comparison would also pass if both sides refused everything.
        assert_eq!(accepted, 9);
    }

    #[tokio::test]
    async fn the_pending_backend_refuses_every_request_and_ignores_notifications() {
        let backend = PendingBackend;
        backend.main_window_opened(1, DEFAULT_WORKSPACE_ID);
        backend.document_loading(1);
        backend.window_closed(1);
        unavailable(backend.known_workspaces().await);
        unavailable(backend.activate_workspace(DEFAULT_WORKSPACE_ID).await);
        unavailable(backend.has_running_operation(1));
        unavailable(backend.open_repository(1, Path::new("/work/repository")).await);
        let request = InspectorRequest::Blame(BlameRequest {
            id: repository(),
            commit_id: commit(),
            path: "src/main.rs".into(),
            read_id: None,
            theme: Theme::Dark,
        });
        unavailable(backend.inspector_context(1, &request).await);
        unavailable(backend.attach_inspection_session(2, 1, &repository()).await);
        backend.drain().await;
        backend.dispose();
    }

    #[test]
    fn commit_details_requests_follow_the_contract() {
        let request = json!({ "id": repository(), "commitId": commit(), "tab": "changes", "theme": "system" });
        let parsed: CommitDetailsRequest = parse(request.clone()).unwrap();
        assert_eq!(parsed.tab, CommitDetailsTab::Changes);
        assert_eq!(parsed.path, None);
        let with = |key: &str, value: Value| {
            let mut changed = request.clone();
            changed[key] = value;
            changed
        };
        assert_eq!(
            parse::<CommitDetailsRequest>(with("path", json!("src/lib.rs")))
                .unwrap()
                .path
                .as_deref(),
            Some("src/lib.rs")
        );
        // The root of the tree is the empty path.
        assert!(parse::<CommitDetailsRequest>(with("path", json!(""))).is_some());
        for invalid in [
            with("id", json!("HEAD")),
            with("commitId", json!("HEAD")),
            with("tab", json!("files")),
            with("theme", json!("blue")),
            with("path", Value::Null),
            with("path", json!("/etc/passwd")),
            with("path", json!("a/../b")),
            with("path", json!("a//b")),
            with("path", json!("a/")),
            with("path", json!("a\0b")),
            with("extra", json!(true)),
            json!({ "id": repository(), "commitId": commit(), "tab": "commit" }),
            json!([]),
        ] {
            assert!(parse::<CommitDetailsRequest>(invalid.clone()).is_none(), "{invalid}");
        }
    }

    #[test]
    fn file_history_and_blame_requests_follow_the_contract() {
        let request = json!({ "id": repository(), "commitId": commit(), "path": "src/lib.rs", "theme": "dark" });
        let with = |key: &str, value: Value| {
            let mut changed = request.clone();
            changed[key] = value;
            changed
        };
        let plain: FileHistoryRequest = parse(request.clone()).unwrap();
        assert_eq!((plain.scope, plain.read_id.as_deref()), (None, None));
        assert!(parse::<BlameRequest>(request.clone()).is_some());

        let scoped: FileHistoryRequest =
            parse(with("scope", json!({ "kind": "lines", "start": 10, "end": 20 }))).unwrap();
        assert_eq!(scoped.scope, Some(HistoryScope::Lines { start: 10, end: 20 }));
        for scope in [json!({ "kind": "file" }), json!({ "kind": "directory" })] {
            assert!(parse::<FileHistoryRequest>(with("scope", scope)).is_some());
        }
        let read = with("readId", json!("123e4567-e89b-12d3-a456-426614174000"));
        assert!(parse::<FileHistoryRequest>(read.clone()).is_some());
        assert!(parse::<BlameRequest>(read).is_some());

        for invalid in [
            with("path", json!("")),
            with("path", json!("./src")),
            with("readId", json!("not-a-uuid")),
            with("readId", Value::Null),
            with("scope", Value::Null),
            with("scope", json!({ "kind": "symbol" })),
            with("scope", json!({ "kind": "file", "start": 1 })),
            with("scope", json!({ "kind": "lines", "start": 1 })),
            with("scope", json!({ "kind": "lines", "start": 0, "end": 5 })),
            with("scope", json!({ "kind": "lines", "start": 9, "end": 5 })),
            with("scope", json!({ "kind": "lines", "start": 1, "end": 100_001 })),
            with("scope", json!({ "kind": "lines", "start": 1, "end": 1_000_001 })),
            with("scope", json!({ "kind": "lines", "start": 1, "end": 2, "extra": 3 })),
            with("scope", json!({ "kind": "lines", "start": 1.5, "end": 2 })),
        ] {
            assert!(parse::<FileHistoryRequest>(invalid.clone()).is_none(), "{invalid}");
        }
        // The widest range the contract accepts.
        assert!(parse::<FileHistoryRequest>(with(
            "scope",
            json!({ "kind": "lines", "start": 900_001, "end": 1_000_000 })
        ))
        .is_some());
        // Blame takes neither a scope nor an unknown field.
        assert!(parse::<BlameRequest>(with("scope", json!({ "kind": "file" }))).is_none());
    }

    #[test]
    fn a_scope_is_written_as_the_contract_reads_it() {
        assert_eq!(
            serde_json::to_value(HistoryScope::File).unwrap(),
            json!({ "kind": "file" })
        );
        assert_eq!(
            serde_json::to_value(HistoryScope::Lines { start: 3, end: 9 }).unwrap(),
            json!({ "kind": "lines", "start": 3, "end": 9 })
        );
        assert_eq!(serde_json::to_value(Theme::System).unwrap(), json!("system"));
        assert_eq!(serde_json::to_value(CommitDetailsTab::Tree).unwrap(), json!("tree"));
    }

    #[test]
    fn an_inspector_request_knows_its_kind_and_repository() {
        let request = InspectorRequest::FileHistory(FileHistoryRequest {
            id: repository(),
            commit_id: commit(),
            path: "README.md".into(),
            scope: None,
            read_id: None,
            theme: Theme::Light,
        });
        assert_eq!(request.kind(), InspectorKind::FileHistory);
        assert_eq!(request.repository_id(), repository());
    }
}
