//! The service's requests, results and event against the TypeScript contract.
//!
//! Every request below is parsed and validated as the facade does, and recorded as it arrived;
//! every result is one a real service returned.

use serde::de::DeserializeOwned;
use serde::Serialize;

use super::providers::Server;
use super::*;
use crate::hosting::github_provider::{HostingActivitySearch, HostingActivityStateFilter};
use crate::testing::contract::{event_sample, sample};

/// Parses `value` as the request `schema` names, strictly, and records it for the contract check.
fn request<T: DeserializeOwned + Validate>(schema: &str, value: Value) -> T {
    let parsed: T = serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{schema}: {error}"));
    parsed
        .validate()
        .unwrap_or_else(|invalid| panic!("{schema}: {}", invalid.0));
    sample(schema, &value);
    parsed
}

/// A request that also serializes: what Rust writes is what it read.
fn round_trip<T: DeserializeOwned + Validate + Serialize>(schema: &str, value: Value) -> T {
    let parsed: T = request(schema, value.clone());
    assert_eq!(serde_json::to_value(&parsed).unwrap(), value, "{schema}");
    parsed
}

#[test]
fn requests_match_the_contract() {
    round_trip::<HostingAccountRequest>("hostingAccountRequestSchema", json!({ "accountId": "github-42" }));
    for value in [
        json!({ "remember": false, "provider": "github", "token": TOKEN }),
        json!({ "accountId": "github-42", "remember": true, "provider": "github", "token": TOKEN }),
        json!({ "remember": false, "provider": "gitlab", "token": "glpat-synthetic-token_value" }),
        json!({
            "remember": true,
            "provider": "gitlab-server",
            "serverUrl": "https://git.example:8443/lab",
            "token": TOKEN,
        }),
        json!({ "remember": false, "provider": "gitea", "serverUrl": "https://gitea.example/git", "token": TOKEN }),
        json!({
            "remember": false,
            "provider": "github-enterprise",
            "serverUrl": "https://enterprise.example",
            "token": TOKEN,
        }),
        json!({ "remember": false, "provider": "bitbucket", "username": "example@email.test", "token": TOKEN }),
        json!({
            "remember": false,
            "provider": "bitbucket-server",
            "serverUrl": "https://bb.example",
            "username": "example",
            "token": TOKEN,
        }),
    ] {
        request::<HostingConnectRequest>("hostingConnectRequestSchema", value);
    }
    round_trip::<HostingOAuthRequest>(
        "hostingOAuthRequestSchema",
        json!({ "remember": false, "username": "example" }),
    );
    round_trip::<HostingOAuthRequest>(
        "hostingOAuthRequestSchema",
        json!({ "accountId": "github-42", "remember": true, "username": "" }),
    );
    for page in [1, 10_000] {
        round_trip::<HostingRepositoriesRequest>(
            "hostingRepositoriesRequestSchema",
            json!({ "accountId": "github-42", "page": page }),
        );
    }
    for destination in ["website", "pull-requests", "issues"] {
        round_trip::<HostingRepositoryRequest>(
            "hostingRepositoryRequestSchema",
            json!({ "accountId": "github-42", "repositoryId": "12", "destination": destination }),
        );
    }
    for protocol in ["https", "ssh"] {
        round_trip::<HostingCloneSelection>(
            "hostingCloneSelectionSchema",
            json!({ "accountId": "github-42", "repositoryId": "12", "protocol": protocol }),
        );
    }
    round_trip::<HostingActivitySelection>(
        "hostingActivitySelectionSchema",
        json!({ "accountId": "github-42", "itemId": "notification-9" }),
    );
    for enabled in [true, false] {
        round_trip::<HostingNotificationPreference>(
            "hostingNotificationPreferenceSchema",
            json!({ "accountId": "github-42", "enabled": enabled }),
        );
    }
}

