//! The exact bytes of files that Git does not store as they are.
//!
//! A stash holds a file as Git stores it: after the conversion of line endings and after the clean
//! filter. Applied again, the file is converted back, which does not always lead to the bytes that
//! were there, for example when a file with CRLF is in a repository that keeps LF. A recovery copy
//! therefore keeps the bytes of such files beside its stash, as a tree with a reference of its own,
//! and writes them back after the stash is applied.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::super::history_operation::HIDDEN_LISTING_LIMIT;
use super::super::staging::{nul_terminated, quoted_path};
use super::super::stash_application::journal_file::{remove_if_present, temporary_sibling};
use super::{options, reference_exists};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;

/// What decides whether Git converts a file.
const ATTRIBUTES: [&str; 6] = ["filter", "text", "crlf", "eol", "ident", "working-tree-encoding"];

/// The reference to the tree with the exact files of the copy `id`.
pub(super) fn exact_files_ref(id: &str) -> String {
    format!("refs/git-workbench/recovery-files/{id}")
}

/// A file whose bytes Git would not give back.
#[derive(Debug)]
struct ExactFile {
    path: String,
    /// The blob Git stores for the file.
    stored: String,
    /// The blob with the bytes on disk.
    exact: String,
}

/// The files of a copy that is about to be made, read before anything takes them away.
#[derive(Debug, Default)]
pub(super) struct ExactFiles(Vec<ExactFile>);

impl ExactFiles {
    /// Finds the files among `paths` that Git would not give back as they are, and stores their
    /// bytes. A folder, a link and a missing file have none.
    pub(super) async fn read(runner: &dyn GitRun, cwd: &Path, paths: &[String]) -> Result<Self> {
        let mut files: Vec<&str> = Vec::new();
        for path in paths {
            let details = tokio::fs::symlink_metadata(cwd.join(path)).await;
            if details.is_ok_and(|details| details.is_file()) {
                files.push(path);
            }
        }
        let files = converted(runner, cwd, files).await?;
        if files.is_empty() {
            return Ok(Self::default());
        }
        let stored = hash(runner, cwd, &["-w"], &files).await?;
        let stored: Vec<(&str, String)> = files.into_iter().zip(stored).collect();
        let mut found = not_given_back(runner, cwd, stored).await?;
        let paths: Vec<&str> = found.iter().map(|file| file.path.as_str()).collect();
        let written = hash(runner, cwd, &["-w", "--no-filters"], &paths).await?;
        // A file that changed in between is not the one the user reviewed, which the caller finds out.
        for (file, exact) in found.iter_mut().zip(written) {
            file.exact = exact;
        }
        Ok(Self(found))
    }

    /// Keeps the files beside the copy `id`, whose stash is `commit_id`.
    pub(super) async fn keep(self, runner: &dyn GitRun, cwd: &Path, id: &str, commit_id: &str) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let stashed = stashed_blobs(runner, cwd, commit_id).await?;
        let kept = self
            .0
            .iter()
            .filter(|file| stashed.get(&file.path) == Some(&file.stored))
            .map(|file| (file.exact.as_str(), file.path.as_str()));
        let index = TemporaryIndex::with(runner, cwd, kept).await?;
        let tree = runner.run(&git_args!["write-tree"], index.options(cwd)).await?.line();
        let args = git_args!["update-ref", exact_files_ref(id), tree];
        runner.run(&args, options(cwd)).await?;
        Ok(())
    }
}

