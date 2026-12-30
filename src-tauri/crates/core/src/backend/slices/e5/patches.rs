//! The patch channels: a patch of a commit, a stash or the working changes on the clipboard or in
//! a file, and a patch from the clipboard or a file that is reviewed and then applied.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::operations::local_changes;
use super::{closed_meanwhile, patches, recovery_context};
use crate::backend::{map_git_failure, Backend, MutationTrust, Session};
use crate::chosen_file::write_chosen_file;
use crate::dto::{FailureReason, OperationKind, OperationSource, RepositoryOperation};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::{Caller, OwnerId};
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::process::canonicalize_blocking;
use crate::repositories::interactive_rebase::has_conflicts;
use crate::repositories::patch::{
    checked_patch, read_patch_file, validate_patch, PatchExportStatus, PatchSource, RepositoryPatchApplyRequest,
    RepositoryPatchExportRequest, RepositoryPatchExportResult, RepositoryPatchImportRequest, RepositoryPatchPreview,
    RepositoryPatchTarget,
};
use crate::repositories::recovery::{preview_local_changes, RecoveryContext};
use crate::repositories::stash::{read_patch, PatchCommitNotFoundError, ReadPatchInput, StashNotFoundError};
use crate::shell::{FileFilter, OpenDialog, SaveDialog};
use crate::stores::support::path_key;
use crate::text::utf16_len;

/// The longest destination a patch is saved to, in UTF-16 units.
const DESTINATION_LIMIT: usize = 32_768;
const APPLY_TIMEOUT_MS: u64 = 120_000;
const TRACKED_TIMEOUT_MS: u64 = 15_000;
/// Git prints a line for every file it merged. It must not be stopped for that.
const APPLY_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// The failure of a patch that was not created. The service names what is wrong with the selection:
/// a commit or a stash that is gone, a merge without a parent, a patch that is too large.
fn creation_failure(error: Error) -> Error {
    let is_worded = matches!(error, Error::Internal(_))
        || error.downcast_ref::<PatchCommitNotFoundError>().is_some()
        || error.downcast_ref::<StashNotFoundError>().is_some();
    if is_worded {
        return Error::operation_failed(error.to_string());
    }
    map_git_failure(error, "Git could not create the selected patch.")
}

/// The patch of the request as text.
async fn patch_export_content(
    backend: &Backend,
    owner_id: OwnerId,
    request: RepositoryPatchExportRequest,
) -> Result<String> {
    let session = backend.session_without_head(owner_id, &request.id).await?;
    if let RepositoryPatchTarget::Working {
        changes_snapshot: Some(reviewed),
        ..
    } = &request.target
    {
        if local_changes(backend, owner_id, &request.id).await?.snapshot != *reviewed {
            return Err(Error::stale_snapshot(
                "Working changes changed before export. Review them again.",
            ));
        }
    }
    let input = ReadPatchInput {
        cwd: session.cwd().to_path_buf(),
        repository_id: request.id,
        target: request.target,
    };
    let bytes = read_patch(backend.runner().as_ref(), input)
        .await
        .map_err(creation_failure)?;
    String::from_utf8(bytes)
        .map_err(|_| Error::unavailable("This patch is not UTF-8 text. Save it to a file to preserve its bytes."))
}

/// Puts the patch on the clipboard.
pub(super) async fn copy_patch(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryPatchExportRequest,
) -> Result<()> {
    let content = patch_export_content(backend, owner_id, request).await?;
    backend.shell().write_clipboard_text(&content).await
}