#[test]
fn requests_the_contract_refuses_are_refused() {
    fn refuses<T: DeserializeOwned + Validate>(value: Value) -> bool {
        !serde_json::from_value::<T>(value).is_ok_and(|parsed| parsed.validate().is_ok())
    }
    assert!(refuses::<HostingAccountRequest>(json!({ "accountId": "" })));
    assert!(refuses::<HostingAccountRequest>(json!({ "accountId": "github/42" })));
    assert!(refuses::<HostingAccountRequest>(
        json!({ "accountId": "github-42", "token": TOKEN })
    ));
    for value in [
        // A token of the wrong shape.
        json!({ "remember": false, "provider": "github", "token": "short" }),
        json!({ "remember": false, "provider": "github", "token": "with space in it" }),
        json!({ "remember": false, "provider": "github", "token": "x".repeat(4097) }),
        json!({ "remember": false, "provider": "github", "token": "tökén-synthetic" }),
        // A user name where none belongs, or none where one does.
        json!({ "remember": false, "provider": "github", "username": "example", "token": TOKEN }),
        json!({ "remember": false, "provider": "bitbucket", "token": TOKEN }),
        json!({ "remember": false, "provider": "bitbucket", "username": "example", "token": TOKEN }),
        json!({ "remember": false, "provider": "bitbucket-server", "serverUrl": "https://bb.example", "token": TOKEN }),
        // A server where the service has one address, and none where the user must name it.
        json!({ "remember": false, "provider": "gitlab", "serverUrl": "https://gitlab.example", "token": TOKEN }),
        json!({ "remember": false, "provider": "bitbucket-server", "username": "example", "token": TOKEN }),
        // Not the contract's fields or types.
        json!({ "remember": "yes", "provider": "github", "token": TOKEN }),
        json!({ "remember": false, "provider": "sourcehut", "token": TOKEN }),
        json!({ "remember": false, "provider": "github", "token": TOKEN, "accountId": null }),
        json!({ "remember": false, "provider": "github", "token": TOKEN, "storage": "keyring" }),
    ] {
        assert!(refuses::<HostingConnectRequest>(value.clone()), "{value}");
    }
    for value in [
        json!({ "remember": false }),
        json!({ "remember": false, "username": "not a login" }),
        json!({ "remember": false, "username": "x".repeat(101) }),
        json!({ "remember": false, "username": "example", "provider": "gitlab" }),
    ] {
        assert!(refuses::<HostingOAuthRequest>(value.clone()), "{value}");
    }
    assert!(refuses::<HostingRepositoryRequest>(
        json!({ "accountId": "github-42", "repositoryId": "12", "destination": "settings" })
    ));
    assert!(refuses::<HostingCloneSelection>(
        json!({ "accountId": "github-42", "repositoryId": "12", "protocol": "git" })
    ));
    assert!(refuses::<HostingCloneSelection>(
        json!({ "accountId": "github-42", "repositoryId": "../12", "protocol": "ssh" })
    ));
    assert!(refuses::<HostingActivitySelection>(
        json!({ "accountId": "github-42", "itemId": "" })
    ));
    assert!(refuses::<HostingNotificationPreference>(
        json!({ "accountId": "github-42", "enabled": 1 })
    ));
}

