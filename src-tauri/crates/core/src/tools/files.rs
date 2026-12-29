//! The temporary files external tools are given, and how long they stay.
//!
//! A tool that hands its files to a window that is already open, or goes on in the background,
//! ends at once while it still shows them. Whether one did cannot be seen from outside, so the
//! files of every tool that ran stay until its window closes or the application ends: up to
//! [`KEPT_RUNS`] runs and [`KEPT_BYTES`] bytes, beyond which the oldest go first, copies before
//! merges the user saved.
//!
//! All of them live in one directory per running application, which the application holds locked.
//! One that nobody holds belongs to an application that was killed; the next start removes it.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;

use crate::ipc::OwnerId;

/// What the name of an application's directory begins with.
const PREFIX: &str = "git-workbench-tool-files-";

/// How many ended runs have their files kept.
const KEPT_RUNS: usize = 32;

/// How much the files of ended runs may take together. The newest run is kept whatever its size.
const KEPT_BYTES: u64 = 128 * 1024 * 1024;

/// How many entries of a run's directory are measured; a run with more counts as over the limit.
const MEASURED_ENTRIES: usize = 10_000;

/// The directory of one running application. Dropping it removes it.
struct Root {
    path: PathBuf,
    /// Held for as long as the directory is in use.
    lock: Option<File>,
}

impl Root {
    fn create(base: &Path) -> std::io::Result<Self> {
        loop {
            let path = tempfile::Builder::new().prefix(PREFIX).tempdir_in(base)?.keep();
            // Another application that starts right now can take the new directory for an abandoned
            // one, until it is locked.
            match lock_directory(&path) {
                Ok(Some(lock)) if path.is_dir() => {
                    return Ok(Self { path, lock: Some(lock) });
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    let _ = remove_tree(&path);
                    return Err(error);
                }
            }
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        if cfg!(windows) {
            // A file that is open cannot be removed there.
            self.lock = None;
        }
        let _ = remove_tree(&self.path);
    }
}

/// Locks an application's directory without waiting. `None` when an application holds it.
///
/// The lock is on the directory itself: it needs no file that a cleaner of old temporary files
/// could take away, and systemd's cleaner leaves a locked directory alone.
#[cfg(not(windows))]
fn lock_directory(path: &Path) -> std::io::Result<Option<File>> {
    let directory = File::open(path)?;
    match rustix::fs::flock(&directory, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(directory)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Windows cannot lock a directory: the lock is a file in it that nobody else may open meanwhile.
#[cfg(windows)]
fn lock_directory(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARING_VIOLATION: i32 = 32;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false).share_mode(0);
    match options.open(path.join("in-use")) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the directory entry is a directory of this user.
fn is_own_directory(path: &Path) -> bool {
    let Ok(details) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::uid(&details) != rustix::process::geteuid().as_raw() {
        return false;
    }
    details.is_dir()
}

/// Removes the directories in `base` that applications left behind when they were killed.
fn remove_abandoned(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PREFIX) || !is_own_directory(&entry.path()) {
            continue;
        }
        if let Ok(Some(lock)) = lock_directory(&entry.path()) {
            drop(Root {
                path: entry.path(),
                lock: Some(lock),
            });
        }
    }
}

/// The directory of one run. Dropping it removes it.
pub(super) struct RunDirectory {
    path: PathBuf,
    /// The directory it is in stays at least as long.
    _root: Arc<Root>,
}

impl RunDirectory {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The size of what is in it.
    fn size(&self) -> u64 {
        let (mut folders, mut entries, mut size) = (vec![self.path.clone()], 0, 0_u64);
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                entries += 1;
                if entries > MEASURED_ENTRIES {
                    return u64::MAX;
                }
                match entry.metadata() {
                    Ok(details) if details.is_dir() => folders.push(entry.path()),
                    Ok(details) => size = size.saturating_add(details.len()),
                    Err(_) => {}
                }
            }
        }
        size
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = remove_tree(&self.path);
    }
}

/// The files of a run that has ended.
struct Kept {
    owner_id: OwnerId,
    size: u64,
    /// Whether the user's own work is in it. Such files go last.
    holds_work: bool,
    /// Removed when this is dropped.
    _directory: RunDirectory,
}

#[derive(Default)]
struct State {
    root: Option<Arc<Root>>,
    /// Oldest first.
    kept: VecDeque<Kept>,
    /// Windows that are gone: a run that ends just after its window is not kept.
    closed_owners: HashSet<OwnerId>,
    closed: bool,
}

/// The files of the tools of one application.
pub(super) struct ToolFiles {
    base: PathBuf,
    state: Mutex<State>,
    /// Removals that are under way.
    pending: watch::Sender<usize>,
    looked_for_abandoned: AtomicBool,
}