/// Writes the exact files of the copy `id` back after its stash `commit_id` was applied completely.
/// A file that is not what the stash has is somebody's newer work and stays.
pub(super) async fn write_back(runner: &dyn GitRun, cwd: &Path, id: &str, commit_id: &str) -> Result<()> {
    let reference = exact_files_ref(id);
    if !reference_exists(runner, cwd, &reference).await? {
        return Ok(());
    }
    let exact = blobs(runner, cwd, &reference).await?;
    let stashed = stashed_blobs(runner, cwd, commit_id).await?;
    let mut files: Vec<&str> = Vec::new();
    for path in exact.keys() {
        let details = tokio::fs::symlink_metadata(cwd.join(path)).await;
        if details.is_ok_and(|details| details.is_file()) {
            files.push(path);
        }
    }
    let present = hash(runner, cwd, &[], &files).await?;
    for (path, present) in files.into_iter().zip(present) {
        if stashed.get(path) != Some(&present) {
            continue;
        }
        let target = cwd.join(path);
        let args = git_args!["cat-file", "blob", exact[path].as_str()];
        let limits = options(cwd).max_output_bytes(usize::MAX);
        let bytes = runner.run(&args, limits).await?.stdout;
        replace(&target, &bytes).await?;
    }
    Ok(())
}

/// Forgets the exact files of the copy `id`, if it has any.
pub(super) async fn forget(runner: &dyn GitRun, cwd: &Path, id: &str) -> Result<()> {
    let reference = exact_files_ref(id);
    if reference_exists(runner, cwd, &reference).await? {
        runner
            .run(&git_args!["update-ref", "-d", reference], options(cwd))
            .await?;
    }
    Ok(())
}

/// Replaces the contents of a file and keeps its permissions. The file is whole at any moment.
async fn replace(target: &Path, bytes: &[u8]) -> Result<()> {
    let directory = target
        .parent()
        .ok_or_else(|| Error::internal("A recovered file has no folder."))?;
    let permissions = tokio::fs::symlink_metadata(target).await?.permissions();
    let temporary = temporary_sibling(directory, ".git-workbench");
    let result = async {
        tokio::fs::write(&temporary, bytes).await?;
        tokio::fs::set_permissions(&temporary, permissions).await?;
        tokio::fs::rename(&temporary, target).await
    }
    .await;
    if result.is_err() {
        let _ = remove_if_present(&temporary).await;
    }
    Ok(result?)
}

/// The files that Git may convert, by its configuration. Git LFS always gives back what it took, and
/// its files can be too large for a second copy.
async fn converted<'a>(runner: &dyn GitRun, cwd: &Path, files: Vec<&'a str>) -> Result<Vec<&'a str>> {
    if files.is_empty() {
        return Ok(files);
    }
    let automatic = match runner
        .run(&git_args!["config", "--get", "core.autocrlf"], options(cwd))
        .await
    {
        Ok(result) => !matches!(
            result.line().to_ascii_lowercase().as_str(),
            "false" | "no" | "off" | "0" | ""
        ),
        Err(error) if error.is_git_command() => false,
        Err(error) => return Err(error),
    };
    let mut args = git_args!["check-attr", "-z", "--stdin"];
    args.extend(ATTRIBUTES.map(String::from));
    let limits = options(cwd)
        .max_output_bytes(HIDDEN_LISTING_LIMIT)
        .stdin(nul_terminated(&files));
    let output = runner.run(&args, limits).await?.stdout;
    let values: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    // Of each file, every attribute as its path, its name and its value.
    let of_file = values.chunks_exact(3 * ATTRIBUTES.len());
    if of_file.len() != files.len() {
        return Err(Error::internal("Git returned an unexpected number of attributes."));
    }
    let is_converted = |values: &[&[u8]]| {
        let mut values = values.chunks_exact(3).map(|attribute| attribute[2]);
        let filter = values.next().unwrap_or_default();
        let rest: Vec<&[u8]> = values.collect();
        let is_set = |value: &[u8]| value != b"unspecified" && value != b"unset";
        filter != b"lfs"
            && (is_set(filter) || rest.iter().any(|value| is_set(value)) || (automatic && rest[0] != b"unset"))
    };
    Ok(files
        .into_iter()
        .zip(of_file)
        .filter(|(_, values)| is_converted(values))
        .map(|(file, _)| file)
        .collect())
}

