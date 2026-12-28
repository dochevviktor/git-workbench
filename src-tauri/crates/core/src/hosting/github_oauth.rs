//! GitHub's OAuth device authorization flow and token renewal.
//!
//! The application is a public client: it has a registered client ID and no client secret. The
//! device code, the access token and the refresh token never leave this process except in a
//! request to `https://github.com`; redirects are refused, responses are bounded, and nothing a
//! response says (an error description, a URL) is passed on to a caller.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::clock::{system_clock, Clock};
use crate::error::{Error, ErrorCode, Result};
use crate::http::{HttpRequest, SharedHttp};
use crate::text::utf16_len;

use super::http::{
    decode_base64_lenient, epoch_millis, field, json_integer, object, optional_integer_between, optional_string,
    require, skip_utf16, string, Shape, Unsupported, HOSTING_TIMEOUT, HOSTING_USER_AGENT,
};
use super::server_provider::read_hosting_json;

/// Largest body accepted from an authorization endpoint.
const OAUTH_JSON_LIMIT: usize = 16_384;

/// A device authorization in progress. `device_code` is a secret that stays in the backend; the
/// user only ever sees `user_code`. Times are milliseconds since the Unix epoch.
#[derive(Clone, PartialEq, Eq)]
pub struct GitHubDeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub expires_at: i64,
    /// Seconds between polls, 1 to 60. GitHub may raise it while the user is deciding.
    pub interval: u32,
    pub next_poll_at: i64,
}

/// Never prints the device code.
impl std::fmt::Debug for GitHubDeviceAuthorization {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitHubDeviceAuthorization")
            .field("user_code", &self.user_code)
            .field("expires_at", &self.expires_at)
            .field("interval", &self.interval)
            .field("next_poll_at", &self.next_poll_at)
            .finish_non_exhaustive()
    }
}

/// An expiring access token with the refresh token that renews it. Times are milliseconds since
/// the Unix epoch. `client_id` records which registration issued the pair, because only that
/// registration can renew it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubOAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub refresh_expires_at: i64,
    pub client_id: String,
}

/// Never prints the tokens.
impl std::fmt::Debug for GitHubOAuthTokens {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitHubOAuthTokens")
            .field("expires_at", &self.expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

/// What a completed device authorization grants.
#[derive(Clone, PartialEq, Eq)]
pub enum GitHubOAuthGrant {
    /// An access token that does not expire.
    Token(String),
    /// An expiring access token and its refresh token.
    Expiring(GitHubOAuthTokens),
}

impl GitHubOAuthGrant {
    /// The access token to authenticate with now.
    pub fn access_token(&self) -> &str {
        match self {
            GitHubOAuthGrant::Token(token) => token,
            GitHubOAuthGrant::Expiring(tokens) => &tokens.access_token,
        }
    }
}

/// Never prints the tokens.
impl std::fmt::Debug for GitHubOAuthGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitHubOAuthGrant::Token(_) => formatter.write_str("Token(..)"),
            GitHubOAuthGrant::Expiring(tokens) => formatter.debug_tuple("Expiring").field(tokens).finish(),
        }
    }
}

