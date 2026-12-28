//! Accounts on GitLab, Gitea, GitHub Enterprise and Bitbucket: the real providers over a scripted
//! transport.

use base64::Engine;

use super::*;
use crate::hosting::github_provider::GitHubProvider;
use crate::hosting::server_provider::{BitbucketProvider, ServerHostingProvider};

const TOKEN: &str = "glpat-synthetic-token_value";
const BITBUCKET_TOKEN: &str = "synthetic-personal-token-p11";

/// A server that knows one user and one repository, whichever product it is asked to be.
pub(super) struct Server {
    pub(super) http: Arc<FakeHttp>,
    once: Arc<Mutex<VecDeque<Value>>>,
}

impl Server {
    pub(super) fn new() -> Self {
        let http = Arc::new(FakeHttp::new());
        let once: Arc<Mutex<VecDeque<Value>>> = Arc::default();
        let queue = once.clone();
        http.respond_with(move |request| {
            let body = match queue.lock().unwrap().pop_front() {
                Some(body) => body,
                None if request.url.ends_with("/user") => {
                    json!({ "id": 42, "login": "example", "username": "example" })
                }
                None => json!([{
                    "id": 12,
                    "full_name": "example/project",
                    "path_with_namespace": "group/subgroup/project",
                    "private": true,
                    "visibility": "private",
                    "archived": false,
                }]),
            };
            Some(Ok(HttpResponse::new(200).with_json(&body)))
        });
        Self { http, once }
    }

    /// Answers the next request with `body`, whatever it asks.
    pub(super) fn reply_once(&self, body: Value) {
        self.once.lock().unwrap().push_back(body);
    }

    /// The parts of a service whose providers all talk to this server.
    pub(super) fn options(&self, world: &World) -> HostingServiceOptions {
        let transport = self.http.clone();
        let provider_factory: HostingProviderFactory = Arc::new(move |id, server| {
            Ok(Arc::new(ServerHostingProvider::new(id, server, transport.clone())?) as Arc<dyn HostingProvider>)
        });
        HostingServiceOptions {
            github: Arc::new(GitHubProvider::new(self.http.clone())),
            provider_factory,
            ..world.options()
        }
    }

    /// A service whose providers all talk to this server.
    pub(super) fn service(&self, world: &World, oauth: Option<GitHubOAuth>) -> Arc<HostingService> {
        let mut options = self.options(world);
        if let Some(oauth) = oauth {
            options.oauth = oauth;
        }
        Arc::new(HostingService::new(options))
    }
}

/// The host of `url` as Git names it: with the port when the URL has one.
fn git_host(url: &Url) -> String {
    match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap()),
        None => url.host_str().unwrap().to_owned(),
    }
}

