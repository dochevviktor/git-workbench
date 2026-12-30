//! Edits Git was told to ignore, kept through a command that resets the working tree.
//!
//! `git rebase --abort`, `git rebase --skip` and a `git merge` that refuses the merge reset hard.
//! That replaces every file marked assume-unchanged, also those the command has nothing to do
//! with, and says nothing about it. Refusing the command would leave the user in the middle of a
//! rebase because of an unrelated file, so it runs: each edited file gets a second name in the Git
//! directory first, and what Git replaced is put back afterwards.
//!
//! A hard reset leaves a file marked skip-worktree alone. A merge, pick or revert that stops because
//! the other side deleted such a file writes the committed version over it, so it is kept then too.
//!
//! Aborting a merge, pick or revert has the same effect on one more kind of file. When the other
//! side deleted a file, Git leaves it in the working tree as it is, with an edit made before, and
//! records the conflict beside it. Any mark of the file is lost then. The abort replaces the file
//! with the committed version.

use std::collections::{BTreeSet, HashSet};
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use super::{differ_from_index, edited_files, native, present_files, shown_names, Kind, Marked, HIDDEN_LISTING_LIMIT};
use crate::error::{Error, GitError, Result};
use crate::git::{CommandResult, GitRun, RunOptions};
use crate::git_args;
use crate::operations::registry::OperationOutcome;

const TIMEOUT_MS: u64 = 60_000;

/// The folder in the Git directory that holds the kept files, before its unique end.
const FOLDER: &str = "git-workbench-kept-edits-";

/// The most folders that are reported. One is left for each time the application was killed at the
/// wrong moment.
const ABANDONED_LIMIT: usize = 100;

/// The folders of the operations that run now, which will put their files back themselves.
static IN_USE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn in_use() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    IN_USE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks a folder as in use while it exists.
struct InUse(PathBuf);

impl InUse {
    fn mark(folder: &Path) -> Self {
        in_use().insert(folder.to_owned());
        Self(folder.to_owned())
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        in_use().remove(&self.0);
    }
}

/// The folders in `git_dir` with kept files that nobody will put back any more: the application was
/// killed in the middle, or it could not put them back. A folder without a file is not reported.
pub(in crate::repositories) async fn abandoned_edits(git_dir: &Path) -> Vec<String> {
    let git_dir = git_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&git_dir) else {
            return Vec::new();
        };
        let mut folders: Vec<PathBuf> = entries
            .filter_map(io::Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(FOLDER))
            .map(|entry| entry.path())
            .filter(|folder| !in_use().contains(folder) && contains_file(folder))
            .take(ABANDONED_LIMIT)
            .collect();
        folders.sort();
        folders
            .into_iter()
            .map(|folder| folder.to_string_lossy().into_owned())
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Whether there is anything but folders in `folder`.
fn contains_file(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| {
        entries.filter_map(io::Result::ok).any(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| !kind.is_dir() || contains_file(&entry.path()))
        })
    })
}

/// What Git does to the working tree besides its real work.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::repositories) enum Threat {
    /// It may reset hard.
    Reset,
    /// It may also stop at a file that the other side deleted, and check that file out again.
    Merge,
}

/// Keeps the edited files that Git could replace without a word. `cwd` is the root of the working
/// tree.
///
/// Fails with `OPERATION_FAILED`, and nothing changed, when the files cannot be checked or kept, or
/// when a folder stands in the place of one. The command must then not run.
pub(in crate::repositories) async fn keep_hidden_edits(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    threat: Threat,
) -> Result<KeptEdits> {
    let mut edits = edited_files(runner, cwd, options(cwd)).await.map_err(|_| {
        Error::operation_failed(
            "The files Git is set to ignore changes to could not be checked for edits, so nothing was done.",
        )
    })?;
    edits.retain(|edit| threat == Threat::Merge || !edit.skip_worktree);
    let replaced: Vec<String> = edits
        .iter()
        .filter(|edit| edit.kind == Kind::Other)
        .map(Marked::name)
        .collect();
    if !replaced.is_empty() {
        return Err(Error::operation_failed(format!(
            "Git is set to ignore changes to {}, where a folder or a special file is now. Git could delete it, so \
             nothing was done. Move it elsewhere first.",
            shown_names(replaced.iter().map(String::as_str))
        )));
    }
    keep(cwd, git_dir, edits, Reason::Ignored).await
}

