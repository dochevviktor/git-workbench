//! Git's raw change list (`--raw -z`) and the base an amended commit is compared with.
//!
//! Several services ask Git for the same machine-readable list of changed files (a commit's
//! changes, what an amend would contain, the two sides handed to an external diff tool). They all
//! read it here.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::pending_operation::is_javascript_whitespace;
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;

const REVISION_READ_TIMEOUT_MS: u64 = 15_000;
const REVISION_ID_OUTPUT_LIMIT: usize = 1_024;

/// `repositoryCommitChangeStatusSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryCommitChangeStatus {
    Added,
    Copied,
    Deleted,
    Modified,
    Renamed,
    TypeChanged,
    Unmerged,
    Unknown,
}

/// `repositoryCommitChangeSchema`: one changed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryCommitChange {
    pub status: RepositoryCommitChangeStatus,
    /// Relative to the repository root, as Git prints it. Bytes that are not UTF-8 are U+FFFD.
    pub path: String,
    /// Where a renamed or copied file came from.
    pub previous_path: Option<String>,
    /// Percentage, for renames and copies.
    pub similarity: Option<u8>,
    /// Six octal digits. `None` whenever the object ID of that side is `None`.
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    /// `None` when that side does not exist, or when Git has not computed its ID (the working
    /// tree's side of an unstaged change).
    pub old_object_id: Option<String>,
    pub new_object_id: Option<String>,
}

/// The selected revision does not exist in the repository. The facade recognises it with
/// [`Error::downcast_ref`] and turns it into an expected failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The selected revision is not available in this repository.")]
pub struct RevisionNotFoundError;

impl From<RevisionNotFoundError> for Error {
    fn from(error: RevisionNotFoundError) -> Self {
        Error::other(error)
    }
}

/// What an amended commit replaces and is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmendBase {
    pub commit_id: String,
    /// `None` for a root commit, where the comparison uses the repository's empty tree.
    pub parent_id: Option<String>,
    /// The tree-ish an amended commit is compared against.
    pub base: String,
}

/// Resolves what an amended commit would be compared against: `HEAD`'s first parent, or the empty
/// tree for a root commit. `Ok(None)` when `HEAD` has no commit to amend.
///
/// Fails with [`RevisionNotFoundError`] when Git does not report an empty tree, and with the Git
/// error when Git cannot be run or does not finish.
pub async fn resolve_amend_base(runner: &dyn GitRun, cwd: &Path) -> Result<Option<AmendBase>> {
    let Some(commit_id) = optional_revision(runner, cwd, "HEAD").await? else {
        return Ok(None);
    };
    if let Some(parent_id) = optional_revision(runner, cwd, "HEAD^").await? {
        return Ok(Some(AmendBase {
            commit_id,
            base: parent_id.clone(),
            parent_id: Some(parent_id),
        }));
    }

    Ok(Some(AmendBase {
        commit_id,
        parent_id: None,
        base: empty_tree(runner, cwd).await?,
    }))
}

/// The ID of the tree without files, in this repository's hash algorithm.
pub(super) async fn empty_tree(runner: &dyn GitRun, cwd: &Path) -> Result<String> {
    // Without `-w` this only computes the ID.
    let result = runner
        .run(
            &git_args!["hash-object", "-t", "tree", "--stdin"],
            id_options(cwd).stdin(Vec::new()),
        )
        .await?;
    let tree = result.text().trim().to_owned();
    if !is_object_id(&tree) {
        return Err(RevisionNotFoundError.into());
    }
    Ok(tree)
}