async fn validates_identity_lists_repositories_and_supplies_exact_host_git_credentials(
    provider: &str,
    server_url: Option<&str>,
    endpoint: &str,
    scheme: &str,
) {
    let world = World::without_keyring().await;
    let server = Server::new();
    let service = server.service(&world, None);
    let mut request = json!({ "provider": provider, "token": TOKEN, "remember": false });
    if let Some(server_url) = server_url {
        request["serverUrl"] = json!(server_url);
    }
    let account = service
        .connect_token(1, connect_request(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.provider.as_str(), provider);
    assert_eq!(account.login, "example");
    assert_eq!(account.authentication, Some(HostingAuthentication::Token));
    assert_eq!(account.storage, HostingStorage::Session);
    let last = server.http.requests().pop().unwrap();
    assert_eq!(last.url, endpoint);
    assert_eq!(
        last.header_value("Authorization"),
        Some(format!("{scheme} {TOKEN}").as_str())
    );

    let repositories = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let selection = clone_selection(&account.id, "12", HostingCloneProtocol::Https);
    let target = service.clone_target(1, &selection).unwrap();
    assert_eq!(target.name, "project");
    assert!(!target.url.contains(TOKEN));
    refused(service.clone_target(2, &selection), ErrorCode::StaleSnapshot, "Refresh");
    let url = Url::parse(&target.url).unwrap();
    let exact = context(&git_host(&url), &url.path()[1..], "example");
    let git = service.git_credentials();
    assert_eq!(git.get(&exact).await.unwrap(), credential("example", TOKEN));
    for changed in [
        CredentialContext {
            host: "other.example".to_owned(),
            ..exact.clone()
        },
        CredentialContext {
            host: format!("{}.evil.example", url.host_str().unwrap()),
            ..exact.clone()
        },
        CredentialContext {
            path: "../project.git".to_owned(),
            ..exact.clone()
        },
        CredentialContext {
            protocol: "http".to_owned(),
            ..exact.clone()
        },
    ] {
        assert_eq!(git.get(&changed).await.unwrap(), None, "{changed:?}");
    }
    if server_url.is_some_and(|server_url| server_url.ends_with("/lab") || server_url.ends_with("/git")) {
        let outside = CredentialContext {
            path: "outside/repo.git".to_owned(),
            ..exact.clone()
        };
        assert_eq!(git.get(&outside).await.unwrap(), None);
    }
    if provider.starts_with("gitlab") {
        assert_eq!(repositories.repositories[0].full_name, "group/subgroup/project");
        let merge_requests = service
            .repository_url(
                1,
                &HostingRepositoryRequest {
                    account_id: account.id.clone(),
                    repository_id: "12".to_owned(),
                    destination: HostedRepositoryDestination::PullRequests,
                },
            )
            .unwrap();
        assert!(merge_requests.contains("/group/subgroup/project/-/merge_requests"));
    }
    assert!(!serde_json::to_string(&service.list().await.unwrap())
        .unwrap()
        .contains(TOKEN));
    assert!(!world.credentials_path().exists());
    service.disconnect(&account.id).await.unwrap();
    assert_eq!(git.get(&exact).await.unwrap(), None);
}

#[tokio::test]
async fn validates_gitea_identity_lists_repositories_and_supplies_exact_host_git_credentials() {
    validates_identity_lists_repositories_and_supplies_exact_host_git_credentials(
        "gitea",
        Some("https://gitea.example/git"),
        "https://gitea.example/git/api/v1/user",
        "token",
    )
    .await;
}

#[tokio::test]
async fn validates_github_enterprise_identity_lists_repositories_and_supplies_exact_host_git_credentials() {
    validates_identity_lists_repositories_and_supplies_exact_host_git_credentials(
        "github-enterprise",
        Some("https://enterprise.example"),
        "https://enterprise.example/api/v3/user",
        "Bearer",
    )
    .await;
}

#[tokio::test]
async fn validates_gitlab_identity_lists_repositories_and_supplies_exact_host_git_credentials() {
    validates_identity_lists_repositories_and_supplies_exact_host_git_credentials(
        "gitlab",
        None,
        "https://gitlab.com/api/v4/user",
        "Bearer",
    )
    .await;
}

#[tokio::test]
async fn validates_gitlab_server_identity_lists_repositories_and_supplies_exact_host_git_credentials() {
    validates_identity_lists_repositories_and_supplies_exact_host_git_credentials(
        "gitlab-server",
        Some("https://git.example:8443/lab"),
        "https://git.example:8443/lab/api/v4/user",
        "Bearer",
    )
    .await;
}

#[tokio::test]
async fn isolates_identical_user_ids_across_servers_retains_a_working_token_after_failed_replacement_and_selects_server_defaults(
) {
    let world = World::without_keyring().await;
    let server = Server::new();
    let service = server.service(&world, None);
    let gitea = |server_url: &str, token: &str, account_id: Option<&str>| {
        let mut request = json!({ "provider": "gitea", "serverUrl": server_url, "token": token, "remember": false });
        if let Some(account_id) = account_id {
            request["accountId"] = json!(account_id);
        }
        service.connect_token(1, connect_request(request))
    };
    let first = gitea("https://one.example", TOKEN, None).await.unwrap().unwrap();
    let second = gitea("https://two.example", "second-synthetic-token", None)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first.id, second.id);
    server.reply_once(json!({ "id": 99, "login": "different" }));
    refused(
        gitea("https://one.example", "wrong-user-token", Some(&first.id)).await,
        ErrorCode::HostingAuth,
        "different account",
    );
    refused(
        gitea("https://two.example", TOKEN, Some(&first.id)).await,
        ErrorCode::InvalidRequest,
        "cannot change",
    );
    service.use_for_git(&second.id).await.unwrap();
    let git = service.git_credentials();
    assert_eq!(
        git.get(&context("one.example", "team/project.git", "")).await.unwrap(),
        credential("example", TOKEN)
    );
    assert_eq!(
        git.get(&context("two.example", "team/project.git", "")).await.unwrap(),
        credential("example", "second-synthetic-token")
    );
}

