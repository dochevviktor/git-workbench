//! The facade slice for references, worktrees and submodules.
//!
//! Every channel does what its handler in `register.ts` and its method of the old
//! `RepositoryService` did, in the same order: the window's session, the checks before the queue,
//! the mutation queue or an operation, the service, and the service's errors as the failures a
//! window is shown. The slice keeps no state of its own.
//!
//! It also provides the worktree locator port ([`Backend::provide_worktree_locator`]): the
//! worktree branch of the original's `resolveLocation`.

mod references;
mod submodules;
mod worktrees;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::backend::Backend;
use crate::ipc::{channels, Caller, RepositorySession, Router};
use crate::operations::OperationHandle;
use crate::repositories::reference::{CommandCallback, RepositoryReferenceActionRequest};
use crate::repositories::submodule::{
    RepositoryOpenSubmoduleRequest, RepositorySubmoduleActionRequest, RepositorySubmoduleComparisonRequest,
};
use crate::repositories::worktree::RepositoryWorktreeActionRequest;

/// A Git command as an operation displays it: `git`, then every argument as a JSON string, as the
/// original wrote it with `JSON.stringify`.
fn displayed_command(args: &[String]) -> String {
    std::iter::once("git".to_owned())
        .chain(
            args.iter()
                .map(|argument| serde_json::to_string(argument).unwrap_or_else(|_| format!("\"{argument}\""))),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shows each command a service is about to run as the command of the operation.
pub(crate) fn command_observer(handle: &OperationHandle) -> CommandCallback {
    let handle = handle.clone();
    Arc::new(move |args: &[String]| handle.set_command(&displayed_command(args)))
}

/// Registers this slice's request channels and provides the worktree locator.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    backend.provide_worktree_locator(Arc::new(worktrees::RegisteredWorktrees));

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_REFERENCE_CONTEXT,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { references::reference_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_APPLY_REFERENCE_ACTION,
        move |caller: Caller, request: RepositoryReferenceActionRequest| {
            let backend = Arc::clone(&shared);
            async move { references::start_reference_action(&backend, caller.owner_id, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_WORKTREES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { worktrees::worktree_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_WORKTREE_OPERATION,
        move |caller: Caller, request: RepositoryWorktreeActionRequest| {
            let backend = Arc::clone(&shared);
            async move { worktrees::start_worktree_operation(&backend, caller.owner_id, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_SUBMODULES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { submodules::submodule_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_SUBMODULE_COMPARISON,
        move |caller: Caller, request: RepositorySubmoduleComparisonRequest| {
            let backend = Arc::clone(&shared);
            async move { submodules::submodule_comparison(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_SUBMODULE_OPERATION,
        move |caller: Caller, request: RepositorySubmoduleActionRequest| {
            let backend = Arc::clone(&shared);
            async move { submodules::start_submodule_operation(&backend, caller.owner_id, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_OPEN_SUBMODULE,
        move |caller: Caller, request: RepositoryOpenSubmoduleRequest| {
            let backend = Arc::clone(&shared);
            async move {
                let summary =
                    submodules::open_submodule(&backend, caller.owner_id, &request.id, &request.submodule_id).await?;
                // The window selects the tab it was given, as after every other way of opening one.
                backend.emit(
                    caller,
                    channels::EVENT_REPOSITORY_ACTIVATED,
                    serde_json::to_value(&summary)?,
                );
                Ok(summary)
            }
        },
    );
}
