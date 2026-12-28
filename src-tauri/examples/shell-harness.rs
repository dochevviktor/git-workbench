//! The real shell on a scripted backend, for `node scripts/tauri-headless.ts windows`.
//!
//! The application's own binary is wired to `PendingBackend` until the repository backend is
//! connected, and a pending backend cannot open an inspector, a second workspace or a launch
//! path. This example answers those calls from a script, so that the shell's windows can be
//! exercised under a private compositor: every call the shell makes is printed to standard error
//! as a `backend: ...` line for the verification to read.
//!
//! It is a test double and is never part of a bundle (`tauri build` does not build examples).

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use git_workbench_core::dto::RepositorySummary;
use git_workbench_core::ipc::{Caller, OwnerId};
use git_workbench_core::{Error, Result};
use git_workbench_lib::backend::{InspectorRequest, KnownWorkspaces, ShellBackend};
use git_workbench_lib::connect::BackendSeam;
use serde_json::{json, Value};

/// The second workspace of the script. The first is `default`.
const SECOND_WORKSPACE: &str = "3f2b8c1e-5d4a-4b6c-9e7f-1a2b3c4d5e6f";

fn note(call: String) {
    // One write for one line: standard error is not buffered, and the lines of the windows'
    // consoles must not land in the middle of it.
    let _ = std::io::stderr().write_all(format!("backend: {call}\n").as_bytes());
}

struct Scripted;

#[async_trait]
impl ShellBackend for Scripted {
    fn main_window_opened(&self, owner_id: OwnerId, workspace_id: &str) {
        note(format!("main_window_opened owner={owner_id} workspace={workspace_id}"));
    }

    fn document_loading(&self, owner_id: OwnerId) {
        note(format!("document_loading owner={owner_id}"));
    }

    fn window_closed(&self, owner_id: OwnerId) {
        note(format!("window_closed owner={owner_id}"));
    }

    async fn known_workspaces(&self) -> Result<KnownWorkspaces> {
        Ok(KnownWorkspaces {
            last_active_id: "default".to_owned(),
            ids: vec!["default".to_owned(), SECOND_WORKSPACE.to_owned()],
        })
    }

    async fn activate_workspace(&self, workspace_id: &str) -> Result<()> {
        note(format!("activate_workspace {workspace_id}"));
        Ok(())
    }

    fn has_running_operation(&self, _owner_id: OwnerId) -> Result<bool> {
        Ok(false)
    }

    async fn open_repository(&self, owner_id: OwnerId, path: &Path) -> Result<RepositorySummary> {
        note(format!("open_repository owner={owner_id} path={}", path.display()));
        let directory = path.display().to_string();
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        Ok(serde_json::from_value(json!({
            "id": format!("repo-{}", "a".repeat(64)),
            "name": name,
            "path": directory,
            "worktreePath": directory,
            "gitDir": format!("{directory}/.git"),
            "commonDir": format!("{directory}/.git"),
            "bare": false,
            "head": { "state": "unborn", "name": "main", "commit": null },
            "workingTree": { "state": "clean", "changedFileCount": 0 },
        }))?)
    }

    async fn inspector_context(&self, source_owner_id: OwnerId, request: &InspectorRequest) -> Result<Value> {
        note(format!(
            "inspector_context source={source_owner_id} kind={:?}",
            request.kind()
        ));
        match request {
            InspectorRequest::Blame(blame) => Ok(json!({
                "repositoryId": blame.id,
                "commitId": blame.commit_id,
                "path": blame.path,
                "theme": blame.theme,
            })),
            InspectorRequest::FileHistory(history) => Ok(json!({
                "repositoryId": history.id,
                "commitId": history.commit_id,
                "path": history.path,
                "theme": history.theme,
            })),
            InspectorRequest::CommitDetails(_) => Err(Error::invalid_request("The selected commit is not available.")),
        }
    }

    async fn attach_inspection_session(
        &self,
        inspector_owner_id: OwnerId,
        source_owner_id: OwnerId,
        repository_id: &str,
    ) -> Result<()> {
        note(format!(
            "attach_inspection_session inspector={inspector_owner_id} source={source_owner_id} repository={repository_id}"
        ));
        Ok(())
    }

    async fn drain(&self) {
        note("drain".to_owned());
    }

    fn dispose(&self) {
        note("dispose".to_owned());
    }
}

fn main() {
    git_workbench_lib::run_with(|seam: BackendSeam<'_>| {
        // The one backend channel the renderer needs before it draws its window frame.
        seam.router.register("workspace:list", |_caller: Caller, (): ()| async {
            Ok(json!({
                "revision": 0,
                "activeId": "default",
                "entries": [
                    { "id": "default", "name": "Default", "tabColors": {}, "open": true },
                    { "id": SECOND_WORKSPACE, "name": "Second", "tabColors": {}, "open": false },
                ],
            }))
        });
        note(format!("connected profile={}", seam.profile_directory.display()));
        Arc::new(Scripted)
    });
}
