use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::clock::system_clock;
use crate::http::{HttpError, HttpMethod};
use crate::ipc::validate::Validate;
use crate::testing::contract::sample;
use crate::testing::FakeHttp;

const TOKEN: &str = "glpat-synthetic-token_value";
const P11_TOKEN: &str = "synthetic-personal-token-p11";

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

fn ok(value: serde_json::Value) -> Option<std::result::Result<HttpResponse, HttpError>> {
    Some(Ok(HttpResponse::new(200).with_json(&value)))
}

/// Answers `/user` with an account and everything else with one repository in both API dialects.
fn server_fixture() -> Arc<FakeHttp> {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        if request.url.ends_with("/user") {
            return ok(json!({ "id": 42, "login": "example", "username": "example" }));
        }
        ok(json!([{
            "id": 12,
            "full_name": "example/project",
            "path_with_namespace": "group/subgroup/project",
            "private": true,
            "visibility": "private",
            "archived": false,
        }]))
    });
    http
}

fn query(url: &str, name: &str) -> Option<String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

#[tokio::test]
async fn validates_identity_and_lists_repositories_on_each_server_with_its_own_scheme() {
    use HostingProviderId::{GitHubEnterprise, GitLab, GitLabServer, Gitea};
    let cases = [
        (
            Gitea,
            Some("https://gitea.example/git"),
            "https://gitea.example/git/api/v1",
            "token",
            "/user/repos?limit=100&page=1",
        ),
        (
            GitHubEnterprise,
            Some("https://enterprise.example"),
            "https://enterprise.example/api/v3",
            "Bearer",
            "/user/repos?per_page=100&sort=full_name&direction=asc&page=1",
        ),
        (
            GitLab,
            None,
            "https://gitlab.com/api/v4",
            "Bearer",
            "/projects?membership=true&per_page=100&order_by=path&sort=asc&page=1",
        ),
        (
            GitLabServer,
            Some("https://git.example:8443/lab"),
            "https://git.example:8443/lab/api/v4",
            "Bearer",
            "/projects?membership=true&per_page=100&order_by=path&sort=asc&page=1",
        ),
    ];
    for (id, server, api, scheme, repositories_path) in cases {
        let http = server_fixture();
        let provider = create_hosting_provider(id, server, http.clone()).unwrap();
        assert_eq!(provider.id(), id);
        let identity = provider.identity(TOKEN, &cancel()).await.unwrap();
        assert_eq!(
            identity,
            HostingIdentity {
                id: "42".to_owned(),
                login: "example".to_owned()
            }
        );
        let repositories = provider.repositories(TOKEN, 1, &cancel()).await.unwrap();
        let sent = http.requests();
        assert_eq!(sent[0].url, format!("{api}/user"), "{id}");
        assert_eq!(sent[1].url, format!("{api}{repositories_path}"), "{id}");
        for request in &sent {
            assert_eq!(request.method, HttpMethod::Get);
            assert_eq!(
                request.header_value("Authorization"),
                Some(format!("{scheme} {TOKEN}").as_str())
            );
            assert_eq!(request.header_value("User-Agent"), Some("Git-Workbench"));
            assert_eq!(request.timeout, std::time::Duration::from_secs(10));
            assert_eq!(request.max_body_bytes, 4 * 1024 * 1024);
            assert_eq!(request.max_error_body_bytes, 0);
            assert!(request.cancel.is_some() && request.body.is_none());
        }
        let expected_name = if id.is_gitlab() {
            "group/subgroup/project"
        } else {
            "example/project"
        };
        assert_eq!(
            repositories,
            HostedRepositories {
                repositories: vec![HostedRepository {
                    id: "12".to_owned(),
                    full_name: expected_name.to_owned(),
                    private: true,
                    archived: false,
                }],
                page: 1,
                next_page: None,
            }
        );
        assert!(repositories.validate().is_ok());
        sample("hostedRepositoriesSchema", &repositories);
    }
}

#[tokio::test]
async fn an_enterprise_account_is_served_by_the_github_client() {
    let http = server_fixture();
    let provider = create_hosting_provider(
        HostingProviderId::GitHubEnterprise,
        Some("https://enterprise.example"),
        http.clone(),
    )
    .unwrap();
    provider.identity(TOKEN, &cancel()).await.unwrap();
    let sent = http.requests();
    assert_eq!(sent[0].header_value("Accept"), Some("application/vnd.github+json"));
    assert_eq!(sent[0].header_value("X-GitHub-Api-Version"), Some("2022-11-28"));
    // Only the GitHub client reports a notification polling interval.
    assert_eq!(provider.notification_poll_interval(), Some(60));
    assert_eq!(provider.notification_retry_at(), Some(0));

    let factory = hosting_provider_factory(http.clone(), system_clock());
    let enterprise = factory(HostingProviderId::GitHubEnterprise, Some("https://enterprise.example")).unwrap();
    assert_eq!(enterprise.id(), HostingProviderId::GitHubEnterprise);
    assert_eq!(enterprise.notification_poll_interval(), Some(60));
    let lab = factory(HostingProviderId::GitLabServer, Some("https://git.example/lab")).unwrap();
    assert_eq!(lab.id(), HostingProviderId::GitLabServer);
    assert_eq!(lab.notification_poll_interval(), None);
    assert_eq!(lab.notification_retry_at(), None);
    assert_eq!(
        factory(HostingProviderId::Bitbucket, None).unwrap().id(),
        HostingProviderId::Bitbucket
    );
    // A server address that is not acceptable never yields a provider.
    for (id, server) in [
        (
            HostingProviderId::GitHubEnterprise,
            Some("https://enterprise.example/subpath"),
        ),
        (HostingProviderId::Gitea, None),
        (HostingProviderId::BitbucketServer, Some("http://bb.example")),
    ] {
        let error = factory(id, server).err().expect("a refused server address");
        assert_eq!(failure(&error).0, ErrorCode::InvalidRequest);
        assert!(create_hosting_provider(id, server, http.clone()).is_err());
    }
}

#[test]
fn rejects_credential_urls_non_https_destinations_and_enterprise_subpaths_before_transport() {
    for server_url in [
        "http://git.example",
        "https://user:secret@git.example",
        "https://git.example?token=private",
        "https://git.example/#fragment",
        "https://git.example/../other",
        "file:///etc/passwd",
    ] {
        let error = hosting_server(HostingProviderId::Gitea, Some(server_url)).unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::InvalidRequest,
                "Enter an HTTPS server URL without credentials, query or fragment.".to_owned()
            ),
            "{server_url}"
        );
    }
    let error = hosting_server(HostingProviderId::GitHubEnterprise, Some("https://git.example/subpath")).unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::InvalidRequest,
            "Enter a valid HTTPS server URL. GitHub Enterprise requires the server root.".to_owned()
        )
    );
    assert!(failure(&error).1.contains("server root"));
    // A self-hosted provider without a server address is refused as well.
    for id in [
        HostingProviderId::Gitea,
        HostingProviderId::GitHubEnterprise,
        HostingProviderId::GitLabServer,
        HostingProviderId::BitbucketServer,
    ] {
        assert!(hosting_server(id, None).is_err(), "{id}");
    }
}

