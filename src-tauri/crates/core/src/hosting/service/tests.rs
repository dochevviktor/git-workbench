//! Tests of the hosting service: the fixtures, and the account lifecycle.
//!
//! No test here can reach a real keyring or a real host: every service is built over
//! [`MemoryKeyProvider`] and over transports that answer from a script.

mod contracts;
mod notifications;
mod oauth;
mod providers;
mod security;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tempfile::TempDir;
use time::OffsetDateTime;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::hosting::github_provider::{HostingIdentity, HostingNotificationsRequest};
use crate::hosting::secrets::{KeyStoreError, KeyringEncryption, MemoryKeyProvider, SecretEncryption, SecretError};
use crate::hosting::server_provider::hosting_provider_factory;
use crate::http::{HttpError, HttpRequest, HttpResponse, HttpTransport};
use crate::testing::{temporary_directory, FakeHttp, FakeShell};

const TOKEN: &str = "synthetic_token_for_unit_tests";

/// A wall clock that follows Tokio's clock (so it stands still while time is paused and moves
/// when a test advances it) and that a test can also move by hand.
#[derive(Clone)]
struct TestClock {
    origin: tokio::time::Instant,
    offset: Arc<AtomicI64>,
}

impl TestClock {
    const BASE_MS: i64 = 1_790_000_000_000;

    fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
            offset: Arc::new(AtomicI64::new(0)),
        }
    }

    fn now_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.origin.elapsed().as_millis()).unwrap();
        Self::BASE_MS + self.offset.load(Ordering::SeqCst) + elapsed
    }

    fn advance_ms(&self, milliseconds: i64) {
        self.offset.fetch_add(milliseconds, Ordering::SeqCst);
    }

    fn clock(&self) -> Clock {
        let this = self.clone();
        Arc::new(move || {
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(this.now_ms()) * 1_000_000).expect("a valid test time")
        })
    }
}

/// The inside of a call that a test holds back: it reports that it began, with the cancellation
/// token it was given, and then waits to be released whatever happens to that token.
struct Hold {
    entered: oneshot::Sender<CancellationToken>,
    release: oneshot::Receiver<()>,
}

/// The test's side of a [`Hold`].
struct Latch {
    entered: Option<oneshot::Receiver<CancellationToken>>,
    release: oneshot::Sender<()>,
}

fn hold() -> (Hold, Latch) {
    let (entered, was_entered) = oneshot::channel();
    let (release, released) = oneshot::channel();
    (
        Hold {
            entered,
            release: released,
        },
        Latch {
            entered: Some(was_entered),
            release,
        },
    )
}

impl Hold {
    async fn wait(self, cancel: &CancellationToken) {
        let _ = self.entered.send(cancel.clone());
        let _ = self.release.await;
    }
}

impl Latch {
    /// Waits until the held call has begun. Returns the token that cancels it.
    async fn entered(&mut self) -> CancellationToken {
        self.entered
            .take()
            .expect("asked once")
            .await
            .expect("the held call begins")
    }

    fn release(self) {
        let _ = self.release.send(());
    }
}

enum Step<T> {
    Answer(Result<T>),
    Held(Hold, Result<T>),
    /// A server that never answers: the call ends when it is cancelled.
    Stalled,
}

async fn play<T>(step: Option<Step<T>>, cancel: &CancellationToken, default: impl FnOnce() -> T) -> Result<T> {
    match step {
        None => Ok(default()),
        Some(Step::Answer(answer)) => answer,
        Some(Step::Held(hold, answer)) => {
            hold.wait(cancel).await;
            answer
        }
        Some(Step::Stalled) => {
            cancel.cancelled().await;
            Err(Error::unavailable("The hosting request was cancelled."))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Identity(String),
    Repositories(String, u32),
    Activity(String, HostingActivityRequest, Option<String>),
}

/// A provider that answers from a script and records what it was asked, with the token it was
/// given. Without a scripted step it answers like a small healthy account.
struct ScriptedProvider {
    id: HostingProviderId,
    identity: HostingIdentity,
    inbox: Vec<HostingActivityItem>,
    /// Whether the first page of repositories has a second one.
    paged: bool,
    poll_interval: AtomicU64,
    identities: Mutex<VecDeque<Step<HostingIdentity>>>,
    repositories: Mutex<VecDeque<Step<HostedRepositories>>>,
    activities: Mutex<VecDeque<Step<HostingActivityPage>>>,
    calls: Mutex<Vec<Call>>,
}

impl ScriptedProvider {
    fn new(id: HostingProviderId, identity: HostingIdentity, inbox: Vec<HostingActivityItem>, paged: bool) -> Self {
        Self {
            id,
            identity,
            inbox,
            paged,
            poll_interval: AtomicU64::new(0),
            identities: Mutex::default(),
            repositories: Mutex::default(),
            activities: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    fn github(inbox: Vec<HostingActivityItem>, paged: bool) -> Arc<Self> {
        Arc::new(Self::new(
            HostingProviderId::GitHub,
            identity("42", "example"),
            inbox,
            paged,
        ))
    }

    fn identity_once(&self, answer: Result<HostingIdentity>) {
        self.identities.lock().unwrap().push_back(Step::Answer(answer));
    }

    fn repositories_once(&self, answer: Result<HostedRepositories>) {
        self.repositories.lock().unwrap().push_back(Step::Answer(answer));
    }

    fn repositories_held(&self, answer: Result<HostedRepositories>) -> Latch {
        let (hold, held) = hold();
        self.repositories.lock().unwrap().push_back(Step::Held(hold, answer));
        held
    }

    fn repositories_stalled(&self) {
        self.repositories.lock().unwrap().push_back(Step::Stalled);
    }

    fn activity_once(&self, answer: Result<HostingActivityPage>) {
        self.activities.lock().unwrap().push_back(Step::Answer(answer));
    }

    fn activity_held(&self, answer: Result<HostingActivityPage>) -> Latch {
        let (hold, held) = hold();
        self.activities.lock().unwrap().push_back(Step::Held(hold, answer));
        held
    }

    fn activity_stalled(&self) {
        self.activities.lock().unwrap().push_back(Step::Stalled);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn identity_calls(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Identity(token) => Some(token),
                _ => None,
            })
            .collect()
    }

    fn repository_calls(&self) -> Vec<(String, u32)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Repositories(token, page) => Some((token, page)),
                _ => None,
            })
            .collect()
    }

    fn activity_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| matches!(call, Call::Activity(..)))
            .count()
    }
}

