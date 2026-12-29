//! Saving a file of a commit where the user chose.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::file_history_failure;
use crate::backend::{Backend, Session};
use crate::chosen_file::write_chosen_file;
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::process::canonicalize_blocking;
use crate::repositories::file_history::{read_historical_file, ReadFileHistoryInput, RepositoryHistoricalFileRequest};
use crate::repositories::patch::{PatchExportStatus, RepositoryPatchExportResult};
use crate::shell::SaveDialog;
use crate::stores::support::path_key;

/// The file name the dialog suggests: the last part of the path in the commit, never a path.
fn suggested_name(path: &str) -> &str {
    let separator = |character| character == '/' || (cfg!(windows) && character == '\\');
    path.rsplit(separator)
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("historical-file")
}

fn is_inside(directory: &Path, target: &Path) -> bool {
    let (directory, target) = (directory.to_string_lossy(), target.to_string_lossy());
    Path::new(path_key(&target).as_ref()).starts_with(path_key(&directory).as_ref())
}

/// Resolves where the file is written. Choosing a destination is the authority to export there,
/// never to replace the checkout or Git's own files, however the path leads to them.
fn resolved_target(destination: &Path, protected: &[PathBuf]) -> Result<PathBuf> {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err(Error::invalid_request(
            "Choose a regular destination file without links.",
        ));
    };
    let target = canonicalize_blocking(parent)?.join(name);
    if protected.iter().any(|directory| is_inside(directory, &target)) {
        return Err(Error::invalid_request(
            "Save the historical file outside this repository.",
        ));
    }
    Ok(target)
}

fn protected_directories(session: &Session) -> Vec<PathBuf> {
    session
        .worktree_path()
        .into_iter()
        .chain([session.git_dir(), session.common_dir()])
        .map(Path::to_path_buf)
        .collect()
}

/// Asks where to save the file and writes its exact committed bytes there.
pub(super) async fn save_revision_file(
    backend: Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryHistoricalFileRequest,
) -> Result<RepositoryPatchExportResult> {
    let dialog = SaveDialog {
        title: Some("Save Historical File".to_owned()),
        default_path: Some(PathBuf::from(suggested_name(&request.path))),
        filters: Vec::new(),
    };
    let chosen = backend.shell().pick_save_path(owner_id, dialog).await?;
    let Some(destination) = chosen.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(RepositoryPatchExportResult {
            status: PatchExportStatus::Cancelled,
            path: None,
            byte_length: 0,
            message: "Save cancelled.".to_owned(),
        });
    };
    if !destination.is_absolute() || destination.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::invalid_request("Choose an absolute destination."));
    }

    let session = backend.session_without_head(owner_id, &request.id).await?;
    let input = ReadFileHistoryInput {
        repository_id: request.id.clone(),
        cwd: session.cwd().to_path_buf(),
        commit_id: request.commit_id,
        path: request.path,
        scope: None,
    };
    let bytes = read_historical_file(backend.runner().as_ref(), input)
        .await
        .map_err(|error| {
            let fallback = "Git could not read that version of the file. It may not be in the selected commit.";
            file_history_failure(error, fallback)
        })?;
    let protected = protected_directories(&session);
    let target = tokio::task::spawn_blocking(move || resolved_target(&destination, &protected))
        .await
        .map_err(|_| Error::internal("The historical file could not be written."))??;
    // The tab may have been closed, or an operation started, while the file was read.
    backend.operation_session(owner_id, &request.id)?;
    let byte_length =
        u32::try_from(bytes.len()).map_err(|_| Error::internal("The historical file is too large to report."))?;
    let path = target.to_string_lossy().into_owned();
    write_chosen_file(target, bytes).await?;
    Ok(RepositoryPatchExportResult {
        status: PatchExportStatus::Saved,
        path: Some(path),
        byte_length,
        message: "Historical file saved.".to_owned(),
    })
}
