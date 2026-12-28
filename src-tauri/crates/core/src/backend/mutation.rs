//! The per-repository mutation queue and the scope of a running operation.
//!
//! Writes to one repository run one after the other, in the order they were requested. The queue
//! is keyed by the repository's common Git directory, so every linked worktree shares it. A
//! submodule's common directory lives below its parent's, so a key also waits for every key that
//! is an ancestor or a descendant of it: a parent update and a write from an independently opened
//! child tab never overlap. Repositories that are not related that way never wait for each other.
//!
//! The queue is a chain of barriers, not a lock: a request first notes the barriers it has to
//! wait for and publishes its own, then waits. Nothing is held while it waits or while its work
//! runs, and its barrier falls when the work has ended, however it ended.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio_util::sync::CancellationToken;

use crate::error::{GitError, Result};
use crate::git::read_coordinator::ReadCoordinator;
use crate::git::repository_runner::{inherit_scope, RepositoryGitRunner};
use crate::stores::support::path_key;

tokio::task_local! {
    /// The cancellation of the operation the current task is working for.
    static OPERATION: CancellationToken;
}

/// The cancellation token of the operation the current task works for, when it runs inside
/// [`Backend::start_operation`](super::Backend::start_operation). A queued mutation of that task
/// gives up its place when the token is cancelled.
pub fn operation_cancellation() -> Option<CancellationToken> {
    OPERATION.try_with(CancellationToken::clone).ok()
}

/// Runs `work` as part of the operation that `cancel` belongs to.
pub(super) fn in_operation<F: Future>(cancel: CancellationToken, work: F) -> impl Future<Output = F::Output> {
    OPERATION.scope(cancel, work)
}

/// Carries the scopes of the calling task into `future`: the trust authorization its Git
/// commands run under and the operation it works for.
///
/// Neither scope follows work into `tokio::spawn` by itself. Work that is started inside a scope
/// and continues on a task of its own is wrapped with this function where it is created.
pub fn inherit_scopes<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let authorized = inherit_scope(future);
    let operation = operation_cancellation();
    async move {
        match operation {
            Some(cancel) => OPERATION.scope(cancel, authorized).await,
            None => authorized.await,
        }
    }
}

/// Whether a mutation checks that its repository is trusted before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationTrust {
    /// The work runs inside an authorized scope of the repository: it is refused with
    /// `REPOSITORY_UNTRUSTED` unless the repository is trusted, and its Git commands are
    /// unrestricted. This is what every repository write uses.
    Required,
    /// The work only takes its turn in the queue. For changes that are not repository-supplied
    /// execution: the trust decision itself, and the user's global Git configuration.
    NotRequired,
}

struct Barrier {
    /// Tells this barrier from the one that replaces it under the same key.
    token: u64,
    released: CancellationToken,
}

pub(super) struct MutationQueues {
    /// The newest barrier of each key that still has work queued or running.
    barriers: Mutex<HashMap<String, Barrier>>,
    next_token: AtomicU64,
}

/// Whether two keys share a barrier: the same directory, or one inside the other.
fn related(key: &str, other: &str) -> bool {
    let (key, other) = (path_key(key), path_key(other));
    let (key, other) = (Path::new(key.as_ref()), Path::new(other.as_ref()));
    key == other || other.starts_with(key) || key.starts_with(other)
}

async fn all_released(barriers: &[CancellationToken]) {
    for barrier in barriers {
        barrier.cancelled().await;
    }
}

/// One request's place in the queue. Dropping it gives the place up without letting a later
/// request overtake the work that is still ahead.
struct Turn {
    queues: Arc<MutationQueues>,
    reads: Arc<ReadCoordinator>,
    key: String,
    token: u64,
    released: CancellationToken,
    /// The barriers ahead, until this request has waited for them.
    ahead: Option<Vec<CancellationToken>>,
    /// Whether the turn came, so reads taken before its end are not shared after it.
    arrived: bool,
}

impl MutationQueues {
    pub(super) fn new() -> Self {
        Self {
            barriers: Mutex::new(HashMap::new()),
            next_token: AtomicU64::new(0),
        }
    }

    fn barriers(&self) -> std::sync::MutexGuard<'_, HashMap<String, Barrier>> {
        self.barriers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release(&self, key: &str, token: u64, released: &CancellationToken) {
        released.cancel();
        let mut barriers = self.barriers();
        if barriers.get(key).is_some_and(|barrier| barrier.token == token) {
            barriers.remove(key);
        }
    }

    /// Forgets every barrier. Work that is running finishes; nothing waits for it any more.
    pub(super) fn clear(&self) {
        self.barriers().clear();
    }

    /// Runs `work` when every earlier mutation of `key` and of the keys related to it has ended.
    pub(super) async fn run<T, Work, Fut>(
        self: &Arc<Self>,
        gate: &RepositoryGitRunner,
        reads: &Arc<ReadCoordinator>,
        key: &str,
        trust: MutationTrust,
        work: Work,
    ) -> Result<T>
    where
        Work: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut turn = {
            let mut barriers = self.barriers();
            let ahead: Vec<CancellationToken> = barriers
                .iter()
                .filter(|(other, _)| related(key, other))
                .map(|(_, barrier)| barrier.released.clone())
                .collect();
            let token = self.next_token.fetch_add(1, Ordering::Relaxed);
            let released = CancellationToken::new();
            barriers.insert(
                key.to_owned(),
                Barrier {
                    token,
                    released: released.clone(),
                },
            );
            Turn {
                queues: Arc::clone(self),
                reads: Arc::clone(reads),
                key: key.to_owned(),
                token,
                released,
                ahead: Some(ahead),
                arrived: false,
            }
        };

        let cancel = operation_cancellation();
        let cancelled = async {
            match &cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let ahead = turn.ahead.clone().unwrap_or_default();
        tokio::select! {
            biased;
            // The turn keeps its barrier until the work ahead has ended, so cancelling a queued
            // job never lets the next one start early.
            () = cancelled => return Err(GitError::Cancelled.into()),
            () = all_released(&ahead) => {}
        }
        turn.ahead = None;
        turn.arrived = true;
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(GitError::Cancelled.into());
        }
        reads.invalidate();
        match trust {
            MutationTrust::Required => gate.authorized(key, work).await,
            MutationTrust::NotRequired => work().await,
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.arrived {
            self.reads.invalidate();
        }
        let ahead = self.ahead.take().filter(|ahead| !ahead.is_empty());
        match (ahead, tokio::runtime::Handle::try_current()) {
            // Given up while queued. The barrier stays until everything ahead has ended.
            (Some(ahead), Ok(runtime)) => {
                let queues = Arc::clone(&self.queues);
                let (key, token, released) = (self.key.clone(), self.token, self.released.clone());
                runtime.spawn(async move {
                    all_released(&ahead).await;
                    queues.release(&key, token, &released);
                });
            }
            _ => self.queues.release(&self.key, self.token, &self.released),
        }
    }
}
