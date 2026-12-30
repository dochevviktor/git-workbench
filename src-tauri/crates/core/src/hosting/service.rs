//! The user's hosting accounts and everything that needs their credentials.
//!
//! The service connects accounts (a typed token or GitHub's device authorization), keeps their
//! credentials (in memory for a session-only account, sealed by the account store for a saved
//! one), lists hosted repositories and activity, polls notifications, and answers Git's credential
//! requests through [`CredentialSource`].
//!
//! Three rules hold everywhere in this module:
//!
//! - A credential leaves the service only towards the server of the account it was saved for: as
//!   the token argument of that account's provider, or as the answer to a Git credential request
//!   whose destination lies below that account's server address. Results, events, errors and
//!   `Debug` output carry public account metadata only.
//! - Every decision that depends on an account is re-checked against the account's identity after
//!   each wait, so a result that arrives after sign-out, replacement or a closed window is
//!   discarded instead of applied.
//! - Changes to the set of accounts and to a credential are serialized, and each one is on disk
//!   before it is visible in memory. The one exception is a renewed token pair that cannot be
//!   written: the pair it replaces is spent, so the new one is used from memory and written at
//!   the next occasion.
//!
//! Work that must not stop half-way (a login, a sign-out, a token renewal, a notification check)
//! runs on tasks the service owns, so a caller that stops waiting cannot leave the store and the
//! memory disagreeing or lose a renewed token pair. [`HostingService::shutdown`] ends them, and
//! waits for a renewal that has already sent its refresh token to GitHub.

mod contract;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::{iso_timestamp, Clock};
use crate::error::{BackendError, Error, ErrorCode, Result};
use crate::git::credential_broker::{Credential, CredentialContext, CredentialSource};
use crate::ipc::channels::EVENT_HOSTING_NOTIFICATIONS_CHANGED;
use crate::ipc::validate::Validate;
use crate::ipc::OwnerId;
use crate::shell::{emit_to_main_windows, SharedShell};
use crate::text::utf16_len;

use super::account_store::{HostingAccount, HostingAccountStore, HostingAuthentication, HostingStorage, StoredAccount};
use super::credential_file::read_credential_file;
use super::github_oauth::{
    decode_oauth_tokens, encode_oauth_tokens, GitHubDeviceAuthorization, GitHubOAuth, GitHubOAuthGrant,
    GitHubOAuthTokens,
};
use super::github_provider::{
    HostedRepositories, HostedRepository, HostingActivityItem, HostingActivityKind, HostingActivityPage,
    HostingActivityRequest, HostingNotificationsRequest, HostingProvider, HostingProviderId,
};
use super::http::{encode_uri_component, epoch_millis, js_trim, sha256_hex};
use super::preferences_store::HostingPreferencesStore;
use super::repository::configured_pull_request_url;
use super::server_provider::{bitbucket_credential, bitbucket_password, hosting_server, HostingProviderFactory};

pub use contract::{
    HostedRepositoryDestination, HostingAccountRequest, HostingAccounts, HostingActivitySelection,
    HostingCloneProtocol, HostingCloneSelection, HostingCloneTarget, HostingConnectRequest, HostingNotificationAccount,
    HostingNotificationPreference, HostingNotificationSnapshot, HostingOAuthRequest, HostingOAuthResult,
    HostingOAuthState, HostingRepositoriesRequest, HostingRepositoryRequest,
};

/// How often an account's notifications are read when the server asks for nothing longer.
pub const DEFAULT_NOTIFICATION_INTERVAL: Duration = Duration::from_millis(300_000);

/// The deadline of a hosting request, after which it is cancelled.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(11_000);
/// The deadline of a login, which may wait for the user.
const LOGIN_TIMEOUT: Duration = Duration::from_millis(300_000);
/// Most accounts the service holds.
const MAX_ACCOUNTS: usize = 20;
/// Requests one window may have in progress.
const MAX_OWNER_REQUESTS: usize = 2;
/// An expiring token is renewed this long before it expires.
const RENEWAL_MARGIN_MS: i64 = 60_000;
/// The longest pause between notification checks after repeated failures.
const MAX_NOTIFICATION_BACKOFF_MS: i64 = 3_600_000;
/// How long [`HostingService::shutdown`] waits for cancelled work before it aborts what is left.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long a token renewal that has asked GitHub for the new pair may take to end when no window is
/// left. GitHub has [`HOSTING_TIMEOUT`](super::http::HOSTING_TIMEOUT) to answer.
const RENEWAL_GRACE: Duration = Duration::from_secs(15);

fn auth(message: &str) -> Error {
    Error::expected(ErrorCode::HostingAuth, message)
}

fn cancelled() -> Error {
    Error::unavailable("The hosting request was cancelled.")
}

fn check_signal(signal: &CancellationToken) -> Result<()> {
    if signal.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A token or packed credential: 10 to 16,384 printable ASCII characters without spaces.
fn is_token(value: &str) -> bool {
    (10..=16_384).contains(&value.len()) && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// A credential held in memory. It prints as `<redacted>`.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Where an account's credential is while the application runs.
#[derive(Clone)]
enum Held {
    /// A session-only account: the credential exists in this process only.
    Session(Secret),
    /// A saved account: the credential as the account store sealed it.
    Stored(StoredAccount),
    /// A saved account whose renewed token pair could not be written to the account store yet.
    /// `pending` is the pair in use. `saved` is what the store still holds for the account, a
    /// pair GitHub has spent: it keeps the account's record through the next write of the store
    /// and is never unsealed again.
    Unsaved { pending: Secret, saved: StoredAccount },
}

struct Holding {
    /// Counts replacements of the credential, so a reader can tell that what it read is stale.
    rotation: u64,
    held: Held,
}

/// One connected account.
///
/// The object is the account's identity: sign-out and replacement install another object, and
/// work in progress compares objects to learn that its account is gone. A token renewal keeps the
/// object and only replaces the credential inside it.
struct Entry {
    account: HostingAccount,
    holding: Mutex<Holding>,
}

impl Entry {
    fn new(account: HostingAccount, held: Held) -> Arc<Self> {
        Arc::new(Self {
            account,
            holding: Mutex::new(Holding { rotation: 0, held }),
        })
    }

    fn snapshot(&self) -> (u64, Held) {
        let holding = locked(&self.holding);
        (holding.rotation, holding.held.clone())
    }

    fn rotation(&self) -> u64 {
        locked(&self.holding).rotation
    }

    /// Whether the account has a record in the account store.
    fn is_stored(&self) -> bool {
        !matches!(locked(&self.holding).held, Held::Session(_))
    }

    /// Whether the account's credential is newer than its record in the account store.
    fn is_unsaved(&self) -> bool {
        matches!(locked(&self.holding).held, Held::Unsaved { .. })
    }

    fn rotate(&self, held: Held) {
        let mut holding = locked(&self.holding);
        holding.rotation += 1;
        holding.held = held;
    }

    /// Records that the pending credential read at `rotation` is in the account store now, as
    /// `sealed`. The credential itself does not change, so readers are not disturbed.
    fn settle(&self, rotation: u64, sealed: StoredAccount) {
        let mut holding = locked(&self.holding);
        if holding.rotation == rotation && matches!(holding.held, Held::Unsaved { .. }) {
            holding.held = Held::Stored(sealed);
        }
    }
}

/// Prints the account and where its credential is kept, never the credential.
impl std::fmt::Debug for Entry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Entry")
            .field("account", &self.account)
            .field("stored", &self.is_stored())
            .field("unsaved", &self.is_unsaved())
            .finish_non_exhaustive()
    }
}

/// A failure that several waiters of one renewal each receive.
#[derive(Debug, Clone)]
enum Failure {
    Expected(BackendError),
    Internal(String),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Expected(expected) => Failure::Expected(expected),
            other => Failure::Internal(other.to_string()),
        }
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Expected(expected) => Error::Expected(expected),
            Failure::Internal(message) => Error::Internal(message),
        }
    }
}

type Renewed = Shared<BoxFuture<'static, std::result::Result<Secret, Failure>>>;

/// A token renewal in progress. Everyone who needs the token of the same credential meanwhile
/// waits for it.
struct Renewal {
    id: u64,
    /// The credential being renewed: the account as it was connected when the renewal began. A
    /// reader of a credential that replaced it does not wait for this renewal.
    entry: Arc<Entry>,
    /// Cancelled when the account is signed out or its credential replaced: the pair the renewal
    /// yields then belongs to nobody.
    cancel: CancellationToken,
    /// The exchange with GitHub has been sent, so the refresh token may be spent.
    exchanging: bool,
    result: Renewed,
}

/// A request in progress on behalf of a window.
struct PendingRequest {
    id: u64,
    owner: OwnerId,
    account_id: Option<String>,
    cancel: CancellationToken,
}

/// The place a request took among its window's requests, before it is guarded.
struct Ticket {
    id: u64,
    cancel: CancellationToken,
}

/// Holds a request's place until it ends, however it ends.
struct Admission {
    inner: Arc<Inner>,
    id: u64,
    cancel: CancellationToken,
}

