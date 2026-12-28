//! Compare-and-swap tokens for working-tree changes.
//!
//! A diff, a staging action or a discard is reviewed by the user before it runs. The token issued
//! with the review is recomputed immediately before the mutation; if anything the user saw has
//! changed in between (the status record, or the bytes, type or mode of the files on disk) the
//! tokens differ and the action is refused instead of being applied to different content.

use std::fs::Metadata;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::working_tree::{
    RepositoryWorkingChange, RepositoryWorkingChangeArea, RepositoryWorkingChangeStatus, RepositoryWorkingChangeTarget,
};
use crate::error::{Error, Result};

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum FileKind {
    Missing,
    File,
    Symlink,
    Directory,
    Other,
}

/// One filesystem entry as it takes part in the token. Field order is part of the token.
#[derive(Serialize)]
struct FileSnapshot {
    path: String,
    kind: FileKind,
    /// `st_mode` in octal, file type bits included (`100644`, `120777`, `40755`).
    mode: Option<String>,
    size: Option<u64>,
    /// SHA-256 of a regular file's bytes or of a symbolic link's target.
    content: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetState<'a> {
    area: RepositoryWorkingChangeArea,
    path: &'a str,
    previous_path: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeState<'a> {
    status: RepositoryWorkingChangeStatus,
    status_code: char,
    index_status: char,
    worktree_status: char,
    path: &'a str,
    previous_path: Option<&'a str>,
    similarity: Option<u8>,
    old_mode: Option<&'a str>,
    new_mode: Option<&'a str>,
    old_object_id: Option<&'a str>,
    new_object_id: Option<&'a str>,
}

#[derive(Serialize)]
struct State<'a> {
    target: TargetState<'a>,
    change: ChangeState<'a>,
    files: Vec<FileSnapshot>,
}

/// Creates a compare-and-swap token for one working-tree change.
///
/// Git status gives us the HEAD and index object IDs, but not the worktree blob ID. Hashing the
/// selected filesystem entries here makes binary files, symlinks, mode changes, and text changes
/// participate in the token without putting filesystem access in the renderer.
///
/// `target` names what the user selected and `change` is the status entry it resolved to; a caller
/// that fingerprints a change as its own target passes [`RepositoryWorkingChange::target`]. The
/// entries read are the target's previous path (when it has one) and its path, relative to `cwd`.
/// Symbolic links are never followed and directories (submodules) are not descended into. A missing
/// entry is part of the token, not an error; any other filesystem failure is returned.
///
/// The token is 64 lower-case hexadecimal digits (`repositoryDiffSnapshotSchema`).
pub async fn create_working_snapshot(
    cwd: &Path,
    target: &RepositoryWorkingChangeTarget,
    change: &RepositoryWorkingChange,
) -> Result<String> {
    let mut paths: Vec<&str> = Vec::with_capacity(2);
    for path in [target.previous_path.as_deref(), Some(target.path.as_str())]
        .into_iter()
        .flatten()
    {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let files = futures::future::try_join_all(paths.into_iter().map(|path| {
        let absolute = resolve(cwd, path);
        let path = path.to_owned();
        async move {
            tokio::task::spawn_blocking(move || snapshot_file(&absolute, path))
                .await
                .map_err(|_| Error::internal("The working-tree snapshot could not be completed."))?
        }
    }))
    .await?;
    let state = State {
        target: TargetState {
            area: target.area,
            path: &target.path,
            previous_path: target.previous_path.as_deref(),
        },
        change: ChangeState {
            status: change.status,
            status_code: change.status_code,
            index_status: change.index_status,
            worktree_status: change.worktree_status,
            path: &change.path,
            previous_path: change.previous_path.as_deref(),
            similarity: change.similarity,
            old_mode: change.old_mode.as_deref(),
            new_mode: change.new_mode.as_deref(),
            old_object_id: change.old_object_id.as_deref(),
            new_object_id: change.new_object_id.as_deref(),
        },
        files,
    };
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&state)?)))
}

/// Joins a repository-relative path onto the working tree lexically: `.` and `..` components and
/// trailing separators are resolved in the text, never through the filesystem, so the final
/// component is examined itself even when it is a symbolic link to a directory.
fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in cwd.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

fn snapshot_file(absolute: &Path, path: String) -> Result<FileSnapshot> {
    match read_snapshot(absolute) {
        Ok((kind, details, content)) => Ok(FileSnapshot {
            path,
            kind,
            mode: Some(format!("{:o}", mode(&details))),
            size: Some(details.len()),
            content,
        }),
        // A path below something that is not a folder (the folder of a deleted file was replaced by
        // a file) does not exist either. Failing here would fail the whole diff of that deleted file.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(FileSnapshot {
                path,
                kind: FileKind::Missing,
                mode: None,
                size: None,
                content: None,
            })
        }
        Err(error) => Err(error.into()),
    }
}

fn read_snapshot(absolute: &Path) -> std::io::Result<(FileKind, Metadata, Option<String>)> {
    let details = std::fs::symlink_metadata(absolute)?;
    let file_type = details.file_type();
    if file_type.is_symlink() {
        let link = std::fs::read_link(absolute)?;
        let content = hex::encode(Sha256::digest(link.to_string_lossy().as_bytes()));
        return Ok((FileKind::Symlink, details, Some(content)));
    }
    if !file_type.is_file() {
        let kind = if file_type.is_dir() {
            FileKind::Directory
        } else {
            FileKind::Other
        };
        return Ok((kind, details, None));
    }

    let mut hash = Sha256::new();
    let mut file = std::fs::File::open(absolute)?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hash.update(&buffer[..read]);
    }
    Ok((FileKind::File, details, Some(hex::encode(hash.finalize()))))
}

#[cfg(unix)]
fn mode(details: &Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(details)
}

/// Windows has no mode bits. The value has the shape Node reports there: the file type, and read
/// or read-write permission for everyone depending on the read-only attribute.
#[cfg(not(unix))]
fn mode(details: &Metadata) -> u32 {
    let file_type = details.file_type();
    let kind = if file_type.is_symlink() {
        0o120000
    } else if file_type.is_dir() {
        0o040000
    } else {
        0o100000
    };
    kind | if details.permissions().readonly() { 0o444 } else { 0o666 }
}

#[cfg(test)]
mod tests;
