//! Which repositories may run their own programs.
//!
//! Trust belongs to an exact common Git directory, including its filesystem identity. A directory
//! that is removed and created again under the same path is a different repository and starts
//! untrusted. A trust file that cannot be understood trusts nothing and is never overwritten.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::process::canonicalize;
use crate::storage::write_atomic;
use crate::text::utf16_len;

const MAX_DOCUMENT_UNITS: usize = 2 * 1024 * 1024;
const MAX_REPOSITORIES: usize = 1000;
const MAX_PATH_UNITS: usize = 32_768;
const MAX_IDENTITY_UNITS: usize = 256;

/// Reads a small profile document as text. `Ok(None)` means the file does not exist; a document
/// longer than `max_units` UTF-16 code units is `InvalidData`. Invalid UTF-8 becomes U+FFFD.
pub(super) async fn read_document(path: &Path, max_units: usize) -> std::io::Result<Option<String>> {
    let oversized = || std::io::Error::new(std::io::ErrorKind::InvalidData, "The document exceeds its size limit.");
    let details = match tokio::fs::metadata(path).await {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // One UTF-16 code unit needs at most three bytes of UTF-8, so a longer file cannot fit and is
    // not read at all.
    if details.len() > 3 * max_units as u64 {
        return Err(oversized());
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let text = String::from_utf8_lossy(&bytes);
    if utf16_len(&text) > max_units {
        return Err(oversized());
    }
    Ok(Some(text.into_owned()))
}

/// Canonical path → identity, in the order the entries were first added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entries(Vec<(String, String)>);

impl Entries {
    fn get(&self, path: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(existing, _)| existing == path)
            .map(|(_, identity)| identity.as_str())
    }

    fn insert(&mut self, path: String, identity: String) {
        match self.0.iter_mut().find(|(existing, _)| *existing == path) {
            Some(entry) => entry.1 = identity,
            None => self.0.push((path, identity)),
        }
    }

    fn remove(&mut self, path: &str) {
        self.0.retain(|(existing, _)| existing != path);
    }

    /// The bounds of the document, checked on every load and before every write.
    fn within_bounds(&self) -> bool {
        self.0.len() <= MAX_REPOSITORIES
            && self
                .0
                .iter()
                .all(|(path, identity)| utf16_len(path) <= MAX_PATH_UNITS && utf16_len(identity) <= MAX_IDENTITY_UNITS)
    }
}

#[derive(Serialize)]
struct Document<'a> {
    version: u8,
    repositories: Vec<Repository<'a>>,
}

#[derive(Serialize)]
struct Repository<'a> {
    path: &'a str,
    identity: &'a str,
}

/// Accepts exactly `{"version":1,"repositories":[{"path":…,"identity":…}]}` within the bounds.
fn parse(text: &str) -> Option<Entries> {
    let value: Value = serde_json::from_str(text).ok()?;
    let document = value.as_object()?;
    if document.len() != 2 || document.get("version")?.as_f64() != Some(1.0) {
        return None;
    }
    let repositories = document.get("repositories")?.as_array()?;
    // A repeated path collapses into one entry below, so the count is checked on the array itself.
    if repositories.len() > MAX_REPOSITORIES {
        return None;
    }
    let mut entries = Entries::default();
    for repository in repositories {
        let repository = repository.as_object()?;
        if repository.len() != 2 {
            return None;
        }
        entries.insert(
            repository.get("path")?.as_str()?.to_owned(),
            repository.get("identity")?.as_str()?.to_owned(),
        );
    }
    entries.within_bounds().then_some(entries)
}

fn unreadable() -> Error {
    Error::unavailable("Repository trust settings could not be read. The file has been preserved.")
}

fn missing_directory() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotFound, "Missing repository directory")
}

/// `device:inode:birth time in milliseconds`, written the way JavaScript prints numbers.
///
/// Earlier versions of the application stored these values as double-precision numbers. The same
/// arithmetic and the same shortest round-trip formatting keep the identities they wrote valid.
fn identity_text(device: f64, inode: f64, seconds: f64, nanoseconds: f64) -> String {
    format!("{}:{}:{}", device, inode, seconds * 1000.0 + nanoseconds / 1e6)
}

