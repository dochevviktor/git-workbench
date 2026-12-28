use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use serde_json::json;
use time::OffsetDateTime;

use super::*;
use crate::http::{HttpError, HttpMethod, HttpResponse};
use crate::testing::FakeHttp;

const CLIENT: &str = "registered_public_client";
const TOKEN: &str = "synthetic-personal-token-p11";

/// Prepares the answer a test case is about.
type Script = Box<dyn Fn(&FakeHttp)>;

fn cancel() -> CancellationToken {
    CancellationToken::new()
}

fn failure(error: &Error) -> (ErrorCode, String) {
    let expected = error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected error, not {error:?}"));
    (expected.code, expected.message.clone())
}

fn printed(error: &Error) -> String {
    format!("{error} {error:?}")
}

/// A client whose clock the test advances by hand, with the device-code answer already queued.
struct Fixture {
    oauth: GitHubOAuth,
    http: Arc<FakeHttp>,
    now: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self::without_device_code();
        fixture.http.reply_json(
            200,
            json!({
                "device_code": "private-device-code",
                "user_code": "TEST-CODE",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900,
                "interval": 5,
            }),
        );
        fixture
    }

    fn without_device_code() -> Self {
        let now = Arc::new(AtomicI64::new(100_000));
        let source = now.clone();
        let clock: Clock = Arc::new(move || {
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(source.load(Ordering::Relaxed)) * 1_000_000)
                .expect("a representable time")
        });
        let http = Arc::new(FakeHttp::new());
        let oauth = GitHubOAuth::new(CLIENT, http.clone()).with_clock(clock);
        Self { oauth, http, now }
    }

    fn advance(&self, seconds: i64) {
        self.now.fetch_add(seconds * 1000, Ordering::Relaxed);
    }

    fn now(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }

    fn form(&self, index: usize) -> Vec<(String, String)> {
        let request = &self.http.requests()[index];
        url::form_urlencoded::parse(request.body.as_deref().unwrap_or_default())
            .into_owned()
            .collect()
    }

    fn tokens(&self, expires_in: i64, refresh_expires_in: i64) -> GitHubOAuthTokens {
        GitHubOAuthTokens {
            access_token: "gho_expired_synthetic_token".to_owned(),
            refresh_token: "ghr_previous_synthetic_token".to_owned(),
            expires_at: self.now() + expires_in,
            refresh_expires_at: self.now() + refresh_expires_in,
            client_id: CLIENT.to_owned(),
        }
    }
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

