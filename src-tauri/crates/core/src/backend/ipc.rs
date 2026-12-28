//! The request channels of the session core.
//!
//! Every handler is a thin adapter: it names the window, hands the validated input to the
//! backend, and shapes the answer. Dialogs and the file manager are reached through the shell.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;

use super::operations::AutomaticFetch;
use super::preferences::ProductivityPreferences;
use super::sessions::RepositoryLocation;
use super::{slices, Backend};
use crate::error::{Error, Result};
use crate::git::instance_store::GitInstance;
use crate::ipc::channels;
use crate::ipc::strict::nullable;
use crate::ipc::validate::{
    check, is_operation_id, is_repository_id, is_repository_path, is_source_directory_id, max_items,
};
use crate::ipc::{Caller, RepositorySession, Router, Validate, Validation};
use crate::shell::OpenDialog;
use crate::stores::manager::{RepositoryManagerAction, RepositoryManagerLocation};
use crate::stores::named_workspaces::WorkspaceEdit;
use crate::stores::tabs::RepositoryTabOrientation;

/// `{ id, trusted }` of `repository:set-trust`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustRequest {
    id: String,
    trusted: bool,
}

impl Validate for TrustRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")
    }
}

/// `repositoryOpenSchema` and `sourceDirectoryRequestSchema`: a directory the user chose.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathRequest {
    path: String,
}

impl Validate for PathRequest {
    fn validate(&self) -> Validation {
        check(is_repository_path(&self.path), "repository path")
    }
}

/// `repositoryInitializeSchema`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InitializeRequest {
    path: String,
    bare: bool,
}

impl Validate for InitializeRequest {
    fn validate(&self) -> Validation {
        check(is_repository_path(&self.path), "repository path")
    }
}

/// `repositoryTabOrientationRequestSchema`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TabOrientationRequest {
    tab_orientation: RepositoryTabOrientation,
}

impl Validate for TabOrientationRequest {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

/// `{ visible }` of `repository:set-list-visible`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListVisibleRequest {
    visible: bool,
}

impl Validate for ListVisibleRequest {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

/// `{ ids }` of `repository:reorder-tabs`: every open tab once, in the new order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderRequest {
    ids: Vec<String>,
}

impl Validate for ReorderRequest {
    fn validate(&self) -> Validation {
        max_items(&self.ids, 20, "tab order")?;
        check(self.ids.iter().all(|id| is_repository_id(id)), "repository id")?;
        let distinct: std::collections::HashSet<&String> = self.ids.iter().collect();
        check(distinct.len() == self.ids.len(), "tab order repeats a tab")
    }
}

/// `sourceDirectorySessionSchema`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceDirectoryRequest {
    id: String,
}

impl Validate for SourceDirectoryRequest {
    fn validate(&self) -> Validation {
        check(is_source_directory_id(&self.id), "source directory id")
    }
}

/// `recoverRepositoryTabSchema`: the saved tab and the folder it is now in, or `null` to forget
/// the tab.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverTabRequest {
    id: String,
    #[serde(deserialize_with = "nullable")]
    path: Option<String>,
}

impl Validate for RecoverTabRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.path.as_deref().is_none_or(is_repository_path), "repository path")
    }
}

/// `repositoryOperationSessionSchema`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationRequest {
    operation_id: String,
}

impl Validate for OperationRequest {
    fn validate(&self) -> Validation {
        check(is_operation_id(&self.operation_id), "operation id")
    }
}

/// Shows a dialog for one existing file or directory. `None` when the user cancelled.
async fn pick(backend: &Backend, caller: Caller, title: &str, directories: bool) -> Result<Option<String>> {
    let selected = backend
        .shell()
        .pick_paths(
            caller.owner_id,
            OpenDialog {
                title: Some(title.to_owned()),
                directories,
                ..OpenDialog::default()
            },
        )
        .await?;
    Ok(selected
        .into_iter()
        .next()
        .map(|path| path.to_string_lossy().into_owned()))
}