#[async_trait]
impl HostingProvider for ScriptedProvider {
    fn id(&self) -> HostingProviderId {
        self.id
    }

    fn notification_poll_interval(&self) -> Option<u64> {
        Some(self.poll_interval.load(Ordering::SeqCst)).filter(|interval| *interval > 0)
    }

    async fn identity(&self, token: &str, cancel: &CancellationToken) -> Result<HostingIdentity> {
        self.calls.lock().unwrap().push(Call::Identity(token.to_owned()));
        let step = self.identities.lock().unwrap().pop_front();
        play(step, cancel, || self.identity.clone()).await
    }

    async fn repositories(&self, token: &str, page: u32, cancel: &CancellationToken) -> Result<HostedRepositories> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Repositories(token.to_owned(), page));
        let step = self.repositories.lock().unwrap().pop_front();
        play(step, cancel, || HostedRepositories {
            repositories: vec![repo()],
            page,
            next_page: (self.paged && page == 1).then_some(2),
        })
        .await
    }

    async fn activity(
        &self,
        token: &str,
        request: &HostingActivityRequest,
        repository: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        self.calls.lock().unwrap().push(Call::Activity(
            token.to_owned(),
            request.clone(),
            repository.map(str::to_owned),
        ));
        let step = self.activities.lock().unwrap().pop_front();
        play(step, cancel, || page_of(self.inbox.clone(), request.page(), None)).await
    }
}

/// A transport whose answers come from a [`FakeHttp`], except that a test can hold one back and
/// deliver it later, even after the request was cancelled: a response that was already on its way.
struct LateHttp {
    script: Arc<FakeHttp>,
    holds: Mutex<VecDeque<Hold>>,
}

impl LateHttp {
    fn new(script: Arc<FakeHttp>) -> Arc<Self> {
        Arc::new(Self {
            script,
            holds: Mutex::default(),
        })
    }

    /// Holds the next request back until the returned handle releases it.
    fn hold_next(&self) -> Latch {
        let (hold, held) = hold();
        self.holds.lock().unwrap().push_back(hold);
        held
    }
}

#[async_trait]
impl HttpTransport for LateHttp {
    async fn send(&self, request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
        let hold = self.holds.lock().unwrap().pop_front();
        if let Some(hold) = hold {
            let cancel = request.cancel.clone().unwrap_or_default();
            hold.wait(&cancel).await;
            return self.script.send(request.cancel(None)).await;
        }
        self.script.send(request).await
    }
}

/// The keyring of a profile: a [`KeyringEncryption`] over the profile's in-memory key store. A test
/// can lock it, and can hold back the next value it seals or unseals.
struct Keyring {
    inner: KeyringEncryption,
    locked: AtomicBool,
    seals: Mutex<VecDeque<Hold>>,
    unseals: Mutex<VecDeque<Hold>>,
}

impl Keyring {
    fn new(inner: KeyringEncryption) -> Arc<Self> {
        Arc::new(Self {
            inner,
            locked: AtomicBool::new(false),
            seals: Mutex::default(),
            unseals: Mutex::default(),
        })
    }