#[tokio::test(start_paused = true)]
async fn results_and_the_event_match_the_contract() {
    let world = World::with_inbox().await;
    let github = Arc::new(FakeHttp::new());
    let service = Arc::new(HostingService::new(HostingServiceOptions {
        oauth: world.oauth(github.clone()),
        ..world.polling_options()
    }));
    let none = service.list().await.unwrap();
    none.validate().unwrap();
    assert_eq!(sample("hostingAccountsSchema", &none)["gitAccountId"], Value::Null);
    sample(
        "hostingNotificationSnapshotSchema",
        &service.get_notifications().await.unwrap(),
    );

    // A saved account through the device flow, and a session account with a token.
    github
        .reply_json(
            200,
            json!({
                "device_code": "private-device-code",
                "user_code": "TEST-CODE",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900,
                "interval": 5,
            }),
        )
        .reply_json(200, json!({ "error": "authorization_pending" }))
        .reply_json(
            200,
            json!({ "access_token": "gho_contract_synthetic_token", "token_type": "bearer" }),
        );
    let state = service
        .begin_oauth(
            1,
            HostingOAuthRequest {
                account_id: None,
                remember: true,
                username: "example".to_owned(),
            },
        )
        .await
        .unwrap();
    let shown_state = sample("hostingOAuthStateSchema", &state);
    let mut fields: Vec<&String> = shown_state.as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(fields, ["expiresAt", "interval", "userCode"]);
    world.clock.advance_ms(5000);
    let pending = service.poll_oauth(1).await.unwrap();
    assert_eq!(
        sample("hostingOAuthResultSchema", &pending),
        json!({ "account": null, "interval": 5 })
    );
    world.clock.advance_ms(5000);
    let granted = service.poll_oauth(1).await.unwrap();
    let saved = granted.account.clone().unwrap();
    sample("hostingOAuthResultSchema", &granted);
    sample("hostingAccountSchema", &saved);
    world.provider.identity_once(Ok(identity("99", "second-user")));
    let session = connect_github(&service, false, TOKEN, None).await;
    sample("hostingAccountSchema", &session);

    let listed = service.list().await.unwrap();
    listed.validate().unwrap();
    let shown_list = sample("hostingAccountsSchema", &listed);
    assert_eq!(shown_list["gitAccountId"], json!(saved.id));
    assert_eq!(shown_list["githubOAuthAvailable"], json!(true));
    assert_eq!(shown_list["preferencesError"], json!(""));

    let repositories = service
        .list_repositories(1, repositories_request(&saved.id, 1))
        .await
        .unwrap();
    sample("hostedRepositoriesSchema", &repositories);
    for protocol in [HostingCloneProtocol::Https, HostingCloneProtocol::Ssh] {
        sample(
            "hostingCloneTargetSchema",
            &service
                .clone_target(1, &clone_selection(&saved.id, "12", protocol))
                .unwrap(),
        );
    }
    let notifications = service
        .list_activity(1, notifications_request(&saved.id, 1))
        .await
        .unwrap();
    sample("hostingActivityPageSchema", &notifications);
    let issues = service
        .list_activity(
            1,
            HostingActivityRequest::Issues(HostingActivitySearch {
                account_id: saved.id.clone(),
                repository_id: "12".to_owned(),
                page: 1,
                state: HostingActivityStateFilter::Open,
                author: String::new(),
                assignee: String::new(),
                text: "contract".to_owned(),
            }),
        )
        .await
        .unwrap();
    let shown_issues = sample("hostingActivityPageSchema", &issues);
    assert_eq!(shown_issues["recentSearches"], json!(["contract"]));
    assert_eq!(shown_issues["preferencesError"], json!(""));

    // An inbox that was read, and one whose check failed.
    service.attach_owner(1);
    service
        .set_notifications(HostingNotificationPreference {
            account_id: saved.id.clone(),
            enabled: true,
        })
        .await
        .unwrap();
    advance(1).await;
    let read = service.get_notifications().await.unwrap();
    read.validate().unwrap();
    let shown_inbox = sample("hostingNotificationSnapshotSchema", &read);
    assert_eq!(shown_inbox["accounts"][0]["items"][0]["id"], json!("notification-9"));
    assert!(shown_inbox["accounts"][0]["checkedAt"].is_string());
    assert_eq!(shown_inbox["accounts"][1]["checkedAt"], Value::Null);
    world.provider.activity_once(Err(Error::expected(
        ErrorCode::HostingRateLimit,
        "Wait before trying again.",
    )));
    advance(1001).await;
    let failed = service.get_notifications().await.unwrap();
    failed.validate().unwrap();
    assert_eq!(
        sample("hostingNotificationSnapshotSchema", &failed)["accounts"][0]["error"],
        json!("Wait before trying again.")
    );

    let events = world.shell.events_for(1, EVENT_HOSTING_NOTIFICATIONS_CHANGED);
    assert!(events.len() >= 4);
    for payload in &events {
        assert_eq!(event_sample(EVENT_HOSTING_NOTIFICATIONS_CHANGED, payload), Value::Null);
    }
    service.shutdown().await;
}

#[tokio::test]
async fn results_with_a_preference_failure_and_other_providers_match_the_contract() {
    let world = World::without_keyring().await;
    std::fs::write(world.preferences_path(), "{corrupt original").unwrap();
    let service = HostingService::new(HostingServiceOptions {
        preferences: world.saved_preferences(),
        ..Server::new().options(&world)
    });
    let lab = service
        .connect_token(
            1,
            connect_request(json!({
                "remember": false,
                "provider": "gitlab-server",
                "serverUrl": "https://git.example:8443/lab",
                "token": TOKEN,
            })),
        )
        .await
        .unwrap()
        .unwrap();
    sample("hostingAccountSchema", &lab);
    let listed = service.list().await.unwrap();
    listed.validate().unwrap();
    let shown_list = sample("hostingAccountsSchema", &listed);
    assert_eq!(shown_list["secureStorageAvailable"], json!(false));
    assert_eq!(shown_list["githubOAuthAvailable"], json!(false));
    assert!(shown_list["preferencesError"]
        .as_str()
        .unwrap()
        .contains("left unchanged"));
    let snapshot = service.get_notifications().await.unwrap();
    snapshot.validate().unwrap();
    assert!(
        sample("hostingNotificationSnapshotSchema", &snapshot)["preferencesError"]
            .as_str()
            .unwrap()
            .contains("left unchanged")
    );
    let repositories = service
        .list_repositories(1, repositories_request(&lab.id, 1))
        .await
        .unwrap();
    sample("hostedRepositoriesSchema", &repositories);
    for protocol in [HostingCloneProtocol::Https, HostingCloneProtocol::Ssh] {
        sample(
            "hostingCloneTargetSchema",
            &service
                .clone_target(1, &clone_selection(&lab.id, "12", protocol))
                .unwrap(),
        );
    }
}