/// Seconds and nanoseconds since the Unix epoch; the nanoseconds are never negative.
#[cfg(unix)]
fn since_epoch(time: std::time::SystemTime) -> (i64, u32) {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => (elapsed.as_secs() as i64, elapsed.subsec_nanos()),
        Err(earlier) => {
            let earlier = earlier.duration();
            match earlier.subsec_nanos() {
                0 => (-(earlier.as_secs() as i64), 0),
                nanoseconds => (-(earlier.as_secs() as i64) - 1, 1_000_000_000 - nanoseconds),
            }
        }
    }
}

#[cfg(unix)]
async fn identity(canonical: &str) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let details = tokio::fs::metadata(canonical).await?;
    if !details.is_dir() {
        return Err(missing_directory());
    }
    // A filesystem without creation times reports zero, as it always has.
    let (seconds, nanoseconds) = details.created().map(since_epoch).unwrap_or((0, 0));
    Ok(identity_text(
        details.dev() as f64,
        details.ino() as f64,
        seconds as f64,
        f64::from(nanoseconds),
    ))
}

/// Splits a Windows file time (100 ns units since 1601) into the seconds and nanoseconds since the
/// Unix epoch that earlier versions derived from it. Both were 32-bit values there, and the
/// nanoseconds are never negative.
#[cfg(any(windows, test))]
fn file_time_parts(file_time: u64) -> (f64, f64) {
    const EPOCH_DIFFERENCE: i64 = 116_444_736_000_000_000;
    let ticks = (file_time as i64).wrapping_sub(EPOCH_DIFFERENCE);
    let mut seconds = (ticks / 10_000_000) as i32;
    let mut nanoseconds = ticks.wrapping_sub(i64::from(seconds) * 10_000_000).wrapping_mul(100) as i32;
    if nanoseconds < 0 {
        seconds = seconds.wrapping_sub(1);
        nanoseconds = nanoseconds.wrapping_add(1_000_000_000);
    }
    (f64::from(seconds), f64::from(nanoseconds))
}

#[cfg(windows)]
async fn identity(canonical: &str) -> std::io::Result<String> {
    let path = PathBuf::from(canonical);
    tokio::task::spawn_blocking(move || {
        // Volume serial number and file index are what Windows offers as device and inode.
        let handle = winapi_util::Handle::from_path_any(&path)?;
        if !handle.as_file().metadata()?.is_dir() {
            return Err(missing_directory());
        }
        let information = winapi_util::file::information(&handle)?;
        let (seconds, nanoseconds) = file_time_parts(information.creation_time().unwrap_or(0));
        Ok(identity_text(
            information.volume_serial_number() as f64,
            information.file_index() as f64,
            seconds,
            nanoseconds,
        ))
    })
    .await
    .map_err(std::io::Error::other)?
}

#[cfg(not(any(unix, windows)))]
async fn identity(_canonical: &str) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "File identity is not available on this platform.",
    ))
}

/// The canonical path as text, which is both the key of an entry and the path its identity is
/// read from. A path that is not valid Unicode therefore never matches a directory.
async fn canonical_text(path: &Path) -> std::io::Result<String> {
    Ok(canonicalize(path).await?.to_string_lossy().into_owned())
}

struct Inner {
    path: PathBuf,
    /// One change at a time, in the order the changes were requested.
    writers: tokio::sync::Mutex<()>,
    /// The entries as they were read at first use or last written. A file that could not be read or
    /// understood is not remembered: the next question reads it again.
    current: Mutex<Option<Arc<Entries>>>,
}

