//! Owns long-running Git work.
//!
//! A caller receives an accepted record immediately and the operation continues in the background:
//! progress and completion arrive as events, and the state stays queryable after every listener has
//! gone. Nothing here retries on its own, because a network write whose outcome is unknown must not
//! be repeated.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use rand::RngCore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::clock::{iso_timestamp, system_clock, Clock};
use crate::dto::{
    FailureReason, OperationKind, OperationProgress, OperationResult, OperationSource, OperationStatus,
    RepositoryOperation,
};
use crate::error::{Result, GIT_CANCELLED};
use crate::git::sanitize_git_output;
use crate::ipc::FailureLog;
use crate::text::{tail_utf16, truncate_utf16, utf16_len};

/// Operations kept per window after they finish, so a reopened activity list still shows them.
const HISTORY_LIMIT: usize = 50;
const OUTPUT_LIMIT: usize = 64 * 1024;

/// External tools that may be open at the same time, in all windows together.
const OPEN_TOOL_LIMIT: usize = 8;

/// Window identity: the shell assigns one number per window for its whole lifetime.
pub type OwnerId = u32;

#[derive(Debug, Clone)]
pub struct OperationDescriptor {
    pub owner_id: OwnerId,
    pub repository_id: String,
    pub kind: OperationKind,
    pub source: OperationSource,
    pub title: String,
    /// The Git command as it will be run, already redacted for display.
    pub command: String,
}

/// The message of a cancelled operation that says nothing better itself. An operation that knows what
/// it left behind says so in a failed [`OperationOutcome`] with [`FailureReason::Cancelled`].
pub const CANCELLED: &str =
    "Cancellation completed. Refresh to inspect any changes already made; remote changes may have completed.";

#[derive(Debug, Clone, PartialEq)]
pub struct OperationOutcome {
    pub succeeded: bool,
    pub message: String,
    pub output: String,
    pub failure_reason: Option<FailureReason>,
    pub can_force_with_lease: bool,
    pub result: Option<OperationResult>,
}

impl OperationOutcome {
    pub fn succeeded(message: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            succeeded: true,
            message: message.into(),
            output: output.into(),
            failure_reason: None,
            can_force_with_lease: false,
            result: None,
        }
    }

    pub fn failed(message: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            succeeded: false,
            message: message.into(),
            output: output.into(),
            failure_reason: None,
            can_force_with_lease: false,
            result: None,
        }
    }

    pub fn reason(mut self, reason: FailureReason) -> Self {
        self.failure_reason = Some(reason);
        self
    }

    pub fn result(mut self, result: OperationResult) -> Self {
        self.result = Some(result);
        self
    }

    pub fn force_with_lease(mut self, possible: bool) -> Self {
        self.can_force_with_lease = possible;
        self
    }
}

pub type OperationListener = Arc<dyn Fn(OwnerId, &RepositoryOperation) + Send + Sync>;

/// Why an operation was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OperationStart {
    #[error("An operation is already running for this repository.")]
    Busy,
    #[error("The operation service has shut down.")]
    ShutDown,
    #[error("{OPEN_TOOL_LIMIT} external tools are open already. Close one, or cancel it in Activity, and try again.")]
    TooManyTools,
}

/// Whether the repository belongs to an operation until it ends.
///
/// An external tool is a program a person works in, perhaps for hours. It changes nothing through
/// the application, so it neither waits for other operations nor keeps them waiting; it is listed
/// and can be cancelled like any other operation. The same goes for work that was started with
/// [`OperationRegistry::start_beside`].
fn holds_repository(kind: OperationKind, shares_repository: bool) -> bool {
    kind != OperationKind::ExternalTool && !shares_repository
}

struct Entry {
    owner_id: OwnerId,
    cancel: CancellationToken,
    operation: RepositoryOperation,
    /// Set when a cancel arrives, so the outcome is reported as cancelled rather than failed.
    cancelled: bool,
    pending_output: String,
    /// Insertion order, the tie-break for operations accepted in the same millisecond.
    sequence: u64,
}

impl Entry {
    fn is_running(&self) -> bool {
        self.operation.status == OperationStatus::Running
    }

    /// Whether this operation keeps other operations of the repository from starting.
    fn holds(&self, repository_id: &str) -> bool {
        self.is_running()
            && holds_repository(self.operation.kind, self.operation.shares_repository == Some(true))
            && self.operation.repository_id == repository_id
    }
}

struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    listeners: Mutex<Vec<(u64, OperationListener)>>,
    next_listener: AtomicU64,
    next_sequence: AtomicU64,
    clock: Clock,
    pending: watch::Sender<usize>,
    disposed: AtomicBool,
    /// Receives what an operation's message leaves out.
    log: Option<FailureLog>,
}

/// What a running operation may report back while it works.
#[derive(Clone)]
pub struct OperationHandle {
    inner: Arc<Inner>,
    id: String,
    /// Cancelled when the user cancels the operation, its window closes or the service shuts down.
    pub cancel: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn bounded_output(text: &str) -> String {
    let safe = sanitize_git_output(text);
    if utf16_len(&safe) > OUTPUT_LIMIT {
        format!("…\n{}", tail_utf16(&safe, OUTPUT_LIMIT - 2))
    } else {
        safe
    }
}

fn bounded(text: &str, limit: usize) -> String {
    truncate_utf16(&sanitize_git_output(text), limit).to_owned()
}

impl Inner {
    /// Applies `change` to a live entry, bumps its revision and publishes the new record.
    fn update(&self, id: &str, change: impl FnOnce(&mut Entry)) {
        let published = {
            let mut entries = lock(&self.entries);
            let Some(entry) = entries.get_mut(id) else {
                return;
            };
            change(entry);
            entry.operation.revision = Some(entry.operation.revision.unwrap_or(0) + 1);
            (entry.owner_id, entry.operation.clone())
        };
        self.publish(published.0, &published.1);
    }

    fn publish(&self, owner_id: OwnerId, operation: &RepositoryOperation) {
        // Listeners run outside the locks: one may query the registry, or take a while.
        let listeners: Vec<OperationListener> = lock(&self.listeners)
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            // A disconnected consumer cannot strand a job.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| listener(owner_id, operation)));
        }
    }

    /// `explained` tells that the message of a failed `outcome` was written for the way the work
    /// really ended, so that a cancelled operation can show it.
    fn finish(&self, id: &str, outcome: OperationOutcome, explained: bool) {
        let finished_at = iso_timestamp((self.clock)());
        self.update_running(id, |entry| {
            // A cancel that arrived after the work had completed stopped nothing: the operation is
            // recorded as what it was, so a merge that finished is never shown as cancelled.
            let cancelled = entry.cancelled && !outcome.succeeded;
            entry.operation.status = if cancelled {
                OperationStatus::Cancelled
            } else if outcome.succeeded {
                OperationStatus::Succeeded
            } else {
                OperationStatus::Failed
            };
            entry.operation.finished_at = Some(finished_at);
            entry.operation.progress = None;
            entry.operation.message = bounded(
                if cancelled && !(explained && !outcome.message.is_empty()) {
                    CANCELLED
                } else {
                    &outcome.message
                },
                512,
            );
            entry.operation.output = bounded_output(&outcome.output);
            entry.operation.failure_reason = if cancelled {
                Some(FailureReason::Cancelled)
            } else {
                outcome.failure_reason
            };
            entry.operation.can_force_with_lease = !cancelled && outcome.can_force_with_lease;
            entry.operation.result = outcome.result;
        });
    }

    /// Like [`Inner::update`], but only while the operation is still running.
    fn update_running(&self, id: &str, change: impl FnOnce(&mut Entry)) {
        let running = lock(&self.entries)
            .get(id)
            .is_some_and(|entry| entry.operation.status == OperationStatus::Running);
        if running {
            self.update(id, change);
        }
    }
}

impl OperationHandle {
    /// Replaces the displayed command, for work that runs several Git commands in turn.
    pub fn set_command(&self, command: &str) {
        let command = bounded(command, 4096);
        self.inner.update(&self.id, |entry| entry.operation.command = command);
    }

    /// Corrects the title once the work knows more than the request did.
    pub fn set_title(&self, title: &str) {
        let title = bounded(title, 512);
        self.inner
            .update_running(&self.id, |entry| entry.operation.title = title);
    }