#[tokio::test]
async fn honors_polling_intervals_and_slow_down_and_keeps_the_device_code_out_of_what_it_prints() {
    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    assert_eq!(
        state,
        GitHubDeviceAuthorization {
            device_code: "private-device-code".to_owned(),
            user_code: "TEST-CODE".to_owned(),
            expires_at: 1_000_000,
            interval: 5,
            next_poll_at: 105_000,
        }
    );
    assert!(!format!("{state:?}").contains("private-device-code"));
    let sent = o.http.requests();
    assert_eq!(sent[0].url, "https://github.com/login/device/code");
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(
        String::from_utf8(sent[0].body.clone().unwrap()).unwrap(),
        "client_id=registered_public_client&scope=repo+read%3Auser+notifications+offline_access"
    );
    assert_eq!(sent[0].header_value("Accept"), Some("application/json"));
    assert_eq!(
        sent[0].header_value("Content-Type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(sent[0].header_value("User-Agent"), Some("Git-Workbench"));
    assert_eq!(sent[0].headers.len(), 3);
    assert_eq!(sent[0].timeout, std::time::Duration::from_secs(10));
    assert_eq!(sent[0].max_body_bytes, 16_384);
    assert_eq!(sent[0].max_error_body_bytes, 0);
    assert!(sent[0].cancel.is_some());

    // Too early: nothing is asked.
    assert_eq!(o.oauth.poll(&mut state, &cancel()).await.unwrap(), None);
    assert_eq!(o.http.request_count(), 1);
    o.advance(5);
    o.http.reply_json(200, json!({ "error": "slow_down" }));
    assert_eq!(o.oauth.poll(&mut state, &cancel()).await.unwrap(), None);
    assert_eq!((state.interval, state.next_poll_at), (10, o.now() + 10_000));
    // Five seconds are no longer enough.
    o.advance(5);
    assert_eq!(o.oauth.poll(&mut state, &cancel()).await.unwrap(), None);
    assert_eq!(o.http.request_count(), 2);
    o.advance(5);
    o.http.reply_json(200, json!({ "error": "authorization_pending" }));
    assert_eq!(o.oauth.poll(&mut state, &cancel()).await.unwrap(), None);
    assert_eq!((state.interval, state.next_poll_at), (10, o.now() + 10_000));
    o.advance(10);
    o.http.reply_json(
        200,
        json!({ "access_token": "gho_private_synthetic_token", "token_type": "bearer" }),
    );
    let grant = o.oauth.poll(&mut state, &cancel()).await.unwrap().expect("a grant");
    assert_eq!(grant, GitHubOAuthGrant::Token("gho_private_synthetic_token".to_owned()));
    assert_eq!(grant.access_token(), "gho_private_synthetic_token");
    assert!(!format!("{grant:?}").contains("gho_private"));
    assert_eq!(o.http.request_count(), 4);
    for index in 1..4 {
        assert_eq!(
            o.http.requests()[index].url,
            "https://github.com/login/oauth/access_token"
        );
        assert_eq!(
            o.form(index),
            [
                pair("client_id", CLIENT),
                pair("device_code", "private-device-code"),
                pair("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ]
        );
    }
}

#[tokio::test]
async fn slow_down_never_raises_the_interval_past_a_minute() {
    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    state.interval = 58;
    o.advance(5);
    o.http.reply_json(200, json!({ "error": "slow_down", "interval": 120 }));
    assert_eq!(o.oauth.poll(&mut state, &cancel()).await.unwrap(), None);
    assert_eq!((state.interval, state.next_poll_at), (60, o.now() + 60_000));
}

#[tokio::test]
async fn reports_a_denied_or_expired_authorization() {
    for (error, message) in [
        (
            "access_denied",
            "GitHub authorization was denied. Start OAuth again when ready.",
        ),
        (
            "expired_token",
            "GitHub authorization expired or failed. Start OAuth again.",
        ),
        (
            "incorrect_device_code",
            "GitHub authorization expired or failed. Start OAuth again.",
        ),
    ] {
        let o = Fixture::new();
        let mut state = o.oauth.begin(&cancel()).await.unwrap();
        o.advance(5);
        o.http.reply_json(
            200,
            json!({ "error": error, "error_description": "private-device-code" }),
        );
        let failed = o.oauth.poll(&mut state, &cancel()).await.unwrap_err();
        assert_eq!(failure(&failed), (ErrorCode::HostingAuth, message.to_owned()));
        assert!(!printed(&failed).contains("private-device-code"));
    }
}

#[tokio::test]
async fn reports_missing_registration_and_local_expiry_without_issuing_extra_requests() {
    let http = Arc::new(FakeHttp::new());
    let missing = GitHubOAuth::new("", http.clone());
    assert!(!missing.available());
    let error = missing.begin(&cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "GitHub OAuth requires a registered Git Workbench OAuth app. Configure GIT_WORKBENCH_GITHUB_CLIENT_ID and enable device flow, or use a personal access token."
                .to_owned()
        )
    );
    assert_eq!(http.request_count(), 0);
    for (client, available) in [
        ("abcd", false),
        ("abcde", true),
        ("Iv1.0123_abc-DEF", true),
        ("client id", false),
        ("client/id", false),
        ("clïent", false),
    ] {
        assert_eq!(
            GitHubOAuth::new(client, http.clone()).available(),
            available,
            "{client}"
        );
    }
    assert!(GitHubOAuth::new("c".repeat(100), http.clone()).available());
    assert!(!GitHubOAuth::new("c".repeat(101), http.clone()).available());

    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    o.advance(901);
    let error = o.oauth.poll(&mut state, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::HostingAuth,
            "GitHub authorization expired. Start OAuth again.".to_owned()
        )
    );
    assert_eq!(o.http.request_count(), 1);
    // The deadline itself is already too late.
    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    o.advance(900);
    assert!(o.oauth.poll(&mut state, &cancel()).await.is_err());
    assert_eq!(o.http.request_count(), 1);
}

#[tokio::test]
async fn refuses_a_device_code_answer_that_breaks_the_documented_shape() {
    let valid = json!({
        "device_code": "private-device-code",
        "user_code": "TEST-CODE",
        "verification_uri": "https://github.com/login/device",
        "expires_in": 900,
        "interval": 5,
    });
    let change = |key: &str, value: serde_json::Value| {
        let mut changed = valid.clone();
        changed[key] = value;
        changed
    };
    for body in [
        // The user is only ever sent to the known verification page.
        change("verification_uri", json!("https://evil.example/login/device")),
        change("verification_uri", json!("https://github.com/login/device/")),
        change("device_code", json!("")),
        change("device_code", json!("d".repeat(1025))),
        change("device_code", json!(7)),
        change("user_code", json!("abc-def")),
        change("user_code", json!("ABC")),
        change("user_code", json!("A".repeat(33))),
        change("user_code", json!("TEST CODE")),
        change("expires_in", json!(0)),
        change("expires_in", json!(1801)),
        change("expires_in", json!(1.5)),
        change("expires_in", json!("900")),
        change("interval", json!(0)),
        change("interval", json!(61)),
        change("interval", json!(null)),
        json!({ "error": "device_flow_disabled" }),
        json!([]),
    ] {
        let o = Fixture::without_device_code();
        o.http.reply_json(200, body.clone());
        let error = o.oauth.begin(&cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::HostingAuth,
                "GitHub could not start OAuth. Check the registered client ID and enable device flow.".to_owned()
            ),
            "{body}"
        );
        assert!(!printed(&error).contains("private-device-code"));
    }
    // The bounds themselves, and fields this client does not use, are accepted.
    let o = Fixture::without_device_code();
    let mut widest = valid.clone();
    widest["device_code"] = json!("d".repeat(1024));
    widest["user_code"] = json!("A1-B");
    widest["expires_in"] = json!(1800);
    widest["interval"] = json!(60);
    widest["verification_uri_complete"] = json!("https://evil.example/");
    o.http.reply_json(200, widest);
    let state = o.oauth.begin(&cancel()).await.unwrap();
    assert_eq!(
        (state.interval, state.expires_at, state.next_poll_at),
        (60, o.now() + 1_800_000, o.now() + 60_000)
    );
}

#[tokio::test]
async fn accepts_an_expiring_device_authorization_and_renews_its_pair() {
    let o = Fixture::without_device_code();
    o.http.reply_json(
        200,
        json!({
            "device_code": "private_device_code",
            "user_code": "TEST-CODE",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 600,
            "interval": 1,
        }),
    );
    o.http.reply_json(
        200,
        json!({
            "access_token": "gho_initial_synthetic_token",
            "refresh_token": "ghr_initial_synthetic_token",
            "expires_in": 1,
            "refresh_token_expires_in": 15_897_600,
            "token_type": "bearer",
        }),
    );
    o.http.reply_json(
        200,
        json!({
            "access_token": "gho_renewed_synthetic_token",
            "refresh_token": "ghr_renewed_synthetic_token",
            "expires_in": 28_800,
            "refresh_token_expires_in": 15_897_600,
            "token_type": "Bearer",
        }),
    );
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    assert_eq!((state.user_code.as_str(), state.interval), ("TEST-CODE", 1));
    o.advance(1);
    let granted_at = o.now();
    let grant = o.oauth.poll(&mut state, &cancel()).await.unwrap().expect("a grant");
    let GitHubOAuthGrant::Expiring(tokens) = grant.clone() else {
        panic!("an expiring grant, not {grant:?}");
    };
    assert_eq!(
        tokens,
        GitHubOAuthTokens {
            access_token: "gho_initial_synthetic_token".to_owned(),
            refresh_token: "ghr_initial_synthetic_token".to_owned(),
            expires_at: granted_at + 1000,
            refresh_expires_at: granted_at + 15_897_600_000,
            client_id: CLIENT.to_owned(),
        }
    );
    assert_eq!(grant.access_token(), "gho_initial_synthetic_token");
    let shown = format!("{grant:?} {tokens:?}");
    assert!(!shown.contains("gho_") && !shown.contains("ghr_"), "{shown}");

    o.advance(2);
    let renewed = o.oauth.refresh(&tokens, &cancel()).await.unwrap();
    assert_eq!(
        renewed,
        GitHubOAuthTokens {
            access_token: "gho_renewed_synthetic_token".to_owned(),
            refresh_token: "ghr_renewed_synthetic_token".to_owned(),
            expires_at: o.now() + 28_800_000,
            refresh_expires_at: o.now() + 15_897_600_000,
            client_id: CLIENT.to_owned(),
        }
    );
    assert!(o
        .form(0)
        .contains(&pair("scope", "repo read:user notifications offline_access")));
    assert_eq!(o.http.request_count(), 3);
    // The renewal names the public client and the refresh token, and no client secret.
    assert_eq!(o.http.requests()[2].url, "https://github.com/login/oauth/access_token");
    assert_eq!(
        o.form(2),
        [
            pair("client_id", CLIENT),
            pair("grant_type", "refresh_token"),
            pair("refresh_token", "ghr_initial_synthetic_token"),
        ]
    );
}

#[tokio::test]
async fn refuses_incomplete_or_malformed_token_answers() {
    let poll = |body: serde_json::Value| async move {
        let o = Fixture::new();
        let mut state = o.oauth.begin(&cancel()).await.unwrap();
        o.advance(5);
        o.http.reply_json(200, body);
        o.oauth.poll(&mut state, &cancel()).await
    };
    let invalid = "GitHub returned an invalid authorization response. Start OAuth again.";
    let failed = "GitHub authorization expired or failed. Start OAuth again.";
    let incomplete = "GitHub returned an incomplete expiring credential. Reauthorize this account.";
    let full = json!({
        "access_token": "gho_initial_synthetic_token",
        "refresh_token": "ghr_initial_synthetic_token",
        "expires_in": 28_800,
        "refresh_token_expires_in": 15_897_600,
        "token_type": "bearer",
    });
    let without = |key: &str| {
        let mut changed = full.clone();
        changed.as_object_mut().unwrap().remove(key);
        changed
    };
    let change = |key: &str, value: serde_json::Value| {
        let mut changed = full.clone();
        changed[key] = value;
        changed
    };
    for (body, message) in [
        (json!({}), failed),
        (json!({ "token_type": "bearer" }), failed),
        (json!({ "access_token": "gho_initial_synthetic_token" }), failed),
        (
            json!({ "access_token": "gho_initial_synthetic_token", "token_type": "mac" }),
            failed,
        ),
        (
            json!({ "access_token": "gho_initial_synthetic_token", "token_type": "bearer", "error": "unsupported_grant_type" }),
            failed,
        ),
        // Part of an expiring credential is not a credential.
        (without("refresh_token"), incomplete),
        (without("expires_in"), incomplete),
        (without("refresh_token_expires_in"), incomplete),
        // Values outside the documented bounds.
        (change("access_token", json!("short")), invalid),
        (change("access_token", json!("gho_with space_token")), invalid),
        (change("access_token", json!("gho_tökén_synthetic")), invalid),
        (change("access_token", json!("t".repeat(4097))), invalid),
        (change("access_token", json!(null)), invalid),
        (change("refresh_token", json!("line\nbreak_token")), invalid),
        (change("expires_in", json!(0)), invalid),
        (change("expires_in", json!(31_536_001)), invalid),
        (change("expires_in", json!("28800")), invalid),
        (change("refresh_token_expires_in", json!(63_072_001)), invalid),
        (change("token_type", json!(7)), invalid),
        (change("error", json!(404)), invalid),
        (json!("gho_initial_synthetic_token"), invalid),
    ] {
        let error = poll(body.clone()).await.unwrap_err();
        assert_eq!(failure(&error), (ErrorCode::HostingAuth, message.to_owned()), "{body}");
        assert!(!printed(&error).contains("synthetic"));
    }
    // An empty error is no error, and the longest lifetimes are accepted.
    let mut longest = change("error", json!(""));
    longest["expires_in"] = json!(31_536_000);
    longest["refresh_token_expires_in"] = json!(63_072_000);
    longest["access_token"] = json!("t".repeat(4096));
    assert!(matches!(
        poll(longest).await.unwrap(),
        Some(GitHubOAuthGrant::Expiring(_))
    ));
}

#[tokio::test]
async fn reports_a_failed_oauth_renewal_with_no_secret_bearing_response() {
    for variant in ["revoked", "expired", "different-client", "malformed"] {
        let o = Fixture::without_device_code();
        o.http.respond_with(move |_| {
            Some(Ok(HttpResponse::new(200).with_json(&if variant == "malformed" {
                json!({ "access_token": TOKEN, "token_type": "bearer" })
            } else {
                json!({ "error": "bad_refresh_token", "description": TOKEN })
            })))
        });
        let mut tokens = o.tokens(-1000, if variant == "expired" { -1000 } else { 10_000 });
        tokens.access_token = TOKEN.to_owned();
        tokens.refresh_token = "ghr_synthetic_refresh_token".to_owned();
        if variant == "different-client" {
            tokens.client_id = "different_public_client".to_owned();
        }
        let error = o.oauth.refresh(&tokens, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error).0, ErrorCode::HostingAuth, "{variant}");
        assert!(!printed(&error).contains(TOKEN), "{variant}");
        assert!(!printed(&error).contains("ghr_"), "{variant}");
        let message = match variant {
            "revoked" => "GitHub authorization was revoked or expired. Reauthorize this account.",
            "expired" => "GitHub authorization expired. Reauthorize this account.",
            "different-client" => "The OAuth app changed. Reauthorize this account with this installation.",
            _ => "GitHub returned an incomplete renewed credential. Reauthorize this account.",
        };
        assert_eq!(failure(&error).1, message);
        if variant == "expired" || variant == "different-client" {
            assert_eq!(o.http.request_count(), 0, "{variant}");
        }
    }
}

