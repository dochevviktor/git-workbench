//! What a committed revision contains: the files it changed, one directory of its tree, and a
//! bounded preview of one file.
//!
//! Every read names the commit by its full object ID and fails with [`RevisionNotFoundError`] when
//! the repository no longer has it. Reads are bounded in time and output, never touch the working
//! tree or the index, and return paths exactly as Git prints them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::file_history::js_trim;
use super::image_diff::{has_image_extension, image_from_bytes, RepositoryImageSide, IMAGE_BYTE_LIMIT};
use super::raw_changes::{parse_raw_changes, RepositoryCommitChange, RevisionNotFoundError};
use super::working_tree::is_revision_path;
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_ecmascript_whitespace, is_object_id, is_repository_id, Validate, Validation};
use crate::text::contract_len;

const REVISION_READ_TIMEOUT_MS: u64 = 15_000;
const REVISION_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const REVISION_ID_OUTPUT_LIMIT: usize = 1_024;
/// Room for a folder with as many entries as can be listed.
const REVISION_TREE_OUTPUT_LIMIT: usize = 128 * 1024 * 1024;

/// The most changed files a [`RepositoryCommitChanges`] carries.
pub const COMMIT_CHANGE_LIMIT: usize = 10_000;
/// The most entries one page of a [`RepositoryRevisionTree`] carries.
pub const REVISION_TREE_ENTRY_LIMIT: u32 = 5_000;
/// The largest offset a tree page can start at.
pub const REVISION_TREE_OFFSET_LIMIT: u32 = 1_000_000;
/// The largest file, in bytes, whose text is returned by [`read_revision_blob`].
pub const REVISION_BLOB_PREVIEW_LIMIT: u64 = 1_048_576;
/// The largest blob size the contract carries.
const MAXIMUM_BLOB_SIZE: u64 = 1_000_000_000_000;
/// The longest name of a tree entry the contract accepts, in code points.
const NAME_LIMIT: usize = 4_096;
/// The longest path the contract accepts, in code points.
const PATH_LIMIT: usize = 32_768;

/// The selected path cannot be read as asked at the selected revision. The message is written for
/// the user; the repository facade recognises this type with [`Error::downcast_ref`] and passes
/// the message on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RevisionPathError(pub String);

impl Default for RevisionPathError {
    fn default() -> Self {
        Self(String::from("The selected revision path is not available."))
    }
}

impl From<RevisionPathError> for Error {
    fn from(error: RevisionPathError) -> Self {
        Error::other(error)
    }
}

fn path_error(message: &str) -> Error {
    RevisionPathError(message.to_owned()).into()
}

/// Which commit to read, and for which open repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRevisionInput {
    /// Echoed in the response; the session ID of the repository (`repo-` and 64 hex digits).
    pub repository_id: String,
    /// The working tree, or the common directory of a bare repository.
    pub cwd: PathBuf,
    /// A full object ID.
    pub commit_id: String,
}

/// Which directory of a commit's tree to list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRevisionTreeInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    pub commit_id: String,
    /// Empty means the root tree. Git paths use forward slashes.
    pub path: String,
    /// The index of the first entry to return; `None` starts at the beginning.
    pub offset: Option<u32>,
}

/// Which file of a commit to preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRevisionBlobInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    pub commit_id: String,
    pub path: String,
}

/// `repositoryCommitChangesRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitChangesRequest {
    pub id: String,
    pub commit_id: String,
}

impl Validate for RepositoryCommitChangesRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.commit_id), "commit id")
    }
}

/// `repositoryCommitChangesSchema`: the files a commit changed against its first parent, or
/// against the empty tree for a root commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitChanges {
    pub repository_id: String,
    pub commit_id: String,
    /// At most [`COMMIT_CHANGE_LIMIT`], in Git's order.
    pub changes: Vec<RepositoryCommitChange>,
    /// True when the commit changed more files than are listed.
    pub truncated: bool,
}

/// `repositoryRevisionTreeRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRevisionTreeRequest {
    pub id: String,
    pub commit_id: String,
    /// Empty for the root tree.
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub offset: Option<u32>,
}

impl Validate for RepositoryRevisionTreeRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.commit_id), "commit id")?;
        check(is_revision_path(&self.path), "revision path")?;
        check(
            self.offset.is_none_or(|offset| offset <= REVISION_TREE_OFFSET_LIMIT),
            "revision tree offset",
        )
    }
}

/// What a tree entry is: a file or link (`blob`), a directory (`tree`) or a submodule (`commit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryRevisionTreeEntryType {
    Blob,
    Tree,
    Commit,
    Unknown,
}

/// `repositoryRevisionTreeEntrySchema`: one entry of a directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRevisionTreeEntry {
    /// The last component of `path`.
    pub name: String,
    /// Relative to the repository root. Bytes that are not UTF-8 are U+FFFD.
    pub path: String,
    #[serde(rename = "type")]
    pub kind: RepositoryRevisionTreeEntryType,
    /// Six octal digits.
    pub mode: String,
    pub object_id: String,
    /// The size of a blob in bytes; `None` for directories and submodules.
    #[serde(deserialize_with = "strict::nullable")]
    pub size: Option<u64>,
}

/// `repositoryRevisionTreeSchema`: one page of one directory of a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRevisionTree {
    pub repository_id: String,
    pub commit_id: String,
    /// The directory listed; empty for the root.
    pub path: String,
    /// At most [`REVISION_TREE_ENTRY_LIMIT`], in Git's order.
    pub entries: Vec<RepositoryRevisionTreeEntry>,
    /// True when the directory has entries after this page.
    pub truncated: bool,
    /// The offset of the next page, when there is one that can still be requested.
    #[serde(default)]
    pub next_offset: Option<u32>,
}

/// `repositoryRevisionBlobRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRevisionBlobRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
}

impl Validate for RepositoryRevisionBlobRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.commit_id), "commit id")?;
        check(!self.path.is_empty() && is_revision_path(&self.path), "blob path")
    }
}

/// How the content of a [`RepositoryRevisionBlob`] is presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryRevisionBlobState {
    Text,
    Binary,
    TooLarge,
}

/// `repositoryRevisionBlobSchema`: a file at a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRevisionBlob {
    pub repository_id: String,
    pub commit_id: String,
    pub path: String,
    pub state: RepositoryRevisionBlobState,
    /// The text of a `text` file, with bytes that are not UTF-8 as U+FFFD; empty otherwise.
    pub content: String,
    /// The size of the file in bytes, whatever its state.
    pub byte_length: u64,
    /// Present when the file has an image extension and is an image, or is binary.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub image: Option<RepositoryImageSide>,
}

fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(REVISION_READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
}

fn check_identity(repository_id: &str, commit_id: &str) -> Result<()> {
    if !is_repository_id(repository_id) {
        return Err(Error::internal("The revision response names an invalid repository."));
    }
    if !is_object_id(commit_id) {
        return Err(Error::internal("The revision response names an invalid commit."));
    }
    Ok(())
}

