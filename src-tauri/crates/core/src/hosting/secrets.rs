//! Encryption of saved credentials with a key the operating system keeps.
//!
//! An access token is written to disk only in encrypted form, and only when the key that encrypts
//! it is held by the operating system's credential store (Secret Service on Linux, Keychain on
//! macOS, Credential Manager on Windows). Without such a store [`SecretEncryption::available`] is
//! false and nothing is stored: an account can then exist for the session only.
//!
//! [`KeyringEncryption`] keeps one random 256-bit key in the store and encrypts each value with
//! AES-256-GCM under a fresh random nonce. A sealed value is
//!
//! ```text
//! "GWS1" | nonce (12 bytes) | ciphertext | tag (16 bytes)
//! ```
//!
//! where the four-byte format marker is authenticated as associated data. Anything that does not
//! have this form or does not authenticate under the current key (a value written by another
//! program, by an earlier edition of the application, or under a key that has since been removed)
//! fails to decrypt with [`SecretError::Decrypt`]; it is never a panic and never garbage.

use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::Aes256Gcm;
use async_trait::async_trait;
use base64::Engine;
use rand::rngs::OsRng;
use rand::TryRngCore;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Why a value could not be encrypted or decrypted. None of the variants carries detail: the cause
/// may involve key material or the credential store's own diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    /// No operating-system credential store holds the key.
    #[error("No operating-system credential store is available.")]
    Unavailable,
    #[error("The value could not be encrypted.")]
    Encrypt,
    /// The value was not sealed by this implementation under the current key.
    #[error("The value could not be decrypted.")]
    Decrypt,
}

/// Encrypts the credentials an account store saves.
///
/// Implementations must be backed by the operating system: `available` is true only while a value
/// encrypted now can be decrypted after a restart, and only by this user.
#[async_trait]
pub trait SecretEncryption: Send + Sync {
    /// Whether values can be encrypted and decrypted right now. May contact the credential store,
    /// which on some systems asks the user to unlock it.
    async fn available(&self) -> bool;

    async fn encrypt(&self, value: &str) -> Result<Vec<u8>, SecretError>;

    async fn decrypt(&self, value: &[u8]) -> Result<String, SecretError>;
}

/// Why the encryption key could not be obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeyStoreError {
    /// There is no credential store, or it cannot be contacted.
    #[error("The credential store cannot be reached.")]
    Unreachable,
    /// The store exists and refused: it is locked and the user did not unlock it.
    #[error("The credential store refused access.")]
    Denied,
    /// The store holds something under the key's name that is not a key. It is left as it is.
    #[error("The stored encryption key is not valid.")]
    InvalidKey,
}

/// Where the encryption key is kept. Both calls block, so [`KeyringEncryption`] makes them on a
/// thread of their own.
pub trait KeyProvider: Send + Sync + 'static {
    /// The stored key text, or `None` when the store is reachable and holds no key.
    fn load(&self) -> Result<Option<String>, KeyStoreError>;

    /// Stores the key text. Called only after [`load`](Self::load) found none.
    fn store(&self, key: &str) -> Result<(), KeyStoreError>;
}

/// The credential-store service name under which the application keeps its key.
pub const KEYRING_SERVICE: &str = "dev.gitworkbench.desktop";

/// The credential-store account name of the key that encrypts saved hosting credentials.
pub const KEYRING_ACCOUNT: &str = "credential-encryption-key";

/// The operating system's credential store, through the `keyring` crate.
#[derive(Debug, Clone)]
pub struct OsKeyProvider {
    service: String,
    account: String,
}

impl OsKeyProvider {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    /// The application's own key entry.
    pub fn application() -> Self {
        Self::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
    }

    fn entry(&self) -> Result<keyring::Entry, KeyStoreError> {
        // On a platform without a supported store the crate substitutes one that forgets
        // everything when the process ends. That is not a credential store.
        let persistence = keyring::default::default_credential_builder().persistence();
        if !matches!(persistence, keyring::credential::CredentialPersistence::UntilDelete) {
            return Err(KeyStoreError::Unreachable);
        }
        keyring::Entry::new(&self.service, &self.account).map_err(classify)
    }

