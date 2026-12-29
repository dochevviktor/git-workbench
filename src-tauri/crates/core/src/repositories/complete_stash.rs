//! A stash of all local changes.
//!
//! `git stash push` without a path saves whatever is tracked, also what was renamed or deleted in
//! the index, and reads the files once however many there are. With paths it refuses a name that the
//! index no longer has, and compares every file with every path.
//!
//! Without a path it takes the saved changes back with a hard reset. That also overwrites two things
//! a stash does not contain, and both are looked after here: edits Git was told to ignore, which are
//! kept, and files that stand in the place of a deleted one, for which nothing is saved at all.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::file_history::js_trim;
use super::history_operation::keep_hidden_edits;
use super::partial_stash::{added_stash, check_cancelled, refused, saved_but_not_removed, short_id, stash_commits};
use super::staging::{nul_terminated, shown_paths, stage_arguments};
use super::stash::refuse_saving_hidden_edits;
use super::working_tree::{RepositoryWorkingChange, RepositoryWorkingChangeStatus, RepositoryWorkingChanges};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;

const TIMEOUT_MS: u64 = 120_000;
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// What happens to the untracked files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewFiles {
    /// They stay where they are and are not saved.
    Leave,
    /// They are staged first, so the stash holds them like every other staged file.
    Stage,
    /// They are saved in the stash's third parent, as `git stash --include-untracked` does.
    Include,
}

#[derive(Debug, Clone, Copy)]
pub struct CompleteStashInput<'a> {
    /// The root of the working tree.
    pub cwd: &'a Path,
    /// The worktree's own Git directory.
    pub git_dir: &'a Path,
    /// The changes as they are now, untracked files included.
    pub changes: &'a RepositoryWorkingChanges,
    pub new_files: NewFiles,
    pub message: &'a str,
    pub cancel: &'a CancellationToken,
}

/// Saves all local changes as an ordinary stash and takes them out of the working tree and the
/// index. Returns the stash commit.
///
/// Expects to run inside the repository's mutation queue. Fails with `OPERATION_FAILED` when the
/// changes are saved but not all of them could be taken out, and with a
/// [`WorkingChangeActionError`](super::staging::WorkingChangeActionError) when nothing can be saved.
/// After any other error no stash was made, and the files are as they were.
pub async fn save_complete_stash(runner: &dyn GitRun, input: CompleteStashInput<'_>) -> Result<String> {
    let changes = input.changes;
    let tracked: Vec<&RepositoryWorkingChange> = changes.staged.iter().chain(&changes.unstaged).collect();
    let mut new_paths: Vec<&str> = Vec::new();
    if input.new_files != NewFiles::Leave {
        new_paths.extend(changes.untracked.iter().map(|change| change.path.as_str()));
    }
    refuse_unsaved_obstacles(input.cwd, &tracked, &new_paths).await?;
    let paths: Vec<String> = tracked.iter().map(|change| change.path.clone()).collect();
    if let Some(refusal) = refuse_saving_hidden_edits(runner, input.cwd, &paths).await {
        return refused(refusal);
    }

    let options = RunOptions::new(input.cwd)
        .timeout_ms(TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT);
    let staged = input.new_files == NewFiles::Stage && !new_paths.is_empty();
    let previous = stash_commits(runner, options.clone()).await?.len();
    check_cancelled(input.cancel)?;
    let kept = keep_hidden_edits(runner, input.cwd, input.git_dir).await?;
    let pushed = async {
        if staged {
            let options = options.clone().stdin(nul_terminated(&new_paths));
            runner
                .run(&stage_arguments(), options.cancel(Some(input.cancel.clone())))
                .await?;
        }
        let mut args = git_args!["stash", "push"];
        let message = js_trim(input.message);
        if !message.is_empty() {
            args.push(format!("--message={message}"));
        }
        if input.new_files == NewFiles::Include {
            args.push("--include-untracked".to_owned());
        }
        runner
            .run(&args, options.clone().cancel(Some(input.cancel.clone())))
            .await
    }
    .await;
    let put_back = kept.put_back(runner).await;
    let added = added_stash(runner, options.clone(), previous).await;
    if let (Err(_), Some(left)) = (&added, &put_back.left) {
        return Err(Error::operation_failed(format!(
            "It is not known whether the changes were saved as a stash. {left}"
        )));
    }
    let Some(stash) = added? else {
        if staged {
            // Only what was untracked before. The files themselves stay.
            let args = git_args![
                "--literal-pathspecs",
                "reset",
                "--quiet",
                "HEAD",
                "--pathspec-from-file=-",
                "--pathspec-file-nul"
            ];
            let _ = runner.run(&args, options.stdin(nul_terminated(&new_paths))).await;
        }
        put_back.explain(pushed)?;
        return refused("There are no local changes to stash.");
    };
    match (pushed, put_back.left) {
        (_, Some(left)) => Err(Error::operation_failed(format!(
            "The changes were saved as stash {}. {left}",
            short_id(&stash)
        ))),
        (Ok(_), None) => Ok(stash),
        (Err(cause), None) => Err(saved_but_not_removed("The changes were", &stash, &cause)),
    }
}