#[test]
fn server_addresses_are_canonical_and_cloud_addresses_are_fixed() {
    use HostingProviderId::{Bitbucket, BitbucketServer, GitHub, GitHubEnterprise, GitLab, GitLabServer, Gitea};
    // A cloud provider has one address, whatever a caller passes.
    for (id, address) in [
        (GitHub, "https://github.com"),
        (GitLab, "https://gitlab.com"),
        (Bitbucket, "https://bitbucket.org"),
    ] {
        assert_eq!(hosting_server(id, None).unwrap(), address);
        assert_eq!(hosting_server(id, Some("https://other.example")).unwrap(), address);
        assert_eq!(hosting_server(id, Some("not a url")).unwrap(), address);
    }
    for (id, input, canonical) in [
        (Gitea, "https://git.example", "https://git.example"),
        (Gitea, "https://git.example/", "https://git.example"),
        (Gitea, "https://GIT.Example:443/Lab/", "https://git.example/Lab"),
        (
            GitLabServer,
            "https://git.example:8443/lab",
            "https://git.example:8443/lab",
        ),
        (
            BitbucketServer,
            "https://bb.example/bitbucket/",
            "https://bb.example/bitbucket",
        ),
        (
            GitHubEnterprise,
            "https://enterprise.example/",
            "https://enterprise.example",
        ),
        (
            GitHubEnterprise,
            "https://Enterprise.example:8443",
            "https://enterprise.example:8443",
        ),
        (Gitea, "https://[::1]:8443/x", "https://[::1]:8443/x"),
        (Gitea, "https://a.b:0", "https://a.b:0"),
        (Gitea, "https://0x7f.1", "https://127.0.0.1"),
    ] {
        assert_eq!(hosting_server(id, Some(input)).unwrap(), canonical, "{input}");
    }
    // Accepted by the contract's pattern, refused as an address.
    for input in [
        "https://git.example.",
        "https://git.example:99999",
        "https://1.2.3.4.5",
        "https://[1:2:3:4:5:6:7:8:9]",
    ] {
        let error = hosting_server(Gitea, Some(input)).unwrap_err();
        assert_eq!(
            failure(&error).1,
            "Enter a valid HTTPS server URL. GitHub Enterprise requires the server root.",
            "{input}"
        );
    }
}

#[tokio::test]
async fn contains_provider_errors_and_rejects_malformed_and_oversized_responses() {
    let oversized = "x".repeat(4 * 1024 * 1024 + 1);
    let responses = [
        HttpResponse::new(401).with_json(&json!({ "error": TOKEN })),
        HttpResponse::new(200).with_json(&json!({ "id": 1, "username": "../unsafe" })),
        HttpResponse::new(200).with_body(oversized.clone()),
        HttpResponse::new(302).with_header("location", "https://other.example"),
    ];
    let expected = [
        (
            ErrorCode::HostingAuth,
            "GitLab denied access. Check the token, its permissions and any organization authorization.",
        ),
        (
            ErrorCode::Unavailable,
            "The server returned an unsupported or oversized response.",
        ),
        (
            ErrorCode::Unavailable,
            "GitLab is unavailable or returned an invalid response. Check the server URL, certificate and connection.",
        ),
        (
            ErrorCode::Unavailable,
            "GitLab could not complete the request. Check the server URL and connection.",
        ),
    ];
    for (response, (code, message)) in responses.into_iter().zip(expected) {
        // Once as a transport that enforces the size limit, once as one that does not.
        for enforcing in [true, false] {
            let http = Arc::new(FakeHttp::new());
            if enforcing {
                http.reply(response.clone());
            } else {
                let response = response.clone();
                http.respond_with(move |_| Some(Ok(response.clone())));
            }
            let provider = ServerHostingProvider::new(HostingProviderId::GitLab, None, http.clone()).unwrap();
            let error = provider.identity(TOKEN, &cancel()).await.unwrap_err();
            assert_eq!(failure(&error), (code, message.to_owned()));
            assert!(!printed(&error).contains(TOKEN));
            assert_eq!(http.request_count(), 1, "a redirect is never followed");
        }
    }
    // A redirect the transport itself refuses, and any other transport failure, say nothing either.
    for transport_error in [
        HttpError::Redirect,
        HttpError::Timeout,
        HttpError::Network(TOKEN.to_owned()),
        HttpError::InvalidRequest(TOKEN.to_owned()),
    ] {
        let http = Arc::new(FakeHttp::new());
        http.fail(transport_error);
        let provider = ServerHostingProvider::new(HostingProviderId::GitLab, None, http.clone()).unwrap();
        let error = provider.identity(TOKEN, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error), (expected[2].0, expected[2].1.to_owned()));
        assert!(!printed(&error).contains(TOKEN));
    }
}

#[tokio::test]
async fn server_failures_name_the_provider_and_distinguish_limits_from_refusals() {
    let cases = [
        (
            HttpResponse::new(429),
            ErrorCode::HostingRateLimit,
            "Gitea rate limit reached. Wait before trying again.",
        ),
        (
            HttpResponse::new(403).with_header("x-ratelimit-remaining", "0"),
            ErrorCode::HostingRateLimit,
            "Gitea rate limit reached. Wait before trying again.",
        ),
        (
            HttpResponse::new(403).with_header("retry-after", "5"),
            ErrorCode::HostingRateLimit,
            "Gitea rate limit reached. Wait before trying again.",
        ),
        (
            HttpResponse::new(403),
            ErrorCode::HostingAuth,
            "Gitea denied access. Check the token, its permissions and any organization authorization.",
        ),
        (
            HttpResponse::new(500),
            ErrorCode::Unavailable,
            "Gitea could not complete the request. Check the server URL and connection.",
        ),
        (
            HttpResponse::new(200).with_body("<html>"),
            ErrorCode::Unavailable,
            "Gitea is unavailable or returned an invalid response. Check the server URL, certificate and connection.",
        ),
    ];
    for (response, code, message) in cases {
        let http = Arc::new(FakeHttp::new());
        http.reply(response);
        let provider =
            ServerHostingProvider::new(HostingProviderId::Gitea, Some("https://tea.example"), http.clone()).unwrap();
        let error = provider.repositories(TOKEN, 1, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error), (code, message.to_owned()));
    }
    // Cancellation is reported as such, and activity is not offered for these servers.
    let http = Arc::new(FakeHttp::new());
    let provider =
        ServerHostingProvider::new(HostingProviderId::Gitea, Some("https://tea.example"), http.clone()).unwrap();
    let cancelled = cancel();
    cancelled.cancel();
    let error = provider.identity(TOKEN, &cancelled).await.unwrap_err();
    assert_eq!(failure(&error).1, "The hosting request was cancelled.");
    let request = HostingActivityRequest::Notifications(super::super::github_provider::HostingNotificationsRequest {
        account_id: "account".to_owned(),
        page: 1,
        all: false,
        participating: false,
    });
    let error = provider.activity(TOKEN, &request, None, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "Use the repository’s website to view activity for this provider.".to_owned()
        )
    );
    assert_eq!(http.request_count(), 0);
}

