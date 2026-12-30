//! Decides when automatic fetches run.
//!
//! The scheduler owns no Git semantics: starting and cancelling a fetch are the owner's callbacks.
//! One repository has one slot, so several automatic remotes are visited in turn and can never
//! launch overlapping fetches. It is timer-driven rather than renderer-driven; closing a tab or a
//! window removes its target and prevents a late asynchronous start from being left behind.
//!
//! The clock and the timer are `tokio::time`, so a paused test runtime drives them.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::dto::{OperationSource, OperationStatus, RepositoryOperation};
use crate::error::Result;
use crate::operations::registry::OwnerId;

const DEFAULT_INTERVAL_MS: u64 = 20 * 60 * 1_000;
/// As many as the list of remotes names.
const MAXIMUM_REMOTE_COUNT: usize = 1_000;

/// One automatic fetch: a remote of a repository that is open in a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundFetchTarget {
    pub owner_id: OwnerId,
    pub repository_id: String,
    pub remote: String,
}

/// Plans and starts the fetch and resolves with the accepted operation. A failure (a busy
/// repository, a session that has gone) only postpones the remote to the next interval.
pub type StartBackgroundFetch =
    Arc<dyn Fn(BackgroundFetchTarget) -> BoxFuture<'static, Result<RepositoryOperation>> + Send + Sync>;

/// Cancels the operation with the given ID. Used when a repository is closed while asynchronous
/// planning is still in progress.
pub type CancelBackgroundFetch = Arc<dyn Fn(&BackgroundFetchTarget, &str) + Send + Sync>;

pub struct BackgroundFetchSchedulerOptions {
    /// The pause between two automatic fetches of one repository; 20 minutes when `None`, and
    /// never less than a millisecond.
    pub interval_ms: Option<u64>,
    pub start: StartBackgroundFetch,
    pub cancel: Option<CancelBackgroundFetch>,
}

struct FetchEntry {
    /// Tells this entry from a later one for the same repository: a start that resolves after
    /// its repository was closed and reopened must not touch the new entry.
    generation: u64,
    owner_id: OwnerId,
    repository_id: String,
    remotes: Vec<String>,
    cursor: usize,
    next_at: Instant,
    in_flight_id: Option<String>,
    in_flight_remote: Option<String>,
    /// The operations that ended while a start was being planned. One of them may be its own.
    finished_while_starting: Vec<String>,
    starting: bool,
}

impl FetchEntry {
    fn is(&self, owner_id: OwnerId, repository_id: &str) -> bool {
        self.owner_id == owner_id && self.repository_id == repository_id
    }
}

#[derive(Default)]
struct State {
    /// In the order the repositories were configured, which is the order due fetches start in.
    entries: Vec<FetchEntry>,
    next_generation: u64,
    timer_started: bool,
    disposed: bool,
}

impl State {
    fn entry_mut(&mut self, generation: u64) -> Option<&mut FetchEntry> {
        self.entries.iter_mut().find(|entry| entry.generation == generation)
    }
}