    /// While locked, the keyring seals and unseals nothing.
    fn lock(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    /// Holds the next sealing back until the returned handle releases it.
    fn hold_next_seal(&self) -> Latch {
        let (hold, held) = hold();
        self.seals.lock().unwrap().push_back(hold);
        held
    }

    /// Holds the next unsealing back until the returned handle releases it.
    fn hold_next_unseal(&self) -> Latch {
        let (hold, held) = hold();
        self.unseals.lock().unwrap().push_back(hold);
        held
    }

    async fn pass(&self, holds: &Mutex<VecDeque<Hold>>) -> std::result::Result<(), SecretError> {
        let hold = holds.lock().unwrap().pop_front();
        if let Some(hold) = hold {
            hold.wait(&CancellationToken::new()).await;
        }
        if self.locked.load(Ordering::SeqCst) {
            Err(SecretError::Unavailable)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl SecretEncryption for Keyring {
    async fn available(&self) -> bool {
        !self.locked.load(Ordering::SeqCst) && self.inner.available().await
    }

    async fn encrypt(&self, value: &str) -> std::result::Result<Vec<u8>, SecretError> {
        self.pass(&self.seals).await?;
        self.inner.encrypt(value).await
    }

    async fn decrypt(&self, value: &[u8]) -> std::result::Result<String, SecretError> {
        self.pass(&self.unseals).await?;
        self.inner.decrypt(value).await
    }
}

fn identity(id: &str, login: &str) -> HostingIdentity {
    HostingIdentity {
        id: id.to_owned(),
        login: login.to_owned(),
    }
}

fn repo() -> HostedRepository {
    HostedRepository {
        id: "12".to_owned(),
        full_name: "example/project".to_owned(),
        private: true,
        archived: false,
    }
}

fn notification() -> HostingActivityItem {
    HostingActivityItem {
        id: "notification-9".to_owned(),
        repository: "example/project".to_owned(),
        title: "<script>Inert title</script>".to_owned(),
        kind: HostingActivityKind::Issue,
        number: Some(8),
        state: None,
        updated_at: "2026-09-30T12:00:00Z".to_owned(),
        unread: true,
        reason: "mention".to_owned(),
    }
}

fn page_of(items: Vec<HostingActivityItem>, page: u32, next_page: Option<u32>) -> HostingActivityPage {
    HostingActivityPage {
        items,
        page,
        next_page,
        limited: false,
        recent_searches: None,
        preferences_error: None,
    }
}

fn notifications_request(account_id: &str, page: u32) -> HostingActivityRequest {
    HostingActivityRequest::Notifications(HostingNotificationsRequest {
        account_id: account_id.to_owned(),
        page,
        all: false,
        participating: false,
    })
}

fn repositories_request(account_id: &str, page: u32) -> HostingRepositoriesRequest {
    let request = HostingRepositoriesRequest {
        account_id: account_id.to_owned(),
        page,
    };
    request.validate().unwrap();
    request
}

fn clone_selection(account_id: &str, repository_id: &str, protocol: HostingCloneProtocol) -> HostingCloneSelection {
    HostingCloneSelection {
        account_id: account_id.to_owned(),
        repository_id: repository_id.to_owned(),
        protocol,
    }
}

fn context(host: &str, path: &str, username: &str) -> CredentialContext {
    CredentialContext {
        protocol: "https".to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        username: username.to_owned(),
    }
}

fn credential(username: &str, password: &str) -> Option<Credential> {
    Some(Credential {
        username: username.to_owned(),
        password: password.to_owned(),
    })
}

/// A connect request as it arrives over IPC: parsed strictly and validated.
fn connect_request(value: Value) -> HostingConnectRequest {
    let request: HostingConnectRequest = serde_json::from_value(value).expect("a well-formed connect request");
    request.validate().expect("a valid connect request");
    request
}

/// Whether the contract would accept `value` as a connect request.
fn accepts_connect_request(value: Value) -> bool {
    serde_json::from_value::<HostingConnectRequest>(value).is_ok_and(|request| request.validate().is_ok())
}

fn session_login() -> HostingLogin {
    HostingLogin::default()
}

fn saved_login() -> HostingLogin {
    HostingLogin {
        remember: true,
        ..HostingLogin::default()
    }
}

fn failure(error: &Error) -> (ErrorCode, String) {
    let expected = error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected error, not {error:?}"));
    (expected.code, expected.message.clone())
}

/// Asserts that `result` is the expected failure `code` whose message contains `text`.
#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T>, code: ErrorCode, text: &str) {
    let error = result.expect_err("a refusal");
    let (actual, message) = failure(&error);
    assert_eq!(actual, code, "{message}");
    assert!(message.contains(text), "{message}");
}

/// Everything a failure can show: its message and its `Debug` form.
fn shown(error: &Error) -> String {
    format!("{error} {error:?}")
}

/// Under a paused clock: lets `milliseconds` pass, running every timer that falls due on the way
/// in order, and waiting for file access to finish before each step.
async fn advance(milliseconds: u64) {
    tokio::time::sleep(Duration::from_millis(milliseconds)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// Waits, for a few seconds at most, until `condition` holds.
async fn eventually(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the awaited condition holds within ten seconds");
}

/// One temporary profile: a credential file location, a key store, a scripted GitHub and a shell.
struct World {
    directory: TempDir,
    keys: Arc<MemoryKeyProvider>,
    keyring: Arc<Keyring>,
    encryption: Arc<dyn SecretEncryption>,
    provider: Arc<ScriptedProvider>,
    /// Answers nothing unless a test scripts it: an unexpected request fails the test.
    http: Arc<FakeHttp>,
    shell: Arc<FakeShell>,
    clock: TestClock,
}

impl World {
    /// A profile whose key store works. Its key is fetched here, before any timer exists.
    async fn new() -> Self {
        Self::with(ScriptedProvider::github(Vec::new(), true), true).await
    }

    /// A profile whose provider has one notification and a single page of repositories.
    async fn with_inbox() -> Self {
        Self::with(ScriptedProvider::github(vec![notification()], false), true).await
    }

    /// A profile on a machine without a usable credential store.
    async fn without_keyring() -> Self {
        Self::with(ScriptedProvider::github(Vec::new(), true), false).await
    }

    async fn with(provider: Arc<ScriptedProvider>, keyring: bool) -> Self {
        let keys = Arc::new(MemoryKeyProvider::new());
        if !keyring {
            keys.fail_with(Some(KeyStoreError::Unreachable));
        }
        // No remembered failure: a key store that starts to work is noticed at once.
        let keyring_of_profile = Keyring::new(KeyringEncryption::new(keys.clone()).with_retry_interval(Duration::ZERO));
        let encryption: Arc<dyn SecretEncryption> = keyring_of_profile.clone();
        assert_eq!(encryption.available().await, keyring);
        let directory = temporary_directory("gw-hosting-");
        std::fs::write(directory.path().join("test-token"), TOKEN).unwrap();
        Self {
            directory,
            keys,
            keyring: keyring_of_profile,
            encryption,
            provider,
            http: Arc::new(FakeHttp::new()),
            shell: Arc::new(FakeShell::with_main_windows(&[1])),
            clock: TestClock::new(),
        }
    }

    fn credentials_path(&self) -> PathBuf {
        self.directory.path().join("credentials.json")
    }

    fn preferences_path(&self) -> PathBuf {
        self.directory.path().join("preferences.json")
    }

    fn token_path(&self) -> PathBuf {
        self.directory.path().join("test-token")
    }

    fn credentials_text(&self) -> String {
        std::fs::read_to_string(self.credentials_path()).unwrap()
    }

    fn store(&self) -> HostingAccountStore {
        HostingAccountStore::new(self.credentials_path(), self.encryption.clone())
    }

    fn saved_preferences(&self) -> HostingPreferencesStore {
        HostingPreferencesStore::new(Some(self.preferences_path()))
    }

    /// The parts of a service over this profile. A test replaces what it needs.
    fn options(&self) -> HostingServiceOptions {
        HostingServiceOptions {
            store: self.store(),
            github: self.provider.clone(),
            provider_factory: hosting_provider_factory(self.http.clone(), self.clock.clock()),
            oauth: GitHubOAuth::new("", self.http.clone()).with_clock(self.clock.clock()),
            preferences: HostingPreferencesStore::new(None),
            notification_interval: DEFAULT_NOTIFICATION_INTERVAL,
            clock: self.clock.clock(),
            shell: self.shell.clone(),
        }
    }

    fn service(&self) -> Arc<HostingService> {
        Arc::new(HostingService::new(self.options()))
    }

    /// A service that keeps preferences on disk and polls every second.
    fn polling_options(&self) -> HostingServiceOptions {
        HostingServiceOptions {
            preferences: self.saved_preferences(),
            notification_interval: Duration::from_millis(1000),
            ..self.options()
        }
    }

    /// A polling service with the GitHub account of [`TOKEN`] saved in it.
    async fn polling_service(&self) -> (Arc<HostingService>, HostingAccount) {
        let service = Arc::new(HostingService::new(self.polling_options()));
        let account = connect_github(&service, true, TOKEN, None).await;
        (service, account)
    }

    /// An OAuth client of the registered application whose answers `transport` gives.
    fn oauth(&self, transport: Arc<dyn HttpTransport>) -> GitHubOAuth {
        GitHubOAuth::new("registered_public_client", transport).with_clock(self.clock.clock())
    }

    /// The number of `hosting:notifications-changed` events window 1 received.
    fn changes(&self) -> usize {
        self.shell.events_for(1, EVENT_HOSTING_NOTIFICATIONS_CHANGED).len()
    }
}

/// Logs in through the file adapter with the token file of the profile.
async fn connect_file(world: &World, service: &HostingService, login: HostingLogin) -> Result<Option<HostingAccount>> {
    let path = world.token_path();
    service.connect(1, login, move || async move { Ok(Some(path)) }).await
}

/// Connects (or, with `account_id`, replaces the token of) a GitHub account from window 1.
async fn connect_github(
    service: &HostingService,
    remember: bool,
    token: &str,
    account_id: Option<&str>,
) -> HostingAccount {
    let mut request = json!({ "provider": "github", "remember": remember, "token": token });
    if let Some(account_id) = account_id {
        request["accountId"] = json!(account_id);
    }
    service
        .connect_token(1, connect_request(request))
        .await
        .unwrap()
        .expect("an account")
}

#[tokio::test]
async fn owns_activity_selections_by_window_invalidates_pages_and_aborts_sign_out_races() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, session_login()).await.unwrap();
    let request = notifications_request("github-42", 1);
    let item = HostingActivityItem {
        title: "Title".to_owned(),
        updated_at: "2026-09-22T10:00:00Z".to_owned(),
        ..notification()
    };
    world
        .provider
        .activity_once(Ok(page_of(vec![item.clone()], 1, Some(2))));
    service.list_activity(1, request.clone()).await.unwrap();
    let selection = HostingActivitySelection {
        account_id: "github-42".to_owned(),
        item_id: item.id.clone(),
    };
    assert_eq!(
        service.activity_url(1, &selection).unwrap(),
        "https://github.com/example/project/issues/8"
    );
    refused(service.activity_url(2, &selection), ErrorCode::StaleSnapshot, "Refresh");
    service
        .list_activity(1, notifications_request("github-42", 2))
        .await
        .unwrap();
    refused(service.activity_url(1, &selection), ErrorCode::StaleSnapshot, "Refresh");

    let mut held = world.provider.activity_held(Ok(page_of(vec![item], 1, None)));
    let pending = tokio::spawn(service.list_activity(1, request));
    let signal = held.entered().await;
    service.disconnect("github-42").await.unwrap();
    assert!(signal.is_cancelled());
    held.release();
    refused(pending.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    refused(
        service.activity_url(1, &selection),
        ErrorCode::HostingAuth,
        "no longer connected",
    );
}

#[tokio::test]
async fn logs_in_without_a_file_and_supplies_only_exact_github_https_contexts_to_git() {
    let world = World::new().await;
    let service = world.service();
    refused(
        service
            .login(1, session_login(), |_| async { Ok(Some("not a token".to_owned())) })
            .await,
        ErrorCode::HostingAuth,
        "Enter",
    );
    service
        .login(1, session_login(), |_| async { Ok(Some(TOKEN.to_owned())) })
        .await
        .unwrap();
    let git = service.git_credentials();
    let exact = context("github.com", "example/private.git", "");
    assert_eq!(git.get(&exact).await.unwrap(), credential("example", TOKEN));
    for changed in [
        CredentialContext {
            host: "github.com.evil.test".to_owned(),
            ..exact.clone()
        },
        CredentialContext {
            host: "github.com:8443".to_owned(),
            ..exact.clone()
        },
        CredentialContext {
            protocol: "http".to_owned(),
            ..exact.clone()
        },
        CredentialContext {
            path: "../private.git".to_owned(),
            ..exact.clone()
        },
    ] {
        assert_eq!(git.get(&changed).await.unwrap(), None, "{changed:?}");
    }
    refused(
        git.get(&context("github.com", "example/private.git", "other")).await,
        ErrorCode::HostingAuth,
        "No matching",
    );
    service.disconnect("github-42").await.unwrap();
    assert!(!git.available().await);
    assert_eq!(git.get(&exact).await.unwrap(), None);
}

#[tokio::test]
async fn remembers_a_default_git_account_and_pins_selected_clones_by_public_username() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, saved_login()).await.unwrap();
    world.provider.identity_once(Ok(identity("99", "second-user")));
    service
        .login(1, saved_login(), |_| async {
            Ok(Some("second_synthetic_token".to_owned()))
        })
        .await
        .unwrap();
    service.use_for_git("github-99").await.unwrap();

    let restarted = world.service();
    assert_eq!(
        restarted.list().await.unwrap().git_account_id.as_deref(),
        Some("github-99")
    );
    let git = restarted.git_credentials();
    assert_eq!(
        git.get(&context("github.com", "org/private.git", "")).await.unwrap(),
        credential("second-user", "second_synthetic_token")
    );
    assert_eq!(
        git.get(&context("github.com", "org/private.git", "EXAMPLE"))
            .await
            .unwrap(),
        credential("example", TOKEN)
    );
    restarted
        .list_repositories(1, repositories_request("github-42", 1))
        .await
        .unwrap();
    assert_eq!(
        restarted
            .clone_target(1, &clone_selection("github-42", "12", HostingCloneProtocol::Https))
            .unwrap(),
        HostingCloneTarget {
            url: "https://example@github.com/example/project.git".to_owned(),
            name: "project".to_owned(),
        }
    );
    restarted.disconnect("github-99").await.unwrap();
    let listed = restarted.list().await.unwrap();
    assert_eq!(listed.git_account_id.as_deref(), Some("github-42"));
    assert!(!serde_json::to_string(&listed).unwrap().contains(TOKEN));
}

#[tokio::test]
async fn keeps_session_tokens_in_main_memory_and_maps_only_owner_discovered_repository_ids() {
    let world = World::new().await;
    let service = world.service();
    let account = connect_file(&world, &service, session_login()).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&account).unwrap(),
        json!({
            "id": "github-42",
            "provider": "github",
            "serverUrl": "https://github.com",
            "authentication": "token",
            "login": "example",
            "storage": "session",
        })
    );
    assert!(!serde_json::to_string(&service.list().await.unwrap())
        .unwrap()
        .contains(TOKEN));
    assert!(!world.credentials_path().exists());
    service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    assert_eq!(
        service
            .clone_target(1, &clone_selection(&account.id, "12", HostingCloneProtocol::Ssh))
            .unwrap(),
        HostingCloneTarget {
            url: "git@github.com:example/project.git".to_owned(),
            name: "project".to_owned(),
        }
    );
    assert_eq!(
        service
            .repository_url(
                1,
                &HostingRepositoryRequest {
                    account_id: account.id.clone(),
                    repository_id: "12".to_owned(),
                    destination: HostedRepositoryDestination::PullRequests,
                }
            )
            .unwrap(),
        "https://github.com/example/project/pulls"
    );
    let https = clone_selection(&account.id, "12", HostingCloneProtocol::Https);
    refused(service.clone_target(2, &https), ErrorCode::StaleSnapshot, "Refresh");
    service.cancel(1);
    refused(service.clone_target(1, &https), ErrorCode::StaleSnapshot, "Refresh");
    assert!(world.service().list().await.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn persists_encrypted_credentials_restores_them_and_removes_them_on_sign_out() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, saved_login()).await.unwrap();
    assert!(!world.credentials_text().contains(TOKEN));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(world.credentials_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let restarted = world.service();
    assert_eq!(
        restarted.list().await.unwrap().accounts[0].storage,
        HostingStorage::Keyring
    );
    restarted
        .list_repositories(2, repositories_request("github-42", 2))
        .await
        .unwrap();
    assert_eq!(world.provider.repository_calls().last(), Some(&(TOKEN.to_owned(), 2)));
    restarted.disconnect("github-42").await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&world.credentials_text()).unwrap(),
        json!({ "version": 1, "entries": [] })
    );
    assert!(world.service().list().await.unwrap().accounts.is_empty());
    assert_eq!(std::fs::read_to_string(world.token_path()).unwrap(), TOKEN);
}