#[tokio::test]
async fn server_identities_and_repositories_follow_each_dialect_strictly() {
    let identity = |id: HostingProviderId, server: Option<&'static str>, body: serde_json::Value| async move {
        let http = Arc::new(FakeHttp::new());
        http.reply_json(200, body);
        ServerHostingProvider::new(id, server, http)
            .unwrap()
            .identity(TOKEN, &cancel())
            .await
    };
    let tea = Some("https://tea.example");
    // GitLab names the account in `username`, the others in `login`.
    assert!(
        identity(HostingProviderId::GitLab, None, json!({ "id": 1, "login": "example" }))
            .await
            .is_err()
    );
    assert!(
        identity(HostingProviderId::Gitea, tea, json!({ "id": 1, "username": "example" }))
            .await
            .is_err()
    );
    assert_eq!(
        identity(HostingProviderId::Gitea, tea, json!({ "id": 7, "login": "a.b_c-d" }))
            .await
            .unwrap()
            .login,
        "a.b_c-d"
    );
    for body in [
        json!({ "id": 0, "login": "example" }),
        json!({ "id": 1.5, "login": "example" }),
        json!({ "id": 1, "login": "" }),
        json!({ "id": 1, "login": null }),
        json!({ "id": 1, "login": "l".repeat(101) }),
        json!({ "id": 1, "login": "ex ample" }),
        json!({ "id": 1, "login": "example", "username": 5 }),
        json!([]),
    ] {
        let error = identity(HostingProviderId::Gitea, tea, body.clone()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "The server returned an unsupported or oversized response.",
            "{body}"
        );
    }

    let repositories = |id: HostingProviderId, server: Option<&'static str>, response: HttpResponse, page: u32| async move {
        let http = Arc::new(FakeHttp::new());
        http.reply(response);
        let outcome = ServerHostingProvider::new(id, server, http.clone())
            .unwrap()
            .repositories(TOKEN, page, &cancel())
            .await;
        (outcome, http.request_count())
    };
    let lab = |body: serde_json::Value| HttpResponse::new(200).with_json(&body);
    // GitLab: visibility decides privacy, and `x-next-page` announces the next page.
    let (page, _) = repositories(
        HostingProviderId::GitLab,
        None,
        lab(json!([
            { "id": 1, "path_with_namespace": "group/public", "visibility": "public", "archived": false },
            { "id": 2, "path_with_namespace": "group/internal", "visibility": "internal", "archived": true },
        ]))
        .with_header("x-next-page", "2")
        .with_header("link", "<https://evil.example/>; rel=\"next\""),
        1,
    )
    .await;
    let page = page.unwrap();
    assert_eq!(
        page.repositories
            .iter()
            .map(|repository| (repository.full_name.as_str(), repository.private, repository.archived))
            .collect::<Vec<_>>(),
        [("group/public", false, false), ("group/internal", true, true)]
    );
    assert_eq!(page.next_page, Some(2));
    sample("hostedRepositoriesSchema", &page);
    // An empty `x-next-page` means the last page; a Link header means nothing to GitLab.
    let (page, _) = repositories(
        HostingProviderId::GitLab,
        None,
        lab(json!([]))
            .with_header("x-next-page", "")
            .with_header("link", "<x>; rel=\"next\""),
        2,
    )
    .await;
    assert_eq!(page.unwrap().next_page, None);
    for body in [
        json!([{ "id": 1, "path_with_namespace": "group/project", "archived": false }]),
        json!([{ "id": 1, "full_name": "group/project", "private": true, "archived": false }]),
        json!([{ "id": 1, "path_with_namespace": "group/project", "visibility": "secret", "archived": false }]),
        json!([{ "id": 1, "path_with_namespace": "group/project", "visibility": "public" }]),
        json!([{ "id": 1, "path_with_namespace": "group/project", "visibility": "public", "archived": false, "full_name": "bad name" }]),
        json!([{ "id": 1, "path_with_namespace": "../project", "visibility": "public", "archived": false }]),
    ] {
        let (outcome, _) = repositories(HostingProviderId::GitLab, None, lab(body.clone()), 1).await;
        assert_eq!(
            failure(&outcome.unwrap_err()).1,
            "The server returned an unsupported or oversized response.",
            "{body}"
        );
    }
    // Gitea: a full page implies another one, with or without a Link header.
    let full: Vec<_> = (1..=100)
        .map(|id| json!({ "id": id, "full_name": format!("team/repo-{id}"), "private": false, "archived": false }))
        .collect();
    let (page, _) = repositories(HostingProviderId::Gitea, tea, lab(json!(full)), 4).await;
    let page = page.unwrap();
    assert_eq!((page.repositories.len(), page.page, page.next_page), (100, 4, Some(5)));
    sample("hostedRepositoriesSchema", &page);
    let (page, _) = repositories(HostingProviderId::Gitea, tea, lab(json!(full[..99])), 4).await;
    assert_eq!(page.unwrap().next_page, None);
    let (page, _) = repositories(
        HostingProviderId::Gitea,
        tea,
        lab(json!(full[..1])).with_header("link", "<https://evil.example/>; rel=\"next\""),
        4,
    )
    .await;
    assert_eq!(page.unwrap().next_page, Some(5));
    let (page, _) = repositories(HostingProviderId::Gitea, tea, lab(json!(full)), 10_000).await;
    assert_eq!(page.unwrap().next_page, None);
    let (outcome, _) = repositories(
        HostingProviderId::Gitea,
        tea,
        lab(json!([{ "id": 1, "full_name": "team/repo", "archived": false }])),
        1,
    )
    .await;
    assert!(outcome.is_err(), "privacy must be stated");
    // A page outside the contract's range is refused without a request.
    for page in [0, 10_001] {
        let (outcome, requests) = repositories(HostingProviderId::Gitea, tea, lab(json!([])), page).await;
        assert!(outcome.is_err());
        assert_eq!(requests, 0);
    }
}