#[tokio::test]
async fn a_renewal_is_refused_at_its_deadline_and_by_an_unregistered_installation() {
    let o = Fixture::without_device_code();
    // The refresh token expires exactly now.
    let error = o.oauth.refresh(&o.tokens(-1000, 0), &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error).1,
        "GitHub authorization expired. Reauthorize this account."
    );
    let unregistered = GitHubOAuth::new("", o.http.clone());
    let mut tokens = o.tokens(-1000, 10_000);
    tokens.client_id = String::new();
    let error = unregistered.refresh(&tokens, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::HostingAuth,
            "The OAuth app changed. Reauthorize this account with this installation.".to_owned()
        )
    );
    assert_eq!(o.http.request_count(), 0);
    // An answer of the wrong token type, or one with invalid fields, is a revoked authorization.
    for body in [
        json!({
            "access_token": "gho_renewed_synthetic_token",
            "refresh_token": "ghr_renewed_synthetic_token",
            "expires_in": 28_800,
            "refresh_token_expires_in": 15_897_600,
            "token_type": "mac",
        }),
        json!({
            "access_token": "gho_renewed_synthetic_token",
            "refresh_token": "ghr_renewed_synthetic_token",
            "expires_in": -1,
            "refresh_token_expires_in": 15_897_600,
            "token_type": "bearer",
        }),
        json!({ "error": "authorization_pending" }),
    ] {
        o.http.reply_json(200, body);
        let error = o.oauth.refresh(&o.tokens(-1000, 10_000), &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "GitHub authorization was revoked or expired. Reauthorize this account."
        );
    }
    // A renewed pair with a missing half.
    o.http.reply_json(
        200,
        json!({ "access_token": "gho_renewed_synthetic_token", "refresh_token": "ghr_renewed_synthetic_token", "token_type": "bearer" }),
    );
    let error = o.oauth.refresh(&o.tokens(-1000, 10_000), &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error).1,
        "GitHub returned an incomplete expiring credential. Reauthorize this account."
    );
    o.http.reply_json(200, json!({ "token_type": "bearer" }));
    let error = o.oauth.refresh(&o.tokens(-1000, 10_000), &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error).1,
        "GitHub returned an invalid OAuth credential. Reauthorize this account."
    );
}

