//! Long-running operations of open repositories, and the automatic fetches that are scheduled
//! for them.

use std::future::Future;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::mutation::in_operation;
use super::state::AsOwner;
use super::Backend;
use crate::dto::{RepositoryOperation, RepositorySummary};
use crate::error::{Error, Result};
use crate::git::repository_runner::inherit_scope;
use crate::ipc::{OwnerId, Validate, Validation};
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome, OperationStart};
use crate::repositories::remote::{read_remotes, RepositoryRemote};

/// How many commands a verbose operation lists in front of its output.
const VERBOSE_COMMAND_LIMIT: usize = 100;

/// `{ enabled }`: whether remotes are fetched automatically at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomaticFetch {
    pub enabled: bool,
}

impl Validate for AutomaticFetch {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

impl Backend {
    /// Accepts a long-running operation and starts `work` for it. The returned record is the
    /// accepted, running state; everything after it reaches the owning window as
    /// `repository:operation-changed` events.
    ///
    /// Inside `work` the operation's cancellation is in scope: a mutation queued with
    /// [`Backend::with_repository_mutation`] gives up its place when the user cancels, and
    /// [`operation_cancellation`](super::operation_cancellation) returns the token. An
    /// authorization the caller holds is carried into `work`. When the user asked for verbose
    /// Git output, the commands the operation displayed are listed in front of its output.
    ///
    /// One operation runs per repository at a time, whichever window started it; a second one is
    /// refused with `OPERATION_FAILED`. An external tool is the exception: it runs beside anything.
    pub fn start_operation<Work, Fut>(&self, descriptor: OperationDescriptor, work: Work) -> Result<RepositoryOperation>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        self.accept_operation(descriptor, false, work)
    }