fn bitbucket_user(request: &HttpRequest) -> Option<std::result::Result<HttpResponse, HttpError>> {
    let url = url::Url::parse(&request.url).unwrap();
    if url.path().ends_with("/user") {
        return ok(json!({ "uuid": "{user}", "nickname": "example" }));
    }
    if url.path().ends_with("/users/example") {
        return ok(json!({ "id": 42, "name": "example" }));
    }
    if url.path().ends_with("/user/workspaces") {
        return ok(json!({ "values": [{ "workspace": { "slug": "team" } }] }));
    }
    None
}

/// An endless catalogue: every page holds one repository named after its number.
fn endless(id: HostingProviderId) -> Arc<FakeHttp> {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(move |request| {
        if let Some(answer) = bitbucket_user(request) {
            return Some(answer);
        }
        if id == HostingProviderId::Bitbucket {
            let page: u32 = query(&request.url, "page").unwrap().parse().unwrap();
            return ok(json!({
                "values": [{ "uuid": format!("repo-{page}"), "full_name": format!("team/repo-{page}"), "is_private": true }],
                "next": format!("https://api.bitbucket.org/2.0/repositories/team?page={}", page + 1),
            }));
        }
        let offset: u32 = query(&request.url, "start").unwrap().parse().unwrap();
        ok(json!({
            "values": [{ "id": offset + 1, "project": { "key": "team" }, "slug": format!("repo-{}", offset / 100 + 1), "public": false }],
            "isLastPage": false,
            "nextPageStart": offset + 100,
        }))
    });
    http
}

#[tokio::test]
async fn keeps_bitbucket_pagination_independent_for_each_provider_instance() {
    for id in [HostingProviderId::Bitbucket, HostingProviderId::BitbucketServer] {
        let http = endless(id);
        let server = (id == HostingProviderId::BitbucketServer).then_some("https://bb.example");
        let username = if id == HostingProviderId::Bitbucket {
            "example@email.test"
        } else {
            "example"
        };
        let credential = bitbucket_credential(username, P11_TOKEN);
        // One provider per browsing owner, as the hosting service keeps them.
        let first = BitbucketProvider::new(id, server, http.clone()).unwrap();
        let second = BitbucketProvider::new(id, server, http.clone()).unwrap();
        assert_eq!(first.identity(&credential, &cancel()).await.unwrap().login, "example");
        for page in [1, 2, 3] {
            first.repositories(&credential, page, &cancel()).await.unwrap();
        }
        second.repositories(&credential, 1, &cancel()).await.unwrap();
        let fourth = first.repositories(&credential, 4, &cancel()).await.unwrap();
        assert_eq!(fourth.repositories[0].full_name, "team/repo-4");
        assert_eq!((fourth.page, fourth.next_page), (4, Some(5)));
        assert!(fourth.validate().is_ok());
        sample("hostedRepositoriesSchema", &fourth);
        // A provider that never listed the earlier pages cannot continue from them.
        let released = BitbucketProvider::new(id, server, http.clone()).unwrap();
        let error = released.repositories(&credential, 4, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::StaleSnapshot,
                "Refresh repositories and use Next to load this page.".to_owned()
            )
        );
        let page = second.repositories(&credential, 2, &cancel()).await.unwrap();
        assert_eq!(page.repositories[0].full_name, "team/repo-2");
        assert_eq!(page.page, 2);
        // The same holds for two credentials on one provider, and the first page starts over.
        let other = bitbucket_credential(username, "another-synthetic-token");
        assert!(first.repositories(&other, 2, &cancel()).await.is_err());
        first.repositories(&credential, 1, &cancel()).await.unwrap();
        assert!(first.repositories(&credential, 3, &cancel()).await.is_err());
        assert!(first.repositories(&credential, 2, &cancel()).await.is_ok());
    }
}

#[tokio::test]
async fn remembers_a_bounded_number_of_credentials() {
    let http = endless(HostingProviderId::BitbucketServer);
    let provider =
        BitbucketProvider::new(HostingProviderId::BitbucketServer, Some("https://bb.example"), http).unwrap();
    let credential = |index: usize| bitbucket_credential("example", &format!("synthetic-token-{index:02}"));
    for index in 0..20 {
        provider.repositories(&credential(index), 1, &cancel()).await.unwrap();
    }
    // Twenty credentials fit; all of them can continue.
    assert!(provider.repositories(&credential(0), 2, &cancel()).await.is_ok());
    // The twenty-first displaces the oldest, which must then start over.
    provider.repositories(&credential(20), 1, &cancel()).await.unwrap();
    let error = provider.repositories(&credential(0), 3, &cancel()).await.unwrap_err();
    assert_eq!(failure(&error).0, ErrorCode::StaleSnapshot);
    // That refused request displaced nobody: every other credential can still continue.
    assert!(provider.repositories(&credential(1), 2, &cancel()).await.is_ok());
    assert!(provider.repositories(&credential(3), 2, &cancel()).await.is_ok());
    assert!(provider.repositories(&credential(20), 2, &cancel()).await.is_ok());
    assert_eq!(locked(&provider.server_offsets).len(), 20);
}

#[tokio::test]
async fn explains_the_distinct_bitbucket_workspace_scope() {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        let url = url::Url::parse(&request.url).unwrap();
        if url.path().ends_with("/user") {
            return ok(json!({ "uuid": "{user}", "nickname": "example" }));
        }
        if url.path().ends_with("/user/workspaces") {
            let authorization = request.header_value("authorization").unwrap();
            let pair = String::from_utf8(decode_base64_lenient(&authorization[6..])).unwrap();
            if pair.split(':').nth(1) != Some("synthetic-with-workspace-scope") {
                return Some(Ok(HttpResponse::new(403).with_json(&json!({}))));
            }
            return ok(json!({ "values": [{ "workspace": { "slug": "team" } }] }));
        }
        ok(json!({ "values": [{ "uuid": "{repo}", "full_name": "team/repo", "is_private": true }] }))
    });
    let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
    let limited = bitbucket_credential("example@email.test", P11_TOKEN);
    provider.identity(&limited, &cancel()).await.unwrap();
    let error = provider.repositories(&limited, 1, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::HostingAuth,
            "Bitbucket denied workspace access. Check read:workspace:bitbucket on your API token in Accounts."
                .to_owned()
        )
    );
    let scoped = bitbucket_credential("example@email.test", "synthetic-with-workspace-scope");
    let page = provider.repositories(&scoped, 1, &cancel()).await.unwrap();
    assert_eq!(page.repositories[0].full_name, "team/repo");
    assert_eq!(page.next_page, None);
}

