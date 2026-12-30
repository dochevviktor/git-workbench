//! Filesystem checks behind the removal of a linked worktree or a submodule's working directory.
//!
//! Removing either one deletes files Git does not track. The user reviews that scope first, and
//! these checks make sure the review still describes what is on disk when the removal runs, and
//! that the scope does not hide a repository of its own.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf, MAIN_SEPARATOR, MAIN_SEPARATOR_STR};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::is_missing;
use crate::error::{Error, Result};

/// The most filesystem entries a fingerprint covers before the scope is refused as unreviewable.
const FINGERPRINT_ENTRY_LIMIT: usize = 10_000;

const TOO_LARGE: &str = "The worktree is too large to review safely for removal.";

/// A reviewed destructive scope expires when files change, even if Git's path count is unchanged.
///
/// Returns a SHA-256 over `paths` (relative to `cwd`, as Git prints them) and everything below
/// those that are directories: each entry's name, identity, mode, size and modification and change
/// times, or the fact that it is missing. Symbolic links are recorded, never followed, and `.git`
/// entries inside a listed directory are left out, so Git's own bookkeeping does not invalidate a
/// review. The same paths in any order, with or without duplicates, give the same fingerprint.
/// A path that was not valid UTF-8 stands for every entry it may have been.
///
/// Fails when a path leads outside `cwd`, when the scope holds more than 10,000 entries, and on
/// any filesystem error other than a missing entry.
pub async fn topology_path_fingerprint<P: AsRef<str>>(cwd: &Path, paths: &[P]) -> Result<String> {
    let cwd = cwd.to_owned();
    let paths: Vec<String> = paths.iter().map(|path| path.as_ref().to_owned()).collect();
    tokio::task::spawn_blocking(move || fingerprint(&cwd, paths))
        .await
        .map_err(|_| Error::internal("The worktree paths could not be inspected."))?
}

