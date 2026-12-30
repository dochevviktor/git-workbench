//! What a removal of one worktree would delete.
//!
//! `git status` decides most of it, with ignored files included. Edits in files marked
//! assume-unchanged or skip-worktree are invisible to it and are read separately. The bounds here
//! limit how closely the files are looked at, never whether they are reported: a worktree with
//! more local files than can be listed is dirty, not unknown.

use std::collections::BTreeSet;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{read_options, BLOCKED_PATH_LIMIT};
use crate::dto::{RepositoryWorkingTree, WorkingTreeState};
use crate::git::GitRun;
use crate::repositories::history_operation::read_hidden_edits;
use crate::repositories::topology_paths::{topology_path_fingerprint, NamesOnDisk};
use crate::repositories::working_tree::{is_revision_path, parse_working_tree_status};
use crate::{git_args, Error, Result};

/// The index listing has a line for every tracked file, not only for changed ones, so the limit
/// for a status would shut out large repositories. Usually nothing of it is kept.
const INDEX_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// The most entries one call of `topology_path_fingerprint` accepts, directories included.
const FINGERPRINT_BATCH: usize = 10_000;

/// Files whose identity enters the fingerprint. Later ones count with their name and status only.
const FINGERPRINT_FILE_LIMIT: usize = 100_000;

/// Directories Git reports as one entry whose content enters the fingerprint when a worktree is
/// too large to cover everything. Together with [`FINGERPRINT_BATCH`] this bounds the work.
const FINGERPRINT_DIRECTORY_LIMIT: usize = 10;

const HIDDEN_CHECK_FAILED: &str = "The files Git is told to ignore in this worktree (assume-unchanged or skip-worktree) could not be checked for edits, so it cannot be removed safely. Refresh and try again.";
const NOT_INSPECTED: &str = "The worktree could not be inspected. Refresh before removing it.";

/// The local files of one worktree.
///
/// `fingerprint` covers the status, the hidden edits, and the identity (size, times, mode) of every
/// changed file and of everything in a directory Git reports as one entry. Above 10,000 entries it
/// is coarser: up to 100,000 files Git reports one by one are still covered, the content of the
/// first ten directories of at most 10,000 entries too, and other directories only with their own
/// modification time. When the status itself is too long, it covers the hidden edits alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Inspection {
    pub working_tree: RepositoryWorkingTree,
    /// The first changed paths, hidden edits before the others, without a final slash.
    pub changes: Vec<String>,
    /// How many paths are changed; `None` when that is not known.
    pub total: Option<usize>,
    /// The edits `git status` does not show.
    pub hidden: Vec<String>,
    pub fingerprint: String,
    /// Why a worktree that is not clean or dirty cannot be removed.
    pub problem: &'static str,
}

impl Inspection {
    fn without_state(working_tree: RepositoryWorkingTree, problem: &'static str) -> Self {
        Self {
            working_tree,
            changes: Vec::new(),
            total: None,
            hidden: Vec::new(),
            fingerprint: String::new(),
            problem,
        }
    }

    /// A missing directory or a bare repository.
    pub fn unavailable() -> Self {
        Self::without_state(RepositoryWorkingTree::unavailable(), NOT_INSPECTED)
    }
}

/// Inspects the worktree at `cwd`. One that cannot be read has the state `unknown`.
pub(super) async fn inspect(runner: &dyn GitRun, cwd: &Path) -> Inspection {
    let unknown = |problem| Inspection::without_state(RepositoryWorkingTree::unknown(), problem);
    let (status, hidden) = tokio::join!(
        read_status(runner, cwd),
        read_hidden_edits(runner, cwd, read_options(cwd).max_output_bytes(INDEX_OUTPUT_LIMIT))
    );
    let Ok(status) = status else {
        return unknown(NOT_INSPECTED);
    };
    let Ok(hidden) = hidden else {
        return unknown(HIDDEN_CHECK_FAILED);
    };
    let hidden: Vec<String> = hidden.into_iter().map(|edit| edit.path).collect();
    summarize(cwd, status, hidden)
        .await
        .unwrap_or_else(|_| unknown(NOT_INSPECTED))
}

