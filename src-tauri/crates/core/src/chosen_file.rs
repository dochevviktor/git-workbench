//! Writing a file where the user chose, in a save dialog.

use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Puts `bytes` at `destination`, all of them or none: they are written beside it and the finished
/// file is moved into place. Whatever fails, `destination` is what it was and nothing else is left.
///
/// An existing file keeps its permissions; a new one is for the user alone. Agreeing to replace a
/// file is agreeing to replace that name, so a symbolic link and a file that has a second name are
/// refused, as are a read-only file and anything that is not a regular file.
pub async fn write_chosen_file(destination: PathBuf, bytes: Vec<u8>) -> Result<()> {
    // Off the runtime, since neither the size nor the speed of the destination is known, and not
    // dropped halfway: once started, the write completes or cleans up after itself.
    tokio::task::spawn_blocking(move || write(&destination, &bytes))
        .await
        .map_err(|_| Error::internal("The file could not be written."))?
}

fn write(destination: &Path, bytes: &[u8]) -> Result<()> {
    let replaced = replaceable(destination)?;
    let temporary = destination.with_file_name(format!(".git-workbench-export-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| match &replaced {
            Some(details) => keep_permissions(&file, details),
            None => Ok(()),
        })
        // Otherwise a crash soon after could leave an empty file under the name that was replaced.
        .and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&temporary, destination));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(result?)
}

/// The file at `destination` that may be replaced, or nothing when there is none.
fn replaceable(destination: &Path) -> Result<Option<Metadata>> {
    let details = match std::fs::symlink_metadata(destination) {
        Ok(details) => details,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !details.is_file() || link_count(destination, &details)? > 1 {
        return Err(Error::invalid_request(
            "Choose a regular destination file without links.",
        ));
    }
    // Moving a file over it would succeed all the same: that only takes the right to the folder.
    if details.permissions().readonly() || !is_writable(destination) {
        return Err(Error::invalid_request("The selected destination file is read-only."));
    }
    Ok(Some(details))
}

#[cfg(unix)]
fn is_writable(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok()
}

#[cfg(not(unix))]
fn is_writable(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
fn keep_permissions(file: &std::fs::File, replaced: &Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(replaced.permissions().mode() & 0o777))
}

/// A new file takes the permissions of its folder.
#[cfg(not(unix))]
fn keep_permissions(_file: &std::fs::File, _replaced: &Metadata) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn link_count(_path: &Path, details: &Metadata) -> std::io::Result<u64> {
    Ok(std::os::unix::fs::MetadataExt::nlink(details))
}

#[cfg(windows)]
fn link_count(path: &Path, _details: &Metadata) -> std::io::Result<u64> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    Ok(winapi_util::file::information(&handle)?.number_of_links())
}

#[cfg(not(any(unix, windows)))]
fn link_count(_path: &Path, _details: &Metadata) -> std::io::Result<u64> {
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_chosen_file_is_created_or_replaced_and_nothing_else_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("saved.patch");
        for content in ["a longer first version", "second"] {
            write_chosen_file(file.clone(), content.into()).await.unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
            assert_eq!(names(directory.path()), ["saved.patch"]);
        }
        let absent = directory.path().join("absent").join("saved.patch");
        assert!(write_chosen_file(absent, b"content".to_vec()).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_existing_file_keeps_its_permissions_and_a_new_one_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("saved.patch");
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        write_chosen_file(file.clone(), b"one".to_vec()).await.unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
        write_chosen_file(file.clone(), b"two".to_vec()).await.unwrap();
        assert_eq!(mode(), 0o664);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_folders_and_read_only_files_are_refused_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let at = |name: &str| directory.path().join(name);
        std::fs::write(at("target"), "kept").unwrap();
        std::os::unix::fs::symlink(at("target"), at("link")).unwrap();
        std::os::unix::fs::symlink(at("nowhere"), at("dangling")).unwrap();
        std::fs::write(at("one"), "kept").unwrap();
        std::fs::hard_link(at("one"), at("two")).unwrap();
        std::fs::create_dir(at("folder")).unwrap();
        std::fs::write(at("locked"), "kept").unwrap();
        std::fs::set_permissions(at("locked"), std::fs::Permissions::from_mode(0o444)).unwrap();
        let before = names(directory.path());
        for (name, message) in [
            ("link", "Choose a regular destination file without links."),
            ("dangling", "Choose a regular destination file without links."),
            ("two", "Choose a regular destination file without links."),
            ("folder", "Choose a regular destination file without links."),
            ("locked", "The selected destination file is read-only."),
        ] {
            let refused = write_chosen_file(at(name), b"new".to_vec()).await.unwrap_err();
            assert!(refused.is_expected(), "{name}");
            assert_eq!(refused.to_string(), message, "{name}");
        }
        assert_eq!(names(directory.path()), before);
        for name in ["target", "one", "two", "locked"] {
            assert_eq!(std::fs::read_to_string(at(name)).unwrap(), "kept", "{name}");
        }
        assert!(at("link").is_symlink() && at("dangling").is_symlink());
    }
}
