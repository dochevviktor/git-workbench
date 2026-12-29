//! The hosting provider interface, its contract types, and the GitHub implementation.
//!
//! A provider receives an access token and sends it to exactly one origin over fixed paths. Nothing
//! a server returns can redirect that token: redirects are refused by the transport, `Link` headers
//! are only inspected for the presence of a next page, and URLs inside payloads are compared with
//! expected values but never requested. Failures are reduced to a small set of fixed messages, so
//! no transport error, response body or URL (any of which may contain a secret) reaches a caller.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::clock::{system_clock, Clock};
use crate::error::{Error, ErrorCode, Result};
use crate::http::{HttpError, HttpRequest, HttpResponse, SharedHttp};
use crate::ipc::strict;
use crate::ipc::validate::{check, max_items, Validate, Validation};
use crate::text::contract_len;

use super::http::{
    array, boolean, encode_uri_component, epoch_millis, field, has_next_relation, header, integer, is_iso_datetime,
    is_rate_limited, js_number, js_trim, json_body, nullable_string, object, parse_http_date, positive_integer,
    require, string, Shape, Unsupported, HOSTING_JSON_LIMIT, HOSTING_TIMEOUT, HOSTING_USER_AGENT, MAX_SAFE_INTEGER,
};

/// `hostingProviderSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HostingProviderId {
    #[serde(rename = "gitea")]
    Gitea,
    #[serde(rename = "github")]
    GitHub,
    #[serde(rename = "github-enterprise")]
    GitHubEnterprise,
    #[serde(rename = "gitlab")]
    GitLab,
    #[serde(rename = "gitlab-server")]
    GitLabServer,
    #[serde(rename = "bitbucket")]
    Bitbucket,
    #[serde(rename = "bitbucket-server")]
    BitbucketServer,
}

/// The providers whose issues, pull requests and notifications can be listed.
pub const HOSTING_ACTIVITY_PROVIDERS: [HostingProviderId; 2] =
    [HostingProviderId::GitHub, HostingProviderId::GitHubEnterprise];

impl HostingProviderId {
    /// The identifier as the contract spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            HostingProviderId::Gitea => "gitea",
            HostingProviderId::GitHub => "github",
            HostingProviderId::GitHubEnterprise => "github-enterprise",
            HostingProviderId::GitLab => "gitlab",
            HostingProviderId::GitLabServer => "gitlab-server",
            HostingProviderId::Bitbucket => "bitbucket",
            HostingProviderId::BitbucketServer => "bitbucket-server",
        }
    }

    /// The product name shown to the user.
    pub fn name(self) -> &'static str {
        match self {
            HostingProviderId::Gitea => "Gitea",
            HostingProviderId::GitHub => "GitHub",
            HostingProviderId::GitHubEnterprise => "GitHub Enterprise",
            HostingProviderId::GitLab => "GitLab",
            HostingProviderId::GitLabServer => "GitLab Server",
            HostingProviderId::Bitbucket => "Bitbucket",
            HostingProviderId::BitbucketServer => "Bitbucket Server",
        }
    }

    pub fn is_gitlab(self) -> bool {
        matches!(self, HostingProviderId::GitLab | HostingProviderId::GitLabServer)
    }

    pub fn is_bitbucket(self) -> bool {
        matches!(self, HostingProviderId::Bitbucket | HostingProviderId::BitbucketServer)
    }

    /// Whether the address of the service is fixed, so an account carries no server URL of its own.
    pub fn is_cloud(self) -> bool {
        matches!(
            self,
            HostingProviderId::GitHub | HostingProviderId::GitLab | HostingProviderId::Bitbucket
        )
    }

    pub fn supports_activity(self) -> bool {
        HOSTING_ACTIVITY_PROVIDERS.contains(&self)
    }
}

