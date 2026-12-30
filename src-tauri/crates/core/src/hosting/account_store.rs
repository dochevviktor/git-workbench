//! The dedicated encrypted store of saved hosting accounts.
//!
//! One JSON file holds the public description of each saved account next to its credential, which
//! is written only in the form the operating system's credential store can decrypt. The file is
//! never an application preference or a Git configuration, and a credential is never written when
//! OS-backed encryption is unavailable. A file that cannot be understood is reported and left
//! exactly as it is.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{check, len_between, max_items, Validate, Validation};

use super::github_provider::{is_hosting_identifier, is_hosting_login, is_hosting_server_url, HostingProviderId};
use super::http::{decode_base64_lenient, json_integer};
use super::secrets::SecretEncryption;

/// Largest account store that is read.
const STORE_LIMIT: u64 = 1_048_576;

/// How an account authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HostingAuthentication {
    #[serde(rename = "token")]
    Token,
    #[serde(rename = "oauth")]
    OAuth,
}

/// Where an account's credential lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HostingStorage {
    /// In memory, until the application exits.
    #[serde(rename = "session")]
    Session,
    /// In the account store, encrypted under a key the operating system keeps.
    #[serde(rename = "keyring")]
    Keyring,
}

/// The public description of a hosting account. It never holds a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingAccount {
    pub id: String,
    pub provider: HostingProviderId,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub server_url: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub authentication: Option<HostingAuthentication>,
    pub login: String,
    pub storage: HostingStorage,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub notifications_enabled: Option<bool>,
}

impl Validate for HostingAccount {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.id), "account id")?;
        check(
            self.server_url.as_deref().is_none_or(is_hosting_server_url),
            "server URL",
        )?;
        check(is_hosting_login(&self.login), "login")
    }
}

/// A saved account with its sealed credential: base64 of the encrypted bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredAccount {
    pub account: HostingAccount,
    pub secret: String,
}

/// Prints the account and only the size of the sealed credential.
impl std::fmt::Debug for StoredAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredAccount")
            .field("account", &self.account)
            .field("secret_bytes", &self.secret.len())
            .finish()
    }
}

impl Validate for StoredAccount {
    fn validate(&self) -> Validation {
        self.account.validate()?;
        len_between(&self.secret, 1, 32_768, "sealed credential")
    }
}

/// Most accounts one store holds.
const MAX_ENTRIES: usize = 20;

#[derive(Serialize)]
struct StoreFile<'a> {
    version: u8,
    entries: &'a [StoredAccount],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadStoreFile {
    version: Value,
    entries: Vec<StoredAccount>,
}

fn validate_entries(entries: &[StoredAccount]) -> Validation {
    max_items(entries, MAX_ENTRIES, "too many accounts")?;
    entries.iter().try_for_each(Validate::validate)
}

/// Parses a store file. `None` for anything that is not exactly a version-1 store of saved accounts.
fn parse_store(bytes: &[u8]) -> Option<Vec<StoredAccount>> {
    // Through a generic value first: the last of two equal keys wins, as it does for the writer.
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()?;
    let file: ReadStoreFile = serde_json::from_value(value).ok()?;
    if json_integer(&file.version) != Some(1) || validate_entries(&file.entries).is_err() {
        return None;
    }
    let mut ids = std::collections::HashSet::new();
    let sound = file
        .entries
        .iter()
        .all(|entry| ids.insert(entry.account.id.as_str()) && entry.account.storage == HostingStorage::Keyring);
    sound.then_some(file.entries)
}

/// What reading the store file found.
enum Stored {
    Missing,
    Unreadable,
    Contents(Vec<u8>),
}

fn read_store(path: &Path) -> Stored {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Stored::Missing,
        Err(_) => return Stored::Unreadable,
    };
    match file.metadata() {
        Ok(metadata) if metadata.len() <= STORE_LIMIT => {}
        _ => return Stored::Unreadable,
    }
    let mut contents = Vec::new();
    // Bounded even if the file grows between the size check and the read.
    match file.take(STORE_LIMIT + 1).read_to_end(&mut contents) {
        Ok(read) if read as u64 <= STORE_LIMIT => Stored::Contents(contents),
        _ => Stored::Unreadable,
    }
}

