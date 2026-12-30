//! Git configuration at global and repository scope, for the Preferences dialog.
//!
//! A reading names one configuration file as its destination and reports, for each setting, the
//! value that file holds and the value Git actually uses with its origin. A save edits a private
//! copy of the destination and publishes the whole reviewed change at once under Git's own lock,
//! so unrelated configuration, included files and worktree overrides are never rewritten.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::signing::{
    lexically_normal, lock_path_of, resolve, write_private_copy, ConfigLock, FilePermissions, LOCKED,
};
use crate::error::{Error, Result};
use crate::git::{Environment, GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_snapshot, len_between, max_items, max_len, Invalid, Validate, Validation,
};
use crate::process::canonicalize;
use crate::text::{contract_len, shortened};

#[cfg(test)]
mod tests;

const TIMEOUT_MS: u64 = 5_000;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const ISSUE_KEY: &str = "gitworkbench.issueRule";
/// `text` of the contract: the longest string a settings value may be.
const MAX_TEXT: usize = 4096;

/// `gitOptionKeys`: the Git options the dialog edits besides the identity.
pub const GIT_OPTION_KEYS: [GitOptionKey; 4] = [
    GitOptionKey::UserSigningKey,
    GitOptionKey::CommitGpgSign,
    GitOptionKey::TagGpgSign,
    GitOptionKey::CommitTemplate,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GitOptionKey {
    #[serde(rename = "user.signingkey")]
    UserSigningKey,
    #[serde(rename = "commit.gpgsign")]
    CommitGpgSign,
    #[serde(rename = "tag.gpgsign")]
    TagGpgSign,
    #[serde(rename = "commit.template")]
    CommitTemplate,
}

impl GitOptionKey {
    /// The name of the option in Git configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            GitOptionKey::UserSigningKey => "user.signingkey",
            GitOptionKey::CommitGpgSign => "commit.gpgsign",
            GitOptionKey::TagGpgSign => "tag.gpgsign",
            GitOptionKey::CommitTemplate => "commit.template",
        }
    }
}

/// `settingsTargetSchema`: a repository, or the global configuration when `id` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsTarget {
    #[serde(deserialize_with = "strict::nullable")]
    pub id: Option<String>,
}

impl Validate for SettingsTarget {
    fn validate(&self) -> Validation {
        check_target(self.id.as_deref())
    }
}

fn check_target(id: Option<&str>) -> Validation {
    match id {
        Some(id) => len_between(id, 1, 128, "settings target"),
        None => Ok(()),
    }
}

/// `issueRuleSchema`: text such as `BUG-123` in a commit message links to `url` with `{id}`
/// replaced by the number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IssueRule {
    pub prefix: String,
    pub url: String,
}

impl IssueRule {
    /// The rule as the contract's schema returns it: the URL without surrounding white space and
    /// without tabs or line breaks, which a URL parser ignores but a reader does not.
    ///
    /// Only HTTPS URLs with a plain host, no credentials and exactly one `{id}` placeholder are
    /// accepted.
    pub fn normalized(&self) -> std::result::Result<IssueRule, Invalid> {
        let prefix = self.prefix.as_bytes();
        check(
            (1..=32).contains(&prefix.len())
                && prefix
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'#' | b'_' | b'-')),
            "issue prefix",
        )?;
        let trimmed = self.url.trim_matches(is_ecmascript_whitespace);
        check(url::Url::parse(trimmed).is_ok(), "issue URL")?;
        let url: String = trimmed
            .chars()
            .filter(|character| !matches!(character, '\t' | '\n' | '\r'))
            .collect();
        max_len(&url, 2048, "issue URL")?;
        check(
            is_issue_url(&url),
            "Use an HTTPS URL with one {id} placeholder in its path or query and no credentials.",
        )?;
        Ok(IssueRule {
            prefix: self.prefix.clone(),
            url,
        })
    }
}

impl Validate for IssueRule {
    fn validate(&self) -> Validation {
        self.normalized().map(|_| ())
    }
}

/// `https://`, a host without credentials or placeholder, then a path; one `{id}`; nothing that
/// could hide part of the address.
fn is_issue_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let host_end = rest.find(|character: char| {
        is_ecmascript_whitespace(character) || matches!(character, '@' | '/' | '?' | '#' | '{' | '}' | '\\')
    });
    let has_plain_host = matches!(host_end, Some(end) if end > 0 && rest[end..].starts_with('/'));
    has_plain_host
        && value.matches("{id}").count() == 1
        && !value
            .chars()
            .any(|character| character.is_control() || is_ecmascript_whitespace(character) || character == '\\')
}

