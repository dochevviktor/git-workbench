//! Removing what a clone left behind when it failed or was cancelled.
//!
//! Git removes what it wrote itself when it can. It cannot when it is killed, and it keeps the
//! clone when only the checkout failed. The caller names the folder it created for the clone; this
//! module makes sure that nothing goes with it that the clone did not write.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;

/// How long the names of a commit may take, and how much they may be.
const LISTING_TIMEOUT_MS: u64 = 60_000;
const LISTING_LIMIT: usize = 64 * 1024 * 1024;

/// What became of the folder of a clone that did not finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leftover {
    /// Git had cleaned up; the folder was empty, or gone.
    Nothing,
    /// The unfinished clone was removed.
    Removed,
    /// The folder stays: it holds a file that is not from the clone, that could not be ruled out,
    /// or it could not be removed.
    Kept,
}

/// Removes `directory`, which the caller created for a clone that did not finish.
///
/// It is removed only when every file in it, besides the `.git` entry the clone made, has the name
/// of a file in the commit that was being checked out. Links are not followed.
pub(crate) async fn remove_unfinished_clone(runner: &dyn GitRun, directory: &Path) -> Leftover {
    match examine(runner, directory).await {
        Ok(Some(true)) => {}
        Ok(None) => return Leftover::Nothing,
        Ok(Some(false)) | Err(_) => return Leftover::Kept,
    }
    if remove_tree(directory).await {
        Leftover::Removed
    } else {
        Leftover::Kept
    }
}

/// Removes a folder a stopped Git made, with everything in it. Whether it is gone.
pub(crate) async fn remove_tree(directory: &Path) -> bool {
    for attempt in 0..3 {
        if attempt > 0 {
            // A stopped helper process of Git may have been writing its last file.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match tokio::fs::remove_dir_all(directory).await {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => {}
        }
    }
    false
}

/// Whether everything in `directory` is from the clone, or `None` when there is nothing. An empty
/// folder is removed at once.
async fn examine(runner: &dyn GitRun, directory: &Path) -> Result<Option<bool>> {
    let details = match tokio::fs::symlink_metadata(directory).await {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !details.is_dir() {
        return Ok(Some(false));
    }
    // This removes an empty folder and nothing else.
    if tokio::fs::remove_dir(directory).await.is_ok() {
        return Ok(None);
    }
    let root = directory.to_owned();
    let files = tokio::task::spawn_blocking(move || list_files(&root))
        .await
        .map_err(|_| Error::internal("The unfinished clone could not be inspected."))??;
    if files.is_empty() {
        return Ok(Some(true));
    }
    // The clone itself is asked. Without its `.git`, Git would take a repository around the folder.
    let listing = runner
        .run(
            &git_args![
                "--git-dir=.git",
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                "--full-tree",
                "HEAD"
            ],
            RunOptions::new(directory)
                .timeout_ms(LISTING_TIMEOUT_MS)
                .max_output_bytes(LISTING_LIMIT),
        )
        .await?;
    let written: HashSet<&[u8]> = listing.stdout.split(|byte| *byte == 0).collect();
    Ok(Some(files.iter().all(|file| written.contains(file.as_slice()))))
}

/// The files below `root` by the names Git gives them, without the `.git` entry directly in it.
/// Everything that is not a directory counts as a file.
fn list_files(root: &Path) -> std::io::Result<Vec<Vec<u8>>> {
    let mut files = Vec::new();
    let mut pending = vec![(root.to_owned(), Vec::new())];
    while let Some((directory, prefix)) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if prefix.is_empty() && name == ".git" {
                continue;
            }
            let mut path: Vec<u8> = prefix.clone();
            path.extend_from_slice(name.as_encoded_bytes());
            if entry.file_type()?.is_dir() {
                path.push(b'/');
                pending.push((entry.path(), path));
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempRepo;

    /// A clone of `source` as a kill leaves it: the repository, but not every file.
    async fn interrupted(source: &TempRepo) -> std::path::PathBuf {
        let copy = source.sibling("copy");
        source
            .git_in(
                source.root.path(),
                &[
                    "clone",
                    "--quiet",
                    source.path.to_str().unwrap(),
                    copy.to_str().unwrap(),
                ],
            )
            .await;
        std::fs::remove_file(copy.join(".git/index")).unwrap();
        std::fs::remove_file(copy.join("file.txt")).unwrap();
        std::fs::write(copy.join("folder/half.txt"), "ha").unwrap();
        copy
    }

    async fn source() -> TempRepo {
        let source = TempRepo::with_commit().await;
        source.commit_file("folder/half.txt", "half\n", "second").await;
        source.commit_file(".gitignore", "ignored\n", "third").await;
        source
    }

    #[tokio::test]
    async fn removes_a_partly_written_clone() {
        let source = source().await;
        let copy = interrupted(&source).await;
        assert_eq!(remove_unfinished_clone(&*source.runner, &copy).await, Leftover::Removed);
        assert!(!copy.exists());
        assert_eq!(remove_unfinished_clone(&*source.runner, &copy).await, Leftover::Nothing);

        std::fs::create_dir(&copy).unwrap();
        assert_eq!(remove_unfinished_clone(&*source.runner, &copy).await, Leftover::Nothing);
        assert!(!copy.exists());
    }

    #[tokio::test]
    async fn keeps_a_folder_with_a_file_the_clone_did_not_write() {
        let source = source().await;
        for name in ["notes.txt", "ignored", "folder/notes.txt", "folder/.git"] {
            let copy = interrupted(&source).await;
            std::fs::write(copy.join(name), "mine\n").unwrap();
            assert_eq!(
                remove_unfinished_clone(&*source.runner, &copy).await,
                Leftover::Kept,
                "{name}"
            );
            assert_eq!(std::fs::read_to_string(copy.join(name)).unwrap(), "mine\n");
            std::fs::remove_dir_all(&copy).unwrap();
        }

        // Without a commit to compare with, nobody knows whose file it is.
        let copy = interrupted(&source).await;
        std::fs::remove_dir_all(copy.join(".git")).unwrap();
        assert_eq!(remove_unfinished_clone(&*source.runner, &copy).await, Leftover::Kept);
        assert_eq!(std::fs::read_to_string(copy.join("folder/half.txt")).unwrap(), "ha");

        // The repository around the folder has a file of that name. It is not the clone.
        let inside = source.path.join("inside");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("file.txt"), "mine\n").unwrap();
        assert_eq!(remove_unfinished_clone(&*source.runner, &inside).await, Leftover::Kept);
        assert_eq!(std::fs::read_to_string(inside.join("file.txt")).unwrap(), "mine\n");
    }
}