/// Creates the directory that holds a private file, readable by the user alone where the platform
/// has such a notion. An existing directory is left as it is.
fn create_private_directory(directory: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

/// Replaces `path` with `contents` through a private temporary file beside it: created anew for
/// the user alone, written, flushed to the disk and renamed into place. The temporary file is
/// removed whatever happens, and a failure leaves the previous file untouched.
pub(super) fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temporary = PathBuf::from(temporary);
    let written = (|| {
        if let Some(directory) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            create_private_directory(directory)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    let _ = std::fs::remove_file(&temporary);
    written
}

/// Dedicated encrypted credential store; never an application preference or Git configuration.
pub struct HostingAccountStore {
    path: PathBuf,
    encryption: Arc<dyn SecretEncryption>,
}

impl HostingAccountStore {
    pub fn new(path: impl Into<PathBuf>, encryption: Arc<dyn SecretEncryption>) -> Self {
        Self {
            path: path.into(),
            encryption,
        }
    }

    /// Whether credentials can be saved and unlocked right now.
    pub async fn available(&self) -> bool {
        self.encryption.available().await
    }

    /// The saved accounts, in the order they were saved. A missing file is an empty store; a file
    /// that is not a sound store is reported and never rewritten.
    pub async fn load(&self) -> Result<Vec<StoredAccount>> {
        let unreadable =
            || Error::unavailable("Saved hosting accounts could not be read. The credential file was left unchanged.");
        let path = self.path.clone();
        let stored = tokio::task::spawn_blocking(move || read_store(&path))
            .await
            .map_err(|_| unreadable())?;
        match stored {
            Stored::Missing => Ok(Vec::new()),
            Stored::Unreadable => Err(unreadable()),
            Stored::Contents(bytes) => parse_store(&bytes).ok_or_else(unreadable),
        }
    }

    /// Encrypts `token` for `account`. Fails, without writing anything, when no OS-backed
    /// encryption is available.
    pub async fn seal(&self, account: HostingAccount, token: &str) -> Result<StoredAccount> {
        self.require_encryption().await?;
        let sealed = self
            .encryption
            .encrypt(token)
            .await
            .map_err(|_| Error::unavailable("The OS keyring could not save the credential."))?;
        Ok(StoredAccount {
            account,
            secret: base64::engine::general_purpose::STANDARD.encode(sealed),
        })
    }

    /// The credential of a saved account.
    pub async fn unseal(&self, entry: &StoredAccount) -> Result<String> {
        self.require_encryption().await?;
        self.encryption
            .decrypt(&decode_base64_lenient(&entry.secret))
            .await
            .map_err(|_| Error::unavailable("The OS keyring could not unlock this account."))
    }

    /// Replaces the store with `entries`.
    pub async fn save(&self, entries: &[StoredAccount]) -> Result<()> {
        let failed = || Error::unavailable("Hosting account changes could not be saved.");
        validate_entries(entries).map_err(|_| failed())?;
        let data = serde_json::to_vec(&StoreFile { version: 1, entries }).map_err(|_| failed())?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || write_private_file(&path, &data))
            .await
            .map_err(|_| failed())?
            .map_err(|_| failed())
    }

    async fn require_encryption(&self) -> Result<()> {
        if self.available().await {
            Ok(())
        } else {
            Err(Error::unavailable(
                "A secure OS keyring is unavailable. Unlock your keyring or use a session-only account.",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::error::ErrorCode;
    use crate::hosting::secrets::{KeyringEncryption, MemoryKeyProvider, SecretError};
    use crate::testing::contract::sample;
    use crate::testing::temporary_directory;

    const TOKEN: &str = "synthetic_token_for_unit_tests";

    /// Reversible stand-in for the operating system's encryption, switchable off.
    struct TestEncryption {
        available: AtomicBool,
        failing: AtomicBool,
    }

    impl TestEncryption {
        fn new(available: bool) -> Arc<Self> {
            Arc::new(Self {
                available: AtomicBool::new(available),
                failing: AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl SecretEncryption for TestEncryption {
        async fn available(&self) -> bool {
            self.available.load(Ordering::Relaxed)
        }

        async fn encrypt(&self, value: &str) -> std::result::Result<Vec<u8>, SecretError> {
            if self.failing.load(Ordering::Relaxed) {
                return Err(SecretError::Encrypt);
            }
            Ok(format!("sealed:{value}").bytes().rev().collect())
        }

        async fn decrypt(&self, value: &[u8]) -> std::result::Result<String, SecretError> {
            if self.failing.load(Ordering::Relaxed) {
                return Err(SecretError::Decrypt);
            }
            let text = String::from_utf8(value.iter().rev().copied().collect()).map_err(|_| SecretError::Decrypt)?;
            text.strip_prefix("sealed:")
                .map(str::to_owned)
                .ok_or(SecretError::Decrypt)
        }
    }

    fn account(id: &str) -> HostingAccount {
        HostingAccount {
            id: id.to_owned(),
            provider: HostingProviderId::GitHub,
            server_url: None,
            authentication: None,
            login: "example".to_owned(),
            storage: HostingStorage::Keyring,
            notifications_enabled: None,
        }
    }

    fn failure(error: &Error) -> (ErrorCode, String) {
        let expected = error
            .as_expected()
            .unwrap_or_else(|| panic!("an expected error, not {error:?}"));
        (expected.code, expected.message.clone())
    }

    const UNREADABLE: &str = "Saved hosting accounts could not be read. The credential file was left unchanged.";

    #[tokio::test]
    async fn persists_encrypted_credentials_restores_them_and_removes_them() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("nested").join("credentials.json");
        let store = HostingAccountStore::new(&path, TestEncryption::new(true));
        assert!(store.available().await);
        assert_eq!(store.load().await.unwrap(), []);

        let sealed = store.seal(account("github-42"), TOKEN).await.unwrap();
        assert_eq!(sealed.account, account("github-42"));
        assert!(!sealed.secret.contains(TOKEN));
        assert!(!format!("{sealed:?}").contains(&sealed.secret));
        store.save(std::slice::from_ref(&sealed)).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(TOKEN));
        assert_eq!(
            text,
            format!(
                r#"{{"version":1,"entries":[{{"account":{{"id":"github-42","provider":"github","login":"example","storage":"keyring"}},"secret":"{}"}}]}}"#,
                sealed.secret
            )
        );

        // Another instance, as after a restart.
        let restored = HostingAccountStore::new(&path, TestEncryption::new(true));
        let entries = restored.load().await.unwrap();
        assert_eq!(entries, [sealed]);
        assert_eq!(restored.unseal(&entries[0]).await.unwrap(), TOKEN);

        restored.save(&[]).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"version":1,"entries":[]}"#);
        assert_eq!(restored.load().await.unwrap(), []);
        // No temporary file is left beside the store.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["credentials.json"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_store_and_the_directory_it_creates_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("private").join("deeper").join("credentials.json");
        let store = HostingAccountStore::new(&path, TestEncryption::new(true));
        let sealed = store.seal(account("github-42"), TOKEN).await.unwrap();
        store.save(std::slice::from_ref(&sealed)).await.unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(path.parent().unwrap().parent().unwrap()), 0o700);
        // Replacing the file keeps it private, and an existing directory keeps its own mode.
        std::fs::set_permissions(path.parent().unwrap(), std::fs::Permissions::from_mode(0o750)).unwrap();
        store.save(&[sealed]).await.unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o750);
    }

    #[tokio::test]
    async fn fails_closed_without_a_keyring() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("credentials.json");
        let encryption = TestEncryption::new(true);
        let store = HostingAccountStore::new(&path, encryption.clone());
        let sealed = store.seal(account("github-42"), TOKEN).await.unwrap();
        store.save(std::slice::from_ref(&sealed)).await.unwrap();

        encryption.available.store(false, Ordering::Relaxed);
        assert!(!store.available().await);
        let unavailable = (
            ErrorCode::Unavailable,
            "A secure OS keyring is unavailable. Unlock your keyring or use a session-only account.".to_owned(),
        );
        assert_eq!(
            failure(&store.seal(account("github-43"), TOKEN).await.unwrap_err()),
            unavailable
        );
        assert_eq!(failure(&store.unseal(&sealed).await.unwrap_err()), unavailable);
        // A locked credential can still be listed and forgotten.
        assert_eq!(store.load().await.unwrap(), std::slice::from_ref(&sealed));
        store.save(&[]).await.unwrap();
        assert_eq!(store.load().await.unwrap(), []);

        // Encryption that is present and fails names the keyring, and never the credential.
        encryption.available.store(true, Ordering::Relaxed);
        encryption.failing.store(true, Ordering::Relaxed);
        let error = store.seal(account("github-42"), TOKEN).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::Unavailable,
                "The OS keyring could not save the credential.".to_owned()
            )
        );
        assert!(!format!("{error} {error:?}").contains(TOKEN));
        assert_eq!(
            failure(&store.unseal(&sealed).await.unwrap_err()),
            (
                ErrorCode::Unavailable,
                "The OS keyring could not unlock this account.".to_owned()
            )
        );
    }

    #[tokio::test]
    async fn rejects_corrupt_stores_without_overwriting_them() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("credentials.json");
        let store = HostingAccountStore::new(&path, TestEncryption::new(true));
        let entry = json!({
            "account": { "id": "github-42", "provider": "github", "login": "example", "storage": "keyring" },
            "secret": "c2VhbGVk",
        });
        let with = |pointer: &str, value: Value| {
            let mut changed = entry.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            json!({ "version": 1, "entries": [changed] }).to_string()
        };
        let extra = |pointer: &str, key: &str, value: Value| {
            let mut changed = entry.clone();
            changed
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(key.to_owned(), value);
            json!({ "version": 1, "entries": [changed] }).to_string()
        };
        let corrupt = [
            "{".to_owned(),
            String::new(),
            "null".to_owned(),
            "[]".to_owned(),
            "\u{feff}{\"version\":1,\"entries\":[]}".to_owned(),
            json!({ "version": 2, "entries": [] }).to_string(),
            json!({ "version": "1", "entries": [] }).to_string(),
            json!({ "version": 1 }).to_string(),
            json!({ "entries": [] }).to_string(),
            json!({ "version": 1, "entries": {} }).to_string(),
            json!({ "version": 1, "entries": [], "extra": true }).to_string(),
            // The same account twice, and an account that claims not to be saved.
            json!({ "version": 1, "entries": [entry.clone(), entry.clone()] }).to_string(),
            with("/account/storage", json!("session")),
            with("/account/storage", json!("disk")),
            with("/account/id", json!("../escape")),
            with("/account/id", json!("")),
            with("/account/provider", json!("azure")),
            with("/account/login", json!("exa mple")),
            with("/secret", json!("")),
            with("/secret", json!("s".repeat(32_769))),
            with("/secret", json!(null)),
            extra("", "token", json!(TOKEN)),
            extra("/account", "token", json!(TOKEN)),
            extra("/account", "serverUrl", json!("http://git.example")),
            extra("/account", "serverUrl", json!(null)),
            extra("/account", "authentication", json!("password")),
            extra("/account", "authentication", json!(null)),
            extra("/account", "notificationsEnabled", json!("yes")),
            extra("/account", "notificationsEnabled", json!(null)),
            json!({ "version": 1, "entries": vec![entry.clone(); 21] }).to_string(),
        ];
        for contents in corrupt {
            std::fs::write(&path, &contents).unwrap();
            let error = store.load().await.unwrap_err();
            assert_eq!(
                failure(&error),
                (ErrorCode::Unavailable, UNREADABLE.to_owned()),
                "{contents}"
            );
            assert!(!format!("{error} {error:?}").contains(TOKEN));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
        // An oversized file is refused before it is parsed.
        let oversized = format!("{}{}", json!({ "version": 1, "entries": [] }), " ".repeat(1_048_576));
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(failure(&store.load().await.unwrap_err()).1, UNREADABLE);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), oversized.len() as u64);
        // One byte less is exactly the limit.
        std::fs::write(&path, &oversized[..1_048_576]).unwrap();
        assert_eq!(store.load().await.unwrap(), []);
        // Something that is not a file at all.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(failure(&store.load().await.unwrap_err()).1, UNREADABLE);
    }

    #[tokio::test]
    async fn reads_every_optional_field_and_the_last_of_two_equal_keys() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("credentials.json");
        let store = HostingAccountStore::new(&path, TestEncryption::new(true));
        std::fs::write(
            &path,
            r#"{"version":1.0,"entries":[{"account":{"id":"gitlab-server-7","provider":"gitlab-server","serverUrl":"https://git.example:8443/lab","authentication":"oauth","login":"first","login":"a.b_c-d","storage":"keyring","notificationsEnabled":true},"secret":"c2VhbGVk"}]}"#,
        )
        .unwrap();
        let entries = store.load().await.unwrap();
        assert_eq!(
            entries[0].account,
            HostingAccount {
                id: "gitlab-server-7".to_owned(),
                provider: HostingProviderId::GitLabServer,
                server_url: Some("https://git.example:8443/lab".to_owned()),
                authentication: Some(HostingAuthentication::OAuth),
                login: "a.b_c-d".to_owned(),
                storage: HostingStorage::Keyring,
                notifications_enabled: Some(true),
            }
        );
        // Written back in the canonical field order.
        store.save(&entries).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"version":1,"entries":[{"account":{"id":"gitlab-server-7","provider":"gitlab-server","serverUrl":"https://git.example:8443/lab","authentication":"oauth","login":"a.b_c-d","storage":"keyring","notificationsEnabled":true},"secret":"c2VhbGVk"}]}"#
        );
        for entry in &entries {
            sample("hostingAccountSchema", &entry.account);
        }
    }

    #[tokio::test]
    async fn refuses_to_save_what_it_would_refuse_to_load_and_keeps_the_previous_file() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("credentials.json");
        let store = HostingAccountStore::new(&path, TestEncryption::new(true));
        let sealed = store.seal(account("github-42"), TOKEN).await.unwrap();
        store.save(std::slice::from_ref(&sealed)).await.unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let unsaved = (
            ErrorCode::Unavailable,
            "Hosting account changes could not be saved.".to_owned(),
        );
        let mut unsafe_id = sealed.clone();
        unsafe_id.account.id = "../escape".to_owned();
        let mut empty_secret = sealed.clone();
        empty_secret.secret.clear();
        let mut plain_server = sealed.clone();
        plain_server.account.server_url = Some("http://git.example".to_owned());
        for entries in [
            vec![unsafe_id],
            vec![empty_secret],
            vec![plain_server],
            vec![sealed.clone(); 21],
        ] {
            assert_eq!(failure(&store.save(&entries).await.unwrap_err()), unsaved);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        }
        // A destination that cannot be written: its directory is a file.
        let blocked = HostingAccountStore::new(path.join("credentials.json"), TestEncryption::new(true));
        assert_eq!(failure(&blocked.save(&[sealed]).await.unwrap_err()), unsaved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // Windows says about a path through a file what it says about one that is not there.
        if cfg!(not(windows)) {
            assert_eq!(failure(&blocked.load().await.unwrap_err()).1, UNREADABLE);
        }
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn accounts_saved_under_another_encryption_stay_listed_and_cannot_be_unlocked() {
        let directory = temporary_directory("gw-accounts-");
        let path = directory.path().join("credentials.json");
        // The file an earlier edition wrote: the same layout, the credential sealed by a scheme
        // this one does not read (here the "v10"/"v11" form Chromium's OS encryption produces).
        let foreign = base64::engine::general_purpose::STANDARD.encode(b"v11\x8f\x02\x99synthetic-ciphertext-bytes");
        let contents = format!(
            r#"{{"version":1,"entries":[{{"account":{{"id":"github-42","provider":"github","authentication":"token","login":"example","storage":"keyring"}},"secret":"{foreign}"}}]}}"#
        );
        std::fs::write(&path, &contents).unwrap();
        let keys = Arc::new(MemoryKeyProvider::new());
        let store = HostingAccountStore::new(&path, Arc::new(KeyringEncryption::new(keys.clone())));
        assert!(store.available().await);
        let entries = store.load().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].account.login, "example");
        sample("hostingAccountSchema", &entries[0].account);
        let error = store.unseal(&entries[0]).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::Unavailable,
                "The OS keyring could not unlock this account.".to_owned()
            )
        );
        // Nothing was rewritten by looking.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);

        // Replacing the credential seals it under the current key; the untouched entry is kept verbatim.
        let mut second = entries[0].clone();
        second.account.id = "github-43".to_owned();
        let replaced = store.seal(entries[0].account.clone(), TOKEN).await.unwrap();
        store.save(&[replaced.clone(), second.clone()]).await.unwrap();
        let reloaded = store.load().await.unwrap();
        assert_eq!(reloaded, [replaced, second]);
        assert_eq!(store.unseal(&reloaded[0]).await.unwrap(), TOKEN);
        assert_eq!(reloaded[1].secret, foreign);
        assert!(store.unseal(&reloaded[1]).await.is_err());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(TOKEN));

        // Without the key (a removed keyring entry, another user) the new credential is as locked.
        let other = HostingAccountStore::new(
            &path,
            Arc::new(KeyringEncryption::new(Arc::new(MemoryKeyProvider::new()))),
        );
        assert_eq!(
            failure(&other.unseal(&reloaded[0]).await.unwrap_err()).1,
            "The OS keyring could not unlock this account."
        );
        // A credential that is not even base64 is the same outcome, never a panic.
        let mut garbled = reloaded[0].clone();
        garbled.secret = "*** not base64 ***".to_owned();
        assert!(store.unseal(&garbled).await.is_err());
    }

    #[tokio::test]
    async fn store_and_client_work_can_be_spawned_on_other_threads() {
        use crate::hosting::github_oauth::GitHubOAuth;
        use crate::hosting::preferences_store::HostingPreferencesStore;
        use crate::hosting::secrets::SecretEncryption;
        use crate::testing::FakeHttp;
        use tokio_util::sync::CancellationToken;

        fn spawnable<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send + 'static) {
            drop(future);
        }
        let directory = temporary_directory("gw-accounts-");
        let store = Arc::new(HostingAccountStore::new(
            directory.path().join("credentials.json"),
            Arc::new(KeyringEncryption::new(Arc::new(MemoryKeyProvider::new()))),
        ));
        let preferences = Arc::new(HostingPreferencesStore::new(None));
        let oauth = Arc::new(GitHubOAuth::new("registered_public_client", Arc::new(FakeHttp::new())));
        let encryption: Arc<dyn SecretEncryption> =
            Arc::new(KeyringEncryption::new(Arc::new(MemoryKeyProvider::new())));
        spawnable({
            let store = store.clone();
            async move {
                let sealed = store.seal(account("github-42"), TOKEN).await?;
                store.save(std::slice::from_ref(&sealed)).await?;
                store.unseal(&store.load().await?[0]).await
            }
        });
        spawnable({
            let preferences = preferences.clone();
            async move {
                preferences.set_enabled("github-42", true).await?;
                preferences.remember("key", "text").await?;
                preferences.remove("github-42").await?;
                Ok::<_, Error>((preferences.enabled("a").await?, preferences.recent("key").await?))
            }
        });
        spawnable(async move {
            let cancel = CancellationToken::new();
            let mut state = oauth.begin(&cancel).await?;
            oauth.poll(&mut state, &cancel).await
        });
        spawnable(async move { encryption.available().await });
        spawnable(async move { crate::hosting::credential_file::read_credential_file(Path::new("token")).await });
    }

    #[test]
    fn accounts_serialize_as_the_contract_describes_them() {
        let session = HostingAccount {
            storage: HostingStorage::Session,
            authentication: Some(HostingAuthentication::Token),
            notifications_enabled: Some(false),
            ..account("github-42")
        };
        assert_eq!(
            sample("hostingAccountSchema", &session),
            json!({
                "id": "github-42",
                "provider": "github",
                "authentication": "token",
                "login": "example",
                "storage": "session",
                "notificationsEnabled": false,
            })
        );
        assert_eq!(
            sample("hostingAccountSchema", &account("github-42")),
            json!({ "id": "github-42", "provider": "github", "login": "example", "storage": "keyring" })
        );
        let server = HostingAccount {
            provider: HostingProviderId::BitbucketServer,
            server_url: Some("https://bb.example/bitbucket".to_owned()),
            authentication: Some(HostingAuthentication::OAuth),
            ..account("bitbucket-server-9")
        };
        let value = sample("hostingAccountSchema", &server);
        assert_eq!(value["serverUrl"], json!("https://bb.example/bitbucket"));
        assert_eq!(value["authentication"], json!("oauth"));
        assert_eq!(serde_json::from_value::<HostingAccount>(value).unwrap(), server);
        assert!(server.validate().is_ok());

        for invalid in [
            HostingAccount {
                id: "a b".to_owned(),
                ..account("x")
            },
            HostingAccount {
                id: "i".repeat(101),
                ..account("x")
            },
            HostingAccount {
                login: "user@example".to_owned(),
                ..account("x")
            },
            HostingAccount {
                server_url: Some("https://user:secret@git.example".to_owned()),
                ..account("x")
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
        for malformed in [
            json!({ "id": "a", "provider": "github", "login": "b", "storage": "keyring", "token": "c" }),
            json!({ "id": "a", "provider": "github", "login": "b", "storage": "keyring", "serverUrl": null }),
            json!({ "id": "a", "provider": "github", "login": "b" }),
            json!({ "id": "a", "provider": "GitHub", "login": "b", "storage": "keyring" }),
        ] {
            assert!(
                serde_json::from_value::<HostingAccount>(malformed.clone()).is_err(),
                "{malformed}"
            );
        }
    }
}