impl std::fmt::Display for HostingProviderId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The contract's account, repository and item identifier: 1 to 100 of `A-Z a-z 0-9 _ -`.
pub fn is_hosting_identifier(value: &str) -> bool {
    (1..=100).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// The contract's account login: 1 to 100 of `A-Z a-z 0-9 _ . -`.
pub fn is_hosting_login(value: &str) -> bool {
    (1..=100).contains(&value.len()) && is_login_text(value)
}

fn is_login_text(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

static SERVER_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://(?:[A-Za-z0-9.-]+|\[[A-Fa-f0-9:]+\])(?::[0-9]{1,5})?(?:/[A-Za-z0-9_-][A-Za-z0-9_.-]*)*/?$")
        .expect("the server URL pattern is valid")
});

/// `hostingServerUrlSchema`: an HTTPS address without credentials, query or fragment, whose path
/// segments cannot be `.` or `..`. Canonical form and destination policy are decided by
/// [`hosting_server`](super::server_provider::hosting_server).
pub fn is_hosting_server_url(value: &str) -> bool {
    contract_len(value) <= 500 && SERVER_URL.is_match(value)
}

/// `hostedRepositorySchema.shape.fullName`: two or more `/`-separated segments of
/// `A-Z a-z 0-9 _ ~ . -`, none of them `.` or `..`, 3 to 500 characters in all.
pub fn is_hosted_repository_name(value: &str) -> bool {
    if !(3..=500).contains(&value.len()) {
        return false;
    }
    let mut segments = 0;
    for segment in value.split('/') {
        let allowed = !segment.is_empty()
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'~' | b'.' | b'-'));
        if !allowed || segment == "." || segment == ".." {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

/// `hostedRepositorySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostedRepository {
    pub id: String,
    pub full_name: String,
    pub private: bool,
    pub archived: bool,
}

impl Validate for HostedRepository {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.id), "hosted repository id")?;
        check(is_hosted_repository_name(&self.full_name), "hosted repository name")
    }
}

/// `hostedRepositoriesSchema`: one page of an account's repositories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostedRepositories {
    pub repositories: Vec<HostedRepository>,
    pub page: u32,
    #[serde(deserialize_with = "strict::nullable")]
    pub next_page: Option<u32>,
}

/// A page number the contract accepts: 1 to 10,000.
pub(super) fn is_page(page: u32) -> bool {
    (1..=10_000).contains(&page)
}

impl Validate for HostedRepositories {
    fn validate(&self) -> Validation {
        max_items(&self.repositories, 100, "hosted repositories")?;
        self.repositories.validate()?;
        check(is_page(self.page), "hosted repositories page")?;
        check(self.next_page.is_none_or(is_page), "hosted repositories next page")
    }
}

/// The notifications variant of `hostingActivityRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingNotificationsRequest {
    pub account_id: String,
    pub page: u32,
    pub all: bool,
    pub participating: bool,
}

/// `state` of an issue or pull-request search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostingActivityStateFilter {
    Open,
    Closed,
    All,
}

/// The issues and pull-requests variant of `hostingActivityRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingActivitySearch {
    pub account_id: String,
    pub repository_id: String,
    pub page: u32,
    pub state: HostingActivityStateFilter,
    pub author: String,
    pub assignee: String,
    pub text: String,
}

/// `hostingActivityRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum HostingActivityRequest {
    Notifications(HostingNotificationsRequest),
    Issues(HostingActivitySearch),
    PullRequests(HostingActivitySearch),
}

impl HostingActivityRequest {
    pub fn account_id(&self) -> &str {
        match self {
            HostingActivityRequest::Notifications(request) => &request.account_id,
            HostingActivityRequest::Issues(search) | HostingActivityRequest::PullRequests(search) => &search.account_id,
        }
    }

    pub fn page(&self) -> u32 {
        match self {
            HostingActivityRequest::Notifications(request) => request.page,
            HostingActivityRequest::Issues(search) | HostingActivityRequest::PullRequests(search) => search.page,
        }
    }