#[tokio::test]
async fn refuses_a_bitbucket_workspace_whose_name_is_a_step_in_a_path() {
    for name in [".", ".."] {
        let http = Arc::new(FakeHttp::new());
        http.respond_with(move |_| ok(json!({ "values": [{ "workspace": { "slug": name } }] })));
        let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
        let credential = bitbucket_credential("example@email.test", P11_TOKEN);
        let error = provider.repositories(&credential, 1, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::Unavailable,
                "Bitbucket returned an unsupported or oversized response.".to_owned()
            )
        );
        assert_eq!(http.request_count(), 1, "nothing is asked of {name}");
    }
}

#[tokio::test]
async fn pages_all_bitbucket_workspaces_shared_repositories_and_server_cursors_without_trusting_link_destinations() {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        let url = url::Url::parse(&request.url).unwrap();
        if url.path().ends_with("/user") {
            return ok(json!({ "uuid": "{user-uuid}", "nickname": "example" }));
        }
        if url.path().ends_with("/user/workspaces") {
            return ok(json!({
                "values": [{ "workspace": { "slug": "owned" } }, { "workspace": { "slug": "shared" } }],
            }));
        }
        let workspace = url.path().rsplit('/').next().unwrap().to_owned();
        let mut body = json!({
            "values": [{ "uuid": format!("{{{workspace}}}"), "full_name": format!("{workspace}/project"), "is_private": true }],
        });
        if workspace == "owned" && query(&request.url, "page").as_deref() == Some("1") {
            body["next"] = json!("https://evil.example/credential-target");
        }
        ok(body)
    });
    let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
    let credential = bitbucket_credential("example@email.test", P11_TOKEN);
    assert_eq!(
        provider.identity(&credential, &cancel()).await.unwrap(),
        HostingIdentity {
            id: "{user-uuid}".to_owned(),
            login: "example".to_owned()
        }
    );
    let first = provider.repositories(&credential, 1, &cancel()).await.unwrap();
    assert!(first.validate().is_ok());
    sample("hostedRepositoriesSchema", &first);
    let second = provider
        .repositories(&credential, first.next_page.unwrap(), &cancel())
        .await
        .unwrap();
    let third = provider
        .repositories(&credential, second.next_page.unwrap(), &cancel())
        .await
        .unwrap();
    assert_eq!(third.repositories[0].full_name, "shared/project");
    assert_eq!(third.next_page, None);
    sample("hostedRepositoriesSchema", &third);
    let requests = http.requests();
    assert!(requests
        .iter()
        .all(|request| request.url.starts_with("https://api.bitbucket.org/2.0/")));
    assert!(requests.iter().any(
        |request| request.url == "https://api.bitbucket.org/2.0/repositories/owned?role=member&pagelen=100&page=2"
    ));
    // The workspace list is fetched once and remembered for the following pages.
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.contains("/user/workspaces?"))
            .count(),
        1
    );
    let expected_authorization = format!("Basic {}", &credential[6..]);
    for request in &requests {
        assert_eq!(
            request.header_value("Authorization"),
            Some(expected_authorization.as_str())
        );
        assert_eq!(request.header_value("Accept"), Some("application/json"));
        assert_eq!(request.header_value("User-Agent"), Some("Git-Workbench"));
        assert!(!request.url.contains(P11_TOKEN) && !request.url.contains("email.test"));
    }
    // A repository identifier is derived, never the provider's own.
    assert_eq!(first.repositories[0].id, format!("bb-{}", &sha256_hex("{owned}")[..32]));
    assert!(!first.repositories[0].archived && first.repositories[0].private);

    let server_http = Arc::new(FakeHttp::new());
    server_http.respond_with(|request| {
        let offset = query(&request.url, "start").unwrap();
        let mut body = json!({
            "values": [{ "id": 1, "project": { "key": "PROJECT" }, "slug": "repo", "public": false }],
            "isLastPage": offset == "147",
        });
        if offset == "0" {
            body["nextPageStart"] = json!(147);
        }
        ok(body)
    });
    let server = BitbucketProvider::new(
        HostingProviderId::BitbucketServer,
        Some("https://bb.example/bitbucket"),
        server_http.clone(),
    )
    .unwrap();
    let first = server.repositories(&credential, 1, &cancel()).await.unwrap();
    assert_eq!(first.next_page, Some(2));
    assert_eq!(
        server.repositories(&credential, 2, &cancel()).await.unwrap().next_page,
        None
    );
    assert_eq!(
        server.repositories(&credential, 1, &cancel()).await.unwrap().next_page,
        Some(2)
    );
    assert_eq!(
        server_http
            .requests()
            .iter()
            .map(|request| request.url.as_str())
            .collect::<Vec<_>>(),
        [
            "https://bb.example/bitbucket/rest/api/latest/repos?limit=100&start=0",
            "https://bb.example/bitbucket/rest/api/latest/repos?limit=100&start=147",
            "https://bb.example/bitbucket/rest/api/latest/repos?limit=100&start=0",
        ]
    );
    assert_eq!(
        first.repositories,
        [HostedRepository {
            id: format!("bb-{}", &sha256_hex("1")[..32]),
            full_name: "PROJECT/repo".to_owned(),
            private: true,
            archived: false,
        }]
    );
    sample("hostedRepositoriesSchema", &first);
}

#[tokio::test]
async fn maps_bitbucket_failures_without_returning_provider_secrets() {
    for status in [401_u16, 403, 429, 500] {
        let http = Arc::new(FakeHttp::new());
        http.respond_with(move |_| Some(Ok(HttpResponse::new(status).with_json(&json!({ "message": P11_TOKEN })))));
        let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http).unwrap();
        let credential = bitbucket_credential("email@example.test", P11_TOKEN);
        let error = provider.identity(&credential, &cancel()).await.unwrap_err();
        let code = match status {
            429 => ErrorCode::HostingRateLimit,
            401 | 403 => ErrorCode::HostingAuth,
            _ => ErrorCode::Unavailable,
        };
        assert_eq!(failure(&error).0, code, "{status}");
        assert!(!printed(&error).contains(P11_TOKEN));
        let error = provider.repositories(&credential, 1, &cancel()).await.unwrap_err();
        assert!(!printed(&error).contains(P11_TOKEN));
        assert!(!printed(&error).contains(&credential[6..]));
    }
}

