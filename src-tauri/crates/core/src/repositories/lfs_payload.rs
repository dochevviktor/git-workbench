//! Git LFS pointers and the local object cache they name.
//!
//! A pointer is repository content, so it is untrusted input that selects a file on disk. The
//! object it names is only ever looked up below the repository's LFS storage directory, and the
//! lookup refuses anything that leaves that directory, lexically or through a symbolic link.
//! Nothing here starts Git LFS or contacts a server.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::signing::resolve;
use crate::error::Result;
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::process::canonicalize;

/// A blob larger than this is never a pointer, and Git output for one is bounded by it.
pub(super) const POINTER_LIMIT: usize = 1_024;
/// The largest payload size the contract carries.
pub(super) const MAX_PAYLOAD_SIZE: u64 = 1_000_000_000_000;
const READ_TIMEOUT_MS: u64 = 20_000;
const POINTER_VERSION: &str = "https://git-lfs.github.com/spec/v1";
const OBJECT_ID_PREFIX: &str = "sha256:";

/// `repositoryLfsPointerSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsPointer {
    pub version: String,
    /// `sha256:` and 64 lower-case hexadecimal digits.
    pub oid: String,
    /// Payload size in bytes.
    pub size: u64,
}

/// An object found in the local LFS cache. Its size and content are not verified yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsPayload {
    pub path: PathBuf,
    pub byte_length: u64,
}

/// Reads a pointer file. Anything that is not exactly a version 1 SHA-256 pointer is `None`, so
/// ordinary content is never mistaken for one.
pub fn parse_lfs_pointer(content: &str) -> Option<RepositoryLfsPointer> {
    if content.len() > POINTER_LIMIT {
        return None;
    }
    let body = content.strip_suffix('\n')?;
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in body.split('\n') {
        let (key, value) = line.split_once(' ')?;
        let valid_key = !key.is_empty()
            && key
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'));
        if !valid_key || value.contains([' ', '\r']) || fields.insert(key, value).is_some() {
            return None;
        }
    }
    if fields.get("version") != Some(&POINTER_VERSION) {
        return None;
    }
    let oid = *fields.get("oid")?;
    if !is_object_hex(oid.strip_prefix(OBJECT_ID_PREFIX)?) {
        return None;
    }
    Some(RepositoryLfsPointer {
        version: POINTER_VERSION.to_owned(),
        oid: oid.to_owned(),
        size: parse_payload_size(fields.get("size")?)?,
    })
}

/// A decimal size within the contract's bound. Leading zeros are accepted.
pub(super) fn parse_payload_size(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // Only a number too large for the bound fails to parse here.
    value.parse::<u64>().ok().filter(|size| *size <= MAX_PAYLOAD_SIZE)
}

/// Finds the object a pointer names in the repository's local LFS cache.
///
/// `None` when it is missing, is not a regular file, or lies outside the storage directory once
/// links are resolved. A cancelled or timed out Git command is an error.
pub async fn locate_payload(
    runner: &dyn GitRun,
    cwd: &Path,
    pointer: &RepositoryLfsPointer,
) -> Result<Option<LfsPayload>> {
    let Some(storage_root) = resolve_storage(runner, cwd).await? else {
        return Ok(None);
    };
    let Some(hex) = pointer
        .oid
        .get(OBJECT_ID_PREFIX.len()..)
        .filter(|hex| is_object_hex(hex))
    else {
        return Ok(None);
    };
    let object_path = resolve(&storage_root, &Path::new(&hex[..2]).join(&hex[2..4]).join(hex));
    if !object_path.starts_with(&storage_root) {
        return Ok(None);
    }
    let (Ok(canonical), Ok(canonical_storage)) = (canonicalize(&object_path).await, canonicalize(&storage_root).await)
    else {
        return Ok(None);
    };
    if !inside(&canonical_storage, &canonical) {
        return Ok(None);
    }
    // The object itself must not be a link, even one that stays inside the storage directory.
    match tokio::fs::symlink_metadata(&object_path).await {
        Ok(details) if details.is_file() => Ok(Some(LfsPayload {
            path: object_path,
            byte_length: details.len(),
        })),
        _ => Ok(None),
    }
}

/// The directory that holds the objects. Always absolute and lexically normal.
///
/// This is the rule of Git LFS. The storage directory is `lfs` in the common Git directory, which
/// linked worktrees share, with the links on the way there resolved. A configured `lfs.storage`
/// replaces it: the value is taken literally (no `~` expansion, spaces kept), a relative one starts
/// at the same Git directory, and `.` and `..` are applied to the text of the path.
pub(super) async fn resolve_storage(runner: &dyn GitRun, cwd: &Path) -> Result<Option<PathBuf>> {
    // Only the line ending Git adds is removed: the value itself may start or end with a space.
    let configured = optional_output(runner, cwd, git_args!["config", "--get", "lfs.storage"]).await?;
    let storage = Path::new(configured.as_deref().unwrap_or("lfs"));
    if storage.is_absolute() {
        return Ok(Some(resolve(cwd, storage).join("objects")));
    }
    let common = optional_output(runner, cwd, git_args!["rev-parse", "--git-common-dir"]).await?;
    let Some(common) = common else {
        return Ok(None);
    };
    Ok(canonicalize(resolve(cwd, Path::new(&common)))
        .await
        .ok()
        .map(|directory| resolve(&directory, storage).join("objects")))
}

/// The line a command prints; `None` when it is empty or Git refuses the command.
async fn optional_output(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Option<String>> {
    match runner.run(&args, read_options(cwd, 4_096)).await {
        Ok(output) => Ok(Some(output.line()).filter(|line| !line.is_empty())),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Options of a bounded local read that must never fetch missing objects from a promisor remote.
pub(super) fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
        .env("GIT_NO_LAZY_FETCH", "1")
}

/// Whether `path` is `root` or lies below it. Both must be absolute and normalized already.
pub(super) fn inside(root: &Path, path: &Path) -> bool {
    let mut rest = path.components();
    root.components()
        .all(|expected| rest.next().is_some_and(|actual| same_component(expected, actual)))
}

/// Windows file names are compared without regard to case.
fn same_component(left: Component<'_>, right: Component<'_>) -> bool {
    if cfg!(windows) {
        let folded = |component: Component<'_>| component.as_os_str().to_string_lossy().to_lowercase();
        folded(left) == folded(right)
    } else {
        left == right
    }
}

fn is_object_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests;