/// The status output, or `None` when there are more changes than its limit holds. Git's own caches
/// and any file-system monitor are bypassed: this decides what a removal may delete. A directory
/// that an ignore rule matches is one entry.
async fn read_status(runner: &dyn GitRun, cwd: &Path) -> Result<Option<Vec<u8>>> {
    let args = git_args![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "--untracked-files=all",
        "--ignored=matching",
        "-z",
        "--",
    ];
    match runner.run(&args, read_options(cwd)).await {
        Ok(result) => Ok(Some(result.stdout)),
        Err(error) if error.is_output_limit() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn summarize(cwd: &Path, status: Option<Vec<u8>>, hidden: Vec<String>) -> Result<Inspection> {
    let mut hash = Sha256::new();
    let mut paths: BTreeSet<String> = hidden.iter().cloned().collect();
    let complete = status.is_some();
    match &status {
        Some(output) => {
            hash.update(output);
            let records = parse_working_tree_status(output)?;
            paths.extend(records.into_iter().map(|record| record.path));
        }
        None => hash.update("too many changes to list"),
    }
    hash.update(serde_json::to_vec(&hidden)?);
    let paths: Vec<String> = paths.into_iter().collect();
    hash.update(fingerprint_files(cwd, &paths).await?);

    let listed: BTreeSet<&str> = hidden.iter().map(String::as_str).collect();
    let changes = hidden
        .iter()
        .chain(paths.iter().filter(|path| !listed.contains(path.as_str())))
        .map(|path| path.strip_suffix('/').unwrap_or(path))
        .filter(|path| !path.is_empty() && is_revision_path(path))
        .take(BLOCKED_PATH_LIMIT)
        .map(str::to_owned)
        .collect();
    Ok(Inspection {
        working_tree: if complete {
            RepositoryWorkingTree::counted(paths.len())
        } else {
            RepositoryWorkingTree {
                state: WorkingTreeState::Dirty,
                changed_file_count: None,
            }
        },
        changes,
        total: complete.then_some(paths.len()),
        hidden,
        fingerprint: hex::encode(hash.finalize()),
        problem: NOT_INSPECTED,
    })
}

async fn fingerprint_files(cwd: &Path, paths: &[String]) -> Result<String> {
    match topology_path_fingerprint(cwd, paths).await {
        Err(error) if is_too_large(&error) => {}
        result => return result,
    }
    let (directories, files) = split_directories(cwd, paths).await?;
    let mut hash = Sha256::new();
    for batch in files[..files.len().min(FINGERPRINT_FILE_LIMIT)].chunks(FINGERPRINT_BATCH) {
        hash.update(topology_path_fingerprint(cwd, batch).await?);
    }
    for (index, (path, modified)) in directories.iter().enumerate() {
        hash.update(format!("{path}\0{modified:?}\0"));
        if index < FINGERPRINT_DIRECTORY_LIMIT {
            match topology_path_fingerprint(cwd, std::slice::from_ref(path)).await {
                Ok(content) => hash.update(content),
                Err(error) if is_too_large(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(hex::encode(hash.finalize()))
}

/// The one failure of the fingerprint that says nothing about whether the files can be read.
fn is_too_large(error: &Error) -> bool {
    matches!(error, Error::Internal(message) if message == "The worktree is too large to review safely for removal.")
}

type Directory = (String, Option<std::time::SystemTime>);

/// Directories, with their modification times, and everything else. Links are not followed.
async fn split_directories(cwd: &Path, paths: &[String]) -> Result<(Vec<Directory>, Vec<String>)> {
    let (cwd, paths) = (cwd.to_owned(), paths.to_vec());
    tokio::task::spawn_blocking(move || {
        let (mut directories, mut files) = (Vec::new(), Vec::new());
        let mut names = NamesOnDisk::default();
        for path in paths {
            let target = cwd.join(&path);
            let found = names.find(&cwd, &target)?;
            match std::fs::symlink_metadata(found.first().unwrap_or(&target)) {
                Ok(details) if details.is_dir() => directories.push((path, details.modified().ok())),
                _ => files.push(path),
            }
        }
        Ok((directories, files))
    })
    .await
    .map_err(|_| Error::internal("The worktree paths could not be inspected."))?
}