/// Registers one handler that receives the backend, the caller and the validated input.
macro_rules! handle {
    ($router:expr, $backend:expr, $channel:expr, |$this:ident, $caller:pat_param, $input:ident : $kind:ty| $body:expr) => {{
        let backend = Arc::clone($backend);
        $router.register($channel, move |$caller: Caller, $input: $kind| {
            let $this = Arc::clone(&backend);
            async move { $body }
        });
    }};
}

/// Registers every request channel the backend answers: the session core's own, and those of the
/// feature slices that are part of the build.
///
/// # Panics
///
/// When a channel is registered twice: by two slices, or by a slice and the session core.
pub fn register(router: &mut Router, backend: &Arc<Backend>) {
    register_session_core(router, backend);
    slices::register(router, backend);
}

/// Registers the session core's own channels and nothing of the slices.
pub(super) fn register_session_core(router: &mut Router, backend: &Arc<Backend>) {
    // Application-wide settings.
    handle!(
        router,
        backend,
        channels::SETTINGS_GET_PRODUCTIVITY,
        |backend, _, _input: ()| backend.productivity_preferences().read().await
    );
    handle!(
        router,
        backend,
        channels::SETTINGS_SET_PRODUCTIVITY,
        |backend, _, request: ProductivityPreferences| {
            let saved = backend.productivity_preferences().save(request).await?;
            backend.settings_changed();
            Ok(saved)
        }
    );
    handle!(
        router,
        backend,
        channels::SETTINGS_GET_GIT_INSTANCE,
        |backend, _, _input: ()| backend.git_instances().read().await
    );
    handle!(
        router,
        backend,
        channels::SETTINGS_SAVE_GIT_INSTANCE,
        |backend, _, request: GitInstance| backend.git_instances().save(request).await
    );
    handle!(
        router,
        backend,
        channels::SETTINGS_PICK_GIT_INSTANCE,
        |backend, caller, _input: ()| pick(&backend, caller, "Select Git executable", false).await
    );
    handle!(router, backend, channels::GIT_GET_INFO, |backend, _, _input: ()| {
        Ok(backend.git_info().await)
    });

    // Workspaces.
    handle!(
        router,
        backend,
        channels::WORKSPACE_LIST,
        |backend, caller, _input: ()| backend.workspaces(caller).await
    );
    handle!(
        router,
        backend,
        channels::WORKSPACE_EDIT,
        |backend, caller, request: WorkspaceEdit| backend.edit_workspace(caller, request).await
    );

    // Sessions and tabs.
    handle!(
        router,
        backend,
        channels::REPOSITORY_SET_TRUST,
        |backend, caller, request: TrustRequest| backend.set_trust(caller, &request.id, request.trusted).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_PICK_DIRECTORY,
        |backend, caller, _input: ()| pick(&backend, caller, "Choose a directory", true).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_LIST_RECENT,
        |backend, caller, _input: ()| backend.list_recent(caller).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_LIST_OPEN,
        |backend, caller, _input: ()| backend.list_open(caller).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_OPEN,
        |backend, caller, request: PathRequest| backend.open(caller, &request.path, None).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_INITIALIZE,
        |backend, caller, request: InitializeRequest| backend.initialize(caller, &request.path, request.bare).await
    );
    handle!(router, backend, channels::REPOSITORY_GET_AUTOMATIC_FETCH, |backend,
                                                                        _,
                                                                        _input: (
    )| {
        backend.automatic_fetch().await
    });
    handle!(
        router,
        backend,
        channels::REPOSITORY_SET_AUTOMATIC_FETCH,
        |backend, _, request: AutomaticFetch| backend.set_automatic_fetch(request.enabled).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_CLOSE,
        |backend, caller, request: RepositorySession| backend.close(caller, &request.id).await
    );
    handle!(router, backend, channels::REPOSITORY_GET_TAB_PREFERENCES, |backend,
                                                                        caller,
                                                                        _input: (
    )| {
        backend.tab_preferences(caller).await
    });
    handle!(
        router,
        backend,
        channels::REPOSITORY_SET_TAB_ORIENTATION,
        |backend, caller, request: TabOrientationRequest| {
            backend.set_tab_orientation(caller, request.tab_orientation).await
        }
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_SELECT_TAB,
        |backend, caller, request: RepositorySession| backend.select_tab(caller, &request.id).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_SET_LIST_VISIBLE,
        |backend, caller, request: ListVisibleRequest| {
            let orientation = if request.visible {
                RepositoryTabOrientation::Vertical
            } else {
                RepositoryTabOrientation::Horizontal
            };
            backend.set_tab_orientation(caller, orientation).await
        }
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_REORDER_TABS,
        |backend, caller, request: ReorderRequest| backend.reorder_tabs(caller, &request.ids).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_REMOVE_RECENT,
        |backend, _, request: RepositorySession| backend.remove_recent(&request.id).await
    );

    // The repository manager.
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_LIST,
        |backend, caller, _input: ()| backend.list_manager(caller).await
    );
    handle!(router, backend, channels::REPOSITORY_MANAGER_START_SCAN, |backend,
                                                                       caller,
                                                                       _input: (
    )| {
        Ok(backend.start_manager_scan(caller))
    });
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_GET_SCAN,
        |backend, caller, _input: ()| Ok(backend.manager_scan(caller))
    );
    handle!(router, backend, channels::REPOSITORY_MANAGER_CANCEL_SCAN, |backend,
                                                                        caller,
                                                                        _input: (
    )| {
        backend.cancel_manager_scan(caller);
        Ok(())
    });
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_EDIT,
        |backend, caller, request: RepositoryManagerAction| backend.edit_manager(caller, request).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_OVERVIEW,
        |backend, caller, request: RepositoryManagerLocation| backend.manager_overview(caller, &request).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY,
        |backend, caller, request: PathRequest| backend.add_source_directory(caller, &request.path).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY,
        |backend, _, request: SourceDirectoryRequest| backend.remove_source_directory(&request.id).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY,
        |backend, caller, request: SourceDirectoryRequest| {
            backend.rescan_source_directory(caller, &request.id).await
        }
    );

    // Recovery of saved tabs and settings.
    handle!(
        router,
        backend,
        channels::REPOSITORY_GET_WORKSPACE_RECOVERY,
        |backend, caller, _input: ()| backend.workspace_recovery(caller).await
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_RECOVER_TAB,
        |backend, caller, request: RecoverTabRequest| {
            backend.recover_tab(caller, &request.id, request.path.as_deref()).await
        }
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_REVEAL_WORKSPACE_STORAGE,
        |backend, _, _input: ()| {
            let directory = backend.paths().directory();
            backend
                .shell()
                .open_path(&directory)
                .await
                .map_err(|_| Error::operation_failed("The settings folder could not be opened."))
        }
    );

    // Operations.
    handle!(
        router,
        backend,
        channels::REPOSITORY_LIST_OPERATIONS,
        |backend, caller, _input: ()| Ok(backend.list_operations(caller))
    );
    handle!(
        router,
        backend,
        channels::REPOSITORY_CANCEL_OPERATION,
        |backend, caller, request: OperationRequest| Ok(backend.cancel_operation(caller, &request.operation_id))
    );

    // Locations the backend issued.
    handle!(
        router,
        backend,
        channels::REPOSITORY_OPEN_IN_FILE_MANAGER,
        |backend, caller, request: RepositoryLocation| {
            let path = backend.resolve_location(caller, &request).await?;
            backend
                .shell()
                .open_path(Path::new(&path))
                .await
                .map_err(|_| Error::operation_failed("The file manager could not open that folder."))
        }
    );
}