impl Inner {
    async fn load(&self) -> Result<Arc<Entries>> {
        let known = || self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = known().clone() {
            return Ok(current);
        }
        let entries = match read_document(&self.path, MAX_DOCUMENT_UNITS).await {
            Ok(None) => Entries::default(),
            Ok(Some(text)) => parse(&text).ok_or_else(unreadable)?,
            Err(_) => return Err(unreadable()),
        };
        // A change may have been written since the file was read; its entries are the newer ones.
        Ok(Arc::clone(known().get_or_insert_with(|| Arc::new(entries))))
    }

    async fn change(&self, path: &Path, trusted: bool) -> Result<()> {
        let _turn = self.writers.lock().await;
        let entries = self.load().await?;
        let canonical = canonical_text(path).await?;
        let mut updated = (*entries).clone();
        if trusted {
            let identity = identity(&canonical).await?;
            updated.insert(canonical, identity);
        } else {
            updated.remove(&canonical);
        }
        let document = Document {
            version: 1,
            repositories: updated
                .0
                .iter()
                .map(|(path, identity)| Repository { path, identity })
                .collect(),
        };
        let document = serde_json::to_string(&document)?;
        // Nothing is written that the next start would refuse to read.
        if !updated.within_bounds() || utf16_len(&document) > MAX_DOCUMENT_UNITS {
            return Err(Error::operation_failed(
                "The list of trusted repositories is full. Revoke the trust of a repository you no longer use, then try again.",
            ));
        }
        write_atomic(&self.path, document.as_bytes()).await?;
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(updated));
        Ok(())
    }
}

/// The persisted set of trusted repositories.
pub struct RepositoryTrustStore {
    inner: Arc<Inner>,
}

