//! Patch import: bounded reading, path checks and reviewed previews.
//!
//! A patch is untrusted input that Git turns into file changes. Before Git may strip the `a/` and
//! `b/` prefixes, every path the patch names, in its own headers and as Git parses them, has to stay
//! inside the working tree, outside `.git` and off symbolic links. A preview keeps the exact bytes
//! that were checked, so what the user reviewed is what is applied, whatever happens to the file or
//! the clipboard afterwards. Nothing here changes the index, the working tree or a reference: the
//! preflight of a mailbox works in a temporary index and is discarded.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::file_history::{is_revision_path, js_trim};
use crate::error::{Error, Result};
use crate::git::{redact_url_credentials, CommandResult, GitRun, GitVersion, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_object_id, is_repository_id, is_snapshot, is_uuid, items_between, Validate, Validation,
};
use crate::operations::registry::OwnerId;
use crate::text::truncate_utf16;

/// The largest patch that is read, previewed or produced from a mailbox.
pub const MAXIMUM_PATCH_BYTES: usize = 8 * 1024 * 1024;
/// Previews, finished and in preparation, that may exist at once.
const MAXIMUM_PREVIEWS: usize = 16;
/// Mailbox parts that one import may contain.
const MAXIMUM_MAILBOX_PATCHES: usize = 100;
/// File changes one patch may contain.
const MAXIMUM_PATCH_FILES: usize = 1_000;
/// How long the preflight of one patch may take before its Git commands are cancelled.
const PREFLIGHT_DEADLINE: Duration = Duration::from_secs(20);
/// How long a preview waits for the user's decision.
const PREVIEW_LIFETIME: Duration = Duration::from_secs(10 * 60);
const PREVIEW_MESSAGE_LIMIT: usize = 4_096;

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

/// `repositoryPatchTargetSchema`: what a patch is exported from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryPatchTarget {
    Commit {
        commit_id: String,
        /// The parent to compare a merge commit with, counted from one.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        parent: Option<u8>,
    },
    Stash {
        stash_id: String,
    },
    Working {
        paths: Vec<String>,
        include_untracked: bool,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        changes_snapshot: Option<String>,
    },
}

impl Validate for RepositoryPatchTarget {
    fn validate(&self) -> Validation {
        match self {
            Self::Commit { commit_id, parent } => {
                check(is_object_id(commit_id), "patch commit id")?;
                check(
                    parent.is_none_or(|parent| (1..=64).contains(&parent)),
                    "patch commit parent",
                )
            }
            Self::Stash { stash_id } => check(is_object_id(stash_id), "patch stash id"),
            Self::Working {
                paths,
                include_untracked: _,
                changes_snapshot,
            } => {
                items_between(paths, 1, 1_000, "patch paths")?;
                check(
                    paths.iter().all(|path| !path.is_empty() && is_revision_path(path)),
                    "patch path",
                )?;
                check(
                    changes_snapshot.as_deref().is_none_or(is_snapshot),
                    "patch changes snapshot",
                )
            }
        }
    }
}

/// `repositoryPatchExportRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPatchExportRequest {
    pub id: String,
    pub target: RepositoryPatchTarget,
}

impl Validate for RepositoryPatchExportRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.target.validate()
    }
}

/// Where an imported patch is read from. The renderer names the source, never the content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatchSource {
    File,
    Clipboard,
}

/// `repositoryPatchImportRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPatchImportRequest {
    pub id: String,
    pub source: PatchSource,
}

impl Validate for RepositoryPatchImportRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatchPreviewState {
    /// The patch applies to the index and the working tree as they are.
    Clean,
    /// The patch does not apply directly; applying it attempts a three-way merge.
    Warning,
    /// The patch is refused. Its preview can be shown but never applied.
    Invalid,
}

