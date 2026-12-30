//! What `repository:start-stash-operation` does once its turn in the mutation queue has come:
//! `runStashAction` and `stashCommandFailure` of the old `RepositoryService`.
//!
//! Saving, applying, popping, deleting and renaming a stash each end in an outcome for the
//! operation. An error is returned only where the original threw one: the caller turns it into the
//! failure the operation ends with.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::dto::FailureReason;
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_ecmascript_whitespace;
use crate::operations::{OperationHandle, OperationOutcome};
use crate::repositories::complete_stash::{save_complete_stash, CompleteStashInput, NewFiles};
use crate::repositories::network::display_output;
use crate::repositories::partial_stash::{
    save_partial_stash, save_selected_file_stash, PartialStashInput, RepositoryStashAction, SelectedFileStashInput,
};
use crate::repositories::recovery::{preview_local_changes, read_recovery, RecoveryContext};
use crate::repositories::revision::RevisionPathError;
use crate::repositories::staging::{shown_paths, StaleWorkingSnapshotError, WorkingChangeActionError};
use crate::repositories::stash::{drop_stash, read_stash, rename_stash, RepositoryStashEntry, StashDrop, StashRename};
use crate::repositories::stash_application::{
    begin_stash_application, finish_stash_application, forget_refused_stash_application, read_stash_application,
};
use crate::repositories::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeStatus, RepositoryWorkingChanges,
};
use crate::text::truncate_utf16;

const STASH_TIMEOUT_MS: u64 = 120_000;
/// The output limit of `stash apply`.
const LONG_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
/// How much of Git's output a failed outcome carries, in UTF-16 code units.
const FAILURE_OUTPUT_LENGTH: usize = 65_536;
/// How much of that output the message repeats.
const FAILURE_MESSAGE_LENGTH: usize = 400;

/// How much of a stash's name a message repeats, in UTF-16 code units.
const SHOWN_NAME_LENGTH: usize = 120;

const GONE: &str = "That stash no longer exists. Refresh the stash list.";

/// A value as the displayed command shows it: a JSON string, as `JSON.stringify` wrote it.
pub(super) fn quoted(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

fn failed(reason: FailureReason, message: impl Into<String>) -> OperationOutcome {
    OperationOutcome::failed(message, "").reason(reason)
}

fn succeeded(message: impl Into<String>) -> OperationOutcome {
    OperationOutcome::succeeded(message, "")
}

/// The outcome of a stash command that failed: Git's own words when it has any. It is not a
/// conflict, whatever words are in them; see [`in_conflict`].
fn stash_command_failure(error: &Error, fallback: &str) -> OperationOutcome {
    if let Some(command) = error.git_command() {
        let shown = display_output(&command.stdout, &command.stderr);
        let output = truncate_utf16(&shown, FAILURE_OUTPUT_LENGTH);
        let message = if output.is_empty() {
            fallback.to_owned()
        } else {
            format!("{fallback} {}", truncate_utf16(output, FAILURE_MESSAGE_LENGTH))
        };
        return OperationOutcome::failed(message, output).reason(FailureReason::Other);
    }
    if error.is_cancelled() {
        return failed(
            FailureReason::Cancelled,
            "The stash operation was cancelled before anything was changed.",
        );
    }
    if error.is_timeout() {
        return failed(FailureReason::Timeout, "Git took too long to update the stash.");
    }
    failed(FailureReason::Other, fallback)
}

/// Makes a conflict of a failed command's outcome when the index has unmerged entries. Git's output
/// does not tell: it names files, and a file can be called anything.
fn in_conflict(outcome: OperationOutcome, changes: &RepositoryWorkingChanges) -> OperationOutcome {
    if changes.counts.conflicted > 0 && outcome.failure_reason == Some(FailureReason::Other) {
        outcome.reason(FailureReason::Conflict)
    } else {
        outcome
    }
}

/// The outcome of a save that made no stash. What the stash services say themselves is shown as they
/// say it; everything else is a failure of the command.
fn save_failure(error: &Error) -> OperationOutcome {
    if error.is_cancelled() {
        return failed(
            FailureReason::Cancelled,
            "Saving was cancelled before a stash was made. The local changes are as they were.",
        );
    }
    if error.is_timeout() {
        return failed(
            FailureReason::Timeout,
            "Git took too long, so no stash was made. The local changes are as they were.",
        );
    }
    if let Some(WorkingChangeActionError(message)) = error.downcast_ref::<WorkingChangeActionError>() {
        return failed(FailureReason::Other, message.clone());
    }
    if error.downcast_ref::<StaleWorkingSnapshotError>().is_some() {
        return failed(FailureReason::Other, error.to_string());
    }
    if let Some(RevisionPathError(message)) = error.downcast_ref::<RevisionPathError>() {
        return failed(FailureReason::Other, message.clone());
    }
    stash_command_failure(error, "Git could not save those changes as a stash.")
}

/// Each value once, in the order of its first appearance.
fn unique<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    values.into_iter().filter(|value| seen.insert(*value)).collect()
}