fn fingerprint(cwd: &Path, mut paths: Vec<String>) -> Result<String> {
    let mut hash = Sha256::new();
    paths.sort_by(|left, right| compare_utf16(left, right));
    paths.dedup();
    // Each entry with the path it is recorded under, which is text also when its name is not.
    let mut queue: Vec<(String, PathBuf)> = Vec::with_capacity(paths.len());
    let mut names = NamesOnDisk::default();
    for path in paths {
        let Some(target) = join_within(cwd, &path) else {
            return Err(Error::internal("Invalid worktree path."));
        };
        let found = names.find(cwd, &target)?;
        if found.is_empty() {
            queue.push((path, target));
        } else {
            queue.extend(found.into_iter().map(|target| (path.clone(), target)));
        }
    }
    let mut visited: HashSet<(String, PathBuf)> = HashSet::new();
    let mut index = 0;
    while index < queue.len() {
        let (path, target) = queue[index].clone();
        index += 1;
        if visited.contains(&(path.clone(), target.clone())) {
            continue;
        }
        if visited.len() >= FINGERPRINT_ENTRY_LIMIT {
            return Err(Error::internal(TOO_LARGE));
        }
        visited.insert((path.clone(), target.clone()));
        let info = match std::fs::symlink_metadata(&target) {
            Ok(info) => info,
            Err(error) if is_missing(&error) => {
                hash.update(format!("{path}\0missing\0"));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        hash.update(format!("{path}\0{}\0", identity(&info)));
        if info.is_dir() {
            let mut names = match read_names(&target) {
                Ok(names) => names,
                Err(error) if is_missing(&error) => {
                    hash.update(format!("{path}\0missing\0"));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if names.len() + visited.len() > FINGERPRINT_ENTRY_LIMIT {
                return Err(Error::internal(TOO_LARGE));
            }
            names.retain(|name| name != ".git");
            let mut entries: Vec<(String, OsString)> = names
                .into_iter()
                .map(|name| (name.to_string_lossy().into_owned(), name))
                .collect();
            entries.sort_by(|left, right| compare_utf16(&left.0, &right.0).then_with(|| left.1.cmp(&right.1)));
            queue.extend(
                entries
                    .iter()
                    .map(|(shown, name)| (join_relative(&path, shown), target.join(name))),
            );
        }
    }
    Ok(hex::encode(hash.finalize()))
}

/// The order of JavaScript's default `sort()`: by UTF-16 code units. It differs from Rust's
/// string order only between supplementary characters and U+E000..U+FFFF.
fn compare_utf16(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn read_names(directory: &Path) -> std::io::Result<Vec<OsString>> {
    std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// Finds the files behind paths that came from Git as text.
///
/// A name that is not valid UTF-8 has lost its bytes in the text: U+FFFD stands in their place, and
/// nothing has that name. The entries whose names read the same are the ones it may have been. A
/// directory is listed once, however many such paths lead through it.
#[derive(Default)]
pub(super) struct NamesOnDisk {
    listed: HashMap<PathBuf, HashMap<String, Vec<OsString>>>,
}

impl NamesOnDisk {
    /// The entries that `target`, a path below `cwd`, may have been. Empty when there is none, and
    /// for a path that lost nothing.
    pub(super) fn find(&mut self, cwd: &Path, target: &Path) -> std::io::Result<Vec<PathBuf>> {
        let Ok(relative) = target.strip_prefix(cwd) else {
            return Ok(Vec::new());
        };
        if !relative.to_string_lossy().contains(char::REPLACEMENT_CHARACTER) {
            return Ok(Vec::new());
        }
        let mut found = vec![cwd.to_owned()];
        for component in relative.components() {
            let name = component.as_os_str().to_string_lossy();
            if !name.contains(char::REPLACEMENT_CHARACTER) {
                found.iter_mut().for_each(|path| path.push(component));
                continue;
            }
            let mut next = Vec::new();
            for directory in found {
                let names = self.list(&directory)?.get(name.as_ref());
                next.extend(names.into_iter().flatten().map(|name| directory.join(name)));
            }
            found = next;
        }
        Ok(found)
    }

    fn list(&mut self, directory: &Path) -> std::io::Result<&HashMap<String, Vec<OsString>>> {
        if !self.listed.contains_key(directory) {
            let mut names: HashMap<String, Vec<OsString>> = HashMap::new();
            let entries = match read_names(directory) {
                Ok(entries) => entries,
                Err(error) if is_missing(&error) => Vec::new(),
                Err(error) => return Err(error),
            };
            for name in entries {
                let shown = name.to_string_lossy();
                if shown.contains(char::REPLACEMENT_CHARACTER) {
                    names.entry(shown.into_owned()).or_default().push(name);
                }
            }
            names.values_mut().for_each(|names| names.sort());
            self.listed.insert(directory.to_owned(), names);
        }
        Ok(&self.listed[directory])
    }
}

/// The components of a path after resolving `.`, `..` and repeated separators in the text alone.
/// With `allow_above_root`, leading `..` components that cannot be resolved are kept.
fn lexical_segments(path: &str, allow_above_root: bool) -> Vec<&str> {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split(std::path::is_separator) {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|last| *last != "..") {
                    segments.pop();
                } else if allow_above_root {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    segments
}

fn ends_with_separator(path: &str) -> bool {
    path.chars().next_back().is_some_and(std::path::is_separator)
}

/// `cwd` joined with `path`, or `None` unless the result is strictly inside `cwd`. The join is
/// lexical; a trailing separator is kept, so a directory named with one is examined as a directory.
fn join_within(cwd: &Path, path: &str) -> Option<PathBuf> {
    let cwd_text = cwd.to_string_lossy();
    let joined = if path.is_empty() {
        cwd_text.to_string()
    } else {
        format!("{cwd_text}{MAIN_SEPARATOR}{path}")
    };
    let root = lexical_segments(&cwd_text, false);
    let target = lexical_segments(&joined, false);
    if target.len() <= root.len() || target[..root.len()] != root[..] {
        return None;
    }
    let mut resolved = cwd.to_owned();
    for segment in &target[root.len()..] {
        // A component with a drive or stream separator would replace the path instead of
        // extending it. Git cannot check out such a name on Windows.
        if cfg!(windows) && segment.contains(':') {
            return None;
        }
        resolved.push(segment);
    }
    if ends_with_separator(path) {
        resolved.push("");
    }
    Some(resolved)
}

/// A directory's path joined with the name of one of its entries, normalized in the text alone.
fn join_relative(path: &str, name: &str) -> String {
    let joined = format!("{path}{MAIN_SEPARATOR}{name}");
    let absolute = joined.starts_with(std::path::is_separator);
    let segments = lexical_segments(&joined, !absolute).join(MAIN_SEPARATOR_STR);
    match (absolute, segments.is_empty()) {
        (true, _) => format!("{MAIN_SEPARATOR}{segments}"),
        (false, true) => ".".to_owned(),
        (false, false) => segments,
    }
}

/// `device:inode:mode:size:mtime:ctime`, times in nanoseconds since the Unix epoch.
#[cfg(unix)]
fn identity(info: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let nanoseconds = |seconds: i64, fraction: i64| i128::from(seconds) * 1_000_000_000 + i128::from(fraction);
    format!(
        "{}:{}:{}:{}:{}:{}",
        info.dev(),
        info.ino(),
        info.mode(),
        info.size(),
        nanoseconds(info.mtime(), info.mtime_nsec()),
        nanoseconds(info.ctime(), info.ctime_nsec()),
    )
}

/// Windows exposes neither a volume and file index nor a change time through the standard
/// library, so the fingerprint there rests on the type, size, and write and creation times.
#[cfg(windows)]
fn identity(info: &Metadata) -> String {
    use std::os::windows::fs::MetadataExt;
    // FILETIME counts 100 ns intervals from 1601-01-01; the Unix epoch is 11,644,473,600 s later.
    let nanoseconds = |filetime: u64| (i128::from(filetime) - 116_444_736_000_000_000) * 100;
    let file_type = info.file_type();
    let kind: u32 = if file_type.is_symlink() {
        0o120000
    } else if file_type.is_dir() {
        0o040000
    } else {
        0o100000
    };
    let mode = kind | if info.permissions().readonly() { 0o444 } else { 0o666 };
    format!(
        "0:0:{}:{}:{}:{}",
        mode,
        info.file_size(),
        nanoseconds(info.last_write_time()),
        nanoseconds(info.creation_time()),
    )
}

/// How long the search before a removal may take. The removal itself visits every entry too.
pub const REPOSITORY_SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

/// What a search for unrelated repositories came to.
#[derive(Debug)]
pub enum RepositorySearch {
    /// Everything was searched, and there is none.
    Clear,
    /// The directory of the first one met.
    Found(PathBuf),
    /// Not everything was searched, so there may be one.
    Incomplete(SearchObstacle),
}

/// Why a search for unrelated repositories stopped early.
#[derive(Debug)]
pub enum SearchObstacle {
    TimedOut,
    Unreadable { directory: PathBuf, error: std::io::Error },
}

/// Looks for independently initialized repositories hidden inside a reviewed child, which must not be
/// deleted with it.
///
/// Searches `root` and every directory below it for a `.git` entry, file or directory. The one
/// directly in `root` belongs to the reviewed child itself, and so do those directly in a directory
/// listed in `allowed_children` (the nested submodules the review already names; give them as paths
/// built from `root`, as the search builds its own). Any other `.git` is an unrelated repository.
/// One that is there is told from a search that did not finish.
///
/// The search is limited by `timeout` and not by a number of entries: a directory with a large
/// ignored folder, such as the dependencies of a project, can still be removed. The time is
/// checked before each directory. Symbolic links are not followed, and a directory that disappears
/// during the search is skipped. The first directory that cannot be read ends the search.
///
/// The error is only for a search that could not run at all.
pub async fn find_unrelated_repository(
    root: &Path,
    allowed_children: &[PathBuf],
    timeout: Duration,
) -> Result<RepositorySearch> {
    let root = root.to_owned();
    let allowed: HashSet<PathBuf> = allowed_children.iter().cloned().collect();
    tokio::task::spawn_blocking(move || search_until(&root, &allowed, timeout))
        .await
        .map_err(|_| Error::internal("The worktree could not be searched for repositories."))
}

fn search_until(root: &Path, allowed: &HashSet<PathBuf>, timeout: Duration) -> RepositorySearch {
    let started = Instant::now();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        if started.elapsed() >= timeout {
            return RepositorySearch::Incomplete(SearchObstacle::TimedOut);
        }
        match list_directory(&directory, &mut pending) {
            Ok(true) if directory != root && !allowed.contains(&directory) => {
                return RepositorySearch::Found(directory);
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return RepositorySearch::Incomplete(SearchObstacle::Unreadable { directory, error });
            }
        }
    }
    RepositorySearch::Clear
}

/// Adds the directories in `directory` to `pending`, and says whether it has a `.git` entry.
fn list_directory(directory: &Path, pending: &mut Vec<PathBuf>) -> std::io::Result<bool> {
    let mut has_git = false;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            has_git = true;
        } else if entry.file_type()?.is_dir() {
            pending.push(directory.join(name));
        }
    }
    Ok(has_git)
}

#[cfg(test)]
mod tests;