/// `repositoryPatchPreviewSchema`: the outcome of a preflight and the token that applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPatchPreview {
    pub token: String,
    pub location: String,
    pub state: PatchPreviewState,
    pub message: String,
    /// The size of the source that was read, which for a mailbox differs from the staged delta.
    pub byte_length: u32,
}

/// `repositoryPatchApplyRequestSchema`. A token is the only way to name a patch: the renderer
/// cannot supply content or Git options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPatchApplyRequest {
    pub id: String,
    pub token: String,
}

impl Validate for RepositoryPatchApplyRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_uuid(&self.token), "patch token")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatchExportStatus {
    Saved,
    Cancelled,
}

/// `repositoryPatchExportResultSchema`: the outcome of saving a patch or a historical file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPatchExportResult {
    pub status: PatchExportStatus,
    #[serde(deserialize_with = "strict::nullable")]
    pub path: Option<String>,
    pub byte_length: u32,
    pub message: String,
}

/// Which backslash escapes, besides octal bytes, name a control character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CEscapes {
    /// `\t`, `\n` and `\r`.
    Basic,
    /// Also `\a`, `\b`, `\f` and `\v`.
    All,
}

/// Decodes the inside of a path Git printed as a quoted C string.
///
/// Octal escapes are single bytes, so a multi-byte character arrives as several of them and the
/// result is decoded as UTF-8 only at the end; bytes that do not form UTF-8 become U+FFFD. An
/// escape value above 255 keeps its low eight bits. An escaped character outside the Basic
/// Multilingual Plane becomes two U+FFFD. Returns `None` when the text ends in a lone backslash.
pub(super) fn decode_c_string(inner: &str, escapes: CEscapes) -> Option<String> {
    fn push(bytes: &mut Vec<u8>, character: char) {
        let mut buffer = [0_u8; 4];
        bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
    }
    let mut bytes: Vec<u8> = Vec::with_capacity(inner.len());
    let mut characters = inner.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\\' {
            push(&mut bytes, character);
            continue;
        }
        let mut octal: u32 = 0;
        let mut digits = 0;
        while digits < 3 {
            let Some(digit) = characters.peek().and_then(|next| next.to_digit(8)) else {
                break;
            };
            octal = octal * 8 + digit;
            digits += 1;
            characters.next();
        }
        if digits > 0 {
            bytes.push((octal & 0xff) as u8);
            continue;
        }
        let escaped = characters.next()?;
        let control = match (escaped, escapes) {
            ('t', _) => Some(b'\t'),
            ('n', _) => Some(b'\n'),
            ('r', _) => Some(b'\r'),
            ('b', CEscapes::All) => Some(0x08),
            ('f', CEscapes::All) => Some(0x0c),
            ('v', CEscapes::All) => Some(0x0b),
            ('a', CEscapes::All) => Some(0x07),
            _ => None,
        };
        match control {
            Some(byte) => bytes.push(byte),
            None if escaped.len_utf16() == 2 => {
                push(&mut bytes, char::REPLACEMENT_CHARACTER);
                push(&mut bytes, char::REPLACEMENT_CHARACTER);
            }
            None => push(&mut bytes, escaped),
        }
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn size_is_allowed(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAXIMUM_PATCH_BYTES {
        return Err(Error::invalid_request("Choose a nonempty patch no larger than 8 MiB."));
    }
    Ok(())
}

/// Returns the patch unchanged when it is neither empty nor larger than 8 MiB.
pub fn checked_patch(bytes: Vec<u8>) -> Result<Vec<u8>> {
    size_is_allowed(&bytes)?;
    Ok(bytes)
}

/// Reads a patch the user chose. Only a regular file is read, and never more than the limit plus
/// one byte, so a device, a pipe or an enormous file cannot stall or exhaust the backend.
pub async fn read_patch_file(path: &Path) -> Result<Vec<u8>> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // Without this, opening a FIFO waits for a writer before its type can be checked.
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let file = options.open(path).await?;
    if !file.metadata().await?.is_file() {
        return Err(Error::invalid_request("Choose a regular patch file."));
    }
    let mut bytes = Vec::new();
    file.take(MAXIMUM_PATCH_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    checked_patch(bytes)
}