/// Reads a patch from the clipboard or from a file the user chooses, and checks it against the
/// repository. `None` when the user chose no file.
pub(super) async fn preview_patch(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryPatchImportRequest,
) -> Result<Option<RepositoryPatchPreview>> {
    let generation = backend.session_generation(owner_id, &request.id);
    // The repository is authorized before a picker opens or the clipboard is read.
    let mut session = backend.worktree_session(owner_id, &request.id).await?;
    let (bytes, location) = match request.source {
        PatchSource::Clipboard => {
            let text = backend.shell().read_clipboard_text().await?;
            (checked_patch(text.into_bytes())?, "Clipboard".to_owned())
        }
        PatchSource::File => {
            let dialog = OpenDialog {
                title: Some("Apply Patch".to_owned()),
                filters: vec![
                    FileFilter::new("Git patches", &["patch", "diff"]),
                    FileFilter::new("All files", &["*"]),
                ],
                ..OpenDialog::default()
            };
            let chosen = backend.shell().pick_paths(owner_id, dialog).await?;
            let Some(path) = chosen.into_iter().next().filter(|path| !path.as_os_str().is_empty()) else {
                return Ok(None);
            };
            // The dialog may have been open for a long time.
            session = backend.worktree_session(owner_id, &request.id).await?;
            (read_patch_file(&path).await?, path.to_string_lossy().into_owned())
        }
    };

    let cwd = session.require_worktree()?;
    let runner = backend.runner();
    let changes = preview_local_changes(runner.as_ref(), recovery_context(&session, &request.id)?).await?;
    if changes.pending_operation.is_some() || has_conflicts(runner.as_ref(), cwd).await? {
        return Err(Error::unavailable(
            "Resolve the current conflicts or finish the pending operation before applying a patch.",
        ));
    }
    let previews = patches(backend);
    let preview = previews
        .previews
        .prepare(
            runner.as_ref(),
            owner_id,
            &request.id,
            cwd,
            bytes,
            &location,
            &changes.snapshot,
        )
        .await?;
    // A tab that was closed meanwhile has no use for the preview, also when it is open again.
    if backend.session_generation(owner_id, &request.id) != generation {
        previews
            .previews
            .release(owner_id, Some(&request.id), Some(&preview.token));
        return Err(closed_meanwhile());
    }
    Ok(Some(preview))
}

/// Forgets a preview the window no longer wants.
pub(super) fn release_patch(backend: &Arc<Backend>, owner_id: OwnerId, request: &RepositoryPatchApplyRequest) {
    patches(backend)
        .previews
        .release(owner_id, Some(&request.id), Some(&request.token));
}

/// Applies a reviewed patch to the index and the working tree. The preview is used up whether or
/// not the patch is applied.
pub(super) fn start_apply_patch(
    backend: &Arc<Backend>,
    caller: Caller,
    request: RepositoryPatchApplyRequest,
) -> Result<RepositoryOperation> {
    let cached = backend.operation_session(caller, &request.id)?;
    let descriptor = OperationDescriptor {
        owner_id: caller.owner_id,
        repository_id: request.id.clone(),
        kind: OperationKind::Patch,
        source: OperationSource::User,
        title: "Apply Patch".to_owned(),
        command: "git apply --3way --whitespace=nowarn".to_owned(),
    };
    let work = Arc::clone(backend);
    backend.start_operation(descriptor, move |handle| async move {
        work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let entry = patches(&work)
                .previews
                .take(caller.owner_id, &request.id, &request.token)?;
            let session = work.worktree_session(caller.owner_id, &request.id).await?;
            let current = local_changes(&work, caller.owner_id, &request.id).await?;
            if current.snapshot != entry.snapshot {
                return Err(Error::stale_snapshot(
                    "The repository changed after patch preflight. Select the patch again.",
                ));
            }
            let cwd = session.require_worktree()?;
            let runner = work.runner();
            validate_patch(runner.as_ref(), cwd, &entry.bytes).await?;
            let options = RunOptions::new(cwd)
                .stdin(entry.bytes)
                .cancel(Some(handle.cancel.clone()))
                .timeout_ms(APPLY_TIMEOUT_MS)
                .max_output_bytes(APPLY_OUTPUT_LIMIT);
            let applied = runner
                .run(&git_args!["apply", "--3way", "--whitespace=nowarn", "-"], options)
                .await;
            match applied {
                Ok(applied) => Ok(OperationOutcome::succeeded(
                    "Patch applied and staged. No commit was created.",
                    applied.stderr,
                )),
                Err(error) => {
                    let context = recovery_context(&session, &request.id)?;
                    apply_failure(runner.as_ref(), context, &current.snapshot, error).await
                }
            }
        })
        .await
    })
}