/// A value Git uses, with where it comes from. All parts are `None` when the key is not set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitSettingsField {
    pub value: Option<String>,
    /// The origin as Git names it, for example `file:/home/user/.gitconfig`.
    pub origin: Option<String>,
    /// `global`, `local`, `worktree`, `system` or `command`.
    pub scope: Option<String>,
}

/// One Git option: its value in the destination file and the value in effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitSettingsOption {
    pub key: GitOptionKey,
    pub value: Option<String>,
    pub effective: GitSettingsField,
}

/// `gitSettingsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitSettings {
    /// The repository the settings belong to; `None` for the global configuration.
    pub id: Option<String>,
    /// The configuration file a save writes, with links resolved.
    pub path: String,
    /// Changes whenever a value below, or the destination file itself, changes.
    pub snapshot: String,
    /// `user.name` in the destination file.
    pub name: Option<String>,
    /// `user.email` in the destination file.
    pub email: Option<String>,
    pub effective_name: GitSettingsField,
    pub effective_email: GitSettingsField,
    /// Always `None` for the global configuration.
    pub issue_rule: Option<IssueRule>,
    /// One entry for each of [`GIT_OPTION_KEYS`], in that order. A reading always has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<GitSettingsOption>>,
}

/// One option of a save: `None` removes the option from the destination file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitOption {
    pub key: GitOptionKey,
    #[serde(deserialize_with = "strict::nullable")]
    pub value: Option<String>,
}

impl Validate for GitOption {
    fn validate(&self) -> Validation {
        let Some(value) = self.value.as_deref() else {
            return Ok(());
        };
        max_len(value, MAX_TEXT, "option value")?;
        check(!value.chars().any(char::is_control), "option value")?;
        check(
            !self.key.as_str().ends_with("gpgsign") || value == "true" || value == "false",
            "Choose inherit, enabled or disabled for signing.",
        )
    }
}

/// `saveGitSettingsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveGitSettings {
    #[serde(deserialize_with = "strict::nullable")]
    pub id: Option<String>,
    /// The snapshot of the reading the user edited.
    pub snapshot: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub name: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub email: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub issue_rule: Option<IssueRule>,
    /// Options that are not listed keep their value.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Vec<GitOption>>,
}

impl SaveGitSettings {
    /// The request as the contract's schema returns it: the name and the email address without
    /// surrounding white space, and the issue rule as [`IssueRule::normalized`] gives it.
    ///
    /// [`save_git_settings`] applies this itself, so a caller only needs [`Validate::validate`].
    pub fn normalized(&self) -> std::result::Result<SaveGitSettings, Invalid> {
        check_target(self.id.as_deref())?;
        check(is_snapshot(&self.snapshot), "snapshot")?;
        let name = self
            .name
            .as_deref()
            .map(|value| normalized_identity(value, "name"))
            .transpose()?;
        let email = self
            .email
            .as_deref()
            .map(|value| normalized_identity(value, "email"))
            .transpose()?;
        check(email.as_deref().is_none_or(is_email), "Enter an email address.")?;
        let issue_rule = self.issue_rule.as_ref().map(IssueRule::normalized).transpose()?;
        if let Some(options) = &self.options {
            max_items(options, 4, "options")?;
            options.validate()?;
            let distinct = options
                .iter()
                .enumerate()
                .all(|(index, entry)| options[..index].iter().all(|earlier| earlier.key != entry.key));
            check(distinct, "options")?;
        }
        Ok(SaveGitSettings {
            id: self.id.clone(),
            snapshot: self.snapshot.clone(),
            name,
            email,
            issue_rule,
            options: self.options.clone(),
        })
    }
}

impl Validate for SaveGitSettings {
    fn validate(&self) -> Validation {
        self.normalized().map(|_| ())
    }
}

/// `openIssueSchema`: the issue number found in a commit message of repository `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenIssue {
    pub id: String,
    pub number: String,
}

impl Validate for OpenIssue {
    fn validate(&self) -> Validation {
        len_between(&self.id, 1, 128, "repository")?;
        check(
            (1..=12).contains(&self.number.len()) && self.number.bytes().all(|byte| byte.is_ascii_digit()),
            "issue number",
        )
    }
}

/// A name or an email address for Git's identity: trimmed, 1 to 256 characters, no control
/// characters and no angle brackets, which would break the `Name <email>` form.
fn normalized_identity(value: &str, reason: &'static str) -> std::result::Result<String, Invalid> {
    let trimmed = value.trim_matches(is_ecmascript_whitespace);
    len_between(trimmed, 1, 256, reason)?;
    check(
        !trimmed
            .chars()
            .any(|character| character.is_control() || matches!(character, '<' | '>')),
        reason,
    )?;
    Ok(trimmed.to_owned())
}