    pub fn set_progress(&self, progress: Option<OperationProgress>) {
        let progress = progress
            .map(|progress| OperationProgress {
                phase: bounded(&progress.phase, 128),
                percent: progress.percent,
            })
            .filter(|progress| !progress.phase.is_empty());
        self.inner
            .update_running(&self.id, |entry| entry.operation.progress = progress);
    }

    /// Adds process output. Only complete lines are published, so a credential split across two
    /// chunks is redacted as a whole and never shown raw.
    pub fn append_output(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let publish = {
            let mut entries = lock(&self.inner.entries);
            let Some(entry) = entries.get_mut(&self.id) else {
                return;
            };
            entry.pending_output.push_str(text);
            let complete = entry
                .pending_output
                .rfind('\n')
                .map(|end| entry.pending_output.drain(..=end).collect::<String>());
            if utf16_len(&entry.pending_output) > OUTPUT_LIMIT {
                entry.pending_output = "[Long output line omitted]".to_owned();
            }
            complete
        };
        if let Some(lines) = publish {
            self.inner.update(&self.id, |entry| {
                entry.operation.output = bounded_output(&format!("{}{lines}", entry.operation.output));
            });
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Removes its listener when released. Releasing twice is harmless.
pub struct Subscription {
    inner: Arc<Inner>,
    id: u64,
}

impl Subscription {
    pub fn release(&self) {
        lock(&self.inner.listeners).retain(|(id, _)| *id != self.id);
    }
}

#[derive(Clone)]
pub struct OperationRegistry {
    inner: Arc<Inner>,
}

impl Default for OperationRegistry {
    fn default() -> Self {
        Self::new(system_clock())
    }
}

impl OperationRegistry {
    pub fn new(clock: Clock) -> Self {
        Self::with_failure_log(clock, None)
    }

    /// A registry that tells `log` about failures whose message says less than the error.
    pub fn with_failure_log(clock: Clock, log: Option<FailureLog>) -> Self {
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                listeners: Mutex::new(Vec::new()),
                next_listener: AtomicU64::new(0),
                next_sequence: AtomicU64::new(0),
                clock,
                pending: watch::Sender::new(0),
                disposed: AtomicBool::new(false),
                log,
            }),
        }
    }

