//! Configured remotes: reading them with the URLs Git would use, and applying the changes the
//! Remotes dialog offers.
//!
//! A URL stored in Git configuration can embed a credential. It is shown redacted, a redacted form
//! is never accepted back as a new value, and an opaque keyed snapshot guards the privileged
//! configuration so an edit dialog cannot overwrite values it has not seen.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::git::{redact_url_credentials, GitRun, RunOptions};
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_remote_name, is_repository_id, is_snapshot, Validate, Validation,
};
use crate::text::{contract_len, strip_final_newline};
use crate::{git_args, Error, Result};

const REMOTE_READ_TIMEOUT_MS: u64 = 10_000;
const REMOTE_READ_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const REMOTE_LIMIT: usize = 1_000;

/// The transports a remote may name. Anything else would run a local program.
const ALLOWED_SCHEMES: [&str; 5] = ["http", "https", "ssh", "git", "file"];

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

static TOKEN_USERNAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^(?:gh[pousr]_|github_pat_|glpat-|gl[a-z]+-|gitea_)"));
/// `ext::sh -c …`: Git runs `git-remote-ext` with the rest of the address.
static REMOTE_HELPER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9+.-]*::"));
static ALREADY_EXISTS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)already exists"));
static NO_SUCH_REMOTE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)no such remote|does not exist"));

fn enabled() -> bool {
    true
}

/// `repositoryRemoteSchema`: a remote as Git has it configured. URLs are the user's own
/// configuration, shown so they can edit it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRemote {
    pub name: String,
    pub fetch_url: String,
    /// `None` when pushes use the fetch URL.
    pub push_url: Option<String>,
    /// The remote-tracking branches this remote currently has locally.
    pub branch_count: u32,
    /// A Git Workbench preference; it does not alter the remote's Git configuration.
    #[serde(default = "enabled")]
    pub fetch_automatically: bool,
    /// Opaque guard over the privileged remote configuration, never its credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

impl RepositoryRemote {
    /// Whether the value is within the bounds of `repositoryRemoteSchema`.
    fn within_contract(&self) -> bool {
        (1..=4_096).contains(&contract_len(&self.name))
            && contract_len(&self.fetch_url) <= 32_768
            && self.push_url.as_deref().is_none_or(|url| contract_len(url) <= 32_768)
            && self.branch_count <= 100_000
            && self.snapshot.as_deref().is_none_or(is_snapshot)
    }
}

/// `repositoryRemoteUrlSchema`: 1 to 32,768 code points, no leading dash, no control characters.
/// Whether the transport is acceptable is decided by [`is_allowed_remote_url`].
pub fn is_remote_url(value: &str) -> bool {
    (1..=32_768).contains(&contract_len(value))
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// `repositoryRemoteActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryRemoteAction {
    Edit {
        name: String,
        new_name: String,
        url: String,
        #[serde(deserialize_with = "strict::nullable")]
        push_url: Option<String>,
        snapshot: String,
    },
    Add {
        name: String,
        url: String,
    },
    Rename {
        name: String,
        new_name: String,
    },
    Remove {
        name: String,
    },
    SetUrl {
        name: String,
        url: String,
        /// Sets the separate push URL instead of the fetch URL.
        push: bool,
    },
    SetAutomaticFetch {
        name: String,
        enabled: bool,
    },
}

impl RepositoryRemoteAction {
    /// The remote the action applies to, under its current name.
    pub fn name(&self) -> &str {
        match self {
            Self::Edit { name, .. }
            | Self::Add { name, .. }
            | Self::Rename { name, .. }
            | Self::Remove { name }
            | Self::SetUrl { name, .. }
            | Self::SetAutomaticFetch { name, .. } => name,
        }
    }
}

impl Validate for RepositoryRemoteAction {
    fn validate(&self) -> Validation {
        check(is_remote_name(self.name()), "remote name")?;
        match self {
            Self::Edit {
                new_name,
                url,
                push_url,
                snapshot,
                ..
            } => {
                check(is_remote_name(new_name), "new remote name")?;
                check(is_remote_url(url), "remote url")?;
                check(push_url.as_deref().is_none_or(is_remote_url), "remote push url")?;
                check(is_snapshot(snapshot), "remote snapshot")
            }
            Self::Add { url, .. } | Self::SetUrl { url, .. } => check(is_remote_url(url), "remote url"),
            Self::Rename { new_name, .. } => check(is_remote_name(new_name), "new remote name"),
            Self::Remove { .. } | Self::SetAutomaticFetch { .. } => Ok(()),
        }
    }
}