fn unsafe_path() -> Error {
    Error::invalid_request("The patch contains an unsafe or unsupported path.")
}

/// A drive prefix as a case-insensitive Unicode pattern sees it: the long s and the Kelvin sign
/// fold to ASCII letters.
fn has_drive_prefix(path: &str) -> bool {
    let mut characters = path.chars();
    matches!(characters.next(), Some(first) if first.is_ascii_alphabetic() || first == '\u{17f}' || first == '\u{212a}')
        && characters.next() == Some(':')
}

/// Refuses a path that is absolute, names a drive, leaves the working tree or enters `.git`.
fn safe_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || has_drive_prefix(path)
        || (cfg!(windows) && path.contains(['\\', '\r', '\n']))
        || path.contains('\0')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == ".." || part == "." || part.to_lowercase() == ".git")
    {
        return Err(unsafe_path());
    }
    Ok(())
}

/// The path in a patch header line, without the timestamp a traditional diff appends.
fn header_path(value: &str) -> Result<String> {
    if !value.starts_with('"') {
        return Ok(value.split('\t').next().unwrap_or_default().to_owned());
    }
    // Git quotes paths as C strings, including UTF-8 octal bytes.
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^"((?:[^"\\]|\\[^\n\r\u{2028}\u{2029}])*)""#));
    QUOTED
        .captures(value)
        .and_then(|captures| captures.get(1))
        .and_then(|quoted| decode_c_string(quoted.as_str(), CEscapes::Basic))
        .ok_or_else(|| Error::invalid_request("Invalid quoted patch path."))
}

const PATH_HEADERS: [&str; 6] = ["--- ", "+++ ", "rename from ", "rename to ", "copy from ", "copy to "];

/// How many lines a hunk header announces. A count too large to represent never runs out.
fn hunk_length(count: Option<regex::Match<'_>>) -> i64 {
    count.map_or(1, |digits| digits.as_str().parse().unwrap_or(i64::MAX))
}