/// What a patch that Git did not apply completely has left. Git checks all of it before it writes
/// the first file, so mostly that is nothing; `before` is the snapshot of the local changes then.
async fn apply_failure(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    before: &str,
    error: Error,
) -> Result<OperationOutcome> {
    let (what, reason) = if error.is_cancelled() {
        ("Applying the patch was cancelled.", FailureReason::Cancelled)
    } else if error.is_timeout() {
        ("Git took too long to apply the patch.", FailureReason::Timeout)
    } else if error.is_git_command() || error.is_output_limit() {
        ("Git could not apply the patch.", FailureReason::Other)
    } else {
        return Err(error);
    };
    let output = error.git_command().map_or("", |command| command.stderr.as_str());
    let conflicted = has_conflicts(runner, context.cwd).await.unwrap_or(false);
    let unchanged = preview_local_changes(runner, context)
        .await
        .is_ok_and(|now| now.snapshot == before);
    let (left, reason) = match reason {
        _ if unchanged => ("No file was changed.", reason),
        FailureReason::Other if conflicted => {
            let message = "The patch was applied with conflicts. Resolve and stage the files in Local Changes, then \
                           commit.";
            return Ok(OperationOutcome::failed(message, output).reason(FailureReason::Conflict));
        }
        _ if conflicted => (
            "It is applied with conflicts. Resolve and stage the files in Local Changes, or discard them there.",
            reason,
        ),
        _ => (
            "Some of its files may be changed already. Review Local Changes before you apply it again.",
            reason,
        ),
    };
    Ok(OperationOutcome::failed(format!("{what} {left}"), output).reason(reason))
}

/// A count with thousands separators.
fn grouped(value: usize) -> String {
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

/// The file name the save dialog suggests.
fn suggested_name(target: &RepositoryPatchTarget) -> String {
    let abbreviated = |id: &str| id.get(..12).unwrap_or(id).to_owned();
    match target {
        RepositoryPatchTarget::Commit { commit_id, .. } => format!("{}.patch", abbreviated(commit_id)),
        RepositoryPatchTarget::Stash { stash_id } => format!("{}-stash.patch", abbreviated(stash_id)),
        RepositoryPatchTarget::Working { .. } => "working-changes.patch".to_owned(),
    }
}

async fn is_directory(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|details| details.is_dir())
}

/// The failure of a patch that was not saved. Never the system's own words, which hold the path.
fn save_failure(error: Error) -> Error {
    map_git_failure(error, "The patch could not be saved there.")
}