/// `repositoryRemoteActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRemoteActionRequest {
    pub id: String,
    pub action: RepositoryRemoteAction,
}

impl Validate for RepositoryRemoteActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.action.validate()
    }
}

/// `repositoryRemoteFailureReasonSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryRemoteFailureReason {
    Exists,
    InvalidName,
    InvalidUrl,
    NotFound,
    Other,
}

/// `repositoryRemoteActionResultSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryRemoteActionResult {
    Applied {
        repository_id: String,
        message: String,
        remotes: Vec<RepositoryRemote>,
    },
    Blocked {
        repository_id: String,
        reason: RepositoryRemoteFailureReason,
        message: String,
        remotes: Vec<RepositoryRemote>,
    },
}

impl RepositoryRemoteActionResult {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Applied { message, .. } | Self::Blocked { message, .. } => message,
        }
    }

    pub fn remotes(&self) -> &[RepositoryRemote] {
        match self {
            Self::Applied { remotes, .. } | Self::Blocked { remotes, .. } => remotes,
        }
    }

    /// The same result reporting another list of remotes, for a caller that adds its own
    /// preferences to each remote.
    pub fn with_remotes(mut self, replacement: Vec<RepositoryRemote>) -> Self {
        match &mut self {
            Self::Applied { remotes, .. } | Self::Blocked { remotes, .. } => *remotes = replacement,
        }
        self
    }

    fn repository_id(&self) -> &str {
        match self {
            Self::Applied { repository_id, .. } | Self::Blocked { repository_id, .. } => repository_id,
        }
    }
}

/// One remote change for an open repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteActionInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    pub action: RepositoryRemoteAction,
}

fn read_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(REMOTE_READ_TIMEOUT_MS)
        .max_output_bytes(REMOTE_READ_OUTPUT_LIMIT)
}

/// An existing URL can contain a credential. Its public guard must not allow offline guessing, so
/// it is keyed with a secret that lives only as long as this process.
fn remote_snapshot_key() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut key = [0_u8; 32];
        rand::rng().fill_bytes(&mut key);
        key
    })
}

/// HMAC-SHA-256 (RFC 2104).
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn remote_snapshot(name: &str, fetch_url: Option<&str>, push_url: Option<&str>) -> Result<String> {
    let guarded = serde_json::to_string(&(name, fetch_url, push_url))?;
    Ok(hex::encode(hmac_sha256(remote_snapshot_key(), guarded.as_bytes())))
}

