//! The seam between the Git runner and the accounts that can answer a credential request.
//!
//! The runner knows only these traits. The broker that implements them opens a private,
//! per-operation channel for Git's credential helper, so a token never appears in argv, the
//! environment, Git configuration or a temporary file.

use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::error::{BackendError, Result};
use crate::process::ChunkCallback;

/// Offers application-managed credentials to network Git commands.
#[async_trait]
pub trait CredentialBridge: Send + Sync {
    /// Whether any connected account could answer. Checked before a channel is opened.
    async fn available(&self) -> bool;
    /// Opens the private channel for one Git invocation.
    async fn open(&self) -> Result<Arc<dyn CredentialSession>>;
}

/// One open credential channel. It lives exactly as long as the Git process it serves.
#[async_trait]
pub trait CredentialSession: Send + Sync {
    /// `-c` options that point Git's helper at this channel, inserted before the Git command.
    fn args(&self) -> Vec<String>;
    /// Environment the helper needs to find and authenticate to the channel.
    fn env(&self) -> Vec<(String, OsString)>;
    /// Replaces every secret this channel handed out with `<redacted>`.
    fn redact(&self, value: &str) -> String;
    /// Length of the longest suffix of `value` that could be the beginning of a secret.
    fn retain(&self, value: &str) -> usize;
    /// An expected failure raised while answering (for example a revoked account).
    fn failure(&self) -> Option<BackendError>;
    /// Closes the channel and removes anything it created. Closing twice is harmless.
    async fn close(&self);
}

/// Redacts progress output that arrives in chunks.
///
/// A secret, or an `Authorization` value, can be split across two chunks. Text that might be the
/// start of a secret is held back until the next chunk shows whether it is one.
pub struct CredentialProgress {
    session: Arc<dyn CredentialSession>,
    emit: Option<ChunkCallback>,
    pending: Mutex<String>,
}

fn boundary_before(value: &str, mut index: usize) -> usize {
    while !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

impl CredentialProgress {
    pub fn new(session: Arc<dyn CredentialSession>, emit: Option<ChunkCallback>) -> Self {
        Self {
            session,
            emit,
            pending: Mutex::new(String::new()),
        }
    }

    pub fn write(&self, value: &str) {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.push_str(value);
        *pending = self.session.redact(&pending);
        let retained = self.session.retain(&pending).min(pending.len());
        let split = boundary_before(&pending, pending.len() - retained);
        if split > 0 {
            if let Some(emit) = &self.emit {
                emit(&pending[..split]);
            }
            pending.drain(..split);
        }
    }

    pub fn flush(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let value = self.session.redact(&pending);
        let retained = self.session.retain(&value).min(value.len());
        if let Some(emit) = &self.emit {
            if retained > 0 {
                let split = boundary_before(&value, value.len() - retained);
                emit(&format!("{}<redacted>", &value[..split]));
            } else if !value.is_empty() {
                emit(&value);
            }
        }
        pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedSecret(&'static str);

    #[async_trait]
    impl CredentialSession for FixedSecret {
        fn args(&self) -> Vec<String> {
            Vec::new()
        }
        fn env(&self) -> Vec<(String, OsString)> {
            Vec::new()
        }
        fn redact(&self, value: &str) -> String {
            value.replace(self.0, "<redacted>")
        }
        fn retain(&self, value: &str) -> usize {
            (1..self.0.len())
                .rev()
                .find(|length| value.ends_with(&self.0[..*length]))
                .unwrap_or(0)
        }
        fn failure(&self) -> Option<BackendError> {
            None
        }
        async fn close(&self) {}
    }

    fn collector() -> (Arc<Mutex<String>>, ChunkCallback) {
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&seen);
        (seen, Arc::new(move |text: &str| sink.lock().unwrap().push_str(text)))
    }

    #[test]
    fn a_secret_split_across_chunks_is_never_emitted() {
        let (seen, emit) = collector();
        let progress = CredentialProgress::new(Arc::new(FixedSecret("s3cr3t-token")), Some(emit));
        progress.write("remote: using s3cr");
        progress.write("3t-token for auth\n");
        progress.flush();
        assert_eq!(*seen.lock().unwrap(), "remote: using <redacted> for auth\n");
    }

    #[test]
    fn an_unfinished_prefix_is_redacted_when_the_stream_ends() {
        let (seen, emit) = collector();
        let progress = CredentialProgress::new(Arc::new(FixedSecret("s3cr3t-token")), Some(emit));
        progress.write("fatal: s3cr3t");
        progress.flush();
        assert_eq!(*seen.lock().unwrap(), "fatal: <redacted>");
    }
}
