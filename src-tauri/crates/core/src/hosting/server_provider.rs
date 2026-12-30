//! GitLab, Gitea, Bitbucket and the self-hosted editions of each.
//!
//! The server address of a self-hosted account is chosen by the user, so it is canonicalized and
//! checked once by [`hosting_server`] and every request goes to that origin over fixed API paths.
//! As with GitHub, redirects are refused, bodies are bounded, pagination URLs the server supplies
//! are never requested, and failures carry fixed messages only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::clock::Clock;
use crate::error::{Error, ErrorCode, Result};
use crate::http::{HttpRequest, HttpResponse, SharedHttp};

use super::github_provider::{
    is_hosted_repository_name, is_hosting_server_url, is_page, GitHubProvider, HostedRepositories, HostedRepository,
    HostingActivityPage, HostingActivityRequest, HostingIdentity, HostingProvider, HostingProviderId,
};
use super::http::{
    array, boolean, decode_base64_lenient, encode_uri_component, field, has_next_relation, header, is_rate_limited,
    json_body, object, optional_boolean, optional_integer, optional_integer_between, optional_string, positive_integer,
    require, sha256_hex, skip_utf16, string, Shape, Unsupported, HOSTING_JSON_LIMIT, HOSTING_TIMEOUT,
    HOSTING_USER_AGENT,
};

/// The canonical web address of a provider: the fixed one of a cloud service, or the user's server
/// URL after validation, without a trailing slash.
///
/// A server URL must be HTTPS without credentials, query or fragment. GitHub Enterprise is always
/// installed at the server root, so a path is refused for it.
pub fn hosting_server(provider: HostingProviderId, server_url: Option<&str>) -> Result<String> {
    match provider {
        HostingProviderId::GitHub => return Ok("https://github.com".to_owned()),
        HostingProviderId::GitLab => return Ok("https://gitlab.com".to_owned()),
        HostingProviderId::Bitbucket => return Ok("https://bitbucket.org".to_owned()),
        _ => {}
    }
    let server_url = server_url
        .filter(|value| is_hosting_server_url(value))
        .ok_or_else(|| Error::invalid_request("Enter an HTTPS server URL without credentials, query or fragment."))?;
    let invalid =
        || Error::invalid_request("Enter a valid HTTPS server URL. GitHub Enterprise requires the server root.");
    let url = Url::parse(server_url).map_err(|_| invalid())?;
    let host = url.host_str().unwrap_or("");
    if host.is_empty() || host.ends_with('.') || (provider == HostingProviderId::GitHubEnterprise && url.path() != "/")
    {
        return Err(invalid());
    }
    let canonical = url.as_str();
    Ok(canonical.strip_suffix('/').unwrap_or(canonical).to_owned())
}

fn is_slug(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
}

fn is_login(value: &str) -> bool {
    value.len() <= 100 && is_slug(value, b"_.-")
}

fn cancelled_or(cancel: &CancellationToken, message: String) -> Error {
    Error::unavailable(if cancel.is_cancelled() {
        "The hosting request was cancelled.".to_owned()
    } else {
        message
    })
}

/// A JSON API on a user-selected server (GitLab, Gitea, or a GitHub-compatible API).
///
/// User-selected HTTPS destination, fixed API paths, bounded bodies and no redirects.
pub struct ServerHostingProvider {
    id: HostingProviderId,
    api: String,
    gitlab: bool,
    transport: SharedHttp,
}

impl ServerHostingProvider {
    /// Fails with `INVALID_REQUEST` when `server_url` is not an acceptable server address.
    pub fn new(id: HostingProviderId, server_url: Option<&str>, transport: SharedHttp) -> Result<Self> {
        let gitlab = id.is_gitlab();
        let root = if gitlab {
            "/api/v4"
        } else if id == HostingProviderId::Gitea {
            "/api/v1"
        } else {
            "/api/v3"
        };
        Ok(Self {
            id,
            api: format!("{}{root}", hosting_server(id, server_url)?),
            gitlab,
            transport,
        })
    }

    fn invalid(&self) -> Error {
        Error::unavailable("The server returned an unsupported or oversized response.")
    }