impl Admission {
    fn new(inner: &Arc<Inner>, ticket: Ticket) -> Self {
        Self {
            inner: Arc::clone(inner),
            id: ticket.id,
            cancel: ticket.cancel,
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.inner.state().pending.retain(|request| request.id != self.id);
    }
}

/// What a login is about, once its request has been checked.
struct LoginTarget {
    /// The account whose credential the login replaces.
    expected: Option<Arc<Entry>>,
    provider_id: HostingProviderId,
    /// The canonical address of the account's server.
    server_url: String,
    provider: Arc<dyn HostingProvider>,
}

/// A device authorization a window started.
struct OAuthSession {
    id: u64,
    authorization: GitHubDeviceAuthorization,
    request: HostingOAuthRequest,
    busy: bool,
    /// The account whose credential the authorization replaces.
    expected: Option<Arc<Entry>>,
}

/// What a poll of a device authorization took from its session when it began.
struct PollStart {
    session: u64,
    authorization: GitHubDeviceAuthorization,
    request: HostingOAuthRequest,
    expected: Option<Arc<Entry>>,
    generation: u64,
    admission: Admission,
}

/// The page of activity a window is looking at.
struct ActivityPage {
    id: u64,
    account_id: String,
    items: HashMap<String, HostingActivityItem>,
}

struct Timer {
    id: u64,
    cancel: CancellationToken,
}

/// The inbox of one account and the state of its polling.
struct NotificationState {
    id: u64,
    items: Vec<HostingActivityItem>,
    has_more: bool,
    checked_at: Option<String>,
    error: String,
    /// The wait before the next check.
    timer: Option<Timer>,
    /// The check in progress.
    controller: Option<CancellationToken>,
    failures: u32,
    /// Polling stopped because the credential was refused. A manual check that succeeds resumes it.
    paused: bool,
}

#[derive(Default)]
struct State {
    /// In the store's order, which also records the default Git account: the first one.
    entries: Vec<Arc<Entry>>,
    /// The servers below a path of a host that an account has been connected to. They are
    /// installations of their own: also without an account there, an account of the whole host does
    /// not answer for their repositories.
    path_servers: Vec<String>,
    pending: Vec<PendingRequest>,
    owner_generations: HashMap<OwnerId, u64>,
    oauth_sessions: HashMap<OwnerId, OAuthSession>,
    /// The repositories each window was shown, per account: only those can be selected.
    repositories: HashMap<OwnerId, HashMap<String, HashMap<String, HostedRepository>>>,
    activity_pages: HashMap<OwnerId, ActivityPage>,
    providers: HashMap<String, Arc<dyn HostingProvider>>,
    repository_providers: HashMap<OwnerId, HashMap<String, Arc<dyn HostingProvider>>>,
    preferences_error: String,
    renewals: Vec<Renewal>,
    notification_owners: HashSet<OwnerId>,
    notification_revision: u64,
    /// Server deadlines outlive the visible inbox and its opt-in/owner/credential resets.
    notification_deadlines: HashMap<String, i64>,
    notifications: HashMap<String, NotificationState>,
    serial: u64,
    disposed: bool,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn generation(&self, owner: OwnerId) -> u64 {
        self.owner_generations.get(&owner).copied().unwrap_or(0)
    }

    fn check_owner(&self, owner: OwnerId, generation: u64) -> Result<()> {
        if self.generation(owner) == generation {
            Ok(())
        } else {
            Err(cancelled())
        }
    }

    fn entry(&self, id: &str) -> Option<&Arc<Entry>> {
        self.entries.iter().find(|entry| entry.account.id == id)
    }

    fn require(&self, id: &str) -> Result<Arc<Entry>> {
        self.entry(id)
            .cloned()
            .ok_or_else(|| auth("The hosting account is no longer connected."))
    }

    /// Whether `entry` is still the connected account of its identifier.
    fn is_current(&self, entry: &Arc<Entry>) -> bool {
        self.entry(&entry.account.id)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    fn owner_is_busy(&self, owner: OwnerId) -> bool {
        self.pending.iter().any(|request| request.owner == owner)
    }

    fn check_capacity(&self, owner: OwnerId) -> Result<()> {
        if self.pending.iter().filter(|request| request.owner == owner).count() >= MAX_OWNER_REQUESTS {
            Err(Error::unavailable("Wait for the current hosting requests."))
        } else {
            Ok(())
        }
    }

    fn register(&mut self, owner: OwnerId, account_id: Option<&str>) -> Ticket {
        let id = self.next_id();
        let cancel = CancellationToken::new();
        self.pending.push(PendingRequest {
            id,
            owner,
            account_id: account_id.map(str::to_owned),
            cancel: cancel.clone(),
        });
        Ticket { id, cancel }
    }

    /// A repository the window was shown for the account.
    fn repository(&self, owner: OwnerId, account_id: &str, repository_id: &str) -> Result<HostedRepository> {
        self.require(account_id)?;
        self.repositories
            .get(&owner)
            .and_then(|accounts| accounts.get(account_id))
            .and_then(|repositories| repositories.get(repository_id))
            .cloned()
            .ok_or_else(|| Error::stale_snapshot("Refresh the repository list before selecting a repository."))
    }

    fn clear_repositories(&mut self, account_id: &str) {
        for repositories in self.repositories.values_mut() {
            repositories.remove(account_id);
        }
        for providers in self.repository_providers.values_mut() {
            providers.remove(account_id);
        }
        self.activity_pages.retain(|_, page| page.account_id != account_id);
    }

    /// Cancels the renewals of every credential the account has had.
    fn cancel_renewals(&self, account_id: &str) {
        for renewal in &self.renewals {
            if renewal.entry.account.id == account_id {
                renewal.cancel.cancel();
            }
        }
    }

    /// Whether a refresh token is with GitHub and the pair it buys is not yet saved.
    fn is_exchanging(&self) -> bool {
        self.renewals.iter().any(|renewal| renewal.exchanging)
    }

    fn stop_notifications(&mut self, account_id: &str) {
        if let Some(notification) = self.notifications.remove(account_id) {
            if let Some(timer) = notification.timer {
                timer.cancel.cancel();
            }
            if let Some(controller) = notification.controller {
                controller.cancel();
            }
        }
    }

    /// The time before which the account's server refuses another notification check, or zero.
    fn notification_deadline(&mut self, account_id: &str, now: i64) -> i64 {
        self.notification_deadlines.retain(|_, deadline| *deadline > now);
        self.notification_deadlines.get(account_id).copied().unwrap_or(0)
    }

    fn cancel_owner(&mut self, owner: OwnerId) {
        *self.owner_generations.entry(owner).or_insert(0) += 1;
        self.oauth_sessions.remove(&owner);
        for request in &self.pending {
            if request.owner == owner {
                request.cancel.cancel();
            }
        }
        self.repositories.remove(&owner);
        self.repository_providers.remove(&owner);
        self.activity_pages.remove(&owner);
    }

    fn dispose_owner(&mut self, owner: OwnerId) {
        self.cancel_owner(owner);
        self.notification_owners.remove(&owner);
        if self.notification_owners.is_empty() {
            let accounts: Vec<String> = self.notifications.keys().cloned().collect();
            for account_id in accounts {
                self.stop_notifications(&account_id);
            }
        }
    }
}

fn with_entry(entries: &[Arc<Entry>], entry: Arc<Entry>) -> Vec<Arc<Entry>> {
    let mut next = entries.to_vec();
    match next.iter().position(|other| other.account.id == entry.account.id) {
        Some(position) => next[position] = entry,
        None => next.push(entry),
    }
    next
}

fn server_of(account: &HostingAccount) -> Result<String> {
    hosting_server(account.provider, account.server_url.as_deref())
}

/// Whether `url` is on the server at `address` (same scheme, host and port), below the server's
/// path as whole segments, and names at least an owner and a repository there. The empty text after
/// a final slash is no name.
fn names_repository_on(url: &Url, address: &str) -> Result<bool> {
    let server = Url::parse(address).map_err(Error::other)?;
    let prefix = if server.path() == "/" { "" } else { server.path() };
    let below = url
        .path()
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| rest.split('/').filter(|name| !name.is_empty()).count() >= 2);
    Ok(below && url.origin().ascii_serialization() == server.origin().ascii_serialization())
}

/// The web page of an issue, a pull request or a notification's repository.
fn activity_address(server: &str, item: &HostingActivityItem) -> String {
    match item.number {
        Some(number) if item.kind != HostingActivityKind::Notification => format!(
            "{server}/{}/{}/{number}",
            item.repository,
            if item.kind == HostingActivityKind::Issue {
                "issues"
            } else {
                "pull"
            }
        ),
        _ => format!(
            "{server}/notifications?query={}",
            encode_uri_component(&format!("repo:{}", item.repository))
        ),
    }
}

/// Runs `work`, cancelling `signal` once `limit` has passed. The work is expected to end when its
/// signal is cancelled; it is never dropped half-way.
async fn with_deadline<T>(signal: &CancellationToken, limit: Duration, work: impl Future<Output = T>) -> T {
    tokio::pin!(work);
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut expired = false;
    loop {
        tokio::select! {
            biased;
            result = &mut work => return result,
            () = &mut deadline, if !expired => {
                expired = true;
                signal.cancel();
            }
        }
    }
}

/// A login that is not bound to the contract's token request: which account to replace, where the
/// account lives and how it authenticates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostingLogin {
    /// The account whose credential is replaced; `None` adds an account.
    pub account_id: Option<String>,
    /// Save the credential in the account store instead of keeping it for this session.
    pub remember: bool,
    /// Defaults to the provider of `account_id`, then to GitHub.
    pub provider: Option<HostingProviderId>,
    pub server_url: Option<String>,
    /// Defaults to a token.
    pub authentication: Option<HostingAuthentication>,
    /// When not empty, the login the credential must belong to.
    pub username: Option<String>,
}

/// What the service is built from. The shell constructs each part once.
pub struct HostingServiceOptions {
    pub store: HostingAccountStore,
    /// The provider of github.com accounts.
    pub github: Arc<dyn HostingProvider>,
    /// Creates the provider of every other account.
    pub provider_factory: HostingProviderFactory,
    pub oauth: GitHubOAuth,
    pub preferences: HostingPreferencesStore,
    /// The pause between notification checks, [`DEFAULT_NOTIFICATION_INTERVAL`] in the application.
    pub notification_interval: Duration,
    /// The wall clock for token expiry, server deadlines and timestamps. Give the providers and
    /// the OAuth client the same one.
    pub clock: Clock,
    /// Receives `hosting:notifications-changed` for every main window.
    pub shell: SharedShell,
}