/// A snapshot the request carries and the current one does not match.
fn is_stale(expected: Option<&String>, current: &str) -> bool {
    expected.is_some_and(|expected| !expected.is_empty() && expected != current)
}

/// Runs one stash action in the worktree of `context`. Expects to run inside the repository's
/// mutation queue.
///
/// Fails with `STALE_SNAPSHOT` when the reviewed changes or the selected paths are no longer the
/// current ones, with `INVALID_REQUEST` when an untracked path is selected without the option that
/// saves it, with `OPERATION_FAILED` when the stash belongs to an unfinished application, and with
/// the error of a read or of a partial stash that failed. Everything else is an outcome.
pub(super) async fn run_stash_action(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    action: &RepositoryStashAction,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let saving = matches!(
        action,
        RepositoryStashAction::Save { .. } | RepositoryStashAction::SaveSelection { .. }
    );
    if saving && context.head.commit.is_none() {
        return Ok(failed(
            FailureReason::Other,
            "Create the first commit before saving a stash.",
        ));
    }
    match action {
        RepositoryStashAction::SaveSelection {
            message,
            target,
            selection,
            snapshot,
        } => {
            let input = PartialStashInput {
                repository_id: context.id,
                cwd: context.cwd,
                git_dir: context.git_dir,
                target,
                selection,
                snapshot,
                message,
                cancel: &handle.cancel,
            };
            match save_partial_stash(runner, input).await {
                Ok(_) => Ok(succeeded("Saved the selected changes as a stash.")),
                Err(error) if error.is_cancelled() || error.is_timeout() => Ok(save_failure(&error)),
                Err(error) => Err(error),
            }
        }
        RepositoryStashAction::Save {
            message,
            include_untracked,
            stage_new_files,
            paths,
            changes_snapshot,
        } => {
            let save = Save {
                message,
                include_untracked: *include_untracked,
                stage_new_files: stage_new_files.unwrap_or(false),
                paths,
                changes_snapshot: changes_snapshot.as_ref(),
            };
            save_changes(runner, context, save, handle).await
        }
        RepositoryStashAction::Apply {
            stash_id,
            changes_snapshot,
        } => {
            let existing = Existing::Apply {
                pop: false,
                changes_snapshot: changes_snapshot.as_ref(),
            };
            act_on_stash(runner, context, stash_id, existing, handle).await
        }
        RepositoryStashAction::Pop {
            stash_id,
            changes_snapshot,
        } => {
            let existing = Existing::Apply {
                pop: true,
                changes_snapshot: changes_snapshot.as_ref(),
            };
            act_on_stash(runner, context, stash_id, existing, handle).await
        }
        RepositoryStashAction::Drop { stash_id } => {
            act_on_stash(runner, context, stash_id, Existing::Drop, handle).await
        }
        RepositoryStashAction::Rename { stash_id, message } => {
            act_on_stash(runner, context, stash_id, Existing::Rename { message }, handle).await
        }
    }
}

/// The fields of [`RepositoryStashAction::Save`].
struct Save<'a> {
    message: &'a str,
    include_untracked: bool,
    stage_new_files: bool,
    paths: &'a [String],
    changes_snapshot: Option<&'a String>,
}

