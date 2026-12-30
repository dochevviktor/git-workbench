//! THE BACKEND CONNECTION.
//!
//! This is the one place where the shell meets the services of the core crate. [`connect_backend`]
//! is called once while the application starts, and what it returns serves the whole run: it
//! builds the backend on the profile directory, the desktop and the two things that differ in a
//! test build (`services.rs`), registers the backend's request channels, and fronts the backend
//! with the calls the shell makes because of something a window did.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use git_workbench_core::backend::{
    AccountCredentials, Backend, BackendOptions, CommitDetailsTab as BackendTab, GitSource, InspectionRequest,
    InspectorTheme, ProfilePaths,
};
use git_workbench_core::dto::RepositorySummary;
use git_workbench_core::git::credential_broker::CredentialBroker;
use git_workbench_core::git::executable::windows_git_locations;
use git_workbench_core::git::{CredentialBridge, GitRunnerOptions};
use git_workbench_core::http::{HttpError, HttpRequest, HttpResponse, HttpTransport, ReqwestTransport, SharedHttp};
use git_workbench_core::ipc::{FailureLog, OwnerId, Router};
use git_workbench_core::repositories::file_history::RepositoryHistoryScope;
use git_workbench_core::shell::SharedShell;
use git_workbench_core::{Error, Result};
use serde_json::Value;

use crate::backend::{CommitDetailsTab, HistoryScope, InspectorRequest, KnownWorkspaces, ShellBackend, Theme};
use crate::services;

/// How the application names itself to the hosting services, as the Electron application did.
const USER_AGENT: &str = "Git-Workbench";

/// What the backend is given to start from.
pub struct BackendSeam<'a> {
    /// The directory of every profile file (`recent-repositories.json`, `repository-workspace.json`
    /// and the rest). It is the default one or the one `--user-data-dir` named.
    pub profile_directory: &'a Path,
    /// The desktop as the backend sees it: events to one window, native dialogs, the system
    /// browser and file manager, and the clipboard.
    pub shell: SharedShell,
    /// The router of the `ipc` command. The backend registers the handler of every contract
    /// channel that is not in `channels::SHELL_CHANNELS`; the shell adds its own afterwards, and
    /// the router panics at startup if a channel is registered twice.
    pub router: &'a mut Router,
    /// Receives the failures the backend does not show to the user.
    pub failure_log: FailureLog,
}

/// Connects the backend.
///
/// Called once, on the main thread, inside the context of the Tokio runtime that also runs the
/// `ipc` command, so `tokio::spawn` works here. No window exists yet. Nothing is read and no
/// process is started here: the stores load at first use and Git is looked for at the first
/// request.
pub fn connect_backend(seam: BackendSeam<'_>) -> Arc<dyn ShellBackend> {
    let BackendSeam {
        profile_directory,
        shell,
        router,
        failure_log,
    } = seam;

    // Git asks this executable for the credentials of a connected account (`helper.rs`). Without
    // its own path the application still works; Git then uses whatever the user configured.
    let credentials = AccountCredentials::new();
    let bridge = match std::env::current_exe() {
        Ok(executable) => {
            Some(Arc::new(CredentialBroker::new(credentials.clone(), executable)) as Arc<dyn CredentialBridge>)
        }
        Err(error) => {
            eprintln!("Connected accounts are not offered to Git: the application's own path is unknown ({error}).");
            None
        }
    };
    let git = GitSource::Selected(GitRunnerOptions {
        credentials: bridge,
        // Git for Windows can be installed without being on `PATH`, and the installer brings a copy
        // for a system without Git. Both are tried after `PATH` and never replace a Git the user
        // selected. Empty on other systems.
        fallback_executables: windows_git_locations(),
        ..GitRunnerOptions::default()
    });

    let production: SharedHttp = match ReqwestTransport::new(USER_AGENT) {
        Ok(transport) => Arc::new(transport),
        Err(error) => {
            eprintln!("Hosting services cannot be reached: {error}");
            Arc::new(NoTransport(error))
        }
    };

    let mut options = BackendOptions::new(
        shell,
        services::http_transport(production),
        ProfilePaths::from_directory(profile_directory),
        git,
        services::key_provider(),
    );
    options.git_credentials = credentials;
    options.failure_log = Some(failure_log);
    let backend = Backend::new(options);
    git_workbench_core::backend::register(router, &backend);
    Arc::new(ConnectedBackend { backend })
}

/// Stands in for the HTTP transport when it could not be built (the system's TLS setup is
/// unusable): every request fails with the reason, and everything that needs no network works.
struct NoTransport(HttpError);

#[async_trait]
impl HttpTransport for NoTransport {
    async fn send(&self, _request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
        Err(self.0.clone())
    }
}

/// The shell's calls, answered by the backend.
struct ConnectedBackend {
    backend: Arc<Backend>,
}

#[async_trait]
impl ShellBackend for ConnectedBackend {
    fn main_window_opened(&self, owner_id: OwnerId, workspace_id: &str) {
        // The one failure is a second binding of the same window, which the shell never makes.
        if let Err(error) = self.backend.main_window_opened(owner_id, workspace_id) {
            eprintln!("A window could not be bound to its workspace: {error}");
        }
    }

    fn document_loading(&self, owner_id: OwnerId) {
        self.backend.document_loading(owner_id);
    }

    fn main_window_focused(&self, owner_id: OwnerId) {
        self.backend.refresh_window(owner_id);
    }