#[tokio::test]
async fn bitbucket_failure_messages_are_fixed_text() {
    let cases = [
        (
            HttpResponse::new(401),
            "Bitbucket denied access. Update the token and check its permissions.",
        ),
        (
            // Outside the workspace listing a refusal is an ordinary one.
            HttpResponse::new(403),
            "Bitbucket denied access. Update the token and check its permissions.",
        ),
        (
            HttpResponse::new(403).with_header("retry-after", "30"),
            "Bitbucket rate limit reached. Wait before trying again.",
        ),
        (
            // Bitbucket does not send the quota header, so it does not turn a refusal into a limit.
            HttpResponse::new(403).with_header("x-ratelimit-remaining", "0"),
            "Bitbucket denied access. Update the token and check its permissions.",
        ),
        (
            HttpResponse::new(502),
            "Bitbucket returned an unsupported or oversized response.",
        ),
        (
            HttpResponse::new(200).with_body("{"),
            "Bitbucket is unavailable or returned an invalid response. Check the connection and certificate.",
        ),
    ];
    for (response, message) in cases {
        let http = Arc::new(FakeHttp::new());
        http.reply(response);
        let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http).unwrap();
        let error = provider
            .identity(&bitbucket_credential("email@example.test", P11_TOKEN), &cancel())
            .await
            .unwrap_err();
        assert_eq!(failure(&error).1, message);
    }
    // On Bitbucket Server the workspace hint does not apply.
    let http = Arc::new(FakeHttp::new());
    http.reply(HttpResponse::new(403));
    let server = BitbucketProvider::new(
        HostingProviderId::BitbucketServer,
        Some("https://bb.example"),
        http.clone(),
    )
    .unwrap();
    let credential = bitbucket_credential("example", P11_TOKEN);
    let error = server.repositories(&credential, 1, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error).1,
        "Bitbucket denied access. Update the token and check its permissions."
    );
    let cancelled = cancel();
    cancelled.cancel();
    let error = server.identity(&credential, &cancelled).await.unwrap_err();
    assert_eq!(failure(&error).1, "The hosting request was cancelled.");
    let request = HostingActivityRequest::Notifications(super::super::github_provider::HostingNotificationsRequest {
        account_id: "account".to_owned(),
        page: 1,
        all: false,
        participating: false,
    });
    let error = server
        .activity(&credential, &request, None, &cancel())
        .await
        .unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "Open Bitbucket issues and pull requests in your browser.".to_owned()
        )
    );
    assert_eq!(http.request_count(), 1);
}

#[tokio::test]
async fn rejects_malformed_cross_workspace_and_oversized_responses_and_safe_server_policy_violations() {
    let http = Arc::new(FakeHttp::new());
    http.reply_json(200, json!({ "values": [{ "workspace": { "slug": "example" } }] }));
    http.reply_json(
        200,
        json!({ "values": [{ "uuid": "id", "full_name": "other/repo", "is_private": false }] }),
    );
    let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
    let credential = bitbucket_credential("email@example.test", P11_TOKEN);
    let error = provider.repositories(&credential, 1, &cancel()).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "Bitbucket returned an unsupported or oversized response.".to_owned()
        )
    );
    assert!(failure(&error).1.contains("unsupported"));
    let error = BitbucketProvider::new(
        HostingProviderId::BitbucketServer,
        Some("https://user:password@bb.example"),
        http.clone(),
    )
    .err()
    .expect("a server URL with credentials is refused");
    assert!(failure(&error).1.contains("HTTPS"));
    // The Bitbucket client serves Bitbucket accounts only.
    assert!(BitbucketProvider::new(HostingProviderId::GitLab, None, http.clone()).is_err());

    // An oversized listing is refused whether or not the transport enforces the limit.
    let oversized = format!("{{\"values\":[],\"pad\":\"{}\"}}", "x".repeat(4 * 1024 * 1024));
    for enforcing in [true, false] {
        let http = Arc::new(FakeHttp::new());
        if enforcing {
            http.reply(HttpResponse::new(200).with_body(oversized.clone()));
        } else {
            let oversized = oversized.clone();
            http.respond_with(move |_| Some(Ok(HttpResponse::new(200).with_body(oversized.clone()))));
        }
        let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http).unwrap();
        let error = provider.repositories(&credential, 1, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "Bitbucket is unavailable or returned an invalid response. Check the connection and certificate."
        );
    }
}

#[tokio::test]
async fn bitbucket_listings_are_checked_field_by_field() {
    let credential = bitbucket_credential("example", P11_TOKEN);
    let server = |body: serde_json::Value| {
        let credential = credential.clone();
        async move {
            let http = Arc::new(FakeHttp::new());
            http.reply_json(200, body);
            BitbucketProvider::new(HostingProviderId::BitbucketServer, Some("https://bb.example"), http)
                .unwrap()
                .repositories(&credential, 1, &cancel())
                .await
        }
    };
    let repository =
        json!({ "id": 5, "project": { "key": "~user" }, "slug": "re.po", "public": true, "archived": true });
    let listed = server(json!({ "values": [repository.clone()], "isLastPage": true }))
        .await
        .unwrap();
    assert_eq!(
        listed.repositories,
        [HostedRepository {
            id: format!("bb-{}", &sha256_hex("5")[..32]),
            full_name: "~user/re.po".to_owned(),
            private: false,
            archived: true,
        }]
    );
    sample("hostedRepositoriesSchema", &listed);
    let change = |pointer: &str, value: serde_json::Value| {
        let mut changed = repository.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        json!({ "values": [changed], "isLastPage": true })
    };
    for body in [
        change("/id", json!(0)),
        change("/slug", json!("re po")),
        change("/slug", json!("..")),
        change("/project/key", json!("a/b")),
        change("/project", json!("KEY")),
        change("/public", json!("no")),
        change("/archived", json!(null)),
        json!({ "values": [repository.clone()] }),
        json!({ "values": [repository.clone()], "isLastPage": "yes" }),
        // More pages are announced without a usable start.
        json!({ "values": [repository.clone()], "isLastPage": false }),
        json!({ "values": [repository.clone()], "isLastPage": false, "nextPageStart": 0 }),
        json!({ "values": [repository.clone()], "isLastPage": true, "nextPageStart": 1_000_000 }),
        json!({ "values": [repository.clone()], "isLastPage": true, "nextPageStart": -1 }),
        json!({ "values": vec![repository.clone(); 101], "isLastPage": true }),
        json!({ "isLastPage": true }),
        json!([]),
    ] {
        let error = server(body.clone()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "Bitbucket returned an unsupported or oversized response.",
            "{body}"
        );
    }
    // A start named on the last page is ignored, not followed.
    let last = server(json!({ "values": [], "isLastPage": true, "nextPageStart": 100 }))
        .await
        .unwrap();
    assert_eq!((last.repositories.len(), last.next_page), (0, None));
    sample("hostedRepositoriesSchema", &last);
}

