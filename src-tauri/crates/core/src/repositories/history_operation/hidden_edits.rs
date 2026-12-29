//! Edits that `git status` does not show.
//!
//! `git update-index --assume-unchanged` and `--skip-worktree` make Git ignore the working content
//! of a tracked file. Status, stash and add then pass over an edit in it, so no confirmation
//! mentions it and no Recovery copy contains it, while a command that rewrites the working tree
//! can still replace it. Whatever discards files asks here first.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;
use crate::repositories::staging::shown_path;

mod kept;

pub(in crate::repositories) use kept::{abandoned_edits, keep_edits_from_before, keep_hidden_edits, KeptEdits, Threat};

/// The listing in which the marked files are found has a line for every tracked file.
pub(in crate::repositories) const HIDDEN_LISTING_LIMIT: usize = 64 * 1024 * 1024;

/// A tracked file Git is told to ignore, whose working content is not that of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::repositories) struct HiddenEdit {
    /// The path as `git ls-files -z` prints it, relative to the working tree.
    pub path: String,
    /// The skip-worktree mark is set, alone or together with assume-unchanged. A hard reset leaves
    /// such a file alone when the index entry does not change; with assume-unchanged alone it
    /// replaces the file even then. Git refuses to change the entry of a file with either mark
    /// when the file is not as it was last checked out.
    pub skip_worktree: bool,
}

/// `'a', 'b', 'c' and 2 more`.
pub(in crate::repositories) fn shown_hidden_edits(edits: &[HiddenEdit]) -> String {
    shown_names(edits.iter().map(|edit| edit.path.as_str()))
}

fn shown_names<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> String {
    let count = names.len();
    let mut named = names.take(3).map(shown_path).collect::<Vec<_>>().join(", ");
    if count > 3 {
        named.push_str(&format!(" and {} more", count - 3));
    }
    named
}

struct Marked {
    path: Vec<u8>,
    skip_worktree: bool,
    kind: Kind,
}

impl Marked {
    fn name(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }
}

#[derive(Clone, PartialEq)]
enum Kind {
    File,
    /// The target of a symbolic link, as Git stores it.
    Link(Vec<u8>),
    /// A directory or a special file.
    Other,
}

impl Kind {
    fn of(path: &Path, details: &std::fs::Metadata) -> std::io::Result<Self> {
        Ok(if details.is_file() {
            Self::File
        } else if details.is_symlink() {
            Self::Link(link_bytes(&std::fs::read_link(path)?))
        } else {
            Self::Other
        })
    }
}

/// Finds the edited files among those marked assume-unchanged or skip-worktree.
///
/// `cwd` is the root of the working tree. Reads only. One pass over the index finds the marked
/// files, usually none, and only their content is compared. A missing file is not an edit: it has
/// nothing to lose, and a sparse checkout marks every file it leaves out. A changed mode alone is
/// not reported either.
///
/// Fails when a limit of `options` is hit or a file cannot be read. The caller must then not
/// discard anything.
pub(in crate::repositories) async fn read_hidden_edits(
    runner: &dyn GitRun,
    cwd: &Path,
    options: RunOptions,
) -> Result<Vec<HiddenEdit>> {
    Ok(edited_files(runner, cwd, options)
        .await?
        .into_iter()
        .map(|file| HiddenEdit {
            path: file.name(),
            skip_worktree: file.skip_worktree,
        })
        .collect())
}

async fn edited_files(runner: &dyn GitRun, cwd: &Path, options: RunOptions) -> Result<Vec<Marked>> {
    let listing = runner.run(&git_args!["ls-files", "-v", "-z"], options.clone()).await?;
    let mut marked: Vec<(Vec<u8>, bool)> = Vec::new();
    for record in listing.stdout.split(|byte| *byte == 0) {
        // A lower-case letter is the assume-unchanged mark, `S` in either case skip-worktree.
        if let [tag, b' ', path @ ..] = record {
            let skip_worktree = tag.eq_ignore_ascii_case(&b'S');
            if skip_worktree || tag.is_ascii_lowercase() {
                marked.push((path.to_vec(), skip_worktree));
            }
        }
    }
    if marked.is_empty() {
        return Ok(Vec::new());
    }
    let root = cwd.to_owned();
    let present = tokio::task::spawn_blocking(move || present_files(&root, marked))
        .await
        .map_err(|_| Error::internal("The marked files could not be inspected."))??;
    let differs = differ_from_index(runner, &present, 0, options).await?;
    Ok(present
        .into_iter()
        .zip(differs)
        .filter(|(_, differs)| *differs == Some(true))
        .map(|(file, _)| file)
        .collect())
}