/// Something on each side of exactly one `@`, and no white space.
fn is_email(value: &str) -> bool {
    let mut parts = value.split('@');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(local), Some(domain), None) if !local.is_empty() && !domain.is_empty()
    ) && !value.chars().any(is_ecmascript_whitespace)
}

fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

fn is_missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

/// The bytes of a configuration file, or nothing when the file does not exist.
async fn contents(path: &Path) -> Result<Vec<u8>> {
    let read = async {
        let info = tokio::fs::symlink_metadata(path).await?;
        if !info.is_file() || info.len() > MAX_CONFIG_BYTES {
            return Err(Error::operation_failed(
                "Settings require a regular configuration file smaller than 1 MiB.",
            ));
        }
        Ok(tokio::fs::read(path).await?)
    };
    match read.await {
        Err(error) if error.is_not_found() => Ok(Vec::new()),
        outcome => outcome,
    }
}

/// The user's home directory as the operating system reports it.
fn home_directory() -> Result<PathBuf> {
    std::env::home_dir().ok_or_else(|| Error::internal("The home directory is unknown."))
}

/// Git's global write destination: explicit override, existing home config, then existing XDG
/// config. When neither file exists Git creates the one in the home directory.
///
/// Git puts `/.gitconfig` behind an empty `HOME`, which makes it the root directory, and takes an
/// empty `XDG_CONFIG_HOME` for one that is not set.
pub async fn global_config_path(environment: &Environment) -> Result<PathBuf> {
    if let Some(explicit) = environment.get("GIT_CONFIG_GLOBAL").filter(|value| !value.is_empty()) {
        return Ok(resolve(Path::new(""), Path::new(explicit)));
    }
    let home = match environment.get("HOME") {
        Some(home) if home.is_empty() => PathBuf::from("/"),
        Some(home) => PathBuf::from(home),
        None => home_directory()?,
    };
    let home_config = lexically_normal(&home.join(".gitconfig"));
    let xdg_home = match environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(directory) => PathBuf::from(directory),
        None => home.join(".config"),
    };
    let xdg_config = lexically_normal(&xdg_home.join("git").join("config"));
    for candidate in [&home_config, &xdg_config] {
        match tokio::fs::symlink_metadata(candidate).await {
            Ok(_) => return Ok(candidate.clone()),
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(home_config)
}

/// Where one reading takes its values from.
struct Source<'a> {
    runner: &'a dyn GitRun,
    cwd: &'a Path,
    /// The destination file as Git is told to open it.
    path: &'a str,
    /// An empty or missing destination has no values of its own, and Git is not asked.
    has_content: bool,
    global: bool,
}

impl Source<'_> {
    /// Standard output of `git config`, or `None` when Git reports that the key is not set.
    async fn get(&self, args: Vec<String>) -> Result<Option<String>> {
        let mut command = git_args!["config"];
        command.extend(args);
        let options = RunOptions::new(self.cwd)
            .timeout_ms(TIMEOUT_MS)
            .max_output_bytes(MAX_OUTPUT_BYTES);
        match self.runner.run(&command, options).await {
            Ok(result) => Ok(Some(result.text())),
            Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The value the destination file itself holds, ignoring anything it includes.
    async fn own(&self, key: &str) -> Result<Option<String>> {
        if !self.has_content {
            return Ok(None);
        }
        let output = self
            .get(git_args!["--file", self.path, "--no-includes", "-z", "--get", key])
            .await?;
        Ok(output.map(|text| match text.strip_suffix('\0') {
            Some(value) => value.to_owned(),
            None => text,
        }))
    }

    /// The value Git uses in the working directory (or globally), with its origin and scope.
    async fn effective(&self, key: &str) -> Result<GitSettingsField> {
        let mut args = if self.global {
            git_args!["--global", "--includes"]
        } else {
            Vec::new()
        };
        args.extend(git_args!["-z", "--show-origin", "--show-scope", "--get", key]);
        let output = self.get(args).await?;
        let mut parts = output.as_deref().map(|text| text.split('\0'));
        let mut next = || parts.as_mut().and_then(Iterator::next).map(str::to_owned);
        let (scope, origin, value) = (next(), next(), next());
        Ok(GitSettingsField { value, origin, scope })
    }

    async fn option(&self, key: GitOptionKey) -> Result<GitSettingsOption> {
        let value = self.own(key.as_str()).await?;
        let effective = self.effective(key.as_str()).await?;
        Ok(GitSettingsOption { key, value, effective })
    }
}

/// The issue rule stored as JSON in Git configuration, if it is one the contract accepts.
fn parse_issue_rule(text: &str) -> Option<IssueRule> {
    // Parsed as a generic value first: of a repeated key the last occurrence counts, and only an
    // object is a rule (a derived deserializer would also take an array of the fields in order).
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if !value.is_object() {
        return None;
    }
    serde_json::from_value::<IssueRule>(value).ok()?.normalized().ok()
}

/// The values a snapshot covers, in the order the snapshot's JSON lists them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotValues<'a> {
    id: Option<&'a str>,
    path: &'a str,
    name: &'a Option<String>,
    email: &'a Option<String>,
    effective_name: &'a GitSettingsField,
    effective_email: &'a GitSettingsField,
    issue_rule: &'a Option<IssueRule>,
    options: &'a [GitSettingsOption],
}