/// The blob IDs of files, in their order.
async fn hash(runner: &dyn GitRun, cwd: &Path, flags: &[&str], files: &[&str]) -> Result<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = git_args!["hash-object"];
    args.extend(flags.iter().map(|flag| (*flag).to_owned()));
    args.push("--stdin-paths".to_owned());
    let mut names = String::new();
    for file in files {
        // One line each. Git reads a name in quotes as it prints one.
        names.push_str(&quoted_path(file, false));
        names.push('\n');
    }
    let ids: Vec<String> = runner
        .run(&args, options(cwd).stdin(names))
        .await?
        .text()
        .lines()
        .map(str::to_owned)
        .collect();
    if ids.len() != files.len() || !ids.iter().all(|id| is_object_id(id)) {
        return Err(Error::internal("Git did not return one object ID for each file."));
    }
    Ok(ids)
}

/// The files that Git would check out with other bytes than they have now. Git checks them out into
/// a temporary folder, which takes one command for any number of files.
async fn not_given_back(runner: &dyn GitRun, cwd: &Path, files: Vec<(&str, String)>) -> Result<Vec<ExactFile>> {
    let entries = files.iter().map(|(path, stored)| (stored.as_str(), *path));
    let index = TemporaryIndex::with(runner, cwd, entries).await?;
    let folder = index.directory.path().join("files");
    let prefix = format!("--prefix={}/", folder.display());
    // A filter that cannot restore a file gives nothing back.
    let checked_out = runner
        .run(&git_args!["checkout-index", "--all", prefix], index.options(cwd))
        .await
        .is_ok();
    let mut lost = Vec::new();
    for (path, stored) in files {
        if !checked_out || !same_contents(&cwd.join(path), &folder.join(path)).await {
            lost.push(ExactFile {
                path: path.to_owned(),
                stored,
                exact: String::new(),
            });
        }
    }
    Ok(lost)
}

async fn same_contents(left: &Path, right: &Path) -> bool {
    match tokio::join!(tokio::fs::read(left), tokio::fs::read(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The regular files in a stash by path, new ones included.
async fn stashed_blobs(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<HashMap<String, String>> {
    let mut stashed = blobs(runner, cwd, commit_id).await?;
    let untracked = format!("{commit_id}^3");
    let args = git_args!["rev-parse", "--verify", "--quiet", untracked.as_str()];
    if runner.run(&args, options(cwd)).await.is_ok() {
        stashed.extend(blobs(runner, cwd, &untracked).await?);
    }
    Ok(stashed)
}

async fn blobs(runner: &dyn GitRun, cwd: &Path, tree: &str) -> Result<HashMap<String, String>> {
    let args = git_args!["ls-tree", "-r", "-z", "--full-tree", tree];
    let limits = options(cwd).max_output_bytes(HIDDEN_LISTING_LIMIT);
    let listed = runner.run(&args, limits).await?.text();
    let mut blobs = HashMap::new();
    for entry in listed.split('\0').filter(|entry| entry.starts_with("100")) {
        // <mode> blob <id>\t<path>
        if let Some((details, path)) = entry.split_once('\t') {
            if let Some(id) = details.split(' ').nth(2) {
                blobs.insert(path.to_owned(), id.to_owned());
            }
        }
    }
    Ok(blobs)
}

/// An index apart from the one of the repository, removed with its folder.
struct TemporaryIndex {
    directory: tempfile::TempDir,
    file: PathBuf,
}

impl TemporaryIndex {
    /// With regular files, each given as its blob and its path.
    async fn with<'a>(
        runner: &dyn GitRun,
        cwd: &Path,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("git-workbench-recovery-").tempdir()?;
        let index = Self {
            file: directory.path().join("index"),
            directory,
        };
        let records: Vec<String> = files.map(|(blob, path)| format!("100644 {blob}\t{path}")).collect();
        runner
            .run(
                &git_args!["update-index", "-z", "--index-info"],
                index.options(cwd).stdin(nul_terminated(records)),
            )
            .await?;
        Ok(index)
    }

    fn options(&self, cwd: &Path) -> RunOptions {
        options(cwd).index_file(&self.file)
    }
}