    /// The search of an issues or pull-requests request.
    pub fn search(&self) -> Option<&HostingActivitySearch> {
        match self {
            HostingActivityRequest::Notifications(_) => None,
            HostingActivityRequest::Issues(search) | HostingActivityRequest::PullRequests(search) => Some(search),
        }
    }

    /// The `kind` as the contract spells it: `notifications`, `issues` or `pull-requests`.
    pub fn kind(&self) -> &'static str {
        match self {
            HostingActivityRequest::Notifications(_) => "notifications",
            HostingActivityRequest::Issues(_) => "issues",
            HostingActivityRequest::PullRequests(_) => "pull-requests",
        }
    }
}

fn is_login_filter(value: &str) -> bool {
    value.len() <= 100 && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

impl Validate for HostingNotificationsRequest {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check(is_page(self.page), "hosting activity page")
    }
}

impl Validate for HostingActivitySearch {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check(is_hosting_identifier(&self.repository_id), "hosted repository id")?;
        // The search API serves at most ten pages of one hundred results.
        check((1..=10).contains(&self.page), "hosting activity page")?;
        check(is_login_filter(&self.author), "hosting activity author")?;
        check(is_login_filter(&self.assignee), "hosting activity assignee")?;
        check(
            contract_len(&self.text) <= 200
                && !self
                    .text
                    .chars()
                    .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '"' | '\\')),
            "hosting activity text",
        )
    }
}

impl Validate for HostingActivityRequest {
    fn validate(&self) -> Validation {
        match self {
            HostingActivityRequest::Notifications(request) => request.validate(),
            HostingActivityRequest::Issues(search) | HostingActivityRequest::PullRequests(search) => search.validate(),
        }
    }
}

/// `kind` of `hostingActivityItemSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostingActivityKind {
    Issue,
    PullRequest,
    Notification,
}

/// `state` of `hostingActivityItemSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostingActivityState {
    Open,
    Closed,
    Merged,
}

/// `hostingActivityItemSchema`: an issue, a pull request or a notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingActivityItem {
    pub id: String,
    pub repository: String,
    pub title: String,
    pub kind: HostingActivityKind,
    #[serde(deserialize_with = "strict::nullable")]
    pub number: Option<u64>,
    #[serde(deserialize_with = "strict::nullable")]
    pub state: Option<HostingActivityState>,
    pub updated_at: String,
    pub unread: bool,
    pub reason: String,
}

impl Validate for HostingActivityItem {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.id), "hosting activity item id")?;
        check(
            is_hosted_repository_name(&self.repository),
            "hosting activity repository",
        )?;
        check(contract_len(&self.title) <= 1024, "hosting activity title")?;
        check(
            self.number
                .is_none_or(|number| number >= 1 && number <= MAX_SAFE_INTEGER as u64),
            "hosting activity number",
        )?;
        check(is_iso_datetime(&self.updated_at), "hosting activity time")?;
        check(contract_len(&self.reason) <= 100, "hosting activity reason")
    }
}

/// `hostingActivityPageSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingActivityPage {
    pub items: Vec<HostingActivityItem>,
    pub page: u32,
    #[serde(deserialize_with = "strict::nullable")]
    pub next_page: Option<u32>,
    pub limited: bool,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub recent_searches: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub preferences_error: Option<String>,
}

impl Validate for HostingActivityPage {
    fn validate(&self) -> Validation {
        max_items(&self.items, 100, "hosting activity items")?;
        self.items.validate()?;
        check(is_page(self.page), "hosting activity page")?;
        check(self.next_page.is_none_or(is_page), "hosting activity next page")?;
        if let Some(searches) = &self.recent_searches {
            max_items(searches, 10, "hosting recent searches")?;
            check(
                searches.iter().all(|search| contract_len(search) <= 200),
                "hosting recent search",
            )?;
        }
        check(
            self.preferences_error
                .as_deref()
                .is_none_or(|message| contract_len(message) <= 500),
            "hosting preferences error",
        )
    }
}

/// The account a token belongs to, as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostingIdentity {
    /// The provider's stable identifier of the user.
    pub id: String,
    pub login: String,
}