    /// Like [`Backend::start_operation`], for long work that changes nothing another operation of the
    /// repository could depend on: it runs beside anything, like an external tool. Such work does not
    /// queue as a mutation, so it checks the trust itself with [`Backend::authorized`].
    pub fn start_operation_beside<Work, Fut>(
        &self,
        descriptor: OperationDescriptor,
        work: Work,
    ) -> Result<RepositoryOperation>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        self.accept_operation(descriptor, true, work)
    }

    fn accept_operation<Work, Fut>(
        &self,
        descriptor: OperationDescriptor,
        beside: bool,
        work: Work,
    ) -> Result<RepositoryOperation>
    where
        Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
    {
        let Some(backend) = self.this.upgrade() else {
            return Err(Error::other(OperationStart::ShutDown));
        };
        let initial_command = descriptor.command.clone();
        // The work runs on a task of its own. Its future is made here, on the caller's task, so
        // it keeps the caller's authorization; the handle follows once the registry has it.
        let (accepted, handle) = oneshot::channel::<OperationHandle>();
        let run = inherit_scope(async move {
            let handle = handle
                .await
                .map_err(|_| Error::internal("The operation was not started."))?;
            let verbose = backend
                .productivity
                .read()
                .await
                .map(|preferences| preferences.verbose_git_output)
                .unwrap_or(false);
            if !verbose {
                return in_operation(handle.cancel.clone(), work(handle)).await;
            }
            let commands = Arc::new(Mutex::new(
                Some(initial_command)
                    .filter(|command| !command.is_empty())
                    .into_iter()
                    .collect::<Vec<String>>(),
            ));
            let (id, recorded) = (handle.id().to_owned(), Arc::clone(&commands));
            // What the operation displays now is the descriptor's command, which is already listed.
            let last = Mutex::new(backend.operations.get(&id).map(|operation| operation.command));
            let subscription = backend.operations.subscribe(Arc::new(move |_, operation| {
                if operation.id != id {
                    return;
                }
                let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
                if last.as_deref() == Some(operation.command.as_str()) {
                    return;
                }
                *last = Some(operation.command.clone());
                let mut recorded = recorded.lock().unwrap_or_else(PoisonError::into_inner);
                if recorded.len() < VERBOSE_COMMAND_LIMIT && !operation.command.is_empty() {
                    recorded.push(operation.command.clone());
                }
            }));
            let outcome = in_operation(handle.cancel.clone(), work(handle)).await;
            subscription.release();
            let mut outcome = outcome?;
            let commands = commands.lock().unwrap_or_else(PoisonError::into_inner);
            let listed: Vec<String> = commands.iter().map(|command| format!("$ {command}")).collect();
            outcome.output = format!("{}\n{}", listed.join("\n"), outcome.output);
            Ok(outcome)
        });
        let _runtime = self.runtime.enter();
        let begin = move |handle| {
            let _ = accepted.send(handle);
            run
        };
        let started = if beside {
            self.operations.start_beside(descriptor, begin)
        } else {
            self.operations.start(descriptor, begin)
        };
        started.map_err(|refusal| match refusal {
            OperationStart::Busy => Error::operation_failed("An operation is already running for this repository."),
            OperationStart::ShutDown => Error::other(refusal),
            OperationStart::TooManyTools => Error::operation_failed(refusal.to_string()),
        })
    }

    /// The window's operations, newest first.
    pub fn list_operations(&self, owner: impl AsOwner) -> Vec<RepositoryOperation> {
        self.operations.list(owner.owner_id())
    }

    /// Asks an operation of the window to stop. `None` when the window has no such operation.
    pub fn cancel_operation(&self, owner: impl AsOwner, operation_id: &str) -> Option<RepositoryOperation> {
        self.operations.cancel(owner.owner_id(), operation_id)
    }

    // ----- Automatic fetch -----

    /// The repository's remotes with the automatic-fetch preference of each.
    pub async fn read_configured_remotes(
        &self,
        repository_id: &str,
        cwd: impl AsRef<Path>,
    ) -> Result<Vec<RepositoryRemote>> {
        let enabled = self.fetch_preferences.is_globally_enabled().await?;
        self.automatic_fetch_enabled.store(enabled, Ordering::SeqCst);
        let (remotes, disabled) = tokio::try_join!(
            read_remotes(self.reads.as_ref(), cwd.as_ref()),
            self.fetch_preferences.disabled_remotes(repository_id),
        )?;
        Ok(remotes
            .into_iter()
            .map(|remote| RepositoryRemote {
                fetch_automatically: !disabled.contains(&remote.name),
                ..remote
            })
            .collect())
    }

    pub async fn automatic_fetch(&self) -> Result<AutomaticFetch> {
        let enabled = self.fetch_preferences.is_globally_enabled().await?;
        self.automatic_fetch_enabled.store(enabled, Ordering::SeqCst);
        Ok(AutomaticFetch { enabled })
    }

    /// Turns automatic fetching on or off for every repository, and reschedules every open one.
    pub async fn set_automatic_fetch(&self, enabled: bool) -> Result<AutomaticFetch> {
        self.fetch_preferences.set_globally_enabled(enabled).await?;
        self.automatic_fetch_enabled.store(enabled, Ordering::SeqCst);
        let mut open: Vec<(OwnerId, RepositorySummary)> = {
            let state = self.state();
            state
                .sessions
                .iter()
                .flat_map(|(owner_id, sessions)| {
                    sessions
                        .values()
                        .iter()
                        .map(move |summary| (*owner_id, summary.clone()))
                })
                .collect()
        };
        open.sort_by_key(|(owner_id, _)| *owner_id);
        join_all(
            open.iter()
                .map(|(owner_id, summary)| self.refresh_background_fetch(*owner_id, summary)),
        )
        .await;
        Ok(AutomaticFetch { enabled })
    }

    /// Schedules the automatic fetches of an open repository for the remotes that have them
    /// enabled, or none at all when the repository is not trusted or fetching is turned off.
    /// Call it with what [`Backend::read_configured_remotes`] returned whenever remotes were read
    /// or changed.
    pub fn configure_background_fetch(&self, owner: impl AsOwner, repository_id: &str, remotes: &[RepositoryRemote]) {
        let owner_id = owner.owner_id();
        let trusted = self
            .state()
            .session(owner_id, repository_id)
            .is_some_and(|summary| summary.trusted == Some(true));
        let enabled: Vec<&str> = if trusted && self.automatic_fetch_enabled.load(Ordering::SeqCst) {
            remotes
                .iter()
                .filter(|remote| remote.fetch_automatically)
                .map(|remote| remote.name.as_str())
                .collect()
        } else {
            Vec::new()
        };
        let _runtime = self.runtime.enter();
        for operation_id in self.background_fetch.configure(owner_id, repository_id, &enabled) {
            self.operations.cancel(owner_id, &operation_id);
        }
    }

    /// Reads the repository's remotes and schedules its automatic fetches. A repository whose
    /// remotes cannot be read is not fetched until a later read succeeds.
    pub async fn refresh_background_fetch(&self, owner: impl AsOwner, summary: &RepositorySummary) {
        let owner_id = owner.owner_id();
        let cwd = summary.worktree_path.as_deref().unwrap_or(&summary.common_dir);
        match self.read_configured_remotes(&summary.id, cwd).await {
            Ok(remotes) => {
                let current = self
                    .state()
                    .session(owner_id, &summary.id)
                    .is_some_and(|session| session.path == summary.path);
                if current {
                    self.configure_background_fetch(owner_id, &summary.id, &remotes);
                }
            }
            Err(_) => {
                let _runtime = self.runtime.enter();
                for operation_id in self.background_fetch.remove(owner_id, &summary.id) {
                    self.operations.cancel(owner_id, &operation_id);
                }
            }
        }
    }

    /// Starts the repository's next automatic fetch now instead of at its due time, and resolves
    /// with the accepted operation's identifier. `None` when nothing was started.
    pub fn run_background_fetch_now(
        &self,
        owner: impl AsOwner,
        repository_id: &str,
    ) -> impl Future<Output = Option<String>> + Send + 'static {
        let _runtime = self.runtime.enter();
        self.background_fetch.run_now(owner.owner_id(), repository_id)
    }
}