    async fn get(&self, path: &str, token: &str, cancel: &CancellationToken) -> Result<(Value, HttpResponse)> {
        let name = self.id.name();
        let unavailable = || {
            cancelled_or(
                cancel,
                format!(
                    "{name} is unavailable or returned an invalid response. Check the server URL, certificate and connection."
                ),
            )
        };
        let scheme = if self.id == HostingProviderId::Gitea {
            "token"
        } else {
            "Bearer"
        };
        let request = HttpRequest::get(format!("{}{path}", self.api))
            .header("Authorization", format!("{scheme} {token}"))
            .header("Accept", "application/json")
            .header("User-Agent", HOSTING_USER_AGENT)
            .timeout(HOSTING_TIMEOUT)
            .max_body_bytes(HOSTING_JSON_LIMIT)
            .cancel(Some(cancel.clone()));
        let response = self.transport.send(request).await.map_err(|_| unavailable())?;
        if is_rate_limited(&response) {
            return Err(Error::expected(
                ErrorCode::HostingRateLimit,
                format!("{name} rate limit reached. Wait before trying again."),
            ));
        }
        if response.status == 401 || response.status == 403 {
            return Err(Error::expected(
                ErrorCode::HostingAuth,
                format!("{name} denied access. Check the token, its permissions and any organization authorization."),
            ));
        }
        if !response.ok() {
            return Err(Error::unavailable(format!(
                "{name} could not complete the request. Check the server URL and connection."
            )));
        }
        let body = read_hosting_json(&response, HOSTING_JSON_LIMIT).ok_or_else(unavailable)?;
        Ok((body, response))
    }
}

#[async_trait]
impl HostingProvider for ServerHostingProvider {
    fn id(&self) -> HostingProviderId {
        self.id
    }

    async fn identity(&self, token: &str, cancel: &CancellationToken) -> Result<HostingIdentity> {
        let (body, _) = self.get("/user", token, cancel).await?;
        let parsed = (|| {
            let user = object(&body)?;
            let id = positive_integer(user, "id")?;
            let login = optional_string(user, "login")?;
            let username = optional_string(user, "username")?;
            let login = if self.gitlab { username } else { login }.ok_or(Unsupported)?;
            require(!login.is_empty() && is_login(login))?;
            Ok(HostingIdentity {
                id: id.to_string(),
                login: login.to_owned(),
            })
        })();
        parsed.map_err(|Unsupported| self.invalid())
    }

    async fn repositories(&self, token: &str, page: u32, cancel: &CancellationToken) -> Result<HostedRepositories> {
        if !is_page(page) {
            return Err(self.invalid());
        }
        let gitea = self.id == HostingProviderId::Gitea;
        let path = if self.gitlab {
            format!("/projects?membership=true&per_page=100&order_by=path&sort=asc&page={page}")
        } else {
            format!(
                "/user/repos?{}&page={page}",
                if gitea {
                    "limit=100"
                } else {
                    "per_page=100&sort=full_name&direction=asc"
                }
            )
        };
        let (body, response) = self.get(&path, token, cancel).await?;
        let repositories = array(&body, 100)
            .and_then(|items| {
                items
                    .iter()
                    .map(|value| {
                        let repository = object(value)?;
                        let id = positive_integer(repository, "id")?;
                        let full_name = optional_string(repository, "full_name")?;
                        let path_with_namespace = optional_string(repository, "path_with_namespace")?;
                        require(
                            full_name
                                .iter()
                                .chain(&path_with_namespace)
                                .all(|name| is_hosted_repository_name(name)),
                        )?;
                        let private = optional_boolean(repository, "private")?;
                        let visibility = optional_string(repository, "visibility")?;
                        require(visibility.is_none_or(|value| matches!(value, "public" | "internal" | "private")))?;
                        let archived = boolean(repository, "archived")?;
                        let (full_name, private) = if self.gitlab {
                            (path_with_namespace, visibility.map(|value| value != "public"))
                        } else {
                            (full_name, private)
                        };
                        Ok(HostedRepository {
                            id: id.to_string(),
                            full_name: full_name.ok_or(Unsupported)?.to_owned(),
                            private: private.ok_or(Unsupported)?,
                            archived,
                        })
                    })
                    .collect::<Shape<Vec<_>>>()
            })
            .map_err(|Unsupported| self.invalid())?;
        // Never follow provider-supplied Link URLs with a credential.
        let next = if self.gitlab {
            header(&response, "x-next-page").is_some_and(|value| !value.is_empty())
        } else {
            has_next_relation(header(&response, "link").as_deref().unwrap_or(""))
        };
        let more = next || (gitea && repositories.len() == 100);
        Ok(HostedRepositories {
            repositories,
            page,
            next_page: (page < 10_000 && more).then(|| page + 1),
        })
    }

