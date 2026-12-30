//! GitHub's device authorization and the renewal of the token pairs it grants.

use std::collections::HashMap;
use std::future::Future;

use super::providers::Server;
use super::*;
use crate::testing::contract::sample;

const EXPIRED: &str = "gho_expired_synthetic_token";
const PREVIOUS: &str = "ghr_previous_synthetic_token";
const RENEWED: &str = "gho_renewed_synthetic_token";
const RENEWED_REFRESH: &str = "ghr_renewed_synthetic_token";
const OTHER_EXPIRED: &str = "gho_other_expired_token";
const OTHER_PREVIOUS: &str = "ghr_other_previous_token";
const OTHER_RENEWED: &str = "gho_other_renewed_token";

fn device_code(device_code: &str, user_code: &str, expires_in: u32, interval: u32) -> Value {
    json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": "https://github.com/login/device",
        "expires_in": expires_in,
        "interval": interval,
    })
}

/// GitHub's answer that grants an expiring access token with its refresh token.
fn token_pair(access_token: &str, refresh_token: &str, expires_in: u32) -> Value {
    json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_in": expires_in,
        "refresh_token_expires_in": 15_897_600,
        "token_type": "bearer",
    })
}

fn renewed_pair() -> Value {
    token_pair(RENEWED, RENEWED_REFRESH, 28_800)
}

fn oauth_request(username: &str) -> HostingOAuthRequest {
    let request = HostingOAuthRequest {
        account_id: None,
        remember: false,
        username: username.to_owned(),
    };
    request.validate().unwrap();
    request
}

/// The fields of a form a request posted.
fn form(request: &HttpRequest) -> HashMap<String, String> {
    url::form_urlencoded::parse(request.body.as_deref().unwrap())
        .into_owned()
        .collect()
}

/// The device authorization of the registered application, at a GitHub that has one device code
/// to give.
struct Device {
    world: World,
    /// What github.com answers, in order.
    github: Arc<FakeHttp>,
    late: Arc<LateHttp>,
    service: Arc<HostingService>,
}

impl Device {
    async fn new() -> Self {
        let world = World::without_keyring().await;
        let github = Arc::new(FakeHttp::new());
        github.reply_json(200, device_code("private-device-code", "TEST-CODE", 900, 5));
        let late = LateHttp::new(github.clone());
        let service = Server::new().service(&world, Some(world.oauth(late.clone())));
        Self {
            world,
            github,
            late,
            service,
        }
    }

    /// Lets one polling interval pass.
    fn advance(&self) {
        self.world.clock.advance_ms(5000);
    }

    async fn accounts(&self) -> Vec<HostingAccount> {
        self.service.list().await.unwrap().accounts
    }
}

#[tokio::test]
async fn honors_polling_intervals_and_slow_down_verifies_the_username_and_keeps_oauth_credentials_out_of_results() {
    let d = Device::new().await;
    let state = d.service.begin_oauth(1, oauth_request("example")).await.unwrap();
    assert_eq!(state.user_code, "TEST-CODE");
    assert!(!serde_json::to_string(&state).unwrap().contains("private-device-code"));
    let first = &d.github.requests()[0];
    assert_eq!(first.url, "https://github.com/login/device/code");
    assert_eq!(form(first)["client_id"], "registered_public_client");
    assert_eq!(d.service.poll_oauth(1).await.unwrap().account, None);
    assert_eq!(d.github.request_count(), 1);
    d.advance();
    d.github.reply_json(200, json!({ "error": "slow_down" }));
    assert_eq!(
        d.service.poll_oauth(1).await.unwrap(),
        HostingOAuthResult {
            account: None,
            interval: 10
        }
    );
    d.advance();
    d.service.poll_oauth(1).await.unwrap();
    assert_eq!(d.github.request_count(), 2);
    d.advance();
    d.github.reply_json(
        200,
        json!({ "access_token": "gho_private_synthetic_token", "token_type": "bearer" }),
    );
    let result = d.service.poll_oauth(1).await.unwrap();
    let account = result.account.clone().unwrap();
    assert_eq!(account.provider, HostingProviderId::GitHub);
    assert_eq!(account.authentication, Some(HostingAuthentication::OAuth));
    assert_eq!(account.login, "example");
    assert!(!serde_json::to_string(&result).unwrap().contains("gho_private"));
    assert_eq!(
        d.service
            .git_credentials()
            .get(&context("github.com", "team/private.git", ""))
            .await
            .unwrap(),
        credential("example", "gho_private_synthetic_token")
    );
    refused(d.service.poll_oauth(1).await, ErrorCode::HostingAuth, "Start");
}