/// A token or refresh token: 10 to 4096 printable ASCII characters without spaces.
fn is_secret(value: &str) -> bool {
    (10..=4096).contains(&value.len()) && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn valid_tokens(tokens: &GitHubOAuthTokens) -> bool {
    is_secret(&tokens.access_token)
        && is_secret(&tokens.refresh_token)
        && (1..=super::http::MAX_SAFE_INTEGER).contains(&tokens.expires_at)
        && (1..=super::http::MAX_SAFE_INTEGER).contains(&tokens.refresh_expires_at)
        && (5..=100).contains(&utf16_len(&tokens.client_id))
}

/// Packs a token pair into the single credential string an account stores: `oauth:` followed by
/// base64 JSON. Fails (as an internal error) only for a pair that breaks the bounds of the format.
pub fn encode_oauth_tokens(tokens: &GitHubOAuthTokens) -> Result<String> {
    use base64::Engine;
    if !valid_tokens(tokens) {
        return Err(Error::internal("The OAuth token pair is not valid."));
    }
    Ok(format!(
        "oauth:{}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(tokens)?)
    ))
}

/// Unpacks a credential written by [`encode_oauth_tokens`]. A credential that is not an OAuth pair
/// (a personal access token, a non-expiring OAuth token) yields `None`; one that claims to be and
/// cannot be read is a `HOSTING_AUTH` failure.
pub fn decode_oauth_tokens(credential: &str) -> Result<Option<GitHubOAuthTokens>> {
    if !credential.starts_with("oauth:") {
        return Ok(None);
    }
    let parsed = (|| {
        let text = String::from_utf8_lossy(&decode_base64_lenient(skip_utf16(credential, 6))).into_owned();
        let value: Value = serde_json::from_str(&text).map_err(|_| Unsupported)?;
        let map = object(&value)?;
        require(map.len() == 5)?;
        let integer = |key: &str| json_integer(field(map, key)?).ok_or(Unsupported);
        let tokens = GitHubOAuthTokens {
            access_token: string(map, "accessToken")?.to_owned(),
            refresh_token: string(map, "refreshToken")?.to_owned(),
            expires_at: integer("expiresAt")?,
            refresh_expires_at: integer("refreshExpiresAt")?,
            client_id: string(map, "clientId")?.to_owned(),
        };
        require(valid_tokens(&tokens))?;
        Ok(tokens)
    })();
    parsed.map(Some).map_err(|Unsupported| {
        Error::expected(
            ErrorCode::HostingAuth,
            "The saved OAuth credential is invalid. Reauthorize this account.",
        )
    })
}

/// The fields of a token response that matter, each already checked against its bounds.
struct TokenResponse {
    access_token: Option<String>,
    token_type: Option<String>,
    error: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    refresh_token_expires_in: Option<i64>,
}

fn token_response(body: &Value) -> Shape<TokenResponse> {
    let map = object(body)?;
    let secret = |key: &str| -> Shape<Option<String>> {
        let value = optional_string(map, key)?;
        require(value.is_none_or(is_secret))?;
        Ok(value.map(str::to_owned))
    };
    Ok(TokenResponse {
        access_token: secret("access_token")?,
        token_type: optional_string(map, "token_type")?.map(str::to_owned),
        error: optional_string(map, "error")?.map(str::to_owned),
        refresh_token: secret("refresh_token")?,
        expires_in: optional_integer_between(map, "expires_in", 1, 31_536_000)?,
        refresh_token_expires_in: optional_integer_between(map, "refresh_token_expires_in", 1, 63_072_000)?,
    })
}

fn is_bearer(token_type: Option<&str>) -> bool {
    token_type.is_some_and(|value| value.to_lowercase() == "bearer")
}

fn auth(message: &str) -> Error {
    Error::expected(ErrorCode::HostingAuth, message)
}

/// The OAuth client of this installation.
///
/// Device authorization uses our registered public client ID; no bundled client secret.
pub struct GitHubOAuth {
    client_id: String,
    transport: SharedHttp,
    clock: Clock,
}

impl GitHubOAuth {
    /// A client for the given registration. An empty or malformed client ID is allowed and makes
    /// the client report itself unavailable.
    pub fn new(client_id: impl Into<String>, transport: SharedHttp) -> Self {
        Self {
            client_id: client_id.into(),
            transport,
            clock: system_clock(),
        }
    }

    /// The registration named by the `GIT_WORKBENCH_GITHUB_CLIENT_ID` environment variable.
    pub fn from_environment(transport: SharedHttp) -> Self {
        Self::new(
            std::env::var("GIT_WORKBENCH_GITHUB_CLIENT_ID").unwrap_or_default(),
            transport,
        )
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn now(&self) -> i64 {
        epoch_millis(&self.clock)
    }

    /// Whether a usable client ID is configured.
    pub fn available(&self) -> bool {
        (5..=100).contains(&self.client_id.len())
            && self
                .client_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    }

    /// Asks GitHub for a device code and the user code to show.
    pub async fn begin(&self, cancel: &CancellationToken) -> Result<GitHubDeviceAuthorization> {
        if !self.available() {
            return Err(Error::unavailable(
                "GitHub OAuth requires a registered Git Workbench OAuth app. Configure GIT_WORKBENCH_GITHUB_CLIENT_ID and enable device flow, or use a personal access token.",
            ));
        }
        let body = self
            .post(
                "/login/device/code",
                &[
                    ("client_id", self.client_id.as_str()),
                    ("scope", "repo read:user notifications offline_access"),
                ],
                cancel,
            )
            .await?;
        let parsed = (|| {
            let map = object(&body)?;
            let device_code = string(map, "device_code")?;
            require((1..=1024).contains(&utf16_len(device_code)))?;
            let user_code = string(map, "user_code")?;
            require(
                (4..=32).contains(&user_code.len())
                    && user_code
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'-'),
            )?;
            // The user is always sent to the one known verification page, never to a URL from the response.
            require(string(map, "verification_uri")? == "https://github.com/login/device")?;
            let expires_in = json_integer(field(map, "expires_in")?).ok_or(Unsupported)?;
            require((1..=1800).contains(&expires_in))?;
            let interval = json_integer(field(map, "interval")?).ok_or(Unsupported)?;
            require((1..=60).contains(&interval))?;
            Ok((device_code.to_owned(), user_code.to_owned(), expires_in, interval))
        })();
        let (device_code, user_code, expires_in, interval) = parsed.map_err(|Unsupported| {
            auth("GitHub could not start OAuth. Check the registered client ID and enable device flow.")
        })?;
        Ok(GitHubDeviceAuthorization {
            device_code,
            user_code,
            expires_at: self.now() + expires_in * 1000,
            interval: interval as u32,
            next_poll_at: self.now() + interval * 1000,
        })
    }

    /// Checks once whether the user has decided. `None` means "not yet": either it is too early to
    /// ask again (no request is made) or the authorization is still pending. The poll time, and
    /// the interval when GitHub asks to slow down, are updated in `state`.
    pub async fn poll(
        &self,
        state: &mut GitHubDeviceAuthorization,
        cancel: &CancellationToken,
    ) -> Result<Option<GitHubOAuthGrant>> {
        if self.now() >= state.expires_at {
            return Err(auth("GitHub authorization expired. Start OAuth again."));
        }
        if self.now() < state.next_poll_at {
            return Ok(None);
        }
        state.next_poll_at = self.now() + i64::from(state.interval) * 1000;
        let body = self
            .post(
                "/login/oauth/access_token",
                &[
                    ("client_id", self.client_id.as_str()),
                    ("device_code", state.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
                cancel,
            )
            .await?;
        let response = token_response(&body)
            .map_err(|Unsupported| auth("GitHub returned an invalid authorization response. Start OAuth again."))?;
        match response.error.as_deref() {
            Some("authorization_pending") => return Ok(None),
            Some("slow_down") => {
                state.interval = (state.interval + 5).min(60);
                state.next_poll_at = self.now() + i64::from(state.interval) * 1000;
                return Ok(None);
            }
            _ => {}
        }
        let failed = response.error.as_deref().is_some_and(|error| !error.is_empty())
            || response.access_token.is_none()
            || !is_bearer(response.token_type.as_deref());
        if failed {
            return Err(auth(if response.error.as_deref() == Some("access_denied") {
                "GitHub authorization was denied. Start OAuth again when ready."
            } else {
                "GitHub authorization expired or failed. Start OAuth again."
            }));
        }
        self.tokens(response).map(Some)
    }

    fn tokens(&self, response: TokenResponse) -> Result<GitHubOAuthGrant> {
        let Some(access_token) = response.access_token else {
            return Err(auth(
                "GitHub returned an invalid OAuth credential. Reauthorize this account.",
            ));
        };
        let (refresh_token, expires_in, refresh_token_expires_in) = match (
            response.refresh_token,
            response.expires_in,
            response.refresh_token_expires_in,
        ) {
            (None, None, None) => return Ok(GitHubOAuthGrant::Token(access_token)),
            (Some(refresh_token), Some(expires_in), Some(refresh_token_expires_in)) => {
                (refresh_token, expires_in, refresh_token_expires_in)
            }
            _ => {
                return Err(auth(
                    "GitHub returned an incomplete expiring credential. Reauthorize this account.",
                ))
            }
        };
        Ok(GitHubOAuthGrant::Expiring(GitHubOAuthTokens {
            access_token,
            refresh_token,
            expires_at: self.now() + expires_in * 1000,
            refresh_expires_at: self.now() + refresh_token_expires_in * 1000,
            client_id: self.client_id.clone(),
        }))
    }

    /// Exchanges the refresh token for a new pair. The old pair is spent once this succeeds, so the
    /// caller must store the result before using it.
    pub async fn refresh(&self, tokens: &GitHubOAuthTokens, cancel: &CancellationToken) -> Result<GitHubOAuthTokens> {
        if !self.available() || tokens.client_id != self.client_id {
            return Err(auth(
                "The OAuth app changed. Reauthorize this account with this installation.",
            ));
        }
        if tokens.refresh_expires_at <= self.now() {
            return Err(auth("GitHub authorization expired. Reauthorize this account."));
        }
        let body = self
            .post(
                "/login/oauth/access_token",
                &[
                    ("client_id", self.client_id.as_str()),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", tokens.refresh_token.as_str()),
                ],
                cancel,
            )
            .await?;
        let response = token_response(&body)
            .ok()
            .filter(|response| {
                !response.error.as_deref().is_some_and(|error| !error.is_empty())
                    && is_bearer(response.token_type.as_deref())
            })
            .ok_or_else(|| auth("GitHub authorization was revoked or expired. Reauthorize this account."))?;
        match self.tokens(response)? {
            GitHubOAuthGrant::Expiring(tokens) => Ok(tokens),
            GitHubOAuthGrant::Token(_) => Err(auth(
                "GitHub returned an incomplete renewed credential. Reauthorize this account.",
            )),
        }
    }

    /// Posts a form to github.com and returns the JSON answer. Every failure, whatever its cause,
    /// becomes one fixed message: the request carries a device code or a refresh token, and the
    /// response may echo it.
    async fn post(&self, path: &str, values: &[(&str, &str)], cancel: &CancellationToken) -> Result<Value> {
        let unavailable = || {
            Error::unavailable(if cancel.is_cancelled() {
                "GitHub authorization was cancelled."
            } else {
                "GitHub authorization is unavailable. Check your connection and try again."
            })
        };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(values)
            .finish();
        let request = HttpRequest::post(format!("https://github.com{path}"))
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", HOSTING_USER_AGENT)
            .body(form)
            .timeout(HOSTING_TIMEOUT)
            .max_body_bytes(OAUTH_JSON_LIMIT)
            .cancel(Some(cancel.clone()));
        let response = self.transport.send(request).await.map_err(|_| unavailable())?;
        if !response.ok() {
            return Err(unavailable());
        }
        read_hosting_json(&response, OAUTH_JSON_LIMIT).ok_or_else(unavailable)
    }
}

#[cfg(test)]
mod tests;