#[test]
fn rejects_credential_urls_non_https_destinations_and_cross_provider_field_combinations_before_transport() {
    for server_url in [
        "http://git.example",
        "https://user:secret@git.example",
        "https://git.example?token=private",
        "https://git.example/#fragment",
        "https://git.example/../other",
        "file:///etc/passwd",
    ] {
        assert!(
            !accepts_connect_request(
                json!({ "provider": "gitea", "serverUrl": server_url, "token": TOKEN, "remember": false })
            ),
            "{server_url}"
        );
        assert!(
            hosting_server(HostingProviderId::Gitea, Some(server_url)).is_err(),
            "{server_url}"
        );
    }
    refused(
        hosting_server(HostingProviderId::GitHubEnterprise, Some("https://git.example/subpath")),
        ErrorCode::InvalidRequest,
        "server root",
    );
    assert!(!accepts_connect_request(json!({
        "provider": "github",
        "serverUrl": "https://other.example",
        "token": TOKEN,
        "remember": false,
    })));
    assert!(!accepts_connect_request(
        json!({ "provider": "gitea", "token": TOKEN, "remember": false })
    ));
    assert!(!accepts_connect_request(
        json!({ "provider": "gitlab", "token": "private\nvalue", "remember": false })
    ));
}

/// A Bitbucket (cloud or server) with one user, one workspace and endless pages of one repository.
pub(super) fn bitbucket(id: HostingProviderId) -> Arc<FakeHttp> {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(move |request| {
        let url = Url::parse(&request.url).unwrap();
        let number = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map_or(0, |(_, value)| value.parse::<i64>().unwrap())
        };
        let path = url.path();
        let body = if path.ends_with("/user") {
            json!({ "uuid": "{user}", "nickname": "example" })
        } else if path.ends_with("/users/example") {
            json!({ "id": 42, "name": "example" })
        } else if path.ends_with("/user/workspaces") {
            json!({ "values": [{ "workspace": { "slug": "team" } }] })
        } else if id == HostingProviderId::Bitbucket {
            let page = number("page");
            json!({
                "values": [{ "uuid": format!("repo-{page}"), "full_name": format!("team/repo-{page}"), "is_private": true }],
                "next": format!("https://api.bitbucket.org/2.0/repositories/team?page={}", page + 1),
            })
        } else {
            let offset = number("start");
            json!({
                "values": [{
                    "id": offset + 1,
                    "project": { "key": "team" },
                    "slug": format!("repo-{}", offset / 100 + 1),
                    "public": false,
                }],
                "isLastPage": false,
                "nextPageStart": offset + 100,
            })
        };
        Some(Ok(HttpResponse::new(200).with_json(&body)))
    });
    http
}

/// A service whose accounts other than github.com are Bitbucket accounts served by `http`.
pub(super) fn bitbucket_service(world: &World, id: HostingProviderId, http: Arc<FakeHttp>) -> Arc<HostingService> {
    let provider_factory: HostingProviderFactory = Arc::new(move |_, server| {
        Ok(Arc::new(BitbucketProvider::new(id, server, http.clone())?) as Arc<dyn HostingProvider>)
    });
    Arc::new(HostingService::new(HostingServiceOptions {
        provider_factory,
        ..world.options()
    }))
}

