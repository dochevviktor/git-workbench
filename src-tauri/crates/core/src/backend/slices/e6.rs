//! The facade slice for AI, external tools, custom commands and Git LFS.
//!
//! - AI ([`ai`]): seven channels over one [`AiService`]. The credential stays in that service's
//!   memory; no answer carries it.
//! - External tools and custom commands ([`programs`]): the two stores, the file dialogs, and the
//!   runs, each an operation. A custom command runs inside the repository's mutation queue; an
//!   external tool runs beside everything else.
//! - Git LFS ([`lfs`]): two reads and three operations.
//!
//! The services live in [`Services`], which ends what a tab, a document or a window leaves behind.

mod ai;
mod lfs;
mod programs;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ai::service::{AiProviders, AiService};
use crate::backend::{Backend, Extension};
use crate::commands::service::CustomCommandService;
use crate::error::Result;
use crate::ipc::validate::Validate;
use crate::ipc::{channels, Caller, OwnerId, RepositorySession, Router};
use crate::shell::OpenDialog;
use crate::stores::custom_commands::CustomCommandStore;
use crate::stores::external_tools::ExternalToolStore;
use crate::tools::service::ExternalToolService;

/// The services of this slice and what they hold for the windows.
pub(crate) struct Services {
    ai: Arc<AiService>,
    tools: ExternalToolService,
    commands: CustomCommandService,
}

impl Extension for Services {
    fn create(backend: &Arc<Backend>) -> Self {
        let paths = backend.paths();
        Self {
            ai: Arc::new(AiService::new(
                AiProviders::new(Arc::clone(backend.http())),
                Some(paths.ai.clone()),
            )),
            tools: ExternalToolService::new(
                Arc::new(ExternalToolStore::new(paths.external_tools.clone())),
                backend.runner(),
            ),
            commands: CustomCommandService::with_clock(
                Arc::new(CustomCommandStore::new(paths.custom_commands.clone())),
                backend.runner(),
                Arc::clone(backend.clock()),
            ),
        }
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.ai.cancel(owner_id, Some(repository_id));
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.ai.cancel(owner_id, None);
        self.commands.dispose_owner(owner_id);
        self.tools.dispose_owner(owner_id);
    }

    fn main_window_opened(&self, _owner_id: OwnerId) {
        self.tools.remove_abandoned_files();
    }

    /// The tokens of a window's previews lived in the document that is replaced.
    fn document_loading(&self, owner_id: OwnerId) {
        self.ai.cancel(owner_id, None);
        self.commands.dispose_owner(owner_id);
    }

    fn shutdown(&self) {
        self.ai.disable();
        self.tools.dispose();
    }

    fn settled(&self) -> BoxFuture<'static, ()> {
        let (ai, tools) = (Arc::clone(&self.ai), self.tools.settled());
        Box::pin(async move {
            tokio::join!(ai.settled(), tools);
        })
    }
}

/// Asks the window for one existing file. `None` when the user dismissed the dialog.
async fn pick_file(backend: &Backend, owner_id: OwnerId, dialog: OpenDialog) -> Result<Option<PathBuf>> {
    let chosen = backend.shell().pick_paths(owner_id, dialog).await?;
    Ok(chosen.into_iter().next())
}

