//! The facade slice for the hosting accounts, notifications and activity, and for opening a pull
//! request.
//!
//! The eighteen `hosting:*` channels are calls of the one [`HostingService`], which [`Hosting`]
//! builds and whose lifecycle it follows. Addresses the service names are opened in the user's
//! browser through the shell. `repository:open-pull-request` is in [`pull_request`].
//!
//! The answers are the contract's result shapes only: no device code, token or stored account
//! record leaves the service.

mod pull_request;

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::backend::{Backend, Extension};
use crate::clock::Clock;
use crate::error::{Error, Result};
use crate::hosting::account_store::HostingAccountStore;
use crate::hosting::github_oauth::GitHubOAuth;
use crate::hosting::github_provider::{GitHubProvider, HostingActivityRequest};
use crate::hosting::preferences_store::HostingPreferencesStore;
use crate::hosting::secrets::KeyringEncryption;
use crate::hosting::server_provider::hosting_provider_factory;
use crate::hosting::service::{
    HostingAccountRequest, HostingActivitySelection, HostingCloneSelection, HostingConnectRequest,
    HostingNotificationPreference, HostingOAuthRequest, HostingRepositoriesRequest, HostingRepositoryRequest,
    HostingService, HostingServiceOptions, DEFAULT_NOTIFICATION_INTERVAL,
};
use crate::http::SharedHttp;
use crate::ipc::validate::Validate;
use crate::ipc::{channels, Caller, OwnerId, Router};

/// Where the user enters the code of a device authorization.
const DEVICE_PAGE: &str = "https://github.com/login/device";
/// Where the user creates a GitHub access token.
const TOKEN_SETTINGS_PAGE: &str = "https://github.com/settings/tokens";

/// The hosting accounts of the application.
pub(crate) struct Hosting {
    service: Arc<HostingService>,
    /// The service's shutdown, once it has begun.
    ending: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(not(test))]
fn oauth(transport: SharedHttp, clock: Clock) -> GitHubOAuth {
    GitHubOAuth::from_environment(transport).with_clock(clock)
}

/// Tests have a registration of their own: the one of the environment they run in is neither
/// known nor theirs to use.
#[cfg(test)]
fn oauth(transport: SharedHttp, clock: Clock) -> GitHubOAuth {
    GitHubOAuth::new("synthetic-client-id", transport).with_clock(clock)
}

impl Extension for Hosting {
    fn create(backend: &Arc<Backend>) -> Self {
        let paths = backend.paths();
        let http = backend.http();
        let clock = backend.clock();
        let encryption = Arc::new(KeyringEncryption::new(Arc::clone(backend.key_provider())));
        let service = HostingService::new(HostingServiceOptions {
            store: HostingAccountStore::new(paths.hosting_credentials.clone(), encryption),
            github: Arc::new(GitHubProvider::new(Arc::clone(http)).with_clock(Arc::clone(clock))),
            provider_factory: hosting_provider_factory(Arc::clone(http), Arc::clone(clock)),
            oauth: oauth(Arc::clone(http), Arc::clone(clock)),
            preferences: HostingPreferencesStore::new(Some(paths.hosting_preferences.clone())),
            notification_interval: DEFAULT_NOTIFICATION_INTERVAL,
            clock: Arc::clone(clock),
            shell: Arc::clone(backend.shell()),
        });
        Self {
            service: Arc::new(service),
            ending: Mutex::new(None),
        }
    }

    fn main_window_opened(&self, owner_id: OwnerId) {
        self.service.attach_owner(owner_id);
    }

    fn document_loading(&self, owner_id: OwnerId) {
        self.service.cancel(owner_id);
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.service.dispose_owner(owner_id);
    }

    /// Starts the service's own shutdown. [`HostingService::dispose`] is not called first: it also
    /// cancels a token renewal whose exchange is under way, and with it loses the pair that
    /// [`HostingService::shutdown`] waits for and saves.
    fn shutdown(&self) {
        let service = Arc::clone(&self.service);
        let ending = tokio::spawn(async move { service.shutdown().await });
        *self.ending.lock().unwrap_or_else(PoisonError::into_inner) = Some(ending);
    }

    fn settled(&self) -> BoxFuture<'static, ()> {
        let ending = self.ending.lock().unwrap_or_else(PoisonError::into_inner).take();
        Box::pin(async move {
            if let Some(ending) = ending {
                let _ = ending.await;
            }
        })
    }
}

/// Opens an address the service named. The answer is `null`.
async fn open_link(backend: &Backend, url: &str) -> Result<()> {
    backend
        .shell()
        .open_external(url)
        .await
        .map_err(|_| Error::unavailable("The system browser could not be opened."))
}