/// Everything a commit changed against its first parent (or the empty tree), in Git's order. A
/// path that Git lists more than once is reported once, as it was listed first.
async fn all_changes(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<Vec<RepositoryCommitChange>> {
    ensure_commit(runner, cwd, commit_id).await?;
    let result = runner
        .run(
            &git_args![
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--no-ext-diff",
                "--no-textconv",
                "--raw",
                "-r",
                "-M",
                "-C",
                "--diff-merges=first-parent",
                "-z",
                commit_id,
                "--",
            ],
            read_options(cwd, REVISION_READ_OUTPUT_LIMIT),
        )
        .await?;
    let mut seen: HashSet<(String, String)> = HashSet::new();
    Ok(parse_raw_changes(&result.stdout)?
        .into_iter()
        .filter(|change| seen.insert((change.previous_path.clone().unwrap_or_default(), change.path.clone())))
        .collect())
}

/// What a commit did to the file that has `path` in it, matching [`read_commit_changes`], but found
/// however many files the commit changed. `None` when it did not change that file.
pub async fn read_commit_change(
    runner: &dyn GitRun,
    cwd: &Path,
    commit_id: &str,
    path: &str,
) -> Result<Option<RepositoryCommitChange>> {
    // Not asked for this path alone: Git would then report a rename as an addition.
    let changes = all_changes(runner, cwd, commit_id).await?;
    Ok(changes.into_iter().find(|change| change.path == path))
}

/// Reads committed changes against the first parent (or empty tree), matching the commit diff view.
pub async fn read_commit_changes(runner: &dyn GitRun, input: ReadRevisionInput) -> Result<RepositoryCommitChanges> {
    let mut changes = all_changes(runner, &input.cwd, &input.commit_id).await?;
    let truncated = changes.len() > COMMIT_CHANGE_LIMIT;
    changes.truncate(COMMIT_CHANGE_LIMIT);

    check_identity(&input.repository_id, &input.commit_id)?;
    let too_long = |path: &str| contract_len(path) > PATH_LIMIT;
    if changes
        .iter()
        .any(|change| too_long(&change.path) || change.previous_path.as_deref().is_some_and(too_long))
    {
        return Err(Error::internal("Git returned a changed-file path that is too long."));
    }
    Ok(RepositoryCommitChanges {
        repository_id: input.repository_id,
        commit_id: input.commit_id,
        changes,
        truncated,
    })
}

/// Reads one directory of a committed tree. The renderer can request children lazily.
///
/// Fails with [`RevisionPathError`] when the path is not a directory of that commit or the offset
/// is beyond [`REVISION_TREE_OFFSET_LIMIT`]. An offset that is refused costs no Git command.
pub async fn read_revision_tree(runner: &dyn GitRun, input: ReadRevisionTreeInput) -> Result<RepositoryRevisionTree> {
    let offset = input.offset.unwrap_or(0);
    if offset > REVISION_TREE_OFFSET_LIMIT {
        return Err(path_error("The revision tree offset is not valid."));
    }
    ensure_commit(runner, &input.cwd, &input.commit_id).await?;
    let path = normalize_revision_path(&input.path, true)?;
    if !path.is_empty() {
        ensure_tree(runner, &input.cwd, &input.commit_id, path).await?;
    }

    let mut args = git_args!["ls-tree", "-z", "--long"];
    if path.is_empty() {
        args.push(String::from("--full-tree"));
    }
    args.push(input.commit_id.clone());
    args.push(String::from("--"));
    if !path.is_empty() {
        args.push(format!("{path}/"));
    }
    let result = runner
        .run(&args, read_options(&input.cwd, REVISION_TREE_OUTPUT_LIMIT))
        .await?;
    let parsed = parse_tree_entries(&result.stdout)?;
    let (truncated, next_offset) = following_page(offset, parsed.len());
    let entries: Vec<RepositoryRevisionTreeEntry> = parsed
        .into_iter()
        .skip(offset as usize)
        .take(REVISION_TREE_ENTRY_LIMIT as usize)
        .collect();

    check_identity(&input.repository_id, &input.commit_id)?;
    if entries.iter().any(|entry| contract_len(&entry.name) > NAME_LIMIT) {
        return Err(Error::internal("Git returned a revision-tree name that is too long."));
    }
    Ok(RepositoryRevisionTree {
        repository_id: input.repository_id,
        commit_id: input.commit_id,
        path: input.path,
        entries,
        truncated,
        next_offset,
    })
}

/// Whether a folder of `count` entries goes on after the page at `offset`, and where, when that can
/// still be asked for.
fn following_page(offset: u32, count: usize) -> (bool, Option<u32>) {
    let next = offset + REVISION_TREE_ENTRY_LIMIT;
    let truncated = count > next as usize;
    (
        truncated,
        (truncated && next <= REVISION_TREE_OFFSET_LIMIT).then_some(next),
    )
}

/// Returns a bounded text preview for a committed blob; binary and oversized data stay opaque.
///
/// A file with an image extension of at most [`IMAGE_BYTE_LIMIT`] bytes is inspected as an image
/// first. Fails with [`RevisionPathError`] when the path is not a file of that commit: "not
/// available" when the commit has no entry at that path, "not a file" when the entry is a folder.
pub async fn read_revision_blob(runner: &dyn GitRun, input: ReadRevisionBlobInput) -> Result<RepositoryRevisionBlob> {
    ensure_commit(runner, &input.cwd, &input.commit_id).await?;
    let path = normalize_revision_path(&input.path, false)?;
    let object = format!("{}:{path}", input.commit_id);
    let id_options = || read_options(&input.cwd, REVISION_ID_OUTPUT_LIMIT);
    let kind = match runner
        .run(&git_args!["cat-file", "-t", object.as_str()], id_options())
        .await
    {
        Ok(result) => result.text(),
        Err(error) if error.is_git_command() => {
            // Git could not name the kind of object. Whether that is because the commit has no
            // such path is asked of the tree itself, not read from the message of the failure.
            return Err(match tree_entry(runner, &input.cwd, &input.commit_id, path).await? {
                TreeEntry::Absent => RevisionPathError::default().into(),
                TreeEntry::Submodule => path_error("The selected revision path is not a file."),
                TreeEntry::Present => error,
            });
        }
        Err(error) => return Err(error),
    };
    if js_trim(&kind) != "blob" {
        return Err(path_error("The selected revision path is not a file."));
    }

    let size = runner
        .run(&git_args!["cat-file", "-s", object.as_str()], id_options())
        .await?
        .text();
    let byte_length = parse_blob_size(js_trim(&size))?;
    let response = |state: RepositoryRevisionBlobState,
                    content: String,
                    image: Option<RepositoryImageSide>|
     -> Result<RepositoryRevisionBlob> {
        check_identity(&input.repository_id, &input.commit_id)?;
        if !image.as_ref().is_none_or(RepositoryImageSide::satisfies_contract) {
            return Err(Error::internal(
                "The revision response carries an image larger than the contract allows.",
            ));
        }
        Ok(RepositoryRevisionBlob {
            repository_id: input.repository_id.clone(),
            commit_id: input.commit_id.clone(),
            path: path.to_owned(),
            state,
            content,
            byte_length,
            image,
        })
    };
    if has_image_extension(path) && byte_length <= IMAGE_BYTE_LIMIT as u64 {
        let raw = runner
            .run(
                &git_args!["cat-file", "blob", object.as_str()],
                read_options(&input.cwd, IMAGE_BYTE_LIMIT).env("GIT_NO_LAZY_FETCH", "1"),
            )
            .await?;
        let image = image_from_bytes(&raw.stdout, path);
        if image != RepositoryImageSide::Unsupported || raw.stdout.contains(&0) {
            return response(RepositoryRevisionBlobState::Binary, String::new(), Some(image));
        }
    }
    if byte_length > REVISION_BLOB_PREVIEW_LIMIT {
        return response(RepositoryRevisionBlobState::TooLarge, String::new(), None);
    }

    let result = runner
        .run(
            &git_args!["cat-file", "blob", object.as_str()],
            read_options(&input.cwd, REVISION_BLOB_PREVIEW_LIMIT as usize),
        )
        .await?;
    if result.stdout.contains(&0) {
        response(RepositoryRevisionBlobState::Binary, String::new(), None)
    } else {
        response(RepositoryRevisionBlobState::Text, result.text(), None)
    }
}

/// Parses the output of `git ls-tree -z --long`, in Git's order. Empty output is an empty list.
///
/// The input is Git's bytes: records are separated by NUL and each is decoded on its own. A
/// malformed record is an internal error and yields no partial list.
pub fn parse_tree_entries(output: &[u8]) -> Result<Vec<RepositoryRevisionTreeEntry>> {
    let mut entries = Vec::new();
    for record in output.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let record = String::from_utf8_lossy(record);
        let Some((header, path)) = record.split_once('\t') else {
            return Err(Error::internal("Git returned an invalid revision-tree record."));
        };
        let fields = split_whitespace_runs(header);
        let (Some(mode), Some(kind), Some(object_id), Some(size)) =
            (fields.first(), fields.get(1), fields.get(2), fields.get(3))
        else {
            return Err(Error::internal("Git returned invalid revision-tree metadata."));
        };
        if kind.is_empty() || size.is_empty() || !is_mode(mode) || !is_object_id(object_id) || !is_file_path(path) {
            return Err(Error::internal("Git returned invalid revision-tree metadata."));
        }
        entries.push(RepositoryRevisionTreeEntry {
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            path: path.to_owned(),
            kind: match *kind {
                "blob" => RepositoryRevisionTreeEntryType::Blob,
                "tree" => RepositoryRevisionTreeEntryType::Tree,
                "commit" => RepositoryRevisionTreeEntryType::Commit,
                _ => RepositoryRevisionTreeEntryType::Unknown,
            },
            mode: (*mode).to_owned(),
            object_id: (*object_id).to_owned(),
            size: if *size == "-" {
                None
            } else {
                Some(parse_blob_size(size)?)
            },
        });
    }
    Ok(entries)
}