pub(super) async fn optional_revision(runner: &dyn GitRun, cwd: &Path, revision: &str) -> Result<Option<String>> {
    let args = git_args!["rev-parse", "--verify", "--quiet", revision];
    match runner.run(&args, id_options(cwd)).await {
        Ok(result) => Ok(Some(result.text().trim().to_owned()).filter(|value| is_object_id(value))),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

fn id_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(REVISION_READ_TIMEOUT_MS)
        .max_output_bytes(REVISION_ID_OUTPUT_LIMIT)
}

/// Parses the output of a `--raw -z` diff with full object IDs, in Git's order and without
/// removing duplicates. Empty output is an empty list.
///
/// The input is Git's bytes: records are separated by NUL and each is decoded on its own, so a path
/// that is not UTF-8 cannot disturb its neighbours. A malformed record is an internal error and
/// yields no partial list. The combined format of a merge (`::`) is malformed here; callers compare
/// a merge with its first parent.
pub fn parse_raw_changes(output: &[u8]) -> Result<Vec<RepositoryCommitChange>> {
    let mut records = output
        .split(|byte| *byte == 0)
        .map(|record| String::from_utf8_lossy(record));
    let mut changes = Vec::new();
    while let Some(record) = records.next() {
        let header = record
            .strip_prefix("\r\n")
            .or_else(|| record.strip_prefix('\n'))
            .unwrap_or(&record);
        if header.is_empty() {
            continue;
        }
        let Some(header) = header.strip_prefix(':') else {
            return Err(Error::internal("Git returned an invalid changed-file record."));
        };
        let fields = split_whitespace_runs(header);
        let [old_mode, new_mode, old_object_id, new_object_id, status_token] = fields[..] else {
            return Err(Error::internal("Git returned an incomplete changed-file record."));
        };
        let code = status_token.chars().next();
        let (Some(code), true) = (
            code,
            is_mode(old_mode) && is_mode(new_mode) && is_object_id(old_object_id) && is_object_id(new_object_id),
        ) else {
            return Err(Error::internal("Git returned invalid changed-file metadata."));
        };

        let rename_or_copy = matches!(code, 'R' | 'C');
        let mut next_path = || records.next().filter(|path| !path.is_empty()).map(String::from);
        let incomplete = || Error::internal("Git returned an incomplete changed-file path.");
        let previous_path = if rename_or_copy {
            Some(next_path().ok_or_else(incomplete)?)
        } else {
            None
        };
        let path = next_path().ok_or_else(incomplete)?;

        let old_exists = !is_zero_id(old_object_id);
        let new_exists = !is_zero_id(new_object_id);
        changes.push(RepositoryCommitChange {
            status: change_status(code),
            path,
            previous_path,
            similarity: if rename_or_copy {
                parse_similarity(&status_token[1..])
            } else {
                None
            },
            old_mode: old_exists.then(|| old_mode.to_owned()),
            new_mode: new_exists.then(|| new_mode.to_owned()),
            old_object_id: old_exists.then(|| old_object_id.to_owned()),
            new_object_id: new_exists.then(|| new_object_id.to_owned()),
        });
    }
    Ok(changes)
}

/// Splits at every run of whitespace. Whitespace at either end yields an empty field there, which
/// makes the record malformed.
fn split_whitespace_runs(value: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut rest = value;
    while let Some(index) = rest.find(is_javascript_whitespace) {
        fields.push(&rest[..index]);
        rest = rest[index..].trim_start_matches(is_javascript_whitespace);
    }
    fields.push(rest);
    fields
}

fn is_mode(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// Git's "no object" ID, for a value already known to be an object ID.
fn is_zero_id(object_id: &str) -> bool {
    object_id.bytes().all(|byte| byte == b'0')
}

/// The letter Git prints for a changed file.
pub(super) fn change_status(code: char) -> RepositoryCommitChangeStatus {
    match code {
        'A' => RepositoryCommitChangeStatus::Added,
        'C' => RepositoryCommitChangeStatus::Copied,
        'D' => RepositoryCommitChangeStatus::Deleted,
        'M' => RepositoryCommitChangeStatus::Modified,
        'R' => RepositoryCommitChangeStatus::Renamed,
        'T' => RepositoryCommitChangeStatus::TypeChanged,
        'U' => RepositoryCommitChangeStatus::Unmerged,
        _ => RepositoryCommitChangeStatus::Unknown,
    }
}

/// The score after the `R` or `C` of a status: one to three digits, at most 100.
fn parse_similarity(score: &str) -> Option<u8> {
    if !(1..=3).contains(&score.len()) || !score.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    score.parse().ok().filter(|value| *value <= 100)
}

#[cfg(test)]
mod tests;