/// Without the white space JavaScript's `trim` removes from both ends.
fn trimmed(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

fn first_line(value: Option<&str>) -> &str {
    value.and_then(|text| text.split('\n').next()).unwrap_or_default()
}

/// Lists the configured remotes with the URLs Git would use and their remote-tracking branch counts.
pub async fn read_remotes(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<RepositoryRemote>> {
    let (names, ref_names) = tokio::try_join!(read_remote_names(runner, cwd), read_remote_ref_names(runner, cwd))?;
    let mut remotes = Vec::new();
    for name in names.into_iter().take(REMOTE_LIMIT) {
        let fetch_arguments = git_args!["remote", "get-url", "--all", "--", name.as_str()];
        // `pushurl` is only set when pushes go somewhere else; `get-url --push` would repeat the fetch URL.
        let push_arguments = git_args!["config", "--get-all", format!("remote.{name}.pushurl")];
        let (fetch_url, push_url) = tokio::try_join!(
            optional_output(runner, cwd, &fetch_arguments),
            optional_output(runner, cwd, &push_arguments),
        )?;
        let prefix = format!("refs/remotes/{name}/");
        let branch_count = ref_names
            .iter()
            .filter(|ref_name| ref_name.starts_with(&prefix))
            .count();
        let snapshot = remote_snapshot(&name, fetch_url.as_deref(), push_url.as_deref())?;
        remotes.push(RepositoryRemote {
            fetch_url: redact_url_credentials(first_line(fetch_url.as_deref())),
            push_url: push_url
                .as_deref()
                .map(|url| redact_url_credentials(first_line(Some(url)))),
            branch_count: u32::try_from(branch_count).unwrap_or(u32::MAX),
            fetch_automatically: true,
            snapshot: Some(snapshot),
            name,
        });
    }
    Ok(remotes)
}

fn blocked(
    input: &RemoteActionInput,
    remotes: &[RepositoryRemote],
    reason: RepositoryRemoteFailureReason,
    message: impl Into<String>,
) -> RepositoryRemoteActionResult {
    RepositoryRemoteActionResult::Blocked {
        repository_id: input.repository_id.clone(),
        reason,
        message: message.into(),
        remotes: remotes.to_vec(),
    }
}

/// Refuses a result the renderer's schema would reject, here where the cause is known.
fn conforming(result: RepositoryRemoteActionResult) -> Result<RepositoryRemoteActionResult> {
    let remotes = result.remotes();
    let acceptable = is_repository_id(result.repository_id())
        && (1..=512).contains(&contract_len(result.message()))
        && remotes.len() <= REMOTE_LIMIT
        && remotes.iter().all(RepositoryRemote::within_contract);
    if acceptable {
        Ok(result)
    } else {
        Err(Error::internal("A remote action result is outside the IPC contract."))
    }
}

/// Applies one remote change. Git validates the name itself through `check-ref-format`; a refusal
/// this service can foresee comes back as a structured result rather than an error.
pub async fn apply_remote_action(
    runner: &dyn GitRun,
    input: RemoteActionInput,
) -> Result<RepositoryRemoteActionResult> {
    let action = &input.action;
    let existing = read_remotes(runner, &input.cwd).await?;
    if matches!(action, RepositoryRemoteAction::Edit { .. }) {
        return edit_remote(runner, &input, existing).await;
    }
    let refuse = |reason, message: String| conforming(blocked(&input, &existing, reason, message));

    let has_remote = |name: &str| existing.iter().any(|remote| remote.name == name);
    let name = action.name();
    let target_name = match action {
        RepositoryRemoteAction::Rename { new_name, .. } => new_name.as_str(),
        _ => name,
    };
    if matches!(
        action,
        RepositoryRemoteAction::Add { .. } | RepositoryRemoteAction::Rename { .. }
    ) {
        if !is_valid_remote_name(runner, &input.cwd, target_name).await? {
            return refuse(
                RepositoryRemoteFailureReason::InvalidName,
                format!("Git does not accept '{target_name}' as a remote name."),
            );
        }
        if has_remote(target_name) {
            return refuse(
                RepositoryRemoteFailureReason::Exists,
                format!("A remote named '{target_name}' already exists."),
            );
        }
    }
    if !matches!(action, RepositoryRemoteAction::Add { .. }) && !has_remote(name) {
        return refuse(
            RepositoryRemoteFailureReason::NotFound,
            format!("This repository has no remote named '{name}'."),
        );
    }
    if let RepositoryRemoteAction::SetUrl { url, push, .. } = action {
        let previous = existing.iter().find(|remote| remote.name == name);
        let current = previous.and_then(|remote| {
            if *push {
                remote.push_url.as_deref()
            } else {
                Some(remote.fetch_url.as_str())
            }
        });
        // A display-only redaction must never replace the privileged URL. An unchanged field is a no-op.
        if current == Some(url.as_str()) {
            return Ok(RepositoryRemoteActionResult::Applied {
                repository_id: input.repository_id.clone(),
                message: "The URL is unchanged.".to_owned(),
                remotes: existing,
            });
        }
    }
    if let RepositoryRemoteAction::Add { url, .. } | RepositoryRemoteAction::SetUrl { url, .. } = action {
        if url.contains("<redacted>") {
            return refuse(
                RepositoryRemoteFailureReason::InvalidUrl,
                "Enter a complete replacement URL without embedded credentials.".to_owned(),
            );
        }
        if let Some(problem) = remote_url_problem(url) {
            return refuse(RepositoryRemoteFailureReason::InvalidUrl, problem.advice().to_owned());
        }
    }

    let arguments = remote_arguments(action)?;
    if let Err(error) = runner.run(&arguments, read_options(&input.cwd)).await {
        let Some(failure) = error.git_command() else {
            return Err(error);
        };
        let output = format!("{}\n{}", failure.stdout_text(), failure.stderr);
        if ALREADY_EXISTS.is_match(&output) {
            return refuse(
                RepositoryRemoteFailureReason::Exists,
                format!("A remote named '{target_name}' already exists."),
            );
        }
        if NO_SUCH_REMOTE.is_match(&output) {
            return refuse(
                RepositoryRemoteFailureReason::NotFound,
                format!("This repository has no remote named '{name}'."),
            );
        }
        return refuse(
            RepositoryRemoteFailureReason::Other,
            "Git could not change the remotes of this repository.".to_owned(),
        );
    }

    conforming(RepositoryRemoteActionResult::Applied {
        repository_id: input.repository_id.clone(),
        message: remote_message(action),
        remotes: read_remotes(runner, &input.cwd).await?,
    })
}

fn remote_arguments(action: &RepositoryRemoteAction) -> Result<Vec<String>> {
    Ok(match action {
        RepositoryRemoteAction::Add { name, url } => git_args!["remote", "add", name, url],
        RepositoryRemoteAction::Rename { name, new_name } => git_args!["remote", "rename", name, new_name],
        RepositoryRemoteAction::Remove { name } => git_args!["remote", "remove", name],
        RepositoryRemoteAction::SetUrl { name, url, push } => {
            let mut arguments = git_args!["remote", "set-url"];
            if *push {
                arguments.push("--push".to_owned());
            }
            arguments.extend([name.clone(), url.clone()]);
            arguments
        }
        RepositoryRemoteAction::SetAutomaticFetch { .. } | RepositoryRemoteAction::Edit { .. } => {
            return Err(Error::internal(
                "Automatic fetch preferences are not Git remote actions.",
            ));
        }
    })
}

fn remote_message(action: &RepositoryRemoteAction) -> String {
    match action {
        RepositoryRemoteAction::Add { name, .. } => format!("Added the remote '{name}'."),
        RepositoryRemoteAction::Rename { name, new_name } => format!("Renamed '{name}' to '{new_name}'."),
        RepositoryRemoteAction::Remove { name } => format!("Removed the remote '{name}'."),
        RepositoryRemoteAction::SetUrl { name, push, .. } => {
            if *push {
                format!("Changed the push URL of '{name}'.")
            } else {
                format!("Changed the URL of '{name}'.")
            }
        }
        RepositoryRemoteAction::SetAutomaticFetch { name, enabled } => {
            format!(
                "{} automatic fetching for '{name}'.",
                if *enabled { "Enabled" } else { "Disabled" }
            )
        }
        RepositoryRemoteAction::Edit { new_name, .. } => format!("Updated '{new_name}'."),
    }
}

async fn edit_remote(
    runner: &dyn GitRun,
    input: &RemoteActionInput,
    existing: Vec<RepositoryRemote>,
) -> Result<RepositoryRemoteActionResult> {
    let RepositoryRemoteAction::Edit {
        name,
        new_name,
        url,
        push_url,
        snapshot,
    } = &input.action
    else {
        return Err(Error::internal("Only an edit saves a remote's settings together."));
    };
    let refuse = |reason, message: &str| Ok(blocked(input, &existing, reason, message));
    let Some(previous) = existing.iter().find(|remote| &remote.name == name) else {
        return refuse(
            RepositoryRemoteFailureReason::NotFound,
            "The remote no longer exists. Reopen Remotes.",
        );
    };
    if previous.snapshot.as_deref() != Some(snapshot.as_str()) {
        return refuse(
            RepositoryRemoteFailureReason::Other,
            "The remote changed after this dialog opened. Reopen it to review the current URLs.",
        );
    }
    if !is_valid_remote_name(runner, &input.cwd, new_name).await? {
        return refuse(RepositoryRemoteFailureReason::InvalidName, "Enter a valid remote name.");
    }
    if new_name != name && existing.iter().any(|remote| &remote.name == new_name) {
        return refuse(
            RepositoryRemoteFailureReason::Exists,
            &format!("A remote named '{new_name}' already exists."),
        );
    }
    for (value, old) in [
        (Some(url.as_str()), Some(previous.fetch_url.as_str())),
        (push_url.as_deref(), previous.push_url.as_deref()),
    ] {
        // Unchanged display redactions preserve the original privileged URL.
        let Some(value) = value.filter(|_| value != old) else {
            continue;
        };
        let problem = remote_url_problem(value);
        if value.contains("<redacted>") || problem.is_some() {
            return refuse(
                RepositoryRemoteFailureReason::InvalidUrl,
                match problem {
                    Some(RemoteUrlProblem::Invalid) => RemoteUrlProblem::Invalid.advice(),
                    _ => "Enter a complete URL without embedded passwords, tokens or command transports.",
                },
            );
        }
    }
    let mut commands: Vec<Vec<String>> = Vec::new();
    if new_name != name {
        commands.push(git_args!["remote", "rename", name, new_name]);
    }
    if url != &previous.fetch_url {
        commands.push(git_args!["remote", "set-url", new_name, url]);
    }
    if push_url != &previous.push_url {
        commands.push(match push_url {
            None => git_args!["config", "--unset-all", format!("remote.{new_name}.pushurl")],
            Some(push_url) => git_args!["remote", "set-url", "--push", new_name, push_url],
        });
    }
    for (completed, arguments) in commands.iter().enumerate() {
        if let Err(error) = runner.run(arguments, read_options(&input.cwd)).await {
            if !error.is_git_command() {
                return Err(error);
            }
            let message = if completed > 0 {
                "Some remote settings were saved before Git refused the next change. Reopen Remotes to review the saved values."
            } else {
                "Git could not save the remote. Check for an existing configuration lock and retry."
            };
            let remotes = read_remotes(runner, &input.cwd).await?;
            return Ok(blocked(input, &remotes, RepositoryRemoteFailureReason::Other, message));
        }
    }
    Ok(RepositoryRemoteActionResult::Applied {
        repository_id: input.repository_id.clone(),
        message: format!("Updated '{new_name}'."),
        remotes: read_remotes(runner, &input.cwd).await?,
    })
}

/// A Windows path with a drive letter: `C:\repository` or `C:/repository`. `x://y` is a URL.
fn is_drive_path(url: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && bytes.get(3) != Some(&b'/')
}

/// Why an address cannot be a remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteUrlProblem {
    /// Git would hand it to a program: `ext::`, or a scheme this application does not talk to.
    Transport,
    /// It carries a password, a token, or something that may be one.
    Credentials,
    /// It is not a path, a URL or `host:path` that Git could reach.
    Invalid,
}

impl RemoteUrlProblem {
    /// What to enter instead, for a dialog that asks for an address.
    pub fn advice(self) -> &'static str {
        match self {
            Self::Transport | Self::Credentials => {
                "Use a remote URL without embedded passwords or tokens, or local command transports. Credentials belong in a Git credential helper or SSH agent."
            }
            Self::Invalid => "Enter a folder, a URL or host:path that Git can use. The host name cannot contain spaces.",
        }
    }
}

