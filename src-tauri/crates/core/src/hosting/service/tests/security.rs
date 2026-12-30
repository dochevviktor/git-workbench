//! What the service must never do with a credential: release it for a destination of another
//! server, show it, or write it down unsealed.

use base64::Engine;

use super::providers::{bitbucket, bitbucket_service, connect_bitbucket, Server};
use super::*;

const SESSION_TOKEN: &str = "session_only_synthetic_token";
const SAVED_TOKEN: &str = "saved_synthetic_token_value";

fn destination(protocol: &str, host: &str, path: &str) -> CredentialContext {
    CredentialContext {
        protocol: protocol.to_owned(),
        ..context(host, path, "")
    }
}

/// Connects an account on a self-hosted server from window 1, for this session.
async fn connect_server(service: &HostingService, provider: &str, server_url: &str, token: &str) -> HostingAccount {
    service
        .connect_token(
            1,
            connect_request(
                json!({ "provider": provider, "serverUrl": server_url, "token": token, "remember": false }),
            ),
        )
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_github_token_is_released_only_for_repositories_on_github_com_over_https() {
    let world = World::new().await;
    let service = world.service();
    connect_github(&service, false, TOKEN, None).await;
    let git = service.git_credentials();
    // The account's own server, however Git spells it.
    for (host, path) in [
        ("github.com", "example/project.git"),
        ("github.com", "example/project"),
        ("github.com", "other-owner/other.project_1.git"),
        ("github.com", "example/project.git/info/lfs"),
        ("github.com:443", "example/project.git"),
        ("GITHUB.COM", "Example/Project.git"),
    ] {
        assert_eq!(
            git.get(&destination("https", host, path)).await.unwrap(),
            credential("example", TOKEN),
            "{host} {path}"
        );
    }
    for (protocol, host, path) in [
        // Hosts that resemble the server, contain it or are related to it.
        ("https", "github.com.evil.test", "example/project.git"),
        ("https", "evilgithub.com", "example/project.git"),
        ("https", "github.co", "example/project.git"),
        ("https", "github.com.", "example/project.git"),
        ("https", "github.comm", "example/project.git"),
        ("https", "github-com", "example/project.git"),
        ("https", "api.github.com", "example/project.git"),
        ("https", "gist.github.com", "example/project.git"),
        ("https", "xn--githb-n2a.com", "example/project.git"),
        ("https", "127.0.0.1", "example/project.git"),
        ("https", "[::1]", "example/project.git"),
        ("https", "github.com@evil.test", "example/project.git"),
        ("https", "evil.test/github.com", "example/project.git"),
        ("https", "evil.test#github.com", "example/project.git"),
        ("https", "github.com/", "example/project.git"),
        ("https", "github.com ", "example/project.git"),
        ("https", "", "example/project.git"),
        // Another port is another server.
        ("https", "github.com:8443", "example/project.git"),
        ("https", "github.com:80", "example/project.git"),
        ("https", "github.com:4430", "example/project.git"),
        ("https", "github.com:", "example/project.git"),
        // Only HTTPS, spelled as Git spells it.
        ("http", "github.com", "example/project.git"),
        ("ssh", "github.com", "example/project.git"),
        ("git", "github.com", "example/project.git"),
        ("HTTPS", "github.com", "example/project.git"),
        ("https ", "github.com", "example/project.git"),
        ("", "github.com", "example/project.git"),
        // A destination that does not name an owner and a repository, or that is not a plain path.
        ("https", "github.com", ""),
        ("https", "github.com", "example"),
        ("https", "github.com", "example/"),
        ("https", "github.com", "/example/project.git"),
        ("https", "github.com", "example//project.git"),
        ("https", "github.com", "../example/project.git"),
        ("https", "github.com", "example/../project.git"),
        ("https", "github.com", "example/./project.git"),
        ("https", "github.com", "example/project.git?access=1"),
        ("https", "github.com", "example/project.git#fragment"),
        ("https", "github.com", "example\\project.git"),
        ("https", "github.com", "example/project.git\nhost=evil.test"),
        ("https", "github.com", "example/pro ject.git"),
        ("https", "github.com", "example%2Fproject.git"),
        ("https", "github.com", "@evil.test/example/project.git"),
    ] {
        let asked = destination(protocol, host, path);
        assert_eq!(git.get(&asked).await.unwrap(), None, "{asked:?}");
    }
    // A destination no URL can hold is nobody's. Git is told so, not that something failed, and
    // goes on to its other helpers.
    for host in ["github.com:99999", "github.com:65536", "[::1]:99999"] {
        let asked = destination("https", host, "example/project.git");
        assert_eq!(git.get(&asked).await.unwrap(), None, "{asked:?}");
    }
}

#[tokio::test]
async fn a_self_hosted_token_is_released_only_below_its_server_path_on_its_host_and_port() {
    let world = World::without_keyring().await;
    let service = Server::new().service(&world, None);
    connect_server(&service, "gitlab-server", "https://git.example:8443/lab", TOKEN).await;
    let git = service.git_credentials();
    for (host, path) in [
        ("git.example:8443", "lab/group/project.git"),
        ("git.example:8443", "lab/group/subgroup/project.git"),
        ("GIT.EXAMPLE:8443", "lab/group/project.git"),
        ("git.example:08443", "lab/group/project.git"),
    ] {
        assert_eq!(
            git.get(&context(host, path, "")).await.unwrap(),
            credential("example", TOKEN),
            "{host} {path}"
        );
    }
    for (host, path) in [
        // The server path is a prefix of the text, and not of the path's segments.
        ("git.example:8443", "labs/group/project.git"),
        ("git.example:8443", "lab-old/group/project.git"),
        ("git.example:8443", "lab.git/group/project.git"),
        ("git.example:8443", "lab_/group/project.git"),
        ("git.example:8443", "laboratory/group/project.git"),
        ("git.example:8443", "la/b/group/project.git"),
        ("git.example:8443", "l/ab/group/project.git"),
        // Another path of the same server.
        ("git.example:8443", "Lab/group/project.git"),
        ("git.example:8443", "LAB/group/project.git"),
        ("git.example:8443", "group/project.git"),
        ("git.example:8443", "group/lab/project.git"),
        ("git.example:8443", "other/lab/group/project.git"),
        ("git.example:8443", "lab/../other/group/project.git"),
        ("git.example:8443", "lab%2Fgroup/project.git"),
        // Below the server, and no repository of an owner.
        ("git.example:8443", "lab/project.git"),
        ("git.example:8443", "lab/lab"),
        // Another port, the default port, another host.
        ("git.example", "lab/group/project.git"),
        ("git.example:443", "lab/group/project.git"),
        ("git.example:8444", "lab/group/project.git"),
        ("git.example:18443", "lab/group/project.git"),
        ("git.example:844", "lab/group/project.git"),
        ("git.example.evil.test:8443", "lab/group/project.git"),
        ("lab.git.example:8443", "lab/group/project.git"),
        ("evil.test", "git.example:8443/lab/group/project.git"),
        ("evil.test:8443", "lab/group/project.git"),
        ("github.com", "lab/group/project.git"),
    ] {
        assert_eq!(git.get(&context(host, path, "")).await.unwrap(), None, "{host} {path}");
    }
    assert_eq!(
        git.get(&destination("http", "git.example:8443", "lab/group/project.git"))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_final_slash_is_no_name_of_a_repository() {
    let world = World::without_keyring().await;
    let service = Server::new().service(&world, None);
    connect_server(&service, "gitlab-server", "https://git.example:8443/lab", TOKEN).await;
    let git = service.git_credentials();
    for path in ["lab/project", "lab/project/"] {
        assert_eq!(
            git.get(&context("git.example:8443", path, "")).await.unwrap(),
            None,
            "{path}"
        );
    }
    assert_eq!(
        git.get(&context("git.example:8443", "lab/group/project/", ""))
            .await
            .unwrap(),
        credential("example", TOKEN)
    );
}

#[tokio::test]
async fn the_most_specific_server_address_wins_when_installations_share_a_host() {
    let world = World::without_keyring().await;
    let service = Server::new().service(&world, None);
    let root = connect_server(&service, "gitea", "https://git.example", "root-synthetic-token").await;
    let nested = connect_server(
        &service,
        "gitlab-server",
        "https://git.example/lab",
        "nested-synthetic-token",
    )
    .await;
    let git = service.git_credentials();
    let token_for = |path: &'static str| {
        let git = git.clone();
        async move {
            git.get(&context("git.example", path, ""))
                .await
                .unwrap()
                .map(|credential| credential.password)
        }
    };
    for default in [&root.id, &nested.id] {
        service.use_for_git(default).await.unwrap();
        assert_eq!(
            token_for("lab/group/project.git").await.as_deref(),
            Some("nested-synthetic-token")
        );
        assert_eq!(
            token_for("team/project.git").await.as_deref(),
            Some("root-synthetic-token")
        );
        // Not below the nested server's path as whole segments: these are the root server's.
        assert_eq!(
            token_for("labs/group/project.git").await.as_deref(),
            Some("root-synthetic-token")
        );
        assert_eq!(
            token_for("lab/project.git").await.as_deref(),
            Some("root-synthetic-token")
        );
    }
    let mut scopes = git.scopes().await.unwrap();
    scopes.sort();
    assert_eq!(scopes, ["https://git.example", "https://git.example/lab"]);
}

#[tokio::test]
async fn signing_out_of_a_server_below_a_path_does_not_hand_its_repositories_to_the_whole_host() {
    let world = World::new().await;
    let server = Server::new();
    let connect = async |service: &HostingService, address: &str, token: &str| {
        let request = json!({ "provider": "gitlab-server", "serverUrl": address, "token": token, "remember": true });
        let connected = service.connect_token(1, connect_request(request)).await;
        connected.unwrap().unwrap()
    };
    let start = || {
        Arc::new(HostingService::new(HostingServiceOptions {
            preferences: world.saved_preferences(),
            ..server.options(&world)
        }))
    };
    let service = start();
    connect(&service, "https://git.example", TOKEN).await;
    let lab = connect(&service, "https://git.example/lab", SAVED_TOKEN).await;
    let below = context("git.example", "lab/group/project.git", "");
    let beside = context("git.example", "team/project.git", "");
    let git = service.git_credentials();
    assert_eq!(git.get(&below).await.unwrap(), credential("example", SAVED_TOKEN));
    service.disconnect(&lab.id).await.unwrap();

    let restarted = start();
    for git in [git, restarted.git_credentials()] {
        refused(
            git.get(&below).await,
            ErrorCode::HostingAuth,
            "No matching hosting account.",
        );
        assert_eq!(git.get(&beside).await.unwrap(), credential("example", TOKEN));
    }
    // The user's say: an account on that server again.
    connect(&restarted, "https://git.example/lab", SAVED_TOKEN).await;
    assert_eq!(
        restarted.git_credentials().get(&below).await.unwrap(),
        credential("example", SAVED_TOKEN)
    );
}

#[tokio::test]
async fn a_user_name_in_the_remote_selects_exactly_that_account() {
    let world = World::new().await;
    let service = world.service();
    connect_github(&service, false, TOKEN, None).await;
    world.provider.identity_once(Ok(identity("99", "second-user")));
    let second = connect_github(&service, false, SESSION_TOKEN, None).await;
    let git = service.git_credentials();
    let pinned = |username: &str| context("github.com", "org/private.git", username);
    assert_eq!(git.get(&pinned("")).await.unwrap(), credential("example", TOKEN));
    assert_eq!(git.get(&pinned("example")).await.unwrap(), credential("example", TOKEN));
    for username in ["second-user", "SECOND-USER", "Second-User"] {
        assert_eq!(
            git.get(&pinned(username)).await.unwrap(),
            credential("second-user", SESSION_TOKEN),
            "{username}"
        );
    }
    // A name that is no connected login gets no token, not the default account's. An account
    // identifier is no user name on GitHub.
    for username in [
        "someone-else",
        "second",
        "second-user2",
        "example.",
        second.id.as_str(),
        "x-bitbucket-api-token-auth",
        "git",
    ] {
        let error = git.get(&pinned(username)).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::HostingAuth,
                "No matching hosting account. Log in through Preferences → Accounts.".to_owned()
            ),
            "{username}"
        );
        assert!(!shown(&error).contains(TOKEN) && !shown(&error).contains(SESSION_TOKEN));
    }
    // A name Git could not have sent is no request at all.
    for username in ["exam ple", "example@github.com", "example:secret", "example\n"] {
        assert_eq!(git.get(&pinned(username)).await.unwrap(), None, "{username:?}");
    }
    service.disconnect(&second.id).await.unwrap();
    refused(
        git.get(&pinned("second-user")).await,
        ErrorCode::HostingAuth,
        "No matching hosting account.",
    );
    assert_eq!(git.get(&pinned("")).await.unwrap(), credential("example", TOKEN));
}

