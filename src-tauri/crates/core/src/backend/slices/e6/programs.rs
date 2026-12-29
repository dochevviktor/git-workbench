//! External tools and custom commands: programs the user configured, started as operations.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::AsyncWriteExt;

use super::{pick_file, Services};
use crate::backend::{Backend, MutationTrust};
use crate::commands::service::{run_custom_command, CustomPreview, CustomPreviewRequest, CustomRun};
use crate::dto::{OperationKind, OperationSource, RepositoryOperation};
use crate::error::{Error, ErrorCode, Result};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::shell::{FileFilter, OpenDialog, SaveDialog};
use crate::stores::custom_commands::{read_command_file, CustomCommand, CustomSelection};
use crate::tools::service::ExternalToolRun;

/// Whether the window was closed since `generation` was read. Restoring its saved tabs also
/// advances the generation, but leaves the window with sessions.
fn window_closed(backend: &Backend, owner_id: OwnerId, generation: Option<u64>) -> bool {
    backend.owner_generation(owner_id) != generation && !backend.has_window(owner_id)
}

/// Asks for one file and answers its path, or null when the dialog was dismissed or its window is
/// gone.
pub(super) async fn pick_program_file(backend: &Backend, owner_id: OwnerId, title: &str) -> Result<Option<String>> {
    let generation = backend.owner_generation(owner_id);
    let dialog = OpenDialog {
        title: Some(title.to_owned()),
        ..OpenDialog::default()
    };
    let chosen = pick_file(backend, owner_id, dialog).await?;
    Ok(chosen
        .filter(|_| !window_closed(backend, owner_id, generation))
        .map(|path| path.to_string_lossy().into_owned()))
}

/// Runs a saved tool on one target.
///
/// A person works in the tool while the application stays usable, so the run is no mutation: it
/// starts beside whatever runs for the repository and nothing waits for it. Like everything that
/// starts a program for a repository it needs the repository to be trusted; what the tool is given
/// is read through the trust gate, one Git command at a time.
pub(super) fn start_tool(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: ExternalToolRun,
) -> Result<RepositoryOperation> {
    let cached = backend.cached_session(owner_id, &request.repository_id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: cached.id().to_owned(),
        kind: OperationKind::ExternalTool,
        source: OperationSource::User,
        title: "External tool".to_owned(),
        command: String::new(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        if handle.is_cancelled() {
            return Ok(OperationOutcome::failed("Cancelled before launch.", ""));
        }
        work.authorized(cached.mutation_key(), || async { Ok(()) }).await?;
        let session = work.session(owner_id, cached.id()).await?;
        let services = work.extension::<Services>();
        services.tools.run(owner_id, &session.summary, &request, &handle).await
    })
}

/// Expands a command for review. The preview is bound to the window as it is now.
pub(super) async fn preview_command(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: CustomPreviewRequest,
) -> Result<CustomPreview> {
    let generation = backend.owner_generation(owner_id).unwrap_or(0);
    let session = backend.session(owner_id, &request.context.repository_id).await?;
    let services = backend.extension::<Services>();
    let preview = services.commands.preview(owner_id, &session.summary, request).await?;
    if backend.owner_generation(owner_id).unwrap_or(0) != generation {
        services.commands.dispose_owner(owner_id);
        return Err(Error::expected(
            ErrorCode::RepositoryNotOpen,
            "The owning window has closed.",
        ));
    }
    Ok(preview)
}

/// Runs a reviewed command. Its token is spent inside the queue, where the repository is compared
/// with what the user reviewed.
pub(super) fn start_command(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: CustomRun,
) -> Result<RepositoryOperation> {
    let token = request.token;
    let id = backend
        .extension::<Services>()
        .commands
        .repository_for(owner_id, &token)?;
    let cached = backend.operation_session(owner_id, &id)?;
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: id.clone(),
        kind: OperationKind::CustomCommand,
        source: OperationSource::User,
        title: "Custom command".to_owned(),
        command: String::new(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            if handle.is_cancelled() {
                return Ok(OperationOutcome::failed("Cancelled before execution.", ""));
            }
            let session = work.session(owner_id, &id).await?;
            let services = work.extension::<Services>();
            let preview = services.commands.consume(owner_id, &token, &session.summary).await?;
            handle.set_command(&preview.name);
            let shell = Arc::clone(work.shell());
            run_custom_command(&preview, &handle, |url| async move { shell.open_external(&url).await }).await
        })
        .await
    })
}

fn definitions_filter() -> Vec<FileFilter> {
    vec![FileFilter::new("Custom command definitions", &["json"])]
}

/// Adds the commands of a file the user selects, disabled. Null when nothing was selected.
pub(super) async fn import_commands(backend: &Arc<Backend>, owner_id: OwnerId) -> Result<Option<Vec<CustomCommand>>> {
    let generation = backend.owner_generation(owner_id);
    let dialog = OpenDialog {
        title: Some("Import custom commands (disabled until enabled)".to_owned()),
        filters: definitions_filter(),
        ..OpenDialog::default()
    };
    let chosen = pick_file(backend, owner_id, dialog).await?;
    let Some(path) = chosen.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(None);
    };
    if window_closed(backend, owner_id, generation) {
        return Ok(None);
    }
    let data = read_command_file(&path).await.map_err(|_| {
        Error::invalid_request("The selected file is not a readable custom commands JSON file (maximum 2 MiB).")
    })?;
    if window_closed(backend, owner_id, generation) {
        return Ok(None);
    }
    let services = backend.extension::<Services>();
    let commands = services.commands.store().import(&data).await?;
    backend.settings_changed();
    Ok(Some(commands))
}

/// Writes one command where the user chooses. Only the user may read a file this creates.
pub(super) async fn export_command(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    selection: &CustomSelection,
) -> Result<()> {
    let generation = backend.owner_generation(owner_id);
    let services = backend.extension::<Services>();
    let content = services.commands.store().export(selection).await?;
    let dialog = SaveDialog {
        title: Some("Export custom command".to_owned()),
        default_path: Some(PathBuf::from("custom-command.json")),
        filters: definitions_filter(),
    };
    let chosen = backend.shell().pick_save_path(owner_id, dialog).await?;
    let Some(path) = chosen.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(());
    };
    if window_closed(backend, owner_id, generation) {
        return Ok(());
    }
    write_private(&path, content.as_bytes())
        .await
        .map_err(|_| Error::unavailable("The custom command could not be exported."))
}

/// Replaces the content of `path`; a file that does not exist is created for the user alone.
async fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(content).await?;
    file.flush().await
}