/// Registers `handle` for `channel` and hands it the backend and the service with every request.
///
/// `handle` itself runs when the request arrives, which is when the service's methods want to be
/// called: they note the state of the calling window at that moment.
fn route<Input, Output, Handle, Fut>(router: &mut Router, backend: &Arc<Backend>, channel: &'static str, handle: Handle)
where
    Input: DeserializeOwned + Validate + Send + 'static,
    Output: Serialize + 'static,
    Handle: Fn(Arc<Backend>, Arc<HostingService>, OwnerId, Input) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Output>> + Send + 'static,
{
    let backend = Arc::clone(backend);
    let service = Arc::clone(&backend.extension::<Hosting>().service);
    router.register(channel, move |caller: Caller, request: Input| {
        handle(Arc::clone(&backend), Arc::clone(&service), caller.owner_id, request)
    });
}

/// Registers a channel that opens the address `address` finds for the request.
fn route_link<Input, Address>(router: &mut Router, backend: &Arc<Backend>, channel: &'static str, address: Address)
where
    Input: DeserializeOwned + Validate + Send + 'static,
    Address: Fn(&HostingService, OwnerId, &Input) -> Result<String> + Send + Sync + 'static,
{
    route(
        router,
        backend,
        channel,
        move |backend, service, owner, request: Input| {
            let url = address(&service, owner, &request);
            async move { open_link(&backend, &url?).await }
        },
    );
}

/// Registers this slice's request channels and creates the state it keeps in the backend.
pub(crate) fn register(router: &mut Router, backend: &Arc<Backend>) {
    // Created now, so that its lifecycle hooks exist before the first window.
    let hosting = backend.extension::<Hosting>();
    backend.git_credentials().connect(hosting.service.git_credentials());

    // Accounts.
    route(
        router,
        backend,
        channels::HOSTING_LIST_ACCOUNTS,
        |_, service, _, (): ()| async move { service.list().await },
    );
    route(
        router,
        backend,
        channels::HOSTING_CONNECT_ACCOUNT,
        |_, service, owner, request: HostingConnectRequest| service.connect_token(owner, request),
    );
    route(
        router,
        backend,
        channels::HOSTING_DISCONNECT_ACCOUNT,
        |_, service, _, request: HostingAccountRequest| service.disconnect(&request.account_id),
    );
    route(
        router,
        backend,
        channels::HOSTING_USE_FOR_GIT,
        |_, service, _, request: HostingAccountRequest| service.use_for_git(&request.account_id),
    );
    route_link(
        router,
        backend,
        channels::HOSTING_MANAGE_CREDENTIAL,
        |service, _, request: &HostingAccountRequest| service.credential_management_url(&request.account_id),
    );
    route_link(
        router,
        backend,
        channels::HOSTING_OPEN_TOKEN_SETTINGS,
        |_, _, (): &()| Ok(TOKEN_SETTINGS_PAGE.to_owned()),
    );
    route(
        router,
        backend,
        channels::HOSTING_BEGIN_OAUTH,
        |backend, service, owner, request: HostingOAuthRequest| {
            let authorization = service.begin_oauth(owner, request);
            async move {
                let state = authorization.await?;
                if backend.shell().open_external(DEVICE_PAGE).await.is_err() {
                    service.cancel(owner);
                    return Err(Error::unavailable(
                        "The system browser could not be opened. Start OAuth again.",
                    ));
                }
                Ok(state)
            }
        },
    );
    route(
        router,
        backend,
        channels::HOSTING_POLL_OAUTH,
        |_, service, owner, (): ()| service.poll_oauth(owner),
    );
    route(
        router,
        backend,
        channels::HOSTING_CANCEL_REQUESTS,
        |_, service, owner, (): ()| {
            service.cancel(owner);
            async { Ok(()) }
        },
    );

    // Repositories.
    route(
        router,
        backend,
        channels::HOSTING_LIST_REPOSITORIES,
        |_, service, owner, request: HostingRepositoriesRequest| service.list_repositories(owner, request),
    );
    route(
        router,
        backend,
        channels::HOSTING_GET_CLONE_TARGET,
        |_, service, owner, request: HostingCloneSelection| {
            let target = service.clone_target(owner, &request);
            async move { target }
        },
    );
    route_link(
        router,
        backend,
        channels::HOSTING_OPEN_REPOSITORY,
        |service, owner, request: &HostingRepositoryRequest| service.repository_url(owner, request),
    );

    // Activity and notifications.
    route(
        router,
        backend,
        channels::HOSTING_LIST_ACTIVITY,
        |_, service, owner, request: HostingActivityRequest| service.list_activity(owner, request),
    );
    route_link(
        router,
        backend,
        channels::HOSTING_OPEN_ACTIVITY,
        |service, owner, request: &HostingActivitySelection| service.activity_url(owner, request),
    );
    route(
        router,
        backend,
        channels::HOSTING_GET_NOTIFICATIONS,
        |_, service, _, (): ()| async move { service.get_notifications().await },
    );
    route(
        router,
        backend,
        channels::HOSTING_SET_NOTIFICATIONS,
        |_, service, _, request: HostingNotificationPreference| service.set_notifications(request),
    );
    route(
        router,
        backend,
        channels::HOSTING_REFRESH_NOTIFICATIONS,
        |_, service, _, request: HostingAccountRequest| service.refresh_notifications(&request.account_id),
    );
    route_link(
        router,
        backend,
        channels::HOSTING_OPEN_NOTIFICATION,
        |service, _, request: &HostingActivitySelection| service.notification_url(request),
    );

    route(
        router,
        backend,
        channels::REPOSITORY_OPEN_PULL_REQUEST,
        |backend, service, owner, request: pull_request::RepositoryPullRequestHandoff| async move {
            pull_request::open(&backend, &service, owner, request).await
        },
    );
}

#[cfg(test)]
mod tests;
