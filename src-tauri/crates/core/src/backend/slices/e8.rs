//! The facade slice for Git settings, signing, statistics, bisect, lean branching and Git-flow.
//!
//! Every channel does what its handler in `register.ts` and its method of the old
//! `RepositoryService` did, in the same order: the window's session, the checks before the queue,
//! the mutation queue or an operation, the service, and the service's errors as the failures a
//! window is shown.
//!
//! State: the statistics reads in flight with the statistics caches
//! ([`statistics::StatisticsReads`]), and the environment the user's own Git configuration is
//! looked up in ([`settings::GlobalConfiguration`]).

mod bisect;
mod git_flow;
mod lean;
mod settings;
mod signing;
mod statistics;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::backend::Backend;
use crate::ipc::{channels, Caller, RepositorySession, Router};
use crate::repositories::bisect::RepositoryBisectActionRequest;
use crate::repositories::gitflow::RepositoryGitFlowActionRequest;
use crate::repositories::lean_branching::{RepositoryLeanAction, RepositoryLeanRead};
use crate::repositories::settings::{OpenIssue, SaveGitSettings, SettingsTarget};
use crate::repositories::signing::{RepositorySigningSettingsRequest, RepositoryVerifySignatureRequest};
use crate::repositories::statistics::{StatisticsCancel, StatisticsRequest};

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    let _ = backend.extension::<settings::GlobalConfiguration>();
    let _ = backend.extension::<statistics::StatisticsReads>();

    let shared = Arc::clone(backend);
    router.register(
        channels::SETTINGS_GET_GIT,
        move |caller: Caller, request: SettingsTarget| {
            let backend = Arc::clone(&shared);
            async move { settings::git_settings(&backend, caller.owner_id, request.id.as_deref()).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::SETTINGS_SAVE_GIT,
        move |caller: Caller, request: SaveGitSettings| {
            let backend = Arc::clone(&shared);
            async move {
                let saved = settings::save(&backend, caller.owner_id, &request).await?;
                backend.settings_changed();
                Ok(saved)
            }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::SETTINGS_OPEN_ISSUE,
        move |caller: Caller, request: OpenIssue| {
            let backend = Arc::clone(&shared);
            async move { settings::open_issue(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_SIGNING_SETTINGS,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { signing::signing_settings(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_SET_SIGNING_KEY,
        move |caller: Caller, request: RepositorySigningSettingsRequest| {
            let backend = Arc::clone(&shared);
            async move { signing::set_key(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_VERIFY_SIGNATURE,
        move |caller: Caller, request: RepositoryVerifySignatureRequest| {
            let backend = Arc::clone(&shared);
            async move { signing::verify(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_STATISTICS,
        move |caller: Caller, request: StatisticsRequest| {
            let backend = Arc::clone(&shared);
            async move { statistics::statistics(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_CANCEL_STATISTICS,
        move |caller: Caller, request: StatisticsCancel| {
            statistics::cancel(&shared, caller.owner_id, &request);
            async { Ok(()) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_BISECT,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { bisect::bisect_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_BISECT_OPERATION,
        move |caller: Caller, request: RepositoryBisectActionRequest| {
            let backend = Arc::clone(&shared);
            async move { bisect::start_bisect_operation(&backend, caller.owner_id, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_LEAN,
        move |caller: Caller, request: RepositoryLeanRead| {
            let backend = Arc::clone(&shared);
            async move { lean::lean_context(&backend, caller.owner_id, &request).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_LEAN,
        move |caller: Caller, request: RepositoryLeanAction| {
            let backend = Arc::clone(&shared);
            async move { lean::start_lean(&backend, caller.owner_id, request) }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_GET_GIT_FLOW,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&shared);
            async move { git_flow::git_flow_context(&backend, caller.owner_id, &request.id).await }
        },
    );

    let shared = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_GIT_FLOW_OPERATION,
        move |caller: Caller, request: RepositoryGitFlowActionRequest| {
            let backend = Arc::clone(&shared);
            async move { git_flow::start_git_flow_operation(&backend, caller.owner_id, request) }
        },
    );
}
