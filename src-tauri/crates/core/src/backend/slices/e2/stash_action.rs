//! What `repository:start-stash-operation` does once its turn in the mutation queue has come:
//! `runStashAction` and `stashCommandFailure` of the old `RepositoryService`.
//!
//! Saving, applying, popping, deleting and renaming a stash each end in an outcome for the
//! operation. An error is returned only where the original threw one: the caller turns it into the
//! failure the operation ends with.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::dto::FailureReason;
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_ecmascript_whitespace;
use crate::operations::{OperationHandle, OperationOutcome};
use crate::repositories::network::display_output;
use crate::repositories::partial_stash::{
    save_partial_stash, save_selected_file_stash, PartialStashInput, RepositoryStashAction, SelectedFileStashInput,
};
use crate::repositories::recovery::{preview_local_changes, read_recovery, RecoveryContext};
use crate::repositories::revision::RevisionPathError;
use crate::repositories::staging::{StaleWorkingSnapshotError, WorkingChangeActionError};
use crate::repositories::stash::{drop_stash, read_stashes, RepositoryStashEntry, StashDrop};
use crate::repositories::stash_application::{
    begin_stash_application, finish_stash_application, read_stash_application,
};
use crate::repositories::working_tree::{read_working_changes, ReadWorkingChangesInput};
use crate::text::truncate_utf16;

const STASH_TIMEOUT_MS: u64 = 120_000;
/// The output limit of the commands that print little: `add`, `stash store` and `stash drop`.
const SHORT_OUTPUT_LIMIT: usize = 64 * 1024;
/// The output limit of `stash push` and `stash apply`.
const LONG_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
/// How much of Git's output a failed outcome carries, in UTF-16 code units.
const FAILURE_OUTPUT_LENGTH: usize = 65_536;
/// How much of that output the message repeats.
const FAILURE_MESSAGE_LENGTH: usize = 400;

/// How much of a stash's name a message repeats, in UTF-16 code units.
const SHOWN_NAME_LENGTH: usize = 120;

const GONE: &str = "That stash no longer exists. Refresh the stash list.";

/// What tells a conflict from another failure in Git's output.
static CONFLICT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?i)conflict|unmerged").expect("a valid built-in pattern"));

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

/// The outcome of a stash command that failed: Git's own words when it has any, and the reason
/// the Activity list shows.
pub(super) fn stash_command_failure(error: &Error, fallback: &str) -> OperationOutcome {
    if let Some(command) = error.git_command() {
        let shown = display_output(&command.stdout, &command.stderr);
        let output = truncate_utf16(&shown, FAILURE_OUTPUT_LENGTH);
        let reason = if CONFLICT.is_match(output) {
            FailureReason::Conflict
        } else {
            FailureReason::Other
        };
        let message = if output.is_empty() {
            fallback.to_owned()
        } else {
            format!("{fallback} {}", truncate_utf16(output, FAILURE_MESSAGE_LENGTH))
        };
        return OperationOutcome::failed(message, output).reason(reason);
    }
    if error.is_cancelled() {
        return failed(FailureReason::Cancelled, "The stash operation was cancelled.");
    }
    if error.is_timeout() {
        return failed(FailureReason::Timeout, "Git took too long to update the stash.");
    }
    failed(FailureReason::Other, fallback)
}

