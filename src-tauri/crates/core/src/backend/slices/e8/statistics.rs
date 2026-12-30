//! Repository statistics: the reads in flight, and what ends them early.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::backend::{map_git_failure, Backend, Extension};
use crate::error::{Error, GitError, Result};
use crate::ipc::OwnerId;
use crate::repositories::statistics::{
    statistics_limits, Statistics, StatisticsCancel, StatisticsRequest, StatisticsService,
};

/// How many reads run at once, over all windows.
const READ_LIMIT: usize = 4;

const TOO_SLOW: &str =
    "Calculating the statistics took too long. Narrow the date range or increase the Computation limit.";

/// The window, the repository and the name the window gave the read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ReadKey {
    owner_id: OwnerId,
    repository_id: String,
    read_id: String,
}

struct ActiveRead {
    /// Tells a read from the one that superseded it under the same key.
    number: u64,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Active {
    reads: HashMap<ReadKey, ActiveRead>,
    started: u64,
}

/// The reads in flight and the caches of the service. A read ends with its tab, its window or
/// the application; cancelling it ends its Git process.
#[derive(Default)]
pub(super) struct StatisticsReads {
    service: StatisticsService,
    active: Mutex<Active>,
}

impl Extension for StatisticsReads {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self::default()
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.release(|key| key.owner_id == owner_id && key.repository_id == repository_id);
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.release(|key| key.owner_id == owner_id);
    }

    fn shutdown(&self) {
        self.release(|_| true);
        self.service.clear();
    }
}

impl StatisticsReads {
    fn active(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels and forgets the reads whose key matches.
    fn release(&self, matches: impl Fn(&ReadKey) -> bool) {
        self.active().reads.retain(|key, read| {
            let released = matches(key);
            if released {
                read.cancel.cancel();
            }
            !released
        });
    }

    /// Takes a place among the reads. A read under the same key is cancelled: the window asked
    /// again, and the new read takes its place.
    fn begin(&self, key: ReadKey) -> Result<ReadGuard<'_>> {
        let mut active = self.active();
        if active.reads.len() >= READ_LIMIT && !active.reads.contains_key(&key) {
            return Err(Error::unavailable("Too many statistics reads. Cancel a read first."));
        }
        active.started += 1;
        let number = active.started;
        let cancel = CancellationToken::new();
        let read = ActiveRead {
            number,
            cancel: cancel.clone(),
        };
        if let Some(superseded) = active.reads.insert(key.clone(), read) {
            superseded.cancel.cancel();
        }
        Ok(ReadGuard {
            reads: self,
            key,
            number,
            cancel,
        })
    }

    /// The tokens of the reads in flight.
    #[cfg(test)]
    pub(super) fn tokens(&self) -> Vec<CancellationToken> {
        self.active().reads.values().map(|read| read.cancel.clone()).collect()
    }
}

/// Gives the place of a read back when the read ends, unless another read has taken it.
struct ReadGuard<'a> {
    reads: &'a StatisticsReads,
    key: ReadKey,
    number: u64,
    cancel: CancellationToken,
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.reads.active();
        if active
            .reads
            .get(&self.key)
            .is_some_and(|read| read.number == self.number)
        {
            active.reads.remove(&self.key);
        }
    }
}

/// `getStatistics`.
pub(super) async fn statistics(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &StatisticsRequest,
) -> Result<Statistics> {
    backend.operation_session(owner_id, &request.id)?;
    let reads = backend.extension::<StatisticsReads>();
    let guard = reads.begin(ReadKey {
        owner_id,
        repository_id: request.id.clone(),
        read_id: request.read_id.clone(),
    })?;
    // Looked up again now that a close would find the read: a tab closed between the first
    // lookup and the registration leaves nothing running.
    let session = backend.operation_session(owner_id, &request.id)?;
    let runner = backend.runner();
    let read = reads
        .service
        .read(runner.as_ref(), session.cwd(), request, &guard.cancel);
    tokio::pin!(read);
    let deadline = Duration::from_millis(statistics_limits(request.limit_scale).timeout_ms);
    let result = tokio::select! {
        biased;
        result = &mut read => result,
        () = tokio::time::sleep(deadline) => {
            let too_slow = !guard.cancel.is_cancelled();
            guard.cancel.cancel();
            match read.await {
                Err(error) if too_slow && error.is_cancelled() => Err(GitError::Timeout.into()),
                result => result,
            }
        }
    };
    result.map_err(|error| {
        if error.is_timeout() {
            Error::unavailable(TOO_SLOW)
        } else {
            map_git_failure(error, "Git could not calculate statistics.")
        }
    })
}

/// `cancelStatistics`: ends the read this window started under that name, if it is running.
pub(super) fn cancel(backend: &Arc<Backend>, owner_id: OwnerId, request: &StatisticsCancel) {
    let key = ReadKey {
        owner_id,
        repository_id: request.id.clone(),
        read_id: request.read_id.clone(),
    };
    if let Some(read) = backend.extension::<StatisticsReads>().active().reads.get(&key) {
        read.cancel.cancel();
    }
}
