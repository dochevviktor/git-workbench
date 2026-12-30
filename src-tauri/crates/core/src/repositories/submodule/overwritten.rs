//! What a checkout in a submodule would delete without a word.
//!
//! `git submodule update` checks the recorded commit out with `git checkout`. That refuses to
//! touch changed and untracked files, but it replaces ignored ones that the commit tracks, and a
//! folder of ignored files where the commit has a file. It fills a submodule that is not checked
//! out by force, over whatever lies in its folder. Neither can be turned off for `submodule
//! update`, so the update is examined first.

use std::path::Path;

use super::actions::{has_entries, run, Refusal, BLOCKED_PATH_LIMIT};
use super::read::{gitlinks, read_child_head, LISTING_LIMIT};
use super::{
    read_options, resolve, safe_directory_path, ApplySubmoduleActionInput, RepositorySubmoduleFailureReason,
    READ_OUTPUT_LIMIT,
};
use crate::error::Result;
use crate::git::GitRun;
use crate::git_args;
use crate::repositories::files_in_the_way::{overwritten_files, Unlisted};
use crate::repositories::staging::shown_paths;
use crate::repositories::working_tree::is_revision_path;

/// Examines the checkout of `commit` in the submodule at `path`, with `recursive` also those that
/// follow in the submodules it records.
///
/// A commit that a submodule lacks is fetched first, as the update would do. A failure of that is
/// an error: without the commit nobody knows what the update would delete.
///
/// What another program writes between this and the checkout is not protected.
pub(super) async fn refuse_overwriting(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
    path: &str,
    commit: &str,
    recursive: bool,
) -> Result<Option<Refusal>> {
    let root = &input.repository.cwd;
    let mut pending = vec![(path.to_owned(), commit.to_owned())];
    while let Some((path, commit)) = pending.pop() {
        // Git refuses a path through a link or a file itself.
        if !safe_directory_path(root, &path).await? {
            continue;
        }
        let directory = resolve(root, &path);
        let head = match read_child_head(runner, &directory).await {
            Ok(Some(head)) => head,
            // Git reports this repository as unusable.
            Ok(None) => continue,
            Err(error) if error.is_git_command() => continue,
            Err(error) if error.is_not_found() => {
                if has_entries(&directory).await? {
                    return Ok(Some(Refusal {
                        reason: RepositorySubmoduleFailureReason::Dirty,
                        message: format!(
                            "The submodule {} is not checked out, but its folder is not empty. Move the files in it elsewhere first; checking it out could overwrite them.",
                            shown_paths(std::slice::from_ref(&path))
                        ),
                        paths: vec![path],
                    }));
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        if head != commit {
            fetch_missing(runner, input, &directory, &commit).await?;
            let files = overwritten_files(runner, &directory, &head, &commit, Unlisted::All).await?;
            if !files.is_empty() {
                return Ok(Some(Refusal {
                    reason: RepositorySubmoduleFailureReason::Dirty,
                    message: format!(
                        "Nothing was updated. The recorded commit of {} contains files that Git ignores there now and would overwrite: {}. Move or rename them first.",
                        shown_paths(std::slice::from_ref(&path)),
                        shown_paths(&files)
                    ),
                    paths: files
                        .iter()
                        .take(BLOCKED_PATH_LIMIT)
                        .map(|file| format!("{path}/{file}"))
                        .filter(|path| is_revision_path(path))
                        .collect(),
                }));
            }
        }
        if recursive {
            let arguments = git_args!["ls-tree", "-r", "-d", "-z", commit, "--"];
            let tree = runner.run(&arguments, read_options(&directory, LISTING_LIMIT)).await?;
            pending.extend(gitlinks(&tree.stdout, 2).map(|link| (format!("{path}/{}", link.path), link.id)));
        }
    }
    Ok(None)
}

async fn has_commit(runner: &dyn GitRun, directory: &Path, commit: &str) -> Result<bool> {
    let arguments = git_args!["cat-file", "-e", format!("{commit}^{{commit}}")];
    match runner.run(&arguments, read_options(directory, 1_024)).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Fetches the branches and, when none of them contains the commit, the commit itself, which is
/// what `git submodule update` does.
async fn fetch_missing(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
    directory: &Path,
    commit: &str,
) -> Result<()> {
    if has_commit(runner, directory, commit).await? {
        return Ok(());
    }
    // Nested submodules have their turn.
    let fetch = git_args!["fetch", "--progress", "--no-recurse-submodules"];
    if let Err(error) = run(runner, input, directory, fetch.clone(), true).await {
        if !error.is_git_command() {
            return Err(error);
        }
    }
    if has_commit(runner, directory, commit).await? {
        return Ok(());
    }
    let remotes = runner
        .run(&git_args!["remote"], read_options(directory, READ_OUTPUT_LIMIT))
        .await?
        .text();
    let mut remotes = remotes.lines();
    let remote = match (remotes.next(), remotes.next()) {
        (Some(only), None) => only,
        _ => "origin",
    };
    let mut arguments = fetch;
    arguments.extend(git_args!["--", remote, commit]);
    run(runner, input, directory, arguments, true).await.map(drop)
}