impl ToolFiles {
    /// `base` is where the application's directory is made: the system's temporary directory.
    pub(super) fn new(base: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            base: base.into(),
            state: Mutex::default(),
            pending: watch::Sender::new(0),
            looked_for_abandoned: AtomicBool::new(false),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `work`, which touches the file system, off the runtime. [`ToolFiles::settled`] waits for it.
    fn in_background(self: &Arc<Self>, work: impl FnOnce(&Self) + Send + 'static) {
        self.pending.send_modify(|count| *count += 1);
        let files = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            work(&files);
            files.pending.send_modify(|count| *count -= 1);
        });
    }

    /// Removes what applications left behind that were killed. Does something once.
    pub(super) fn remove_abandoned(self: &Arc<Self>) {
        if !self.looked_for_abandoned.swap(true, Ordering::Relaxed) {
            self.in_background(|files| remove_abandoned(&files.base));
        }
    }

    /// A new, empty directory that only the user may enter.
    pub(super) fn directory(&self) -> std::io::Result<RunDirectory> {
        let root = {
            let mut state = self.state();
            match &state.root {
                Some(root) => Arc::clone(root),
                None => {
                    let root = Arc::new(Root::create(&self.base)?);
                    if !state.closed {
                        state.root = Some(Arc::clone(&root));
                    }
                    root
                }
            }
        };
        Ok(RunDirectory {
            path: tempfile::Builder::new().prefix("").tempdir_in(&root.path)?.keep(),
            _root: root,
        })
    }

    /// Keeps the files of a run that has ended until its window closes. `holds_work` says that they are
    /// more than copies: they stay when copies must go to make room. Files that must go for these are
    /// removed before this returns.
    pub(super) async fn keep(self: &Arc<Self>, owner_id: OwnerId, directory: RunDirectory, holds_work: bool) {
        let files = Arc::clone(self);
        let kept = tokio::task::spawn_blocking(move || {
            let size = directory.size();
            files.add(Kept {
                owner_id,
                size,
                holds_work,
                _directory: directory,
            })
        });
        // What had to go is dropped, and so removed, by the task above.
        let _ = kept.await;
    }

    fn add(&self, run: Kept) {
        let mut removed = Vec::new();
        let mut state = self.state();
        if state.closed || state.closed_owners.contains(&run.owner_id) {
            removed.push(run);
        } else {
            state.kept.push_back(run);
        }
        loop {
            let total = state.kept.iter().fold(0_u64, |sum, run| sum.saturating_add(run.size));
            if state.kept.len() <= 1 || (state.kept.len() <= KEPT_RUNS && total <= KEPT_BYTES) {
                break;
            }
            // The run that was just added is the last one and stays.
            let older = state.kept.len() - 1;
            let next = state
                .kept
                .iter()
                .take(older)
                .position(|run| !run.holds_work)
                .unwrap_or(0);
            removed.extend(state.kept.remove(next));
        }
        drop(state);
        drop(removed);
    }

    /// The window is gone, and with it the reason to keep the files of its runs.
    pub(super) fn release_owner(self: &Arc<Self>, owner_id: OwnerId) {
        let mut state = self.state();
        state.closed_owners.insert(owner_id);
        let (released, kept) = std::mem::take(&mut state.kept)
            .into_iter()
            .partition::<VecDeque<_>, _>(|run| run.owner_id == owner_id);
        state.kept = kept;
        drop(state);
        if !released.is_empty() {
            self.in_background(move |_| drop(released));
        }
    }

    /// Removes everything. The files of a run that has not ended yet go with its end.
    pub(super) fn close(self: &Arc<Self>) {
        let mut state = self.state();
        state.closed = true;
        let released = (std::mem::take(&mut state.kept), state.root.take());
        drop(state);
        self.in_background(move |_| drop(released));
    }

    /// Completes when every removal that was started has ended.
    pub(super) async fn settled(&self) {
        let mut pending = self.pending.subscribe();
        let _ = pending.wait_for(|count| *count == 0).await;
    }
}

/// Removes a directory with everything in it. That it is not there is no failure.
///
/// A tool can leave a folder behind that may not be written, which keeps what is in it from being
/// removed. The folders belong to the user, so they are opened and the removal is tried again.
pub(super) fn remove_tree(directory: &Path) -> std::io::Result<()> {
    let removed = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    if removed(std::fs::remove_dir_all(directory)).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    open_folders(directory);
    removed(std::fs::remove_dir_all(directory))
}