/// One hosting service: who a token belongs to, which repositories it can reach, and what is
/// happening in them.
///
/// Every failure is an expected error (`HOSTING_AUTH`, `HOSTING_RATE_LIMIT`, `UNAVAILABLE`,
/// `STALE_SNAPSHOT`) with a fixed message, except a request that violates the contract, which is an
/// internal error. `cancel` stops the request; the provider adds its own ten-second deadline.
#[async_trait]
pub trait HostingProvider: Send + Sync {
    fn id(&self) -> HostingProviderId;

    /// Seconds the server asked clients to leave between notification polls, if it said so.
    fn notification_poll_interval(&self) -> Option<u64> {
        None
    }

    /// The time (milliseconds since the Unix epoch) before which the server refuses another
    /// notification poll, if it set one. Zero means no such time.
    fn notification_retry_at(&self) -> Option<i64> {
        None
    }

    async fn identity(&self, token: &str, cancel: &CancellationToken) -> Result<HostingIdentity>;

    async fn repositories(&self, token: &str, page: u32, cancel: &CancellationToken) -> Result<HostedRepositories>;

    /// `repository` is the full name of the repository an issue or pull-request search is scoped
    /// to; notifications take none.
    async fn activity(
        &self,
        token: &str,
        request: &HostingActivityRequest,
        repository: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<HostingActivityPage>;
}

fn invalid_response() -> Error {
    Error::unavailable("GitHub returned an unsupported or oversized response.")
}

static NOTIFICATION_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9-]+/[A-Za-z0-9_.-]+)/(issues|pulls)/([1-9][0-9]*)$")
        .expect("the notification subject pattern is valid")
});

/// GitHub and GitHub Enterprise.
///
/// Fixed origin and paths: neither API payload URLs nor Link headers can receive credentials.
pub struct GitHubProvider {
    transport: SharedHttp,
    id: HostingProviderId,
    api: String,
    clock: Clock,
    notification_poll_interval: AtomicU64,
    notification_retry_at: AtomicI64,
}

impl GitHubProvider {
    /// github.com.
    pub fn new(transport: SharedHttp) -> Self {
        Self::with_api(transport, HostingProviderId::GitHub, "https://api.github.com")
    }

    /// A provider for another API root, such as `https://enterprise.example/api/v3`. The root is
    /// used as given and must come from [`hosting_server`](super::server_provider::hosting_server).
    pub fn with_api(transport: SharedHttp, id: HostingProviderId, api: impl Into<String>) -> Self {
        Self {
            transport,
            id,
            api: api.into(),
            clock: system_clock(),
            notification_poll_interval: AtomicU64::new(60),
            notification_retry_at: AtomicI64::new(0),
        }
    }