/// A reading, with the destination as a path so that later file operations use it unchanged.
struct Reading {
    settings: GitSettings,
    path: PathBuf,
}

async fn read(runner: &dyn GitRun, id: Option<&str>, cwd: &Path, destination: &Path) -> Result<Reading> {
    let path = match canonicalize(destination).await {
        Ok(path) => path,
        Err(error) if is_missing(&error) => destination.to_owned(),
        Err(error) => return Err(error.into()),
    };
    let raw = contents(&path).await?;
    let path_text = path.to_string_lossy().into_owned();
    let source = Source {
        runner,
        cwd,
        path: &path_text,
        has_content: !raw.is_empty(),
        global: id.is_none(),
    };
    let (name, email, effective_name, effective_email, issue) = tokio::try_join!(
        source.own("user.name"),
        source.own("user.email"),
        source.effective("user.name"),
        source.effective("user.email"),
        async {
            match id {
                Some(_) => source.own(ISSUE_KEY).await,
                None => Ok(None),
            }
        },
    )?;
    let issue_rule = match issue.as_deref().filter(|text| !text.is_empty()) {
        Some(text) => Some(parse_issue_rule(text).ok_or_else(|| {
            Error::operation_failed(
                "The repository issue-link rule is invalid. Correct gitworkbench.issueRule in Git configuration.",
            )
        })?),
        None => None,
    };
    let options = futures::future::try_join_all(GIT_OPTION_KEYS.map(|key| source.option(key))).await?;
    let values = SnapshotValues {
        id,
        path: &path_text,
        name: &name,
        email: &email,
        effective_name: &effective_name,
        effective_email: &effective_email,
        issue_rule: &issue_rule,
        options: &options,
    };
    let snapshot = sha256_hex(serde_json::to_string(&(&values, sha256_hex(&raw)))?);
    // The token above covers the whole values. What the dialog shows is bounded, and a value it
    // sends back as it was shown is not a change, so a shortened one is never written.
    let text = |value: Option<String>| value.map(|value| shortened(value, MAX_TEXT));
    let field = |field: GitSettingsField| GitSettingsField {
        value: text(field.value),
        origin: text(field.origin),
        scope: text(field.scope),
    };
    let settings = GitSettings {
        id: id.map(str::to_owned),
        path: path_text,
        snapshot,
        name: text(name),
        email: text(email),
        effective_name: field(effective_name),
        effective_email: field(effective_email),
        issue_rule,
        options: Some(
            options
                .into_iter()
                .map(|option| GitSettingsOption {
                    key: option.key,
                    value: text(option.value),
                    effective: field(option.effective),
                })
                .collect(),
        ),
    };
    check_contract(&settings)?;
    Ok(Reading { settings, path })
}

/// Refuses a reading the contract's schema would reject. Values are shortened before; a path of
/// that length is a backend failure and never reaches the renderer.
fn check_contract(settings: &GitSettings) -> Result<()> {
    let text = |value: &Option<String>| value.as_deref().is_none_or(|value| contract_len(value) <= MAX_TEXT);
    let field = |field: &GitSettingsField| text(&field.value) && text(&field.origin) && text(&field.scope);
    let within = contract_len(&settings.path) <= MAX_TEXT
        && text(&settings.name)
        && text(&settings.email)
        && field(&settings.effective_name)
        && field(&settings.effective_email)
        && settings
            .options
            .iter()
            .flatten()
            .all(|option| text(&option.value) && field(&option.effective));
    if within {
        Ok(())
    } else {
        Err(Error::internal("Git settings exceed the bounds of the contract."))
    }
}

