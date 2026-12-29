//! The hosting requests and results of the IPC contract that the service itself defines.
//!
//! The account, repository and activity types live with the providers and the account store.
//! Nothing here can carry a saved credential: the only secret is the token a user types into
//! [`HostingConnectRequest`], which is write-only and never printed.

use serde::{Deserialize, Serialize};

use crate::ipc::strict;
use crate::ipc::validate::{check, max_items, max_len, Validate, Validation};
use crate::text::contract_len;

use super::super::account_store::HostingAccount;
use super::super::github_provider::{
    is_hosting_identifier, is_hosting_server_url, HostingActivityItem, HostingProviderId,
};
use super::super::http::is_iso_datetime;

/// `hostingAccountsSchema`: the connected accounts as Preferences lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingAccounts {
    pub accounts: Vec<HostingAccount>,
    pub secure_storage_available: bool,
    /// The account Git uses when a remote does not name one: the first in the store's order.
    #[serde(default)]
    pub git_account_id: Option<String>,
    #[serde(
        rename = "githubOAuthAvailable",
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub github_oauth_available: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub preferences_error: Option<String>,
    /// The saved accounts whose renewed authorization is not in the account store yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsaved_account_ids: Vec<String>,
}

impl Validate for HostingAccounts {
    fn validate(&self) -> Validation {
        max_items(&self.accounts, 20, "hosting accounts")?;
        self.accounts.validate()?;
        check(
            self.git_account_id.as_deref().is_none_or(is_hosting_identifier),
            "Git account id",
        )?;
        max_items(&self.unsaved_account_ids, 20, "unsaved hosting accounts")?;
        check(
            self.unsaved_account_ids.iter().all(|id| is_hosting_identifier(id)),
            "unsaved hosting account id",
        )?;
        check(
            self.preferences_error
                .as_deref()
                .is_none_or(|message| contract_len(message) <= 500),
            "hosting preferences error",
        )
    }
}

/// `hostingAccountRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingAccountRequest {
    pub account_id: String,
}

impl Validate for HostingAccountRequest {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")
    }
}

/// `hostingConnectRequestSchema`: a token typed by the user for a new account, or for replacing
/// the credential of `account_id`.
///
/// `token` is a write-only, transient credential entry. It is never included in an account or a
/// result, and `Debug` does not print it.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingConnectRequest {
    #[serde(default, deserialize_with = "strict::optional")]
    pub account_id: Option<String>,
    pub remember: bool,
    pub provider: HostingProviderId,
    #[serde(default, deserialize_with = "strict::optional")]
    pub server_url: Option<String>,
    /// The Bitbucket user the token belongs to: an e-mail address for Bitbucket Cloud, a user name
    /// for Bitbucket Server. Other providers take none.
    #[serde(default, deserialize_with = "strict::optional")]
    pub username: Option<String>,
    pub token: String,
}

impl std::fmt::Debug for HostingConnectRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostingConnectRequest")
            .field("account_id", &self.account_id)
            .field("remember", &self.remember)
            .field("provider", &self.provider)
            .field("server_url", &self.server_url)
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// `local@domain.tld` with exactly one `@` and a dot inside the domain.
fn is_email_shaped(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && domain
            .char_indices()
            .any(|(index, character)| character == '.' && index > 0 && index + 1 < domain.len())
}

impl Validate for HostingConnectRequest {
    fn validate(&self) -> Validation {
        check(
            self.account_id.as_deref().is_none_or(is_hosting_identifier),
            "hosting account id",
        )?;
        check(
            self.server_url.as_deref().is_none_or(is_hosting_server_url),
            "hosting server URL",
        )?;
        if let Some(username) = &self.username {
            check(
                username.len() <= 254
                    && username
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'@' | b'+' | b'-')),
                "hosting user name",
            )?;
        }
        check(
            (10..=4096).contains(&self.token.len()) && self.token.bytes().all(|byte| (0x21..=0x7e).contains(&byte)),
            "hosting token",
        )?;
        // A cloud service has one address; every other provider needs the user's server.
        check(
            self.provider.is_cloud() == self.server_url.is_none(),
            "hosting server for this provider",
        )?;
        let username = self.username.as_deref().unwrap_or("");
        check(
            match self.provider {
                HostingProviderId::Bitbucket => is_email_shaped(username),
                HostingProviderId::BitbucketServer => !username.is_empty(),
                _ => username.is_empty(),
            },
            "hosting user name for this provider",
        )
    }
}