    /// Uses `clock` to turn the server's retry delays into points in time.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    async fn get(&self, path: &str, token: &str, cancel: &CancellationToken) -> Result<(Value, HttpResponse)> {
        // Never propagate transport errors, response bodies or URLs: they may contain secrets.
        let unavailable = || {
            Error::unavailable(if cancel.is_cancelled() {
                "The hosting request was cancelled."
            } else {
                "GitHub is unavailable, timed out, or returned an invalid response. Check your connection."
            })
        };
        let request = HttpRequest::get(format!("{}{path}", self.api))
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", HOSTING_USER_AGENT)
            .timeout(HOSTING_TIMEOUT)
            .max_body_bytes(HOSTING_JSON_LIMIT)
            .cancel(Some(cancel.clone()));
        let response = match self.transport.send(request).await {
            Ok(response) => response,
            Err(HttpError::BodyTooLarge) => return Err(invalid_response()),
            Err(_) => return Err(unavailable()),
        };
        if path.starts_with("/notifications?") {
            self.record_notification_limits(&response);
        }
        if response.status == 401 {
            return Err(Error::expected(
                ErrorCode::HostingAuth,
                "The GitHub token expired or was revoked. Update the token in Accounts.",
            ));
        }
        if is_rate_limited(&response) {
            return Err(Error::expected(
                ErrorCode::HostingRateLimit,
                "GitHub rate limit reached. Wait before refreshing.",
            ));
        }
        if response.status == 403 {
            return Err(Error::expected(
                ErrorCode::HostingAuth,
                "GitHub denied access. Check token permissions and organization SSO authorization.",
            ));
        }
        if !response.ok() {
            return Err(Error::unavailable(
                "GitHub could not complete the request. Try again later.",
            ));
        }
        // A status that never carries a body, or a body past the limit, is not a supported answer.
        if matches!(response.status, 204 | 205) || response.body.len() > HOSTING_JSON_LIMIT {
            return Err(invalid_response());
        }
        let body = json_body(&response).ok_or_else(unavailable)?;
        Ok((body, response))
    }

    /// Remembers what the notifications endpoint said about polling: the interval it wants, and
    /// after a refusal the time before which it will not answer.
    fn record_notification_limits(&self, response: &HttpResponse) {
        let interval = js_number(header(response, "x-poll-interval").as_deref().unwrap_or(""));
        if interval.fract() == 0.0 && interval > 0.0 && interval <= 86_400.0 {
            self.notification_poll_interval
                .store(interval as u64, Ordering::Relaxed);
        }
        if response.status != 429 && response.status != 403 {
            return;
        }
        let now = epoch_millis(&self.clock) as f64;
        let retry_at = match header(response, "retry-after") {
            Some(retry) if !retry.is_empty() && retry.bytes().all(|byte| byte.is_ascii_digit()) => {
                now + js_number(&retry) * 1000.0
            }
            Some(retry) if !retry.is_empty() => parse_http_date(&retry).unwrap_or(f64::NAN),
            _ => f64::NAN,
        };
        let reset_at = js_number(header(response, "x-ratelimit-reset").as_deref().unwrap_or("")) * 1000.0;
        let maximum = now + 86_400_000.0;
        for value in [retry_at, reset_at] {
            if value.is_finite() && value > now && value <= maximum {
                // Rounded up: never earlier than the server asked.
                self.notification_retry_at
                    .fetch_max(value.ceil() as i64, Ordering::Relaxed);
            }
        }
    }

    async fn notifications(
        &self,
        token: &str,
        request: &HostingNotificationsRequest,
        cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        let path = format!(
            "/notifications?per_page=100&page={}&all={}&participating={}",
            request.page, request.all, request.participating
        );
        let (body, response) = self.get(&path, token, cancel).await?;
        let items = self
            .notification_items(&body)
            .map_err(|Unsupported| invalid_response())?;
        Ok(HostingActivityPage {
            items,
            page: request.page,
            next_page: (has_next_relation(header(&response, "link").as_deref().unwrap_or("")) && request.page < 10_000)
                .then(|| request.page + 1),
            limited: false,
            recent_searches: None,
            preferences_error: None,
        })
    }

    fn notification_items(&self, body: &Value) -> Shape<Vec<HostingActivityItem>> {
        let prefix = format!("{}/repos/", self.api);
        array(body, 100)?
            .iter()
            .map(|value| {
                let item = object(value)?;
                let id = string(item, "id")?;
                require(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))?;
                let unread = boolean(item, "unread")?;
                let reason = string(item, "reason")?;
                require(contract_len(reason) <= 100)?;
                let updated_at = string(item, "updated_at")?;
                require(is_iso_datetime(updated_at))?;
                let repository = string(object(field(item, "repository")?)?, "full_name")?;
                require(is_hosted_repository_name(repository))?;
                let subject = object(field(item, "subject")?)?;
                let title = string(subject, "title")?;
                require(contract_len(title) <= 1024)?;
                let subject_type = string(subject, "type")?;
                let subject_url = nullable_string(subject, "url")?;

                // Recognize only exact GitHub subject paths. Unknown subjects open the repository's inbox.
                let subject_path = subject_url
                    .and_then(|url| url.strip_prefix(prefix.as_str()))
                    .unwrap_or("");
                let target = NOTIFICATION_SUBJECT.captures(subject_path).and_then(|captures| {
                    let kind = match (&captures[2], subject_type) {
                        ("issues", "Issue") => HostingActivityKind::Issue,
                        ("pulls", "PullRequest") => HostingActivityKind::PullRequest,
                        _ => return None,
                    };
                    let number = captures[3]
                        .parse::<u64>()
                        .ok()
                        .filter(|number| *number <= MAX_SAFE_INTEGER as u64)?;
                    (&captures[1] == repository).then_some((kind, number))
                });
                Ok(HostingActivityItem {
                    id: format!("notification-{id}"),
                    repository: repository.to_owned(),
                    title: title.to_owned(),
                    kind: target.map_or(HostingActivityKind::Notification, |(kind, _)| kind),
                    number: target.map(|(_, number)| number),
                    state: None,
                    updated_at: updated_at.to_owned(),
                    unread,
                    reason: reason.to_owned(),
                })
            })
            .collect()
    }

    async fn search(
        &self,
        token: &str,
        kind: HostingActivityKind,
        request: &HostingActivitySearch,
        repository: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        let repository = repository
            .filter(|name| is_hosted_repository_name(name))
            .ok_or_else(|| Error::internal("A hosting activity search requires a valid repository name."))?;
        let pull_requests = kind == HostingActivityKind::PullRequest;
        let mut query = vec![
            format!("repo:{repository}"),
            if pull_requests { "is:pr" } else { "is:issue" }.to_owned(),
        ];
        match request.state {
            HostingActivityStateFilter::Open => query.push("is:open".to_owned()),
            HostingActivityStateFilter::Closed => query.push("is:closed".to_owned()),
            HostingActivityStateFilter::All => {}
        }
        if !request.author.is_empty() {
            query.push(format!("author:{}", request.author));
        }
        if !request.assignee.is_empty() {
            query.push(format!("assignee:{}", request.assignee));
        }
        let text = js_trim(&request.text);
        if !text.is_empty() {
            query.push(format!("\"{text}\" in:title"));
        }
        let path = format!(
            "/search/issues?per_page=100&page={}&sort=updated&order=desc&q={}",
            request.page,
            encode_uri_component(&query.join(" "))
        );
        let (body, _) = self.get(&path, token, cancel).await?;
        let (items, total_count, incomplete_results) = self
            .search_items(&body, kind, repository)
            .map_err(|Unsupported| invalid_response())?;
        Ok(HostingActivityPage {
            items,
            page: request.page,
            next_page: (request.page < 10 && i64::from(request.page) * 100 < total_count).then(|| request.page + 1),
            limited: incomplete_results || total_count > 1000,
            recent_searches: None,
            preferences_error: None,
        })
    }

    fn search_items(
        &self,
        body: &Value,
        kind: HostingActivityKind,
        repository: &str,
    ) -> Shape<(Vec<HostingActivityItem>, i64, bool)> {
        let result = object(body)?;
        let total_count = integer(result, "total_count")?;
        require(total_count >= 0)?;
        let incomplete_results = boolean(result, "incomplete_results")?;
        let expected_repository = format!("{}/repos/{repository}", self.api);
        let items = array(field(result, "items")?, 100)?
            .iter()
            .map(|value| {
                let item = object(value)?;
                let id = positive_integer(item, "id")?;
                let number = positive_integer(item, "number")?;
                let title = string(item, "title")?;
                require(contract_len(title) <= 1024)?;
                let state = match string(item, "state")? {
                    "open" => HostingActivityState::Open,
                    "closed" => HostingActivityState::Closed,
                    _ => return Err(Unsupported),
                };
                let updated_at = string(item, "updated_at")?;
                require(is_iso_datetime(updated_at))?;
                let repository_url = string(item, "repository_url")?;
                let pull_request = match item.get("pull_request") {
                    None => None,
                    Some(value) => Some(object(value)?),
                };
                let merged = match pull_request.and_then(|pull_request| pull_request.get("merged_at")) {
                    None | Some(Value::Null) => false,
                    Some(Value::String(merged_at)) => !merged_at.is_empty(),
                    Some(_) => return Err(Unsupported),
                };
                // A result from another repository, or of the other kind, means the search was not
                // the one that was asked for.
                require(
                    repository_url == expected_repository
                        && pull_request.is_some() == (kind == HostingActivityKind::PullRequest),
                )?;
                Ok(HostingActivityItem {
                    id: format!("item-{id}"),
                    repository: repository.to_owned(),
                    title: title.to_owned(),
                    kind,
                    number: Some(number),
                    state: Some(if merged { HostingActivityState::Merged } else { state }),
                    updated_at: updated_at.to_owned(),
                    unread: false,
                    reason: String::new(),
                })
            })
            .collect::<Shape<Vec<_>>>()?;
        Ok((items, total_count, incomplete_results))
    }
}