#[tokio::test]
async fn transport_failures_refusals_and_oversized_answers_say_nothing_about_the_exchange() {
    const SECRET: &str = "private-device-code";
    let oversized = format!("{{\"error\":\"{}\"}}", "x".repeat(16_384));
    let scripts: Vec<Script> = vec![
        Box::new(|http| {
            http.fail(HttpError::Network(SECRET.to_owned()));
        }),
        Box::new(|http| {
            http.fail(HttpError::Timeout);
        }),
        // A redirect is refused by the transport, never followed with the device code.
        Box::new(|http| {
            http.fail(HttpError::Redirect);
        }),
        Box::new(|http| {
            http.reply(HttpResponse::new(302).with_header("location", "https://evil.example/"));
        }),
        Box::new(|http| {
            http.reply_json(400, json!({ "error": SECRET }));
        }),
        Box::new(|http| {
            http.reply_json(503, json!({ "error": SECRET }));
        }),
        Box::new(|http| {
            http.reply(HttpResponse::new(200).with_body("<html>private-device-code</html>"));
        }),
        Box::new(|http| {
            http.reply(HttpResponse::new(200));
        }),
        Box::new({
            let oversized = oversized.clone();
            move |http| {
                http.reply(HttpResponse::new(200).with_body(oversized.clone()));
            }
        }),
        Box::new({
            let oversized = oversized.clone();
            move |http| {
                let oversized = oversized.clone();
                http.respond_with(move |_| Some(Ok(HttpResponse::new(200).with_body(oversized.clone()))));
            }
        }),
    ];
    for (index, script) in scripts.iter().enumerate() {
        let unavailable = (
            ErrorCode::Unavailable,
            "GitHub authorization is unavailable. Check your connection and try again.".to_owned(),
        );
        // While asking for a device code...
        let o = Fixture::without_device_code();
        script(&o.http);
        let error = o.oauth.begin(&cancel()).await.unwrap_err();
        assert_eq!(failure(&error), unavailable, "case {index}");
        assert!(!printed(&error).contains(SECRET));
        // ...while polling...
        let o = Fixture::new();
        let mut state = o.oauth.begin(&cancel()).await.unwrap();
        o.advance(5);
        script(&o.http);
        let error = o.oauth.poll(&mut state, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error), unavailable, "case {index}");
        assert!(!printed(&error).contains(SECRET));
        // ...and while renewing.
        let o = Fixture::without_device_code();
        script(&o.http);
        let error = o.oauth.refresh(&o.tokens(-1000, 10_000), &cancel()).await.unwrap_err();
        assert_eq!(failure(&error), unavailable, "case {index}");
        assert!(!printed(&error).contains("ghr_"));
        assert_eq!(o.http.request_count(), 1, "a failure is not retried");
    }
}