struct Tasks {
    set: JoinSet<()>,
    /// Nothing new starts once the service is disposed.
    closed: bool,
}

struct Inner {
    store: HostingAccountStore,
    github: Arc<dyn HostingProvider>,
    provider_factory: HostingProviderFactory,
    oauth: GitHubOAuth,
    preferences: HostingPreferencesStore,
    notification_interval_ms: i64,
    clock: Clock,
    shell: SharedShell,
    /// Set once the saved accounts have been read. A failed read is tried again.
    loaded: tokio::sync::OnceCell<()>,
    /// Serializes changes to the accounts and their credentials, in arrival order.
    writes: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    tasks: Mutex<Tasks>,
}

/// The hosting accounts of the application. See the module documentation.
///
/// Methods that return a future start their work when they are called, on a task the service
/// owns, and must therefore be called inside a Tokio runtime. Dropping the returned future does
/// not stop the work; [`cancel`](Self::cancel), [`dispose_owner`](Self::dispose_owner) and
/// [`dispose`](Self::dispose) do.
pub struct HostingService {
    inner: Arc<Inner>,
}

impl HostingService {
    pub fn new(options: HostingServiceOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: options.store,
                github: options.github,
                provider_factory: options.provider_factory,
                oauth: options.oauth,
                preferences: options.preferences,
                notification_interval_ms: i64::try_from(options.notification_interval.as_millis()).unwrap_or(i64::MAX),
                clock: options.clock,
                shell: options.shell,
                loaded: tokio::sync::OnceCell::new(),
                writes: tokio::sync::Mutex::new(()),
                state: Mutex::new(State::default()),
                tasks: Mutex::new(Tasks {
                    set: JoinSet::new(),
                    closed: false,
                }),
            }),
        }
    }

    /// The source of credentials for Git's network commands: give it to the credential broker.
    ///
    /// A request is answered only for an HTTPS destination below the server address of a connected
    /// account, with that account's credential.
    pub fn git_credentials(&self) -> Arc<dyn CredentialSource> {
        Arc::new(GitCredentials {
            inner: Arc::clone(&self.inner),
        })
    }

    /// The connected accounts, without any credential.
    pub async fn list(&self) -> Result<HostingAccounts> {
        self.inner.list().await
    }

    /// Makes the account the one Git uses when a remote does not name an account.
    pub fn use_for_git(&self, account_id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let account_id = account_id.to_owned();
        self.inner.start(async move { inner.use_for_git(&account_id).await })
    }

    /// Legacy backend-only file adapter, retained for explicitly invoked verification scripts:
    /// logs in with the token in the file `pick_file` chooses.
    pub fn connect<P, F>(
        &self,
        owner: OwnerId,
        request: HostingLogin,
        pick_file: P,
    ) -> impl Future<Output = Result<Option<HostingAccount>>> + Send + 'static
    where
        P: FnOnce() -> F + Send + 'static,
        F: Future<Output = Result<Option<PathBuf>>> + Send + 'static,
    {
        self.login(owner, request, move |_signal| async move {
            match pick_file().await? {
                Some(path) => read_token_file(&path).await.map(Some),
                None => Ok(None),
            }
        })
    }

    /// Connects an account with a token the user typed, or replaces an account's token.
    pub fn connect_token(
        &self,
        owner: OwnerId,
        request: HostingConnectRequest,
    ) -> impl Future<Output = Result<Option<HostingAccount>>> + Send + 'static {
        let HostingConnectRequest {
            account_id,
            remember,
            provider,
            server_url,
            username,
            token,
        } = request;
        let login = HostingLogin {
            account_id,
            remember,
            provider: Some(provider),
            server_url,
            authentication: None,
            username: None,
        };
        self.login(owner, login, move |_signal| async move {
            Ok(Some(if provider.is_bitbucket() {
                bitbucket_credential(username.as_deref().unwrap_or(""), &token)
            } else {
                token
            }))
        })
    }

    /// Starts GitHub's device authorization for the window. Only the user code leaves the service.
    pub fn begin_oauth(
        &self,
        owner: OwnerId,
        request: HostingOAuthRequest,
    ) -> impl Future<Output = Result<HostingOAuthState>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let generation = inner.state().generation(owner);
        async move { inner.begin_oauth(owner, generation, request).await }
    }

    /// Asks GitHub once whether the user has authorized, and connects the account when so.
    pub fn poll_oauth(&self, owner: OwnerId) -> impl Future<Output = Result<HostingOAuthResult>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let running = self
            .inner
            .begin_poll(owner)
            .map(|start| self.inner.start(async move { inner.finish_poll(owner, start).await }));
        async move { running?.await }
    }

    /// Connects or replaces an account with the credential `acquire` yields. `None` from it (or a
    /// cancelled window) connects nothing.
    ///
    /// Only validated public account metadata leaves the service; secrets are write-only.
    pub fn login<A, F>(
        &self,
        owner: OwnerId,
        request: HostingLogin,
        acquire: A,
    ) -> impl Future<Output = Result<Option<HostingAccount>>> + Send + 'static
    where
        A: FnOnce(CancellationToken) -> F + Send + 'static,
        F: Future<Output = Result<Option<String>>> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        let generation = inner.state().generation(owner);
        self.inner
            .start(async move { inner.login(owner, generation, request, acquire).await })
    }

    /// Signs the account out: forgets its credential here and in the account store.
    pub fn disconnect(&self, account_id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let account_id = account_id.to_owned();
        self.inner.start(async move { inner.disconnect(&account_id).await })
    }

    /// One page of the account's repositories. The window may then select from this page.
    pub fn list_repositories(
        &self,
        owner: OwnerId,
        request: HostingRepositoriesRequest,
    ) -> impl Future<Output = Result<HostedRepositories>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let generation = inner.state().generation(owner);
        async move { inner.list_repositories(owner, generation, request).await }
    }

    /// The remote URL of a repository the window was shown. An HTTPS URL names the account, so
    /// Git asks for that account's credential; it never contains a token.
    pub fn clone_target(&self, owner: OwnerId, request: &HostingCloneSelection) -> Result<HostingCloneTarget> {
        let state = self.inner.state();
        let repository = state.repository(owner, &request.account_id, &request.repository_id)?;
        let account = &state.require(&request.account_id)?.account;
        let server = Url::parse(&server_of(account)?).map_err(Error::other)?;
        let host_name = server.host_str().unwrap_or("");
        let base = if server.path() == "/" { "" } else { server.path() };
        let full_name = &repository.full_name;
        let mut segments = full_name.split('/');
        let (first, second) = (segments.next().unwrap_or(""), segments.next().unwrap_or(""));
        let path = if account.provider == HostingProviderId::BitbucketServer {
            format!("scm/{}/{second}", first.to_lowercase())
        } else {
            full_name.clone()
        };
        let url = match request.protocol {
            HostingCloneProtocol::Ssh if account.provider == HostingProviderId::BitbucketServer => {
                format!("ssh://git@{host_name}:7999/{full_name}.git")
            }
            HostingCloneProtocol::Ssh => format!("git@{host_name}:{full_name}.git"),
            HostingCloneProtocol::Https => {
                let user = if account.provider == HostingProviderId::Bitbucket {
                    &account.id
                } else {
                    &account.login
                };
                let host = match server.port() {
                    Some(port) => format!("{host_name}:{port}"),
                    None => host_name.to_owned(),
                };
                format!("https://{user}@{host}{base}/{path}.git")
            }
        };
        Ok(HostingCloneTarget {
            url,
            name: full_name.rsplit('/').next().unwrap_or("").to_owned(),
        })
    }

    /// One page of issues or pull requests of a repository the window was shown, or of the
    /// account's notifications. The window may then open an item of this page.
    pub fn list_activity(
        &self,
        owner: OwnerId,
        request: HostingActivityRequest,
    ) -> impl Future<Output = Result<HostingActivityPage>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let generation = inner.state().generation(owner);
        async move { inner.list_activity(owner, generation, request).await }
    }

    /// The web page of an item on the activity page the window is looking at.
    pub fn activity_url(&self, owner: OwnerId, request: &HostingActivitySelection) -> Result<String> {
        let state = self.inner.state();
        let account = &state.require(&request.account_id)?.account;
        let item = state
            .activity_pages
            .get(&owner)
            .filter(|page| page.account_id == request.account_id)
            .and_then(|page| page.items.get(&request.item_id))
            .ok_or_else(|| Error::stale_snapshot("Refresh the list before opening an item."))?;
        Ok(activity_address(&server_of(account)?, item))
    }

    /// The web page of a repository the window was shown, or of its issues or pull requests.
    pub fn repository_url(&self, owner: OwnerId, request: &HostingRepositoryRequest) -> Result<String> {
        let state = self.inner.state();
        let repository = state.repository(owner, &request.account_id, &request.repository_id)?;
        let account = &state.require(&request.account_id)?.account;
        let full_name = &repository.full_name;
        let destination = request.destination;
        if account.provider == HostingProviderId::BitbucketServer {
            let mut segments = full_name.split('/');
            let (project, name) = (segments.next().unwrap_or(""), segments.next().unwrap_or(""));
            return Ok(format!(
                "{}/projects/{project}/repos/{name}/{}",
                server_of(account)?,
                if destination == HostedRepositoryDestination::PullRequests {
                    "pull-requests"
                } else {
                    "browse"
                }
            ));
        }
        if account.provider == HostingProviderId::Bitbucket {
            return Ok(format!(
                "https://bitbucket.org/{full_name}{}",
                match destination {
                    HostedRepositoryDestination::Issues => "/issues",
                    HostedRepositoryDestination::PullRequests => "/pull-requests",
                    HostedRepositoryDestination::Website => "",
                }
            ));
        }
        let gitlab = account.provider.is_gitlab();
        Ok(format!(
            "{}/{full_name}{}",
            server_of(account)?,
            match destination {
                HostedRepositoryDestination::Issues if gitlab => "/-/issues",
                HostedRepositoryDestination::Issues => "/issues",
                HostedRepositoryDestination::PullRequests if gitlab => "/-/merge_requests",
                HostedRepositoryDestination::PullRequests => "/pulls",
                HostedRepositoryDestination::Website => "",
            }
        ))
    }

    /// The page of the account's server where its tokens (or authorized applications) are managed.
    pub fn credential_management_url(&self, account_id: &str) -> Result<String> {
        let state = self.inner.state();
        let account = &state.require(account_id)?.account;
        let server = server_of(account)?;
        Ok(match account.provider {
            HostingProviderId::Bitbucket => "https://id.atlassian.com/manage-profile/security/api-tokens".to_owned(),
            HostingProviderId::BitbucketServer => format!("{server}/plugins/servlet/access-tokens/manage"),
            HostingProviderId::GitLab | HostingProviderId::GitLabServer => {
                format!("{server}/-/user_settings/personal_access_tokens")
            }
            HostingProviderId::Gitea => format!("{server}/user/settings/applications"),
            HostingProviderId::GitHub | HostingProviderId::GitHubEnterprise => format!(
                "{server}/settings/{}",
                if account.authentication == Some(HostingAuthentication::OAuth) {
                    "applications"
                } else {
                    "tokens"
                }
            ),
        })
    }

    /// The page that opens a pull request for `branch` of a repository whose remote is `remote`,
    /// when the remote is on a public service or on the server of a connected account.
    pub async fn pull_request_url(&self, remote: &str, branch: &str) -> Result<Option<String>> {
        self.inner.load().await?;
        let accounts: Vec<HostingAccount> = self
            .inner
            .state()
            .entries
            .iter()
            .map(|entry| entry.account.clone())
            .collect();
        Ok(configured_pull_request_url(remote, branch, &accounts))
    }

    /// Records that a main window is open. While at least one is, the accounts that opted in are
    /// polled for notifications.
    pub fn attach_owner(&self, owner: OwnerId) {
        self.inner.state().notification_owners.insert(owner);
        let inner = Arc::clone(&self.inner);
        self.inner.spawn(async move {
            let Ok(listed) = inner.list().await else {
                return;
            };
            let mut state = inner.state();
            if !state.notification_owners.contains(&owner) {
                return;
            }
            for account in listed.accounts {
                if account.notifications_enabled == Some(true) {
                    inner.schedule_notifications(&mut state, &account.id, 0);
                }
            }
        });
    }

    /// A window closed: cancels its requests, forgets what it was shown, and stops polling when it
    /// was the last one.
    pub fn dispose_owner(&self, owner: OwnerId) {
        self.inner.state().dispose_owner(owner);
    }

    /// Cancels everything in progress and stops polling. Nothing new starts afterwards and no
    /// further event is emitted. Use [`shutdown`](Self::shutdown) when the application quits: it
    /// also waits for the work to end and loses no renewed token pair.
    pub fn dispose(&self) {
        self.inner.stop(false);
    }

    /// Stops the service as [`dispose`](Self::dispose) does and waits until every task has ended,
    /// with one difference: a token renewal that has already sent its refresh token to GitHub is
    /// not cancelled. That token may be spent, so the renewal finishes and saves the new pair. A
    /// renewed pair that could not be saved earlier is written once more.
    ///
    /// All of this has five seconds, or fifteen while such a renewal is under way and no window is
    /// left that would seem to hang. What has not ended by then is aborted, and a pair that was
    /// still on its way then is lost: the account needs a new authorization at the next start.
    pub async fn shutdown(&self) {
        let unseen = self.inner.state().notification_owners.is_empty();
        self.inner.stop(true);
        let mut tasks = std::mem::take(&mut locked(&self.inner.tasks).set);
        let ended = {
            let mut work = std::pin::pin!(async {
                while tasks.join_next().await.is_some() {}
                self.inner.save_unsaved().await;
            });
            let ended = tokio::time::timeout(SHUTDOWN_GRACE, &mut work).await.is_ok();
            if !ended && unseen && self.inner.state().is_exchanging() {
                tokio::time::timeout(RENEWAL_GRACE - SHUTDOWN_GRACE, &mut work)
                    .await
                    .is_ok()
            } else {
                ended
            }
        };
        if !ended {
            tasks.shutdown().await;
        }
    }

    /// The inbox of every account that can have one.
    pub async fn get_notifications(&self) -> Result<HostingNotificationSnapshot> {
        self.inner.get_notifications().await
    }

    /// Turns notification polling on or off for an account and remembers the choice.
    pub fn set_notifications(
        &self,
        request: HostingNotificationPreference,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        self.inner.start(async move { inner.set_notifications(&request).await })
    }

    /// Reads the account's notifications now, unless a check is already in progress.
    pub fn refresh_notifications(&self, account_id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        let account_id = account_id.to_owned();
        self.inner
            .start(async move { inner.refresh_notifications(&account_id).await })
    }

    /// The web page of a notification in the account's inbox.
    pub fn notification_url(&self, request: &HostingActivitySelection) -> Result<String> {
        let state = self.inner.state();
        let account = &state.require(&request.account_id)?.account;
        let item = state
            .notifications
            .get(&account.id)
            .and_then(|notification| notification.items.iter().find(|item| item.id == request.item_id))
            .ok_or_else(|| Error::stale_snapshot("Refresh notifications before opening this item."))?;
        Ok(activity_address(&server_of(account)?, item))
    }

    /// Cancels the window's requests and device authorization and forgets what it was shown. The
    /// shell calls it when a window reloads.
    pub fn cancel(&self, owner: OwnerId) {
        self.inner.state().cancel_owner(owner);
    }
}

