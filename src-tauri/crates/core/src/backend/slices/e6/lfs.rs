//! Git LFS: what a file and a repository hold, and the operations on them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;

use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::dto::{
    FailureReason, OperationKind, OperationProgress, OperationResult, OperationSource, RepositoryOperation,
};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome};
use crate::repositories::lfs::{
    check_lfs_save, read_lfs_file, save_lfs_payload, LfsPathError, LfsPayloadError, LfsRevisionNotFoundError,
    LfsSaveInput, ReadLfsFileInput, RepositoryLfsFile, RepositoryLfsFileRequest, RepositoryLfsInitializationRequest,
    RepositoryLfsSaveRequest,
};
use crate::repositories::lfs_management::{
    apply_lfs_operation, lfs_failure, read_lfs_context, LfsContext, LfsOperationRequest,
};
use crate::repositories::network::display_output;
use crate::shell::{FileFilter, SaveDialog};
use crate::stores::support::basename;
use crate::text::truncate_utf16;

const INITIALIZE_COMMAND: &str = "git lfs install --local";
const INITIALIZE_FAILED: &str = "Git LFS could not be initialized.";
const SAVE_FAILED: &str = "The historical LFS payload could not be saved.";
const INITIALIZE_TIMEOUT_MS: u64 = 120_000;
const INITIALIZE_OUTPUT_LIMIT: usize = 64 * 1024;

/// The failure of a read. What the LFS services say themselves is shown as they say it.
fn lfs_read_failure(error: Error, fallback: &str) -> Error {
    if error.downcast_ref::<LfsRevisionNotFoundError>().is_some() {
        return Error::operation_failed("That commit is no longer available in this repository.");
    }
    if let Some(LfsPathError(message)) = error.downcast_ref::<LfsPathError>() {
        return Error::operation_failed(message.clone());
    }
    if let Some(LfsPayloadError(message)) = error.downcast_ref::<LfsPayloadError>() {
        return Error::operation_failed(message.clone());
    }
    map_git_failure(error, fallback)
}

fn selection(session: &Session, commit_id: String, path: String) -> ReadLfsFileInput {
    ReadLfsFileInput {
        repository_id: session.id().to_owned(),
        cwd: session.cwd().to_path_buf(),
        worktree_path: session.worktree_path().map(Path::to_path_buf),
        commit_id,
        path,
    }
}

fn descriptor(owner_id: OwnerId, repository_id: &str, title: String, command: String) -> OperationDescriptor {
    OperationDescriptor {
        owner_id,
        repository_id: repository_id.to_owned(),
        kind: OperationKind::Lfs,
        source: OperationSource::User,
        title,
        command,
    }
}

pub(super) async fn file(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryLfsFileRequest,
) -> Result<RepositoryLfsFile> {
    let session = backend.session_without_head(owner_id, &request.id).await?;
    let input = selection(&session, request.commit_id, request.path);
    read_lfs_file(backend.runner().as_ref(), &input)
        .await
        .map_err(|error| lfs_read_failure(error, "Git could not inspect the selected LFS file."))
}

pub(super) async fn context(backend: &Backend, owner_id: OwnerId, repository_id: &str) -> Result<LfsContext> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    read_lfs_context(backend.runner().as_ref(), session.require_worktree()?, repository_id)
        .await
        .map_err(|error| {
            // The tracking rules are read with `git lfs track --json`, which came with Git LFS 3.2.
            lfs_read_failure(
                error,
                "Git LFS settings could not be read. Check the repository configuration and installed Git LFS version (3.2 or newer).",
            )
        })
}

pub(super) fn start_operation(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: LfsOperationRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    let command = format!("git lfs {}", request.action.kind());
    let title = format!("Git LFS {}", request.action.kind());
    let work = Arc::clone(backend);
    backend.start_operation(
        descriptor(owner_id, &request.id, title, command),
        move |handle| async move {
            work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
                let session = work.worktree_session(owner_id, &request.id).await?;
                apply_lfs_operation(work.runner().as_ref(), session.require_worktree()?, &request, &handle).await
            })
            .await
        },
    )
}

pub(super) fn start_initialization(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryLfsInitializationRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(owner_id, &request.id)?;
    if cached.worktree_path().is_none() {
        return Err(Error::unavailable("A bare repository has no Git LFS working tree."));
    }
    let work = Arc::clone(backend);
    let title = "Initialize Git LFS".to_owned();
    backend.start_operation(
        descriptor(owner_id, &request.id, title, INITIALIZE_COMMAND.to_owned()),
        move |handle| async move {
            work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
                let session = work.worktree_session(owner_id, &request.id).await?;
                handle.set_command(INITIALIZE_COMMAND);
                handle.set_progress(Some(OperationProgress {
                    phase: "Installing Git LFS hooks".to_owned(),
                    percent: None,
                }));
                initialize(work.runner().as_ref(), session.require_worktree()?, &handle).await
            })
            .await
        },
    )
}