#[tokio::test]
async fn cancellation_is_reported_as_such_including_a_late_answer() {
    let cancelled = (ErrorCode::Unavailable, "GitHub authorization was cancelled.".to_owned());
    // Cancelled before the request: nothing is sent.
    let o = Fixture::new();
    let stopped = cancel();
    stopped.cancel();
    let error = o.oauth.begin(&stopped).await.unwrap_err();
    assert_eq!(failure(&error), cancelled);
    assert_eq!(o.http.request_count(), 0);

    // Cancelled while the device code is on its way: the late answer is discarded.
    let o = Fixture::without_device_code();
    let late = cancel();
    let trigger = late.clone();
    o.http.respond_with(move |_| {
        trigger.cancel();
        Some(Ok(HttpResponse::new(200).with_json(&json!({
            "device_code": "late-secret",
            "user_code": "LATE-CODE",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 900,
            "interval": 5,
        }))))
    });
    // The transport reports cancellation for a request whose token fired; an answer that slipped
    // through is still the transport's to deliver, so the flow's owner checks the token as well.
    let outcome = o.oauth.begin(&late).await;
    assert!(late.is_cancelled());
    if let Err(error) = outcome {
        assert_eq!(failure(&error), cancelled);
    }

    // Cancelled while a poll or a renewal is in flight.
    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    o.advance(5);
    let during = cancel();
    let trigger = during.clone();
    o.http.respond_with(move |_| {
        trigger.cancel();
        Some(Err(HttpError::Cancelled))
    });
    let error = o.oauth.poll(&mut state, &during).await.unwrap_err();
    assert_eq!(failure(&error), cancelled);
    let error = o.oauth.refresh(&o.tokens(-1000, 10_000), &during).await.unwrap_err();
    assert_eq!(failure(&error), cancelled);
}