async fn reports_a_refusal_without_creating_an_account(error: &str, text: &str) {
    let d = Device::new().await;
    d.service.begin_oauth(1, oauth_request("")).await.unwrap();
    d.advance();
    d.github.reply_json(
        200,
        json!({ "error": error, "error_description": "private-device-code" }),
    );
    let failed = d.service.poll_oauth(1).await.unwrap_err();
    assert_eq!(failure(&failed).0, ErrorCode::HostingAuth);
    assert!(failure(&failed).1.contains(text), "{failed}");
    assert!(!shown(&failed).contains("private-device-code"));
    assert!(d.accounts().await.is_empty());
}

#[tokio::test]
async fn reports_access_denied_without_creating_an_account() {
    reports_a_refusal_without_creating_an_account("access_denied", "denied").await;
}

#[tokio::test]
async fn reports_expired_token_without_creating_an_account() {
    reports_a_refusal_without_creating_an_account("expired_token", "expired").await;
}

#[tokio::test]
async fn rejects_a_wrong_username_and_cancellation_including_a_late_device_code_response() {
    let d = Device::new().await;
    d.service.begin_oauth(1, oauth_request("someone-else")).await.unwrap();
    d.advance();
    d.github.reply_json(
        200,
        json!({ "access_token": "gho_synthetic_token", "token_type": "bearer" }),
    );
    let failed = d.service.poll_oauth(1).await.unwrap_err();
    assert_eq!(failure(&failed).0, ErrorCode::HostingAuth);
    assert!(failure(&failed).1.contains("different username"));
    assert!(!shown(&failed).contains("gho_synthetic_token"));
    assert!(d.accounts().await.is_empty());

    let mut held = d.late.hold_next();
    d.github
        .reply_json(200, device_code("late-secret", "LATE-CODE", 900, 5));
    let pending = tokio::spawn(d.service.begin_oauth(1, oauth_request("")));
    held.entered().await;
    d.service.cancel(1);
    held.release();
    refused(pending.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    refused(d.service.poll_oauth(1).await, ErrorCode::HostingAuth, "Start");
}

#[tokio::test]
async fn does_not_overwrite_a_credential_replaced_in_another_window_while_oauth_authorization_was_pending() {
    let d = Device::new().await;
    let connect = |request: Value| d.service.connect_token(2, connect_request(request));
    let account = connect(json!({ "provider": "github", "token": "first_synthetic_token", "remember": false }))
        .await
        .unwrap()
        .unwrap();
    d.service
        .begin_oauth(
            1,
            HostingOAuthRequest {
                account_id: Some(account.id.clone()),
                ..oauth_request("example")
            },
        )
        .await
        .unwrap();
    connect(json!({
        "accountId": account.id,
        "provider": "github",
        "token": "replacement_synthetic_token",
        "remember": false,
    }))
    .await
    .unwrap();
    d.advance();
    d.github.reply_json(
        200,
        json!({ "access_token": "late_oauth_synthetic_token", "token_type": "bearer" }),
    );
    let failed = d.service.poll_oauth(1).await.unwrap_err();
    assert_eq!(failure(&failed).0, ErrorCode::StaleSnapshot);
    assert!(failure(&failed).1.contains("account changed"));
    assert!(!shown(&failed).contains("late_oauth_synthetic_token"));
    assert_eq!(
        d.service
            .git_credentials()
            .get(&context("github.com", "team/private.git", ""))
            .await
            .unwrap(),
        credential("example", "replacement_synthetic_token")
    );
}

#[tokio::test]
async fn discards_an_access_token_returned_after_its_owner_cancelled_oauth() {
    let d = Device::new().await;
    d.service.begin_oauth(1, oauth_request("example")).await.unwrap();
    d.advance();
    let mut held = d.late.hold_next();
    d.github.reply_json(
        200,
        json!({ "access_token": "late_oauth_synthetic_token", "token_type": "bearer" }),
    );
    let pending = d.service.poll_oauth(1);
    let signal = held.entered().await;
    d.service.cancel(1);
    assert!(signal.is_cancelled());
    held.release();
    refused(pending.await, ErrorCode::Unavailable, "cancelled");
    assert!(d.accounts().await.is_empty());
    assert_eq!(
        d.service
            .git_credentials()
            .get(&context("github.com", "team/private.git", ""))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_window_checks_one_authorization_at_a_time_and_starts_one_at_a_time() {
    let d = Device::new().await;
    refused(
        d.service.poll_oauth(1).await,
        ErrorCode::HostingAuth,
        "Start GitHub OAuth again.",
    );
    d.service.begin_oauth(1, oauth_request("example")).await.unwrap();
    refused(
        d.service.begin_oauth(1, oauth_request("example")).await,
        ErrorCode::Unavailable,
        "Cancel the current request before starting OAuth.",
    );
    // Another window's authorization is its own: it has none.
    refused(
        d.service.poll_oauth(2).await,
        ErrorCode::HostingAuth,
        "Start GitHub OAuth again.",
    );
    d.advance();
    let mut held = d.late.hold_next();
    d.github.reply_json(200, json!({ "error": "authorization_pending" }));
    let first = d.service.poll_oauth(1);
    held.entered().await;
    refused(
        d.service.poll_oauth(1).await,
        ErrorCode::Unavailable,
        "GitHub authorization is already being checked.",
    );
    held.release();
    assert_eq!(
        first.await.unwrap(),
        HostingOAuthResult {
            account: None,
            interval: 5
        }
    );
    // The authorization is still the window's, and the device code never left the service.
    d.advance();
    d.github.reply_json(200, json!({ "error": "authorization_pending" }));
    let answer = d.service.poll_oauth(1).await.unwrap();
    assert!(!serde_json::to_string(&answer).unwrap().contains("private-device-code"));
    assert_eq!(form(&d.github.requests()[2])["device_code"], "private-device-code");
}

#[tokio::test]
async fn device_authorization_is_refused_without_a_registered_application_or_a_usable_keyring() {
    let world = World::without_keyring().await;
    let service = world.service();
    assert_eq!(service.list().await.unwrap().github_oauth_available, Some(false));
    refused(
        service.begin_oauth(1, oauth_request("")).await,
        ErrorCode::Unavailable,
        "registered",
    );
    // The window is free again after the refusal.
    let github = Arc::new(FakeHttp::new());
    let registered = Arc::new(HostingService::new(HostingServiceOptions {
        oauth: world.oauth(github.clone()),
        ..world.options()
    }));
    assert_eq!(registered.list().await.unwrap().github_oauth_available, Some(true));
    refused(
        registered
            .begin_oauth(
                1,
                HostingOAuthRequest {
                    remember: true,
                    ..oauth_request("")
                },
            )
            .await,
        ErrorCode::Unavailable,
        "Unlock a secure OS keyring or use this session only.",
    );
    assert_eq!(github.request_count(), 0);
}

/// A profile with a working keyring whose GitHub OAuth endpoints `github` answers.
struct Renewal {
    world: World,
    github: Arc<FakeHttp>,
    late: Arc<LateHttp>,
}

impl Renewal {
    async fn new() -> Self {
        let world = World::new().await;
        let github = Arc::new(FakeHttp::new());
        let late = LateHttp::new(github.clone());
        Self { world, github, late }
    }

    fn service(&self) -> Arc<HostingService> {
        Arc::new(HostingService::new(HostingServiceOptions {
            oauth: self.world.oauth(self.late.clone()),
            preferences: self.world.saved_preferences(),
            ..self.world.options()
        }))
    }

    /// A pair whose access token expires `expires_in_ms` from now.
    fn pair(&self, expires_in_ms: i64) -> String {
        self.pair_of(EXPIRED, PREVIOUS, expires_in_ms)
    }

    /// A pair of the registered application whose access token expires `expires_in_ms` from now.
    fn pair_of(&self, access_token: &str, refresh_token: &str, expires_in_ms: i64) -> String {
        let now = self.world.clock.now_ms();
        encode_oauth_tokens(&GitHubOAuthTokens {
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.to_owned(),
            expires_at: now + expires_in_ms,
            refresh_expires_at: now + 1_000_000,
            client_id: "registered_public_client".to_owned(),
        })
        .unwrap()
    }

    /// Starts a login from window 1 with the device authorization's `pair`: a new account, or
    /// with `account_id` a replacement of that account's credential.
    fn login(
        &self,
        service: &HostingService,
        pair: String,
        remember: bool,
        account_id: Option<&str>,
    ) -> impl Future<Output = Result<Option<HostingAccount>>> + Send + 'static {
        let login = HostingLogin {
            account_id: account_id.map(str::to_owned),
            remember,
            authentication: Some(HostingAuthentication::OAuth),
            ..HostingLogin::default()
        };
        service.login(1, login, move |_| async move { Ok(Some(pair)) })
    }

    /// Connects github-42 with a pair that expired a second ago.
    async fn connect_expired(&self, service: &HostingService, remember: bool) -> HostingAccount {
        self.login(service, self.pair(-1000), remember, None)
            .await
            .unwrap()
            .unwrap()
    }

    /// Connects github-43, the user `other`, saved, with a pair of its own that expired a second ago.
    async fn connect_other(&self, service: &HostingService) -> HostingAccount {
        self.world.provider.identity_once(Ok(identity("43", "other")));
        self.login(service, self.pair_of(OTHER_EXPIRED, OTHER_PREVIOUS, -1000), true, None)
            .await
            .unwrap()
            .unwrap()
    }

    /// Starts a Git credential request for the default account on a task of its own.
    fn read(&self, service: &HostingService) -> tokio::task::JoinHandle<Result<Option<Credential>>> {
        self.read_as(service, "")
    }

    /// Starts a Git credential request for a remote that names `username`, on a task of its own.
    fn read_as(&self, service: &HostingService, username: &str) -> tokio::task::JoinHandle<Result<Option<Credential>>> {
        let git = service.git_credentials();
        let asked = context("github.com", "example/project.git", username);
        tokio::spawn(async move { git.get(&asked).await })
    }

    /// Makes the credential file impossible to replace: a directory that is not empty takes its
    /// place. The file itself is set aside.
    fn block_store(&self) {
        let path = self.world.credentials_path();
        std::fs::rename(&path, self.aside()).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupied"), "x").unwrap();
    }

    /// Puts the credential file back as it was when it was blocked.
    fn unblock_store(&self) {
        let path = self.world.credentials_path();
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::rename(self.aside(), &path).unwrap();
    }

    fn aside(&self) -> PathBuf {
        self.world.directory.path().join("credentials.aside")
    }
}

/// Lets every task that can run without an answer from outside run.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn accepts_expiring_device_authorization_and_renews_its_saved_pair_through_the_complete_account_flow() {
    let r = Renewal::new().await;
    r.github
        .reply_json(200, device_code("private_device_code", "TEST-CODE", 600, 1))
        .reply_json(
            200,
            token_pair("gho_initial_synthetic_token", "ghr_initial_synthetic_token", 1),
        )
        .reply_json(200, renewed_pair());
    let service = r.service();
    let state = service
        .begin_oauth(
            1,
            HostingOAuthRequest {
                remember: true,
                ..oauth_request("example")
            },
        )
        .await
        .unwrap();
    assert_eq!((state.user_code.as_str(), state.interval), ("TEST-CODE", 1));
    r.world.clock.advance_ms(1000);
    let result = service.poll_oauth(1).await.unwrap();
    let account = result.account.clone().unwrap();
    assert_eq!(account.id, "github-42");
    assert_eq!(account.authentication, Some(HostingAuthentication::OAuth));
    assert_eq!(account.storage, HostingStorage::Keyring);
    assert!(!serde_json::to_string(&result).unwrap().contains("ghr_"));
    service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    assert_eq!(
        r.world.provider.repository_calls().last(),
        Some(&(RENEWED.to_owned(), 1))
    );
    assert!(form(&r.github.requests()[0])["scope"].contains("offline_access"));
    assert_eq!(r.github.request_count(), 3);
}

#[tokio::test]
async fn renews_expiring_device_oauth_once_for_concurrent_readers_and_retains_the_encrypted_token_pair_across_restart()
{
    let r = Renewal::new().await;
    r.github
        .respond_with(|_| Some(Ok(HttpResponse::new(200).with_json(&renewed_pair()))));
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    assert_eq!(r.world.provider.identity_calls().last().unwrap(), EXPIRED);
    let exact = context("github.com", "example/project.git", "example");
    let git = service.git_credentials();
    let (first, second) = tokio::join!(git.get(&exact), git.get(&exact));
    assert_eq!(first.unwrap(), credential("example", RENEWED));
    assert_eq!(second.unwrap(), credential("example", RENEWED));
    assert_eq!(r.github.request_count(), 1);
    let sent = form(&r.github.requests()[0]);
    assert_eq!(sent["grant_type"], "refresh_token");
    assert_eq!(sent["refresh_token"], PREVIOUS);
    assert!(!sent.contains_key("client_secret"));

    let restarted = r.service();
    assert_eq!(
        restarted.git_credentials().get(&exact).await.unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(r.github.request_count(), 1);
    assert!(!serde_json::to_string(&restarted.list().await.unwrap())
        .unwrap()
        .contains("ghr_"));
    assert!(!r.world.credentials_text().contains("ghr_"));
    assert_eq!(
        service.credential_management_url(&account.id).unwrap(),
        "https://github.com/settings/applications"
    );
}

#[tokio::test]
async fn cancels_an_in_flight_oauth_renewal_on_sign_out_and_refuses_its_late_token_pair() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let mut held = r.late.hold_next();
    r.github.reply_json(
        200,
        token_pair("gho_late_synthetic_token", "ghr_late_synthetic_token", 28_800),
    );
    let read = r.read(&service);
    let signal = held.entered().await;
    let disconnect = service.disconnect(&account.id);
    signal.cancelled().await;
    held.release();
    refused(read.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    disconnect.await.unwrap();
    assert!(service.list().await.unwrap().accounts.is_empty());
    assert!(!r.world.credentials_text().contains(&account.id));
}

#[tokio::test]
async fn everyone_who_needs_the_token_during_a_renewal_waits_for_the_one_renewal() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let mut held = r.late.hold_next();
    r.github.reply_json(200, renewed_pair());
    let readers: Vec<_> = (0..5).map(|_| r.read(&service)).collect();
    held.entered().await;
    let listing = tokio::spawn(service.list_repositories(1, repositories_request(&account.id, 1)));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // Nobody has an answer, nobody was given the token that is being replaced, and nothing was saved.
    assert!(readers.iter().all(|reader| !reader.is_finished()));
    assert!(!listing.is_finished());
    assert!(r.world.provider.repository_calls().is_empty());
    assert_eq!(r.world.credentials_text(), before);
    held.release();
    for reader in readers {
        assert_eq!(reader.await.unwrap().unwrap(), credential("example", RENEWED));
    }
    listing.await.unwrap().unwrap();
    assert_eq!(r.world.provider.repository_calls(), [(RENEWED.to_owned(), 1)]);
    assert_eq!(r.github.request_count(), 1);
    // The new pair replaced the old one in the store, sealed.
    let after = r.world.credentials_text();
    assert_ne!(after, before);
    for secret in [RENEWED, "ghr_renewed_synthetic_token", EXPIRED, PREVIOUS] {
        assert!(!after.contains(secret));
    }
    // The renewed token serves later requests without another exchange.
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn a_renewed_pair_that_cannot_be_saved_serves_every_reader_and_the_old_pair_is_never_offered_again() {
    let r = Renewal::new().await;
    r.github.reply_json(200, renewed_pair());
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    r.block_store();
    let readers: Vec<_> = (0..5).map(|_| r.read(&service)).collect();
    for reader in readers {
        assert_eq!(reader.await.unwrap().unwrap(), credential("example", RENEWED));
    }
    // Later readers and the provider get the new token too, without another exchange: the
    // refresh token GitHub has spent was sent once and is not sent again.
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    assert_eq!(r.world.provider.repository_calls(), [(RENEWED.to_owned(), 1)]);
    assert_eq!(r.github.request_count(), 1);
    // The account is the saved account it was, and its listing shows no secret.
    let listed = service.list().await.unwrap();
    assert_eq!(listed.accounts.len(), 1);
    assert_eq!(listed.accounts[0].storage, HostingStorage::Keyring);
    // It says that the renewed authorization is not saved.
    assert_eq!(listed.unsaved_account_ids, [account.id.as_str()]);
    let listed = sample("hostingAccountsSchema", &listed);
    let listed = serde_json::to_string(&listed).unwrap();
    assert!(!listed.contains("gho_") && !listed.contains("ghr_"));

    // When the new pair expires in its turn, its own refresh token is exchanged, and that
    // renewal, which can save, leaves the newest pair in the store.
    r.unblock_store();
    r.world.clock.advance_ms(28_800_000);
    r.github.reply_json(
        200,
        token_pair("gho_second_synthetic_token", "ghr_second_synthetic_token", 28_800),
    );
    let second = credential("example", "gho_second_synthetic_token");
    assert_eq!(r.read(&service).await.unwrap().unwrap(), second);
    let requests = r.github.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(form(&requests[0])["refresh_token"], PREVIOUS);
    assert_eq!(form(&requests[1])["refresh_token"], RENEWED_REFRESH);
    assert_eq!(r.read(&r.service()).await.unwrap().unwrap(), second);
    assert_eq!(r.github.request_count(), 2);
}

#[tokio::test]
async fn a_pair_that_could_not_be_saved_is_written_with_the_next_write_of_the_store() {
    let r = Renewal::new().await;
    r.github.reply_json(200, renewed_pair());
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let unsaved = async || service.list().await.unwrap().unsaved_account_ids;
    assert!(unsaved().await.is_empty());
    r.block_store();
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    r.unblock_store();
    assert_eq!(unsaved().await, [account.id.as_str()]);
    // Nothing wrote the store since: it still holds the pair GitHub has spent.
    assert_eq!(r.world.credentials_text(), before);
    // A write of the store for any reason takes the waiting pair along, sealed.
    service.use_for_git(&account.id).await.unwrap();
    assert!(unsaved().await.is_empty());
    let after = r.world.credentials_text();
    assert_ne!(after, before);
    for secret in [RENEWED, RENEWED_REFRESH, EXPIRED, PREVIOUS] {
        assert!(!after.contains(secret));
    }
    // It is written once: a further write changes nothing.
    service.use_for_git(&account.id).await.unwrap();
    assert_eq!(r.world.credentials_text(), after);
    // The next start has the new pair and exchanges nothing.
    assert_eq!(
        r.read(&r.service()).await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn shutting_down_writes_a_pair_that_could_not_be_saved_before() {
    let r = Renewal::new().await;
    r.github.reply_json(200, renewed_pair());
    let service = r.service();
    r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    r.block_store();
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    r.unblock_store();
    service.shutdown().await;
    assert_ne!(r.world.credentials_text(), before);
    assert_eq!(
        r.read(&r.service()).await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn a_pair_that_is_never_saved_costs_a_new_authorization_at_the_next_start_and_nothing_before() {
    let r = Renewal::new().await;
    r.github
        .reply_json(200, renewed_pair())
        .reply_json(200, json!({ "error": "bad_refresh_token" }));
    let service = r.service();
    r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    r.block_store();
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    // The store stays out of reach until the application has quit.
    service.shutdown().await;
    r.unblock_store();
    assert_eq!(r.world.credentials_text(), before);
    let failed = r.read(&r.service()).await.unwrap().unwrap_err();
    assert_eq!(
        failure(&failed),
        (
            ErrorCode::HostingAuth,
            "GitHub authorization was revoked or expired. Reauthorize this account.".to_owned()
        )
    );
    assert!(!shown(&failed).contains("gho_") && !shown(&failed).contains("ghr_"));
    assert_eq!(r.github.request_count(), 2);
}

#[tokio::test]
async fn a_renewed_pair_is_used_while_the_keyring_is_locked_and_saved_once_it_opens() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let mut exchange = r.late.hold_next();
    r.github.reply_json(200, renewed_pair());
    let read = r.read(&service);
    exchange.entered().await;
    // The keyring locks while GitHub answers: the new pair cannot be sealed.
    r.world.keyring.lock(true);
    exchange.release();
    assert_eq!(read.await.unwrap().unwrap(), credential("example", RENEWED));
    // The pair is in memory, so readers need no keyring, and the store keeps the account's record.
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.world.credentials_text(), before);
    // A write of the store while the keyring is still locked keeps both.
    service.use_for_git(&account.id).await.unwrap();
    assert_eq!(r.world.credentials_text(), before);
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(service.list().await.unwrap().accounts.len(), 1);

    r.world.keyring.lock(false);
    service.shutdown().await;
    let after = r.world.credentials_text();
    assert_ne!(after, before);
    for secret in [RENEWED, RENEWED_REFRESH, EXPIRED, PREVIOUS] {
        assert!(!after.contains(secret));
    }
    assert_eq!(
        r.read(&r.service()).await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn quitting_during_the_exchange_lets_the_renewal_finish_and_save_its_pair() {
    let r = Renewal::new().await;
    let service = r.service();
    r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let mut exchange = r.late.hold_next();
    r.github.reply_json(200, renewed_pair());
    let read = r.read(&service);
    let signal = exchange.entered().await;
    let quitting = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    settle().await;
    // The refresh token is with GitHub: the exchange is not cancelled and quitting waits for it.
    assert!(!signal.is_cancelled());
    assert!(!quitting.is_finished());
    assert_eq!(r.world.credentials_text(), before);
    exchange.release();
    assert_eq!(read.await.unwrap().unwrap(), credential("example", RENEWED));
    quitting.await.unwrap();
    let after = r.world.credentials_text();
    assert_ne!(after, before);
    assert!(!after.contains(RENEWED) && !after.contains(RENEWED_REFRESH));
    // Nothing starts in a service that was shut down.
    refused(
        service.use_for_git("github-42").await,
        ErrorCode::Unavailable,
        "cancelled",
    );
    // The next start has the new pair and exchanges nothing.
    assert_eq!(
        r.read(&r.service()).await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(r.github.request_count(), 1);
}

/// Five seconds are not enough for every exchange. Without a window nobody waits for the
/// application to disappear, so it takes the time to keep the account authorized.
#[tokio::test(start_paused = true)]
async fn quitting_waits_longer_for_the_exchange_once_every_window_is_closed() {
    for window_open in [false, true] {
        let r = Renewal::new().await;
        let service = r.service();
        r.connect_expired(&service, true).await;
        service.attach_owner(1);
        if !window_open {
            service.dispose_owner(1);
        }
        let mut exchange = r.late.hold_next();
        r.github.reply_json(200, renewed_pair()).reply_json(200, renewed_pair());
        let read = r.read(&service);
        exchange.entered().await;
        let quitting = tokio::spawn({
            let service = service.clone();
            async move { service.shutdown().await }
        });
        advance(8_000).await;
        assert_eq!(quitting.is_finished(), window_open);
        exchange.release();
        quitting.await.unwrap();
        let renewed = read.await.unwrap();
        assert_eq!(renewed.is_ok(), !window_open);
        if !window_open {
            // The next start has the new pair and exchanges nothing.
            let next = r.read(&r.service()).await.unwrap().unwrap();
            assert_eq!(next, credential("example", RENEWED));
            assert_eq!(r.github.request_count(), 1);
        }
    }
}

/// Other work gets no more time than before.
#[tokio::test(start_paused = true)]
async fn quitting_does_not_wait_longer_for_anything_else() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    let mut held = world.provider.activity_held(Ok(page_of(Vec::new(), 1, None)));
    service.attach_owner(1);
    let preference = HostingNotificationPreference {
        account_id: account.id.clone(),
        enabled: true,
    };
    service.set_notifications(preference).await.unwrap();
    // The check began for a window that is closed by now, and its server does not answer.
    held.entered().await;
    service.dispose_owner(1);
    let quitting = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    advance(5_100).await;
    assert!(quitting.is_finished());
    held.release();
}

#[tokio::test]
async fn quitting_before_the_exchange_cancels_the_renewal_and_spends_nothing() {
    let r = Renewal::new().await;
    let service = r.service();
    r.connect_expired(&service, true).await;
    r.connect_other(&service).await;
    // The other account's renewal is talking to GitHub, so the first account's waits its turn.
    let mut exchange = r.late.hold_next();
    r.github
        .reply_json(200, token_pair(OTHER_RENEWED, "ghr_other_renewed_token", 28_800));
    let other = r.read_as(&service, "other");
    exchange.entered().await;
    let first = r.read_as(&service, "example");
    settle().await;
    let quitting = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    settle().await;
    assert!(!quitting.is_finished());
    exchange.release();
    assert_eq!(other.await.unwrap().unwrap(), credential("other", OTHER_RENEWED));
    refused(first.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    quitting.await.unwrap();
    // One refresh token went to GitHub: the one of the renewal that was under way.
    let requests = r.github.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(form(&requests[0])["refresh_token"], OTHER_PREVIOUS);

    // The next start exchanges the first account's refresh token, which is still good, and finds
    // the other account's new pair in the store.
    r.github.reply_json(200, renewed_pair());
    let restarted = r.service();
    assert_eq!(
        r.read_as(&restarted, "example").await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    assert_eq!(
        r.read_as(&restarted, "other").await.unwrap().unwrap(),
        credential("other", OTHER_RENEWED)
    );
    let requests = r.github.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(form(&requests[1])["refresh_token"], PREVIOUS);
}

#[tokio::test]
async fn disposing_without_shutting_down_cancels_a_renewal_and_discards_its_late_pair() {
    let r = Renewal::new().await;
    let service = r.service();
    r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let mut held = r.late.hold_next();
    r.github
        .reply_json(
            200,
            token_pair("gho_late_synthetic_token", "ghr_late_synthetic_token", 28_800),
        )
        .reply_json(200, renewed_pair());
    let read = r.read(&service);
    let signal = held.entered().await;
    // `dispose` waits for nothing, so it cannot keep a pair that is still on its way.
    service.dispose();
    assert!(signal.is_cancelled());
    held.release();
    refused(read.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    service.shutdown().await;
    assert_eq!(r.world.credentials_text(), before);
    // No renewal starts in a service that was disposed.
    refused(r.read(&service).await.unwrap(), ErrorCode::Unavailable, "cancelled");
    assert_eq!(r.github.request_count(), 1);

    // The next start finds the saved pair as it was and exchanges the same refresh token.
    let restarted = r.service();
    assert_eq!(
        r.read(&restarted).await.unwrap().unwrap(),
        credential("example", RENEWED)
    );
    let requests = r.github.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(form(&requests[1])["refresh_token"], PREVIOUS);
    assert_ne!(r.world.credentials_text(), before);
}

#[tokio::test]
async fn a_pair_that_arrives_after_sign_out_is_discarded_and_not_written() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    // A second saved account keeps the credential file in use.
    let other = r.connect_other(&service).await;
    let mut held = r.late.hold_next();
    r.github.reply_json(
        200,
        token_pair("gho_late_synthetic_token", "ghr_late_synthetic_token", 28_800),
    );
    let read = r.read_as(&service, "example");
    let signal = held.entered().await;
    let disconnect = service.disconnect(&account.id);
    signal.cancelled().await;
    held.release();
    refused(read.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    disconnect.await.unwrap();
    // The account is gone and the pair that arrived for it belongs to nobody.
    let listed = service.list().await.unwrap().accounts;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, other.id);
    refused(
        r.read_as(&service, "example").await.unwrap(),
        ErrorCode::HostingAuth,
        "No matching hosting account.",
    );
    let written = r.world.credentials_text();
    assert!(!written.contains(&account.id) && written.contains(&other.id));
    // Quitting has nothing to write for it either.
    service.shutdown().await;
    assert_eq!(r.world.credentials_text(), written);
    assert_eq!(r.github.request_count(), 1);
    let restarted = r.service().list().await.unwrap().accounts;
    assert_eq!(restarted.len(), 1);
    assert_eq!(restarted[0].id, other.id);
}

#[tokio::test]
async fn a_reader_that_unsealed_the_old_pair_while_it_was_renewed_reads_the_account_again() {
    let r = Renewal::new().await;
    let service = r.service();
    r.connect_expired(&service, true).await;
    let mut exchange = r.late.hold_next();
    r.github.reply_json(200, renewed_pair());
    let first = r.read(&service);
    exchange.entered().await;
    // A second reader is unsealing the pair that is being replaced.
    let mut unsealing = r.world.keyring.hold_next_unseal();
    let second = r.read(&service);
    unsealing.entered().await;
    exchange.release();
    assert_eq!(first.await.unwrap().unwrap(), credential("example", RENEWED));
    unsealing.release();
    // It does not exchange the refresh token it unsealed, which is spent: it reads the new pair.
    assert_eq!(second.await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn a_renewal_for_a_credential_that_was_replaced_meanwhile_is_refused() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let mut unsealing = r.world.keyring.hold_next_unseal();
    let read = r.read(&service);
    unsealing.entered().await;
    // The account's credential is replaced while the reader unseals the old one.
    let replacement = r.pair_of(
        "gho_replacement_synthetic_token",
        "ghr_replacement_synthetic_token",
        28_800_000,
    );
    r.login(&service, replacement, true, Some(&account.id))
        .await
        .unwrap()
        .unwrap();
    unsealing.release();
    refused(
        read.await.unwrap(),
        ErrorCode::HostingAuth,
        "The account changed. Try again with its current authorization.",
    );
    // Nothing was exchanged for the credential that is gone, and the new one serves.
    assert_eq!(r.github.request_count(), 0);
    assert_eq!(
        r.read(&service).await.unwrap().unwrap(),
        credential("example", "gho_replacement_synthetic_token")
    );
}

#[tokio::test]
async fn a_reader_of_a_replaced_credential_does_not_join_the_cancelled_renewal_of_the_old_one() {
    let r = Renewal::new().await;
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    r.connect_other(&service).await;
    // A replacement of the first account's credential is sealing its pair, which is about to
    // expire as well: it has the turn.
    let mut sealing = r.world.keyring.hold_next_seal();
    let replacement = r.pair_of("gho_replacement_expired_token", "ghr_replacement_previous_token", -1000);
    let replacing = tokio::spawn(r.login(&service, replacement, true, Some(&account.id)));
    sealing.entered().await;
    // Behind it wait the other account's renewal and then the renewal of the credential that
    // is being replaced.
    let mut exchange = r.late.hold_next();
    r.github
        .reply_json(200, token_pair(OTHER_RENEWED, "ghr_other_renewed_token", 28_800))
        .reply_json(
            200,
            token_pair("gho_replacement_renewed_token", "ghr_replacement_renewed_token", 28_800),
        );
    let other = r.read_as(&service, "other");
    settle().await;
    let stale = r.read_as(&service, "example");
    settle().await;
    // The replacement completes and cancels the old credential's renewal, which still waits
    // behind the other account's exchange.
    sealing.release();
    replacing.await.unwrap().unwrap().unwrap();
    exchange.entered().await;
    let fresh = r.read_as(&service, "example");
    settle().await;
    exchange.release();
    assert_eq!(other.await.unwrap().unwrap(), credential("other", OTHER_RENEWED));
    refused(stale.await.unwrap(), ErrorCode::Unavailable, "cancelled");
    // The reader of the new credential got a renewal of its own.
    assert_eq!(
        fresh.await.unwrap().unwrap(),
        credential("example", "gho_replacement_renewed_token")
    );
    let requests = r.github.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(form(&requests[0])["refresh_token"], OTHER_PREVIOUS);
    assert_eq!(form(&requests[1])["refresh_token"], "ghr_replacement_previous_token");
}

#[tokio::test]
async fn a_session_only_oauth_account_is_renewed_in_memory_and_never_written() {
    let r = Renewal::new().await;
    r.github.reply_json(200, renewed_pair());
    let service = r.service();
    let account = r.connect_expired(&service, false).await;
    assert_eq!(account.storage, HostingStorage::Session);
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.github.request_count(), 1);
    assert!(!r.world.credentials_path().exists());
    assert!(r.service().list().await.unwrap().accounts.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_token_is_renewed_only_within_a_minute_of_its_expiry() {
    let r = Renewal::new().await;
    r.github.reply_json(200, renewed_pair());
    let service = r.service();
    let pair = r.pair(61_000);
    let login = HostingLogin {
        remember: true,
        authentication: Some(HostingAuthentication::OAuth),
        ..HostingLogin::default()
    };
    service
        .login(1, login, move |_| async move { Ok(Some(pair)) })
        .await
        .unwrap();
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", EXPIRED));
    assert_eq!(r.github.request_count(), 0);
    r.world.clock.advance_ms(1000);
    assert_eq!(r.read(&service).await.unwrap().unwrap(), credential("example", RENEWED));
    assert_eq!(r.github.request_count(), 1);
}

#[tokio::test]
async fn a_renewal_github_refuses_reports_no_secret_and_keeps_the_account() {
    let r = Renewal::new().await;
    r.github.reply_json(
        200,
        json!({ "error": "bad_refresh_token", "error_description": PREVIOUS }),
    );
    let service = r.service();
    let account = r.connect_expired(&service, true).await;
    let before = r.world.credentials_text();
    let failed = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap_err();
    assert_eq!(failure(&failed).0, ErrorCode::HostingAuth);
    assert!(failure(&failed).1.contains("Reauthorize"));
    assert!(!shown(&failed).contains(PREVIOUS) && !shown(&failed).contains(EXPIRED));
    assert!(r.world.provider.repository_calls().is_empty());
    assert_eq!(service.list().await.unwrap().accounts.len(), 1);
    assert_eq!(r.world.credentials_text(), before);
}