    async fn activity(
        &self,
        _token: &str,
        _request: &HostingActivityRequest,
        _repository: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        Err(Error::unavailable(
            "Use the repository’s website to view activity for this provider.",
        ))
    }
}

/// Builds the provider for an account that is not on github.com: GitHub Enterprise speaks the
/// GitHub API under `/api/v3`, Bitbucket has its own client, everything else is a
/// [`ServerHostingProvider`].
pub fn create_hosting_provider(
    id: HostingProviderId,
    server: Option<&str>,
    transport: SharedHttp,
) -> Result<Arc<dyn HostingProvider>> {
    Ok(match id {
        HostingProviderId::GitHubEnterprise => Arc::new(GitHubProvider::with_api(
            transport,
            id,
            format!("{}/api/v3", hosting_server(id, server)?),
        )),
        HostingProviderId::Bitbucket | HostingProviderId::BitbucketServer => {
            Arc::new(BitbucketProvider::new(id, server, transport)?)
        }
        _ => Arc::new(ServerHostingProvider::new(id, server, transport)?),
    })
}

/// Creates the provider for a provider identifier and server URL.
pub type HostingProviderFactory =
    Arc<dyn Fn(HostingProviderId, Option<&str>) -> Result<Arc<dyn HostingProvider>> + Send + Sync>;

/// A [`HostingProviderFactory`] over [`create_hosting_provider`]. GitHub Enterprise providers read
/// the time from `clock`, so their retry deadlines agree with the service that schedules polls.
pub fn hosting_provider_factory(transport: SharedHttp, clock: Clock) -> HostingProviderFactory {
    Arc::new(move |id, server| {
        if id == HostingProviderId::GitHubEnterprise {
            let api = format!("{}/api/v3", hosting_server(id, server)?);
            return Ok(Arc::new(
                GitHubProvider::with_api(transport.clone(), id, api).with_clock(clock.clone()),
            ));
        }
        create_hosting_provider(id, server, transport.clone())
    })
}

/// Packs a Bitbucket user (an e-mail address or a user name) with its token.
///
/// The email/user is part of the encrypted credential, never a token-bearing URL or argument.
pub fn bitbucket_credential(username: &str, token: &str) -> String {
    use base64::Engine;
    format!(
        "basic:{}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{token}"))
    )
}

fn bitbucket_pair(credential: &str) -> String {
    String::from_utf8_lossy(&decode_base64_lenient(skip_utf16(credential, 6))).into_owned()
}

/// The token of a credential packed by [`bitbucket_credential`], which is the password Git sends.
pub fn bitbucket_password(credential: &str) -> String {
    let pair = bitbucket_pair(credential);
    pair.split_once(':')
        .map(|(_, password)| password.to_owned())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy)]
struct CloudCursor {
    workspace_page: u32,
    workspace_index: usize,
    repository_page: u32,
}

#[derive(Debug, Clone)]
struct Workspaces {
    slugs: Vec<String>,
    next: bool,
}

#[derive(Debug, Default)]
struct CloudState {
    cursors: HashMap<u32, CloudCursor>,
    workspaces: HashMap<u32, Workspaces>,
}

/// Continuation state per credential, oldest first. At most [`BITBUCKET_STATE_LIMIT`] are kept.
type Continuations<T> = Mutex<Vec<(String, Arc<Mutex<T>>)>>;

const BITBUCKET_STATE_LIMIT: usize = 20;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The state of `key`. The first page starts it over with `initial()`; a later page has to
/// continue what is known. A new credential evicts the oldest one once the limit is reached.
fn continuation<T>(
    states: &Continuations<T>,
    key: String,
    page: u32,
    initial: impl FnOnce() -> T,
) -> Result<Arc<Mutex<T>>> {
    let mut states = locked(states);
    let existing = states.iter().position(|(candidate, _)| *candidate == key);
    if page != 1 {
        return existing.map(|index| states[index].1.clone()).ok_or_else(stale_page);
    }
    Ok(match existing {
        Some(index) => {
            let state = Arc::new(Mutex::new(initial()));
            states[index].1 = state.clone();
            state
        }
        None => {
            if states.len() >= BITBUCKET_STATE_LIMIT {
                states.remove(0);
            }
            let state = Arc::new(Mutex::new(initial()));
            states.push((key, state.clone()));
            state
        }
    })
}