#[tokio::test]
async fn fails_closed_without_a_keyring_but_allows_session_use_and_forgetting_a_locked_credential() {
    let world = World::without_keyring().await;
    let service = world.service();
    refused(
        connect_file(&world, &service, saved_login()).await,
        ErrorCode::Unavailable,
        "keyring",
    );
    assert!(world.provider.identity_calls().is_empty());
    assert!(!service.list().await.unwrap().secure_storage_available);
    connect_file(&world, &service, session_login()).await.unwrap();
    service.disconnect("github-42").await.unwrap();
    assert!(!world.credentials_path().exists());

    // The key store starts to work, and the account is saved.
    world.keys.fail_with(None);
    connect_file(&world, &service, saved_login()).await.unwrap();
    assert!(service.list().await.unwrap().secure_storage_available);

    // After a restart the key store is locked: the key exists, and nobody may read it.
    let locked = Arc::new(MemoryKeyProvider::with_key(world.keys.key().unwrap()));
    locked.fail_with(Some(KeyStoreError::Denied));
    let restarted = HostingService::new(HostingServiceOptions {
        store: HostingAccountStore::new(world.credentials_path(), Arc::new(KeyringEncryption::new(locked))),
        ..world.options()
    });
    refused(
        restarted
            .list_repositories(1, repositories_request("github-42", 1))
            .await,
        ErrorCode::Unavailable,
        "keyring",
    );
    refused(
        restarted
            .git_credentials()
            .get(&context("github.com", "example/private.git", ""))
            .await,
        ErrorCode::Unavailable,
        "keyring",
    );
    restarted.disconnect("github-42").await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&world.credentials_text()).unwrap(),
        json!({ "version": 1, "entries": [] })
    );
}