    #[cfg(test)]
    fn delete(&self) -> Result<(), KeyStoreError> {
        self.entry()?.delete_credential().map_err(classify)
    }
}

fn classify(error: keyring::Error) -> KeyStoreError {
    match error {
        keyring::Error::NoStorageAccess(_) => KeyStoreError::Denied,
        // More than one entry answers to the name, or the entry is not text: neither is our key.
        keyring::Error::BadEncoding(_) | keyring::Error::Ambiguous(_) => KeyStoreError::InvalidKey,
        _ => KeyStoreError::Unreachable,
    }
}

impl KeyProvider for OsKeyProvider {
    fn load(&self) -> Result<Option<String>, KeyStoreError> {
        match self.entry()?.get_password() {
            Ok(key) => Ok(Some(key)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(classify(error)),
        }
    }

    fn store(&self, key: &str) -> Result<(), KeyStoreError> {
        self.entry()?.set_password(key).map_err(classify)
    }
}

/// Marks a value sealed by [`KeyringEncryption`], format version 1.
const FORMAT_V1: [u8; 4] = *b"GWS1";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

/// How long a failure to obtain the key is remembered before the store is contacted again. A
/// locked store asks the user to unlock it on every attempt, and callers check availability
/// often.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

fn decode_key(text: &str) -> Result<[u8; KEY_BYTES], KeyStoreError> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()
        .and_then(|bytes| <[u8; KEY_BYTES]>::try_from(bytes).ok())
        .ok_or(KeyStoreError::InvalidKey)
}

/// Returns the stored key, creating it on first use.
///
/// An entry that is not a key is never replaced: values sealed under the real key may still exist,
/// and the entry may not be ours to overwrite. A new key is used only after the store returned it
/// again, so no value is ever sealed under a key that would be gone after a restart.
fn obtain_key(provider: &dyn KeyProvider) -> Result<[u8; KEY_BYTES], KeyStoreError> {
    if let Some(stored) = provider.load()? {
        return decode_key(&stored);
    }
    let mut key = [0_u8; KEY_BYTES];
    OsRng.try_fill_bytes(&mut key).map_err(|_| KeyStoreError::Unreachable)?;
    provider.store(&base64::engine::general_purpose::STANDARD.encode(key))?;
    match provider.load()? {
        Some(stored) => decode_key(&stored),
        None => Err(KeyStoreError::Unreachable),
    }
}

/// Runs blocking credential-store work on a thread of its own and waits for it without blocking
/// the caller's runtime. The store's client library drives its own event loop while it blocks, so
/// it must never run on a thread that is executing asynchronous tasks.
async fn on_store_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("credential-store".to_owned())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .ok()?;
    receiver.await.ok()
}

enum KeyState {
    Unknown,
    Ready(Arc<Aes256Gcm>),
    Failed(Instant),
}

/// AES-256-GCM under a key kept by a [`KeyProvider`].
///
/// The key is fetched (or created) the first time it is needed and then held in memory for the
/// life of the process. A failed attempt is remembered for half a minute, after which the store is
/// asked again, so unlocking the keyring makes saved accounts usable without a restart.
pub struct KeyringEncryption {
    provider: Arc<dyn KeyProvider>,
    retry_after_failure: Duration,
    state: Mutex<KeyState>,
}

impl KeyringEncryption {
    pub fn new(provider: Arc<dyn KeyProvider>) -> Self {
        Self {
            provider,
            retry_after_failure: RETRY_AFTER_FAILURE,
            state: Mutex::new(KeyState::Unknown),
        }
    }

    /// Encryption under the application's key in the operating system's credential store.
    pub fn os_backed() -> Self {
        Self::new(Arc::new(OsKeyProvider::application()))
    }

    /// Changes how long a failure to obtain the key is remembered.
    pub fn with_retry_interval(mut self, interval: Duration) -> Self {
        self.retry_after_failure = interval;
        self
    }