/// Saves all local changes, or the changes of the selected files.
async fn save_changes(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    save: Save<'_>,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let cwd = context.cwd;
    let preview = preview_local_changes(runner, context).await?;
    if is_stale(save.changes_snapshot, &preview.snapshot) {
        return Err(Error::stale_snapshot(
            "Working-tree changes changed before the stash could be saved. Review them again.",
        ));
    }
    if let Some(pending) = preview.pending_operation {
        return Ok(failed(
            FailureReason::Other,
            format!("Finish or abort the {} before saving a stash.", pending.as_str()),
        ));
    }
    let working = read_working_changes(runner, ReadWorkingChangesInput::new(context.id, cwd).untracked(true)).await?;
    let tracked = || working.staged.iter().chain(&working.unstaged);
    // Git does not look into a nested repository and leaves it out.
    let new = || working.untracked.iter().filter(|change| !change.nested_repository);
    let untracked: HashSet<&str> = new().map(|change| change.path.as_str()).collect();
    let include_new = save.stage_new_files || save.include_untracked;
    let selected: Vec<&str> = if save.paths.is_empty() {
        let current = tracked().map(|change| change.path.as_str());
        if include_new {
            unique(current.chain(new().map(|change| change.path.as_str())))
        } else {
            unique(current)
        }
    } else {
        unique(save.paths.iter().map(String::as_str))
    };
    if save.paths.is_empty() && !working.has_changed_files() && !preview.left_out.is_empty() {
        return Ok(failed(
            FailureReason::Other,
            format!(
                "Only {} changed. A stash holds the files of this repository, not nested repositories or submodules.",
                shown_paths(&preview.left_out)
            ),
        ));
    }
    let submodule = tracked().find(|change| change.is_submodule() && save.paths.contains(&change.path));
    if let Some(change) = submodule {
        return Ok(failed(
            FailureReason::Other,
            format!(
                "{} is a submodule, which a stash does not hold. Take it out of the selection.",
                shown_paths(std::slice::from_ref(&change.path))
            ),
        ));
    }
    if selected.is_empty() {
        return Ok(failed(FailureReason::Other, "There are no local changes to stash."));
    }
    let changed: HashSet<&str> = tracked()
        .map(|change| change.path.as_str())
        .chain(untracked.iter().copied())
        .collect();
    if selected.iter().any(|path| !changed.contains(path)) {
        return Err(Error::stale_snapshot(
            "A selected path is no longer changed. Review the files again.",
        ));
    }
    if !include_new && selected.iter().any(|path| untracked.contains(path)) {
        return Err(Error::invalid_request(
            "Choose Stage new files before stashing the selected untracked path.",
        ));
    }

    handle.set_command("git stash push");
    let third_parent = save.include_untracked && !save.stage_new_files;
    let saved = if save.paths.is_empty() {
        let input = CompleteStashInput {
            cwd,
            git_dir: context.git_dir,
            changes: &working,
            new_files: match (save.stage_new_files, save.include_untracked) {
                (true, _) => NewFiles::Stage,
                (false, true) => NewFiles::Include,
                (false, false) => NewFiles::Leave,
            },
            message: save.message,
            cancel: &handle.cancel,
        };
        save_complete_stash(runner, input).await
    } else {
        // A renamed file is saved together with its old name. The file a copy came from is another
        // file, whose changes were not selected.
        let mut previous: HashMap<&str, &str> = HashMap::new();
        for change in tracked().filter(|change| change.status == RepositoryWorkingChangeStatus::Renamed) {
            if let Some(name) = change.previous_path.as_deref().filter(|name| !name.is_empty()) {
                previous.entry(&change.path).or_insert(name);
            }
        }
        let stash_paths: Vec<String> = unique(
            selected
                .iter()
                .flat_map(|path| previous.get(path).copied().into_iter().chain(std::iter::once(*path))),
        )
        .into_iter()
        .map(str::to_owned)
        .collect();
        let new_paths: Vec<String> = if save.stage_new_files {
            selected
                .iter()
                .filter(|path| untracked.contains(*path))
                .map(|path| (*path).to_owned())
                .collect()
        } else {
            Vec::new()
        };
        let input = SelectedFileStashInput {
            cwd,
            paths: &stash_paths,
            new_paths: &new_paths,
            message: save.message,
            include_untracked: third_parent,
            cancel: &handle.cancel,
        };
        save_selected_file_stash(runner, input).await
    };
    let commit_id = match saved {
        Ok(commit_id) => commit_id,
        // This says itself what is saved and what remains, also after a cancellation.
        Err(error) if error.as_expected().is_some() => return Err(error),
        Err(error) => return Ok(in_conflict(save_failure(&error), &working)),
    };
    // The stash is made: that its name cannot be read is no failure.
    let created = read_stash(runner, cwd, &commit_id).await.unwrap_or_default();
    let mut message = match created {
        Some(stash) if !stash.message.is_empty() => format!("Saved stash '{}'.", stash.message),
        Some(stash) => format!("Saved stash '{}'.", stash.selector),
        None => "Saved the local changes as a stash.".to_owned(),
    };
    if save.paths.is_empty() && !preview.left_out.is_empty() {
        message.push_str(&format!(
            " {} stayed as {}: a stash does not hold nested repositories or submodules.",
            shown_paths(&preview.left_out),
            if preview.left_out.len() == 1 {
                "it was"
            } else {
                "they were"
            },
        ));
    }
    Ok(succeeded(message))
}