fn stale_page() -> Error {
    Error::stale_snapshot("Refresh repositories and use Next to load this page.")
}

/// Bitbucket Cloud and Bitbucket Server (Data Center).
///
/// Neither API pages by number, so the provider remembers where each listed page continues. That
/// memory belongs to one browsing session: page `n + 1` can be requested only after page `n`, and
/// asking for the first page starts over.
pub struct BitbucketProvider {
    id: HostingProviderId,
    api: String,
    transport: SharedHttp,
    pages: Continuations<CloudState>,
    server_offsets: Continuations<HashMap<u32, i64>>,
}

impl BitbucketProvider {
    /// `id` is `Bitbucket` or `BitbucketServer`. Fails with `INVALID_REQUEST` when the server URL of
    /// a Bitbucket Server account is not an acceptable server address.
    pub fn new(id: HostingProviderId, server: Option<&str>, transport: SharedHttp) -> Result<Self> {
        let api = match id {
            HostingProviderId::Bitbucket => "https://api.bitbucket.org/2.0".to_owned(),
            HostingProviderId::BitbucketServer => format!("{}/rest/api/latest", hosting_server(id, server)?),
            _ => {
                return Err(Error::internal(
                    "The Bitbucket provider serves Bitbucket accounts only.",
                ))
            }
        };
        Ok(Self {
            id,
            api,
            transport,
            pages: Mutex::new(Vec::new()),
            server_offsets: Mutex::new(Vec::new()),
        })
    }

    fn cloud(&self) -> bool {
        self.id == HostingProviderId::Bitbucket
    }

    fn invalid(&self) -> Error {
        Error::unavailable("Bitbucket returned an unsupported or oversized response.")
    }

    async fn get(&self, path: &str, credential: &str, cancel: &CancellationToken) -> Result<Value> {
        let unavailable = || {
            cancelled_or(
                cancel,
                "Bitbucket is unavailable or returned an invalid response. Check the connection and certificate."
                    .to_owned(),
            )
        };
        let request = HttpRequest::get(format!("{}{path}", self.api))
            .header("Authorization", format!("Basic {}", skip_utf16(credential, 6)))
            .header("Accept", "application/json")
            .header("User-Agent", HOSTING_USER_AGENT)
            .timeout(HOSTING_TIMEOUT)
            .max_body_bytes(HOSTING_JSON_LIMIT)
            .cancel(Some(cancel.clone()));
        let response = self.transport.send(request).await.map_err(|_| unavailable())?;
        if response.status == 429 || (response.status == 403 && response.has_header("retry-after")) {
            return Err(Error::expected(
                ErrorCode::HostingRateLimit,
                "Bitbucket rate limit reached. Wait before trying again.",
            ));
        }
        if response.status == 401 || response.status == 403 {
            return Err(Error::expected(
                ErrorCode::HostingAuth,
                if response.status == 403 && self.cloud() && path.starts_with("/user/workspaces?") {
                    "Bitbucket denied workspace access. Check read:workspace:bitbucket on your API token in Accounts."
                } else {
                    "Bitbucket denied access. Update the token and check its permissions."
                },
            ));
        }
        if !response.ok() {
            return Err(self.invalid());
        }
        read_hosting_json(&response, HOSTING_JSON_LIMIT).ok_or_else(unavailable)
    }