struct Inner {
    interval: Duration,
    start: StartBackgroundFetch,
    cancel: Option<CancelBackgroundFetch>,
    state: Mutex<State>,
    /// Wakes the timer when a due time may have changed.
    rescheduled: Notify,
    stop: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Schedules the enabled automatic fetches of every open repository.
///
/// [`configure`](Self::configure) and [`run_now`](Self::run_now) must be called within a Tokio
/// runtime: the first starts the timer task, both start fetches as tasks. Dropping the scheduler
/// disposes it.
pub struct BackgroundFetchScheduler {
    inner: Arc<Inner>,
}

impl BackgroundFetchScheduler {
    pub fn new(options: BackgroundFetchSchedulerOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                interval: Duration::from_millis(options.interval_ms.unwrap_or(DEFAULT_INTERVAL_MS).max(1)),
                start: options.start,
                cancel: options.cancel,
                state: Mutex::new(State::default()),
                rescheduled: Notify::new(),
                stop: CancellationToken::new(),
            }),
        }
    }

    /// Replaces the enabled remotes for one open repository. Returns the IDs of operations the
    /// owner should cancel: the running fetch of a remote that is no longer enabled.
    pub fn configure<Remote: AsRef<str>>(
        &self,
        owner_id: OwnerId,
        repository_id: &str,
        remotes: &[Remote],
    ) -> Vec<String> {
        let mut seen = HashSet::new();
        let next_remotes: Vec<String> = remotes
            .iter()
            .map(AsRef::as_ref)
            .filter(|remote| seen.insert(*remote))
            .filter(|remote| !remote.is_empty())
            .take(MAXIMUM_REMOTE_COUNT)
            .map(str::to_owned)
            .collect();

        let mut cancelled = Vec::new();
        {
            let mut state = lock(&self.inner.state);
            if state.disposed {
                return Vec::new();
            }
            if next_remotes.is_empty() {
                drop(state);
                return self.remove(owner_id, repository_id);
            }
            let now = Instant::now();
            let interval = self.inner.interval;
            match state.entries.iter_mut().find(|entry| entry.is(owner_id, repository_id)) {
                None => {
                    let generation = state.next_generation;
                    state.next_generation += 1;
                    state.entries.push(FetchEntry {
                        generation,
                        owner_id,
                        repository_id: repository_id.to_owned(),
                        remotes: next_remotes,
                        cursor: 0,
                        next_at: now + interval,
                        in_flight_id: None,
                        in_flight_remote: None,
                        finished_while_starting: Vec::new(),
                        starting: false,
                    });
                }
                Some(entry) => {
                    let disabled = entry
                        .in_flight_remote
                        .as_ref()
                        .is_some_and(|remote| !next_remotes.contains(remote));
                    if entry.in_flight_id.is_some() && disabled {
                        cancelled.extend(entry.in_flight_id.take());
                        entry.in_flight_remote = None;
                        entry.next_at = now + interval;
                    }
                    entry.cursor %= next_remotes.len();
                    entry.remotes = next_remotes;
                }
            }
        }
        self.inner.schedule();
        cancelled
    }

    /// Stops scheduling the repository and returns the operation IDs that the owner should cancel.
    pub fn remove(&self, owner_id: OwnerId, repository_id: &str) -> Vec<String> {
        let removed = {
            let mut state = lock(&self.inner.state);
            let Some(index) = state.entries.iter().position(|entry| entry.is(owner_id, repository_id)) else {
                return Vec::new();
            };
            state.entries.remove(index)
        };
        self.inner.schedule();
        removed.in_flight_id.into_iter().collect()
    }

    /// Stops scheduling every repository of a window.
    pub fn remove_owner(&self, owner_id: OwnerId) -> Vec<String> {
        let removed: Vec<FetchEntry> = {
            let mut state = lock(&self.inner.state);
            let (removed, kept) = std::mem::take(&mut state.entries)
                .into_iter()
                .partition(|entry| entry.owner_id == owner_id);
            state.entries = kept;
            removed
        };
        if removed.is_empty() {
            return Vec::new();
        }
        self.inner.schedule();
        removed.into_iter().filter_map(|entry| entry.in_flight_id).collect()
    }

    /// The manual equivalent of a timer tick for one repository: starts its next remote unless
    /// its slot is taken, and resolves with the accepted operation's ID.
    ///
    /// The slot is claimed and the owner's `start` is called before this returns; the returned
    /// future only reports the outcome, and dropping it does not abandon the start.
    pub fn run_now(
        &self,
        owner_id: OwnerId,
        repository_id: &str,
    ) -> impl Future<Output = Option<String>> + Send + 'static {
        let run = self.inner.launch(|entry| entry.is(owner_id, repository_id));
        async move { run?.await.ok().flatten() }
    }

    /// Lets the scheduler release its per-repository slot when an operation really finishes.
    /// Suits [`OperationRegistry::subscribe`](crate::operations::OperationRegistry::subscribe).
    pub fn operation_changed(&self, owner_id: OwnerId, operation: &RepositoryOperation) {
        if operation.source != OperationSource::Background || operation.status == OperationStatus::Running {
            return;
        }
        {
            let mut state = lock(&self.inner.state);
            let Some(entry) = state
                .entries
                .iter_mut()
                .find(|entry| entry.is(owner_id, &operation.repository_id))
            else {
                return;
            };
            if entry.in_flight_id.as_deref() != Some(operation.id.as_str()) {
                // A very fast local fetch can finish between the registry publishing its running
                // event and the scheduler receiving the accepted record. Remember that terminal
                // event so the acceptance continuation cannot re-open the slot indefinitely. It
                // may as well belong to another operation: only the accepted record tells.
                if entry.starting {
                    entry.finished_while_starting.push(operation.id.clone());
                }
                return;
            }
            entry.in_flight_id = None;
            entry.in_flight_remote = None;
            entry.next_at = Instant::now() + self.inner.interval;
        }
        self.inner.schedule();
    }

    /// Stops the timer and forgets every repository. A start that is still being planned has its
    /// operation cancelled when it is accepted.
    pub fn dispose(&self) {
        {
            let mut state = lock(&self.inner.state);
            state.disposed = true;
            state.entries.clear();
        }
        self.inner.stop.cancel();
    }
}