/// Reads the settings of the repository `id` (or the global ones when `id` is `None`) that
/// `destination` holds, and the values in effect in `cwd`. Nothing is written.
pub async fn read_git_settings(
    runner: &dyn GitRun,
    id: Option<&str>,
    cwd: &Path,
    destination: &Path,
) -> Result<GitSettings> {
    Ok(read(runner, id, cwd, destination).await?.settings)
}

/// Saves reviewed settings to `destination` and returns the new reading.
///
/// Holds Git's config lock; edits a private copy, then atomically publishes the whole reviewed
/// change. Fails with `STALE_SNAPSHOT` when anything the request's snapshot covers has changed,
/// and writes nothing when the request changes nothing.
pub async fn save_git_settings(
    runner: &dyn GitRun,
    cwd: &Path,
    destination: &Path,
    input: &SaveGitSettings,
) -> Result<GitSettings> {
    save(runner, cwd, destination, input, |_| {}).await
}

fn stale() -> Error {
    Error::stale_snapshot("Settings changed outside this dialog. Reload settings before saving.")
}

fn issue_rule_json(rule: &IssueRule) -> Result<String> {
    Ok(serde_json::to_string(rule)?)
}

async fn save(
    runner: &dyn GitRun,
    cwd: &Path,
    destination: &Path,
    input: &SaveGitSettings,
    after_rename: fn(&Path),
) -> Result<GitSettings> {
    let request = input
        .normalized()
        .map_err(|invalid| Error::internal(format!("The Git settings request is invalid: {}", invalid.0)))?;
    if request.id.is_none() && request.issue_rule.is_some() {
        return Err(Error::invalid_request("Issue links belong to a repository."));
    }
    let id = request.id.as_deref();
    let before = read(runner, id, cwd, destination).await?;
    if before.settings.snapshot != request.snapshot {
        return Err(stale());
    }
    let current = &before.settings;
    let current_option = |key: GitOptionKey| {
        current
            .options
            .iter()
            .flatten()
            .find(|option| option.key == key)
            .and_then(|option| option.value.clone())
    };
    let requested_options = request.options.as_deref().unwrap_or_default();
    if current.name == request.name
        && current.email == request.email
        && current.issue_rule == request.issue_rule
        && requested_options
            .iter()
            .all(|entry| entry.value == current_option(entry.key))
    {
        return Ok(before.settings);
    }
    let mut changes: Vec<(&str, Option<String>, Option<String>)> = vec![
        ("user.name", request.name.clone(), current.name.clone()),
        ("user.email", request.email.clone(), current.email.clone()),
    ];
    for entry in requested_options {
        changes.push((entry.key.as_str(), entry.value.clone(), current_option(entry.key)));
    }
    if id.is_some() {
        changes.push((
            ISSUE_KEY,
            request.issue_rule.as_ref().map(issue_rule_json).transpose()?,
            current.issue_rule.as_ref().map(issue_rule_json).transpose()?,
        ));
    }
    let mut lock = ConfigLock::acquire(lock_path_of(&before.path), FilePermissions::private())
        .await
        .map_err(|_| Error::operation_failed(LOCKED))?;
    let outcome = async {
        if read(runner, id, cwd, destination).await?.settings.snapshot != request.snapshot {
            return Err(stale());
        }
        let temporary = tempfile::Builder::new().prefix("workbench-settings-").tempdir()?;
        let copy = temporary.path().join("config");
        write_private_copy(&copy, &contents(&before.path).await?).await?;
        let copy_argument = copy.to_string_lossy().into_owned();
        for (key, value, old) in &changes {
            if value == old {
                continue;
            }
            let mut args = git_args!["config", "--file", copy_argument.as_str(), "--no-includes"];
            match value {
                None => args.extend(git_args!["--unset-all", *key]),
                Some(value) => args.extend(git_args!["--replace-all", *key, value.as_str()]),
            }
            runner
                .run(
                    &args,
                    RunOptions::new(cwd)
                        .timeout_ms(TIMEOUT_MS)
                        .max_output_bytes(MAX_OUTPUT_BYTES),
                )
                .await?;
        }
        if read(runner, id, cwd, destination).await?.settings.snapshot != request.snapshot {
            return Err(stale());
        }
        let permissions = match tokio::fs::symlink_metadata(&before.path).await {
            Ok(info) => FilePermissions::of(&info),
            Err(error) if is_missing(&error) => FilePermissions::private(),
            Err(error) => return Err(error.into()),
        };
        lock.set_permissions(permissions).await?;
        let content = tokio::fs::read(&copy).await?;
        lock.publish(&content, &before.path, after_rename).await?;
        Ok(())
    }
    .await;
    drop(lock);
    outcome?;
    Ok(read(runner, id, cwd, destination).await?.settings)
}
