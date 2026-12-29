//! What a checkout in a submodule would delete without a word.
//!
//! `git submodule update` checks the recorded commit out with `git checkout`. That refuses to
//! touch changed and untracked files, but it replaces ignored ones that the commit tracks, and a
//! folder of ignored files where the commit has a file. It fills a submodule that is not checked
//! out by force, over whatever lies in its folder. Neither can be turned off for `submodule
//! update`, so the update is examined first.

use std::collections::HashMap;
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
use crate::repositories::history_operation::native;
use crate::repositories::is_missing;
use crate::repositories::staging::shown_paths;
use crate::repositories::working_tree::is_revision_path;

/// Pathspecs in one command. Few files are ever in the way.
const PATHSPECS: usize = 200;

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
            let files = overwritten_files(runner, &directory, &head, &commit).await?;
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

/// The untracked files, ignored ones included, that a checkout of `commit` over `head` replaces.
async fn overwritten_files(runner: &dyn GitRun, directory: &Path, head: &str, commit: &str) -> Result<Vec<String>> {
    // Added files, and submodules that became files: Git deletes such a submodule's folder.
    let arguments = git_args![
        "diff-tree",
        "-r",
        "-z",
        "--raw",
        "--no-renames",
        "--diff-filter=AT",
        head,
        commit,
        "--",
    ];
    let changes = runner.run(&arguments, read_options(directory, LISTING_LIMIT)).await?;
    let root = directory.to_owned();
    let found = tokio::task::spawn_blocking(move || in_the_way(&root, &changes.stdout))
        .await
        .map_err(std::io::Error::other)??;

    let mut files = found.unreadable;
    for path in found.submodules {
        let nested = resolve(directory, &path);
        let kept = match read_child_head(runner, &nested).await {
            Ok(Some(_)) if !nested.join(".git").is_dir() => untracked(runner, &nested, &[]).await?,
            _ if has_entries(&nested).await? => vec![String::new()],
            _ => Vec::new(),
        };
        files.extend(kept.iter().map(|file| match file.as_str() {
            "" => path.clone(),
            file => format!("{path}/{file}"),
        }));
    }
    for paths in found.candidates.chunks(PATHSPECS) {
        files.extend(untracked(runner, directory, paths).await?);
        if !files.is_empty() {
            break;
        }
    }
    Ok(files)
}

/// The files at or below `paths`, or all of them, that the index does not have.
async fn untracked(runner: &dyn GitRun, directory: &Path, paths: &[String]) -> Result<Vec<String>> {
    let mut arguments = git_args!["ls-files", "--others", "-z", "--"];
    // The names of these systems have no case, so an ignored `CACHE` is where `cache` goes.
    let magic = if cfg!(any(windows, target_os = "macos")) {
        "literal,icase"
    } else {
        "literal"
    };
    arguments.extend(paths.iter().map(|path| format!(":(top,{magic}){path}")));
    let listed = runner.run(&arguments, read_options(directory, LISTING_LIMIT)).await?;
    Ok(listed
        .stdout
        .split(|byte| *byte == 0)
        .map(|path| String::from_utf8_lossy(path).trim_end_matches('/').to_owned())
        .filter(|path| !path.is_empty())
        .collect())
}

#[derive(Default)]
struct Found {
    /// What stands where a file goes, or where one of its folders goes. It may be tracked.
    candidates: Vec<String>,
    /// The same, with a name that no pathspec can carry.
    unreadable: Vec<String>,
    /// Folders of submodules that become a file.
    submodules: Vec<String>,
}

/// `changes` holds `:old-mode new-mode old-id new-id status` and a path for each change.
fn in_the_way(root: &Path, changes: &[u8]) -> std::io::Result<Found> {
    const GITLINK: &[u8] = b"160000";
    let mut found = Found::default();
    let mut add = |path: &[u8]| match std::str::from_utf8(path) {
        Ok(path) => found.candidates.push(path.to_owned()),
        Err(_) => found.unreadable.push(String::from_utf8_lossy(path).into_owned()),
    };
    let kind = |path: &[u8]| match std::fs::symlink_metadata(root.join(native(path))) {
        Ok(details) => Ok(Some(details.is_dir())),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    };
    // Whether a folder is there. Nothing can be below one that is not.
    let mut folders: HashMap<&[u8], bool> = HashMap::new();
    let mut submodules = Vec::new();
    let mut fields = changes.split(|byte| *byte == 0);
    while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
        let mut modes = change.strip_prefix(b":").unwrap_or(change).split(|byte| *byte == b' ');
        let (old, new) = (modes.next().unwrap_or_default(), modes.next().unwrap_or_default());
        if change.ends_with(b"T") {
            if old == GITLINK && kind(path)? == Some(true) {
                submodules.push(String::from_utf8_lossy(path).into_owned());
            }
            continue;
        }
        let mut reachable = true;
        for end in (0..path.len()).filter(|index| path[*index] == b'/') {
            let folder = &path[..end];
            let is_there = match folders.get(folder) {
                Some(is_there) => *is_there,
                None => {
                    let kind = kind(folder)?;
                    if kind == Some(false) {
                        add(folder);
                    }
                    folders.insert(folder, kind == Some(true));
                    kind == Some(true)
                }
            };
            if !is_there {
                reachable = false;
                break;
            }
        }
        // A new submodule leaves a folder that is there alone. What is in it is examined later.
        if reachable && kind(path)?.is_some_and(|is_folder| !is_folder || new != GITLINK) {
            add(path);
        }
    }
    found.submodules = submodules;
    Ok(found)
}