/// Gives the user every permission on `directory` and the folders below it. Links are not followed.
#[cfg(unix)]
fn open_folders(directory: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut folders = vec![directory.to_owned()];
    while let Some(folder) = folders.pop() {
        let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run of the window with one file of `size` bytes, which takes no space on the disk.
    fn run(files: &ToolFiles, size: u64) -> (RunDirectory, PathBuf) {
        let directory = files.directory().unwrap();
        let path = directory.path().join("file");
        File::create(&path).unwrap().set_len(size).unwrap();
        (directory, path)
    }

    fn roots(base: &Path) -> usize {
        std::fs::read_dir(base).unwrap().count()
    }

    #[tokio::test]
    async fn the_files_of_a_run_stay_until_its_window_or_the_application_closes() {
        let base = tempfile::tempdir().unwrap();
        let files = ToolFiles::new(base.path());
        assert_eq!(roots(base.path()), 0, "nothing is created before it is needed");
        let mut paths = Vec::new();
        for owner_id in [1, 2, 1, 3] {
            let (directory, path) = run(&files, 10);
            files.keep(owner_id, directory, false).await;
            paths.push(path);
        }
        let exist = |paths: &[PathBuf]| paths.iter().map(|path| path.exists()).collect::<Vec<_>>();
        assert_eq!(exist(&paths), [true; 4]);
        assert_eq!(roots(base.path()), 1);
        files.release_owner(1);
        files.settled().await;
        assert_eq!(exist(&paths), [false, true, false, true]);
        // A run that ended just after its window had closed, and one that is dropped.
        let (late, path) = run(&files, 10);
        files.keep(1, late, false).await;
        assert!(!path.exists());
        let (dropped, path) = run(&files, 10);
        drop(dropped);
        assert!(!path.exists());

        let (open, path) = run(&files, 10);
        files.close();
        files.settled().await;
        assert_eq!(exist(&paths), [false; 4]);
        assert!(path.exists(), "its tool still runs");
        files.keep(2, open, false).await;
        assert_eq!(roots(base.path()), 0);
    }

    #[tokio::test]
    async fn what_is_kept_is_bounded_in_number_and_size_and_the_oldest_goes_first() {
        let base = tempfile::tempdir().unwrap();
        let files = ToolFiles::new(base.path());
        let mut paths = Vec::new();
        for _ in 0..KEPT_RUNS + 3 {
            let (directory, path) = run(&files, 1);
            files.keep(1, directory, false).await;
            paths.push(path);
        }
        let first = paths.iter().position(|path| path.exists());
        assert_eq!(first, Some(3));
        assert_eq!(paths.iter().filter(|path| path.exists()).count(), KEPT_RUNS);

        let (half, half_path) = run(&files, KEPT_BYTES / 2);
        files.keep(1, half, false).await;
        let (rest, rest_path) = run(&files, KEPT_BYTES / 2 - 5);
        files.keep(1, rest, false).await;
        assert!(half_path.exists() && rest_path.exists());
        assert_eq!(paths.iter().filter(|path| path.exists()).count(), 5);
        let (large, large_path) = run(&files, KEPT_BYTES * 2);
        files.keep(1, large, false).await;
        assert!(large_path.exists() && !rest_path.exists());

        // A merge the user saved outlives copies that are newer.
        let (merge, merge_path) = run(&files, 1);
        files.keep(1, merge, true).await;
        for _ in 0..KEPT_RUNS * 2 {
            let (directory, _) = run(&files, 1);
            files.keep(1, directory, false).await;
        }
        assert!(merge_path.exists());
        assert_eq!(files.state().kept.len(), KEPT_RUNS);
    }

    #[tokio::test]
    async fn files_of_an_application_that_was_killed_are_removed_and_those_of_a_running_one_are_not() {
        let base = tempfile::tempdir().unwrap();
        let running = ToolFiles::new(base.path());
        let (directory, open) = run(&running, 10);
        let abandoned = base.path().join(format!("{PREFIX}killed"));
        std::fs::create_dir_all(abandoned.join("run").join("LOCAL")).unwrap();
        std::fs::write(abandoned.join("run").join("LOCAL").join("file"), "x").unwrap();
        let foreign = base.path().join("another-program");
        std::fs::create_dir(&foreign).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&foreign, base.path().join(format!("{PREFIX}link"))).unwrap();

        let next = ToolFiles::new(base.path());
        next.remove_abandoned();
        next.settled().await;
        assert!(!abandoned.exists());
        assert!(open.exists() && foreign.exists());
        drop(directory);
    }

    #[test]
    fn a_tree_is_removed_with_folders_that_may_not_be_written() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("run");
        let locked = directory.join("locked").join("deeper");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        std::fs::write(root.path().join("kept"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A link out of the tree is removed, not followed.
            std::os::unix::fs::symlink(root.path(), directory.join("link")).unwrap();
            for (path, mode) in [(&locked, 0o000), (&directory.join("locked"), 0o500)] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        remove_tree(&directory).unwrap();
        assert!(!directory.exists());
        assert!(root.path().join("kept").exists());
        remove_tree(&directory).unwrap();
    }
}
