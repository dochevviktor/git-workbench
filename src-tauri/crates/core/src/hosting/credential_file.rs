//! Reads a credential from a file the user selected.
//!
//! The file must be the one that was selected: a small regular file, never something a link points
//! to, and never an entry that was swapped while it was being read. The entry is examined before
//! it is opened, the opened handle is compared with it, and both are examined again once the
//! contents are in memory; any difference refuses the read.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

use crate::error::{Error, Result};

use super::http::js_trim;

/// Largest credential file, in bytes.
const LIMIT: usize = 4096;

/// What tells one file from another, and one version of a file from the next.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    /// Device and inode; on Windows the volume serial number and the file index.
    node: (u64, u64),
    /// When the inode last changed: a rename, a link or a permission change also counts.
    #[cfg(unix)]
    changed: (i64, i64),
}

/// The identity of a regular file; `None` for anything else, a symbolic link included.
fn describe(metadata: &Metadata, node: (u64, u64)) -> Option<Identity> {
    if !metadata.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(Identity {
        size: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        node,
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

/// The identity of the entry at `path` itself, not of what a link there points to.
#[cfg(unix)]
fn entry_identity(path: &Path) -> std::io::Result<Option<Identity>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    Ok(describe(&metadata, (metadata.dev(), metadata.ino())))
}

/// The identity of an open file.
#[cfg(unix)]
fn handle_identity(file: &File) -> std::io::Result<Option<Identity>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(describe(&metadata, (metadata.dev(), metadata.ino())))
}

/// The identity of the entry at `path` itself, not of what a link there points to. Windows tells
/// files apart through a handle, so the entry is opened for it.
#[cfg(windows)]
fn entry_identity(path: &Path) -> std::io::Result<Option<Identity>> {
    handle_identity(&open_selected(path)?)
}

/// The identity of an open file.
#[cfg(windows)]
fn handle_identity(file: &File) -> std::io::Result<Option<Identity>> {
    let metadata = file.metadata()?;
    let information = winapi_util::file::information(file)?;
    Ok(describe(
        &metadata,
        (information.volume_serial_number(), information.file_index()),
    ))
}

/// Opens the selected entry for reading without following a link in its place, and without
/// waiting on an entry that is not a file after all.
fn open_selected(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT opens a link itself, which is then refused as not a file;
        // FILE_FLAG_BACKUP_SEMANTICS lets a directory be opened, and refused the same way.
        options.custom_flags(0x0020_0000 | 0x0200_0000);
    }
    options.open(path)
}

fn invalid() -> Error {
    Error::internal("Invalid credential file")
}

fn changed() -> Error {
    Error::internal("Credential file changed")
}