/// Registers `handle` for `channel` and hands it the backend with every request.
fn route<Input, Output, Handle, Fut>(router: &mut Router, backend: &Arc<Backend>, channel: &'static str, handle: Handle)
where
    Input: DeserializeOwned + Validate + Send + 'static,
    Output: Serialize + 'static,
    Handle: Fn(Arc<Backend>, Caller, Input) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Output>> + Send + 'static,
{
    let backend = Arc::clone(backend);
    router.register(channel, move |caller: Caller, request: Input| {
        handle(Arc::clone(&backend), caller, request)
    });
}

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    // Created now, so that its lifecycle hooks exist before the first window.
    let _ = backend.extension::<Services>();

    route(
        router,
        backend,
        channels::AI_GET_SETTINGS,
        |backend, _, (): ()| async move { backend.extension::<Services>().ai.get_settings().await },
    );
    route(
        router,
        backend,
        channels::AI_LIST_MODELS,
        |backend, caller, request| async move {
            backend
                .extension::<Services>()
                .ai
                .list_models(caller.owner_id, request)
                .await
        },
    );
    route(
        router,
        backend,
        channels::AI_CONFIGURE,
        |backend, caller, request| async move { ai::configure(&backend, caller.owner_id, request).await },
    );
    route(router, backend, channels::AI_DISABLE, |backend, _, (): ()| async move {
        Ok(backend.extension::<Services>().ai.disable())
    });
    route(
        router,
        backend,
        channels::AI_PREVIEW,
        |backend, caller, request| async move { ai::preview(&backend, caller.owner_id, request).await },
    );
    route(
        router,
        backend,
        channels::AI_SEND,
        |backend, caller, request| async move { ai::send(&backend, caller.owner_id, request).await },
    );
    route(
        router,
        backend,
        channels::AI_CANCEL,
        |backend, caller, request| async move {
            ai::cancel(&backend, caller.owner_id, &request);
            Ok(())
        },
    );

    route(
        router,
        backend,
        channels::EXTERNAL_TOOLS_LIST,
        |backend, _, (): ()| async move { backend.extension::<Services>().tools.store().list().await },
    );
    route(
        router,
        backend,
        channels::EXTERNAL_TOOLS_SAVE,
        |backend, _, request| async move {
            let tools = backend.extension::<Services>().tools.store().save(request).await?;
            backend.settings_changed();
            Ok(tools)
        },
    );
    route(
        router,
        backend,
        channels::EXTERNAL_TOOLS_REMOVE,
        |backend, _, request| async move {
            let tools = backend.extension::<Services>().tools.store().remove(&request).await?;
            backend.settings_changed();
            Ok(tools)
        },
    );
    route(
        router,
        backend,
        channels::EXTERNAL_TOOLS_RUN,
        |backend, caller, request| async move { programs::start_tool(&backend, caller.owner_id, request) },
    );
    route(
        router,
        backend,
        channels::EXTERNAL_TOOLS_PICK_EXECUTABLE,
        |backend, caller, (): ()| async move {
            programs::pick_program_file(&backend, caller.owner_id, "Select external tool executable").await
        },
    );

    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_LIST,
        |backend, _, (): ()| async move { backend.extension::<Services>().commands.store().list().await },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_SAVE,
        |backend, _, request| async move {
            let commands = backend.extension::<Services>().commands.store().save(request).await?;
            backend.settings_changed();
            Ok(commands)
        },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_REMOVE,
        |backend, _, request| async move {
            let commands = backend
                .extension::<Services>()
                .commands
                .store()
                .remove(&request)
                .await?;
            backend.settings_changed();
            Ok(commands)
        },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_PREVIEW,
        |backend, caller, request| async move { programs::preview_command(&backend, caller.owner_id, request).await },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_RUN,
        |backend, caller, request| async move { programs::start_command(&backend, caller.owner_id, request) },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_PICK_INPUT_FILE,
        |backend, caller, (): ()| async move {
            programs::pick_program_file(&backend, caller.owner_id, "Select command input file").await
        },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_IMPORT,
        |backend, caller, (): ()| async move { programs::import_commands(&backend, caller.owner_id).await },
    );
    route(
        router,
        backend,
        channels::CUSTOM_COMMANDS_EXPORT,
        |backend, caller, request| async move { programs::export_command(&backend, caller.owner_id, &request).await },
    );

    route(
        router,
        backend,
        channels::REPOSITORY_GET_LFS_FILE,
        |backend, caller, request| async move { lfs::file(&backend, caller.owner_id, request).await },
    );
    route(
        router,
        backend,
        channels::REPOSITORY_GET_LFS_CONTEXT,
        |backend, caller, request: RepositorySession| async move {
            lfs::context(&backend, caller.owner_id, &request.id).await
        },
    );
    route(
        router,
        backend,
        channels::REPOSITORY_START_LFS_OPERATION,
        |backend, caller, request| async move { lfs::start_operation(&backend, caller.owner_id, request) },
    );
    route(
        router,
        backend,
        channels::REPOSITORY_START_LFS_INITIALIZATION,
        |backend, caller, request| async move { lfs::start_initialization(&backend, caller.owner_id, request) },
    );
    route(
        router,
        backend,
        channels::REPOSITORY_SAVE_LFS_PAYLOAD,
        |backend, caller, request| async move { lfs::save_payload(&backend, caller.owner_id, request).await },
    );
}

#[cfg(test)]
mod tests;