#[test]
fn packs_an_expiring_pair_into_one_credential_and_back() {
    let tokens = GitHubOAuthTokens {
        access_token: "gho_expired_synthetic_token".to_owned(),
        refresh_token: "ghr_previous_synthetic_token".to_owned(),
        expires_at: 1_700_000_000_000,
        refresh_expires_at: 1_700_001_000_000,
        client_id: CLIENT.to_owned(),
    };
    let packed = encode_oauth_tokens(&tokens).unwrap();
    // The layout a credential saved by an earlier version has: base64 of compact JSON, in this field order.
    assert_eq!(
        packed,
        format!("oauth:{}", {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(
                    r#"{"accessToken":"gho_expired_synthetic_token","refreshToken":"ghr_previous_synthetic_token","expiresAt":1700000000000,"refreshExpiresAt":1700001000000,"clientId":"registered_public_client"}"#
                )
        })
    );
    assert!(!packed.contains("gho_") && !packed.contains("ghr_"));
    assert_eq!(decode_oauth_tokens(&packed).unwrap(), Some(tokens.clone()));
    // Anything else is an ordinary token.
    for plain in ["gho_private_synthetic_token", "", "basic:abc", "OAUTH:abc", "oauth"] {
        assert_eq!(decode_oauth_tokens(plain).unwrap(), None, "{plain}");
    }

    let invalid = |change: &dyn Fn(&mut GitHubOAuthTokens)| {
        let mut changed = tokens.clone();
        change(&mut changed);
        changed
    };
    for broken in [
        invalid(&|tokens| tokens.access_token = "short".to_owned()),
        invalid(&|tokens| tokens.access_token = "with space token".to_owned()),
        invalid(&|tokens| tokens.refresh_token = "r".repeat(4097)),
        invalid(&|tokens| tokens.expires_at = 0),
        invalid(&|tokens| tokens.refresh_expires_at = -5),
        invalid(&|tokens| tokens.expires_at = 9_007_199_254_740_992),
        invalid(&|tokens| tokens.client_id = "abcd".to_owned()),
        invalid(&|tokens| tokens.client_id = "c".repeat(101)),
    ] {
        let error = encode_oauth_tokens(&broken).unwrap_err();
        assert!(!error.is_expected());
        assert!(!printed(&error).contains("synthetic"));
    }
}