async fn initialize(runner: &dyn GitRun, worktree: &Path, handle: &OperationHandle) -> Result<OperationOutcome> {
    // What Git says when there is no `git-lfs`. Everything else comes from Git LFS itself, or from what
    // it runs, and would be hidden behind the advice to install what is there.
    static NOT_INSTALLED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("(?m)^git: 'lfs' is not a git command").expect("a valid pattern"));
    let options = RunOptions::new(worktree)
        .cancel(Some(handle.cancel.clone()))
        .timeout_ms(INITIALIZE_TIMEOUT_MS)
        .max_output_bytes(INITIALIZE_OUTPUT_LIMIT);
    let error = match runner.run(&git_args!["lfs", "install", "--local"], options).await {
        Ok(result) => {
            return Ok(OperationOutcome::succeeded(
                "Initialized Git LFS for this repository.",
                display_output(&result.stdout, &result.stderr),
            ))
        }
        Err(error) => error,
    };
    let Some(failure) = error.git_command() else {
        return Err(map_git_failure(error, INITIALIZE_FAILED));
    };
    let shown = display_output(&failure.stdout, &failure.stderr);
    let output = truncate_utf16(&shown, 65_536);
    let message = if NOT_INSTALLED.is_match(output) {
        "Git LFS is not installed. Install git-lfs and retry.".to_owned()
    } else if output.is_empty() {
        INITIALIZE_FAILED.to_owned()
    } else {
        format!("{INITIALIZE_FAILED} {}", truncate_utf16(output, 400))
    };
    Ok(OperationOutcome::failed(message, output).reason(FailureReason::Other))
}

fn save_input(session: &Session, request: &RepositoryLfsSaveRequest) -> LfsSaveInput {
    LfsSaveInput {
        file: selection(session, request.commit_id.clone(), request.path.clone()),
        remote: request.remote.clone().filter(|remote| !remote.is_empty()),
    }
}

/// Asks where to save the content of a historical LFS file, then saves it as an operation. Null
/// when the user dismissed the dialog. What can be known to fail is refused before the user is asked.
pub(super) async fn save_payload(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryLfsSaveRequest,
) -> Result<Option<RepositoryOperation>> {
    let session = backend.session_without_head(owner_id, &request.id).await?;
    let input = save_input(&session, &request);
    backend
        .authorized(session.mutation_key(), || async {
            check_lfs_save(backend.runner().as_ref(), &input).await
        })
        .await
        .map_err(|error| lfs_read_failure(error, SAVE_FAILED))?;
    let dialog = SaveDialog {
        title: Some("Save LFS Payload".to_owned()),
        default_path: Some(PathBuf::from(basename(&request.path))),
        filters: vec![FileFilter::new("All files", &["*"])],
    };
    let chosen = backend.shell().pick_save_path(owner_id, dialog).await?;
    match chosen.filter(|path| !path.as_os_str().is_empty()) {
        Some(destination) => start_payload_save(backend, owner_id, request, destination).map(Some),
        None => Ok(None),
    }
}

/// Downloads the content when it is missing and writes it to the destination.
///
/// This can take as long as the network does, and what it leaves in the repository is one object in
/// the cache of Git LFS. So it is no mutation: other operations run beside it.
fn start_payload_save(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryLfsSaveRequest,
    destination: PathBuf,
) -> Result<RepositoryOperation> {
    let cached = backend.cached_session(owner_id, &request.id)?;
    let work = Arc::clone(backend);
    let title = "Save historical LFS payload".to_owned();
    backend.start_operation_beside(
        descriptor(owner_id, &request.id, title, "Git LFS Save As".to_owned()),
        move |handle| async move {
            work.authorized(cached.mutation_key(), || async {
                let session = work.session_without_head(owner_id, &request.id).await?;
                let input = save_input(&session, &request);
                let error = match save_lfs_payload(work.runner().as_ref(), &input, &destination, &handle).await {
                    Ok(saved) => {
                        let message = format!("Saved {} bytes of LFS content.", grouped(saved.byte_length));
                        return Ok(
                            OperationOutcome::succeeded(message, format!("SHA-256 {}", saved.sha256))
                                .result(OperationResult::new("lfs", &saved)?),
                        );
                    }
                    Err(error) => error,
                };
                if let Some(LfsPayloadError(message)) = error.downcast_ref::<LfsPayloadError>() {
                    return Ok(OperationOutcome::failed(message.clone(), "").reason(FailureReason::Other));
                }
                if let Some(failure) = error.git_command().map(lfs_failure) {
                    return Ok(OperationOutcome::failed(failure.message, "").reason(failure.reason));
                }
                Err(map_git_failure(error, SAVE_FAILED))
            })
            .await
        },
    )
}

/// A number with a comma between its groups of three digits.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}