    async fn server_repositories(
        &self,
        token: &str,
        page: u32,
        cancel: &CancellationToken,
    ) -> Result<HostedRepositories> {
        let offsets = continuation(&self.server_offsets, sha256_hex(token), page, || {
            HashMap::from([(1, 0)])
        })?;
        let offset = locked(&offsets).get(&page).copied().ok_or_else(stale_page)?;
        let body = self
            .get(&format!("/repos?limit=100&start={offset}"), token, cancel)
            .await?;
        let parsed = (|| {
            let result = object(&body)?;
            let repositories = array(field(result, "values")?, 100)?
                .iter()
                .map(|value| {
                    let repository = object(value)?;
                    let id = positive_integer(repository, "id")?;
                    let slug = string(repository, "slug")?;
                    require(is_slug(slug, b"_.-"))?;
                    let key = string(object(field(repository, "project")?)?, "key")?;
                    require(is_slug(key, b"_~.-"))?;
                    let public = boolean(repository, "public")?;
                    let archived = optional_boolean(repository, "archived")?;
                    let full_name = format!("{key}/{slug}");
                    require(is_hosted_repository_name(&full_name))?;
                    Ok(HostedRepository {
                        id: format!("bb-{}", &sha256_hex(&id.to_string())[..32]),
                        full_name,
                        private: !public,
                        archived: archived.unwrap_or(false),
                    })
                })
                .collect::<Shape<Vec<_>>>()?;
            let is_last_page = boolean(result, "isLastPage")?;
            let next_page_start = optional_integer_between(result, "nextPageStart", 0, 999_999)?;
            Ok((repositories, is_last_page, next_page_start))
        })();
        let (repositories, is_last_page, next_page_start) = parsed.map_err(|Unsupported| self.invalid())?;
        // The next page exists only when the server names a start beyond this one.
        let next = next_page_start.filter(|start| !is_last_page && *start > offset && page < 10_000);
        if !is_last_page && next.is_none() {
            return Err(self.invalid());
        }
        if let Some(start) = next {
            locked(&offsets).insert(page + 1, start);
        }
        Ok(HostedRepositories {
            repositories,
            page,
            next_page: next.map(|_| page + 1),
        })
    }

    async fn cloud_repositories(
        &self,
        token: &str,
        page: u32,
        cancel: &CancellationToken,
    ) -> Result<HostedRepositories> {
        let state = continuation(&self.pages, sha256_hex(token), page, || CloudState {
            cursors: HashMap::from([(
                1,
                CloudCursor {
                    workspace_page: 1,
                    workspace_index: 0,
                    repository_page: 1,
                },
            )]),
            workspaces: HashMap::new(),
        })?;
        let mut cursor = locked(&state).cursors.get(&page).copied().ok_or_else(stale_page)?;
        // Visit one bounded workspace/repository page. Empty workspaces remain traversable with Next.
        let known = locked(&state).workspaces.get(&cursor.workspace_page).cloned();
        let workspaces = match known {
            Some(workspaces) => workspaces,
            None => {
                let body = self
                    .get(
                        &format!("/user/workspaces?pagelen=100&page={}", cursor.workspace_page),
                        token,
                        cancel,
                    )
                    .await?;
                let parsed = (|| {
                    let result = object(&body)?;
                    let slugs = array(field(result, "values")?, 100)?
                        .iter()
                        .map(|value| {
                            let slug = string(object(field(object(value)?, "workspace")?)?, "slug")?;
                            // The name becomes a segment of a path, where these two mean another place.
                            require(is_login(slug) && !matches!(slug, "." | ".."))?;
                            Ok(slug.to_owned())
                        })
                        .collect::<Shape<Vec<_>>>()?;
                    let next = optional_string(result, "next")?;
                    Ok(Workspaces {
                        slugs,
                        next: next.is_some_and(|next| !next.is_empty()),
                    })
                })();
                let workspaces = parsed.map_err(|Unsupported| self.invalid())?;
                locked(&state)
                    .workspaces
                    .insert(cursor.workspace_page, workspaces.clone());
                workspaces
            }
        };
        let Some(workspace) = workspaces.slugs.get(cursor.workspace_index) else {
            let more = workspaces.next && page < 10_000;
            if more {
                locked(&state).cursors.insert(
                    page + 1,
                    CloudCursor {
                        workspace_page: cursor.workspace_page + 1,
                        workspace_index: 0,
                        repository_page: 1,
                    },
                );
            }
            return Ok(HostedRepositories {
                repositories: Vec::new(),
                page,
                next_page: more.then(|| page + 1),
            });
        };
        let body = self
            .get(
                &format!(
                    "/repositories/{workspace}?role=member&pagelen=100&page={}",
                    cursor.repository_page
                ),
                token,
                cancel,
            )
            .await?;
        let parsed = (|| {
            let result = object(&body)?;
            let repositories = array(field(result, "values")?, 100)?
                .iter()
                .map(|value| {
                    let repository = object(value)?;
                    let uuid = string(repository, "uuid")?;
                    require((1..=100).contains(&crate::text::utf16_len(uuid)))?;
                    let full_name = string(repository, "full_name")?;
                    // A repository of another workspace means the listing is not the one requested.
                    require(
                        is_hosted_repository_name(full_name) && full_name.split('/').next() == Some(workspace.as_str()),
                    )?;
                    Ok(HostedRepository {
                        id: format!("bb-{}", &sha256_hex(uuid)[..32]),
                        full_name: full_name.to_owned(),
                        private: boolean(repository, "is_private")?,
                        archived: false,
                    })
                })
                .collect::<Shape<Vec<_>>>()?;
            let next = optional_string(result, "next")?;
            Ok((repositories, next.is_some_and(|next| !next.is_empty())))
        })();
        let (repositories, more_in_workspace) = parsed.map_err(|Unsupported| self.invalid())?;
        let mut next = true;
        if more_in_workspace {
            cursor.repository_page += 1;
        } else if cursor.workspace_index + 1 < workspaces.slugs.len() {
            cursor.workspace_index += 1;
            cursor.repository_page = 1;
        } else if workspaces.next {
            cursor.workspace_page += 1;
            cursor.workspace_index = 0;
            cursor.repository_page = 1;
        } else {
            next = false;
        }
        if next && page >= 10_000 {
            return Err(Error::unavailable(
                "The repository catalogue exceeds the 10,000-page limit.",
            ));
        }
        if next {
            locked(&state).cursors.insert(page + 1, cursor);
        }
        Ok(HostedRepositories {
            repositories,
            page,
            next_page: next.then(|| page + 1),
        })
    }
}