/// `hostingOAuthRequestSchema`: start GitHub's device authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingOAuthRequest {
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_id: Option<String>,
    pub remember: bool,
    /// The GitHub login the user expects to authorize, or empty to accept whichever account signs in.
    pub username: String,
}

impl Validate for HostingOAuthRequest {
    fn validate(&self) -> Validation {
        check(
            self.account_id.as_deref().is_none_or(is_hosting_identifier),
            "hosting account id",
        )?;
        check(
            self.username.len() <= 100
                && self
                    .username
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "GitHub user name",
        )
    }
}

/// `hostingOAuthStateSchema`: what the user needs to authorize the application. The device code
/// stays in the backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingOAuthState {
    pub user_code: String,
    /// Milliseconds since the Unix epoch.
    pub expires_at: i64,
    /// Seconds to leave between polls.
    pub interval: u32,
}

/// `hostingOAuthResultSchema`: the account once the user has authorized, `None` while pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingOAuthResult {
    #[serde(deserialize_with = "strict::nullable")]
    pub account: Option<HostingAccount>,
    pub interval: u32,
}

/// `hostingRepositoriesRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingRepositoriesRequest {
    pub account_id: String,
    pub page: u32,
}

impl Validate for HostingRepositoriesRequest {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check((1..=10_000).contains(&self.page), "hosted repositories page")
    }
}

/// `destination` of `hostingRepositoryRequestSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostedRepositoryDestination {
    Website,
    PullRequests,
    Issues,
}

/// `hostingRepositoryRequestSchema`: open a listed repository in the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingRepositoryRequest {
    pub account_id: String,
    pub repository_id: String,
    pub destination: HostedRepositoryDestination,
}

impl Validate for HostingRepositoryRequest {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check(is_hosting_identifier(&self.repository_id), "hosted repository id")
    }
}

/// `protocol` of `hostingCloneSelectionSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostingCloneProtocol {
    Https,
    Ssh,
}

/// `hostingCloneSelectionSchema`: a listed repository to clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingCloneSelection {
    pub account_id: String,
    pub repository_id: String,
    pub protocol: HostingCloneProtocol,
}

impl Validate for HostingCloneSelection {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check(is_hosting_identifier(&self.repository_id), "hosted repository id")
    }
}

/// `hostingCloneTargetSchema`: the remote URL of a listed repository and the directory name to
/// suggest. The URL names the account's public login at most, never a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingCloneTarget {
    pub url: String,
    pub name: String,
}

/// `hostingActivitySelectionSchema`: one listed issue, pull request or notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingActivitySelection {
    pub account_id: String,
    pub item_id: String,
}

impl Validate for HostingActivitySelection {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")?;
        check(is_hosting_identifier(&self.item_id), "hosting activity item id")
    }
}

/// `hostingNotificationPreferenceSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingNotificationPreference {
    pub account_id: String,
    pub enabled: bool,
}

impl Validate for HostingNotificationPreference {
    fn validate(&self) -> Validation {
        check(is_hosting_identifier(&self.account_id), "hosting account id")
    }
}

/// One account of `hostingNotificationSnapshotSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingNotificationAccount {
    pub account: HostingAccount,
    pub items: Vec<HostingActivityItem>,
    pub has_more: bool,
    /// When the inbox was last read successfully, as an ISO timestamp.
    #[serde(deserialize_with = "strict::nullable")]
    pub checked_at: Option<String>,
    /// Why the last check failed, or empty.
    pub error: String,
}

impl Validate for HostingNotificationAccount {
    fn validate(&self) -> Validation {
        self.account.validate()?;
        max_items(&self.items, 100, "hosting notifications")?;
        self.items.validate()?;
        check(
            self.checked_at.as_deref().is_none_or(is_iso_datetime),
            "hosting notification time",
        )?;
        max_len(&self.error, 500, "hosting notification error")
    }
}

/// `hostingNotificationSnapshotSchema`: the inbox of every account that can have one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostingNotificationSnapshot {
    /// Changes whenever an account or an inbox changes; the event carries no payload.
    pub revision: u64,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub preferences_error: Option<String>,
    pub accounts: Vec<HostingNotificationAccount>,
}

impl Validate for HostingNotificationSnapshot {
    fn validate(&self) -> Validation {
        check(
            self.preferences_error
                .as_deref()
                .is_none_or(|message| contract_len(message) <= 500),
            "hosting preferences error",
        )?;
        max_items(&self.accounts, 20, "hosting notification accounts")?;
        self.accounts.validate()
    }
}