/// Fails with [`RevisionNotFoundError`] unless `commit_id` names a commit of the repository.
pub(crate) async fn ensure_commit(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<()> {
    match runner
        .run(
            &git_args!["cat-file", "-e", format!("{commit_id}^{{commit}}")],
            read_options(cwd, REVISION_ID_OUTPUT_LIMIT),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_git_command() => Err(RevisionNotFoundError.into()),
        Err(error) => Err(error),
    }
}

/// What the tree of a commit holds at one path.
enum TreeEntry {
    Absent,
    /// A submodule: its commit is an object of another repository, so Git cannot name its kind here.
    Submodule,
    Present,
}

/// What the tree of `commit_id` has at exactly `path`.
///
/// The path is taken from the root of the tree, wherever in the repository `cwd` is. A path below
/// a file, or below a folder that does not exist, has no entry. A lookup that itself fails as a
/// Git command proves nothing and counts as an entry, so that the caller keeps the failure it
/// already has.
async fn tree_entry(runner: &dyn GitRun, cwd: &Path, commit_id: &str, path: &str) -> Result<TreeEntry> {
    match runner
        .run(
            &git_args!["ls-tree", "-z", "--full-tree", commit_id, "--", path],
            read_options(cwd, REVISION_READ_OUTPUT_LIMIT),
        )
        .await
    {
        Ok(result) if result.stdout.is_empty() => Ok(TreeEntry::Absent),
        // A record is `<mode> <type> <object>\t<path>`; mode 160000 is a submodule.
        Ok(result) if result.stdout.starts_with(b"160000 ") => Ok(TreeEntry::Submodule),
        Ok(_) => Ok(TreeEntry::Present),
        Err(error) if error.is_git_command() || error.is_output_limit() => Ok(TreeEntry::Present),
        Err(error) => Err(error),
    }
}

async fn ensure_tree(runner: &dyn GitRun, cwd: &Path, commit_id: &str, path: &str) -> Result<()> {
    match runner
        .run(
            &git_args!["cat-file", "-t", format!("{commit_id}:{path}")],
            read_options(cwd, REVISION_ID_OUTPUT_LIMIT),
        )
        .await
    {
        Ok(result) if js_trim(&result.text()) == "tree" => Ok(()),
        Ok(_) => Err(path_error("The selected revision path is not a folder.")),
        Err(error) if error.is_git_command() => Err(RevisionPathError::default().into()),
        Err(error) => Err(error),
    }
}

/// A non-empty relative, normalized path.
fn is_file_path(path: &str) -> bool {
    !path.is_empty() && is_revision_path(path)
}

fn normalize_revision_path(path: &str, allow_root: bool) -> Result<&str> {
    if path.is_empty() && allow_root {
        return Ok("");
    }
    if !is_file_path(path) {
        return Err(path_error("The revision path is not valid."));
    }
    Ok(path)
}

/// Splits at every run of whitespace. Whitespace at either end yields an empty field there.
fn split_whitespace_runs(value: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut rest = value;
    while let Some(index) = rest.find(is_ecmascript_whitespace) {
        fields.push(&rest[..index]);
        rest = rest[index..].trim_start_matches(is_ecmascript_whitespace);
    }
    fields.push(rest);
    fields
}

fn is_mode(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse_blob_size(value: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::internal("Git returned an invalid blob size."));
    }
    // Only a number too large for the bound fails to parse here.
    value
        .parse::<u64>()
        .ok()
        .filter(|size| *size <= MAXIMUM_BLOB_SIZE)
        .ok_or_else(|| Error::internal("Git returned an unsupported blob size."))
}

#[cfg(test)]
mod tests;
