//! The temporary files external tools are given.

use std::path::Path;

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