/// What is done with a stash of the list.
enum Existing<'a> {
    Apply {
        /// Delete the stash once it is applied.
        pop: bool,
        changes_snapshot: Option<&'a String>,
    },
    Drop,
    Rename {
        message: &'a str,
    },
}

/// Applies, pops, deletes or renames the stash whose commit is `stash_id`. The list is read again
/// first, so the selector is the one the stash has now.
async fn act_on_stash(
    runner: &dyn GitRun,
    context: RecoveryContext<'_>,
    stash_id: &str,
    existing: Existing<'_>,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let cwd = context.cwd;
    let Some(entry) = read_stash(runner, cwd, stash_id).await? else {
        return Ok(failed(FailureReason::NotFound, GONE));
    };
    let recovery = read_recovery(runner, context).await?;
    let application = read_stash_application(context.git_dir).await?;
    // Applying leaves the stash where it is; the other three take it away or move it.
    let keeps_entry = matches!(existing, Existing::Apply { pop: false, .. });
    if !keeps_entry && application.is_some_and(|application| application.source == entry.commit_id) {
        return Err(Error::operation_failed(
            "Finish or abort the unfinished stash application before deleting or renaming its saved stash.",
        ));
    }
    let is_recovery_copy = recovery
        .copies
        .iter()
        .any(|copy| copy.commit_id.as_deref() == Some(entry.commit_id.as_str()));
    if !keeps_entry && is_recovery_copy {
        return Ok(failed(
            FailureReason::Other,
            "That stash is a Recovery copy. Use the Recovery panel so it remains recoverable.",
        ));
    }
    let (pop, changes_snapshot) = match existing {
        Existing::Rename { message } => {
            if handle.is_cancelled() {
                return Ok(stash_command_failure(&GitError::Cancelled.into(), ""));
            }
            return Ok(rename(runner, cwd, &entry, message).await);
        }
        Existing::Drop => {
            handle.set_command(&format!("git stash drop {}", quoted(&entry.selector)));
            if handle.is_cancelled() {
                return Ok(stash_command_failure(&GitError::Cancelled.into(), ""));
            }
            return Ok(match drop_stash(runner, cwd, &entry.commit_id).await {
                Ok(Some(StashDrop::Dropped)) => succeeded(format!("Deleted {}.", entry.selector)),
                Ok(Some(StashDrop::AnotherPutBack { message })) => failed(
                    FailureReason::Other,
                    format!("{} The chosen stash was not deleted. Try again.", put_back(&message)),
                ),
                Ok(None) => failed(FailureReason::NotFound, GONE),
                Err(error) => stash_command_failure(&error, "Git could not delete that stash."),
            });
        }
        Existing::Apply { pop, changes_snapshot } => (pop, changes_snapshot),
    };

    let preview = preview_local_changes(runner, context).await?;
    if is_stale(changes_snapshot, &preview.snapshot) {
        return Err(Error::stale_snapshot(
            "Working-tree changes changed before the stash could be applied. Review them again.",
        ));
    }
    if let Some(pending) = preview.pending_operation {
        return Ok(failed(
            FailureReason::Other,
            format!("Finish or abort the {} before applying a stash.", pending.as_str()),
        ));
    }
    let accepts = preview.paths.is_empty()
        && (preview.left_out.is_empty()
            || read_working_changes(runner, ReadWorkingChangesInput::new(context.id, cwd))
                .await?
                .accepts_stash());
    if !accepts {
        return Ok(failed(
            FailureReason::LocalChanges,
            "Tracked files have local changes. Save or commit them before applying a stash.",
        ));
    }
    handle.set_command(&format!("git stash apply --index {}", quoted(&entry.selector)));
    let retained = if pop {
        "The stash could not be applied, so it was retained."
    } else {
        "The stash could not be applied. It was retained."
    };
    if let Err(error) = begin_stash_application(runner, cwd, context.git_dir, &entry.commit_id, None).await {
        // What stands in the way of the application is said before Git runs, in its own words.
        return Ok(match error.as_expected() {
            Some(expected) => failed(FailureReason::Other, expected.message.clone()),
            None => stash_command_failure(&error, retained),
        });
    }
    let options = RunOptions::new(cwd)
        .cancel(Some(handle.cancel.clone()))
        .timeout_ms(STASH_TIMEOUT_MS)
        .max_output_bytes(LONG_OUTPUT_LIMIT);
    let applied = runner
        .run(
            &git_args!["stash", "apply", "--index", entry.commit_id.as_str()],
            options,
        )
        .await;
    if let Err(error) = applied {
        let left = read_working_changes(runner, ReadWorkingChangesInput::new(context.id, cwd)).await;
        // Git refuses some stashes before it changes a file. There is nothing to finish then.
        let untouched = match &left {
            Ok(left) if left.accepts_stash() => forget_refused_stash_application(context.git_dir, cwd).await,
            _ => false,
        };
        let failure = match () {
            () if error.is_cancelled() => failed(
                FailureReason::Cancelled,
                format!("Applying the stash was cancelled. {}", what_was_applied(untouched)),
            ),
            () if error.is_timeout() => failed(
                FailureReason::Timeout,
                format!("Git took too long to apply the stash. {}", what_was_applied(untouched)),
            ),
            () => stash_command_failure(&error, retained),
        };
        return Ok(match left {
            Ok(left) => in_conflict(failure, &left),
            Err(_) => failure,
        });
    }
    if finish_stash_application(context.git_dir).await.is_err() {
        return Ok(failed(
            FailureReason::Other,
            format!(
                "Applied {}, and the stash was retained. That it is finished could not be recorded: choose Continue \
                 stash in Recovery.",
                entry.selector
            ),
        ));
    }
    if !pop {
        return Ok(succeeded(format!(
            "Applied {}; the stash was retained.",
            entry.selector
        )));
    }
    // The changes are back, whatever becomes of the entry. A failure would ask for a second try,
    // which would apply them twice.
    Ok(succeeded(match drop_stash(runner, cwd, &entry.commit_id).await {
        Ok(Some(StashDrop::Dropped)) => format!("Applied and deleted {}.", entry.selector),
        Ok(None) => format!(
            "Applied {}. Another program had already deleted it from the list.",
            entry.selector
        ),
        Ok(Some(StashDrop::AnotherPutBack { message })) => format!(
            "Applied {}, but it is still in the list: delete it there. {}",
            entry.selector,
            put_back(&message)
        ),
        Err(error) => format!(
            "Applied {}, but it could not be deleted. {}",
            entry.selector,
            error
                .as_expected()
                .map(|expected| expected.message.as_str())
                .or(error.cause())
                .unwrap_or("If it is still in the list, delete it there.")
        ),
    }))
}