/// An address as Git reads it.
enum RemoteAddress<'a> {
    /// `scheme://…`, with the scheme as it is written.
    Url(&'a str),
    /// `host:path`, the short form of an SSH address, with or without a user.
    Ssh {
        host: &'a str,
        path: &'a str,
    },
    Path,
}

fn remote_address(url: &str) -> RemoteAddress<'_> {
    if is_drive_path(url) {
        return RemoteAddress::Path;
    }
    // A separator before the first colon makes it a path, as it does for Git.
    let Some(first) = url.find([':', '/', '\\', '[']) else {
        return RemoteAddress::Path;
    };
    if url[first..].starts_with("://") {
        return RemoteAddress::Url(&url[..first]);
    }
    let colon = match url.as_bytes()[first] {
        b':' => Some(first),
        // A host in brackets has colons of its own: `[::1]:path`, `[git@host:22]:path`.
        b'[' => url[first..].find("]:").map(|end| first + end + 1),
        _ => None,
    };
    match colon {
        Some(colon) => RemoteAddress::Ssh {
            host: &url[..colon],
            path: &url[colon + 1..],
        },
        None => RemoteAddress::Path,
    }
}

/// What is wrong with `url` as the address of a remote, if anything.
///
/// Git's `ext::` and `--upload-pack`-style transports run a program named in the URL, and an
/// unknown scheme runs `git-remote-<scheme>`. This application declines to configure or contact
/// one rather than quietly gaining that power.
pub fn remote_url_problem(url: &str) -> Option<RemoteUrlProblem> {
    if trimmed(url).is_empty() || url.starts_with('-') || url.contains(['\r', '\n', '\0']) {
        return Some(RemoteUrlProblem::Invalid);
    }
    if REMOTE_HELPER.is_match(url) {
        return Some(RemoteUrlProblem::Transport);
    }
    let has_credentials = redact_url_credentials(url) != url;
    match remote_address(url) {
        RemoteAddress::Path => {}
        RemoteAddress::Ssh { host, path } => {
            // `user:password@host:path` reads as a path on the host `user`.
            if !host.contains('@') && path.split('/').next().is_some_and(|start| start.contains('@')) {
                return Some(RemoteUrlProblem::Credentials);
            }
            if host.is_empty() || host.contains(is_ecmascript_whitespace) || path.is_empty() || path.starts_with(':') {
                return Some(RemoteUrlProblem::Invalid);
            }
        }
        RemoteAddress::Url(scheme) => {
            if scheme.is_empty() || scheme.contains(is_ecmascript_whitespace) {
                return Some(RemoteUrlProblem::Invalid);
            }
            if !ALLOWED_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) {
                return Some(RemoteUrlProblem::Transport);
            }
            match Url::parse(url) {
                Ok(parsed) if names_only_an_account(&parsed) => return None,
                Ok(_) => {}
                Err(_) if has_credentials => {}
                Err(_) => return Some(RemoteUrlProblem::Invalid),
            }
        }
    }
    has_credentials.then_some(RemoteUrlProblem::Credentials)
}