#[test]
fn a_damaged_oauth_credential_asks_for_reauthorization_and_reveals_nothing() {
    use base64::Engine;
    let pack = |json: &str| format!("oauth:{}", base64::engine::general_purpose::STANDARD.encode(json));
    let valid = r#"{"accessToken":"gho_expired_synthetic_token","refreshToken":"ghr_previous_synthetic_token","expiresAt":5,"refreshExpiresAt":6,"clientId":"registered_public_client"}"#;
    assert!(decode_oauth_tokens(&pack(valid)).unwrap().is_some());
    for damaged in [
        "oauth:".to_owned(),
        "oauth:!!!!".to_owned(),
        "oauth:bm90IGpzb24=".to_owned(),
        pack("[]"),
        pack("null"),
        pack(r#"{"accessToken":"gho_expired_synthetic_token"}"#),
        // An unknown field, a missing one, a wrong type, a bound.
        pack(&valid.replace("}", r#","extra":1}"#)),
        pack(&valid.replace(r#","clientId":"registered_public_client""#, "")),
        pack(&valid.replace(r#""expiresAt":5"#, r#""expiresAt":"5""#)),
        pack(&valid.replace(r#""expiresAt":5"#, r#""expiresAt":0"#)),
        pack(&valid.replace(r#""expiresAt":5"#, r#""expiresAt":5.5"#)),
        pack(&valid.replace("gho_expired_synthetic_token", "short")),
        pack(&valid.replace("registered_public_client", "abcd")),
    ] {
        let error = decode_oauth_tokens(&damaged).unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::HostingAuth,
                "The saved OAuth credential is invalid. Reauthorize this account.".to_owned()
            ),
            "{damaged}"
        );
        assert!(!printed(&error).contains("synthetic"));
    }
    // An integral time is accepted however JSON spells it.
    assert_eq!(
        decode_oauth_tokens(&pack(&valid.replace(r#""expiresAt":5"#, r#""expiresAt":5.0"#)))
            .unwrap()
            .unwrap()
            .expires_at,
        5
    );
}

#[tokio::test(start_paused = true)]
async fn an_authorization_server_that_never_answers_ends_at_the_deadline_or_on_cancellation() {
    let o = Fixture::without_device_code();
    o.http.stall();
    let started = tokio::time::Instant::now();
    let error = o.oauth.begin(&cancel()).await.unwrap_err();
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(10));
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "GitHub authorization is unavailable. Check your connection and try again.".to_owned()
        )
    );

    // The owner gives up while the device code, a poll and a renewal are on their way.
    let o = Fixture::new();
    let mut state = o.oauth.begin(&cancel()).await.unwrap();
    o.advance(5);
    o.http.stall().stall().stall();
    let signal = cancel();
    let tokens = o.tokens(-1000, 10_000);
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        signal.cancel();
    };
    let (begun, polled, renewed, ()) = tokio::join!(
        o.oauth.begin(&signal),
        o.oauth.poll(&mut state, &signal),
        o.oauth.refresh(&tokens, &signal),
        stop
    );
    for error in [begun.unwrap_err(), polled.unwrap_err(), renewed.unwrap_err()] {
        assert_eq!(
            failure(&error),
            (ErrorCode::Unavailable, "GitHub authorization was cancelled.".to_owned())
        );
    }
    assert_eq!(o.http.request_count(), 4);
}