/// Connects the Bitbucket account of `example` from window 1, for this session.
pub(super) async fn connect_bitbucket(service: &HostingService, id: HostingProviderId, token: &str) -> HostingAccount {
    let mut request = json!({ "provider": id.as_str(), "remember": false, "token": token });
    if id == HostingProviderId::Bitbucket {
        request["username"] = json!("example@email.test");
    } else {
        request["username"] = json!("example");
        request["serverUrl"] = json!("https://bb.example");
    }
    service
        .connect_token(1, connect_request(request))
        .await
        .unwrap()
        .unwrap()
}

async fn keeps_pagination_independent_for_each_browsing_owner_and_releases_it_on_cancel(id: HostingProviderId) {
    let world = World::new().await;
    let service = bitbucket_service(&world, id, bitbucket(id));
    let account = connect_bitbucket(&service, id, BITBUCKET_TOKEN).await;
    for page in [1, 2, 3] {
        service
            .list_repositories(1, repositories_request(&account.id, page))
            .await
            .unwrap();
    }
    service
        .list_repositories(2, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let fourth = service
        .list_repositories(1, repositories_request(&account.id, 4))
        .await
        .unwrap();
    assert_eq!(fourth.repositories[0].full_name, "team/repo-4");
    assert_eq!(fourth.page, 4);
    service.cancel(1);
    refused(
        service.list_repositories(1, repositories_request(&account.id, 4)).await,
        ErrorCode::StaleSnapshot,
        "",
    );
    let second = service
        .list_repositories(2, repositories_request(&account.id, 2))
        .await
        .unwrap();
    assert_eq!(second.repositories[0].full_name, "team/repo-2");
    assert_eq!(second.page, 2);
}

#[tokio::test]
async fn keeps_bitbucket_pagination_independent_for_each_browsing_owner_and_releases_it_on_cancel() {
    keeps_pagination_independent_for_each_browsing_owner_and_releases_it_on_cancel(HostingProviderId::Bitbucket).await;
}

#[tokio::test]
async fn keeps_bitbucket_server_pagination_independent_for_each_browsing_owner_and_releases_it_on_cancel() {
    keeps_pagination_independent_for_each_browsing_owner_and_releases_it_on_cancel(HostingProviderId::BitbucketServer)
        .await;
}

#[tokio::test]
async fn explains_the_distinct_bitbucket_workspace_scope_and_accepts_its_addition_through_token_replacement() {
    let world = World::new().await;
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        let url = Url::parse(&request.url).unwrap();
        let body = if url.path().ends_with("/user") {
            json!({ "uuid": "{user}", "nickname": "example" })
        } else if url.path().ends_with("/user/workspaces") {
            let authorization = request.header_value("Authorization").unwrap();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&authorization[6..])
                .unwrap();
            let decoded = String::from_utf8(decoded).unwrap();
            if decoded.split(':').nth(1) != Some("synthetic-with-workspace-scope") {
                return Some(Ok(HttpResponse::new(403).with_json(&json!({}))));
            }
            json!({ "values": [{ "workspace": { "slug": "team" } }] })
        } else {
            json!({ "values": [{ "uuid": "{repo}", "full_name": "team/repo", "is_private": true }] })
        };
        Some(Ok(HttpResponse::new(200).with_json(&body)))
    });
    let service = bitbucket_service(&world, HostingProviderId::Bitbucket, http);
    let account = connect_bitbucket(&service, HostingProviderId::Bitbucket, BITBUCKET_TOKEN).await;
    let error = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap_err();
    assert!(failure(&error).1.contains("read:workspace:bitbucket"));
    assert!(!shown(&error).contains(BITBUCKET_TOKEN));
    assert!(service
        .list()
        .await
        .unwrap()
        .accounts
        .iter()
        .any(|listed| listed.id == account.id));
    service
        .connect_token(
            1,
            connect_request(json!({
                "provider": "bitbucket",
                "remember": false,
                "username": "example@email.test",
                "accountId": account.id,
                "token": "synthetic-with-workspace-scope",
            })),
        )
        .await
        .unwrap();
    let listed = service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    assert_eq!(listed.repositories[0].full_name, "team/repo");
}
