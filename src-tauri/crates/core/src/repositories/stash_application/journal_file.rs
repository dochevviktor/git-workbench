//! Small documents the application keeps inside a repository's Git directory: the journals of an
//! interrupted stash application or Git-flow finish, and the metadata of a rebase backup.
//!
//! A Git directory is shared with every other tool that works on the repository, so nothing found
//! there is trusted. A document is read only when it is a regular file of a plausible size (never
//! through a symbolic link), and it is written with owner-only permissions under a new name and
//! renamed into place, so a reader never sees half a document.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The format marker `"version": 1` of a document. It serializes as the number 1 and refuses to
/// deserialize from anything else, so a document of another format is not misread as this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct LiteralOne;

impl Serialize for LiteralOne {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for LiteralOne {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct One;

        impl Visitor<'_> for One {
            type Value = LiteralOne;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("the number 1")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<LiteralOne, E> {
                if value == 1 {
                    Ok(LiteralOne)
                } else {
                    Err(E::invalid_value(de::Unexpected::Unsigned(value), &self))
                }
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<LiteralOne, E> {
                if value == 1 {
                    Ok(LiteralOne)
                } else {
                    Err(E::invalid_value(de::Unexpected::Signed(value), &self))
                }
            }

            // JSON has one number type: `1.0` is the same value as `1`.
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<LiteralOne, E> {
                if value == 1.0 {
                    Ok(LiteralOne)
                } else {
                    Err(E::invalid_value(de::Unexpected::Float(value), &self))
                }
            }
        }

        deserializer.deserialize_any(One)
    }
}

/// Deserializes a field that may be absent, `null` or a value, when all three mean something
/// different: absent is `None`, `null` is `Some(None)`. serde alone reads `null` as absent. Use it
/// with `default`.
pub(crate) fn nullable_optional<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Reads a document as text. Fails with `NotFound` when it does not exist and with `InvalidData`
/// when it is not a regular file or is larger than `limit` bytes. Bytes that are not UTF-8 become
/// U+FFFD, which the document's own validation then accepts or rejects.
pub(crate) async fn read_regular_file(path: &Path, limit: u64) -> std::io::Result<String> {
    let details = tokio::fs::symlink_metadata(path).await?;
    if !details.is_file() || details.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "The document is not a regular file within its size limit.",
        ));
    }
    let bytes = tokio::fs::read(path).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A sibling name for the unfinished copy of a document: `<name>.<uuid>.tmp`.
pub(crate) fn temporary_sibling(directory: &Path, name: &str) -> PathBuf {
    directory.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()))
}

/// Creates `path` with owner-only permissions and writes `contents`. Fails when the path already
/// exists (also as a dangling symbolic link), so an unfinished copy is never written through a
/// name somebody else planted.
pub(crate) async fn write_new_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, contents).await?;
    tokio::io::AsyncWriteExt::flush(&mut file).await
}

/// Creates or replaces `path` with owner-only permissions for a newly created file.
pub(crate) async fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, contents).await?;
    tokio::io::AsyncWriteExt::flush(&mut file).await
}

/// Removes a file. A file that is already gone is not an error.
pub(crate) async fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temporary_directory;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Document {
        version: LiteralOne,
    }

    #[test]
    fn the_format_marker_is_exactly_one() {
        assert_eq!(
            serde_json::to_string(&Document { version: LiteralOne }).unwrap(),
            r#"{"version":1}"#
        );
        for accepted in [r#"{"version":1}"#, r#"{"version":1.0}"#, r#"{"version":1e0}"#] {
            assert!(serde_json::from_str::<Document>(accepted).is_ok(), "{accepted}");
        }
        for rejected in [
            r#"{"version":2}"#,
            r#"{"version":0}"#,
            r#"{"version":-1}"#,
            r#"{"version":1.5}"#,
            r#"{"version":"1"}"#,
            r#"{"version":true}"#,
            r#"{"version":null}"#,
            r#"{"version":[1]}"#,
            r#"{}"#,
        ] {
            assert!(serde_json::from_str::<Document>(rejected).is_err(), "{rejected}");
        }
    }

    #[tokio::test]
    async fn reads_only_bounded_regular_files() {
        let directory = temporary_directory("git-workbench-journal-");
        let path = directory.path().join("document.json");
        let missing = read_regular_file(&path, 16).await.unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

        std::fs::write(&path, b"sixteen bytes ok").unwrap();
        assert_eq!(read_regular_file(&path, 16).await.unwrap(), "sixteen bytes ok");
        std::fs::write(&path, b"seventeen bytes..").unwrap();
        let large = read_regular_file(&path, 16).await.unwrap_err();
        assert_eq!(large.kind(), std::io::ErrorKind::InvalidData);

        std::fs::write(&path, b"caf\xe9").unwrap();
        assert_eq!(read_regular_file(&path, 16).await.unwrap(), "caf\u{fffd}");

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let directory_error = read_regular_file(&path, 1 << 20).await.unwrap_err();
        assert_eq!(directory_error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn never_reads_or_writes_through_a_symbolic_link() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temporary_directory("git-workbench-journal-");
        let outside = directory.path().join("outside.json");
        std::fs::write(&outside, "{}").unwrap();
        let link = directory.path().join("document.json");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let error = read_regular_file(&link, 1 << 20).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let error = write_new_private_file(&link, b"replaced").await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
        let dangling = directory.path().join("dangling.json");
        std::os::unix::fs::symlink(directory.path().join("absent"), &dangling).unwrap();
        let error = write_new_private_file(&dangling, b"planted").await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!directory.path().join("absent").exists());

        let fresh = temporary_sibling(directory.path(), "document.json");
        assert!(fresh
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("document.json."));
        assert!(fresh.to_str().unwrap().ends_with(".tmp"));
        write_new_private_file(&fresh, b"private").await.unwrap();
        assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);
        write_private_file(&fresh, b"again").await.unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "again");
        assert_eq!(std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn removing_a_missing_file_is_not_an_error() {
        let directory = temporary_directory("git-workbench-journal-");
        let path = directory.path().join("document.json");
        remove_if_present(&path).await.unwrap();
        std::fs::write(&path, "{}").unwrap();
        remove_if_present(&path).await.unwrap();
        assert!(!path.exists());
        // Anything other than "not found" is reported.
        std::fs::create_dir(&path).unwrap();
        assert!(remove_if_present(&path).await.is_err());
    }
}