    fn window_closed(&self, owner_id: OwnerId) {
        self.backend.dispose_window(owner_id);
    }

    async fn known_workspaces(&self) -> Result<KnownWorkspaces> {
        let known = self.backend.known_workspaces().await?;
        Ok(KnownWorkspaces {
            last_active_id: known.last_active_id,
            ids: known.ids,
        })
    }

    async fn activate_workspace(&self, workspace_id: &str) -> Result<()> {
        self.backend.activate_workspace(workspace_id).await
    }

    fn has_running_operation(&self, owner_id: OwnerId) -> Result<bool> {
        Ok(self.backend.has_running_operation(owner_id))
    }

    async fn open_repository(&self, owner_id: OwnerId, path: &Path) -> Result<RepositorySummary> {
        // The contract carries paths as text, so a path that is not Unicode cannot be a tab.
        let Some(path) = path.to_str() else {
            return Err(Error::invalid_request(
                "That path cannot be opened: its name is not valid Unicode.",
            ));
        };
        self.backend.open(owner_id, path, None).await
    }

    async fn inspector_context(&self, source_owner_id: OwnerId, request: &InspectorRequest) -> Result<Value> {
        self.backend
            .inspector_context(source_owner_id, &inspection_request(request))
            .await
    }

    async fn attach_inspection_session(
        &self,
        inspector_owner_id: OwnerId,
        source_owner_id: OwnerId,
        repository_id: &str,
    ) -> Result<()> {
        self.backend
            .attach_inspection_session(inspector_owner_id, source_owner_id, repository_id)
            .await
    }

    async fn drain(&self) {
        self.backend.drain().await;
    }

    fn dispose(&self) {
        self.backend.dispose();
    }
}

/// The shell's validated request in the backend's words, field by field.
fn inspection_request(request: &InspectorRequest) -> InspectionRequest {
    match request {
        InspectorRequest::CommitDetails(request) => InspectionRequest::CommitDetails {
            id: request.id.clone(),
            commit_id: request.commit_id.clone(),
            tab: match request.tab {
                CommitDetailsTab::Commit => BackendTab::Commit,
                CommitDetailsTab::Changes => BackendTab::Changes,
                CommitDetailsTab::Tree => BackendTab::Tree,
            },
            path: request.path.clone(),
            theme: theme(request.theme),
        },
        InspectorRequest::FileHistory(request) => InspectionRequest::FileHistory {
            id: request.id.clone(),
            commit_id: request.commit_id.clone(),
            path: request.path.clone(),
            scope: request.scope.map(|scope| match scope {
                HistoryScope::File => RepositoryHistoryScope::File {},
                HistoryScope::Directory => RepositoryHistoryScope::Directory {},
                HistoryScope::Lines { start, end } => RepositoryHistoryScope::Lines { start, end },
            }),
            read_id: request.read_id.clone(),
            theme: theme(request.theme),
        },
        InspectorRequest::Blame(request) => InspectionRequest::Blame {
            id: request.id.clone(),
            commit_id: request.commit_id.clone(),
            path: request.path.clone(),
            read_id: request.read_id.clone(),
            theme: theme(request.theme),
        },
    }
}

fn theme(theme: Theme) -> InspectorTheme {
    match theme {
        Theme::System => InspectorTheme::System,
        Theme::Light => InspectorTheme::Light,
        Theme::Dark => InspectorTheme::Dark,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::backend::{BlameRequest, CommitDetailsRequest, FileHistoryRequest};

    fn repository() -> String {
        format!("repo-{}", "a".repeat(64))
    }

    #[test]
    fn an_inspector_request_reaches_the_backend_field_by_field() {
        let commit = "b".repeat(40);
        let details: CommitDetailsRequest = serde_json::from_value(json!({
            "id": repository(), "commitId": commit, "tab": "tree", "path": "src/a.rs", "theme": "dark",
        }))
        .unwrap();
        assert_eq!(
            inspection_request(&InspectorRequest::CommitDetails(details)),
            InspectionRequest::CommitDetails {
                id: repository(),
                commit_id: commit.clone(),
                tab: BackendTab::Tree,
                path: Some("src/a.rs".to_owned()),
                theme: InspectorTheme::Dark,
            }
        );

        let read = "123e4567-e89b-42d3-a456-426614174000";
        let history: FileHistoryRequest = serde_json::from_value(json!({
            "id": repository(), "commitId": commit, "path": "a", "theme": "light",
            "scope": { "kind": "lines", "start": 3, "end": 9 }, "readId": read,
        }))
        .unwrap();
        assert_eq!(
            inspection_request(&InspectorRequest::FileHistory(history)),
            InspectionRequest::FileHistory {
                id: repository(),
                commit_id: commit.clone(),
                path: "a".to_owned(),
                scope: Some(RepositoryHistoryScope::Lines { start: 3, end: 9 }),
                read_id: Some(read.to_owned()),
                theme: InspectorTheme::Light,
            }
        );

        let blame: BlameRequest = serde_json::from_value(json!({
            "id": repository(), "commitId": commit, "path": "a", "theme": "system",
        }))
        .unwrap();
        assert_eq!(
            inspection_request(&InspectorRequest::Blame(blame)),
            InspectionRequest::Blame {
                id: repository(),
                commit_id: commit,
                path: "a".to_owned(),
                read_id: None,
                theme: InspectorTheme::System,
            }
        );
    }
}
