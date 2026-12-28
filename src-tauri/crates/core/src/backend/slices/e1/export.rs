//! Saving a file of a commit where the user chose.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backend::{Backend, Session};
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
fn checked_target(destination: &Path, protected: &[PathBuf]) -> Result<PathBuf> {
    let refused = || Error::invalid_request("Choose a regular destination file without links.");
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err(refused());
    };
    let target = canonicalize_blocking(parent)?.join(name);
    if protected.iter().any(|directory| is_inside(directory, &target)) {
        return Err(Error::invalid_request(
            "Save the historical file outside this repository.",
        ));
    }
    match std::fs::symlink_metadata(&target) {
        Ok(details) if !details.is_file() || link_count(&target, &details)? > 1 => Err(refused()),
        Ok(_) => Ok(target),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(target),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn link_count(_path: &Path, details: &std::fs::Metadata) -> std::io::Result<u64> {
    Ok(std::os::unix::fs::MetadataExt::nlink(details))
}

#[cfg(windows)]
fn link_count(path: &Path, _details: &std::fs::Metadata) -> std::io::Result<u64> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    Ok(winapi_util::file::information(&handle)?.number_of_links())
}

#[cfg(not(any(unix, windows)))]
fn link_count(_path: &Path, _details: &std::fs::Metadata) -> std::io::Result<u64> {
    Ok(1)
}

/// Writes `bytes` beside `target` and moves the finished file over it. Whatever fails, `target`
/// is what it was and the unfinished file is removed.
fn write_export(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = target.with_file_name(format!(".git-workbench-export-{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    let written = file.write_all(bytes);
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&temporary, target));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal("The historical file could not be written."))?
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
    let bytes = read_historical_file(backend.runner().as_ref(), input).await?;
    let protected = protected_directories(&session);
    let target = blocking(move || checked_target(&destination, &protected)).await?;
    // The tab may have been closed, or an operation started, while the file was read.
    backend.operation_session(owner_id, &request.id)?;
    let byte_length =
        u32::try_from(bytes.len()).map_err(|_| Error::internal("The historical file is too large to report."))?;
    let path = target.to_string_lossy().into_owned();
    // Not dropped halfway: once started, the write completes or cleans up after itself.
    blocking(move || Ok(write_export(&target, &bytes)?)).await?;
    Ok(RepositoryPatchExportResult {
        status: PatchExportStatus::Saved,
        path: Some(path),
        byte_length,
        message: "Historical file saved.".to_owned(),
    })
}