impl Drop for BackgroundFetchScheduler {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl Inner {
    /// Re-arms the timer for the earliest due repository.
    fn schedule(self: &Arc<Self>) {
        {
            let mut state = lock(&self.state);
            if state.disposed {
                return;
            }
            if !state.timer_started {
                if state.entries.is_empty() {
                    return;
                }
                state.timer_started = true;
                drop(state);
                tokio::spawn(run_timer(Arc::clone(self)));
                return;
            }
        }
        self.rescheduled.notify_one();
    }

    /// When the timer has to fire next. A repository whose slot is taken cannot start anything,
    /// whatever its due time says; every event that frees the slot sets a new due time and
    /// re-arms the timer, so waiting for one costs nothing until then.
    fn next_due(&self) -> Option<Instant> {
        lock(&self.state)
            .entries
            .iter()
            .filter(|entry| !entry.starting && entry.in_flight_id.is_none())
            .map(|entry| entry.next_at)
            .min()
    }

    fn tick(self: &Arc<Self>) {
        let now = Instant::now();
        let due: Vec<u64> = lock(&self.state)
            .entries
            .iter()
            .filter(|entry| entry.next_at <= now)
            .map(|entry| entry.generation)
            .collect();
        for generation in due {
            self.launch(|entry| entry.generation == generation);
        }
    }

    /// Claims the slot of the selected repository and starts its next remote. `None` when the
    /// repository is not scheduled or its slot is taken.
    fn launch(self: &Arc<Self>, selected: impl Fn(&FetchEntry) -> bool) -> Option<JoinHandle<Option<String>>> {
        let (claim, target) = {
            let mut state = lock(&self.state);
            if state.disposed {
                return None;
            }
            let entry = state.entries.iter_mut().find(|entry| selected(entry))?;
            if entry.starting || entry.in_flight_id.is_some() || entry.remotes.is_empty() {
                return None;
            }
            let remote = entry.remotes[entry.cursor % entry.remotes.len()].clone();
            if remote.is_empty() {
                return None;
            }
            entry.cursor = (entry.cursor + 1) % entry.remotes.len();
            entry.starting = true;
            entry.in_flight_remote = Some(remote.clone());
            // Move the due time before awaiting planning, so that the repository is not due
            // again while `start` is still resolving.
            entry.next_at = Instant::now() + self.interval;
            let claim = Claim {
                inner: Arc::clone(self),
                generation: entry.generation,
                settled: false,
            };
            let target = BackgroundFetchTarget {
                owner_id: entry.owner_id,
                repository_id: entry.repository_id.clone(),
                remote,
            };
            (claim, target)
        };
        let start = (self.start)(target.clone());
        Some(tokio::spawn(claim.accept(target, start)))
    }
}

/// A slot whose start is being planned. If the start is abandoned without an answer (its task
/// is dropped or it panics), the slot is released as after a failed start; otherwise the
/// repository would never be fetched again.
struct Claim {
    inner: Arc<Inner>,
    generation: u64,
    settled: bool,
}

impl Claim {
    async fn accept(
        mut self,
        target: BackgroundFetchTarget,
        start: BoxFuture<'static, Result<RepositoryOperation>>,
    ) -> Option<String> {
        let outcome = start.await;
        self.settled = true;
        let inner = Arc::clone(&self.inner);
        let mut late = None;
        let accepted = {
            let mut state = lock(&inner.state);
            let disposed = state.disposed;
            let now = Instant::now();
            let accepted = match outcome {
                Ok(operation) => {
                    match state.entry_mut(self.generation).filter(|_| !disposed) {
                        // The repository was closed while its fetch was being planned.
                        None => {
                            if operation.status == OperationStatus::Running {
                                late = Some(operation.id.clone());
                            }
                        }
                        Some(entry) => {
                            let finished = entry.finished_while_starting.contains(&operation.id);
                            if operation.status == OperationStatus::Running && !finished {
                                entry.in_flight_id = Some(operation.id.clone());
                            } else {
                                entry.in_flight_id = None;
                                entry.in_flight_remote = None;
                                entry.next_at = now + inner.interval;
                            }
                        }
                    }
                    Some(operation.id)
                }
                // A busy repository or a disappeared session is retried at the next interval.
                // Automatic work never creates a second request merely because planning failed.
                Err(_) => {
                    if let Some(entry) = state.entry_mut(self.generation) {
                        entry.in_flight_remote = None;
                        entry.next_at = now + inner.interval;
                    }
                    None
                }
            };
            if let Some(entry) = state.entry_mut(self.generation) {
                entry.starting = false;
                entry.finished_while_starting.clear();
            }
            accepted
        };
        if let (Some(operation_id), Some(cancel)) = (late, &inner.cancel) {
            cancel(&target, &operation_id);
        }
        inner.schedule();
        accepted
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        {
            let mut state = lock(&self.inner.state);
            let next_at = Instant::now() + self.inner.interval;
            let Some(entry) = state.entry_mut(self.generation) else {
                return;
            };
            entry.starting = false;
            entry.finished_while_starting.clear();
            entry.in_flight_remote = None;
            entry.next_at = next_at;
        }
        self.inner.rescheduled.notify_one();
    }
}

async fn run_timer(inner: Arc<Inner>) {
    loop {
        let due = inner.next_due();
        tokio::select! {
            biased;
            () = inner.stop.cancelled() => return,
            () = inner.rescheduled.notified() => {}
            () = wait_until(due) => inner.tick(),
        }
    }
}

async fn wait_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::OperationKind;
    use crate::error::Error;
    use tokio::sync::oneshot;