/// Whether the part of a URL that may hold a credential only selects an account. Public hosting
/// user names do; passwords and recognizable tokens do not.
fn names_only_an_account(parsed: &Url) -> bool {
    let has_password = parsed.password().is_some_and(|password| !password.is_empty());
    let has_query = parsed.query().is_some_and(|query| !query.is_empty());
    let has_fragment = parsed.fragment().is_some_and(|fragment| !fragment.is_empty());
    if parsed.scheme() == "ssh" {
        return !has_password && !has_query;
    }
    let username = parsed.username();
    let account = (1..=100).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    parsed.scheme() == "https"
        && account
        && !TOKEN_USERNAME.is_match(username)
        && !has_password
        && !has_query
        && !has_fragment
}

/// Whether `url` may be the address of a remote. See [`remote_url_problem`].
pub fn is_allowed_remote_url(url: &str) -> bool {
    remote_url_problem(url).is_none()
}

/// An absolute path on the platform the application runs on: on Windows a leading separator or a
/// drive, elsewhere a leading slash.
fn is_absolute_path(url: &str) -> bool {
    if cfg!(windows) {
        url.starts_with(['/', '\\']) || is_drive_path(url)
    } else {
        url.starts_with('/')
    }
}

/// Standalone Clone/Test Connection have no repository base for interpreting a relative local path.
pub fn is_standalone_repository_url(url: &str) -> bool {
    if !is_allowed_remote_url(url) {
        return false;
    }
    match remote_address(url) {
        RemoteAddress::Url(_) => true,
        // `c:repository` is relative to the current directory of a drive on Windows.
        RemoteAddress::Ssh { host, .. } => !(cfg!(windows) && host.len() == 1),
        RemoteAddress::Path => is_absolute_path(url) || is_drive_path(url),
    }
}