/// Reads until the buffer is full or the file ends.
fn fill(file: &mut File, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn read_selected(path: &Path, open: impl FnOnce(&Path) -> std::io::Result<File>) -> Result<String> {
    let selected = entry_identity(path)?
        .filter(|selected| (1..=LIMIT as u64).contains(&selected.size))
        .ok_or_else(invalid)?;
    let mut file = open(path)?;
    let unchanged = |file: &File| -> Result<bool> {
        Ok(handle_identity(file)?.as_ref() == Some(&selected) && entry_identity(path)?.as_ref() == Some(&selected))
    };
    if !unchanged(&file)? {
        return Err(changed());
    }
    // One byte more than the limit, so that a file that grew is noticed rather than cut short.
    let mut buffer = [0_u8; LIMIT + 1];
    let outcome = (|| {
        let read = fill(&mut file, &mut buffer)?;
        if read as u64 != selected.size || !unchanged(&file)? {
            return Err(changed());
        }
        Ok(js_trim(&String::from_utf8_lossy(&buffer[..read])).to_owned())
    })();
    buffer.fill(0);
    std::hint::black_box(&mut buffer);
    outcome
}

/// The trimmed contents of the credential file at `path`.
///
/// Fails with "Invalid credential file" for anything but a regular file of 1 to 4096 bytes, and
/// with "Credential file changed" when the entry is not, or does not stay, the file that was
/// examined first. Neither message, nor any other failure, contains file contents.
pub async fn read_credential_file(path: &Path) -> Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || read_selected(&path, open_selected))
        .await
        .map_err(|_| invalid())?
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::testing::temporary_directory;

    struct Fixture {
        root: tempfile::TempDir,
        path: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = temporary_directory("gw-credential-file-");
        let path = root.path().join("token");
        std::fs::write(&path, "synthetic_fixture_token\n").unwrap();
        Fixture { root, path }
    }

    fn sibling(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    /// How many descriptors of this process refer to `path`.
    #[cfg(target_os = "linux")]
    fn open_handles(path: &Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target == path)
            .count()
    }

    #[tokio::test]
    async fn reads_a_bounded_regular_credential_file_and_rejects_empty_oversized_and_non_file_entries() {
        let f = fixture();
        assert_eq!(read_credential_file(&f.path).await.unwrap(), "synthetic_fixture_token");
        let error = read_credential_file(f.root.path()).await.unwrap_err();
        assert_eq!(error.to_string(), "Invalid credential file");
        assert!(!error.is_expected());
        for value in [String::new(), "x".repeat(4097)] {
            std::fs::write(&f.path, &value).unwrap();
            let error = read_credential_file(&f.path).await.unwrap_err();
            assert_eq!(error.to_string(), "Invalid credential file");
        }
        std::fs::write(&f.path, "x".repeat(4096)).unwrap();
        assert_eq!(read_credential_file(&f.path).await.unwrap().len(), 4096);
        // An entry that does not exist is the file system's own error.
        let missing = read_credential_file(&f.root.path().join("missing")).await.unwrap_err();
        assert!(matches!(&missing, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound));
        #[cfg(target_os = "linux")]
        assert_eq!(open_handles(&f.path), 0);
    }

    #[tokio::test]
    async fn trims_the_text_as_a_script_would_and_replaces_bytes_that_are_not_text() {
        let f = fixture();
        std::fs::write(&f.path, "\u{feff} \t synthetic token \r\n\u{2028}\u{a0}").unwrap();
        assert_eq!(read_credential_file(&f.path).await.unwrap(), "synthetic token");
        // Only the ends are trimmed; a second line stays for the caller to refuse.
        std::fs::write(&f.path, "secret\nsecond line\n").unwrap();
        assert_eq!(read_credential_file(&f.path).await.unwrap(), "secret\nsecond line");
        std::fs::write(&f.path, b"to\xffken\n").unwrap();
        assert_eq!(read_credential_file(&f.path).await.unwrap(), "to\u{fffd}ken");
        // A file of nothing but white space is read, and is empty.
        std::fs::write(&f.path, " \n").unwrap();
        assert_eq!(read_credential_file(&f.path).await.unwrap(), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlinked_credentials_without_o_nofollow() {
        let f = fixture();
        let link = f.root.path().join("link");
        std::os::unix::fs::symlink(&f.path, &link).unwrap();
        let error = read_credential_file(&link).await.unwrap_err();
        assert_eq!(error.to_string(), "Invalid credential file");
        // The entry is refused before it is opened, so a platform that cannot refuse to follow a
        // link while opening is as safe.
        let error = read_selected(&link, |path| File::open(path)).unwrap_err();
        assert_eq!(error.to_string(), "Invalid credential file");
        // A link to a directory, and one that leads nowhere.
        let directory = f.root.path().join("directory-link");
        std::os::unix::fs::symlink(f.root.path(), &directory).unwrap();
        assert!(read_credential_file(&directory).await.is_err());
        let dangling = f.root.path().join("dangling");
        std::os::unix::fs::symlink(f.root.path().join("missing"), &dangling).unwrap();
        assert_eq!(
            read_credential_file(&dangling).await.unwrap_err().to_string(),
            "Invalid credential file"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_to_open_a_link_put_in_place_of_the_selected_file() {
        let f = fixture();
        let target = f.root.path().join("elsewhere");
        std::fs::write(&target, "synthetic_fixture_token\n").unwrap();
        // The selected file is replaced by a link once it has been examined.
        let error = read_selected(&f.path, |path| {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&target, path).unwrap();
            open_selected(path)
        })
        .unwrap_err();
        // The open itself fails: the link is not followed.
        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }

    #[tokio::test]
    async fn rejects_a_replacement_between_selection_and_opening_closing_the_rejected_handle() {
        let f = fixture();
        let original = sibling(&f.path, ".original");
        let mut opened = false;
        let error = read_selected(&f.path, |path| {
            std::fs::rename(path, &original).unwrap();
            std::fs::write(path, "unselected_fixture_token").unwrap();
            let file = open_selected(path)?;
            opened = true;
            #[cfg(target_os = "linux")]
            assert_eq!(open_handles(path), 1);
            Ok(file)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Credential file changed");
        assert!(!error.to_string().contains("fixture_token"));
        assert!(opened);
        #[cfg(target_os = "linux")]
        assert_eq!(open_handles(&f.path), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_symlink_substituted_after_opening_even_to_the_same_inode() {
        let f = fixture();
        let original = sibling(&f.path, ".original");
        let error = read_selected(&f.path, |path| {
            let file = open_selected(path)?;
            std::fs::rename(path, &original).unwrap();
            std::os::unix::fs::symlink(&original, path).unwrap();
            Ok(file)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Credential file changed");
        #[cfg(target_os = "linux")]
        assert_eq!(open_handles(&original), 0);
    }

    #[tokio::test]
    async fn rejects_a_file_rewritten_or_another_file_of_the_same_size() {
        // Rewritten in place after it was examined: the same inode, another size.
        let f = fixture();
        let error = read_selected(&f.path, |path| {
            std::fs::write(path, "a_longer_unselected_fixture_token\n").unwrap();
            open_selected(path)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Credential file changed");

        // Another file with the same size and the same modification time is still another file.
        let f = fixture();
        let other = f.root.path().join("other");
        std::fs::write(&other, "unselected_fixture_tok!\n").unwrap();
        let times = std::fs::metadata(&f.path).unwrap();
        File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(times.modified().unwrap())
            .unwrap();
        assert_eq!(std::fs::metadata(&other).unwrap().len(), times.len());
        let error = read_selected(&f.path, |_| open_selected(&other)).unwrap_err();
        assert_eq!(error.to_string(), "Credential file changed");

        // A second name of the selected file is the selected file.
        let f = fixture();
        let name = f.root.path().join("second-name");
        if std::fs::hard_link(&f.path, &name).is_ok() {
            assert_eq!(
                read_selected(&f.path, |_| open_selected(&name)).unwrap(),
                "synthetic_fixture_token"
            );
        }
    }

    #[test]
    fn only_a_regular_file_has_an_identity() {
        let f = fixture();
        let file = entry_identity(&f.path).unwrap().unwrap();
        assert_eq!(file.size, 24);
        assert_eq!(Some(file), handle_identity(&File::open(&f.path).unwrap()).unwrap());
        assert_eq!(entry_identity(f.root.path()).unwrap(), None);
        assert_eq!(handle_identity(&open_selected(f.root.path()).unwrap()).unwrap(), None);
    }
}