/// Where the patch is written. The dialog asks before it replaces a file, but not whether that is one
/// of Git's own or one that Git tracks: the patch would be a change of it.
async fn checked_destination(runner: &dyn GitRun, session: &Session, destination: PathBuf) -> Result<PathBuf> {
    let target = tokio::task::spawn_blocking(move || match (destination.parent(), destination.file_name()) {
        (Some(folder), Some(name)) => Ok(canonicalize_blocking(folder)?.join(name)),
        _ => Err(Error::invalid_request("Choose a valid absolute patch destination.")),
    })
    .await
    .map_err(|_| Error::internal("The patch could not be saved."))??;
    let text = target.to_string_lossy().into_owned();
    let key = path_key(&text).into_owned();
    let is_inside = |directory: &Path| Path::new(&key).starts_with(path_key(&directory.to_string_lossy()).as_ref());
    let is_git = |part: &std::ffi::OsStr| part.eq_ignore_ascii_case(".git");
    if is_inside(session.git_dir()) || is_inside(session.common_dir()) || target.iter().any(is_git) {
        return Err(Error::invalid_request(
            "Save the patch outside the .git folder of the repository.",
        ));
    }
    let tracked = match session.worktree_path().filter(|worktree| is_inside(worktree)) {
        Some(worktree) if tokio::fs::symlink_metadata(&target).await.is_ok() => {
            let options = RunOptions::new(worktree)
                .timeout_ms(TRACKED_TIMEOUT_MS)
                .max_output_bytes(APPLY_OUTPUT_LIMIT);
            let arguments = git_args!["--literal-pathspecs", "ls-files", "-z", "--", text];
            !runner.run(&arguments, options).await?.stdout.is_empty()
        }
        _ => false,
    };
    if tracked {
        return Err(Error::invalid_request(
            "Git tracks the selected file, and the patch would replace it. Choose another name.",
        ));
    }
    Ok(target)
}

/// Asks where to save the patch and writes its exact bytes there.
pub(super) async fn save_patch(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryPatchExportRequest,
) -> Result<RepositoryPatchExportResult> {
    let working = matches!(request.target, RepositoryPatchTarget::Working { .. });
    let open_session = || async {
        let session = backend.session_without_head(owner_id, &request.id).await?;
        if working && session.worktree_path().is_none() {
            return Err(Error::unavailable("This repository has no working tree to export."));
        }
        Ok(session)
    };
    open_session().await?;
    let dialog = SaveDialog {
        title: Some("Save Patch".to_owned()),
        default_path: Some(PathBuf::from(suggested_name(&request.target))),
        filters: vec![FileFilter::new("Git patches", &["patch", "diff"])],
    };
    let chosen = backend.shell().pick_save_path(owner_id, dialog).await?;
    let Some(destination) = chosen.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(RepositoryPatchExportResult {
            status: PatchExportStatus::Cancelled,
            path: None,
            byte_length: 0,
            message: "Patch export cancelled.".to_owned(),
        });
    };

    // The dialog may have been open for a long time.
    let session = open_session().await?;
    let cwd = session.cwd().to_path_buf();
    let path = destination.to_string_lossy().into_owned();
    if !destination.is_absolute() || path.contains('\0') || utf16_len(&path) > DESTINATION_LIMIT {
        return Err(Error::invalid_request("Choose a valid absolute patch destination."));
    }
    if is_directory(&destination).await {
        return Err(Error::operation_failed(
            "The selected patch destination is a directory.",
        ));
    }
    let runner = backend.runner();
    let target = checked_destination(runner.as_ref(), &session, destination)
        .await
        .map_err(save_failure)?;

    if let RepositoryPatchTarget::Working {
        changes_snapshot: Some(reviewed),
        ..
    } = &request.target
    {
        let context = RecoveryContext {
            id: &request.id,
            cwd: &cwd,
            git_dir: session.git_dir(),
            head: &session.summary.head,
        };
        let current = preview_local_changes(runner.as_ref(), context).await;
        if current.map_err(creation_failure)?.snapshot != *reviewed {
            return Err(Error::stale_snapshot(
                "Working-tree changes changed before the patch could be saved. Review them again.",
            ));
        }
    }
    let input = ReadPatchInput {
        repository_id: request.id.clone(),
        cwd,
        target: request.target.clone(),
    };
    let content = read_patch(runner.as_ref(), input).await.map_err(creation_failure)?;
    let byte_length = content.len();
    write_chosen_file(target, content).await.map_err(save_failure)?;
    Ok(RepositoryPatchExportResult {
        status: PatchExportStatus::Saved,
        path: Some(path),
        byte_length: u32::try_from(byte_length).unwrap_or(u32::MAX),
        message: format!("Saved {} bytes as a patch.", grouped(byte_length)),
    })
}