/// What an application left that was stopped, after what stopped it.
fn what_was_applied(untouched: bool) -> &'static str {
    if untouched {
        "Nothing was changed, and the stash was retained."
    } else {
        "Part of it may have been applied, and the stash was retained. Choose Abort stash in Recovery to take that \
         part back."
    }
}

/// What happened to a stash that Git deleted in place of the chosen one.
fn put_back(message: &str) -> String {
    format!(
        "The stash list changed at that moment, so Git deleted another stash, '{}'. It was put back at the top of \
         the list.",
        truncate_utf16(message, SHOWN_NAME_LENGTH)
    )
}

/// Gives the stash a new message, which also moves it to the top of the list.
async fn rename(runner: &dyn GitRun, cwd: &Path, entry: &RepositoryStashEntry, message: &str) -> OperationOutcome {
    let trimmed = message.trim_matches(is_ecmascript_whitespace);
    let message = match entry.branch.as_deref() {
        Some(branch) if !branch.is_empty() => format!("On {branch}: {trimmed}"),
        _ => trimmed.to_owned(),
    };
    let (what, other) = match rename_stash(runner, cwd, &entry.commit_id, &message).await {
        Ok(StashRename::Renamed) => return succeeded("Renamed the stash and moved it to the top of the list."),
        Ok(StashRename::NotFound) => return failed(FailureReason::NotFound, GONE),
        Ok(StashRename::OldNameKept { put_back }) => (
            "The stash was renamed, but the list changed before its old entry could be removed. Review the retained entries.",
            put_back,
        ),
        Ok(StashRename::NotRenamed { put_back }) => (
            "The stash kept its old name because the list changed at that moment. Try again.",
            put_back,
        ),
        Err(error) => {
            if let Some(expected) = error.as_expected() {
                return failed(FailureReason::Other, expected.message.clone());
            }
            return stash_command_failure(
                &error,
                "The stash could not be renamed. Its saved contents were retained.",
            );
        }
    };
    let message = match other {
        Some(other) => format!("{what} {}", put_back(&other)),
        None => what.to_owned(),
    };
    failed(FailureReason::Other, message)
}
