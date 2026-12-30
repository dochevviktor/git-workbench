//! Files that Git replaces or deletes without a word.
//!
//! A checkout, merge, rebase, cherry-pick, revert and stash application refuse to touch changed
//! and untracked files. But they replace an ignored file where the incoming content has a file of
//! that name, and delete a folder of ignored files where a file goes. Only `git checkout` and a
//! fast-forward can be told not to, with `--no-overwrite-ignore`, so the incoming files are examined
//! before any of these commands.
//!
//! What another program writes between this and the command is not protected.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::history_operation::native;
use super::is_missing;
use super::raw_changes::{empty_tree, optional_revision};
use super::staging::{path_batches, shown_paths};
use super::submodule::{has_entries, read_child_head};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;

/// Makes a checkout or a fast-forward refuse to replace ignored files as well.
pub(crate) const KEEP_IGNORED: &str = "--no-overwrite-ignore";

/// Pathspecs in one command, unless the paths are long. Few files are ever in the way.
const PATHSPECS: usize = 200;
const TIMEOUT_MS: u64 = 120_000;
/// Listings of a whole repository.
const OUTPUT_LIMIT: usize = 256 * 1024 * 1024;

/// What a command is about to write over the files of `HEAD`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Incoming<'a> {
    /// The files become those of this commit: a checkout or a fast-forward.
    Files(&'a str),
    /// This commit is merged.
    Merge(&'a str),
    /// The change between two commits is applied: a cherry-pick, or backwards a revert. A side is
    /// absent when the commit has no parent.
    Change { from: Option<&'a str>, to: Option<&'a str> },
    /// `HEAD` is rebased on this commit, or left alone when it already stands on it.
    Rebase(&'a str),
    /// The commits after this one, or all of them, are applied again, one after the other.
    Replay(Option<&'a str>),
    /// The tracked files of this stash are applied. Git restores its untracked files only where
    /// there is nothing.
    Stash(&'a str),
}

/// Why `what`, such as "the merge", does not start: it would replace files Git ignores. The
/// message names some of them. `None` when no such file is in its way.
///
/// Local changes and untracked files are not looked for: Git itself refuses to touch them.
pub(crate) async fn refuse_overwriting_ignored(
    runner: &dyn GitRun,
    cwd: &Path,
    incoming: Incoming<'_>,
    what: &str,
) -> Result<Option<String>> {
    let files = match ignored_in_the_way(runner, cwd, incoming).await {
        Ok(files) if files.is_empty() => return Ok(None),
        Ok(files) => files,
        Err(error) if error.is_cancelled() => return Err(error),
        // Nothing comes from a commit that is not there, and Git says so itself.
        Err(error) if error.is_git_command() && !is_readable(runner, cwd, incoming).await => return Ok(None),
        Err(_) => {
            return Err(Error::operation_failed(format!(
                "The files Git ignores could not be checked, and {what} could overwrite them, so it was not started."
            )));
        }
    };
    let them = if files.len() == 1 { "it" } else { "them" };
    Ok(Some(format!(
        "Git ignores {} here, and {what} would overwrite {them}, so it was not started. Move or rename {them} \
         first, then try again.",
        shown_paths(&files)
    )))
}

/// The ignored files that `incoming` replaces or deletes.
async fn ignored_in_the_way(runner: &dyn GitRun, cwd: &Path, incoming: Incoming<'_>) -> Result<Vec<String>> {
    match incoming {
        Incoming::Files(commit) => replaced_by(runner, cwd, commit).await,
        Incoming::Merge(commit) => {
            let tree = merged_tree(runner, cwd, commit, None).await?;
            replaced_by(runner, cwd, &tree).await
        }
        // Taking a first commit back only deletes files.
        Incoming::Change { to: None, .. } => Ok(Vec::new()),
        Incoming::Change {
            from: None,
            to: Some(to),
        } => replaced_by(runner, cwd, to).await,
        Incoming::Change {
            from: Some(from),
            to: Some(to),
        } => {
            let tree = merged_tree(runner, cwd, to, Some(from)).await?;
            replaced_by(runner, cwd, &tree).await
        }
        Incoming::Rebase(onto) if stands_on(runner, cwd, onto).await? => Ok(Vec::new()),
        Incoming::Rebase(onto) => replayed_files(runner, cwd, Some(onto)).await,
        Incoming::Replay(onto) => replayed_files(runner, cwd, onto).await,
        Incoming::Stash(stash) => {
            let base = format!("{stash}^1");
            let mut changes = Vec::new();
            for side in [stash.to_owned(), format!("{stash}^2")] {
                let arguments = raw_changes(&["--diff-filter=AMT", &base, &side, "--"]);
                changes.extend(runner.run(&arguments, options(cwd)).await?.stdout);
            }
            unlisted_among(runner, cwd, changes, HashSet::new()).await
        }
    }
}

/// The ignored files that putting `target` in the place of `HEAD` replaces or deletes. A branch
/// without commits has no file yet.
async fn replaced_by(runner: &dyn GitRun, cwd: &Path, target: &str) -> Result<Vec<String>> {
    let found = overwritten_files(runner, cwd, "HEAD", target, Unlisted::Ignored).await;
    let failed = found.as_ref().is_err_and(Error::is_git_command);
    if failed && optional_revision(runner, cwd, "HEAD").await?.is_none() {
        let nothing = empty_tree(runner, cwd).await?;
        return overwritten_files(runner, cwd, &nothing, target, Unlisted::Ignored).await;
    }
    found
}

/// Whether every commit that `incoming` names is in the repository.
async fn is_readable(runner: &dyn GitRun, cwd: &Path, incoming: Incoming<'_>) -> bool {
    let index;
    let named = match incoming {
        Incoming::Files(commit) | Incoming::Merge(commit) | Incoming::Rebase(commit) => [Some(commit), None],
        Incoming::Stash(stash) => {
            index = format!("{stash}^2");
            [Some(stash), Some(index.as_str())]
        }
        Incoming::Change { from, to } => [from, to],
        Incoming::Replay(onto) => [onto, None],
    };
    for commit in named.into_iter().flatten() {
        let arguments = git_args!["cat-file", "-e", format!("{commit}^{{commit}}")];
        if runner.run(&arguments, options(cwd)).await.is_err() {
            return false;
        }
    }
    true
}

/// Whether a rebase on `onto` changes nothing: it is already the base of a history without merges.
async fn stands_on(runner: &dyn GitRun, cwd: &Path, onto: &str) -> Result<bool> {
    let ancestor = git_args!["merge-base", "--is-ancestor", onto, "HEAD"];
    match runner.run(&ancestor, options(cwd)).await {
        Ok(_) => {}
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => return Ok(false),
        Err(error) => return Err(error),
    }
    let merges = git_args!["rev-list", "--merges", "--max-count=1", format!("{onto}..HEAD")];
    Ok(runner.run(&merges, options(cwd)).await?.stdout.is_empty())
}

/// The ignored files in the way of the files of `onto`, and of what any commit after it wrote. A
/// later commit may have deleted such a file again, so `HEAD` does not show it.
async fn replayed_files(runner: &dyn GitRun, cwd: &Path, onto: Option<&str>) -> Result<Vec<String>> {
    if let Some(onto) = onto {
        let files = replaced_by(runner, cwd, onto).await?;
        if !files.is_empty() {
            return Ok(files);
        }
    }
    let range = onto.map_or_else(|| "HEAD".to_owned(), |onto| format!("{onto}..HEAD"));
    let commits = runner.run(&git_args!["rev-list", range], options(cwd)).await?;
    if commits.stdout.is_empty() {
        return Ok(Vec::new());
    }
    let arguments = raw_changes(&["--diff-filter=AMT", "--no-commit-id", "--root", "-m", "--stdin"]);
    let changes = runner.run(&arguments, options(cwd).stdin(commits.text())).await?.stdout;
    // Nearly all of these files are tracked now.
    let tracked = runner.run(&git_args!["ls-files", "-z"], options(cwd)).await?.stdout;
    let tracked = tracked.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect();
    unlisted_among(runner, cwd, changes, tracked).await
}

/// The ignored files where one of the added or changed files of `changes` goes.
async fn unlisted_among(
    runner: &dyn GitRun,
    cwd: &Path,
    changes: Vec<u8>,
    tracked: HashSet<Vec<u8>>,
) -> Result<Vec<String>> {
    let root = cwd.to_owned();
    let found = blocking(move || in_the_way(&root, &changes, &tracked, false)).await?;
    unlisted_files(runner, cwd, found, Unlisted::Ignored).await
}

/// The tree that merging `theirs` into `HEAD` leaves in the working tree, conflicts included. Where
/// Git cannot tell, the tree of `theirs`: it holds every file the merge could add.
async fn merged_tree(runner: &dyn GitRun, cwd: &Path, theirs: &str, base: Option<&str>) -> Result<String> {
    let mut arguments = git_args!["merge-tree", "--write-tree", "--no-messages"];
    arguments.extend(base.map(|base| format!("--merge-base={base}")));
    arguments.extend(git_args!["HEAD", theirs]);
    let output = match runner.run(&arguments, options(cwd)).await {
        Ok(result) => result.text(),
        // The merge that has conflicts prints its tree as well.
        Err(error) => match error.git_command() {
            Some(command) => command.stdout_text(),
            None => return Err(error),
        },
    };
    let tree = output.lines().next().filter(|line| is_object_id(line));
    Ok(tree.unwrap_or(theirs).to_owned())
}

fn options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT)
}

fn raw_changes(arguments: &[&str]) -> Vec<String> {
    let mut all = git_args!["diff-tree", "-r", "-z", "--raw", "--no-renames"];
    all.extend(arguments.iter().map(|&argument| argument.to_owned()));
    all
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> Result<T> {
    Ok(tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)??)
}

/// Which files the index does not have are looked for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Unlisted {
    All,
    Ignored,
}

/// The untracked files that putting `target`, a commit or a tree, in the place of `head` replaces or
/// deletes.
pub(super) async fn overwritten_files(
    runner: &dyn GitRun,
    directory: &Path,
    head: &str,
    target: &str,
    unlisted: Unlisted,
) -> Result<Vec<String>> {
    // Added files, and submodules that became files: Git deletes such a submodule's folder.
    let arguments = raw_changes(&["--diff-filter=AT", head, target, "--"]);
    let changes = runner.run(&arguments, options(directory)).await?;
    let root = directory.to_owned();
    let mut found = blocking(move || in_the_way(&root, &changes.stdout, &HashSet::new(), true)).await?;

    let mut files = Vec::new();
    for path in std::mem::take(&mut found.submodules) {
        let nested = directory.join(native(path.as_bytes()));
        let kept = match read_child_head(runner, &nested).await {
            Ok(Some(_)) if !nested.join(".git").is_dir() => list_unlisted(runner, &nested, &[], Unlisted::All).await?,
            _ if has_entries(&nested).await? => vec![String::new()],
            _ => Vec::new(),
        };
        files.extend(kept.iter().map(|file| match file.as_str() {
            "" => path.clone(),
            file => format!("{path}/{file}"),
        }));
    }
    files.extend(unlisted_files(runner, directory, found, unlisted).await?);
    Ok(files)
}

/// What of `found` the index does not have.
async fn unlisted_files(
    runner: &dyn GitRun,
    directory: &Path,
    found: Found,
    unlisted: Unlisted,
) -> Result<Vec<String>> {
    let mut files = found.unreadable;
    let candidates: Vec<&str> = found.candidates.iter().map(String::as_str).collect();
    for paths in candidates.chunks(PATHSPECS).flat_map(path_batches) {
        files.extend(list_unlisted(runner, directory, paths, unlisted).await?);
        if !files.is_empty() {
            break;
        }
    }
    Ok(files)
}

/// The files at or below `paths`, or all of them, that the index does not have.
async fn list_unlisted(
    runner: &dyn GitRun,
    directory: &Path,
    paths: &[&str],
    unlisted: Unlisted,
) -> Result<Vec<String>> {
    // The names of these systems have no case, so an ignored `CACHE` is where `cache` goes.
    let ignores_case = cfg!(any(windows, target_os = "macos"));
    list_below(runner, directory, paths, unlisted, ignores_case).await
}

async fn list_below(
    runner: &dyn GitRun,
    directory: &Path,
    paths: &[&str],
    unlisted: Unlisted,
    ignores_case: bool,
) -> Result<Vec<String>> {
    let mut arguments = git_args!["ls-files", "--others"];
    if unlisted == Unlisted::Ignored {
        arguments.extend(git_args!["--ignored", "--exclude-standard"]);
    }
    arguments.extend(git_args!["-z", "--"]);
    let magic = if ignores_case { "literal,icase" } else { "literal" };
    // Git takes `A` for `a`, but not `Ä` for `ä`.
    let folded: Vec<String> = if ignores_case && paths.iter().any(|path| !path.is_ascii()) {
        paths.iter().map(|path| path.to_lowercase()).collect()
    } else {
        arguments.extend(paths.iter().map(|path| format!(":(top,{magic}){path}")));
        Vec::new()
    };
    let is_below = |file: &String| {
        let file = file.to_lowercase();
        let mut rests = folded.iter().filter_map(|path| file.strip_prefix(path.as_str()));
        rests.any(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let listed = runner.run(&arguments, options(directory)).await?;
    Ok(listed
        .stdout
        .split(|byte| *byte == 0)
        .map(|path| String::from_utf8_lossy(path).trim_end_matches('/').to_owned())
        .filter(|path| !path.is_empty() && (folded.is_empty() || is_below(path)))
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

/// `changes` holds `:old-mode new-mode old-id new-id status` and a path for each change. Files in
/// `tracked` are left out. With `replaced_submodules` a change of kind means the folder of a
/// submodule; otherwise it is one more file that is written.
fn in_the_way(
    root: &Path,
    changes: &[u8],
    tracked: &HashSet<Vec<u8>>,
    replaced_submodules: bool,
) -> std::io::Result<Found> {
    const GITLINK: &[u8] = b"160000";
    let mut found = Found::default();
    let mut seen = HashSet::new();
    let mut add = |path: &[u8]| {
        if !seen.insert(path.to_vec()) {
            return;
        }
        match std::str::from_utf8(path) {
            Ok(path) => found.candidates.push(path.to_owned()),
            Err(_) => found.unreadable.push(String::from_utf8_lossy(path).into_owned()),
        }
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
        if replaced_submodules && change.ends_with(b"T") {
            if old == GITLINK && kind(path)? == Some(true) {
                submodules.push(String::from_utf8_lossy(path).into_owned());
            }
            continue;
        }
        if tracked.contains(path) {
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

#[cfg(test)]
mod tests;