#[tokio::test]
async fn bitbucket_cloud_is_also_pinned_by_account_identifier_and_bitbucket_server_by_login_only() {
    let world = World::new().await;
    let cloud = HostingProviderId::Bitbucket;
    let service = bitbucket_service(&world, cloud, bitbucket(cloud));
    let account = connect_bitbucket(&service, cloud, "synthetic-bitbucket-api-token").await;
    let git = service.git_credentials();
    let expected = credential("x-bitbucket-api-token-auth", "synthetic-bitbucket-api-token");
    let shouted = account.login.to_uppercase();
    for username in ["", account.id.as_str(), account.login.as_str(), shouted.as_str()] {
        assert_eq!(
            git.get(&context("bitbucket.org", "team/repo.git", username))
                .await
                .unwrap(),
            expected,
            "{username}"
        );
    }
    let other_case = account.id.to_uppercase();
    for username in ["someone-else", other_case.as_str(), "x-bitbucket-api-token-auth"] {
        refused(
            git.get(&context("bitbucket.org", "team/repo.git", username)).await,
            ErrorCode::HostingAuth,
            "No matching hosting account.",
        );
    }
    for host in ["bitbucket.org.evil.test", "api.bitbucket.org", "bitbucket.org:8443"] {
        assert_eq!(
            git.get(&context(host, "team/repo.git", &account.id)).await.unwrap(),
            None,
            "{host}"
        );
    }
    let listed = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let target = service
        .clone_target(
            1,
            &clone_selection(&account.id, &listed.repositories[0].id, HostingCloneProtocol::Https),
        )
        .unwrap();
    assert_eq!(
        target.url,
        format!("https://{}@bitbucket.org/team/repo-1.git", account.id)
    );

    let world = World::new().await;
    let server = HostingProviderId::BitbucketServer;
    let service = bitbucket_service(&world, server, bitbucket(server));
    let account = connect_bitbucket(&service, server, "synthetic-bitbucket-http-token").await;
    let git = service.git_credentials();
    let expected = credential(&account.login, "synthetic-bitbucket-http-token");
    for username in ["", account.login.as_str()] {
        assert_eq!(
            git.get(&context("bb.example", "scm/team/repo-1.git", username))
                .await
                .unwrap(),
            expected,
            "{username}"
        );
    }
    refused(
        git.get(&context("bb.example", "scm/team/repo-1.git", &account.id))
            .await,
        ErrorCode::HostingAuth,
        "No matching hosting account.",
    );
    let listed = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let repository = &listed.repositories[0].id;
    assert_eq!(
        service
            .clone_target(
                1,
                &clone_selection(&account.id, repository, HostingCloneProtocol::Https)
            )
            .unwrap()
            .url,
        format!("https://{}@bb.example/scm/team/repo-1.git", account.login)
    );
    assert_eq!(
        service
            .clone_target(1, &clone_selection(&account.id, repository, HostingCloneProtocol::Ssh))
            .unwrap()
            .url,
        "ssh://git@bb.example:7999/team/repo-1.git"
    );
}