#[tokio::test]
async fn preserves_existing_credentials_on_failed_replacement_and_rejects_another_identity() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, saved_login()).await.unwrap();
    let before = world.credentials_text();
    let replacement = |remember| HostingLogin {
        account_id: Some("github-42".to_owned()),
        remember,
        ..HostingLogin::default()
    };
    world.provider.identity_once(Err(Error::internal("synthetic failure")));
    assert!(connect_file(&world, &service, replacement(true)).await.is_err());
    assert_eq!(world.credentials_text(), before);
    world.provider.identity_once(Ok(identity("99", "someone-else")));
    refused(
        connect_file(&world, &service, replacement(true)).await,
        ErrorCode::HostingAuth,
        "different",
    );
    assert_eq!(world.credentials_text(), before);
    connect_file(&world, &service, replacement(false)).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&world.credentials_text()).unwrap()["entries"],
        json!([])
    );
}

#[tokio::test]
async fn does_nothing_on_chooser_cancellation_or_owner_closing_during_selection() {
    let world = World::new().await;
    let service = world.service();
    assert_eq!(
        service
            .connect(1, session_login(), || async { Ok(None) })
            .await
            .unwrap(),
        None
    );
    let (closing, path) = (service.clone(), world.token_path());
    assert_eq!(
        service
            .connect(1, session_login(), move || async move {
                closing.cancel(1);
                Ok(Some(path))
            })
            .await
            .unwrap(),
        None
    );
    assert!(world.provider.identity_calls().is_empty());
    assert!(service.list().await.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn does_not_start_a_chooser_after_its_owner_closes_while_the_credential_store_is_loading() {
    let world = World::new().await;
    let service = world.service();
    let asked = Arc::new(AtomicU64::new(0));
    let (counter, path) = (asked.clone(), world.token_path());
    // The login belongs to the window as it is now. Its task has not read the store yet.
    let pending = service.connect(1, session_login(), move || async move {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(Some(path))
    });
    service.cancel(1);
    refused(pending.await, ErrorCode::Unavailable, "cancelled");
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn aborts_in_flight_requests_and_does_not_resurrect_repositories_after_sign_out() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, session_login()).await.unwrap();
    let mut held = world.provider.repositories_held(Ok(HostedRepositories {
        repositories: vec![repo()],
        page: 1,
        next_page: None,
    }));
    let pending = tokio::spawn(service.list_repositories(1, repositories_request("github-42", 1)));
    let signal = held.entered().await;
    service.disconnect("github-42").await.unwrap();
    assert!(signal.is_cancelled());
    held.release();
    refused(pending.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    assert!(service.list().await.unwrap().accounts.is_empty());
    refused(
        service.clone_target(1, &clone_selection("github-42", "12", HostingCloneProtocol::Https)),
        ErrorCode::HostingAuth,
        "no longer connected",
    );
}

#[tokio::test]
async fn rejects_corrupt_stores_without_overwriting_them_and_rejects_unsafe_token_files() {
    let world = World::new().await;
    let service = world.service();
    std::fs::write(world.credentials_path(), "broken").unwrap();
    refused(service.list().await, ErrorCode::Unavailable, "left unchanged");
    // Installing the scoped helper is safe; only a GitHub request should surface this error.
    let git = service.git_credentials();
    assert!(git.available().await);
    assert_eq!(git.scopes().await.unwrap(), ["https://github.com"]);
    refused(
        git.get(&context("github.com", "example/private.git", "")).await,
        ErrorCode::Unavailable,
        "left unchanged",
    );
    refused(
        connect_file(&world, &service, session_login()).await,
        ErrorCode::Unavailable,
        "left unchanged",
    );
    assert_eq!(world.credentials_text(), "broken");
    // A store that is repaired is read at the next request.
    std::fs::remove_file(world.credentials_path()).unwrap();
    assert!(service.list().await.unwrap().accounts.is_empty());

    refused(
        read_token_file(world.directory.path()).await,
        ErrorCode::HostingAuth,
        "regular",
    );
    #[cfg(unix)]
    {
        let link = world.directory.path().join("link");
        std::os::unix::fs::symlink(world.token_path(), &link).unwrap();
        refused(read_token_file(&link).await, ErrorCode::HostingAuth, "regular");
    }
    assert_eq!(read_token_file(&world.token_path()).await.unwrap(), TOKEN);
    for contents in ["secret\nsecond line".to_owned(), "x".repeat(4097), "short".to_owned()] {
        std::fs::write(world.token_path(), &contents).unwrap();
        let error = read_token_file(&world.token_path()).await.unwrap_err();
        assert_eq!(failure(&error).0, ErrorCode::HostingAuth);
        assert!(failure(&error).1.contains("regular"));
        assert!(!shown(&error).contains(&contents));
    }
    refused(
        read_token_file(&world.directory.path().join("missing")).await,
        ErrorCode::HostingAuth,
        "regular",
    );
}

#[tokio::test]
async fn accepts_only_provider_scoped_token_entry_and_rejects_paths_origin_overrides_and_invalid_pages() {
    let request = json!({ "remember": false, "provider": "github", "token": TOKEN });
    assert!(accepts_connect_request(request.clone()));
    for (key, value) in [("path", "/etc/passwd"), ("origin", "https://evil.example")] {
        let mut extended = request.clone();
        extended[key] = json!(value);
        assert!(!accepts_connect_request(extended), "{key}");
    }
    assert!(!accepts_connect_request(json!({ "remember": false, "token": TOKEN })));
    let page = |page: Value| {
        serde_json::from_value::<HostingRepositoriesRequest>(json!({ "accountId": "github-42", "page": page }))
            .is_ok_and(|request| request.validate().is_ok())
    };
    assert!(page(json!(1)));
    assert!(page(json!(10_000)));
    for invalid in [json!(-1), json!(0), json!(10_001), json!(1.5), json!("1")] {
        assert!(!page(invalid.clone()), "{invalid}");
    }
}

#[tokio::test]
async fn a_window_has_two_requests_at_most_and_one_login_at_a_time() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, session_login()).await.unwrap();
    let page = || {
        Ok(HostedRepositories {
            repositories: vec![repo()],
            page: 1,
            next_page: None,
        })
    };
    let mut first = world.provider.repositories_held(page());
    let mut second = world.provider.repositories_held(page());
    let one = tokio::spawn(service.list_repositories(1, repositories_request("github-42", 1)));
    first.entered().await;
    let two = tokio::spawn(service.list_repositories(1, repositories_request("github-42", 1)));
    second.entered().await;
    refused(
        service.list_repositories(1, repositories_request("github-42", 1)).await,
        ErrorCode::Unavailable,
        "Wait for the current hosting requests.",
    );
    refused(
        service.list_activity(1, notifications_request("github-42", 1)).await,
        ErrorCode::Unavailable,
        "Wait for the current hosting requests.",
    );
    // A login waits for no one, and another window is not affected.
    refused(
        connect_file(&world, &service, session_login()).await,
        ErrorCode::Unavailable,
        "Wait for the current hosting request or cancel it.",
    );
    service
        .list_repositories(2, repositories_request("github-42", 1))
        .await
        .unwrap();
    first.release();
    second.release();
    one.await.unwrap().unwrap();
    two.await.unwrap().unwrap();
    service
        .list_repositories(1, repositories_request("github-42", 1))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_request_that_outlives_its_deadline_is_cancelled_and_frees_its_place() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, session_login()).await.unwrap();
    world.provider.repositories_stalled();
    let started = tokio::time::Instant::now();
    refused(
        service.list_repositories(1, repositories_request("github-42", 1)).await,
        ErrorCode::Unavailable,
        "cancelled",
    );
    assert_eq!(started.elapsed(), Duration::from_millis(11_000));
    service
        .list_repositories(1, repositories_request("github-42", 1))
        .await
        .unwrap();
}