    fn repository_id() -> String {
        format!("repo-{}", "a".repeat(64))
    }

    fn operation_id(id: &str) -> String {
        format!("op-{id:0>32}")
    }

    fn operation(target: &BackgroundFetchTarget, id: &str, status: OperationStatus) -> RepositoryOperation {
        let running = status == OperationStatus::Running;
        RepositoryOperation {
            id: operation_id(id),
            repository_id: target.repository_id.clone(),
            kind: OperationKind::Fetch,
            source: OperationSource::Background,
            title: format!("Fetch '{}'", target.remote),
            status,
            cancel_requested: None,
            revision: Some(if running { 0 } else { 1 }),
            result: None,
            started_at: "2026-09-19T10:00:00.000Z".to_owned(),
            finished_at: (!running).then(|| "2026-09-19T10:00:01.000Z".to_owned()),
            progress: None,
            command: format!("git fetch -- {}", target.remote),
            output: String::new(),
            message: if running { "Running…" } else { "Fetched new changes." }.to_owned(),
            failure_reason: None,
            can_force_with_lease: false,
            shares_repository: None,
        }
    }

    type Started = Arc<Mutex<Vec<BackgroundFetchTarget>>>;

    /// A `start` that records its targets and accepts each as a running operation numbered in
    /// starting order.
    fn recording_start(started: &Started) -> StartBackgroundFetch {
        let started = Arc::clone(started);
        Arc::new(move |target| {
            let number = {
                let mut started = lock(&started);
                started.push(target.clone());
                started.len()
            };
            Box::pin(async move { Ok(operation(&target, &number.to_string(), OperationStatus::Running)) })
        })
    }

    fn remotes(started: &Started) -> Vec<String> {
        lock(started).iter().map(|target| target.remote.clone()).collect()
    }