/// Keeps the edits that Git found in the files of a merge, pick or revert when it stopped there
/// because the other side deleted them. `stopped` is when it stopped, if that is known: a file
/// that was written later holds what the user did about the conflict, which leaving the operation
/// is meant to discard.
///
/// Fails like [`keep_hidden_edits`].
pub(in crate::repositories) async fn keep_edits_from_before(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    stopped: Option<SystemTime>,
) -> Result<KeptEdits> {
    let mut edits = left_in_conflict(runner, cwd).await.map_err(|_| {
        Error::operation_failed("The conflicted files could not be checked for older edits, so nothing was done.")
    })?;
    if let Some(stopped) = stopped {
        edits.retain(|edit| {
            std::fs::symlink_metadata(cwd.join(native(&edit.path)))
                .and_then(|details| details.modified())
                .map_or(true, |modified| modified <= stopped)
        });
    }
    keep(cwd, git_dir, edits, Reason::FromBefore).await
}

/// The conflicted files that only this side has, and whose content is not the one of this side.
async fn left_in_conflict(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<Marked>> {
    let listing = runner
        .run(&git_args!["ls-files", "--unmerged", "-z"], options(cwd))
        .await?;
    let (mut ours, mut theirs) = (Vec::new(), HashSet::new());
    for record in listing.stdout.split(|byte| *byte == 0) {
        // `<mode> <object> <stage>` and the path, separated by a tab.
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = record[tab + 1..].to_vec();
        match record[..tab].last() {
            Some(b'2') => ours.push((path, false)),
            Some(b'3') => {
                theirs.insert(path);
            }
            _ => {}
        }
    }
    ours.retain(|(path, _)| !theirs.contains(path));
    if ours.is_empty() {
        return Ok(Vec::new());
    }
    let root = cwd.to_owned();
    let present = tokio::task::spawn_blocking(move || present_files(&root, ours))
        .await
        .map_err(io::Error::other)??;
    let differs = differ_from_index(runner, &present, 2, options(cwd)).await?;
    Ok(present
        .into_iter()
        .zip(differs)
        .filter(|(file, differs)| *differs == Some(true) && file.kind != Kind::Other)
        .map(|(file, _)| file)
        .collect())
}

async fn keep(cwd: &Path, git_dir: &Path, edits: Vec<Marked>, reason: Reason) -> Result<KeptEdits> {
    let mut kept = KeptEdits {
        root: cwd.to_owned(),
        folder: git_dir.join(format!("{FOLDER}{}", uuid::Uuid::new_v4())),
        files: Vec::new(),
        reason,
        in_use: None,
    };
    if edits.is_empty() {
        return Ok(kept);
    }
    kept.in_use = Some(InUse::mark(&kept.folder));
    let names: Vec<String> = edits.iter().map(Marked::name).collect();
    let names = shown_names(names.iter().map(String::as_str));
    tokio::task::spawn_blocking(move || match kept.keep(edits) {
        Ok(()) => Ok(kept),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&kept.folder);
            Err(error)
        }
    })
    .await
    .ok()
    .and_then(io::Result::ok)
    .ok_or_else(|| {
        Error::operation_failed(match reason {
            Reason::Ignored => format!(
                "Git is set to ignore changes to {names} and could overwrite them. They could not be kept safe, so \
                 nothing was done."
            ),
            Reason::FromBefore => format!(
                "{names} had edits before the operation started, and Git would overwrite them. They could not be kept \
                 safe, so nothing was done."
            ),
        })
    })
}

fn options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(TIMEOUT_MS)
        .max_output_bytes(HIDDEN_LISTING_LIMIT)
}

/// The files kept through one command, none by default. Dropping it without
/// [`KeptEdits::put_back`] leaves them in their folder.
#[derive(Default)]
pub(in crate::repositories) struct KeptEdits {
    root: PathBuf,
    folder: PathBuf,
    files: Vec<Kept>,
    reason: Reason,
    in_use: Option<InUse>,
}

/// Why the user may not know that the files had edits.
#[derive(Clone, Copy, Default)]
enum Reason {
    /// Git was told to ignore them.
    #[default]
    Ignored,
    /// They were made before the operation, which stopped at the file for another reason.
    FromBefore,
}

struct Kept {
    path: Vec<u8>,
    kind: Kind,
    before: Identity,
}

/// What became of the kept files.
#[derive(Default)]
pub(in crate::repositories) struct PutBack {
    /// The files Git had replaced, by name. They hold the user's edits again.
    restored: Vec<String>,
    reason: Reason,
    /// What the user must know about files that could not be put back.
    pub left: Option<String>,
}

