//! Signing settings of one repository, and verification of signed commits and tags.
//!
//! Settings are read with Git's own precedence rules and written only to the repository's shared
//! configuration file, under Git's lock, as one reviewed change. Verification interprets GnuPG's
//! machine status lines only: human-readable diagnostics and key user IDs never cross IPC.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_repository_id, is_snapshot, Validate, Validation,
};
use crate::text::contract_len;

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;

const TIMEOUT_MS: u64 = 10_000;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// `repositorySigningModeSchema`: how one commit or tag is signed, whatever the configuration says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySigningMode {
    Inherit,
    Gpg,
    Unsigned,
}

/// `repositorySigningSettingsSchema`: the effective and the repository-local signing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySigningSettings {
    pub repository_id: String,
    /// The effective `user.signingkey`, from any scope.
    pub key: Option<String>,
    /// `user.signingkey` of the repository's own configuration.
    pub local_key: Option<String>,
    /// The effective `gpg.format`; `openpgp` when unset.
    pub format: String,
    pub commits: bool,
    pub tags: bool,
    /// `commit.gpgsign` of the repository's own configuration; `None` when it inherits.
    pub local_commits: Option<bool>,
    /// `tag.gpgsign` of the repository's own configuration; `None` when it inherits.
    pub local_tags: Option<bool>,
    /// Changes whenever any value above or the configuration file itself changes.
    pub snapshot: String,
}

/// `repositorySigningSettingsRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySigningSettingsRequest {
    pub id: String,
    pub snapshot: String,
    /// The repository-local key; `None` removes it so the inherited key applies.
    #[serde(deserialize_with = "required_nullable")]
    pub key: Option<String>,
    /// Absent leaves `commit.gpgsign` alone, `Some(None)` removes the local value.
    #[serde(
        default,
        deserialize_with = "nullable_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub commits: Option<Option<bool>>,
    /// Absent leaves `tag.gpgsign` alone, `Some(None)` removes the local value.
    #[serde(
        default,
        deserialize_with = "nullable_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub tags: Option<Option<bool>>,
}

impl Validate for RepositorySigningSettingsRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_snapshot(&self.snapshot), "snapshot")?;
        check(self.key.as_deref().is_none_or(is_signing_key), "signing key")
    }
}

/// The kind of object whose signature is verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignedObjectKind {
    Commit,
    Tag,
}

impl SignedObjectKind {
    /// The name Git uses for the object type.
    pub fn as_str(self) -> &'static str {
        match self {
            SignedObjectKind::Commit => "commit",
            SignedObjectKind::Tag => "tag",
        }
    }
}

/// `repositoryVerifySignatureRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryVerifySignatureRequest {
    pub id: String,
    /// An exact object ID: no revision expression reaches Git.
    pub object_id: String,
    pub kind: SignedObjectKind,
}

impl Validate for RepositoryVerifySignatureRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_object_id(&self.object_id), "object id")
    }
}

/// The verdict on one signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositorySignatureStatus {
    Valid,
    Untrusted,
    Invalid,
    MissingKey,
    Expired,
    Revoked,
    Unsigned,
    Unsupported,
    Unavailable,
}

/// `repositorySignatureSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySignature {
    pub status: RepositorySignatureStatus,
    /// The fingerprint of the key that made a good signature.
    pub fingerprint: Option<String>,
}