    /// Registers a listener for every change of every operation.
    pub fn subscribe(&self, listener: OperationListener) -> Subscription {
        let id = self.inner.next_listener.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.listeners).push((id, listener));
        Subscription {
            inner: Arc::clone(&self.inner),
            id,
        }
    }

    /// This window's operations, newest first.
    pub fn list(&self, owner_id: OwnerId) -> Vec<RepositoryOperation> {
        let entries = lock(&self.inner.entries);
        let mut owned: Vec<&Entry> = entries.values().filter(|entry| entry.owner_id == owner_id).collect();
        owned.sort_by(|left, right| {
            right
                .operation
                .started_at
                .cmp(&left.operation.started_at)
                .then(left.sequence.cmp(&right.sequence))
        });
        owned.into_iter().map(|entry| entry.operation.clone()).collect()
    }

    pub fn get(&self, operation_id: &str) -> Option<RepositoryOperation> {
        lock(&self.inner.entries)
            .get(operation_id)
            .map(|entry| entry.operation.clone())
    }

    /// True while this window has an unfinished operation that holds the repository. An open
    /// external tool does not.
    pub fn is_busy(&self, owner_id: OwnerId, repository_id: &str) -> bool {
        lock(&self.inner.entries)
            .values()
            .any(|entry| entry.owner_id == owner_id && entry.holds(repository_id))
    }

    /// True while any window has an unfinished operation that holds the repository.
    pub fn is_busy_for_repository(&self, repository_id: &str) -> bool {
        lock(&self.inner.entries)
            .values()
            .any(|entry| entry.holds(repository_id))
    }

    /// Accepts the operation, publishes it as running, and starts `work` without awaiting it. The
    /// returned record is the accepted state; everything after it reaches listeners as an event.
    ///
    /// One operation at a time holds a repository. External tools hold none: they start beside
    /// anything that runs, up to [`OPEN_TOOL_LIMIT`] of them.
    ///
    /// Must be called within a Tokio runtime. The busy check and the insertion happen under one
    /// lock, which closes the race between a manual request and a scheduler tick that both finish
    /// their asynchronous planning at the same time.
    pub fn start<Work, Fut>(
        &self,
        descriptor: OperationDescriptor,
        work: Work,
    ) -> std::result::Result<RepositoryOperation, OperationStart>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        self.accept(descriptor, false, work)
    }

    /// Like [`OperationRegistry::start`], for long work that changes nothing another operation of the
    /// repository could depend on: it neither waits for one nor keeps one waiting.
    pub fn start_beside<Work, Fut>(
        &self,
        descriptor: OperationDescriptor,
        work: Work,
    ) -> std::result::Result<RepositoryOperation, OperationStart>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        self.accept(descriptor, true, work)
    }

    fn accept<Work, Fut>(
        &self,
        descriptor: OperationDescriptor,
        shares_repository: bool,
        work: Work,
    ) -> std::result::Result<RepositoryOperation, OperationStart>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        if self.inner.disposed.load(Ordering::SeqCst) {
            return Err(OperationStart::ShutDown);
        }
        let mut bytes = [0_u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        let id = format!("op-{}", hex::encode(bytes));
        let cancel = CancellationToken::new();
        let title = bounded(&descriptor.title, 512);
        let operation = RepositoryOperation {
            id: id.clone(),
            repository_id: descriptor.repository_id.clone(),
            kind: descriptor.kind,
            source: descriptor.source,
            title: if title.is_empty() {
                "Operation".to_owned()
            } else {
                title
            },
            status: OperationStatus::Running,
            cancel_requested: None,
            revision: Some(0),
            result: None,
            started_at: iso_timestamp((self.inner.clock)()),
            finished_at: None,
            progress: None,
            command: bounded(&descriptor.command, 4096),
            output: String::new(),
            message: "Running…".to_owned(),
            failure_reason: None,
            can_force_with_lease: false,
            shares_repository: shares_repository.then_some(true),
        };
        {
            let mut entries = lock(&self.inner.entries);
            if holds_repository(descriptor.kind, shares_repository) {
                if entries.values().any(|entry| entry.holds(&descriptor.repository_id)) {
                    return Err(OperationStart::Busy);
                }
            } else if descriptor.kind == OperationKind::ExternalTool {
                let open = entries
                    .values()
                    .filter(|entry| entry.is_running() && entry.operation.kind == OperationKind::ExternalTool);
                if open.count() >= OPEN_TOOL_LIMIT {
                    return Err(OperationStart::TooManyTools);
                }
            }
            entries.insert(
                id.clone(),
                Entry {
                    owner_id: descriptor.owner_id,
                    cancel: cancel.clone(),
                    operation: operation.clone(),
                    cancelled: false,
                    pending_output: String::new(),
                    sequence: self.inner.next_sequence.fetch_add(1, Ordering::Relaxed),
                },
            );
            forget(&mut entries, descriptor.owner_id);
        }

        let handle = OperationHandle {
            inner: Arc::clone(&self.inner),
            id: id.clone(),
            cancel,
        };
        let inner = Arc::clone(&self.inner);
        inner.pending.send_modify(|count| *count += 1);
        tokio::spawn(async move {
            // A panic in the work must still end the operation, or its repository stays busy.
            let outcome = AssertUnwindSafe(async move { work(handle).await }).catch_unwind().await;
            let (outcome, explained) = match outcome {
                Ok(Ok(outcome)) => {
                    let explained = outcome.failure_reason == Some(FailureReason::Cancelled);
                    (outcome, explained)
                }
                // What went wrong while the work was being stopped is said as well, unless it is
                // only that it was stopped.
                Ok(Err(error)) => {
                    let explained = error
                        .as_expected()
                        .is_some_and(|expected| expected.message != GIT_CANCELLED);
                    if let (Some(log), false) = (&inner.log, error.is_expected()) {
                        log("An operation failed", &error);
                    }
                    (failure_outcome(&inner, &id, &error.shown().message), explained)
                }
                Err(_) => (failure_outcome(&inner, &id, "The operation failed."), false),
            };
            inner.finish(&id, outcome, explained);
            inner.pending.send_modify(|count| *count -= 1);
        });

        self.inner.publish(descriptor.owner_id, &operation);
        Ok(operation)
    }

    /// Asks the operation to stop. The record stays until its process actually exits, because a
    /// cancelled network write may still have completed on the other side.
    pub fn cancel(&self, owner_id: OwnerId, operation_id: &str) -> Option<RepositoryOperation> {
        let request = {
            let mut entries = lock(&self.inner.entries);
            let entry = entries
                .get_mut(operation_id)
                .filter(|entry| entry.owner_id == owner_id)?;
            if entry.operation.status != OperationStatus::Running || entry.cancelled {
                return Some(entry.operation.clone());
            }
            entry.cancelled = true;
            entry.cancel.clone()
        };
        request.cancel();
        self.inner.update(operation_id, |entry| {
            entry.operation.message = "Cancelling…".to_owned();
            entry.operation.cancel_requested = Some(true);
        });
        self.get(operation_id)
    }

    /// Cancels this window's work and drops its records; a closed window has no one to report to.
    pub fn dispose_owner(&self, owner_id: OwnerId) {
        let mut entries = lock(&self.inner.entries);
        entries.retain(|_, entry| {
            if entry.owner_id != owner_id {
                return true;
            }
            if entry.operation.status == OperationStatus::Running {
                entry.cancelled = true;
                entry.cancel.cancel();
            }
            false
        });
    }

    /// Cancels everything and refuses new work.
    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        let mut entries = lock(&self.inner.entries);
        for entry in entries.values() {
            if entry.operation.status == OperationStatus::Running {
                entry.cancel.cancel();
            }
        }
        entries.clear();
        lock(&self.inner.listeners).clear();
    }

    /// Resolves once every accepted operation's work has returned.
    pub async fn settled(&self) {
        let mut pending = self.inner.pending.subscribe();
        let _ = pending.wait_for(|count| *count == 0).await;
    }
}