#[tokio::test]
async fn holds_twenty_accounts_at_most_and_connects_each_identity_once() {
    let world = World::new().await;
    let service = world.service();
    for index in 0..20 {
        world
            .provider
            .identity_once(Ok(identity(&index.to_string(), &format!("user-{index}"))));
        connect_github(&service, false, TOKEN, None).await;
    }
    world.provider.identity_once(Ok(identity("7", "user-7")));
    refused(
        service
            .connect_token(
                1,
                connect_request(json!({ "provider": "github", "remember": false, "token": TOKEN })),
            )
            .await,
        ErrorCode::InvalidRequest,
        "This account is already connected. Use Update token on that account.",
    );
    world.provider.identity_once(Ok(identity("20", "user-20")));
    refused(
        service
            .connect_token(
                1,
                connect_request(json!({ "provider": "github", "remember": false, "token": TOKEN })),
            )
            .await,
        ErrorCode::Unavailable,
        "Remove an account before adding another (limit: 20).",
    );
    let listed = service.list().await.unwrap();
    assert_eq!(listed.accounts.len(), 20);
    assert_eq!(listed.git_account_id.as_deref(), Some("github-0"));
    listed.validate().unwrap();
    // Replacing the token of a connected account is no addition.
    world.provider.identity_once(Ok(identity("7", "user-7")));
    connect_github(&service, false, "another_synthetic_token", Some("github-7")).await;
    assert_eq!(
        service
            .git_credentials()
            .get(&context("github.com", "org/private.git", "user-7"))
            .await
            .unwrap(),
        credential("user-7", "another_synthetic_token")
    );
    // The replaced account keeps its place, so the default Git account is unchanged.
    let after = service.list().await.unwrap();
    assert_eq!(after.accounts[7].id, "github-7");
    assert_eq!(after.git_account_id.as_deref(), Some("github-0"));
}