/// A field the schema requires but allows to be `null`: an absent key is an error.
fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// A `.nullable().optional()` field whose absence and `null` mean different things.
fn nullable_optional<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// A 16, 40 or 64 digit hexadecimal key ID or fingerprint, optionally forced with a final `!`.
fn is_signing_key(value: &str) -> bool {
    let digits = value.strip_suffix('!').unwrap_or(value);
    matches!(digits.len(), 16 | 40 | 64) && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_fingerprint(value: &str) -> bool {
    (40..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn bounded(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(TIMEOUT_MS)
        .max_output_bytes(MAX_OUTPUT_BYTES)
}

/// One configuration value, or `None` when Git reports that the key is not set.
async fn read_value(runner: &dyn GitRun, cwd: &Path, key: &str, local: bool, boolean: bool) -> Result<Option<String>> {
    let mut args = git_args!["config"];
    if local {
        args.push("--local".to_owned());
    }
    if boolean {
        args.push("--bool".to_owned());
    }
    args.extend(git_args!["--get", key]);
    match runner.run(&args, bounded(cwd)).await {
        Ok(result) => Ok(Some(
            result.text().trim_end_matches(is_ecmascript_whitespace).to_owned(),
        )),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The values the snapshot covers, in the order the snapshot's JSON lists them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotValues<'a> {
    repository_id: &'a str,
    key: &'a Option<String>,
    local_key: &'a Option<String>,
    format: &'a str,
    commits: bool,
    tags: bool,
    local_commits: Option<bool>,
    local_tags: Option<bool>,
}

/// Reads the signing configuration that applies in `cwd` and the repository's own overrides.
pub async fn read_signing_settings(
    runner: &dyn GitRun,
    cwd: &Path,
    repository_id: &str,
) -> Result<RepositorySigningSettings> {
    let (key, local_key, format, commits, tags, local_commits, local_tags, config) = tokio::try_join!(
        read_value(runner, cwd, "user.signingkey", false, false),
        read_value(runner, cwd, "user.signingkey", true, false),
        read_value(runner, cwd, "gpg.format", false, false),
        read_value(runner, cwd, "commit.gpgsign", false, true),
        read_value(runner, cwd, "tag.gpgsign", false, true),
        read_value(runner, cwd, "commit.gpgsign", true, true),
        read_value(runner, cwd, "tag.gpgsign", true, true),
        signing_config(runner, cwd),
    )?;
    let format = format.unwrap_or_else(|| "openpgp".to_owned());
    let commits = commits.as_deref() == Some("true");
    let tags = tags.as_deref() == Some("true");
    let local_commits = local_commits.map(|value| value == "true");
    let local_tags = local_tags.map(|value| value == "true");
    let values = SnapshotValues {
        repository_id,
        key: &key,
        local_key: &local_key,
        format: &format,
        commits,
        tags,
        local_commits,
        local_tags,
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(&config.bytes);
    let snapshot = hex::encode(Sha256::digest(serde_json::to_string(&(&values, &encoded))?));
    let settings = RepositorySigningSettings {
        repository_id: repository_id.to_owned(),
        key,
        local_key,
        format,
        commits,
        tags,
        local_commits,
        local_tags,
        snapshot,
    };
    let within_contract = is_repository_id(&settings.repository_id)
        && settings.key.as_deref().is_none_or(|value| contract_len(value) <= 4096)
        && settings
            .local_key
            .as_deref()
            .is_none_or(|value| contract_len(value) <= 4096)
        && contract_len(&settings.format) <= 128;
    if !within_contract {
        return Err(Error::internal("Signing settings exceed the bounds of the contract."));
    }
    Ok(settings)
}

/// The repository's shared configuration file as it is now.
struct SigningConfig {
    path: PathBuf,
    bytes: Vec<u8>,
    permissions: FilePermissions,
}

/// `path` without `.` components and without the `..` components that a preceding name cancels.
/// Nothing is looked up in the file system, so links are not followed.
pub(super) fn lexically_normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normal.components().next_back() {
                Some(Component::Normal(_)) => {
                    normal.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normal.push(".."),
            },
            other => normal.push(other.as_os_str()),
        }
    }
    normal
}

/// `path` as an absolute path: against `base` when it is relative, and against the current
/// directory when that is relative too, then normalized lexically.
pub(super) fn resolve(base: &Path, path: &Path) -> PathBuf {
    let mut joined = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    if !joined.is_absolute() {
        if let Ok(current) = std::env::current_dir() {
            joined = current.join(joined);
        }
    }
    lexically_normal(&joined)
}

async fn signing_config(runner: &dyn GitRun, cwd: &Path) -> Result<SigningConfig> {
    let common = runner
        .run(&git_args!["rev-parse", "--git-common-dir"], bounded(cwd))
        .await?
        .text()
        .trim()
        .to_owned();
    let path = resolve(cwd, Path::new(&common)).join("config");
    let info = tokio::fs::symlink_metadata(&path).await?;
    if !info.is_file() || info.len() > MAX_CONFIG_BYTES {
        return Err(Error::unavailable(
            "Signing settings require a regular Git config smaller than 1 MiB.",
        ));
    }
    let bytes = tokio::fs::read(&path).await?;
    Ok(SigningConfig {
        path,
        bytes,
        permissions: FilePermissions::of(&info),
    })
}

/// The path of the lock file Git and this application create beside a configuration file.
pub(super) fn lock_path_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The permissions a lock file takes over from the configuration file it will replace: the
/// permission bits on POSIX systems, the read-only attribute on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FilePermissions {
    #[cfg(unix)]
    mode: u32,
    #[cfg(not(unix))]
    readonly: bool,
}

impl FilePermissions {
    /// Readable and writable by the owner only.
    // Only the settings module starts from private permissions.
    pub(super) fn private() -> Self {
        Self {
            #[cfg(unix)]
            mode: 0o600,
            #[cfg(not(unix))]
            readonly: false,
        }
    }

    pub(super) fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            #[cfg(unix)]
            mode: std::os::unix::fs::MetadataExt::mode(metadata) & 0o777,
            #[cfg(not(unix))]
            readonly: metadata.permissions().readonly(),
        }
    }
}

/// Git's lock on a configuration file, held from its exclusive creation until it is renamed over
/// the file or released. The settings module publishes through the same lock.
///
/// Dropping an unpublished lock removes the lock file, also when the operation that holds it is
/// abandoned half-way.
pub(super) struct ConfigLock {
    file: Option<tokio::fs::File>,
    path: PathBuf,
    published: bool,
}

impl ConfigLock {
    /// Creates the lock file, failing when it exists. On POSIX systems `permissions` are requested
    /// at creation and so are still subject to the process's umask.
    pub(super) async fn acquire(path: PathBuf, permissions: FilePermissions) -> std::io::Result<Self> {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(permissions.mode);
        #[cfg(windows)]
        if permissions.readonly {
            const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
            options.attributes(FILE_ATTRIBUTE_READONLY);
        }
        #[cfg(not(any(unix, windows)))]
        let _ = permissions;
        let file = options.open(&path).await?;
        Ok(Self {
            file: Some(file),
            path,
            published: false,
        })
    }

    /// Gives the open lock file exactly `permissions`, whatever the umask is.
    // Only the settings module adjusts a lock after creating it.
    pub(super) async fn set_permissions(&self, permissions: FilePermissions) -> std::io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        #[cfg(unix)]
        let wanted = std::os::unix::fs::PermissionsExt::from_mode(permissions.mode);
        #[cfg(not(unix))]
        let wanted = {
            let mut wanted = file.metadata().await?.permissions();
            wanted.set_readonly(permissions.readonly);
            wanted
        };
        file.set_permissions(wanted).await
    }

    /// Writes the whole new configuration to the lock and renames it over `destination`.
    /// `after_rename` runs once the rename has happened.
    pub(super) async fn publish(
        &mut self,
        content: &[u8],
        destination: &Path,
        after_rename: fn(&Path),
    ) -> std::io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.write_all(content).await?;
            file.flush().await?;
            file.sync_all().await?;
        }
        tokio::fs::rename(&self.path, destination).await?;
        after_rename(destination);
        self.published = true;
        Ok(())
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        drop(self.file.take());
        // After the rename another Git process may already own a new lock at this path.
        if !self.published {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Writes a private working copy of a configuration file, readable by the owner only.
pub(super) async fn write_private_copy(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(content).await?;
    file.flush().await
}

type Change = (&'static str, Option<String>, Option<String>);

/// Prepares all changed signing keys privately, then publishes them under Git's lock without
/// changing unrelated configuration.
pub async fn set_signing_key(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &RepositorySigningSettingsRequest,
) -> Result<RepositorySigningSettings> {
    let before = read_signing_settings(runner, cwd, &request.id).await?;
    if before.snapshot != request.snapshot {
        return Err(Error::stale_snapshot(
            "Signing settings changed. Reopen settings before saving.",
        ));
    }
    let mut changes: Vec<Change> = vec![("user.signingkey", request.key.clone(), before.local_key.clone())];
    for (key, next, old) in [
        ("commit.gpgsign", request.commits, before.local_commits),
        ("tag.gpgsign", request.tags, before.local_tags),
    ] {
        if let Some(next) = next {
            changes.push((
                key,
                next.map(|value| value.to_string()),
                old.map(|value| value.to_string()),
            ));
        }
    }
    if changes.iter().all(|(_, next, old)| next == old) {
        return Ok(before);
    }
    let config = signing_config(runner, cwd).await?;
    let mut lock = ConfigLock::acquire(lock_path_of(&config.path), config.permissions).await?;
    let outcome = publish_signing_changes(runner, cwd, request, &config, &changes, &mut lock).await;
    drop(lock);
    outcome?;
    read_signing_settings(runner, cwd, &request.id).await
}

async fn publish_signing_changes(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &RepositorySigningSettingsRequest,
    config: &SigningConfig,
    changes: &[Change],
    lock: &mut ConfigLock,
) -> Result<()> {
    let stale = || Error::stale_snapshot("Signing settings changed. Reopen settings.");
    if read_signing_settings(runner, cwd, &request.id).await?.snapshot != request.snapshot {
        return Err(stale());
    }
    let temporary = tempfile::Builder::new().prefix("workbench-signing-config-").tempdir()?;
    let copy = temporary.path().join("config");
    write_private_copy(&copy, &config.bytes).await?;
    let copy_argument = copy.to_string_lossy().into_owned();
    for (key, next, old) in changes {
        if next == old {
            continue;
        }
        let mut args = git_args!["config", "--file", copy_argument.as_str(), "--no-includes"];
        match next {
            None => args.extend(git_args!["--unset-all", *key]),
            Some(value) => args.extend(git_args!["--replace-all", *key, value.as_str()]),
        }
        runner.run(&args, bounded(cwd)).await?;
    }
    if read_signing_settings(runner, cwd, &request.id).await?.snapshot != request.snapshot {
        return Err(stale());
    }
    let content = tokio::fs::read(&copy).await?;
    lock.publish(&content, &config.path, |_| {}).await?;
    Ok(())
}

/// The lines of `text` as `split(/\r?\n/)` gives them: a carriage return belongs to the line
/// ending only when a line feed follows it.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut pieces = text.split('\n').peekable();
    std::iter::from_fn(move || {
        let piece = pieces.next()?;
        Some(if pieces.peek().is_some() {
            piece.strip_suffix('\r').unwrap_or(piece)
        } else {
            piece
        })
    })
}

/// Interprets machine status only: human-readable diagnostics and key UIDs never cross IPC.
///
/// `success` says whether Git itself accepted the signature. A status that names a fingerprint
/// which is not one is refused rather than forwarded.
pub fn parse_signature_status(stderr: &str, success: bool) -> Result<RepositorySignature> {
    let records: Vec<Vec<&str>> = lines(stderr)
        .filter_map(|line| line.strip_prefix("[GNUPG:] "))
        .map(|record| record.split(' ').collect())
        .collect();
    let has = |name: &str| records.iter().any(|record| record.first() == Some(&name));
    let fingerprint = records
        .iter()
        .find(|record| record.first() == Some(&"VALIDSIG"))
        .and_then(|record| record.get(1))
        .map(|value| (*value).to_owned());
    let status = if has("BADSIG") {
        RepositorySignatureStatus::Invalid
    } else if has("REVKEYSIG") {
        RepositorySignatureStatus::Revoked
    } else if has("EXPKEYSIG") || has("EXPSIG") {
        RepositorySignatureStatus::Expired
    } else if has("NO_PUBKEY") {
        RepositorySignatureStatus::MissingKey
    } else if success && has("VALIDSIG") {
        if has("TRUST_FULLY") || has("TRUST_ULTIMATE") {
            RepositorySignatureStatus::Valid
        } else {
            RepositorySignatureStatus::Untrusted
        }
    } else {
        RepositorySignatureStatus::Unavailable
    };
    if fingerprint.as_deref().is_some_and(|value| !is_fingerprint(value)) {
        return Err(Error::internal("The signature status names an invalid fingerprint."));
    }
    Ok(RepositorySignature { status, fingerprint })
}

/// Whether a line of `text` starts with one of `prefixes`. Lines start where the multiline `^` of
/// a JavaScript regular expression matches: after a line feed, a carriage return, U+2028 or U+2029.
fn has_line_starting_with(text: &str, prefixes: &[&str]) -> bool {
    let mut at_line_start = true;
    for (index, character) in text.char_indices() {
        if at_line_start && prefixes.iter().any(|prefix| text[index..].starts_with(prefix)) {
            return true;
        }
        at_line_start = matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    }
    false
}

/// Verifies the signature of exactly the named commit or tag object.
///
/// Only OpenPGP signatures are verified; another format is reported as unsupported. The whole
/// verification is cancelled after ten seconds.
pub async fn verify_signature(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &RepositoryVerifySignatureRequest,
) -> Result<RepositorySignature> {
    let deadline = CancellationToken::new();
    let verification = verify_until(runner, cwd, request, &deadline);
    tokio::pin!(verification);
    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_millis(TIMEOUT_MS)) => deadline.cancel(),
        outcome = &mut verification => return outcome,
    }
    verification.await
}