/// A service that is dropped stops as [`HostingService::dispose`] does.
impl Drop for HostingService {
    fn drop(&mut self) {
        self.inner.stop(false);
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        locked(&self.state)
    }

    fn now(&self) -> i64 {
        epoch_millis(&self.clock)
    }

    /// Starts `task` on a task this service owns. `false` once the service is disposed.
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = locked(&self.tasks);
        if tasks.closed {
            return false;
        }
        while tasks.set.try_join_next().is_some() {}
        tasks.set.spawn(task);
        true
    }

    /// Starts `work` now, on a task this service owns, and returns a future for its result. The
    /// work runs to its end whether or not that future is awaited.
    fn start<T, F>(&self, work: F) -> impl Future<Output = Result<T>> + Send + 'static
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let started = self.spawn(async move {
            let _ = sender.send(work.await);
        });
        async move {
            if !started {
                return Err(cancelled());
            }
            receiver
                .await
                .unwrap_or_else(|_| Err(Error::internal("The hosting task ended before it finished.")))
        }
    }

    /// Disposes every window, cancels every request and renewal, and lets nothing new start.
    /// With `spare_exchanges`, a renewal whose exchange with GitHub is under way is left alone.
    fn stop(&self, spare_exchanges: bool) {
        {
            let mut state = self.state();
            let owners: Vec<OwnerId> = state.notification_owners.iter().copied().collect();
            for owner in owners {
                state.dispose_owner(owner);
            }
            for request in &state.pending {
                request.cancel.cancel();
            }
            for renewal in &state.renewals {
                if !(spare_exchanges && renewal.exchanging) {
                    renewal.cancel.cancel();
                }
            }
            state.disposed = true;
        }
        locked(&self.tasks).closed = true;
    }

    /// Reads the saved accounts once. A failure is reported to every caller until a read succeeds.
    async fn load(&self) -> Result<()> {
        self.loaded
            .get_or_try_init(|| async {
                let stored = self.store.load().await?;
                for entry in &stored {
                    server_of(&entry.account)?;
                }
                let path_servers = self.optional_preference(self.preferences.servers(), Vec::new()).await;
                let mut state = self.state();
                state.path_servers = path_servers;
                state.entries = stored
                    .into_iter()
                    .map(|stored| Entry::new(stored.account.clone(), Held::Stored(stored)))
                    .collect();
                Ok::<(), Error>(())
            })
            .await
            .map(|_| ())
    }

    /// Optional metadata must not conceal an account or turn a completed credential write into
    /// failure: a preference that cannot be read or written yields `fallback` and a message.
    async fn optional_preference<T>(&self, work: impl Future<Output = Result<T>>, fallback: T) -> T {
        match work.await {
            Ok(value) => value,
            Err(error) => {
                self.state().preferences_error = match error.as_expected() {
                    Some(expected) => expected.message.clone(),
                    None => "Hosting preferences are unavailable. Account credentials can still be managed.".to_owned(),
                };
                fallback
            }
        }
    }

    /// Remembers that `account` is on a server below a path of its host, if it is.
    async fn remember_path_server(&self, account: &HostingAccount) -> Result<()> {
        let server = server_of(account)?;
        let has_path = Url::parse(&server).map_err(Error::other)?.path() != "/";
        if !has_path || self.state().path_servers.contains(&server) {
            return Ok(());
        }
        self.state().path_servers.push(server.clone());
        self.optional_preference(self.preferences.add_server(&server), ()).await;
        Ok(())
    }

    async fn list(&self) -> Result<HostingAccounts> {
        self.load().await?;
        let entries: Vec<HostingAccount> = self.state().entries.iter().map(|entry| entry.account.clone()).collect();
        let mut accounts = Vec::with_capacity(entries.len());
        for mut account in entries {
            account.notifications_enabled = Some(
                self.optional_preference(self.preferences.enabled(&account.id), false)
                    .await,
            );
            accounts.push(account);
        }
        let secure_storage_available = self.store.available().await;
        let state = self.state();
        Ok(HostingAccounts {
            accounts,
            secure_storage_available,
            git_account_id: state.entries.first().map(|entry| entry.account.id.clone()),
            github_oauth_available: Some(self.oauth.available()),
            preferences_error: Some(state.preferences_error.clone()),
            unsaved_account_ids: state
                .entries
                .iter()
                .filter(|entry| entry.is_unsaved())
                .map(|entry| entry.account.id.clone())
                .collect(),
        })
    }

    /// Writes the saved accounts among `entries` to the account store.
    ///
    /// A renewed token pair that is still waiting to be saved is sealed and written with them, and
    /// its account counts as saved once the write succeeded. While the keyring refuses to seal
    /// it, the account keeps the record the store has and the pair waits for the next write.
    async fn save(&self, entries: &[Arc<Entry>]) -> Result<()> {
        let mut records = Vec::new();
        let mut settled = Vec::new();
        for entry in entries {
            let (rotation, held) = entry.snapshot();
            match held {
                Held::Session(_) => {}
                Held::Stored(stored) => records.push(stored),
                Held::Unsaved {
                    pending: Secret(pending),
                    saved,
                } => match self.store.seal(entry.account.clone(), &pending).await {
                    Ok(sealed) => {
                        records.push(sealed.clone());
                        settled.push((entry, rotation, sealed));
                    }
                    Err(_) => records.push(saved),
                },
            }
        }
        self.persist(records).await?;
        for (entry, rotation, sealed) in settled {
            entry.settle(rotation, sealed);
        }
        Ok(())
    }

    /// Tries once more to write the renewed token pairs that could not be saved when they arrived.
    async fn save_unsaved(&self) {
        let _turn = self.writes.lock().await;
        let entries = self.state().entries.clone();
        if entries.iter().any(|entry| entry.is_unsaved()) {
            // Nothing more can be done about a failure: the pairs stay in memory while it lasts.
            let _ = self.save(&entries).await;
        }
    }

    /// Replaces the account store with `saved`.
    async fn persist(&self, saved: Vec<StoredAccount>) -> Result<()> {
        // Session-only accounts never create a credential file.
        if saved.is_empty() && !self.state().entries.iter().any(|entry| entry.is_stored()) {
            return Ok(());
        }
        debug_assert!(
            saved
                .iter()
                .all(|stored| stored.account.storage == HostingStorage::Keyring),
            "only an account that asked to be remembered has a sealed credential"
        );
        self.store.save(&saved).await
    }

    fn resolve_provider(
        &self,
        state: &mut State,
        id: HostingProviderId,
        server: Option<&str>,
    ) -> Result<Arc<dyn HostingProvider>> {
        if id == HostingProviderId::GitHub {
            return Ok(Arc::clone(&self.github));
        }
        let key = format!("{id}/{}", server.unwrap_or(""));
        if let Some(provider) = state.providers.get(&key) {
            return Ok(Arc::clone(provider));
        }
        let provider = (self.provider_factory)(id, server)?;
        state.providers.insert(key, Arc::clone(&provider));
        Ok(provider)
    }

    fn repository_provider(
        &self,
        state: &mut State,
        owner: OwnerId,
        account: &HostingAccount,
    ) -> Result<Arc<dyn HostingProvider>> {
        if !account.provider.is_bitbucket() {
            return self.resolve_provider(state, account.provider, account.server_url.as_deref());
        }
        // Bitbucket continuation state belongs to a browsing owner, not to every window using its token.
        if let Some(provider) = state
            .repository_providers
            .get(&owner)
            .and_then(|providers| providers.get(&account.id))
        {
            return Ok(Arc::clone(provider));
        }
        let provider = (self.provider_factory)(account.provider, account.server_url.as_deref())?;
        state
            .repository_providers
            .entry(owner)
            .or_default()
            .insert(account.id.clone(), Arc::clone(&provider));
        Ok(provider)
    }

    /// Runs the work of an admitted request under its deadline. The request leaves the window's
    /// requests when the work ends or is dropped.
    async fn run<T>(&self, admission: Admission, limit: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
        let result = with_deadline(&admission.cancel, limit, work).await;
        drop(admission);
        result
    }

    /// The token to send to the account's server now. An expiring OAuth token that is about to
    /// expire is renewed first, once for everyone who asks meanwhile.
    async fn credential(self: &Arc<Self>, entry: &Arc<Entry>) -> Result<String> {
        loop {
            let (rotation, held) = entry.snapshot();
            let credential = match held {
                Held::Session(Secret(token))
                | Held::Unsaved {
                    pending: Secret(token), ..
                } => token,
                Held::Stored(stored) => self.store.unseal(&stored).await?,
            };
            if !is_token(&credential) {
                return Err(auth("The saved token is invalid. Update it in Preferences → Accounts."));
            }
            let tokens = if entry.account.authentication == Some(HostingAuthentication::OAuth) {
                decode_oauth_tokens(&credential)?
            } else {
                None
            };
            let Some(tokens) = tokens else {
                return Ok(credential);
            };
            if tokens.expires_at > self.now() + RENEWAL_MARGIN_MS {
                return Ok(tokens.access_token);
            }
            let renewed = {
                let mut state = self.state();
                // Unlocking the credential took a moment. If a renewal finished meanwhile, the
                // pair read above is spent: read the account's credential again.
                if entry.rotation() != rotation {
                    continue;
                }
                let renewal = state.renewals.iter().find(|renewal| Arc::ptr_eq(&renewal.entry, entry));
                match renewal {
                    Some(renewal) => renewal.result.clone(),
                    None => self.start_renewal(&mut state, entry, tokens),
                }
            };
            return renewed.await.map(|Secret(token)| token).map_err(Error::from);
        }
    }

    /// Starts the renewal of `entry`'s token pair and registers it for that credential.
    fn start_renewal(self: &Arc<Self>, state: &mut State, entry: &Arc<Entry>, tokens: GitHubOAuthTokens) -> Renewed {
        let id = state.next_id();
        let cancel = CancellationToken::new();
        let (sender, receiver) = oneshot::channel();
        let result: Renewed = async move { receiver.await.unwrap_or_else(|_| Err(Failure::from(cancelled()))) }
            .boxed()
            .shared();
        let started = self.spawn({
            let (inner, entry, cancel) = (Arc::clone(self), Arc::clone(entry), cancel.clone());
            async move {
                let outcome = inner.renew(id, &entry, &tokens, &cancel).await;
                inner.state().renewals.retain(|renewal| renewal.id != id);
                let _ = sender.send(outcome.map(Secret).map_err(Failure::from));
            }
        });
        if started {
            state.renewals.push(Renewal {
                id,
                entry: Arc::clone(entry),
                cancel,
                exchanging: false,
                result: result.clone(),
            });
        }
        result
    }

    /// Exchanges the account's refresh token and stores the new pair.
    ///
    /// The exchange spends the refresh token. The new pair is therefore written to the account
    /// store before anyone can use it, and it is not thrown away when it cannot be written: it is
    /// then used from memory and written at the next occasion, because the pair it replaces is
    /// worth nothing any more. Only a pair for an account that was signed out meanwhile is dropped.
    async fn renew(
        self: &Arc<Self>,
        id: u64,
        entry: &Arc<Entry>,
        tokens: &GitHubOAuthTokens,
        cancel: &CancellationToken,
    ) -> Result<String> {
        // Serialize credential rotation with sign-out/replacement. The token pair changes atomically.
        let _turn = self.writes.lock().await;
        {
            let mut state = self.state();
            check_signal(cancel)?;
            if !state.is_current(entry) {
                return Err(auth("The account changed. Try again with its current authorization."));
            }
            // From here on the refresh token may be spent: quitting waits for this renewal.
            if let Some(renewal) = state.renewals.iter_mut().find(|renewal| renewal.id == id) {
                renewal.exchanging = true;
            }
        }
        let next = self.oauth.refresh(tokens, cancel).await?;
        // Cancelled here means that the account was signed out, so the pair belongs to nobody, or
        // that the service was disposed without waiting for its work.
        check_signal(cancel)?;
        let encoded = Secret(encode_oauth_tokens(&next)?);
        // From here on the new pair is kept even if the account is being signed out or replaced:
        // that change waits its turn behind this one and then removes or replaces the account.
        let held = match entry.snapshot().1 {
            Held::Session(_) => Held::Session(encoded),
            Held::Stored(saved) | Held::Unsaved { saved, .. } => {
                // The store is written through a stand-in for the account, so that the pair is
                // on disk before the account shows it.
                let renewed = Entry::new(
                    entry.account.clone(),
                    Held::Unsaved {
                        pending: encoded,
                        saved,
                    },
                );
                let entries: Vec<Arc<Entry>> = self
                    .state()
                    .entries
                    .iter()
                    .map(|other| Arc::clone(if Arc::ptr_eq(other, entry) { &renewed } else { other }))
                    .collect();
                // A pair that cannot be saved now stays pending and is used all the same.
                let _ = self.save(&entries).await;
                renewed.snapshot().1
            }
        };
        // Retain entry identity so a successful renewal does not invalidate a reviewed read.
        entry.rotate(held);
        Ok(next.access_token)
    }

    async fn use_for_git(self: &Arc<Self>, account_id: &str) -> Result<()> {
        self.load().await?;
        let _turn = self.writes.lock().await;
        let next = {
            let state = self.state();
            let entry = state.require(account_id)?;
            // Preserve the version-1 store: its entry order also records the default Git account.
            let mut next = vec![entry];
            next.extend(
                state
                    .entries
                    .iter()
                    .filter(|other| other.account.id != account_id)
                    .cloned(),
            );
            next
        };
        self.save(&next).await?;
        self.state().entries = next;
        Ok(())
    }

    /// The checks a login passes before it may wait for a credential: the window is still there,
    /// and the account to replace exists and stays on its provider and server.
    fn login_checks(
        &self,
        state: &mut State,
        owner: OwnerId,
        generation: u64,
        request: &HostingLogin,
    ) -> Result<LoginTarget> {
        state.check_owner(owner, generation)?;
        let expected = request
            .account_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| state.require(id))
            .transpose()?;
        let provider_id = request
            .provider
            .or(expected.as_ref().map(|entry| entry.account.provider))
            .unwrap_or(HostingProviderId::GitHub);
        let requested_server = request
            .server_url
            .as_deref()
            .or(expected.as_ref().and_then(|entry| entry.account.server_url.as_deref()));
        let server_url = hosting_server(provider_id, requested_server)?;
        if let Some(expected) = &expected {
            if expected.account.provider != provider_id || server_of(&expected.account)? != server_url {
                return Err(Error::invalid_request(
                    "The provider and server cannot change during a token update. Add a separate account.",
                ));
            }
        }
        let provider = self.resolve_provider(state, provider_id, Some(&server_url))?;
        Ok(LoginTarget {
            expected,
            provider_id,
            server_url,
            provider,
        })
    }

    async fn login<A, F>(
        self: &Arc<Self>,
        owner: OwnerId,
        generation: u64,
        request: HostingLogin,
        acquire: A,
    ) -> Result<Option<HostingAccount>>
    where
        A: FnOnce(CancellationToken) -> F + Send + 'static,
        F: Future<Output = Result<Option<String>>> + Send + 'static,
    {
        self.load().await?;
        if request.remember {
            self.login_checks(&mut self.state(), owner, generation, &request)?;
            if !self.store.available().await {
                return Err(Error::unavailable(
                    "Unlock a secure OS keyring or choose session-only storage.",
                ));
            }
        }
        // Asking the keyring took a moment, so everything is checked (again) in one step with
        // taking the window's place.
        let (target, ticket) = {
            let mut state = self.state();
            let target = self.login_checks(&mut state, owner, generation, &request)?;
            if state.owner_is_busy(owner) {
                return Err(Error::unavailable("Wait for the current hosting request or cancel it."));
            }
            let ticket = state.register(owner, request.account_id.as_deref());
            (target, ticket)
        };
        let LoginTarget {
            expected,
            provider_id,
            server_url,
            provider,
        } = target;
        let admission = Admission::new(self, ticket);
        let signal = admission.cancel.clone();
        let work = async {
            let Some(value) = acquire(signal.clone()).await? else {
                return Ok(None);
            };
            if value.is_empty() || signal.is_cancelled() {
                return Ok(None);
            }
            let token = js_trim(&value).to_owned();
            if !is_token(&token) {
                return Err(auth("Enter a valid access token without spaces or line breaks."));
            }
            let access_token = match decode_oauth_tokens(&token)? {
                Some(tokens) => tokens.access_token,
                None => token.clone(),
            };
            let identity = provider.identity(&access_token, &signal).await?;
            if let Some(username) = request.username.as_deref().filter(|username| !username.is_empty()) {
                if identity.login.to_lowercase() != username.to_lowercase() {
                    return Err(auth(
                        "GitHub authorized a different username. Sign in with the requested account and try again.",
                    ));
                }
            }
            let account = HostingAccount {
                id: if provider_id == HostingProviderId::GitHub {
                    format!("github-{}", identity.id)
                } else {
                    let digest = sha256_hex(&format!("{server_url}\n{}", identity.id));
                    format!("{provider_id}-{}", &digest[..32])
                },
                provider: provider_id,
                server_url: Some(server_url.clone()),
                authentication: Some(request.authentication.unwrap_or(HostingAuthentication::Token)),
                login: identity.login,
                storage: if request.remember {
                    HostingStorage::Keyring
                } else {
                    HostingStorage::Session
                },
                notifications_enabled: None,
            };
            account.validate().map_err(|invalid| {
                Error::internal(format!("The provider described an invalid account: {}.", invalid.0))
            })?;
            if expected.as_ref().is_some_and(|entry| entry.account.id != account.id) {
                return Err(auth(
                    "This token belongs to a different account. Add it as a separate account.",
                ));
            }
            {
                let _turn = self.writes.lock().await;
                let admit = |state: &State| -> Result<()> {
                    check_signal(&signal)?;
                    match &expected {
                        Some(expected) if !state.is_current(expected) => Err(Error::stale_snapshot(
                            "The account changed. Reopen Accounts before updating its token.",
                        )),
                        Some(_) => Ok(()),
                        None if state.entry(&account.id).is_some() => Err(Error::invalid_request(
                            "This account is already connected. Use Update token on that account.",
                        )),
                        None if state.entries.len() >= MAX_ACCOUNTS => Err(Error::unavailable(
                            "Remove an account before adding another (limit: 20).",
                        )),
                        None => Ok(()),
                    }
                };
                admit(&self.state())?;
                let held = if request.remember {
                    Held::Stored(self.store.seal(account.clone(), &token).await?)
                } else {
                    Held::Session(Secret(token))
                };
                // Sealing took a moment: a window that cancelled meanwhile saves nothing.
                check_signal(&signal)?;
                let next = with_entry(&self.state().entries, Entry::new(account.clone(), held));
                self.save(&next).await?;
                let mut state = self.state();
                state.entries = next;
                state.cancel_renewals(&account.id);
                state.clear_repositories(&account.id);
                state.stop_notifications(&account.id);
            }
            self.remember_path_server(&account).await?;
            self.changed_notifications();
            if self
                .optional_preference(self.preferences.enabled(&account.id), false)
                .await
            {
                self.schedule_notifications(&mut self.state(), &account.id, 0);
            }
            Ok(Some(account))
        };
        self.run(admission, LOGIN_TIMEOUT, work).await
    }

    async fn disconnect(self: &Arc<Self>, account_id: &str) -> Result<()> {
        self.load().await?;
        {
            let mut state = self.state();
            // Abort reads and replacement attempts before allowing their result to reach the UI.
            for request in &state.pending {
                if request.account_id.as_deref() == Some(account_id) {
                    request.cancel.cancel();
                }
            }
            state.cancel_renewals(account_id);
            state
                .oauth_sessions
                .retain(|_, session| session.request.account_id.as_deref() != Some(account_id));
        }
        {
            let _turn = self.writes.lock().await;
            let entry = self.state().require(account_id)?;
            self.remember_path_server(&entry.account).await?;
            let next: Vec<Arc<Entry>> = {
                let mut state = self.state();
                state.require(account_id)?;
                state.stop_notifications(account_id);
                state
                    .entries
                    .iter()
                    .filter(|entry| entry.account.id != account_id)
                    .cloned()
                    .collect()
            };
            // The account's credential is not needed to forget it: a locked keyring is no obstacle.
            self.save(&next).await?;
            let mut state = self.state();
            state.entries = next;
            state.clear_repositories(account_id);
        }
        self.changed_notifications();
        self.optional_preference(self.preferences.remove(account_id), ()).await;
        Ok(())
    }

    async fn begin_oauth(
        self: &Arc<Self>,
        owner: OwnerId,
        generation: u64,
        request: HostingOAuthRequest,
    ) -> Result<HostingOAuthState> {
        self.load().await?;
        let checks = |state: &State| -> Result<Option<Arc<Entry>>> {
            state.check_owner(owner, generation)?;
            if state.oauth_sessions.contains_key(&owner) || state.owner_is_busy(owner) {
                return Err(Error::unavailable("Cancel the current request before starting OAuth."));
            }
            let expected = request.account_id.as_deref().map(|id| state.require(id)).transpose()?;
            if expected
                .as_ref()
                .is_some_and(|entry| entry.account.provider != HostingProviderId::GitHub)
            {
                return Err(Error::invalid_request("OAuth is available for GitHub accounts."));
            }
            Ok(expected)
        };
        if request.remember {
            checks(&self.state())?;
            if !self.store.available().await {
                return Err(Error::unavailable(
                    "Unlock a secure OS keyring or use this session only.",
                ));
            }
        }
        // Checked (again) in one step with taking the window's place: the keyring took a moment.
        let (expected, ticket) = {
            let mut state = self.state();
            let expected = checks(&state)?;
            let ticket = state.register(owner, request.account_id.as_deref());
            (expected, ticket)
        };
        let admission = Admission::new(self, ticket);
        let signal = admission.cancel.clone();
        let work = async {
            let authorization = self.oauth.begin(&signal).await?;
            let mut state = self.state();
            check_signal(&signal)?;
            let answer = HostingOAuthState {
                user_code: authorization.user_code.clone(),
                expires_at: authorization.expires_at,
                interval: authorization.interval,
            };
            let id = state.next_id();
            state.oauth_sessions.insert(
                owner,
                OAuthSession {
                    id,
                    authorization,
                    request: request.clone(),
                    busy: false,
                    expected,
                },
            );
            Ok(answer)
        };
        self.run(admission, REQUEST_TIMEOUT, work).await
    }

    /// The part of a poll that happens at once: the session is claimed and the poll takes its
    /// place among the window's requests.
    fn begin_poll(self: &Arc<Self>, owner: OwnerId) -> Result<PollStart> {
        let mut state = self.state();
        let Some(session) = state.oauth_sessions.get_mut(&owner) else {
            return Err(auth("Start GitHub OAuth again."));
        };
        if session.busy {
            return Err(Error::unavailable("GitHub authorization is already being checked."));
        }
        session.busy = true;
        let (id, authorization, request, expected) = (
            session.id,
            session.authorization.clone(),
            session.request.clone(),
            session.expected.clone(),
        );
        if let Err(error) = state.check_capacity(owner) {
            state.oauth_sessions.remove(&owner);
            return Err(error);
        }
        let ticket = state.register(owner, request.account_id.as_deref());
        Ok(PollStart {
            session: id,
            authorization,
            request,
            expected,
            generation: state.generation(owner),
            admission: Admission::new(self, ticket),
        })
    }

    async fn finish_poll(self: &Arc<Self>, owner: OwnerId, start: PollStart) -> Result<HostingOAuthResult> {
        let session = start.session;
        let result = self.poll_session(owner, start).await;
        let mut state = self.state();
        match state.oauth_sessions.get_mut(&owner) {
            Some(current) if current.id == session => {
                if result.is_err() {
                    state.oauth_sessions.remove(&owner);
                } else {
                    current.busy = false;
                }
            }
            _ => {}
        }
        result
    }

    async fn poll_session(self: &Arc<Self>, owner: OwnerId, start: PollStart) -> Result<HostingOAuthResult> {
        let PollStart {
            session,
            mut authorization,
            request,
            expected,
            generation,
            admission,
        } = start;
        let signal = admission.cancel.clone();
        let polled = self
            .run(admission, REQUEST_TIMEOUT, self.oauth.poll(&mut authorization, &signal))
            .await;
        let interval = authorization.interval;
        let (grant, login_generation) = {
            let mut state = self.state();
            // The poll may have moved the next poll time and the interval.
            if let Some(current) = state
                .oauth_sessions
                .get_mut(&owner)
                .filter(|current| current.id == session)
            {
                current.authorization = authorization;
            }
            let grant = polled?;
            state.check_owner(owner, generation)?;
            if state.oauth_sessions.get(&owner).map(|current| current.id) != Some(session) {
                return Err(Error::unavailable("GitHub authorization was cancelled."));
            }
            if expected.as_ref().is_some_and(|entry| !state.is_current(entry)) {
                return Err(Error::stale_snapshot(
                    "The account changed. Start OAuth again before replacing its credential.",
                ));
            }
            let Some(grant) = grant else {
                return Ok(HostingOAuthResult {
                    account: None,
                    interval,
                });
            };
            state.oauth_sessions.remove(&owner);
            (grant, state.generation(owner))
        };
        let login = HostingLogin {
            account_id: request.account_id,
            remember: request.remember,
            provider: Some(HostingProviderId::GitHub),
            server_url: None,
            authentication: Some(HostingAuthentication::OAuth),
            username: Some(request.username),
        };
        let account = self
            .login(owner, login_generation, login, move |_signal| async move {
                Ok(Some(match grant {
                    GitHubOAuthGrant::Token(token) => token,
                    GitHubOAuthGrant::Expiring(tokens) => encode_oauth_tokens(&tokens)?,
                }))
            })
            .await?;
        Ok(HostingOAuthResult { account, interval })
    }

    async fn list_repositories(
        self: &Arc<Self>,
        owner: OwnerId,
        generation: u64,
        request: HostingRepositoriesRequest,
    ) -> Result<HostedRepositories> {
        self.load().await?;
        let (entry, provider, ticket) = {
            let mut state = self.state();
            state.check_owner(owner, generation)?;
            let entry = state.require(&request.account_id)?;
            if let Some(repositories) = state.repositories.get_mut(&owner) {
                repositories.remove(&request.account_id);
            }
            state.check_capacity(owner)?;
            let provider = self.repository_provider(&mut state, owner, &entry.account)?;
            let ticket = state.register(owner, Some(&request.account_id));
            (entry, provider, ticket)
        };
        let admission = Admission::new(self, ticket);
        let signal = admission.cancel.clone();
        let work = async {
            let credential = self.credential(&entry).await?;
            let result = provider.repositories(&credential, request.page, &signal).await?;
            result.validate().map_err(|invalid| {
                Error::internal(format!(
                    "The provider returned an invalid repository page: {}.",
                    invalid.0
                ))
            })?;
            let mut state = self.state();
            check_signal(&signal)?;
            if !state.is_current(&entry) {
                return Err(Error::stale_snapshot("The account changed. Refresh repositories."));
            }
            // Retain only the currently displayed page for each account, not an unbounded repository cache.
            state.repositories.entry(owner).or_default().insert(
                request.account_id.clone(),
                result
                    .repositories
                    .iter()
                    .map(|repository| (repository.id.clone(), repository.clone()))
                    .collect(),
            );
            Ok(result)
        };
        self.run(admission, REQUEST_TIMEOUT, work).await
    }

    async fn list_activity(
        self: &Arc<Self>,
        owner: OwnerId,
        generation: u64,
        request: HostingActivityRequest,
    ) -> Result<HostingActivityPage> {
        self.load().await?;
        let account_id = request.account_id().to_owned();
        let (entry, repository, selection, provider, ticket) = {
            let mut state = self.state();
            state.check_owner(owner, generation)?;
            let entry = state.require(&account_id)?;
            let repository = match request.search() {
                Some(search) => Some(state.repository(owner, &account_id, &search.repository_id)?.full_name),
                None => None,
            };
            let selection = state.next_id();
            state.activity_pages.insert(
                owner,
                ActivityPage {
                    id: selection,
                    account_id: account_id.clone(),
                    items: HashMap::new(),
                },
            );
            state.check_capacity(owner)?;
            let provider =
                self.resolve_provider(&mut state, entry.account.provider, entry.account.server_url.as_deref())?;
            let ticket = state.register(owner, Some(&account_id));
            (entry, repository, selection, provider, ticket)
        };
        let admission = Admission::new(self, ticket);
        let signal = admission.cancel.clone();
        let work = async {
            let credential = self.credential(&entry).await?;
            let result = provider
                .activity(&credential, &request, repository.as_deref(), &signal)
                .await?;
            result.validate().map_err(|invalid| {
                Error::internal(format!(
                    "The provider returned an invalid activity page: {}.",
                    invalid.0
                ))
            })?;
            {
                let mut state = self.state();
                check_signal(&signal)?;
                let current = state.is_current(&entry);
                let page = state
                    .activity_pages
                    .get_mut(&owner)
                    .filter(|page| current && page.id == selection);
                let Some(page) = page else {
                    return Err(Error::stale_snapshot(
                        "The hosting selection changed. Refresh the list.",
                    ));
                };
                page.items = result
                    .items
                    .iter()
                    .map(|item| (item.id.clone(), item.clone()))
                    .collect();
            }
            let Some(search) = request.search() else {
                return Ok(result);
            };
            let key = format!("{account_id}/{}/{}", request.kind(), search.repository_id);
            let text = js_trim(&search.text);
            if !text.is_empty() {
                self.optional_preference(self.preferences.remember(&key, text), ())
                    .await;
            }
            let recent_searches = self
                .optional_preference(self.preferences.recent(&key), Vec::new())
                .await;
            check_signal(&signal)?;
            Ok(HostingActivityPage {
                recent_searches: Some(recent_searches),
                preferences_error: Some(self.state().preferences_error.clone()),
                ..result
            })
        };
        self.run(admission, REQUEST_TIMEOUT, work).await
    }

    /// Tells every main window that an account or an inbox changed.
    fn changed_notifications(&self) {
        let disposed = {
            let mut state = self.state();
            state.notification_revision += 1;
            state.disposed
        };
        if !disposed {
            self.emit_changed();
        }
    }

    fn emit_changed(&self) {
        emit_to_main_windows(&*self.shell, EVENT_HOSTING_NOTIFICATIONS_CHANGED, &Value::Null);
    }

    async fn get_notifications(&self) -> Result<HostingNotificationSnapshot> {
        for _ in 0..3 {
            let revision = self.state().notification_revision;
            let listed = self.list().await?;
            let state = self.state();
            if revision != state.notification_revision {
                continue;
            }
            return Ok(HostingNotificationSnapshot {
                revision,
                preferences_error: listed.preferences_error,
                accounts: listed
                    .accounts
                    .into_iter()
                    .filter(|account| account.provider.supports_activity() && state.entry(&account.id).is_some())
                    .map(|account| {
                        let notification = state.notifications.get(&account.id);
                        HostingNotificationAccount {
                            items: notification.map(|found| found.items.clone()).unwrap_or_default(),
                            has_more: notification.is_some_and(|found| found.has_more),
                            checked_at: notification.and_then(|found| found.checked_at.clone()),
                            error: notification.map(|found| found.error.clone()).unwrap_or_default(),
                            account,
                        }
                    })
                    .collect(),
            });
        }
        Err(Error::stale_snapshot(
            "The notification accounts changed. Refresh the inbox.",
        ))
    }

    async fn set_notifications(self: &Arc<Self>, request: &HostingNotificationPreference) -> Result<()> {
        self.load().await?;
        {
            let _turn = self.writes.lock().await;
            let entry = self.state().require(&request.account_id)?;
            if !entry.account.provider.supports_activity() {
                return Err(Error::unavailable(
                    "Notifications are supported for GitHub and GitHub Enterprise.",
                ));
            }
            self.preferences
                .set_enabled(&request.account_id, request.enabled)
                .await?;
            let mut state = self.state();
            state.stop_notifications(&request.account_id);
            if request.enabled {
                self.schedule_notifications(&mut state, &request.account_id, 0);
            }
        }
        self.changed_notifications();
        Ok(())
    }

    /// Arms the wait before the account's next notification check, unless one is armed, a check is
    /// in progress, polling is paused, no window is open or the account is gone. The wait is at
    /// least `delay` milliseconds and never ends before the server's deadline.
    fn schedule_notifications(self: &Arc<Self>, state: &mut State, account_id: &str, delay: i64) {
        if state.notification_owners.is_empty() || state.entry(account_id).is_none() {
            return;
        }
        if !state.notifications.contains_key(account_id) {
            let id = state.next_id();
            state.notifications.insert(
                account_id.to_owned(),
                NotificationState {
                    id,
                    items: Vec::new(),
                    has_more: false,
                    checked_at: None,
                    error: String::new(),
                    timer: None,
                    controller: None,
                    failures: 0,
                    paused: false,
                },
            );
        }
        let armed = state.notifications.get(account_id).is_none_or(|notification| {
            notification.controller.is_some() || notification.timer.is_some() || notification.paused
        });
        if armed {
            return;
        }
        let now = self.now();
        let wait = delay.max(state.notification_deadline(account_id, now) - now).max(0);
        let timer = state.next_id();
        let Some(notification) = state.notifications.get_mut(account_id) else {
            return;
        };
        let cancel = CancellationToken::new();
        let started = self.spawn({
            let (inner, cancel) = (Arc::clone(self), cancel.clone());
            let (account_id, inbox) = (account_id.to_owned(), notification.id);
            async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_millis(wait.unsigned_abs())) => {}
                }
                {
                    let mut state = inner.state();
                    match state.notifications.get_mut(&account_id) {
                        Some(notification)
                            if notification.id == inbox
                                && notification.timer.as_ref().is_some_and(|armed| armed.id == timer) =>
                        {
                            notification.timer = None;
                        }
                        // Stopped or re-armed between the end of the wait and this moment.
                        _ => return,
                    }
                }
                let _ = inner.refresh_notifications(&account_id).await;
            }
        });
        if started {
            notification.timer = Some(Timer { id: timer, cancel });
        }
    }

    async fn refresh_notifications(self: &Arc<Self>, account_id: &str) -> Result<()> {
        self.load().await?;
        let supported = self.state().require(account_id)?.account.provider.supports_activity();
        if !supported || !self.preferences.enabled(account_id).await? {
            return Err(Error::unavailable("Enable notifications for this account first."));
        }
        let (entry, inbox, controller, provider) = {
            let mut state = self.state();
            // The credential may have been replaced since. From here on a replacement ends this check
            // with the inbox it belongs to.
            let entry = state.require(account_id)?;
            if !state.notifications.contains_key(account_id) {
                self.schedule_notifications(&mut state, account_id, self.notification_interval_ms);
            }
            match state.notifications.get(account_id) {
                // No window is open, or a check is already in progress.
                None => return Ok(()),
                Some(notification) if notification.controller.is_some() => return Ok(()),
                Some(_) => {}
            }
            let now = self.now();
            if state.notification_deadline(account_id, now) > now {
                return Err(Error::unavailable(
                    "The server requires a pause between notification checks. Try again later.",
                ));
            }
            let provider =
                self.resolve_provider(&mut state, entry.account.provider, entry.account.server_url.as_deref())?;
            let Some(notification) = state.notifications.get_mut(account_id) else {
                return Ok(());
            };
            if let Some(timer) = notification.timer.take() {
                timer.cancel.cancel();
            }
            let controller = CancellationToken::new();
            notification.controller = Some(controller.clone());
            (entry, notification.id, controller, provider)
        };
        let read = with_deadline(&controller, REQUEST_TIMEOUT, async {
            let credential = self.credential(&entry).await?;
            let request = HostingActivityRequest::Notifications(HostingNotificationsRequest {
                account_id: account_id.to_owned(),
                page: 1,
                all: false,
                participating: false,
            });
            let result = provider.activity(&credential, &request, None, &controller).await?;
            result.validate().map_err(|invalid| {
                Error::internal(format!(
                    "The provider returned an invalid notification page: {}.",
                    invalid.0
                ))
            })?;
            Ok::<_, Error>(result)
        })
        .await;
        // A result that arrives after its check was cancelled is a failure of that check.
        let read = read.and_then(|result| check_signal(&controller).map(|()| result));
        let emit = {
            let mut state = self.state();
            let now = self.now();
            let current = state.is_current(&entry);
            let mut inbox_state = state
                .notifications
                .get_mut(account_id)
                .filter(|notification| notification.id == inbox);
            match read {
                Ok(result) => {
                    if let Some(notification) = inbox_state.as_deref_mut().filter(|_| current) {
                        notification.has_more = result.next_page.is_some();
                        notification.items = result.items;
                        notification.checked_at = Some(iso_timestamp((self.clock)()));
                        notification.error.clear();
                        notification.failures = 0;
                        notification.paused = false;
                    }
                }
                Err(error) => {
                    if let Some(notification) = inbox_state.as_deref_mut() {
                        let expected = error.as_expected();
                        notification.error = if controller.is_cancelled() {
                            "The notification request timed out. Try again later.".to_owned()
                        } else if let Some(expected) = expected {
                            expected.message.clone()
                        } else {
                            "Notifications could not be checked. Try again later.".to_owned()
                        };
                        notification.failures = (notification.failures + 1).min(4);
                        notification.paused = expected.is_some_and(|expected| expected.code == ErrorCode::HostingAuth);
                    }
                }
            }
            let failures = inbox_state.map(|notification| {
                notification.controller = None;
                notification.failures
            });
            let poll_interval_ms = i64::try_from(provider.notification_poll_interval().unwrap_or(0))
                .unwrap_or(i64::MAX)
                .saturating_mul(1000);
            let minimum = poll_interval_ms.max(provider.notification_retry_at().unwrap_or(0).saturating_sub(now));
            let deadline = state
                .notification_deadlines
                .get(account_id)
                .copied()
                .unwrap_or(0)
                .max(now.saturating_add(minimum));
            state.notification_deadlines.insert(account_id.to_owned(), deadline);
            match failures {
                Some(failures) => {
                    state.notification_revision += 1;
                    let backoff = self
                        .notification_interval_ms
                        .saturating_mul(1_i64 << failures)
                        .min(MAX_NOTIFICATION_BACKOFF_MS);
                    self.schedule_notifications(&mut state, account_id, minimum.max(backoff));
                    !state.disposed
                }
                None => false,
            }
        };
        if emit {
            self.emit_changed();
        }
        Ok(())
    }

    /// Answers a Git credential request. See [`HostingService::git_credentials`].
    async fn git_credential(self: &Arc<Self>, context: &CredentialContext) -> Result<Option<Credential>> {
        if !context.is_valid() {
            return Ok(None);
        }
        self.load().await?;
        // A destination no URL can hold (a port beyond 65535) is nobody's: Git asks its other helpers.
        let Ok(url) = Url::parse(&format!("https://{}/{}", context.host, context.path)) else {
            return Ok(None);
        };
        let (entries, path_servers) = {
            let state = self.state();
            (state.entries.clone(), state.path_servers.clone())
        };
        let mut matching: Vec<(Arc<Entry>, usize)> = Vec::new();
        for entry in entries {
            let address = server_of(&entry.account)?;
            if names_repository_on(&url, &address)? {
                matching.push((entry, utf16_len(&address)));
            }
        }
        // Prefer the most specific configured server path when multiple installations share a host.
        let Some(length) = matching.iter().map(|(_, length)| *length).max() else {
            return Ok(None);
        };
        let no_account = || auth("No matching hosting account. Log in through Preferences → Accounts.");
        // The repositories of a server below the host whose account is gone are not handed to an
        // account of the whole host.
        for address in path_servers {
            if utf16_len(&address) > length && names_repository_on(&url, &address)? {
                return Err(no_account());
            }
        }
        let mut scoped = matching
            .into_iter()
            .filter(|(_, candidate)| *candidate == length)
            .map(|(entry, _)| entry);
        let entry = if context.username.is_empty() {
            scoped.next()
        } else {
            let username = context.username.to_lowercase();
            scoped.find(|entry| {
                entry.account.login.to_lowercase() == username
                    || (entry.account.provider == HostingProviderId::Bitbucket && entry.account.id == context.username)
            })
        };
        let Some(entry) = entry else {
            return Err(no_account());
        };
        let credential = self.credential(&entry).await?;
        if !self.state().is_current(&entry) {
            return Err(auth("The account is no longer connected."));
        }
        Ok(Some(Credential {
            username: if entry.account.provider == HostingProviderId::Bitbucket {
                "x-bitbucket-api-token-auth".to_owned()
            } else {
                entry.account.login.clone()
            },
            password: if entry.account.provider.is_bitbucket() {
                bitbucket_password(&credential)
            } else {
                credential
            },
        }))
    }
}