#[tokio::test]
async fn a_started_change_completes_although_its_caller_stopped_waiting() {
    let world = World::new().await;
    let service = world.service();
    // The futures are dropped at once: nobody waits for the login or the sign-out.
    let path = world.token_path();
    drop(service.connect(1, saved_login(), move || async move { Ok(Some(path)) }));
    let listed = loop {
        let listed = service.list().await.unwrap();
        if !listed.accounts.is_empty() {
            break listed;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    assert_eq!(listed.accounts[0].id, "github-42");
    assert!(world.credentials_text().contains("github-42"));
    drop(service.disconnect("github-42"));
    while !service.list().await.unwrap().accounts.is_empty() {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        serde_json::from_str::<Value>(&world.credentials_text()).unwrap()["entries"],
        json!([])
    );
}

#[tokio::test]
async fn disposal_cancels_what_is_in_progress_and_refuses_new_changes() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, saved_login()).await.unwrap();
    service.attach_owner(1);
    let mut held = world.provider.repositories_held(Ok(HostedRepositories {
        repositories: vec![repo()],
        page: 1,
        next_page: None,
    }));
    let pending = tokio::spawn(service.list_repositories(1, repositories_request("github-42", 1)));
    let signal = held.entered().await;
    service.dispose();
    assert!(signal.is_cancelled());
    held.release();
    refused(pending.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    let events = world.changes();
    refused(
        service.disconnect("github-42").await,
        ErrorCode::Unavailable,
        "cancelled",
    );
    refused(
        service.use_for_git("github-42").await,
        ErrorCode::Unavailable,
        "cancelled",
    );
    refused(
        connect_file(&world, &service, session_login()).await,
        ErrorCode::Unavailable,
        "cancelled",
    );
    // Reads still answer, nothing was removed, and no event follows the disposal.
    assert_eq!(service.list().await.unwrap().accounts.len(), 1);
    assert!(world.credentials_text().contains("github-42"));
    service.shutdown().await;
    assert_eq!(world.changes(), events);
}

#[tokio::test]
async fn a_provider_answer_that_breaks_the_contract_never_reaches_a_window() {
    let world = World::new().await;
    let service = world.service();
    connect_file(&world, &service, session_login()).await.unwrap();
    world.provider.repositories_once(Ok(HostedRepositories {
        repositories: vec![HostedRepository {
            id: "../12".to_owned(),
            ..repo()
        }],
        page: 1,
        next_page: None,
    }));
    let error = service
        .list_repositories(1, repositories_request("github-42", 1))
        .await
        .unwrap_err();
    assert!(error.as_expected().is_none(), "{error:?}");
    refused(
        service.clone_target(1, &clone_selection("github-42", "../12", HostingCloneProtocol::Https)),
        ErrorCode::StaleSnapshot,
        "Refresh",
    );
    world.provider.activity_once(Ok(page_of(
        vec![HostingActivityItem {
            updated_at: "yesterday".to_owned(),
            ..notification()
        }],
        1,
        None,
    )));
    let error = service
        .list_activity(1, notifications_request("github-42", 1))
        .await
        .unwrap_err();
    assert!(error.as_expected().is_none(), "{error:?}");
    refused(
        service.activity_url(
            1,
            &HostingActivitySelection {
                account_id: "github-42".to_owned(),
                item_id: notification().id,
            },
        ),
        ErrorCode::StaleSnapshot,
        "Refresh",
    );
    world.provider.identity_once(Ok(identity("99", "not a login")));
    let error = connect_file(&world, &service, session_login()).await.unwrap_err();
    assert!(error.as_expected().is_none(), "{error:?}");
    assert_eq!(service.list().await.unwrap().accounts.len(), 1);
}

#[tokio::test]
async fn pull_request_pages_are_offered_for_public_services_and_the_servers_of_connected_accounts() {
    let world = World::without_keyring().await;
    let service = providers::Server::new().service(&world, None);
    let custom = "https://enterprise.example:8443/team/repo.git";
    assert_eq!(
        service
            .pull_request_url("git@github.com:team/repo.git", "feature/a#b")
            .await
            .unwrap()
            .as_deref(),
        Some("https://github.com/team/repo/compare/feature%2Fa%23b?expand=1")
    );
    assert_eq!(service.pull_request_url(custom, "feature/a#b").await.unwrap(), None);
    let account = service
        .connect_token(
            1,
            connect_request(json!({
                "provider": "github-enterprise",
                "serverUrl": "https://enterprise.example:8443",
                "token": TOKEN,
                "remember": false,
            })),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .pull_request_url(custom, "feature/a#b")
            .await
            .unwrap()
            .as_deref(),
        Some("https://enterprise.example:8443/team/repo/compare/feature%2Fa%23b?expand=1")
    );
    for other in [
        "https://enterprise.example.evil.test/team/repo.git",
        "https://enterprise.example/team/repo.git",
        "http://enterprise.example:8443/team/repo.git",
    ] {
        assert_eq!(service.pull_request_url(other, "topic").await.unwrap(), None, "{other}");
    }
    service.disconnect(&account.id).await.unwrap();
    assert_eq!(service.pull_request_url(custom, "feature/a#b").await.unwrap(), None);

    // A store that cannot be read is reported, not guessed around.
    let world = World::new().await;
    std::fs::write(world.credentials_path(), "broken").unwrap();
    refused(
        world.service().pull_request_url(custom, "topic").await,
        ErrorCode::Unavailable,
        "left unchanged",
    );
}