impl RepositoryTrustStore {
    /// `path` is the trust file. Nothing is read until the first question or change.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                path: path.into(),
                writers: tokio::sync::Mutex::new(()),
                current: Mutex::new(None),
            }),
        }
    }

    /// Whether the directory at `path` is the very directory that was trusted. Every failure (a
    /// missing directory, an unreadable trust file) answers `false`.
    pub async fn is_trusted(&self, path: impl AsRef<Path>) -> bool {
        let Ok(canonical) = canonical_text(path.as_ref()).await else {
            return false;
        };
        let Ok(entries) = self.inner.load().await else {
            return false;
        };
        let Some(recorded) = entries.get(&canonical) else {
            return false;
        };
        identity(&canonical).await.is_ok_and(|current| current == recorded)
    }

    /// Trusts the directory at `path`, or revokes its trust, and saves the change.
    ///
    /// Fails with `UNAVAILABLE` when the existing trust file cannot be understood; that file is
    /// left exactly as it is. A change that has started completes even if the caller stops
    /// waiting for it, so the file and the answers of [`Self::is_trusted`] cannot disagree.
    pub async fn set(&self, path: impl AsRef<Path>, trusted: bool) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        let path = path.as_ref().to_owned();
        tokio::spawn(async move { inner.change(&path, trusted).await })
            .await
            .map_err(|_| Error::internal("The repository trust change did not finish."))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::testing::temporary_directory;

    #[tokio::test]
    async fn fails_closed_for_corrupt_trust_files_and_for_a_replaced_git_directory() {
        let directory = temporary_directory("git-workbench-runner-");
        let common = directory.path().join("git");
        std::fs::create_dir(&common).unwrap();
        let path = directory.path().join("trust.json");
        let store = RepositoryTrustStore::new(&path);
        store.set(&common, true).await.unwrap();
        assert!(store.is_trusted(&common).await);
        std::fs::rename(&common, directory.path().join("previous")).unwrap();
        std::fs::create_dir(&common).unwrap();
        assert!(!store.is_trusted(&common).await);
        std::fs::write(&path, "{bad").unwrap();
        let corrupt = RepositoryTrustStore::new(&path);
        assert!(!corrupt.is_trusted(&common).await);
        let error = corrupt.set(&common, true).await.unwrap_err();
        assert_eq!(error.as_expected().unwrap().code, ErrorCode::Unavailable);
        assert_eq!(
            error.to_string(),
            "Repository trust settings could not be read. The file has been preserved."
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{bad");
    }

    #[tokio::test]
    async fn reads_the_trust_file_again_after_a_failure() {
        let directory = temporary_directory("git-workbench-trust-");
        let path = directory.path().join("trust.json");
        let repositories: Vec<PathBuf> = ["one", "two"].iter().map(|name| directory.path().join(name)).collect();
        for repository in &repositories {
            std::fs::create_dir(repository).unwrap();
        }
        let earlier = RepositoryTrustStore::new(&path);
        earlier.set(&repositories[0], true).await.unwrap();
        // A folder in the file's place stands for a disk that does not answer for a moment.
        let aside = directory.path().join("aside.json");
        std::fs::rename(&path, &aside).unwrap();
        std::fs::create_dir(&path).unwrap();
        let store = RepositoryTrustStore::new(&path);
        assert!(!store.is_trusted(&repositories[0]).await);
        assert!(store.set(&repositories[1], true).await.is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
        assert!(store.is_trusted(&repositories[0]).await);
        store.set(&repositories[1], true).await.unwrap();
        let restored = RepositoryTrustStore::new(&path);
        for repository in &repositories {
            assert!(restored.is_trusted(repository).await);
        }
    }

    #[tokio::test]
    async fn persists_trust_privately_in_the_format_earlier_versions_wrote() {
        let directory = temporary_directory("git-workbench-trust-");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let path = directory.path().join("profile").join("recent.json.trust");
        let store = RepositoryTrustStore::new(&path);
        assert!(!store.is_trusted(&first).await);
        store.set(&first, true).await.unwrap();
        store.set(&second, true).await.unwrap();
        // Trusting again keeps the entry where it is.
        store.set(&first, true).await.unwrap();

        let first_text = first.to_string_lossy().into_owned();
        let second_text = second.to_string_lossy().into_owned();
        let document: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(document["version"], 1);
        let repositories = document["repositories"].as_array().unwrap();
        assert_eq!(repositories.len(), 2);
        assert_eq!(repositories[0]["path"], first_text);
        assert_eq!(repositories[1]["path"], second_text);
        let identity = repositories[0]["identity"].as_str().unwrap();
        assert_eq!(identity.split(':').count(), 3, "{identity}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(r#"{"version":1,"repositories":[{"path":"#), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");

        // Another instance reads what this one saved, and revocation is saved as well.
        let restored = RepositoryTrustStore::new(&path);
        assert!(restored.is_trusted(&first).await && restored.is_trusted(&second).await);
        restored.set(&first, false).await.unwrap();
        assert!(!restored.is_trusted(&first).await);
        assert!(!RepositoryTrustStore::new(&path).is_trusted(&first).await);
        assert!(RepositoryTrustStore::new(&path).is_trusted(&second).await);
    }

    #[tokio::test]
    async fn reads_a_document_written_by_an_earlier_version() {
        let directory = temporary_directory("git-workbench-trust-");
        let common = directory.path().join("git");
        std::fs::create_dir(&common).unwrap();
        let canonical = canonical_text(&common).await.unwrap();
        let recorded = identity(&canonical).await.unwrap();
        let path = directory.path().join("trust");
        let document = serde_json::json!({
            "version": 1,
            "repositories": [
                { "path": "/somewhere/else/.git", "identity": "1:2:3.5" },
                { "path": canonical, "identity": recorded },
            ],
        });
        std::fs::write(&path, document.to_string()).unwrap();
        let store = RepositoryTrustStore::new(&path);
        assert!(store.is_trusted(&common).await);
        assert!(!store.is_trusted(directory.path()).await);
        // A symbolic link to the directory names the same repository.
        #[cfg(unix)]
        {
            let link = directory.path().join("link");
            std::os::unix::fs::symlink(&common, &link).unwrap();
            assert!(store.is_trusted(&link).await);
        }
        // Unrelated entries survive a change.
        store.set(&common, false).await.unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({
                "version": 1,
                "repositories": [{ "path": "/somewhere/else/.git", "identity": "1:2:3.5" }],
            })
        );
    }

    #[tokio::test]
    async fn rejects_documents_outside_the_schema() {
        let long_path = "p".repeat(MAX_PATH_UNITS + 1);
        let too_many: Vec<Value> = (0..=MAX_REPOSITORIES)
            .map(|index| serde_json::json!({ "path": format!("/r/{index}"), "identity": "1:2:3" }))
            .collect();
        for invalid in [
            "[]".to_owned(),
            r#"{"version":2,"repositories":[]}"#.to_owned(),
            r#"{"version":1}"#.to_owned(),
            r#"{"version":1,"repositories":[],"extra":true}"#.to_owned(),
            r#"{"version":1,"repositories":[{"path":"/a"}]}"#.to_owned(),
            r#"{"version":1,"repositories":[{"path":"/a","identity":7}]}"#.to_owned(),
            r#"{"version":1,"repositories":[{"path":"/a","identity":"1:2:3","trusted":true}]}"#.to_owned(),
            serde_json::json!({ "version": 1, "repositories": [{ "path": long_path, "identity": "1:2:3" }] })
                .to_string(),
            serde_json::json!({ "version": 1, "repositories": [{ "path": "/a", "identity": "i".repeat(257) }] })
                .to_string(),
            serde_json::json!({ "version": 1, "repositories": too_many }).to_string(),
        ] {
            assert_eq!(parse(&invalid), None, "{}", &invalid[..invalid.len().min(80)]);
        }
        assert_eq!(parse(r#"{"repositories":[],"version":1.0}"#), Some(Entries::default()));

        let directory = temporary_directory("git-workbench-trust-");
        let path = directory.path().join("trust");
        // An oversized document is not understood either, and it is left in place.
        std::fs::write(&path, " ".repeat(MAX_DOCUMENT_UNITS + 1)).unwrap();
        let store = RepositoryTrustStore::new(&path);
        let error = store.set(directory.path(), true).await.unwrap_err();
        assert_eq!(error.as_expected().unwrap().code, ErrorCode::Unavailable);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_DOCUMENT_UNITS as u64 + 1);
    }

    #[tokio::test]
    async fn only_an_existing_directory_can_be_trusted() {
        let directory = temporary_directory("git-workbench-trust-");
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();
        let path = directory.path().join("trust");
        let store = RepositoryTrustStore::new(&path);
        assert!(store.set(&file, true).await.unwrap_err().is_not_found());
        assert!(store.set(directory.path().join("missing"), true).await.is_err());
        assert!(!path.exists());
        assert!(!store.is_trusted(&file).await);
    }

    #[test]
    fn identities_are_written_like_javascript_numbers() {
        // Reference values printed by Node for `${dev}:${ino}:${birthtimeMs}`.
        assert_eq!(
            identity_text(54.0, 135_018.0, 1_798_393_610.0, 654_915_457.0),
            "54:135018:1798393610654.9155"
        );
        assert_eq!(identity_text(25.0, 1.0, 0.0, 0.0), "25:1:0");
        assert_eq!(identity_text(1.0, 2.0, 0.0, 1.0), "1:2:0.000001");
        assert_eq!(identity_text(1.0, 2.0, 1_700_000_000.0, 0.0), "1:2:1700000000000");
        assert_eq!(
            identity_text(1.0, 2.0, 1_766_858_234.0, 999_999_999.0),
            "1:2:1766858235000"
        );
        assert_eq!(
            identity_text(1.0, 2.0, 1_234_567_890.0, 100_000.0),
            "1:2:1234567890000.1"
        );
        // Identifiers beyond 2^53 lose precision exactly as they did as JavaScript numbers.
        assert_eq!(
            identity_text(u64::MAX as f64, 12_947_848_928_690_488_123_u64 as f64, 0.0, 0.0),
            "18446744073709552000:12947848928690487000:0"
        );
        assert_eq!(
            identity_text(1.0, ((1_u64 << 53) + 2) as f64, 0.0, 0.0),
            "1:9007199254740994:0"
        );
    }

    #[test]
    fn windows_file_times_become_unix_seconds_and_nanoseconds() {
        // 2026-12-27T17:46:50.6549154Z as a file time.
        let file_time = 116_444_736_000_000_000 + 1_798_393_610 * 10_000_000 + 6_549_154;
        assert_eq!(file_time_parts(file_time), (1_798_393_610.0, 654_915_400.0));
        assert_eq!(file_time_parts(116_444_736_000_000_000), (0.0, 0.0));
        // The last file time whose seconds fit, in January 2038.
        let last = 116_444_736_000_000_000 + 2_147_483_647 * 10_000_000 + 9_999_999;
        assert_eq!(file_time_parts(last), (2_147_483_647.0, 999_999_900.0));
        // 5.25 seconds before 1970.
        assert_eq!(
            file_time_parts(116_444_736_000_000_000 - 52_500_000),
            (-6.0, 750_000_000.0)
        );
        assert_eq!(file_time_parts(116_444_736_000_000_000 - 50_000_000), (-5.0, 0.0));
    }

    #[cfg(unix)]
    #[test]
    fn times_before_the_epoch_keep_positive_nanoseconds() {
        use std::time::{Duration, UNIX_EPOCH};
        assert_eq!(since_epoch(UNIX_EPOCH + Duration::new(5, 7)), (5, 7));
        assert_eq!(since_epoch(UNIX_EPOCH - Duration::new(5, 0)), (-5, 0));
        assert_eq!(
            since_epoch(UNIX_EPOCH - Duration::new(5, 250_000_000)),
            (-6, 750_000_000)
        );
    }

    #[tokio::test]
    async fn never_writes_a_list_it_could_not_read_again() {
        let directory = temporary_directory("git-workbench-trust-");
        let path = directory.path().join("trust.json");
        let entry = |index: usize, length: usize| {
            let path = format!("/{index}/{}", "p".repeat(length));
            format!(r#"{{"path":"{path}","identity":"1:2:3"}}"#)
        };
        let document = |entries: Vec<String>| format!(r#"{{"version":1,"repositories":[{}]}}"#, entries.join(","));
        let repository = directory.path().join("repository");
        std::fs::create_dir(&repository).unwrap();
        // The most repositories; and few with such long paths that the next one passes 2 MiB.
        let many = document((0..MAX_REPOSITORIES).map(|index| entry(index, 1)).collect());
        let mut long: Vec<String> = (0..64).map(|index| entry(index, 32_700)).collect();
        let rest = MAX_DOCUMENT_UNITS - document(long.clone()).len() - entry(64, 0).len() - 1;
        long.push(entry(64, rest));
        let long = document(long);
        assert_eq!(long.len(), MAX_DOCUMENT_UNITS);
        for full in [many, long] {
            std::fs::write(&path, &full).unwrap();
            let error = RepositoryTrustStore::new(&path)
                .set(&repository, true)
                .await
                .unwrap_err();
            assert_eq!(error.as_expected().unwrap().code, ErrorCode::OperationFailed);
            assert_eq!(
                error.to_string(),
                "The list of trusted repositories is full. Revoke the trust of a repository you no longer use, then try again."
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        }
    }

    #[tokio::test]
    async fn concurrent_changes_are_applied_one_after_another() {
        let directory = temporary_directory("git-workbench-trust-");
        let store = Arc::new(RepositoryTrustStore::new(directory.path().join("trust")));
        let mut repositories = Vec::new();
        for index in 0..12 {
            let repository = directory.path().join(format!("repository-{index}"));
            std::fs::create_dir(&repository).unwrap();
            repositories.push(repository);
        }
        let changes = repositories.iter().map(|repository| store.set(repository, true));
        for outcome in futures::future::join_all(changes).await {
            outcome.unwrap();
        }
        let restored = RepositoryTrustStore::new(directory.path().join("trust"));
        for repository in &repositories {
            assert!(restored.is_trusted(repository).await);
        }
    }
}