/// The paths named by the patch's own header lines, each checked, in order of first appearance.
///
/// Hunk bodies are skipped by their announced length, so content that merely looks like a header
/// (`--- /etc/passwd` as a removed line) is not mistaken for one.
fn header_paths(text: &str) -> Result<Vec<String>> {
    static HUNK: LazyLock<Regex> = LazyLock::new(|| pattern(r"^@@ -[0-9]+(?:,([0-9]+))? \+[0-9]+(?:,([0-9]+))? @@"));
    static PREFIXED: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"^diff --git (?:"a/|a/)[^\n\r\u{2028}\u{2029}]+ (?:"b/|b/)"#));
    let mut old_remaining: i64 = 0;
    let mut new_remaining: i64 = 0;
    let mut paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in text.split('\n') {
        if old_remaining > 0 || new_remaining > 0 {
            if line.starts_with(' ') || line.starts_with('-') {
                old_remaining = old_remaining.saturating_sub(1);
            }
            if line.starts_with(' ') || line.starts_with('+') {
                new_remaining = new_remaining.saturating_sub(1);
            }
            continue;
        }
        if let Some(hunk) = HUNK.captures(line) {
            old_remaining = hunk_length(hunk.get(1));
            new_remaining = hunk_length(hunk.get(2));
            continue;
        }
        if line.starts_with("diff --git ") && !PREFIXED.is_match(line) {
            return Err(Error::invalid_request(
                "Use a Git patch with relative a/ and b/ path prefixes.",
            ));
        }
        let Some((index, rest)) = PATH_HEADERS
            .iter()
            .enumerate()
            .find_map(|(index, prefix)| line.strip_prefix(prefix).map(|rest| (index, rest)))
        else {
            continue;
        };
        let value = header_path(rest)?;
        if value == "/dev/null" {
            continue;
        }
        safe_path(&value)?;
        let path = if index < 2 {
            value
                .strip_prefix("a/")
                .or_else(|| value.strip_prefix("b/"))
                .unwrap_or(&value)
                .to_owned()
        } else {
            value
        };
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// A line terminator as a multi-line JavaScript pattern sees it.
fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The path in one record of `git apply --numstat -z`: what follows the two counts.
fn numstat_path(record: &str) -> &str {
    let mut tabs = record.match_indices('\t');
    match (tabs.next(), tabs.next()) {
        (Some(_), Some((second, _))) => &record[second + 1..],
        _ => record,
    }
}

/// Checks Git's parsed paths as well as original headers before allowing Git to strip prefixes.
///
/// A symbolic link or submodule change is refused outright, and so is any path with an existing
/// symbolic link among its components, because Git would follow it out of the working tree.
pub async fn validate_patch(runner: &dyn GitRun, cwd: &Path, bytes: &[u8]) -> Result<()> {
    static LINK_MODE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"^(?:old mode|new mode|new file mode|deleted file mode|index .*) (?:120000|160000)$")
    });
    let text = String::from_utf8_lossy(bytes);
    if text.split(is_line_terminator).any(|line| LINK_MODE.is_match(line)) {
        return Err(Error::invalid_request(
            "Symlink and submodule patches are not supported.",
        ));
    }
    let header_paths = header_paths(&text)?;
    let result = runner
        .run(
            &git_args!["apply", "--numstat", "-z", "-"],
            RunOptions::new(cwd)
                .stdin(bytes)
                .max_output_bytes(1024 * 1024)
                .timeout_ms(10_000),
        )
        .await?;
    let output = result.text();
    let paths: Vec<&str> = output
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(numstat_path)
        .collect();
    if paths.is_empty() || paths.len() > MAXIMUM_PATCH_FILES {
        return Err(Error::invalid_request(
            "The patch must contain between 1 and 1,000 file changes.",
        ));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for path in paths.into_iter().chain(header_paths.iter().map(String::as_str)) {
        if !seen.insert(path) {
            continue;
        }
        safe_path(path)?;
        let mut current: OsString = cwd.as_os_str().to_owned();
        for part in path.split('/') {
            current.push(std::path::MAIN_SEPARATOR_STR);
            current.push(part);
            match tokio::fs::symlink_metadata(&current).await {
                Ok(details) if details.file_type().is_symlink() => {
                    return Err(Error::invalid_request("Patch paths must not follow symbolic links."));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

/// Whether a line is the separator `git format-patch` writes before each commit:
/// `From <commit> Mon Sep 17 00:00:00 2001`.
fn is_mailbox_separator(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    let digits = rest
        .iter()
        .take_while(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .count();
    (digits == 40 || digits == 64)
        && rest[digits..]
            .strip_prefix(b" Mon Sep 17 ")
            .is_some_and(|tail| !tail.is_empty())
}

/// Offsets of the mailbox separator lines. A line starts after a line feed or a carriage return.
fn mailbox_boundaries(bytes: &[u8]) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut start = 0;
    loop {
        let end = bytes[start..]
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))
            .map_or(bytes.len(), |offset| start + offset);
        if is_mailbox_separator(&bytes[start..end]) {
            boundaries.push(start);
        }
        if end >= bytes.len() {
            return boundaries;
        }
        start = end + 1;
    }
}

/// A private directory for the temporary index of a mailbox preflight, removed when dropped.
fn series_directory() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("git-workbench-patch-series-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

/// A format-patch mailbox becomes one staged delta; it never creates commits or advances HEAD.
///
/// Returns `None` for anything that is not a series of at least two patches. Otherwise every part
/// is checked, then applied in order to a temporary copy of the index, and the difference between
/// the index before and after is returned with the number of parts.
async fn mailbox_delta(runner: &dyn GitRun, cwd: &Path, bytes: &[u8]) -> Result<Option<(Vec<u8>, usize)>> {
    let boundaries = mailbox_boundaries(bytes);
    if boundaries.len() < 2 {
        return Ok(None);
    }
    if !js_trim(&String::from_utf8_lossy(&bytes[..boundaries[0]])).is_empty() {
        return Err(Error::invalid_request(
            "The mailbox has content before its first commit patch.",
        ));
    }
    if boundaries.len() > MAXIMUM_MAILBOX_PATCHES {
        return Err(Error::invalid_request("Import at most 100 patches in a mailbox."));
    }
    let parts: Vec<&[u8]> = boundaries
        .iter()
        .enumerate()
        .map(|(index, start)| &bytes[*start..boundaries.get(index + 1).copied().unwrap_or(bytes.len())])
        .collect();
    for part in &parts {
        validate_patch(runner, cwd, part).await?;
    }
    let directory = series_directory()?;
    let index_file = directory.path().join("index");
    let options = || {
        RunOptions::new(cwd)
            .index_file(&index_file)
            .timeout_ms(10_000)
            .max_output_bytes(MAXIMUM_PATCH_BYTES)
    };
    runner.run(&git_args!["read-tree", "--empty"], options()).await?;
    let entries = runner
        .run(
            &git_args!["ls-files", "--stage", "-z"],
            RunOptions::new(cwd).max_output_bytes(MAXIMUM_PATCH_BYTES),
        )
        .await?;
    runner
        .run(
            &git_args!["update-index", "-z", "--index-info"],
            options().stdin(entries.stdout),
        )
        .await?;
    let base = runner.run(&git_args!["write-tree"], options()).await?;
    let base = js_trim(&base.text()).to_owned();
    for (index, part) in parts.iter().enumerate() {
        let applied = runner
            .run(
                &git_args!["apply", "--cached", "--3way", "--whitespace=nowarn", "-"],
                options().stdin(*part),
            )
            .await;
        if let Err(error) = applied {
            let Some(command) = error.git_command() else {
                return Err(error);
            };
            return Err(Error::invalid_request(format!(
                "Mailbox patch {} of {} could not be applied. Import and resolve it separately. The index and working files are unchanged.\n{}",
                index + 1,
                parts.len(),
                command.stderr
            )));
        }
    }
    let tree = runner.run(&git_args!["write-tree"], options()).await?;
    let tree = js_trim(&tree.text()).to_owned();
    let patch = runner
        .run(
            &git_args![
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                "--full-index",
                "--find-renames",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                base,
                tree,
                "--"
            ],
            options(),
        )
        .await?;
    if patch.stdout.is_empty() {
        return Err(Error::invalid_request("This mailbox has no net changes to apply."));
    }
    Ok(Some((checked_patch(patch.stdout)?, parts.len())))
}

/// Stops the expiry timer of a preview that is gone.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Entry {
    owner: OwnerId,
    id: String,
    bytes: Vec<u8>,
    snapshot: String,
    expires: Instant,
    preview: RepositoryPatchPreview,
    _timer: AbortOnDrop,
}

struct Pending {
    key: u64,
    owner: OwnerId,
    id: String,
    cancelled: Arc<AtomicBool>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    pending: Vec<Pending>,
    next_key: u64,
}

impl State {
    fn prune(&mut self) {
        let now = Instant::now();
        self.entries.retain(|_, entry| entry.expires >= now);
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets a preflight when it ends, however it ends.
struct PendingGuard {
    state: Arc<Mutex<State>>,
    key: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock(&self.state).pending.retain(|pending| pending.key != self.key);
    }
}

/// Adds the preflight's cancellation to every Git command it runs.
struct CancellingRunner<'a> {
    inner: &'a dyn GitRun,
    cancel: CancellationToken,
}

#[async_trait]
impl GitRun for CancellingRunner<'_> {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.inner.run(args, options.cancel(Some(self.cancel.clone()))).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// Decides what a patch would do: its state, the message for the user, and the bytes to apply
/// (the net delta when the source is a mailbox).
async fn inspect(runner: &dyn GitRun, cwd: &Path, mut bytes: Vec<u8>) -> Result<(PatchPreviewState, String, Vec<u8>)> {
    let mut state = PatchPreviewState::Clean;
    let mut message = String::from("Patch can be applied without conflicts");
    let checked = async {
        if let Some((delta, count)) = mailbox_delta(runner, cwd, &bytes).await? {
            bytes = delta;
            message = format!("{count} patches can be applied and staged together without creating commits");
        }
        validate_patch(runner, cwd, &bytes).await
    }
    .await;
    if let Err(error) = checked {
        message = if let Some(command) = error.git_command() {
            if command.stderr.is_empty() {
                String::from("No valid patch found.")
            } else {
                command.stderr.clone()
            }
        } else if let Some(expected) = error.as_expected() {
            expected.message.clone()
        } else {
            return Err(error);
        };
        state = PatchPreviewState::Invalid;
    }
    if state != PatchPreviewState::Invalid {
        let applicable = runner
            .run(
                &git_args!["apply", "--check", "--index", "--whitespace=nowarn", "-"],
                RunOptions::new(cwd).stdin(bytes.as_slice()).timeout_ms(10_000),
            )
            .await;
        if let Err(error) = applicable {
            let Some(command) = error.git_command() else {
                return Err(error);
            };
            state = PatchPreviewState::Warning;
            message = format!(
                "Patch may conflict. Apply will attempt a three-way merge.\n{}",
                command.stderr
            );
        }
    }
    Ok((state, message, bytes))
}

/// A reviewed patch as [`PatchPreviews::take`] hands it over for application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchEntry {
    pub owner: OwnerId,
    pub repository_id: String,
    /// The bytes that were checked: the patch itself, or the net delta of a mailbox.
    pub bytes: Vec<u8>,
    /// The working-changes snapshot the preflight ran against.
    pub snapshot: String,
    pub preview: RepositoryPatchPreview,
}

/// The patch previews of all windows.
///
/// A preview belongs to the window and repository it was prepared for, can be taken once, and
/// expires after ten minutes. At most sixteen exist at a time, counting those still in preflight,
/// because each holds up to 8 MiB.
#[derive(Default)]
pub struct PatchPreviews {
    state: Arc<Mutex<State>>,
}

impl PatchPreviews {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs the preflight of `bytes` against the repository at `cwd` and keeps the result under a
    /// new token. `location` is shown to the user; `snapshot` is returned by [`PatchPreviews::take`]
    /// so the caller can tell whether the repository changed in between.
    ///
    /// A patch Git or the path checks refuse still yields a preview, in the `Invalid` state. The
    /// call fails when the patch is empty or too large, when too many previews exist, when the
    /// preflight takes longer than twenty seconds, or when it is released while it runs.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        &self,
        runner: &dyn GitRun,
        owner: OwnerId,
        id: &str,
        cwd: &Path,
        bytes: Vec<u8>,
        location: &str,
        snapshot: &str,
    ) -> Result<RepositoryPatchPreview> {
        size_is_allowed(&bytes)?;
        let cancel = CancellationToken::new();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _pending = {
            let mut state = lock(&self.state);
            state.prune();
            if state.entries.len() + state.pending.len() >= MAXIMUM_PREVIEWS {
                return Err(Error::unavailable("Close an existing patch preview first."));
            }
            let key = state.next_key;
            state.next_key += 1;
            state.pending.push(Pending {
                key,
                owner,
                id: id.to_owned(),
                cancelled: Arc::clone(&cancelled),
                cancel: cancel.clone(),
            });
            PendingGuard {
                state: Arc::clone(&self.state),
                key,
            }
        };
        let runner = CancellingRunner {
            inner: runner,
            cancel: cancel.clone(),
        };
        let source_byte_length = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let (state, message, bytes) = {
            let work = inspect(&runner, cwd, bytes);
            tokio::pin!(work);
            let deadline = tokio::time::sleep(PREFLIGHT_DEADLINE);
            tokio::pin!(deadline);
            let mut expired = false;
            loop {
                tokio::select! {
                    outcome = &mut work => break outcome?,
                    () = &mut deadline, if !expired => {
                        expired = true;
                        cancel.cancel();
                    }
                }
            }
        };
        let preview = RepositoryPatchPreview {
            token: uuid::Uuid::new_v4().to_string(),
            location: location.to_owned(),
            state,
            message: truncate_utf16(&redact_url_credentials(&message), PREVIEW_MESSAGE_LIMIT).to_owned(),
            byte_length: source_byte_length,
        };
        let expires = Instant::now() + PREVIEW_LIFETIME;
        let expiry = {
            let state: Weak<Mutex<State>> = Arc::downgrade(&self.state);
            let token = preview.token.clone();
            AbortOnDrop(
                tokio::spawn(async move {
                    tokio::time::sleep_until(expires).await;
                    if let Some(state) = state.upgrade() {
                        lock(&state).entries.remove(&token);
                    }
                })
                .abort_handle(),
            )
        };
        let mut state = lock(&self.state);
        if cancelled.load(Ordering::SeqCst) {
            return Err(Error::not_open("The patch preview was closed."));
        }
        state.entries.insert(
            preview.token.clone(),
            Entry {
                owner,
                id: id.to_owned(),
                bytes,
                snapshot: snapshot.to_owned(),
                expires,
                preview: preview.clone(),
                _timer: expiry,
            },
        );
        Ok(preview)
    }

    /// Hands over a preview for application and forgets it. A token that is unknown, expired or
    /// owned by another window or repository is refused and stays as it is; an invalid preview is
    /// consumed and refused with its own message.
    pub fn take(&self, owner: OwnerId, id: &str, token: &str) -> Result<PatchEntry> {
        let mut state = lock(&self.state);
        state.prune();
        let entry = match state.entries.get(token) {
            Some(entry) if entry.owner == owner && entry.id == id => state.entries.remove(token),
            _ => None,
        };
        let Some(entry) = entry else {
            return Err(Error::stale_snapshot(
                "The patch preview expired. Select the patch again.",
            ));
        };
        let Entry {
            owner,
            id,
            bytes,
            snapshot,
            preview,
            ..
        } = entry;
        if preview.state == PatchPreviewState::Invalid {
            return Err(Error::invalid_request(preview.message));
        }
        Ok(PatchEntry {
            owner,
            repository_id: id,
            bytes,
            snapshot,
            preview,
        })
    }

    /// Forgets the previews of a window: all of them, those of one repository, or one token. An
    /// empty `id` or `token` selects nothing more narrowly than an absent one. Without a token,
    /// matching preflights still running are cancelled as well.
    pub fn release(&self, owner: OwnerId, id: Option<&str>, token: Option<&str>) {
        let id = id.filter(|id| !id.is_empty());
        let token = token.filter(|token| !token.is_empty());
        let mut state = lock(&self.state);
        if token.is_none() {
            for pending in &state.pending {
                if pending.owner == owner && id.is_none_or(|id| pending.id == id) {
                    pending.cancelled.store(true, Ordering::SeqCst);
                    pending.cancel.cancel();
                }
            }
        }
        state.entries.retain(|key, entry| {
            !(entry.owner == owner && id.is_none_or(|id| entry.id == id) && token.is_none_or(|token| key == token))
        });
    }

    /// Forgets every preview and cancels every preflight, for shutdown.
    pub fn clear(&self) {
        let mut state = lock(&self.state);
        for pending in &state.pending {
            pending.cancelled.store(true, Ordering::SeqCst);
            pending.cancel.cancel();
        }
        state.entries.clear();
    }
}

#[cfg(test)]
mod tests;