/// The connected accounts as Git's source of credentials.
struct GitCredentials {
    inner: Arc<Inner>,
}

#[async_trait]
impl CredentialSource for GitCredentials {
    async fn available(&self) -> bool {
        match self.inner.load().await {
            Ok(()) => !self.inner.state().entries.is_empty(),
            // Defer store errors until an actual GitHub credential request. Local clones, SSH
            // and other hosts must remain usable even when the hosting store needs repair.
            Err(_) => true,
        }
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        let fallback = || vec!["https://github.com".to_owned()];
        if self.inner.load().await.is_err() {
            return Ok(fallback());
        }
        let entries = self.inner.state().entries.clone();
        let mut scopes: Vec<String> = Vec::new();
        for entry in entries {
            let Ok(server) = server_of(&entry.account) else {
                return Ok(fallback());
            };
            if !scopes.contains(&server) {
                scopes.push(server);
            }
        }
        Ok(scopes)
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        self.inner.git_credential(context).await
    }
}

/// The token in a file the user chose: a regular file of at most 4 KB that holds nothing but a
/// GitHub personal access token.
pub async fn read_token_file(path: &Path) -> Result<String> {
    let refused = || auth("Choose a regular text file containing only a GitHub personal access token (at most 4 KB).");
    let token = read_credential_file(path).await.map_err(|_| refused())?;
    let shaped =
        (10..=4096).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if shaped {
        Ok(token)
    } else {
        Err(refused())
    }
}

#[cfg(test)]
mod tests;