#[tokio::test]
async fn git_is_offered_credentials_only_for_the_servers_of_connected_accounts() {
    let world = World::without_keyring().await;
    let server = Server::new();
    let service = server.service(&world, None);
    let git = service.git_credentials();
    assert!(!git.available().await);
    assert!(git.scopes().await.unwrap().is_empty());
    assert_eq!(
        git.get(&context("github.com", "example/project.git", ""))
            .await
            .unwrap(),
        None
    );
    let first = connect_github(&service, false, TOKEN, None).await;
    server.reply_once(json!({ "id": 99, "login": "second-user" }));
    let second = connect_github(&service, false, SESSION_TOKEN, None).await;
    let lab = connect_server(&service, "gitlab-server", "https://git.example:8443/lab", SAVED_TOKEN).await;
    assert!(git.available().await);
    assert_eq!(
        git.scopes().await.unwrap(),
        ["https://github.com", "https://git.example:8443/lab"]
    );
    // A token never crosses to another account's server.
    assert_eq!(
        git.get(&context("git.example:8443", "example/project.git", ""))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        git.get(&context("github.com", "lab/group/project.git", ""))
            .await
            .unwrap(),
        credential("example", TOKEN)
    );
    for account in [&first, &second, &lab] {
        service.disconnect(&account.id).await.unwrap();
    }
    assert!(!git.available().await);
    assert!(git.scopes().await.unwrap().is_empty());
    assert_eq!(
        git.get(&context("git.example:8443", "lab/group/project.git", ""))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn no_result_event_or_failure_of_the_service_contains_a_token() {
    let world = World::with_inbox().await;
    let (service, saved) = world.polling_service().await;
    world.provider.identity_once(Ok(identity("99", "second-user")));
    let session = connect_github(&service, false, SESSION_TOKEN, None).await;
    service.attach_owner(1);
    service
        .set_notifications(HostingNotificationPreference {
            account_id: saved.id.clone(),
            enabled: true,
        })
        .await
        .unwrap();
    eventually(|| world.provider.activity_calls() >= 1).await;

    let mut seen: Vec<String> = Vec::new();
    let mut show = |value: Value| seen.push(value.to_string());
    show(json!([saved, session]));
    show(serde_json::to_value(service.list().await.unwrap()).unwrap());
    show(serde_json::to_value(service.get_notifications().await.unwrap()).unwrap());
    for account in [&saved, &session] {
        let repositories = service
            .list_repositories(1, repositories_request(&account.id, 1))
            .await
            .unwrap();
        show(serde_json::to_value(&repositories).unwrap());
        for protocol in [HostingCloneProtocol::Https, HostingCloneProtocol::Ssh] {
            let target = service
                .clone_target(1, &clone_selection(&account.id, "12", protocol))
                .unwrap();
            show(serde_json::to_value(&target).unwrap());
        }
        for destination in [
            HostedRepositoryDestination::Website,
            HostedRepositoryDestination::PullRequests,
            HostedRepositoryDestination::Issues,
        ] {
            let request = HostingRepositoryRequest {
                account_id: account.id.clone(),
                repository_id: "12".to_owned(),
                destination,
            };
            show(json!(service.repository_url(1, &request).unwrap()));
        }
        let activity = service
            .list_activity(1, notifications_request(&account.id, 1))
            .await
            .unwrap();
        show(serde_json::to_value(&activity).unwrap());
        let selection = HostingActivitySelection {
            account_id: account.id.clone(),
            item_id: notification().id,
        };
        show(json!(service.activity_url(1, &selection).unwrap()));
        show(json!(service.credential_management_url(&account.id).unwrap()));
    }
    show(json!(service
        .pull_request_url("https://github.com/example/project.git", "main")
        .await
        .unwrap()));
    show(json!(format!("{:?}", world.shell.events())));

    // Failures the service itself reports.
    let git = service.git_credentials();
    let mut failures = vec![
        git.get(&context("github.com", "example/project.git", "nobody"))
            .await
            .unwrap_err(),
        service
            .clone_target(2, &clone_selection(&saved.id, "12", HostingCloneProtocol::Https))
            .unwrap_err(),
        service
            .login(1, session_login(), |_| async {
                Ok(Some("a secret with spaces".to_owned()))
            })
            .await
            .unwrap_err(),
    ];
    world.provider.identity_once(Ok(identity("7", "someone-else")));
    failures.push(
        service
            .connect_token(
                1,
                connect_request(json!({
                    "accountId": saved.id,
                    "provider": "github",
                    "remember": true,
                    "token": "mismatched_synthetic_token",
                })),
            )
            .await
            .unwrap_err(),
    );
    world.provider.identity_once(Ok(identity("42", "example")));
    failures.push(
        service
            .connect_token(
                1,
                connect_request(
                    json!({ "provider": "github", "remember": true, "token": "duplicate_synthetic_token" }),
                ),
            )
            .await
            .unwrap_err(),
    );
    for error in &failures {
        seen.push(shown(error));
    }
    seen.push(world.credentials_text());
    seen.push(std::fs::read_to_string(world.preferences_path()).unwrap());
    for text in &seen {
        for secret in [
            TOKEN,
            SESSION_TOKEN,
            "a secret with spaces",
            "mismatched_synthetic_token",
            "duplicate_synthetic_token",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    service.shutdown().await;
}

#[tokio::test]
async fn every_value_that_holds_a_credential_prints_without_it() {
    assert_eq!(format!("{:?}", Secret(TOKEN.to_owned())), "<redacted>");
    let world = World::new().await;
    let service = world.service();
    let account = connect_github(&service, false, TOKEN, None).await;
    let sealed = world.store().seal(account.clone(), TOKEN).await.unwrap();
    let session = Entry::new(account.clone(), Held::Session(Secret(TOKEN.to_owned())));
    let saved = Entry::new(account.clone(), Held::Stored(sealed.clone()));
    let pending = Entry::new(
        account,
        Held::Unsaved {
            pending: Secret(TOKEN.to_owned()),
            saved: sealed.clone(),
        },
    );
    let request = connect_request(json!({ "provider": "github", "remember": false, "token": TOKEN }));
    let printed = [
        format!("{session:?}"),
        format!("{saved:?}"),
        format!("{sealed:?}"),
        format!("{request:?}"),
        format!("{:?}", credential("example", TOKEN)),
        format!("{:?}", Failure::from(auth("The saved token is invalid."))),
        format!("{pending:?}"),
    ];
    for text in &printed {
        assert!(!text.contains(TOKEN), "{text}");
    }
    assert!(printed[0].contains("github-42") && printed[0].contains("stored: false"));
    assert!(printed[1].contains("stored: true") && printed[1].contains("unsaved: false"));
    assert!(printed[3].contains("<redacted>"));
    assert!(printed[6].contains("stored: true") && printed[6].contains("unsaved: true"));
}

#[tokio::test]
async fn git_gets_nothing_of_an_account_that_was_signed_out_while_its_credential_was_unsealed() {
    let world = World::new().await;
    let service = world.service();
    let account = connect_github(&service, true, TOKEN, None).await;
    let mut unsealing = world.keyring.hold_next_unseal();
    let git = service.git_credentials();
    let read = tokio::spawn(async move { git.get(&context("github.com", "example/project.git", "")).await });
    unsealing.entered().await;
    service.disconnect(&account.id).await.unwrap();
    unsealing.release();
    let failed = read.await.unwrap().unwrap_err();
    assert_eq!(
        failure(&failed),
        (ErrorCode::HostingAuth, "The account is no longer connected.".to_owned())
    );
    assert!(!shown(&failed).contains(TOKEN));
}

/// The names of the files in the profile directory.
fn files(world: &World) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(world.directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn saved_entries(world: &World) -> Vec<Value> {
    serde_json::from_str::<Value>(&world.credentials_text()).unwrap()["entries"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn a_session_only_account_is_never_written_and_a_saved_one_is_written_only_sealed() {
    let world = World::new().await;
    // The fixture's token file is not the service's: without it, the directory shows what the
    // service wrote.
    std::fs::remove_file(world.token_path()).unwrap();
    let service = world.service();
    let session = connect_github(&service, false, SESSION_TOKEN, None).await;
    service.use_for_git(&session.id).await.unwrap();
    service
        .git_credentials()
        .get(&context("github.com", "example/project.git", ""))
        .await
        .unwrap();
    assert_eq!(files(&world), [] as [&str; 0]);

    world.provider.identity_once(Ok(identity("99", "second-user")));
    let saved = connect_github(&service, true, SAVED_TOKEN, None).await;
    assert_eq!(files(&world), ["credentials.json"]);
    let entries = saved_entries(&world);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["account"]["id"], json!(saved.id));
    assert_eq!(entries[0]["account"]["storage"], json!("keyring"));
    let leaks = |text: &str| {
        [SESSION_TOKEN, SAVED_TOKEN].iter().any(|secret| {
            text.contains(secret) || text.contains(&base64::engine::general_purpose::STANDARD.encode(secret))
        })
    };
    assert!(!leaks(&world.credentials_text()));
    assert!(!world.credentials_text().contains(&session.id));

    // Changing the order of the accounts rewrites the store: still without the session account.
    service.use_for_git(&saved.id).await.unwrap();
    service.use_for_git(&session.id).await.unwrap();
    assert_eq!(saved_entries(&world).len(), 1);
    assert!(!world.credentials_text().contains(&session.id));
    assert!(!leaks(&world.credentials_text()));
    let restarted = world.service();
    let listed = restarted.list().await.unwrap();
    assert_eq!(
        listed
            .accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        [saved.id.as_str()]
    );
    assert_eq!(
        restarted
            .git_credentials()
            .get(&context("github.com", "example/project.git", ""))
            .await
            .unwrap(),
        credential("second-user", SAVED_TOKEN)
    );

    // A saved account that becomes session-only leaves the store.
    world.provider.identity_once(Ok(identity("99", "second-user")));
    connect_github(&service, false, "replacement_synthetic_token", Some(&saved.id)).await;
    assert!(saved_entries(&world).is_empty());
    assert_eq!(files(&world), ["credentials.json"]);
    assert!(world.service().list().await.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn a_saved_token_is_useless_without_the_key_and_the_account_can_still_be_forgotten() {
    let world = World::new().await;
    let service = world.service();
    let account = connect_github(&service, true, SAVED_TOKEN, None).await;
    // The same file under another key: the account is listed, and its token cannot be read.
    let other = Arc::new(KeyringEncryption::new(Arc::new(MemoryKeyProvider::new())));
    let stranger = HostingService::new(HostingServiceOptions {
        store: HostingAccountStore::new(world.credentials_path(), other),
        ..world.options()
    });
    assert_eq!(stranger.list().await.unwrap().accounts.len(), 1);
    let error = stranger
        .git_credentials()
        .get(&context("github.com", "example/project.git", ""))
        .await
        .unwrap_err();
    assert_eq!(failure(&error).0, ErrorCode::Unavailable);
    assert!(!shown(&error).contains(SAVED_TOKEN));
    assert!(world.provider.repository_calls().is_empty());
    refused(
        stranger
            .list_repositories(1, repositories_request(&account.id, 1))
            .await,
        ErrorCode::Unavailable,
        "",
    );
    assert!(world.provider.repository_calls().is_empty());
    stranger.disconnect(&account.id).await.unwrap();
    assert!(saved_entries(&world).is_empty());
}