    async fn cipher(&self) -> Result<Arc<Aes256Gcm>, SecretError> {
        // Held across the store call: concurrent callers share one attempt and one unlock prompt.
        let mut state = self.state.lock().await;
        match &*state {
            KeyState::Ready(cipher) => return Ok(cipher.clone()),
            KeyState::Failed(at) if at.elapsed() < self.retry_after_failure => return Err(SecretError::Unavailable),
            _ => {}
        }
        let provider = self.provider.clone();
        let cipher = on_store_thread(move || obtain_key(provider.as_ref()))
            .await
            .and_then(Result::ok)
            .and_then(|key| Aes256Gcm::new_from_slice(&key).ok());
        match cipher {
            Some(cipher) => {
                let cipher = Arc::new(cipher);
                *state = KeyState::Ready(cipher.clone());
                Ok(cipher)
            }
            None => {
                *state = KeyState::Failed(Instant::now());
                Err(SecretError::Unavailable)
            }
        }
    }
}

fn seal(cipher: &Aes256Gcm, plaintext: &[u8]) -> Result<Vec<u8>, SecretError> {
    let mut nonce = [0_u8; NONCE_BYTES];
    OsRng.try_fill_bytes(&mut nonce).map_err(|_| SecretError::Encrypt)?;
    let ciphertext = cipher
        .encrypt(
            &nonce.into(),
            Payload {
                msg: plaintext,
                aad: &FORMAT_V1,
            },
        )
        .map_err(|_| SecretError::Encrypt)?;
    let mut sealed = Vec::with_capacity(FORMAT_V1.len() + NONCE_BYTES + ciphertext.len());
    sealed.extend_from_slice(&FORMAT_V1);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

fn open(cipher: &Aes256Gcm, sealed: &[u8]) -> Result<String, SecretError> {
    let rest = sealed.strip_prefix(&FORMAT_V1).ok_or(SecretError::Decrypt)?;
    if rest.len() < NONCE_BYTES + TAG_BYTES {
        return Err(SecretError::Decrypt);
    }
    let (nonce, ciphertext) = rest.split_at(NONCE_BYTES);
    let nonce = <[u8; NONCE_BYTES]>::try_from(nonce).map_err(|_| SecretError::Decrypt)?;
    let plaintext = cipher
        .decrypt(
            &nonce.into(),
            Payload {
                msg: ciphertext,
                aad: &FORMAT_V1,
            },
        )
        .map_err(|_| SecretError::Decrypt)?;
    String::from_utf8(plaintext).map_err(|_| SecretError::Decrypt)
}

#[async_trait]
impl SecretEncryption for KeyringEncryption {
    async fn available(&self) -> bool {
        self.cipher().await.is_ok()
    }

    async fn encrypt(&self, value: &str) -> Result<Vec<u8>, SecretError> {
        let cipher = self.cipher().await?;
        seal(&cipher, value.as_bytes())
    }

    async fn decrypt(&self, value: &[u8]) -> Result<String, SecretError> {
        let cipher = self.cipher().await?;
        open(&cipher, value)
    }
}

/// A key provider that keeps the key in memory, for tests. It is not a credential store: a key it
/// holds is gone when it is dropped.
#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
pub struct MemoryKeyProvider {
    state: std::sync::Mutex<MemoryKeyState>,
}

#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
struct MemoryKeyState {
    key: Option<String>,
    failure: Option<KeyStoreError>,
    discard_writes: bool,
    loads: usize,
    stores: usize,
}

#[cfg(any(test, feature = "testing"))]
impl MemoryKeyProvider {
    /// A reachable store without a key.
    pub fn new() -> Self {
        Self::default()
    }

    /// A store that already holds `key` (base64 of 32 bytes for a valid key).
    pub fn with_key(key: impl Into<String>) -> Self {
        let provider = Self::default();
        provider.lock().key = Some(key.into());
        provider
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryKeyState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Makes every later call fail with `failure`, or work again with `None`.
    pub fn fail_with(&self, failure: Option<KeyStoreError>) {
        self.lock().failure = failure;
    }

    /// Makes the store accept writes without keeping them.
    pub fn discard_writes(&self, discard: bool) {
        self.lock().discard_writes = discard;
    }

    /// The key text the store holds.
    pub fn key(&self) -> Option<String> {
        self.lock().key.clone()
    }

    /// Removes the key, as deleting the entry from the credential store would.
    pub fn forget(&self) {
        self.lock().key = None;
    }

    pub fn load_count(&self) -> usize {
        self.lock().loads
    }

    pub fn store_count(&self) -> usize {
        self.lock().stores
    }
}

#[cfg(any(test, feature = "testing"))]
impl KeyProvider for MemoryKeyProvider {
    fn load(&self) -> Result<Option<String>, KeyStoreError> {
        let mut state = self.lock();
        state.loads += 1;
        match state.failure {
            Some(failure) => Err(failure),
            None => Ok(state.key.clone()),
        }
    }

    fn store(&self, key: &str) -> Result<(), KeyStoreError> {
        let mut state = self.lock();
        state.stores += 1;
        if let Some(failure) = state.failure {
            return Err(failure);
        }
        if !state.discard_writes {
            state.key = Some(key.to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Arc<MemoryKeyProvider>, KeyringEncryption) {
        let provider = Arc::new(MemoryKeyProvider::new());
        let encryption = KeyringEncryption::new(provider.clone());
        (provider, encryption)
    }

    #[tokio::test]
    async fn a_key_is_created_once_and_values_round_trip() {
        let (provider, encryption) = fixture();
        assert_eq!(provider.key(), None);
        assert!(encryption.available().await);
        let key = provider.key().expect("the key is stored");
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(&key).unwrap().len(),
            32
        );
        for value in ["synthetic_token_value", "", "pässwörd 🔑", &"x".repeat(16_384)] {
            let sealed = encryption.encrypt(value).await.unwrap();
            assert_eq!(encryption.decrypt(&sealed).await.unwrap(), value);
        }
        // The key is fetched once and then kept in memory.
        assert_eq!((provider.store_count(), provider.load_count()), (1, 2));
        assert_eq!(provider.key(), Some(key));
    }

    #[tokio::test]
    async fn the_sealed_format_is_versioned_and_never_contains_the_plaintext() {
        let (_, encryption) = fixture();
        let token = "synthetic_token_value";
        let sealed = encryption.encrypt(token).await.unwrap();
        assert_eq!(&sealed[..4], b"GWS1");
        assert_eq!(sealed.len(), 4 + 12 + token.len() + 16);
        assert!(!sealed.windows(token.len()).any(|window| window == token.as_bytes()));
        // A fresh nonce for every value: the same plaintext never seals to the same bytes.
        let again = encryption.encrypt(token).await.unwrap();
        assert_ne!(sealed[4..16], again[4..16]);
        assert_ne!(sealed, again);
    }

    #[tokio::test]
    async fn the_format_is_readable_with_the_stored_key_alone() {
        // Pins the on-disk format: marker, nonce, then ciphertext and tag, with the marker as
        // associated data, under the base64 key the store holds.
        let key = [7_u8; 32];
        let provider = Arc::new(MemoryKeyProvider::with_key(
            base64::engine::general_purpose::STANDARD.encode(key),
        ));
        let encryption = KeyringEncryption::new(provider.clone());
        let sealed = encryption.encrypt("synthetic_token_value").await.unwrap();
        assert_eq!(provider.store_count(), 0, "an existing key is used, not replaced");
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce = <[u8; 12]>::try_from(&sealed[4..16]).unwrap();
        let plaintext = cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: &sealed[16..],
                    aad: b"GWS1",
                },
            )
            .unwrap();
        assert_eq!(plaintext, b"synthetic_token_value");

        let mut foreign = b"GWS1".to_vec();
        foreign.extend_from_slice(&[9_u8; 12]);
        foreign.extend(
            cipher
                .encrypt(
                    &[9_u8; 12].into(),
                    Payload {
                        msg: b"written elsewhere",
                        aad: b"GWS1",
                    },
                )
                .unwrap(),
        );
        assert_eq!(encryption.decrypt(&foreign).await.unwrap(), "written elsewhere");
    }

    #[tokio::test]
    async fn tampering_with_any_part_is_detected() {
        let (_, encryption) = fixture();
        let sealed = encryption.encrypt("synthetic_token_value").await.unwrap();
        for index in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[index] ^= 0x01;
            assert_eq!(
                encryption.decrypt(&changed).await,
                Err(SecretError::Decrypt),
                "byte {index}"
            );
        }
        for length in 0..sealed.len() {
            assert_eq!(
                encryption.decrypt(&sealed[..length]).await,
                Err(SecretError::Decrypt),
                "length {length}"
            );
        }
        let mut extended = sealed.clone();
        extended.push(0);
        assert_eq!(encryption.decrypt(&extended).await, Err(SecretError::Decrypt));
    }

    #[tokio::test]
    async fn the_version_marker_is_authenticated() {
        // A value sealed without the marker as associated data must not open, even though its
        // bytes carry the marker: the marker cannot be attached to other ciphertext.
        let key = [3_u8; 32];
        let provider = Arc::new(MemoryKeyProvider::with_key(
            base64::engine::general_purpose::STANDARD.encode(key),
        ));
        let encryption = KeyringEncryption::new(provider);
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        for aad in [&b""[..], &b"GWS2"[..]] {
            let mut forged = b"GWS1".to_vec();
            forged.extend_from_slice(&[5_u8; 12]);
            forged.extend(
                cipher
                    .encrypt(&[5_u8; 12].into(), Payload { msg: b"token", aad })
                    .unwrap(),
            );
            assert_eq!(encryption.decrypt(&forged).await, Err(SecretError::Decrypt));
        }
    }

    #[tokio::test]
    async fn values_from_other_implementations_cannot_be_decrypted_and_never_panic() {
        let (_, encryption) = fixture();
        assert!(encryption.available().await);
        let mut chromium_linux = b"v11".to_vec();
        chromium_linux.extend_from_slice(&[0x5a; 32]);
        let mut chromium_legacy = b"v10".to_vec();
        chromium_legacy.extend_from_slice(&[0xa5; 48]);
        let mut windows_dpapi = vec![0x01, 0x00, 0x00, 0x00, 0xd0, 0x8c, 0x9d, 0xdf, 0x01, 0x15, 0xd1, 0x11];
        windows_dpapi.extend_from_slice(&[0x11; 200]);
        for foreign in [
            chromium_linux,
            chromium_legacy,
            windows_dpapi,
            Vec::new(),
            b"GWS1".to_vec(),
            b"GWS".to_vec(),
            b"synthetic_token_value".to_vec(),
            vec![0xff; 4096],
        ] {
            assert_eq!(encryption.decrypt(&foreign).await, Err(SecretError::Decrypt));
        }
    }

    #[tokio::test]
    async fn a_value_sealed_under_another_key_cannot_be_decrypted() {
        let (provider, first) = fixture();
        let sealed = first.encrypt("synthetic_token_value").await.unwrap();
        // A second instance over the same store reads the same key: this is a restart.
        let restarted = KeyringEncryption::new(provider.clone());
        assert_eq!(restarted.decrypt(&sealed).await.unwrap(), "synthetic_token_value");
        // After the entry was deleted a new key is created, and the old value is lost for good.
        provider.forget();
        let replaced = KeyringEncryption::new(provider.clone());
        assert_eq!(replaced.decrypt(&sealed).await, Err(SecretError::Decrypt));
        assert_eq!(provider.store_count(), 2);
    }

    #[tokio::test]
    async fn text_that_is_not_utf8_is_refused_after_decryption() {
        let key = [1_u8; 32];
        let provider = Arc::new(MemoryKeyProvider::with_key(
            base64::engine::general_purpose::STANDARD.encode(key),
        ));
        let encryption = KeyringEncryption::new(provider);
        let sealed = seal(&Aes256Gcm::new_from_slice(&key).unwrap(), &[0xff, 0xfe, 0x80]).unwrap();
        assert_eq!(encryption.decrypt(&sealed).await, Err(SecretError::Decrypt));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_encrypted_while_the_store_cannot_be_reached() {
        for failure in [KeyStoreError::Unreachable, KeyStoreError::Denied] {
            let (provider, encryption) = fixture();
            provider.fail_with(Some(failure));
            assert!(!encryption.available().await);
            assert_eq!(encryption.encrypt("token").await, Err(SecretError::Unavailable));
            assert_eq!(encryption.decrypt(b"GWS1").await, Err(SecretError::Unavailable));
            assert_eq!(provider.store_count(), 0);
            // The failure is remembered briefly, so repeated checks do not reach the store (and
            // do not ask the user to unlock it) again and again.
            assert_eq!(provider.load_count(), 1);
            provider.fail_with(None);
            tokio::time::advance(Duration::from_secs(29)).await;
            assert!(!encryption.available().await);
            assert_eq!(provider.load_count(), 1);
            // Once the store answers again, encryption becomes available without a restart.
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(encryption.available().await);
            let sealed = encryption.encrypt("token").await.unwrap();
            assert_eq!(encryption.decrypt(&sealed).await.unwrap(), "token");
            // Once the key is in memory a store that goes away no longer matters.
            provider.fail_with(Some(failure));
            assert!(encryption.available().await);
        }
    }

    #[tokio::test]
    async fn a_stored_entry_that_is_not_a_key_is_left_alone() {
        for invalid in [
            "",
            "not base64 !",
            "c2hvcnQ=",
            &base64::engine::general_purpose::STANDARD.encode([1_u8; 31]),
            &base64::engine::general_purpose::STANDARD.encode([1_u8; 33]),
        ] {
            let provider = Arc::new(MemoryKeyProvider::with_key(invalid));
            let encryption = KeyringEncryption::new(provider.clone());
            assert!(!encryption.available().await, "{invalid:?}");
            assert_eq!(encryption.encrypt("token").await, Err(SecretError::Unavailable));
            assert_eq!(provider.store_count(), 0, "{invalid:?} must not be overwritten");
            assert_eq!(provider.key().as_deref(), Some(invalid));
        }
    }

    #[tokio::test]
    async fn a_key_the_store_did_not_keep_is_never_used() {
        let (provider, encryption) = fixture();
        provider.discard_writes(true);
        assert!(!encryption.available().await);
        assert_eq!(encryption.encrypt("token").await, Err(SecretError::Unavailable));
        assert_eq!(provider.store_count(), 1);
    }

    #[tokio::test]
    async fn concurrent_first_uses_share_one_key() {
        let (provider, encryption) = fixture();
        let encryption = Arc::new(encryption);
        let tasks: Vec<_> = (0..8)
            .map(|index| {
                let encryption = encryption.clone();
                tokio::spawn(async move { encryption.encrypt(&format!("token-{index}")).await.unwrap() })
            })
            .collect();
        for (index, task) in tasks.into_iter().enumerate() {
            let sealed = task.await.unwrap();
            assert_eq!(encryption.decrypt(&sealed).await.unwrap(), format!("token-{index}"));
        }
        assert_eq!(provider.store_count(), 1);
    }

    #[tokio::test]
    async fn store_errors_are_classified_without_detail() {
        let denied = keyring::Error::NoStorageAccess("the collection is locked".into());
        assert_eq!(classify(denied), KeyStoreError::Denied);
        let failed = keyring::Error::PlatformFailure("no session bus".into());
        assert_eq!(classify(failed), KeyStoreError::Unreachable);
        assert_eq!(
            classify(keyring::Error::BadEncoding(vec![0xff])),
            KeyStoreError::InvalidKey
        );
        assert_eq!(
            classify(keyring::Error::Ambiguous(Vec::new())),
            KeyStoreError::InvalidKey
        );
        assert_eq!(
            classify(keyring::Error::TooLong("user".into(), 1)),
            KeyStoreError::Unreachable
        );
    }

    /// Writes a throwaway entry to the operating system's credential store and removes it again.
    /// It may raise an unlock prompt on the desktop, so it never runs by default.
    #[tokio::test]
    #[ignore = "talks to the user's real credential store; run explicitly"]
    async fn the_operating_system_store_keeps_the_key_between_instances() {
        let provider = OsKeyProvider::new(
            format!("dev.gitworkbench.desktop.test-{}", uuid::Uuid::new_v4()),
            "credential-encryption-key",
        );
        let first = KeyringEncryption::new(Arc::new(provider.clone()));
        if !first.available().await {
            println!("note: no operating-system credential store is reachable on this machine; skipped");
            return;
        }
        let sealed = first.encrypt("synthetic_token_value").await.unwrap();
        let second = KeyringEncryption::new(Arc::new(provider.clone()));
        let opened = second.decrypt(&sealed).await;
        let removed = on_store_thread(move || provider.delete()).await;
        assert_eq!(opened.unwrap(), "synthetic_token_value");
        assert_eq!(removed, Some(Ok(())));
    }
}