    /// Moves the paused clock and lets the timer, and the starts it launches, run.
    async fn advance(milliseconds: u64) {
        tokio::time::advance(Duration::from_millis(milliseconds)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn the_scheduler_can_be_shared_between_threads() {
        fn shared<T: Send + Sync + 'static>() {}
        shared::<BackgroundFetchScheduler>();
    }

    #[tokio::test(start_paused = true)]
    async fn visits_enabled_remotes_in_order_and_never_overlaps_a_repository() {
        let started = Started::default();
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: recording_start(&started),
            cancel: None,
        });
        let repository_id = repository_id();
        scheduler.configure(1, &repository_id, &["origin", "upstream", "origin"]);

        let first = scheduler.run_now(1, &repository_id).await;
        assert_eq!(first, Some(operation_id("1")));
        assert_eq!(scheduler.run_now(1, &repository_id).await, None);
        assert_eq!(remotes(&started), ["origin"]);

        let finished = operation(&lock(&started)[0], "1", OperationStatus::Succeeded);
        scheduler.operation_changed(1, &finished);
        scheduler.run_now(1, &repository_id).await;
        assert_eq!(remotes(&started), ["origin", "upstream"]);
        scheduler.dispose();
    }

    #[tokio::test(start_paused = true)]
    async fn cancels_a_late_accepted_operation_when_its_repository_is_removed_while_starting() {
        let release: Arc<Mutex<Option<oneshot::Sender<RepositoryOperation>>>> = Arc::default();
        let cancelled: Arc<Mutex<Vec<String>>> = Arc::default();
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: {
                let release = Arc::clone(&release);
                Arc::new(move |_target| {
                    let (sender, receiver) = oneshot::channel();
                    *lock(&release) = Some(sender);
                    Box::pin(async move { receiver.await.map_err(|_| Error::internal("The start was dropped.")) })
                })
            },
            cancel: Some({
                let cancelled = Arc::clone(&cancelled);
                Arc::new(move |_target, operation_id| lock(&cancelled).push(operation_id.to_owned()))
            }),
        });
        let repository_id = repository_id();
        scheduler.configure(1, &repository_id, &["origin"]);
        let target = BackgroundFetchTarget {
            owner_id: 1,
            repository_id: repository_id.clone(),
            remote: "origin".to_owned(),
        };
        let running = scheduler.run_now(1, &repository_id);
        assert_eq!(scheduler.remove(1, &repository_id), Vec::<String>::new());
        let release = lock(&release)
            .take()
            .expect("the start was called before `run_now` returned");
        release.send(operation(&target, "2", OperationStatus::Running)).unwrap();
        assert_eq!(running.await, Some(operation_id("2")));
        assert_eq!(*lock(&cancelled), [operation_id("2")]);
        scheduler.dispose();
    }

    #[tokio::test(start_paused = true)]
    async fn releases_an_in_flight_operation_when_its_automatic_fetch_preference_is_removed() {
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: Arc::new(|target| Box::pin(async move { Ok(operation(&target, "3", OperationStatus::Running)) })),
            cancel: None,
        });
        let repository_id = repository_id();
        scheduler.configure(1, &repository_id, &["origin"]);
        scheduler.run_now(1, &repository_id).await;
        assert_eq!(
            scheduler.configure(1, &repository_id, &[] as &[&str]),
            [operation_id("3")]
        );
        scheduler.dispose();
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_starts_a_due_repository_and_waits_for_its_operation_to_finish() {
        let started = Started::default();
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: recording_start(&started),
            cancel: None,
        });
        let repository_id = repository_id();
        scheduler.configure(1, &repository_id, &["origin", "", "upstream"]);

        advance(999).await;
        assert_eq!(remotes(&started), Vec::<String>::new());
        advance(1).await;
        assert_eq!(remotes(&started), ["origin"]);

        // The operation outlives several intervals: its slot stays taken and nothing else starts.
        advance(5_000).await;
        assert_eq!(remotes(&started), ["origin"]);

        // The interval counts from the end of the operation, and the next remote takes its turn.
        let target = lock(&started)[0].clone();
        scheduler.operation_changed(1, &operation(&target, "1", OperationStatus::Failed));
        advance(999).await;
        assert_eq!(remotes(&started), ["origin"]);
        advance(1).await;
        assert_eq!(remotes(&started), ["origin", "upstream"]);

        // An operation of another window, or one the user started, does not release the slot.
        let second = lock(&started)[1].clone();
        scheduler.operation_changed(2, &operation(&second, "2", OperationStatus::Succeeded));
        let mut manual = operation(&second, "2", OperationStatus::Succeeded);
        manual.source = OperationSource::User;
        scheduler.operation_changed(1, &manual);
        advance(5_000).await;
        assert_eq!(remotes(&started).len(), 2);

        scheduler.operation_changed(1, &operation(&second, "2", OperationStatus::Cancelled));
        scheduler.dispose();
        advance(5_000).await;
        assert_eq!(remotes(&started).len(), 2);
        assert_eq!(
            scheduler.configure(1, &repository_id, &["origin"]),
            Vec::<String>::new()
        );
        assert_eq!(scheduler.run_now(1, &repository_id).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_or_already_finished_start_is_retried_at_the_next_interval() {
        let attempts: Arc<Mutex<Vec<String>>> = Arc::default();
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: {
                let attempts = Arc::clone(&attempts);
                Arc::new(move |target| {
                    let attempt = {
                        let mut attempts = lock(&attempts);
                        attempts.push(target.remote.clone());
                        attempts.len()
                    };
                    Box::pin(async move {
                        match attempt {
                            1 => Err(Error::operation_failed(
                                "An operation is already running for this repository.",
                            )),
                            // Accepted and finished before the scheduler heard of it.
                            _ => Ok(operation(&target, &attempt.to_string(), OperationStatus::Succeeded)),
                        }
                    })
                })
            },
            cancel: None,
        });
        let repository_id = repository_id();
        scheduler.configure(7, &repository_id, &["origin"]);

        assert_eq!(scheduler.run_now(7, &repository_id).await, None);
        advance(999).await;
        assert_eq!(lock(&attempts).len(), 1);
        advance(1).await;
        assert_eq!(lock(&attempts).len(), 2);
        advance(1_000).await;
        assert_eq!(lock(&attempts).len(), 3);

        // Closing the window ends the schedule.
        assert_eq!(scheduler.remove_owner(7), Vec::<String>::new());
        advance(5_000).await;
        assert_eq!(lock(&attempts).len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_operation_that_finishes_before_it_is_accepted_does_not_hold_the_slot() {
        let release: Arc<Mutex<Option<oneshot::Sender<RepositoryOperation>>>> = Arc::default();
        let scheduler = BackgroundFetchScheduler::new(BackgroundFetchSchedulerOptions {
            interval_ms: Some(1_000),
            start: {
                let release = Arc::clone(&release);
                Arc::new(move |_target| {
                    let (sender, receiver) = oneshot::channel();
                    *lock(&release) = Some(sender);
                    Box::pin(async move { receiver.await.map_err(|_| Error::internal("The start was dropped.")) })
                })
            },
            cancel: None,
        });
        let repository_id = repository_id();
        scheduler.configure(1, &repository_id, &["origin"]);
        let target = BackgroundFetchTarget {
            owner_id: 1,
            repository_id: repository_id.clone(),
            remote: "origin".to_owned(),
        };

        let running = scheduler.run_now(1, &repository_id);
        // The registry publishes the terminal event first; the accepted record arrives after it.
        // Another operation that ends before it is not taken for it.
        scheduler.operation_changed(1, &operation(&target, "9", OperationStatus::Succeeded));
        scheduler.operation_changed(1, &operation(&target, "4", OperationStatus::Succeeded));
        let sender = lock(&release).take().unwrap();
        sender.send(operation(&target, "4", OperationStatus::Running)).unwrap();
        assert_eq!(running.await, Some(operation_id("4")));

        // The slot is free again: a later run starts instead of waiting for an event that has
        // already been delivered.
        let again = scheduler.run_now(1, &repository_id);
        let sender = lock(&release).take().unwrap();

        // This time only the other operation ends. The fetch keeps its slot and its remote, so
        // that turning the remote off stops it.
        scheduler.operation_changed(1, &operation(&target, "9", OperationStatus::Succeeded));
        sender.send(operation(&target, "5", OperationStatus::Running)).unwrap();
        assert_eq!(again.await, Some(operation_id("5")));
        assert_eq!(scheduler.run_now(1, &repository_id).await, None);
        assert_eq!(
            scheduler.configure(1, &repository_id, &["upstream"]),
            [operation_id("5")]
        );
        assert_eq!(scheduler.remove_owner(1), Vec::<String>::new());
    }
}