fn failure_outcome(inner: &Inner, id: &str, message: &str) -> OperationOutcome {
    let output = lock(&inner.entries)
        .get(id)
        .map(|entry| entry.operation.output.clone())
        .unwrap_or_default();
    OperationOutcome::failed(bounded(message, 512), output).reason(FailureReason::Other)
}

/// Keeps the newest finished records for a window and drops the rest.
fn forget(entries: &mut HashMap<String, Entry>, owner_id: OwnerId) {
    let mut finished: Vec<(String, String, u64)> = entries
        .iter()
        .filter(|(_, entry)| entry.owner_id == owner_id && entry.operation.status != OperationStatus::Running)
        .map(|(id, entry)| (id.clone(), entry.operation.started_at.clone(), entry.sequence))
        .collect();
    finished.sort_by(|left, right| right.1.cmp(&left.1).then(right.2.cmp(&left.2)));
    for (id, _, _) in finished.into_iter().skip(HISTORY_LIMIT) {
        entries.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;
    use crate::error::{Error, GitError};

    fn repository(tag: char) -> String {
        format!("repo-{}", tag.to_string().repeat(64))
    }

    fn descriptor(owner_id: OwnerId, repository_id: &str) -> OperationDescriptor {
        OperationDescriptor {
            owner_id,
            repository_id: repository_id.to_owned(),
            kind: OperationKind::Fetch,
            source: OperationSource::User,
            title: "Fetch origin".to_owned(),
            command: "git fetch https://user:secret@example.test/repo.git".to_owned(),
        }
    }

    fn recorder(registry: &OperationRegistry) -> Arc<Mutex<Vec<RepositoryOperation>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        registry.subscribe(Arc::new(move |_, operation| {
            sink.lock().unwrap().push(operation.clone())
        }));
        seen
    }

    #[tokio::test]
    async fn a_failure_that_is_not_explained_is_logged_and_not_shown() {
        let logged = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logged);
        let registry = OperationRegistry::with_failure_log(
            crate::clock::system_clock(),
            Some(Arc::new(move |what: &str, error: &Error| {
                lock(&sink).push(format!("{what}: {error}"));
            })),
        );
        for (error, message) in [
            (Error::internal("a detail"), crate::error::INTERNAL_ERROR_MESSAGE),
            (
                std::io::Error::from(std::io::ErrorKind::StorageFull).into(),
                "The disk is full. Free some space and try again.",
            ),
            (Error::operation_failed("Explained."), "Explained."),
        ] {
            let started = registry
                .start(descriptor(1, &repository('a')), move |_| async move { Err(error) })
                .unwrap();
            registry.settled().await;
            assert_eq!(registry.get(&started.id).unwrap().message, message);
        }
        let logged = lock(&logged);
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert_eq!(logged[0], "An operation failed: a detail");
    }

    #[tokio::test]
    async fn accepts_immediately_and_reports_completion_as_an_event() {
        let registry = OperationRegistry::default();
        let seen = recorder(&registry);
        let (release, wait) = oneshot::channel::<()>();
        let accepted = registry
            .start(descriptor(1, &repository('a')), |handle| async move {
                handle.set_progress(Some(OperationProgress {
                    phase: "Receiving objects".into(),
                    percent: Some(40),
                }));
                handle.append_output("first line\npartial");
                let _ = wait.await;
                Ok(OperationOutcome::succeeded("Fetched.", "first line\nsecond line\n"))
            })
            .unwrap();
        assert_eq!(accepted.status, OperationStatus::Running);
        assert_eq!(accepted.revision, Some(0));
        assert_eq!(accepted.message, "Running…");
        assert_eq!(accepted.command, "git fetch https://<redacted>@example.test/repo.git");
        assert!(crate::ipc::validate::is_operation_id(&accepted.id));
        assert!(registry.is_busy(1, &repository('a')));
        assert!(!registry.is_busy(2, &repository('a')));
        assert!(registry.is_busy_for_repository(&repository('a')));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let running = registry.get(&accepted.id).unwrap();
        assert_eq!(running.progress.as_ref().unwrap().percent, Some(40));
        assert_eq!(running.output, "first line\n", "an unfinished line is held back");

        release.send(()).unwrap();
        registry.settled().await;
        let finished = registry.get(&accepted.id).unwrap();
        assert_eq!(finished.status, OperationStatus::Succeeded);
        assert_eq!(finished.message, "Fetched.");
        assert_eq!(finished.output, "first line\nsecond line\n");
        assert!(finished.progress.is_none() && finished.finished_at.is_some());
        assert!(!registry.is_busy_for_repository(&repository('a')));

        let revisions: Vec<u64> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|operation| operation.revision.unwrap())
            .collect();
        let mut sorted = revisions.clone();
        sorted.sort_unstable();
        assert_eq!(revisions, sorted, "revisions only increase");
        assert_eq!(seen.lock().unwrap().last().unwrap().status, OperationStatus::Succeeded);
    }

    #[tokio::test]
    async fn an_open_external_tool_holds_no_repository_and_a_few_may_be_open() {
        let registry = OperationRegistry::default();
        let tool = |owner| OperationDescriptor {
            kind: OperationKind::ExternalTool,
            ..descriptor(owner, &repository('a'))
        };
        let open = |handle: OperationHandle| async move {
            handle.cancel.cancelled().await;
            Ok(OperationOutcome::failed("The tool was stopped.", ""))
        };
        let first = registry.start(tool(1), open).unwrap();
        assert!(!registry.is_busy(1, &repository('a')));
        assert!(!registry.is_busy_for_repository(&repository('a')));
        // Git work starts beside the tool, and a tool beside Git work.
        registry.start(descriptor(1, &repository('a')), open).unwrap();
        assert!(registry.is_busy_for_repository(&repository('a')));
        assert_eq!(
            registry.start(descriptor(2, &repository('a')), open).unwrap_err(),
            OperationStart::Busy
        );
        for index in 1..OPEN_TOOL_LIMIT {
            registry
                .start(tool(1 + u32::try_from(index % 2).unwrap()), open)
                .unwrap();
        }
        // Other work that shares the repository is no tool: it neither counts nor is refused.
        let shared = registry.start_beside(descriptor(1, &repository('b')), open).unwrap();
        assert_eq!(shared.shares_repository, Some(true));
        assert!(!registry.is_busy_for_repository(&repository('b')));
        registry.start(descriptor(1, &repository('b')), open).unwrap();
        let refused = registry.start(tool(1), open).unwrap_err();
        assert_eq!(refused, OperationStart::TooManyTools);
        assert!(refused.to_string().starts_with("8 external tools are open already."));

        // One that was closed makes room for the next.
        registry.cancel(1, &first.id);
        for _ in 0..200 {
            if registry.get(&first.id).unwrap().status == OperationStatus::Cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        registry.start(tool(1), open).unwrap();
        registry.dispose();
        registry.settled().await;
    }

    #[tokio::test]
    async fn one_repository_runs_one_operation_at_a_time() {
        let registry = OperationRegistry::default();
        let (release, wait) = oneshot::channel::<()>();
        registry
            .start(descriptor(1, &repository('a')), |_| async move {
                let _ = wait.await;
                Ok(OperationOutcome::succeeded("Done.", ""))
            })
            .unwrap();
        let second = registry.start(descriptor(2, &repository('a')), |_| async {
            Ok(OperationOutcome::succeeded("", ""))
        });
        assert_eq!(second.unwrap_err(), OperationStart::Busy);
        // Another repository is independent.
        registry
            .start(descriptor(1, &repository('b')), |_| async {
                Ok(OperationOutcome::succeeded("Done.", ""))
            })
            .unwrap();
        release.send(()).unwrap();
        registry.settled().await;
        registry
            .start(descriptor(2, &repository('a')), |_| async {
                Ok(OperationOutcome::succeeded("Done.", ""))
            })
            .unwrap();
        registry.settled().await;
    }

    #[tokio::test]
    async fn a_cancelled_operation_ends_as_cancelled_once_its_work_returns() {
        let registry = OperationRegistry::default();
        let accepted = registry
            .start(descriptor(1, &repository('a')), |handle| async move {
                handle.cancel.cancelled().await;
                Ok(OperationOutcome::failed("Git exited.", "partial output\n"))
            })
            .unwrap();
        assert!(
            registry.cancel(2, &accepted.id).is_none(),
            "another window cannot cancel it"
        );
        let requested = registry.cancel(1, &accepted.id).unwrap();
        assert_eq!(requested.status, OperationStatus::Running);
        assert_eq!(requested.cancel_requested, Some(true));
        assert_eq!(requested.message, "Cancelling…");
        registry.settled().await;
        let finished = registry.get(&accepted.id).unwrap();
        assert_eq!(finished.status, OperationStatus::Cancelled);
        assert_eq!(finished.failure_reason, Some(FailureReason::Cancelled));
        assert_eq!(finished.output, "partial output\n");
        assert_eq!(finished.message, CANCELLED);
        assert_eq!(
            registry.cancel(1, &accepted.id).unwrap().status,
            OperationStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn a_cancelled_operation_shows_what_its_work_says_about_the_end() {
        let registry = OperationRegistry::default();
        let left = "The merge was cancelled. Files from 'topic' may remain.";
        type End = fn() -> Result<OperationOutcome>;
        let outcomes: [(End, &str); 4] = [
            (
                || {
                    Ok(
                        OperationOutcome::failed("The merge was cancelled. Files from 'topic' may remain.", "")
                            .reason(FailureReason::Cancelled),
                    )
                },
                left,
            ),
            (
                || Err(Error::operation_failed("The edits are kept in 'x'.")),
                "The edits are kept in 'x'.",
            ),
            (|| Err(GitError::Cancelled.into()), CANCELLED),
            (
                || Err(crate::backend::map_git_failure(GitError::Cancelled.into(), "")),
                CANCELLED,
            ),
        ];
        for (end, expected) in outcomes {
            let accepted = registry
                .start(descriptor(1, &repository('a')), move |handle| async move {
                    handle.cancel.cancelled().await;
                    end()
                })
                .unwrap();
            registry.cancel(1, &accepted.id).unwrap();
            registry.settled().await;
            let finished = registry.get(&accepted.id).unwrap();
            assert_eq!(finished.status, OperationStatus::Cancelled);
            assert_eq!(finished.failure_reason, Some(FailureReason::Cancelled));
            assert_eq!(finished.message, expected);
        }
    }

    #[tokio::test]
    async fn a_cancel_that_came_too_late_does_not_hide_a_completed_operation() {
        let registry = OperationRegistry::default();
        let accepted = registry
            .start(descriptor(1, &repository('a')), |handle| async move {
                handle.cancel.cancelled().await;
                Ok(OperationOutcome::succeeded(
                    "Merged 'feature' into 'main'.",
                    "Fast-forward\n",
                ))
            })
            .unwrap();
        registry.cancel(1, &accepted.id).unwrap();
        registry.settled().await;
        let finished = registry.get(&accepted.id).unwrap();
        assert_eq!(finished.status, OperationStatus::Succeeded);
        assert_eq!(finished.failure_reason, None);
        assert_eq!(finished.message, "Merged 'feature' into 'main'.");
        assert_eq!(finished.output, "Fast-forward\n");
    }

    #[tokio::test]
    async fn an_error_or_a_panic_fails_the_operation_and_frees_the_repository() {
        let registry = OperationRegistry::default();
        let failed = registry
            .start(descriptor(1, &repository('a')), |handle| async move {
                handle.append_output("before the failure\n");
                Err(Error::operation_failed("The remote rejected password=abc123."))
            })
            .unwrap();
        registry.settled().await;
        let record = registry.get(&failed.id).unwrap();
        assert_eq!(record.status, OperationStatus::Failed);
        assert_eq!(record.message, "The remote rejected password=<redacted>");
        assert_eq!(record.failure_reason, Some(FailureReason::Other));
        assert_eq!(record.output, "before the failure\n");

        let panicked = registry
            .start(descriptor(1, &repository('a')), |_| async move {
                if true {
                    panic!("unexpected");
                }
                Ok(OperationOutcome::succeeded("", ""))
            })
            .unwrap();
        registry.settled().await;
        let record = registry.get(&panicked.id).unwrap();
        assert_eq!(record.status, OperationStatus::Failed);
        assert_eq!(record.message, "The operation failed.");
        assert!(!registry.is_busy_for_repository(&repository('a')));
    }

    #[tokio::test]
    async fn closing_a_window_cancels_its_work_and_drops_its_records() {
        let registry = OperationRegistry::default();
        let (observed, cancelled) = oneshot::channel::<()>();
        let mine = registry
            .start(descriptor(1, &repository('a')), |handle| async move {
                handle.cancel.cancelled().await;
                let _ = observed.send(());
                Ok(OperationOutcome::failed("Stopped.", ""))
            })
            .unwrap();
        let theirs = registry
            .start(descriptor(2, &repository('b')), |_| async {
                Ok(OperationOutcome::succeeded("Done.", ""))
            })
            .unwrap();
        registry.dispose_owner(1);
        cancelled.await.unwrap();
        registry.settled().await;
        assert!(registry.get(&mine.id).is_none());
        assert!(registry.list(1).is_empty());
        assert_eq!(registry.list(2)[0].id, theirs.id);
    }

    #[tokio::test]
    async fn output_is_bounded_and_keeps_its_end() {
        let registry = OperationRegistry::default();
        let accepted = registry
            .start(descriptor(1, &repository('a')), |_| async {
                let long = format!("{}\nthe end\n", "x".repeat(OUTPUT_LIMIT + 100));
                Ok(OperationOutcome::succeeded("Done.", long))
            })
            .unwrap();
        registry.settled().await;
        let output = registry.get(&accepted.id).unwrap().output;
        assert_eq!(utf16_len(&output), OUTPUT_LIMIT);
        assert!(output.starts_with("…\n") && output.ends_with("the end\n"));
    }

    #[tokio::test]
    async fn keeps_only_the_newest_finished_records_per_window() {
        let registry = OperationRegistry::default();
        for _ in 0..HISTORY_LIMIT + 5 {
            registry
                .start(descriptor(1, &repository('a')), |_| async {
                    Ok(OperationOutcome::succeeded("Done.", ""))
                })
                .unwrap();
            registry.settled().await;
        }
        assert!(registry.list(1).len() <= HISTORY_LIMIT + 1);
    }

    #[tokio::test]
    async fn a_released_listener_hears_nothing_and_shutdown_refuses_work() {
        let registry = OperationRegistry::default();
        let seen = Arc::new(Mutex::new(0_u32));
        let sink = Arc::clone(&seen);
        let subscription = registry.subscribe(Arc::new(move |_, _| *sink.lock().unwrap() += 1));
        subscription.release();
        subscription.release();
        registry
            .start(descriptor(1, &repository('a')), |_| async {
                Ok(OperationOutcome::succeeded("Done.", ""))
            })
            .unwrap();
        registry.settled().await;
        assert_eq!(*seen.lock().unwrap(), 0);
        registry.dispose();
        let refused = registry.start(descriptor(1, &repository('a')), |_| async {
            Ok(OperationOutcome::succeeded("", ""))
        });
        assert_eq!(refused.unwrap_err(), OperationStart::ShutDown);
    }
}