async fn is_valid_remote_name(runner: &dyn GitRun, cwd: &Path, name: &str) -> Result<bool> {
    if name.starts_with('-') || name.chars().any(is_ecmascript_whitespace) {
        return Ok(false);
    }
    let arguments = git_args!["check-ref-format", format!("refs/remotes/{name}/HEAD")];
    let options = RunOptions::new(cwd)
        .timeout_ms(REMOTE_READ_TIMEOUT_MS)
        .max_output_bytes(4_096);
    match runner.run(&arguments, options).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

async fn read_remote_names(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<String>> {
    let result = runner.run(&git_args!["remote"], read_options(cwd)).await?;
    Ok(result
        .text()
        .split('\n')
        .map(trimmed)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn read_remote_ref_names(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<String>> {
    let arguments = git_args!["for-each-ref", "--format=%(refname)%00%(symref)", "refs/remotes"];
    let result = runner.run(&arguments, read_options(cwd)).await?;
    let mut names = Vec::new();
    for line in result.text().split('\n') {
        if trimmed(line).is_empty() {
            continue;
        }
        let mut fields = line.split('\0');
        let ref_name = fields.next().unwrap_or_default();
        let symbolic_target = fields.next().unwrap_or_default();
        // `origin/HEAD` points at another branch of the same remote; counting it would double one branch.
        if ref_name.is_empty() || !trimmed(symbolic_target).is_empty() {
            continue;
        }
        names.push(trimmed(ref_name).to_owned());
    }
    Ok(names)
}

async fn optional_output(runner: &dyn GitRun, cwd: &Path, arguments: &[String]) -> Result<Option<String>> {
    match runner.run(arguments, read_options(cwd)).await {
        Ok(result) => {
            let text = result.text();
            let output = strip_final_newline(&text);
            Ok((!output.is_empty()).then(|| output.to_owned()))
        }
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