async fn verify_until(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &RepositoryVerifySignatureRequest,
    deadline: &CancellationToken,
) -> Result<RepositorySignature> {
    let options = || bounded(cwd).cancel(Some(deadline.clone()));
    let kind = request.kind.as_str();
    let object_id = request.object_id.as_str();
    // Exact object IDs, no revision expressions or tag peeling: verify the tag object itself.
    let object_type = runner
        .run(&git_args!["cat-file", "-t", object_id], options())
        .await?
        .text()
        .trim()
        .to_owned();
    if object_type != kind {
        return Err(Error::internal(
            "The selected object has a different type. Refresh and try again.",
        ));
    }
    let raw = runner
        .run(&git_args!["cat-file", kind, object_id], options())
        .await?
        .text();
    let header = raw.split("\n\n").next().unwrap_or("");
    let signed = match request.kind {
        SignedObjectKind::Commit => has_line_starting_with(header, &["gpgsig ", "gpgsig-sha256 "]),
        SignedObjectKind::Tag => [
            "\n-----BEGIN PGP SIGNATURE-----",
            "\n-----BEGIN SSH SIGNATURE-----",
            "\n-----BEGIN SIGNED MESSAGE-----",
        ]
        .iter()
        .any(|marker| raw.contains(marker)),
    };
    if !signed {
        return Ok(RepositorySignature {
            status: RepositorySignatureStatus::Unsigned,
            fingerprint: None,
        });
    }
    let openpgp = match request.kind {
        SignedObjectKind::Commit => has_line_starting_with(
            header,
            &[
                "gpgsig -----BEGIN PGP SIGNATURE-----",
                "gpgsig-sha256 -----BEGIN PGP SIGNATURE-----",
            ],
        ),
        SignedObjectKind::Tag => raw.contains("\n-----BEGIN PGP SIGNATURE-----"),
    };
    if !openpgp {
        return Ok(RepositorySignature {
            status: RepositorySignatureStatus::Unsupported,
            fingerprint: None,
        });
    }
    let verification = runner
        .run(
            &git_args!["-c", "gpg.format=openpgp", format!("verify-{kind}"), "--raw", object_id],
            options(),
        )
        .await;
    match verification {
        Ok(result) => parse_signature_status(&result.stderr, true),
        Err(error) => match error.git_command() {
            Some(command) => parse_signature_status(&command.stderr, false),
            None => Err(error),
        },
    }
}