/// Refuses to begin when Git would delete a file to put a deleted one back, and the stash would
/// not contain it: an untracked or ignored file in a folder that has the name of the deleted file,
/// or one that has the name of a folder the deleted file was in.
async fn refuse_unsaved_obstacles(cwd: &Path, tracked: &[&RepositoryWorkingChange], new: &[&str]) -> Result<()> {
    let deleted: Vec<String> = tracked
        .iter()
        .filter_map(|change| match change.status {
            RepositoryWorkingChangeStatus::Deleted => Some(change.path.clone()),
            RepositoryWorkingChangeStatus::Renamed => change.previous_path.clone(),
            _ => None,
        })
        .collect();
    if deleted.is_empty() {
        return Ok(());
    }
    let saved: HashSet<String> = tracked
        .iter()
        .map(|change| change.path.as_str())
        .chain(new.iter().copied())
        .map(str::to_owned)
        .collect();
    let root = cwd.to_owned();
    let obstacles = tokio::task::spawn_blocking(move || {
        let mut known = HashMap::new();
        let mut obstacles: Vec<String> = Vec::new();
        for path in &deleted {
            if let Some(obstacle) = obstacle(&root, path, &saved, &mut known)? {
                if !obstacles.contains(&obstacle) {
                    obstacles.push(obstacle);
                }
            }
        }
        Ok::<_, std::io::Error>(obstacles)
    })
    .await
    .map_err(std::io::Error::other)??;
    if obstacles.is_empty() {
        return Ok(());
    }
    let (stands, it) = if obstacles.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    refused(format!(
        "{} {stands} in the place of a deleted file and would be lost, because the stash would not contain {it}. \
         Nothing was saved. Move {it} elsewhere first.",
        shown_paths(&obstacles)
    ))
}

#[derive(Clone, Copy)]
enum Found {
    Nothing,
    Folder,
    File,
}

fn look(path: &Path) -> std::io::Result<Found> {
    match std::fs::symlink_metadata(path) {
        Ok(details) if details.is_dir() => Ok(Found::Folder),
        Ok(_) => Ok(Found::File),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Found::Nothing)
        }
        Err(error) => Err(error),
    }
}

/// The first file that is not `saved` and stands where the deleted file `path` is put back. `known`
/// holds the folders that were looked at before.
fn obstacle(
    root: &Path,
    path: &str,
    saved: &HashSet<String>,
    known: &mut HashMap<String, Found>,
) -> std::io::Result<Option<String>> {
    for (end, _) in path.match_indices('/') {
        let parent = &path[..end];
        let found = match known.get(parent) {
            Some(found) => *found,
            None => {
                let found = look(&root.join(parent))?;
                known.insert(parent.to_owned(), found);
                found
            }
        };
        match found {
            Found::Folder => {}
            Found::Nothing => return Ok(None),
            Found::File => return Ok(Some(parent.to_owned()).filter(|parent| !saved.contains(parent))),
        }
    }
    match look(&root.join(path))? {
        // Whatever is in a file with the very name of the deleted one, the stash has it.
        Found::Nothing | Found::File => Ok(None),
        Found::Folder => first_unsaved(root, path, saved),
    }
}

fn first_unsaved(root: &Path, folder: &str, saved: &HashSet<String>) -> std::io::Result<Option<String>> {
    for entry in std::fs::read_dir(root.join(folder))? {
        let entry = entry?;
        let name = format!("{folder}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            if let Some(unsaved) = first_unsaved(root, &name, saved)? {
                return Ok(Some(unsaved));
            }
        } else if !saved.contains(&name) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