#[tokio::test]
async fn bitbucket_cloud_walks_empty_workspaces_and_later_workspace_pages() {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        let url = url::Url::parse(&request.url).unwrap();
        if url.path().ends_with("/user/workspaces") {
            return match query(&request.url, "page").as_deref() {
                // The first page of workspaces is empty but announces another.
                Some("1") => ok(json!({ "values": [], "next": "https://evil.example/next" })),
                Some("2") => ok(json!({ "values": [{ "workspace": { "slug": "late" } }] })),
                _ => None,
            };
        }
        ok(json!({ "values": [] }))
    });
    let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
    let credential = bitbucket_credential("example@email.test", P11_TOKEN);
    let first = provider.repositories(&credential, 1, &cancel()).await.unwrap();
    assert_eq!((first.repositories.len(), first.next_page), (0, Some(2)));
    // The only workspace of the second page has no repositories and nothing follows it.
    let second = provider.repositories(&credential, 2, &cancel()).await.unwrap();
    assert_eq!((second.repositories.len(), second.next_page), (0, None));
    sample("hostedRepositoriesSchema", &second);
    assert!(provider.repositories(&credential, 3, &cancel()).await.is_err());
    assert_eq!(
        http.requests()
            .iter()
            .map(|request| request.url.trim_start_matches("https://api.bitbucket.org/2.0"))
            .collect::<Vec<_>>(),
        [
            "/user/workspaces?pagelen=100&page=1",
            "/user/workspaces?pagelen=100&page=2",
            "/repositories/late?role=member&pagelen=100&page=1",
        ]
    );
    // Malformed workspace and repository listings.
    for (workspaces, repositories) in [
        (
            json!({ "values": [{ "workspace": { "slug": "bad/slug" } }] }),
            json!({ "values": [] }),
        ),
        (
            json!({ "values": [{ "workspace": { "slug": "" } }] }),
            json!({ "values": [] }),
        ),
        (json!({ "values": [{ "slug": "team" }] }), json!({ "values": [] })),
        (json!({ "values": [], "next": null }), json!({ "values": [] })),
        (
            json!({ "values": [{ "workspace": { "slug": "team" } }] }),
            json!({ "values": [{ "uuid": "", "full_name": "team/repo", "is_private": true }] }),
        ),
        (
            json!({ "values": [{ "workspace": { "slug": "team" } }] }),
            json!({ "values": [{ "uuid": "u".repeat(101), "full_name": "team/repo", "is_private": true }] }),
        ),
        (
            json!({ "values": [{ "workspace": { "slug": "team" } }] }),
            json!({ "values": [{ "uuid": "id", "full_name": "team/repo" }] }),
        ),
        (
            json!({ "values": [{ "workspace": { "slug": "team" } }] }),
            json!({ "values": [{ "uuid": "id", "full_name": "team", "is_private": true }] }),
        ),
        (
            json!({ "values": [{ "workspace": { "slug": "team" } }] }),
            json!({ "values": [], "next": 2 }),
        ),
    ] {
        let http = Arc::new(FakeHttp::new());
        http.reply_json(200, workspaces.clone());
        http.reply_json(200, repositories.clone());
        let provider = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http).unwrap();
        let error = provider.repositories(&credential, 1, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "Bitbucket returned an unsupported or oversized response.",
            "{workspaces} {repositories}"
        );
    }
}

#[tokio::test]
async fn bitbucket_identities_use_the_packed_user_and_a_stable_alias_for_display_names() {
    let credential = bitbucket_credential("first.last", P11_TOKEN);
    let identity = |id: HostingProviderId, body: serde_json::Value| {
        let credential = credential.clone();
        async move {
            let http = Arc::new(FakeHttp::new());
            http.reply_json(200, body);
            let server = (id == HostingProviderId::BitbucketServer).then_some("https://bb.example");
            let outcome = BitbucketProvider::new(id, server, http.clone())
                .unwrap()
                .identity(&credential, &cancel())
                .await;
            (outcome, http.requests()[0].url.clone())
        }
    };
    use HostingProviderId::{Bitbucket, BitbucketServer};
    // Bitbucket Server is asked about the user named in the credential.
    let (found, url) = identity(BitbucketServer, json!({ "id": 42, "name": "first.last" })).await;
    assert_eq!(
        found.unwrap(),
        HostingIdentity {
            id: "42".to_owned(),
            login: "first.last".to_owned()
        }
    );
    assert_eq!(url, "https://bb.example/rest/api/latest/users/first.last");
    let spaced = bitbucket_credential("first last/../admin", P11_TOKEN);
    let http = Arc::new(FakeHttp::new());
    http.reply_json(200, json!({ "id": 42, "name": "first" }));
    BitbucketProvider::new(BitbucketServer, Some("https://bb.example"), http.clone())
        .unwrap()
        .identity(&spaced, &cancel())
        .await
        .unwrap();
    assert_eq!(
        http.requests()[0].url,
        "https://bb.example/rest/api/latest/users/first%20last%2F..%2Fadmin"
    );
    // Bitbucket Cloud: a nickname that is not a login becomes an alias derived from the user's id.
    let (found, url) = identity(Bitbucket, json!({ "uuid": "{user-uuid}", "nickname": "First Last" })).await;
    assert_eq!(url, "https://api.bitbucket.org/2.0/user");
    assert_eq!(
        found.unwrap(),
        HostingIdentity {
            id: "{user-uuid}".to_owned(),
            login: format!("bb-{}", &sha256_hex("{user-uuid}")[..16]),
        }
    );
    for (id, body) in [
        (Bitbucket, json!({ "nickname": "example" })),
        (Bitbucket, json!({ "uuid": "", "nickname": "example" })),
        (Bitbucket, json!({ "uuid": "{user}" })),
        (Bitbucket, json!({ "uuid": "{user}", "nickname": "" })),
        (Bitbucket, json!({ "uuid": "u".repeat(101), "nickname": "example" })),
        (Bitbucket, json!({ "uuid": "{user}", "nickname": null })),
        (BitbucketServer, json!({ "name": "example" })),
        (BitbucketServer, json!({ "id": 42 })),
        (BitbucketServer, json!({ "id": 42, "name": "First Last" })),
        (BitbucketServer, json!({ "id": "42", "name": "example" })),
        (BitbucketServer, json!({ "id": 4.5, "name": "example" })),
        (BitbucketServer, json!("example")),
    ] {
        let (outcome, _) = identity(id, body.clone()).await;
        assert_eq!(
            failure(&outcome.unwrap_err()).1,
            "Bitbucket returned an unsupported or oversized response.",
            "{id} {body}"
        );
    }
}