#[async_trait]
impl HostingProvider for GitHubProvider {
    fn id(&self) -> HostingProviderId {
        self.id
    }

    fn notification_poll_interval(&self) -> Option<u64> {
        Some(self.notification_poll_interval.load(Ordering::Relaxed))
    }

    fn notification_retry_at(&self) -> Option<i64> {
        Some(self.notification_retry_at.load(Ordering::Relaxed))
    }

    async fn identity(&self, token: &str, cancel: &CancellationToken) -> Result<HostingIdentity> {
        let (body, _) = self.get("/user", token, cancel).await?;
        let parsed = (|| {
            let user = object(&body)?;
            let id = positive_integer(user, "id")?;
            let login = string(user, "login")?;
            require(
                (1..=100).contains(&login.len())
                    && login.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            )?;
            Ok(HostingIdentity {
                id: id.to_string(),
                login: login.to_owned(),
            })
        })();
        parsed.map_err(|Unsupported| invalid_response())
    }

    async fn repositories(&self, token: &str, page: u32, cancel: &CancellationToken) -> Result<HostedRepositories> {
        if !is_page(page) {
            return Err(invalid_response());
        }
        let (body, response) = self
            .get(
                &format!("/user/repos?per_page=100&sort=full_name&direction=asc&page={page}"),
                token,
                cancel,
            )
            .await?;
        let repositories = array(&body, 100)
            .and_then(|items| {
                items
                    .iter()
                    .map(|value| {
                        let repository = object(value)?;
                        let id = positive_integer(repository, "id")?;
                        let full_name = string(repository, "full_name")?;
                        require(is_hosted_repository_name(full_name))?;
                        Ok(HostedRepository {
                            id: id.to_string(),
                            full_name: full_name.to_owned(),
                            private: boolean(repository, "private")?,
                            archived: boolean(repository, "archived")?,
                        })
                    })
                    .collect::<Shape<Vec<_>>>()
            })
            .map_err(|Unsupported| invalid_response())?;
        // Only the presence of the next relation matters; never follow a server-supplied URL.
        let has_next = has_next_relation(header(&response, "link").as_deref().unwrap_or(""));
        Ok(HostedRepositories {
            repositories,
            page,
            next_page: (has_next && page < 10_000).then(|| page + 1),
        })
    }

    async fn activity(
        &self,
        token: &str,
        request: &HostingActivityRequest,
        repository: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<HostingActivityPage> {
        request
            .validate()
            .map_err(|invalid| Error::internal(format!("The hosting activity request is not valid: {}.", invalid.0)))?;
        match request {
            HostingActivityRequest::Notifications(request) => self.notifications(token, request, cancel).await,
            HostingActivityRequest::Issues(search) => {
                self.search(token, HostingActivityKind::Issue, search, repository, cancel)
                    .await
            }
            HostingActivityRequest::PullRequests(search) => {
                self.search(token, HostingActivityKind::PullRequest, search, repository, cancel)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests;