#[async_trait]
impl HostingProvider for BitbucketProvider {
    fn id(&self) -> HostingProviderId {
        self.id
    }

    async fn identity(&self, token: &str, cancel: &CancellationToken) -> Result<HostingIdentity> {
        let pair = bitbucket_pair(token);
        let username = pair.split(':').next().unwrap_or("");
        let path = if self.cloud() {
            "/user".to_owned()
        } else {
            format!("/users/{}", encode_uri_component(username))
        };
        let body = self.get(&path, token, cancel).await?;
        let parsed = (|| {
            let user = object(&body)?;
            let uuid = optional_string(user, "uuid")?;
            require(uuid.is_none_or(|uuid| crate::text::utf16_len(uuid) <= 100))?;
            let id = optional_integer(user, "id")?;
            let nickname = optional_string(user, "nickname")?;
            let name = optional_string(user, "name")?;
            let (id, nickname) = if self.cloud() {
                (uuid.unwrap_or("").to_owned(), nickname)
            } else {
                (id.map(|id| id.to_string()).unwrap_or_default(), name)
            };
            // A display nickname that cannot serve as a login is replaced by a stable alias.
            let login = match nickname {
                Some(nickname) if self.cloud() && !nickname.is_empty() && !(is_login(nickname)) => {
                    format!("bb-{}", &sha256_hex(&id)[..16])
                }
                Some(nickname) => nickname.to_owned(),
                None => String::new(),
            };
            require(!id.is_empty() && !login.is_empty() && is_login(&login))?;
            Ok(HostingIdentity { id, login })
        })();
        parsed.map_err(|Unsupported| self.invalid())
    }

    async fn repositories(&self, token: &str, page: u32, cancel: &CancellationToken) -> Result<HostedRepositories> {
        if !is_page(page) {
            return Err(self.invalid());
        }
        if self.cloud() {
            self.cloud_repositories(token, page, cancel).await
        } else {
            self.server_repositories(token, page, cancel).await
        }
    }

    async fn activity(
        &self,
        _token: &str,
        _request: &HostingActivityRequest,
        _repository: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        Err(Error::unavailable(
            "Open Bitbucket issues and pull requests in your browser.",
        ))
    }
}

/// The JSON document of a successful response, or `None` when it is missing, larger than `limit`
/// bytes or not JSON. The transport already refuses to read past the request's own limit; the
/// length is checked again here so the bound holds for any transport.
pub fn read_hosting_json(response: &HttpResponse, limit: usize) -> Option<Value> {
    if response.body.len() > limit {
        return None;
    }
    json_body(response)
}

#[cfg(test)]
mod tests;