/// Whether the content of each file is another one than that of its index entry at `stage`, which
/// is 0 unless the file is in conflict. `None` when the index has no such entry: the file is not
/// tracked, is or is not in conflict, or is a submodule.
async fn differ_from_index(
    runner: &dyn GitRun,
    present: &[Marked],
    stage: u8,
    options: RunOptions,
) -> Result<Vec<Option<bool>>> {
    if present.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for file in present {
        names.extend([b':', b'0' + stage, b':']);
        names.extend_from_slice(&file.path);
        names.push(0);
    }
    let indexed = lines(
        runner,
        git_args!["cat-file", "--batch-check=%(objectname) %(objecttype)", "-z"],
        options.clone().stdin(names),
        present.len(),
    )
    .await?;

    let mut differs = vec![None; present.len()];
    let mut files = Vec::new();
    for (index, (file, entry)) in present.iter().zip(&indexed).enumerate() {
        // The index entry of a submodule is a commit, usually one this repository does not have.
        let Some(blob) = entry.strip_suffix(" blob").filter(|id| is_object_id(id)) else {
            continue;
        };
        differs[index] = Some(false);
        match &file.kind {
            Kind::File => files.push((index, blob)),
            Kind::Link(target) => {
                let hashed = runner
                    .run(
                        &git_args!["hash-object", "--stdin"],
                        options.clone().stdin(target.clone()),
                    )
                    .await?;
                differs[index] = Some(hashed.line() != blob);
            }
            Kind::Other => differs[index] = Some(true),
        }
    }
    // Git's own view of the content first, with line endings and filters applied. A file that
    // differs there may still hold the stored bytes themselves.
    for filters in [true, false] {
        if files.is_empty() {
            break;
        }
        let mut args = git_args!["hash-object", "--stdin-paths"];
        if !filters {
            args.insert(1, "--no-filters".to_owned());
        }
        let paths: Vec<u8> = files
            .iter()
            .flat_map(|(index, _)| quoted(&present[*index].path))
            .collect();
        let hashes = lines(runner, args, options.clone().stdin(paths), files.len()).await?;
        files = files
            .into_iter()
            .zip(hashes)
            .filter(|((_, blob), hash)| hash != blob)
            .map(|(file, _)| file)
            .collect();
    }
    for (index, _) in files {
        differs[index] = Some(true);
    }
    Ok(differs)
}

/// Runs a command that prints one line for each of `count` inputs.
async fn lines(runner: &dyn GitRun, args: Vec<String>, options: RunOptions, count: usize) -> Result<Vec<String>> {
    let output = runner.run(&args, options).await?.text();
    let lines: Vec<String> = output.lines().map(str::to_owned).collect();
    if lines.len() == count {
        Ok(lines)
    } else {
        Err(Error::internal("Git answered for a different number of files."))
    }
}

/// The files that exist, with what they are.
fn present_files(root: &Path, marked: Vec<(Vec<u8>, bool)>) -> Result<Vec<Marked>> {
    let mut present = Vec::new();
    for (path, skip_worktree) in marked {
        let full = root.join(native(&path));
        let details = match std::fs::symlink_metadata(&full) {
            Ok(details) => details,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue
            }
            Err(error) => return Err(error.into()),
        };
        present.push(Marked {
            path,
            skip_worktree,
            kind: Kind::of(&full, &details)?,
        });
    }
    Ok(present)
}

/// The path that Git prints as these bytes.
#[cfg(unix)]
pub(in crate::repositories) fn native(path: &[u8]) -> PathBuf {
    PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path))
}

#[cfg(unix)]
fn link_bytes(target: &Path) -> Vec<u8> {
    std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()).to_vec()
}

#[cfg(not(unix))]
pub(in crate::repositories) fn native(path: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(path).into_owned())
}

#[cfg(not(unix))]
fn link_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().replace('\\', "/").into_bytes()
}

/// A path as one line for `--stdin-paths`, in Git's own quoting so that any name fits.
fn quoted(path: &[u8]) -> Vec<u8> {
    let mut line = vec![b'"'];
    for &byte in path {
        if matches!(byte, b' '..=b'~') && byte != b'"' && byte != b'\\' {
            line.push(byte);
        } else {
            line.extend_from_slice(format!("\\{byte:03o}").as_bytes());
        }
    }
    line.extend_from_slice(b"\"\n");
    line
}
