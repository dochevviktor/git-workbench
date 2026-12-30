//! The diffs and investigations (history, file history, blame) a window has in flight.
//!
//! The window may name such a read. A newer read with the same name ends the older one, the
//! window can cancel it by name, and closing the tab, reloading the document, closing the window
//! and shutting down end every read in their scope.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::backend::{Backend, Extension};
use crate::error::{Error, GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::OwnerId;

/// How many named diffs, and how many investigations, one tab of a window may have in flight.
const READS_PER_TAB: usize = 4;
/// How long an investigation may take before it is cancelled.
const INVESTIGATION_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadKind {
    Diff,
    Investigation,
}

struct Entry {
    serial: u64,
    kind: ReadKind,
    owner_id: OwnerId,
    repository_id: String,
    read_id: Option<String>,
    cancel: CancellationToken,
}

impl Entry {
    fn is_named(&self, kind: ReadKind, owner_id: OwnerId, repository_id: &str, read_id: &str) -> bool {
        self.kind == kind
            && self.owner_id == owner_id
            && self.repository_id == repository_id
            && self.read_id.as_deref() == Some(read_id)
    }
}

#[derive(Default)]
struct Table {
    sequence: u64,
    entries: Vec<Entry>,
}

#[derive(Default)]
pub(super) struct Reads {
    table: Mutex<Table>,
}

impl Extension for Reads {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self::default()
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.end(|entry| entry.owner_id == owner_id && entry.repository_id == repository_id);
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.end(|entry| entry.owner_id == owner_id);
    }

    fn document_loading(&self, owner_id: OwnerId) {
        self.end(|entry| entry.owner_id == owner_id);
    }

    fn shutdown(&self) {
        self.end(|_| true);
    }
}

impl Reads {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self, ends: impl Fn(&Entry) -> bool) {
        for entry in self.table().entries.iter().filter(|entry| ends(entry)) {
            entry.cancel.cancel();
        }
    }

    /// Cancels the read the window named `read_id`; one that has ended is not missed.
    pub(super) fn cancel(&self, kind: ReadKind, owner_id: OwnerId, repository_id: &str, read_id: &str) {
        self.end(|entry| entry.is_named(kind, owner_id, repository_id, read_id));
    }

    /// Enters a read, ending the one that has its name. Fails with `UNAVAILABLE` when the tab has
    /// too many of the kind in flight.
    pub(super) fn begin(
        self: &Arc<Self>,
        kind: ReadKind,
        owner_id: OwnerId,
        repository_id: &str,
        read_id: Option<&str>,
    ) -> Result<ActiveRead> {
        let mut table = self.table();
        let before = table.entries.len();
        if let Some(read_id) = read_id {
            table.entries.retain(|entry| {
                let superseded = entry.is_named(kind, owner_id, repository_id, read_id);
                if superseded {
                    entry.cancel.cancel();
                }
                !superseded
            });
        }
        let replaces = table.entries.len() < before;
        let of_tab = || {
            let entries = table.entries.iter();
            entries.filter(|entry| {
                entry.kind == kind && entry.owner_id == owner_id && entry.repository_id == repository_id
            })
        };
        match kind {
            // A cancelled diff holds its place until it has ended.
            ReadKind::Diff if !replaces && of_tab().count() >= READS_PER_TAB => {
                return Err(Error::unavailable(
                    "Too many diff reads are in progress. Cancel a read and try again.",
                ));
            }
            ReadKind::Investigation
                if of_tab().filter(|entry| !entry.cancel.is_cancelled()).count() >= READS_PER_TAB =>
            {
                return Err(Error::unavailable("Cancel an investigation before starting another."));
            }
            _ => {}
        }
        table.sequence += 1;
        let serial = table.sequence;
        let cancel = CancellationToken::new();
        table.entries.push(Entry {
            serial,
            kind,
            owner_id,
            repository_id: repository_id.to_owned(),
            read_id: read_id.map(str::to_owned),
            cancel: cancel.clone(),
        });
        Ok(ActiveRead {
            reads: Arc::clone(self),
            serial,
            cancel,
        })
    }
}

/// One read in flight. Dropping it takes the read out of the table.
pub(super) struct ActiveRead {
    reads: Arc<Reads>,
    serial: u64,
    cancel: CancellationToken,
}

impl Drop for ActiveRead {
    fn drop(&mut self) {
        self.reads.table().entries.retain(|entry| entry.serial != self.serial);
    }
}

impl ActiveRead {
    pub(super) fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// A Git whose every command ends with this read.
    pub(super) fn runner(&self, backend: &Backend) -> ReadRunner {
        ReadRunner {
            inner: backend.runner(),
            cancel: self.token(),
        }
    }

    /// Runs an investigation. One that takes too long is cancelled and fails with a timeout.
    pub(super) async fn within_limit<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => return result,
            () = tokio::time::sleep(INVESTIGATION_LIMIT) => {}
        }
        let too_slow = !self.cancel.is_cancelled();
        self.cancel.cancel();
        match work.await {
            Err(error) if too_slow && error.is_cancelled() => Err(GitError::Timeout.into()),
            result => result,
        }
    }
}

/// Runs Git for one read: every command carries the read's cancellation.
pub(super) struct ReadRunner {
    inner: Arc<dyn GitRun>,
    cancel: CancellationToken,
}

#[async_trait]
impl GitRun for ReadRunner {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.inner.run(args, options.cancel(Some(self.cancel.clone()))).await
    }
}