/// The outcome of a save that failed. What the stash services say themselves is shown as they
/// say it; everything else is a failure of the command.
fn save_failure(error: &Error) -> OperationOutcome {
    if let Some(expected) = error.as_expected() {
        return failed(FailureReason::Other, expected.message.clone());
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
            save_partial_stash(runner, input).await?;
            Ok(succeeded("Saved the selected changes as a stash."))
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
    let untracked: HashSet<&str> = working.untracked.iter().map(|change| change.path.as_str()).collect();
    let include_new = save.stage_new_files || save.include_untracked;
    let selected: Vec<&str> = if save.paths.is_empty() {
        let current = tracked().map(|change| change.path.as_str());
        if include_new {
            unique(current.chain(working.untracked.iter().map(|change| change.path.as_str())))
        } else {
            unique(current)
        }
    } else {
        unique(save.paths.iter().map(String::as_str))
    };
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

    let message = save.message.trim_matches(is_ecmascript_whitespace);
    let third_parent = save.include_untracked && !save.stage_new_files;
    // A renamed or copied file is saved together with the name it came from.
    let stash_paths: Vec<String> = unique(selected.iter().flat_map(|path| {
        let previous = tracked()
            .find(|change| change.path == *path)
            .and_then(|change| change.previous_path.as_deref())
            .filter(|previous| !previous.is_empty());
        previous.into_iter().chain(std::iter::once(*path))
    }))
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
    handle.set_command("git stash push");

    let cancel = Some(handle.cancel.clone());
    let saved = if save.paths.is_empty() {
        async {
            // The captured checkbox stages new files before the stash, which gives the stash an
            // index parent and two parents in all. It deliberately differs from Git's three-parent
            // `--include-untracked` form.
            if !new_paths.is_empty() {
                let mut add = git_args!["add", "--"];
                add.extend(new_paths.iter().cloned());
                let options = RunOptions::new(cwd)
                    .cancel(cancel.clone())
                    .timeout_ms(STASH_TIMEOUT_MS)
                    .max_output_bytes(SHORT_OUTPUT_LIMIT);
                runner.run(&add, options).await?;
            }
            let mut push = git_args!["stash", "push"];
            if !message.is_empty() {
                push.push(format!("--message={message}"));
            }
            if third_parent {
                push.push("--include-untracked".to_owned());
            }
            push.push("--".to_owned());
            push.extend(stash_paths.iter().map(|path| format!(":(literal){path}")));
            let options = RunOptions::new(cwd)
                .cancel(cancel.clone())
                .timeout_ms(STASH_TIMEOUT_MS)
                .max_output_bytes(LONG_OUTPUT_LIMIT);
            runner.run(&push, options).await?;
            Ok::<_, Error>(None)
        }
        .await
    } else {
        let input = SelectedFileStashInput {
            cwd,
            paths: &stash_paths,
            new_paths: &new_paths,
            message: save.message,
            include_untracked: third_parent,
            cancel: &handle.cancel,
        };
        save_selected_file_stash(runner, input).await.map(Some)
    };
    let saved = match saved {
        Ok(saved) => saved,
        Err(error) => {
            // Unstage only paths that were untracked in the reviewed snapshot. Their files stay.
            if save.paths.is_empty() && !new_paths.is_empty() {
                let mut reset = git_args!["reset", "--quiet", "HEAD", "--"];
                reset.extend(new_paths.iter().cloned());
                let _ = runner.run(&reset, RunOptions::new(cwd)).await;
            }
            return Ok(save_failure(&error));
        }
    };
    let commit_id = match saved {
        Some(commit_id) => commit_id,
        None => runner
            .run(&git_args!["rev-parse", "--verify", "refs/stash"], RunOptions::new(cwd))
            .await?
            .text()
            .trim()
            .to_owned(),
    };
    let created = read_stashes(runner, cwd)
        .await?
        .into_iter()
        .find(|stash| stash.commit_id == commit_id);
    Ok(succeeded(match created {
        Some(stash) if !stash.message.is_empty() => format!("Saved stash '{}'.", stash.message),
        Some(stash) => format!("Saved stash '{}'.", stash.selector),
        None => "Saved the local changes as a stash.".to_owned(),
    }))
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
    let entries = read_stashes(runner, cwd).await?;
    let Some(entry) = entries.iter().find(|candidate| candidate.commit_id == stash_id) else {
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
    let short = || {
        RunOptions::new(cwd)
            .cancel(Some(handle.cancel.clone()))
            .timeout_ms(STASH_TIMEOUT_MS)
            .max_output_bytes(SHORT_OUTPUT_LIMIT)
    };

    let (pop, changes_snapshot) = match existing {
        Existing::Rename { message } => {
            let renamed = rename_stash(runner, cwd, &entries, entry, message, &short).await;
            return Ok(renamed.unwrap_or_else(|error| {
                stash_command_failure(
                    &error,
                    "The stash could not be renamed. Its saved contents were retained.",
                )
            }));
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
    if !preview.paths.is_empty() {
        return Ok(failed(
            FailureReason::LocalChanges,
            "Tracked files have local changes. Save or commit them before applying a stash.",
        ));
    }
    handle.set_command(&format!("git stash apply --index {}", quoted(&entry.selector)));
    let applied = async {
        begin_stash_application(runner, cwd, context.git_dir, &entry.commit_id, None).await?;
        let options = RunOptions::new(cwd)
            .cancel(Some(handle.cancel.clone()))
            .timeout_ms(STASH_TIMEOUT_MS)
            .max_output_bytes(LONG_OUTPUT_LIMIT);
        runner
            .run(
                &git_args!["stash", "apply", "--index", entry.commit_id.as_str()],
                options,
            )
            .await?;
        finish_stash_application(context.git_dir).await
    };
    if let Err(error) = applied.await {
        // What stands in the way of the application is said before Git runs, in its own words.
        if let Some(expected) = error.as_expected() {
            return Ok(failed(FailureReason::Other, expected.message.clone()));
        }
        let fallback = if pop {
            "The stash could not be applied, so it was retained."
        } else {
            "The stash could not be applied. It was retained."
        };
        return Ok(stash_command_failure(&error, fallback));
    }
    if !pop {
        return Ok(succeeded(format!(
            "Applied {}; the stash was retained.",
            entry.selector
        )));
    }
    Ok(match drop_stash(runner, cwd, &entry.commit_id).await {
        Ok(Some(StashDrop::Dropped)) => succeeded(format!("Applied and deleted {}.", entry.selector)),
        Ok(None) => succeeded(format!(
            "Applied {}. Another program had already deleted it from the list.",
            entry.selector
        )),
        Ok(Some(StashDrop::AnotherPutBack { message })) => failed(
            FailureReason::Other,
            format!("The stash was applied but not deleted. {}", put_back(&message)),
        ),
        Err(error) => {
            let mut failure = stash_command_failure(
                &error,
                "The stash was applied but could not be deleted; it was retained.",
            );
            failure.message.push_str(" The saved stash remains available.");
            failure
        }
    })
}

/// What happened to a stash that Git deleted in place of the chosen one.
fn put_back(message: &str) -> String {
    format!(
        "The stash list changed at that moment, so Git deleted another stash, '{}'. It was put back at the top of \
         the list.",
        truncate_utf16(message, SHOWN_NAME_LENGTH)
    )
}

/// Gives the stash a new message: it is stored again under that message, which puts it on top of
/// the list, and its old entry is deleted when the list is otherwise as it was.
async fn rename_stash(
    runner: &dyn GitRun,
    cwd: &Path,
    entries: &[RepositoryStashEntry],
    entry: &RepositoryStashEntry,
    message: &str,
    short: impl Fn() -> RunOptions,
) -> Result<OperationOutcome> {
    let trimmed = message.trim_matches(is_ecmascript_whitespace);
    let message = match entry.branch.as_deref() {
        Some(branch) if !branch.is_empty() => format!("On {branch}: {trimmed}"),
        _ => trimmed.to_owned(),
    };
    // Store before dropping: a failed or interrupted rename leaves a recoverable duplicate.
    runner
        .run(
            &git_args!["stash", "store", "--message", message, entry.commit_id.as_str()],
            short(),
        )
        .await?;
    let updated = read_stashes(runner, cwd).await?;
    let unchanged_below = entries
        .iter()
        .enumerate()
        .all(|(offset, candidate)| updated.get(offset + 1).map(|stash| &stash.commit_id) == Some(&candidate.commit_id));
    if updated.len() != entries.len() + 1
        || updated.first().map(|stash| &stash.commit_id) != Some(&entry.commit_id)
        || !unchanged_below
    {
        return Ok(failed(
            FailureReason::Other,
            "The stash was renamed, but the list changed before its old entry could be removed. Review the retained entries.",
        ));
    }
    let index = entries
        .iter()
        .position(|candidate| candidate.selector == entry.selector)
        .unwrap_or_default();
    drop_selector(runner, &updated[index + 1].selector, short()).await?;
    Ok(succeeded("Renamed the stash and moved it to the top of the list."))
}

async fn drop_selector(runner: &dyn GitRun, selector: &str, options: RunOptions) -> Result<()> {
    runner.run(&git_args!["stash", "drop", selector], options).await?;
    Ok(())
}