impl PutBack {
    /// What to say with a command that failed: Git's own words can name a file in which the user
    /// sees no change.
    pub fn explanation(&self) -> Option<String> {
        let restored = (!self.restored.is_empty()).then(|| {
            let names = shown_names(self.restored.iter().map(String::as_str));
            match self.reason {
                Reason::Ignored => {
                    format!("Git is set to ignore changes to {names}. The edits there were put back.")
                }
                Reason::FromBefore => {
                    format!("The edits in {names} from before the operation were put back.")
                }
            }
        });
        let lines: Vec<String> = restored.into_iter().chain(self.left.clone()).collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// Adds what the user must know to the result of the operation the command was part of.
    pub fn report(self, outcome: &mut OperationOutcome) {
        if let Some(explanation) = self.explanation().filter(|_| !outcome.succeeded) {
            outcome.output = format!("{}\n{explanation}", outcome.output).trim_start().to_owned();
        }
        if let Some(left) = self.left {
            outcome.message = format!("{} {left}", outcome.message);
        }
    }

    /// Adds what the user must know to the output of the command.
    pub fn explain(&self, result: Result<CommandResult>) -> Result<CommandResult> {
        match result {
            Ok(mut result) => {
                if let Some(left) = &self.left {
                    add_line(&mut result.stderr, left);
                }
                Ok(result)
            }
            Err(Error::Git(GitError::Command(mut command))) => {
                if let Some(explanation) = self.explanation() {
                    add_line(&mut command.stderr, &explanation);
                }
                Err(Error::Git(GitError::Command(command)))
            }
            Err(error) => Err(self.left.as_ref().map_or(error, Error::operation_failed)),
        }
    }
}

impl KeptEdits {
    fn keep(&mut self, edits: Vec<Marked>) -> io::Result<()> {
        create_private_folder(&self.folder)?;
        for edit in edits {
            let (source, copy) = (self.root.join(native(&edit.path)), self.folder.join(native(&edit.path)));
            let before = Identity::of(&source, &std::fs::symlink_metadata(&source)?);
            if let Some(parent) = copy.parent() {
                std::fs::create_dir_all(parent)?;
            }
            add_name(&source, &copy, &edit.kind)?;
            self.files.push(Kept {
                path: edit.path,
                kind: edit.kind,
                before,
            });
        }
        Ok(())
    }

    /// Puts back every file that is gone or holds the content Git has stored for it. A file with
    /// any other content was written by something else in the meantime and is left as it is.
    pub async fn put_back(self, runner: &dyn GitRun) -> PutBack {
        if self.files.is_empty() {
            return PutBack::default();
        }
        let Self {
            root,
            folder,
            files,
            reason,
            in_use: _in_use,
        } = self;
        let failed = |folder: &Path| PutBack {
            restored: Vec::new(),
            reason,
            left: Some(left_in(folder, "Edits", reason)),
        };
        // What is where, before anything is changed.
        let inspected = {
            let (root, folder) = (root.clone(), folder.clone());
            tokio::task::spawn_blocking(move || {
                files
                    .into_iter()
                    .map(|file| {
                        let state = file.state(&root, &folder);
                        (file, state)
                    })
                    .collect::<Vec<_>>()
            })
            .await
        };
        let Ok(inspected) = inspected else {
            return failed(&folder);
        };
        let changed = inspected
            .iter()
            .filter(|(_, state)| *state == State::Changed)
            .map(|(file, _)| (file.path.clone(), false))
            .collect();
        let stored = is_stored_content(runner, &root, changed).await;
        let moved = tokio::task::spawn_blocking({
            let folder = folder.clone();
            move || {
                let (mut restored, mut left) = (Vec::new(), Vec::new());
                for (file, state) in inspected {
                    let name = String::from_utf8_lossy(&file.path).into_owned();
                    let back = match state {
                        State::Untouched => continue,
                        State::Missing => true,
                        State::Changed => stored.contains(&file.path),
                        State::Obstructed => false,
                    };
                    if back && file.restore(&root, &folder).is_ok() {
                        restored.push(name);
                    } else {
                        left.push(name);
                    }
                }
                if left.is_empty() {
                    let _ = std::fs::remove_dir_all(&folder);
                }
                (restored, left)
            }
        })
        .await;
        let Ok((restored, left)) = moved else {
            return failed(&folder);
        };
        let left = (!left.is_empty()).then(|| {
            left_in(
                &folder,
                &format!("The edits in {}", shown_names(left.iter().map(String::as_str))),
                reason,
            )
        });
        PutBack { restored, reason, left }
    }
}

fn left_in(folder: &Path, what: &str, reason: Reason) -> String {
    let which = match reason {
        Reason::Ignored => "which Git is set to ignore",
        Reason::FromBefore => "made before the operation",
    };
    format!(
        "{what}, {which}, could not be put back. They are kept in '{}'.",
        folder.display()
    )
}

fn add_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}