#[test]
fn a_bitbucket_credential_packs_the_user_with_the_token() {
    let credential = bitbucket_credential("email@example.test", P11_TOKEN);
    assert_eq!(
        credential,
        "basic:ZW1haWxAZXhhbXBsZS50ZXN0OnN5bnRoZXRpYy1wZXJzb25hbC10b2tlbi1wMTE="
    );
    assert_eq!(bitbucket_password(&credential), P11_TOKEN);
    // A token may itself contain a colon; only the first one separates the user.
    assert_eq!(
        bitbucket_password(&bitbucket_credential("user", "part:one:two")),
        "part:one:two"
    );
    // Malformed credentials yield nothing and never panic.
    for malformed in ["", "basic", "basic:", "basic:####", "basic:dXNlcg==", "é😀é😀"] {
        assert_eq!(bitbucket_password(malformed), "", "{malformed}");
    }
}

#[test]
fn hosting_json_is_bounded_and_strictly_json() {
    let response = HttpResponse::new(200).with_body("{\"a\":1}");
    assert_eq!(read_hosting_json(&response, 7), Some(json!({ "a": 1 })));
    assert_eq!(read_hosting_json(&response, 6), None);
    assert_eq!(read_hosting_json(&HttpResponse::new(200), 16), None);
    assert_eq!(
        read_hosting_json(&HttpResponse::new(200).with_body("\u{feff}{}"), 16),
        None
    );
    // Bytes that are not UTF-8 are replaced, as a decoded buffer would have them.
    assert_eq!(
        read_hosting_json(&HttpResponse::new(200).with_body(b"\"a\xffb\"".to_vec()), 16),
        Some(json!("a\u{fffd}b"))
    );
}

#[test]
fn server_addresses_are_read_as_a_browser_reads_them() {
    // Each address passes the contract's pattern. `None` marks one that is not a usable address;
    // the others are shown in canonical form: lower-case host, numeric hosts as dotted IPv4,
    // shortest IPv6, no default port and no trailing slash.
    let addresses = [
        ("https://xn--a", None),
        ("https://a..b", Some("https://a..b")),
        ("https://-a.example", Some("https://-a.example")),
        ("https://1.2.3", Some("https://1.2.0.3")),
        ("https://256.256.256.256", None),
        ("https://[::FFFF:0102:0304]:443/", Some("https://[::ffff:102:304]")),
        ("https://EXAMPLE.com:0443/path", Some("https://example.com/path")),
        ("https://example.com:65535", Some("https://example.com:65535")),
        ("https://example.com:65536", None),
        ("https://.", None),
        ("https://..", None),
        ("https://.example", Some("https://.example")),
        ("https://xn--nxasmq6b", Some("https://xn--nxasmq6b")),
        ("https://xn--", None),
        ("https://a.xn--b", None),
        ("https://0", Some("https://0.0.0.0")),
        ("https://1", Some("https://0.0.0.1")),
        ("https://4294967296", None),
        ("https://4294967295", Some("https://255.255.255.255")),
        ("https://09", None),
        ("https://a.1", None),
        ("https://a.0x1", None),
        ("https://1.2.3.4.", Some("https://1.2.3.4")),
        ("https://example.com/-/x", Some("https://example.com/-/x")),
        ("https://example.com/a/", Some("https://example.com/a")),
        ("https://example.com:443", Some("https://example.com")),
        ("https://example.com:080", Some("https://example.com:80")),
        ("https://[0:0:0:0:0:0:0:1]", Some("https://[::1]")),
        ("https://[::]", Some("https://[::]")),
        ("https://[1::2::3]", None),
        ("https://[:]", None),
        (
            "https://[1:2:3:4:5:6:7:8]:8443/x/",
            Some("https://[1:2:3:4:5:6:7:8]:8443/x"),
        ),
        ("https://a-.example", Some("https://a-.example")),
        ("https://a.example-", Some("https://a.example-")),
        ("https://0x.0x", Some("https://0.0.0.0")),
        ("https://1e3", Some("https://1e3")),
        ("https://0xffffffff", Some("https://255.255.255.255")),
        ("https://exa--mple.com", Some("https://exa--mple.com")),
        ("https://xn--80ak6aa92e.com", Some("https://xn--80ak6aa92e.com")),
        (
            "https://a.b.c.d.e.f.g.example.com",
            Some("https://a.b.c.d.e.f.g.example.com"),
        ),
        ("https://LOCALHOST", Some("https://localhost")),
        ("https://127.1", Some("https://127.0.0.1")),
        ("https://0177.1", Some("https://127.0.0.1")),
        ("https://1.2.3.256", None),
        ("https://999999999999999999999", None),
    ];
    for (input, expected) in addresses {
        let canonical = hosting_server(HostingProviderId::Gitea, Some(input));
        match expected {
            Some(expected) => assert_eq!(canonical.unwrap(), expected, "{input}"),
            None => assert_eq!(
                failure(&canonical.unwrap_err()).1,
                "Enter a valid HTTPS server URL. GitHub Enterprise requires the server root.",
                "{input}"
            ),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_never_answers_ends_at_the_deadline_or_on_cancellation() {
    let http = Arc::new(FakeHttp::new());
    http.stall().stall().stall().stall();
    let lab = ServerHostingProvider::new(
        HostingProviderId::GitLabServer,
        Some("https://git.example"),
        http.clone(),
    )
    .unwrap();
    let bitbucket = BitbucketProvider::new(HostingProviderId::Bitbucket, None, http.clone()).unwrap();
    let credential = bitbucket_credential("example@email.test", P11_TOKEN);

    let started = tokio::time::Instant::now();
    let error = lab.identity(TOKEN, &cancel()).await.unwrap_err();
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(10));
    assert_eq!(
        failure(&error).1,
        "GitLab Server is unavailable or returned an invalid response. Check the server URL, certificate and connection."
    );
    let error = bitbucket.identity(&credential, &cancel()).await.unwrap_err();
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(20));
    assert_eq!(
        failure(&error).1,
        "Bitbucket is unavailable or returned an invalid response. Check the connection and certificate."
    );

    // Cancelled while the requests are in flight.
    let signal = cancel();
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        signal.cancel();
    };
    let (first, second, ()) = tokio::join!(
        lab.repositories(TOKEN, 1, &signal),
        bitbucket.repositories(&credential, 1, &signal),
        stop
    );
    for outcome in [first, second] {
        assert_eq!(failure(&outcome.unwrap_err()).1, "The hosting request was cancelled.");
    }
    assert_eq!(http.request_count(), 4);
}
