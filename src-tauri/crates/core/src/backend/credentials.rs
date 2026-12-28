//! The credentials Git asks the application for.
//!
//! The Git runner is built before the backend, and the accounts that answer its credential
//! requests belong to the hosting slice, which is built after it. [`AccountCredentials`] is the
//! source the runner is given: nothing is available from it until the slice connects its
//! accounts, and every question is passed on from then on.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::error::Result;
use crate::git::credential_broker::{Credential, CredentialContext, CredentialSource};

/// The credential source of the backend's Git runner, connected to the accounts after both exist.
///
/// The shell creates one, builds the runner's credential bridge on it and passes the same one in
/// [`BackendOptions::git_credentials`](super::BackendOptions::git_credentials). The hosting slice
/// connects its accounts through [`Backend::git_credentials`](super::Backend::git_credentials).
#[derive(Default)]
pub struct AccountCredentials {
    source: Mutex<Option<Arc<dyn CredentialSource>>>,
}

impl AccountCredentials {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Connects the accounts that answer from now on.
    ///
    /// # Panics
    ///
    /// When accounts are already connected: two sources answering Git is a programming error
    /// that must fail at startup.
    pub fn connect(&self, source: Arc<dyn CredentialSource>) {
        let mut connected = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(connected.is_none(), "The Git credentials are connected twice");
        *connected = Some(source);
    }

    /// Lets go of the accounts, which may hold the backend. Nothing is available afterwards.
    pub(super) fn disconnect(&self) {
        *self.source.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn connected(&self) -> Option<Arc<dyn CredentialSource>> {
        self.source.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

#[async_trait]
impl CredentialSource for AccountCredentials {
    async fn available(&self) -> bool {
        match self.connected() {
            Some(source) => source.available().await,
            None => false,
        }
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        match self.connected() {
            Some(source) => source.scopes().await,
            None => Ok(Vec::new()),
        }
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        match self.connected() {
            Some(source) => source.get(context).await,
            None => Ok(None),
        }
    }
}
