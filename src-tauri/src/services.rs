//! What the backend is built on that differs between the application and a test build.
//!
//! `connect.rs` builds the core's services from these two functions and from nothing else of
//! their kind:
//!
//! - [`key_provider`] is where the key that seals stored credentials lives (hosting accounts, AI
//!   keys). The backend builds its sealing code on it. In the application it is the system's
//!   credential store (`OsKeyProvider::application()`), constructed here and nowhere else in this
//!   crate. In a build with the `e2e` feature it is a `MemoryKeyProvider`: the system's credential
//!   store is not constructed and no secret service is contacted.
//! - [`secret_encryption`] is the sealing code on that same kind of key, for a caller that needs
//!   the `Arc<dyn SecretEncryption>` itself.
//! - [`http_transport`] takes the production transport (`ReqwestTransport`) and returns the
//!   `SharedHttp` the services get. In the application that is the transport itself. In a build
//!   with the `e2e` feature it is confined to loopback and can be pointed at the test's fake
//!   server (`e2e/http.rs`).
//!
//! Call each once and share the result: every call of [`secret_encryption`] in the application
//! makes a store with its own cached key.

use std::sync::Arc;

use git_workbench_core::hosting::secrets::{KeyProvider, KeyringEncryption, SecretEncryption};
use git_workbench_core::http::SharedHttp;

/// Where the key that seals stored credentials is kept.
pub fn key_provider() -> Arc<dyn KeyProvider> {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::key_provider()
    }
    #[cfg(not(feature = "e2e"))]
    {
        // The key lives in the system's credential store. Nothing is contacted until the first
        // credential is sealed or opened.
        Arc::new(git_workbench_core::hosting::secrets::OsKeyProvider::application())
    }
}

/// The encryption of stored credentials, on [`key_provider`]'s key.
pub fn secret_encryption() -> Arc<dyn SecretEncryption> {
    Arc::new(KeyringEncryption::new(key_provider()))
}

/// The HTTP transport of the backend, given the production one.
pub fn http_transport(production: SharedHttp) -> SharedHttp {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::confined_http(production)
    }
    #[cfg(not(feature = "e2e"))]
    {
        production
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_sources(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }

    /// Lines of code, without comments: a note about the system store is not a use of it.
    fn code(source: &str) -> String {
        source
            .lines()
            .map(|line| line.split("//").next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_system_credential_store_is_constructed_in_one_place_and_not_in_a_test_build() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut sources = Vec::new();
        rust_sources(&root.join("src"), &mut sources);
        rust_sources(&root.join("examples"), &mut sources);
        assert!(sources.len() > 15, "the shell's sources were not found");

        let system_store = ["os_backed", "OsKeyProvider"];
        let mut users: Vec<String> = sources
            .iter()
            .filter(|path| {
                let text = code(&std::fs::read_to_string(path).unwrap());
                // This test names them too; it is the one file allowed to.
                system_store.iter().any(|name| text.contains(name))
            })
            .map(|path| path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        users.sort();
        assert_eq!(users, ["src/services.rs"]);

        // In this file the store is constructed once, behind `not(feature = "e2e")`.
        let own = code(include_str!("services.rs"));
        let production = own.split("mod tests").next().unwrap();
        assert_eq!(production.matches("os_backed").count(), 0);
        assert_eq!(production.matches("OsKeyProvider").count(), 1);
        let before = production.split("OsKeyProvider").next().unwrap();
        let gate = before.rfind("#[cfg(not(feature = \"e2e\"))]").expect("the gate");
        assert!(
            !before[gate..].contains("#[cfg(feature = \"e2e\")]"),
            "the system store must stay behind the gate"
        );
    }

    #[cfg(feature = "e2e")]
    #[tokio::test]
    async fn a_test_build_seals_credentials_with_a_key_in_memory() {
        let encryption = super::secret_encryption();
        assert!(encryption.available().await);
        let sealed = encryption.encrypt("a token").await.unwrap();
        assert_eq!(encryption.decrypt(&sealed).await.unwrap(), "a token");
    }
}