/// Which of the files hold exactly what the index has for them, on this side when they are in
/// conflict. Nothing, when that cannot be read.
async fn is_stored_content(runner: &dyn GitRun, root: &Path, changed: Vec<(Vec<u8>, bool)>) -> Vec<Vec<u8>> {
    if changed.is_empty() {
        return Vec::new();
    }
    let folder = root.to_owned();
    let Ok(Ok(present)) = tokio::task::spawn_blocking(move || present_files(&folder, changed)).await else {
        return Vec::new();
    };
    let differs = differ_from_index(runner, &present, 0, options(root))
        .await
        .unwrap_or_default();
    let (mut stored, mut in_conflict) = (Vec::new(), Vec::new());
    for (file, differs) in present.into_iter().zip(differs) {
        match differs {
            Some(false) => stored.push(file.path),
            Some(true) => {}
            None => in_conflict.push(file),
        }
    }
    let differs = differ_from_index(runner, &in_conflict, 2, options(root))
        .await
        .unwrap_or_default();
    let ours = in_conflict.into_iter().zip(differs);
    stored.extend(
        ours.filter(|(_, differs)| *differs == Some(false))
            .map(|(file, _)| file.path),
    );
    stored
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Untouched,
    Changed,
    Missing,
    /// Something that is not a folder is in the way to the file, a symbolic link for example.
    Obstructed,
}

impl Kept {
    fn state(&self, root: &Path, folder: &Path) -> State {
        let path = native(&self.path);
        let mut parent = root.to_owned();
        for part in path.parent().into_iter().flat_map(Path::components) {
            parent.push(part);
            if std::fs::symlink_metadata(&parent).is_ok_and(|details| !details.is_dir()) {
                return State::Obstructed;
            }
        }
        let (target, copy) = (root.join(&path), folder.join(&path));
        match std::fs::symlink_metadata(&target) {
            Ok(now) => {
                let now = Identity::of(&target, &now);
                let same_file = std::fs::symlink_metadata(&copy)
                    .is_ok_and(|details| now.number.is_some() && now.number == file_number(&copy, &details));
                if same_file || now == self.before {
                    State::Untouched
                } else {
                    State::Changed
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::Missing,
            Err(_) => State::Obstructed,
        }
    }

    fn restore(&self, root: &Path, folder: &Path) -> io::Result<()> {
        let path = native(&self.path);
        let (copy, target) = (folder.join(&path), root.join(&path));
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::rename(&copy, &target).is_ok() {
            return Ok(());
        }
        // The Git directory can be on another file system than the working tree.
        match std::fs::remove_file(&target) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        add_name(&copy, &target, &self.kind)
    }
}

/// Gives a file a second name, so that it stays when Git removes the first: Git never writes into
/// an existing file. Where that is not possible, `to` becomes a copy.
fn add_name(from: &Path, to: &Path, kind: &Kind) -> io::Result<()> {
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    match kind {
        Kind::File => std::fs::copy(from, to).map(drop),
        Kind::Link(_) => copy_link(from, to),
        Kind::Other => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// Tells a file from the one Git puts in its place.
#[derive(PartialEq)]
struct Identity {
    number: Option<(u64, u64)>,
    length: u64,
    modified: Option<SystemTime>,
}

impl Identity {
    fn of(path: &Path, details: &Metadata) -> Self {
        Self {
            number: file_number(path, details),
            length: details.len(),
            modified: details.modified().ok(),
        }
    }
}

/// What two names of one file have in common.
#[cfg(unix)]
fn file_number(_: &Path, details: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((details.dev(), details.ino()))
}

#[cfg(windows)]
fn file_number(path: &Path, _: &Metadata) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    let entry = std::fs::OpenOptions::new()
        // Asks about the file without reading it, which another program could have forbidden.
        .access_mode(0)
        // FILE_FLAG_OPEN_REPARSE_POINT and FILE_FLAG_BACKUP_SEMANTICS: a link itself, or a folder.
        .custom_flags(0x0020_0000 | 0x0200_0000)
        .open(path)
        .ok()?;
    let information = winapi_util::file::information(&entry).ok()?;
    Some((information.volume_serial_number(), information.file_index()))
}

#[cfg(not(any(unix, windows)))]
fn file_number(_: &Path, _: &Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
}

#[cfg(not(unix))]
fn copy_link(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn create_private_folder(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

#[cfg(test)]
mod tests;
