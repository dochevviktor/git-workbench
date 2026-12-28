//! Git LFS management: the tracking rules, remotes and tool of a repository, server locks, and the
//! transfers that report progress.
//!
//! Git LFS owns transport and authentication. Reading the context is local and changes nothing;
//! every contact with a server is an explicit, cancellable operation, applied only to the state
//! the user reviewed.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use futures::future::try_join_all;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::lfs::{has_lfs_filter, open_without_following, probe_git_lfs, LfsProgressHandle, SignalledRunner};
use super::lfs_payload::inside;
use super::network::classify_network_failure;
use super::remote::strict;
use super::signing::resolve;
use crate::dto::{FailureReason, OperationKind, OperationProgress, OperationResult};
use crate::error::{Error, GitCommandError, GitError, Result};
use crate::git::{sanitize_git_output, AuthPolicy, CommandResult, GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_repository_id, is_snapshot, len_between, max_items, max_len,
    Validate, Validation,
};
use crate::operations::OperationOutcome;
use crate::process::canonicalize;
use crate::text::truncate_utf16;

const CONTEXT_DEADLINE: Duration = Duration::from_secs(10);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const PROGRESS_TAIL: u64 = 4_096;
const OUTPUT_LIMIT: usize = 1024 * 1024;
const TRANSFER_TIMEOUT_MS: u64 = 30 * 60_000;
const SERVER_TIMEOUT_MS: u64 = 120_000;
const ATTRIBUTE_LIMIT: u64 = 1024 * 1024;
const CONFIG_LIMIT: u64 = 65_536;
const PATTERN_LIMIT: usize = 1_000;
const LOCK_LIMIT: usize = 1_000;
const REMOTE_LIMIT: usize = 100;
const ROOT_ATTRIBUTES: &str = ".gitattributes";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

/// `lfsContextSchema`: everything the management view shows and an action is reviewed against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsContext {
    pub repository_id: String,
    /// Changes whenever anything an action depends on does.
    pub snapshot: String,
    pub available: bool,
    #[serde(default)]
    pub supports_refetch: bool,
    pub version: Option<String>,
    pub head: Option<String>,
    pub remotes: Vec<LfsRemote>,
    pub default_remote: Option<String>,
    pub patterns: Vec<LfsPattern>,
}

/// One remote with the LFS destinations Git LFS derives for it. URLs carry no credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsRemote {
    pub name: String,
    pub url: String,
    pub endpoint: Option<String>,
    pub push_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsPattern {
    pub pattern: String,
    /// The attributes file that holds the rule.
    pub source: String,
    pub lockable: bool,
}

/// `lfsLockSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsLock {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub locked_at: String,
    /// The server confirmed that the lock belongs to the authenticated user.
    pub ours: bool,
}

/// `lfsLocksSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsLocks {
    pub remote: String,
    pub locks: Vec<LfsLock>,
    pub truncated: bool,
}

/// `lfsActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LfsAction {
    Fetch {
        remote: String,
        /// Download objects again that are already cached.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        refetch: Option<bool>,
    },
    Push {
        remote: String,
    },
    Locks {
        remote: String,
    },
    Lock {
        remote: String,
        path: String,
    },
    Unlock {
        remote: String,
        lock_id: String,
        path: String,
    },
    Track {
        pattern: String,
        lockable: bool,
    },
    Untrack {
        pattern: String,
    },
}

impl LfsAction {
    /// The contract's spelling of the kind, as operation titles show it.
    pub fn kind(&self) -> &'static str {
        match self {
            LfsAction::Fetch { .. } => "fetch",
            LfsAction::Push { .. } => "push",
            LfsAction::Locks { .. } => "locks",
            LfsAction::Lock { .. } => "lock",
            LfsAction::Unlock { .. } => "unlock",
            LfsAction::Track { .. } => "track",
            LfsAction::Untrack { .. } => "untrack",
        }
    }

    fn remote(&self) -> Option<&str> {
        match self {
            LfsAction::Fetch { remote, .. }
            | LfsAction::Push { remote }
            | LfsAction::Locks { remote }
            | LfsAction::Lock { remote, .. }
            | LfsAction::Unlock { remote, .. } => Some(remote),
            LfsAction::Track { .. } | LfsAction::Untrack { .. } => None,
        }
    }
}

/// `lfsOperationRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsOperationRequest {
    pub id: String,
    /// The [`LfsContext::snapshot`] the user reviewed.
    pub snapshot: String,
    pub action: LfsAction,
}

fn validate_remote(value: &str) -> Validation {
    len_between(value, 1, 256, "LFS remote")?;
    check(
        !value.starts_with('-') && !value.chars().any(|c| c == '\0' || is_ecmascript_whitespace(c)),
        "LFS remote",
    )
}

fn validate_path(value: &str) -> Validation {
    len_between(value, 1, 4_096, "LFS path")?;
    check(
        !value.contains(['\\', '\0'])
            && value
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..") && !part.to_lowercase().eq(".git")),
        "LFS path",
    )
}

fn validate_pattern(value: &str) -> Validation {
    len_between(value, 1, 1_024, "LFS pattern")?;
    check(
        !value.starts_with(['-', '!']) && !value.contains(['\r', '\n', '\0']),
        "LFS pattern",
    )
}

fn validate_lock_id(value: &str) -> Validation {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-');
    len_between(value, 1, 256, "LFS lock id")?;
    check(value.bytes().all(allowed), "LFS lock id")
}

impl Validate for LfsAction {
    fn validate(&self) -> Validation {
        if let Some(remote) = self.remote() {
            validate_remote(remote)?;
        }
        match self {
            LfsAction::Fetch { .. } | LfsAction::Push { .. } | LfsAction::Locks { .. } => Ok(()),
            LfsAction::Lock { path, .. } => validate_path(path),
            LfsAction::Unlock { path, lock_id, .. } => {
                validate_lock_id(lock_id)?;
                validate_path(path)
            }
            LfsAction::Track { pattern, .. } | LfsAction::Untrack { pattern } => validate_pattern(pattern),
        }
    }
}

impl Validate for LfsOperationRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_snapshot(&self.snapshot), "LFS snapshot")?;
        self.action.validate()
    }
}

impl Validate for LfsContext {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.repository_id), "repository id")?;
        check(is_snapshot(&self.snapshot), "LFS snapshot")?;
        check(self.head.as_deref().is_none_or(is_object_id), "LFS head")?;
        max_len(self.version.as_deref().unwrap_or_default(), 256, "LFS version")?;
        max_items(&self.remotes, REMOTE_LIMIT, "LFS remotes")?;
        for remote in &self.remotes {
            validate_remote(&remote.name)?;
            max_len(&remote.url, 4_096, "LFS remote URL")?;
            max_len(remote.endpoint.as_deref().unwrap_or_default(), 4_096, "LFS endpoint")?;
            max_len(&remote.push_url, 4_096, "LFS push URL")?;
        }
        self.default_remote.as_deref().map_or(Ok(()), validate_remote)?;
        max_items(&self.patterns, PATTERN_LIMIT, "LFS patterns")?;
        self.patterns.iter().try_for_each(|item| {
            validate_pattern(&item.pattern)?;
            max_len(&item.source, 4_096, "LFS pattern source")
        })
    }
}

impl Validate for LfsLocks {
    fn validate(&self) -> Validation {
        validate_remote(&self.remote)?;
        max_items(&self.locks, LOCK_LIMIT, "LFS locks")?;
        self.locks.iter().try_for_each(|lock| {
            validate_lock_id(&lock.id)?;
            validate_path(&lock.path)?;
            max_len(&lock.owner, 256, "LFS lock owner")?;
            max_len(&lock.locked_at, 100, "LFS lock time")
        })
    }
}

/// Git LFS and repository content decide these values, so they can break the contract's bounds.
fn within_contract<T: Validate>(value: T) -> Result<T> {
    match value.validate() {
        Ok(()) => Ok(value),
        Err(invalid) => Err(Error::internal(format!(
            "Git LFS reported a value outside the contract: {}.",
            invalid.0
        ))),
    }
}

/// One entry of `git lfs track --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawPattern {
    pattern: String,
    source: String,
    lockable: bool,
    tracked: bool,
}

#[derive(Deserialize)]
struct PatternList {
    patterns: Vec<RawPattern>,
}

#[derive(Deserialize)]
struct ServerLock {
    id: String,
    path: String,
    locked_at: String,
    owner: Option<LockOwner>,
}

#[derive(Deserialize)]
struct LockOwner {
    name: String,
}

impl ServerLock {
    fn owner_name(&self) -> Option<&str> {
        self.owner.as_ref().map(|owner| owner.name.as_str())
    }
}

/// `git lfs locks --verify --json`. Git LFS writes `null` for an empty list.
#[derive(Deserialize)]
struct VerifiedLocks {
    ours: Option<Vec<ServerLock>>,
    theirs: Option<Vec<ServerLock>>,
}

fn local_read(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd).timeout_ms(10_000).max_output_bytes(OUTPUT_LIMIT)
}

/// Output of a command whose exit status 1 or 128 means "not configured" or "not there".
async fn optional_git(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<String> {
    match runner.run(&args, local_read(cwd)).await {
        Ok(output) => Ok(output.text().trim_end().to_owned()),
        Err(error) => match error.git_command() {
            Some(command) if matches!(command.exit_code, Some(1 | 128)) => Ok(String::new()),
            _ => Err(error),
        },
    }
}

/// Reads the LFS state of a working tree. Only local state is read: opening the management view
/// contacts no server and changes neither configuration nor hooks.
pub async fn read_lfs_context(runner: &dyn GitRun, cwd: &Path, repository_id: &str) -> Result<LfsContext> {
    static REFETCH: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^\s*--refetch\b"));
    let runner = &SignalledRunner::within(runner, CONTEXT_DEADLINE) as &dyn GitRun;
    let (tool, head, remote_names, config, attributes, lfsconfig) = tokio::try_join!(
        async { Ok(probe_git_lfs(runner, cwd).await) },
        optional_git(runner, cwd, git_args!["rev-parse", "--verify", "HEAD"]),
        optional_git(runner, cwd, git_args!["remote"]),
        optional_git(runner, cwd, git_args!["config", "--null", "--list"]),
        read_attribute_file(cwd),
        read_local_config(cwd),
    )?;
    let names = remote_list(&remote_names);
    if names.len() > REMOTE_LIMIT {
        return Err(Error::unavailable("LFS management supports up to 100 remotes."));
    }
    let default_remote = default_lfs_remote(runner, cwd, &names).await?;
    // Distribution builds can backport individual options. Probe local help instead of guessing
    // from a version.
    let supports_refetch =
        tool.available && REFETCH.is_match(&optional_git(runner, cwd, git_args!["lfs", "fetch", "-h"]).await?);
    let endpoints = if tool.available {
        let output = runner.run(&git_args!["lfs", "env"], local_read(cwd)).await?.text();
        parse_endpoints(&output, default_remote.as_deref())
    } else {
        HashMap::new()
    };
    let has_lfsconfig = lfsconfig.as_deref().is_some_and(|content| !content.is_empty());
    let own_config = |key: String| async move {
        let value = optional_git(runner, cwd, git_args!["config", "--get", key.as_str()]).await?;
        if !value.is_empty() || !has_lfsconfig {
            return Ok::<_, Error>(value);
        }
        optional_git(runner, cwd, git_args!["config", "--file", ".lfsconfig", "--get", key]).await
    };
    let mut push_override = own_config("lfs.pushurl".to_owned()).await?;
    if push_override.is_empty() {
        push_override = own_config("lfs.url".to_owned()).await?;
    }
    let (push_override, endpoints) = (&push_override, &endpoints);
    let remotes = try_join_all(names.iter().map(|name| async move {
        let url = optional_git(runner, cwd, git_args!["remote", "get-url", *name]).await?;
        let mut push_url = push_override.clone();
        for key in ["lfspushurl", "lfsurl"] {
            if push_url.is_empty() {
                push_url = own_config(format!("remote.{name}.{key}")).await?;
            }
        }
        if push_url.is_empty() {
            push_url = optional_git(runner, cwd, git_args!["remote", "get-url", "--push", *name]).await?;
        }
        Ok::<_, Error>(LfsRemote {
            name: (*name).to_owned(),
            url: sanitize_git_output(&url),
            endpoint: endpoints.get(*name).cloned(),
            push_url: sanitize_git_output(&push_url),
        })
    }))
    .await?;
    let raw_patterns = if tool.available {
        read_patterns(runner, cwd, &std::env::temp_dir()).await?
    } else {
        Vec::new()
    };
    let config_index = optional_git(
        runner,
        cwd,
        git_args!["ls-files", "--stage", "-z", "--", ".lfsconfig", ROOT_ATTRIBUTES],
    )
    .await?;
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&(
        &head,
        &config,
        &attributes,
        &lfsconfig,
        &raw_patterns,
        &remotes,
        &config_index,
        &tool.version,
        supports_refetch,
    ))?));
    within_contract(LfsContext {
        repository_id: repository_id.to_owned(),
        snapshot,
        available: tool.available,
        supports_refetch,
        version: tool.version,
        head: (!head.is_empty()).then_some(head),
        remotes,
        default_remote,
        patterns: raw_patterns
            .into_iter()
            .filter(|item| item.tracked || item.lockable)
            .map(|item| LfsPattern {
                pattern: item.pattern,
                source: item.source,
                lockable: item.lockable,
            })
            .collect(),
    })
}

fn remote_list(output: &str) -> Vec<&str> {
    output.split('\n').filter(|name| !name.is_empty()).collect()
}

/// Endpoints by remote name from `git lfs env`. The line without a name is the default remote's.
fn parse_endpoints(output: &str, default_remote: Option<&str>) -> HashMap<String, String> {
    // `R`: a line may end with CRLF on Windows.
    static ENDPOINT: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?mR)^Endpoint(?: \(([^)]+)\))?=(.*?) \(auth=[^)]*\)$"));
    ENDPOINT
        .captures_iter(output)
        .filter_map(|entry| {
            let name = entry.get(1).map(|name| name.as_str()).or(default_remote)?;
            Some((name.to_owned(), sanitize_git_output(&entry[2])))
        })
        .collect()
}

/// Lists the tracking rules through Git LFS itself.
///
/// `lfs track --json` writes a local format version even when listing. Give that inspection its
/// own Git metadata, preserving the real working directory, configured attributes and info
/// attributes.
async fn read_patterns(runner: &dyn GitRun, cwd: &Path, temporary_root: &Path) -> Result<Vec<RawPattern>> {
    let temporary = private_directory("workbench-lfs-inspect-", temporary_root)?;
    // Git LFS computes relative patterns from canonical paths, including Windows 8.3 expansion.
    let directory = canonicalize(temporary.path()).await?;
    let worktree = canonicalize(cwd).await?;
    for name in ["objects", "refs", "info"] {
        tokio::fs::create_dir(directory.join(name)).await?;
    }
    tokio::fs::write(directory.join("HEAD"), "ref: refs/heads/inspection\n").await?;
    tokio::fs::write(
        directory.join("config"),
        "[core]\nrepositoryformatversion = 0\nbare = false\n[lfs]\nrepositoryformatversion = 0\n",
    )
    .await?;
    let attributes = optional_git(
        runner,
        cwd,
        git_args!["config", "--path", "--get", "core.attributesFile"],
    )
    .await?;
    let info_path = optional_git(runner, cwd, git_args!["rev-parse", "--git-path", "info/attributes"]).await?;
    if !info_path.is_empty() {
        let file = resolve(cwd, Path::new(&info_path));
        if let Ok(info) = tokio::fs::symlink_metadata(&file).await {
            if info.is_file() && info.len() <= ATTRIBUTE_LIMIT {
                let content = tokio::fs::read(&file).await?;
                tokio::fs::write(directory.join("info").join("attributes"), content).await?;
            }
        }
    }
    let mut args = git_args![
        format!("--git-dir={}", directory.display()),
        format!("--work-tree={}", worktree.display()),
    ];
    if !attributes.is_empty() {
        let file = resolve(cwd, Path::new(&attributes));
        args.extend(git_args!["-c", format!("core.attributesFile={}", file.display())]);
    }
    args.extend(git_args!["lfs", "track", "--json"]);
    let result = runner
        .run(&args, local_read(cwd).env("GIT_LFS_TRACK_NO_INSTALL_HOOKS", "1"))
        .await?;
    let list: PatternList = serde_json::from_slice(&result.stdout)?;
    if list.patterns.len() > PATTERN_LIMIT {
        return Err(Error::internal("Git LFS reported more than 1,000 tracking patterns."));
    }
    // Rules copied from the info attributes are reported below the inspection directory.
    let info_prefix = format!("{}/", relative_slash_path(&worktree, &directory.join("info")));
    Ok(list
        .patterns
        .into_iter()
        .map(|entry| match entry.pattern.strip_prefix(&info_prefix) {
            Some(rest) => RawPattern {
                pattern: rest.to_owned(),
                source: info_path.clone(),
                ..entry
            },
            None => entry,
        })
        .collect())
}

/// `to` relative to `from`, `/`-separated. Both are canonical. `to` itself when they share no root
/// (another Windows drive).
fn relative_slash_path(from: &Path, to: &Path) -> String {
    let (from, to): (Vec<Component>, Vec<Component>) = (from.components().collect(), to.components().collect());
    let shared = from.iter().zip(&to).take_while(|(left, right)| left == right).count();
    let parts: Vec<String> = if shared == 0 {
        return to.iter().collect::<PathBuf>().to_string_lossy().replace('\\', "/");
    } else {
        std::iter::repeat_n("..".to_owned(), from.len() - shared)
            .chain(
                to[shared..]
                    .iter()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned()),
            )
            .collect()
    };
    parts.join("/")
}

/// A temporary directory only this user can enter. One of them serves as the hooks directory of a
/// transfer, so nobody else may place a file there.
fn private_directory(prefix: &str, parent: &Path) -> Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

async fn default_lfs_remote(runner: &dyn GitRun, cwd: &Path, names: &[&str]) -> Result<Option<String>> {
    let configured = optional_git(runner, cwd, git_args!["config", "--get", "remote.lfsdefault"]).await?;
    if names.contains(&configured.as_str()) {
        return Ok(Some(configured));
    }
    let branch = optional_git(runner, cwd, git_args!["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
    let upstream = if branch.is_empty() {
        String::new()
    } else {
        optional_git(
            runner,
            cwd,
            git_args!["config", "--get", format!("branch.{branch}.remote")],
        )
        .await?
    };
    if names.contains(&upstream.as_str()) {
        return Ok(Some(upstream));
    }
    Ok(names
        .iter()
        .find(|name| **name == "origin")
        .or(names.first())
        .map(|name| (*name).to_owned()))
}

/// The remote a payload is retrieved from: the selected one, or the default LFS remote. It must be
/// configured.
pub async fn resolve_lfs_remote(runner: &dyn GitRun, cwd: &Path, selected: Option<&str>) -> Result<String> {
    let output = optional_git(runner, cwd, git_args!["remote"]).await?;
    let names = remote_list(&output);
    let remote = match selected {
        Some(remote) => Some(remote.to_owned()),
        None => default_lfs_remote(runner, cwd, &names).await?,
    };
    remote
        .filter(|remote| names.contains(&remote.as_str()))
        .ok_or_else(|| Error::unavailable("Configure a remote to retrieve the missing LFS payload."))
}

async fn read_local_config(cwd: &Path) -> Result<Option<String>> {
    read_regular_text(
        &cwd.join(".lfsconfig"),
        CONFIG_LIMIT,
        "The LFS configuration must be a regular file smaller than 64 KiB.",
    )
    .await
}

async fn read_attribute_file(cwd: &Path) -> Result<Option<String>> {
    read_regular_text(
        &cwd.join(ROOT_ATTRIBUTES),
        ATTRIBUTE_LIMIT,
        "The root .gitattributes must be a regular file smaller than 1 MiB.",
    )
    .await
}

async fn read_regular_text(path: &Path, limit: u64, refusal: &str) -> Result<Option<String>> {
    let Ok(info) = tokio::fs::symlink_metadata(path).await else {
        return Ok(None);
    };
    if !info.is_file() || info.len() > limit {
        return Err(Error::unavailable(refusal));
    }
    let content = tokio::fs::read(path).await?;
    Ok(Some(String::from_utf8_lossy(&content).into_owned()))
}

/// Which way the objects of a transfer go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Download,
    Upload,
}

impl TransferDirection {
    fn phase(self) -> &'static str {
        match self {
            TransferDirection::Download => "Downloading LFS objects",
            TransferDirection::Upload => "Uploading LFS objects",
        }
    }
}

/// What one transfer adds to the options every transfer runs with.
#[derive(Debug, Clone, Default)]
pub struct TransferExtra {
    /// Drain object bytes that arrive on standard output.
    pub discard_stdout: bool,
    pub env: Vec<(String, OsString)>,
    pub stdin: Option<Vec<u8>>,
}

/// Runs one Git LFS transfer and reports its progress.
///
/// Git LFS owns transport and authentication. Repository hooks do not run. Git LFS writes progress
/// to a private file that never contains object bytes; it is polled while the command runs, and
/// no report follows once this returns.
pub async fn run_lfs_transfer(
    runner: &dyn GitRun,
    cwd: &Path,
    direction: TransferDirection,
    args: Vec<String>,
    handle: &dyn LfsProgressHandle,
    extra: TransferExtra,
) -> Result<CommandResult> {
    let temporary = private_directory("workbench-lfs-", &std::env::temp_dir())?;
    let progress_path = temporary.path().join("progress");
    let report = |percent: Option<u8>| {
        handle.set_progress(Some(OperationProgress {
            phase: direction.phase().to_owned(),
            percent,
        }));
    };
    report(None);
    let mut command = git_args!["-c", format!("core.hooksPath={}", temporary.path().display())];
    command.extend(args);
    let mut options = RunOptions::new(cwd)
        .cancel(Some(handle.cancellation().clone()))
        .timeout_ms(TRANSFER_TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT)
        .authentication(AuthPolicy::Prompt);
    options.discard_stdout = extra.discard_stdout;
    options.stdin = extra.stdin;
    options.env = extra.env;
    let options = options
        .env("GIT_LFS_PROGRESS", progress_path.clone())
        .env("GIT_LFS_FORCE_PROGRESS", "1");
    let poll = async {
        loop {
            tokio::time::sleep(PROGRESS_INTERVAL).await;
            let path = progress_path.clone();
            // The file may not exist until the first byte is transferred.
            if let Ok(Some(percent)) = tokio::task::spawn_blocking(move || read_transfer_progress(&path)).await {
                report(Some(percent));
            }
        }
    };
    tokio::select! {
        biased;
        result = runner.run(&command, options) => result,
        () = poll => unreachable!("polling never ends by itself"),
    }
}

/// The percentage in the last complete record at the end of a Git LFS progress file.
fn read_transfer_progress(path: &Path) -> Option<u8> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let length = size.min(PROGRESS_TAIL);
    file.seek(SeekFrom::Start(size - length)).ok()?;
    let mut tail = Vec::new();
    file.take(length).read_to_end(&mut tail).ok()?;
    parse_transfer_progress(&String::from_utf8_lossy(&tail))
}

/// Records are `<direction> <file>/<files> <bytes>/<total bytes> <name>`. Files count equally, the
/// current one by its share of bytes.
fn parse_transfer_progress(tail: &str) -> Option<u8> {
    static RECORD: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?:download|upload) ([0-9]+)/([0-9]+) ([0-9]+)/([0-9]+) "));
    let last = RECORD.captures_iter(tail).last()?;
    let number = |group: usize| last[group].parse::<f64>().unwrap_or(0.0);
    let (current, files, done, bytes) = (number(1), number(2), number(3), number(4));
    if files <= 0.0 {
        return Some(0);
    }
    let share = if bytes > 0.0 { done / bytes } else { 1.0 };
    Some(((current - 1.0 + share) / files * 100.0).floor().clamp(0.0, 100.0) as u8)
}

fn server_options(cwd: &Path, handle: &dyn LfsProgressHandle, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .cancel(Some(handle.cancellation().clone()))
        .timeout_ms(SERVER_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
        .authentication(AuthPolicy::Prompt)
}

/// Lists the server's locks with their verified ownership.
pub async fn read_lfs_locks(
    runner: &dyn GitRun,
    cwd: &Path,
    remote: &str,
    handle: &dyn LfsProgressHandle,
) -> Result<LfsLocks> {
    let selected = format!("--remote={remote}");
    // The ordinary route propagates server errors that git-lfs 3.8's JSON route can suppress.
    let verified = runner
        .run(
            &git_args!["lfs", "locks", "--verify", "--limit=1000", selected.as_str()],
            server_options(cwd, handle, OUTPUT_LIMIT),
        )
        .await?;
    let result = runner
        .run(
            &git_args!["lfs", "locks", "--verify", "--json", "--limit=1000", selected],
            server_options(cwd, handle, OUTPUT_LIMIT),
        )
        .await?;
    let parsed: VerifiedLocks = serde_json::from_slice(&result.stdout)?;
    let entries: Vec<(bool, ServerLock)> = parsed
        .ours
        .into_iter()
        .flatten()
        .map(|lock| (true, lock))
        .chain(parsed.theirs.into_iter().flatten().map(|lock| (false, lock)))
        .collect();
    // Require every structured row to match the successful ownership read.
    if verified.text().replace("\r\n", "\n") != lock_table(&entries) {
        return Err(Error::operation_failed(
            "LFS locks changed while verifying ownership. Refresh the lock list.",
        ));
    }
    let locks: Vec<LfsLock> = entries
        .into_iter()
        .map(|(ours, lock)| LfsLock {
            owner: sanitize_git_output(lock.owner_name().unwrap_or("Unknown")),
            id: lock.id,
            path: lock.path,
            locked_at: lock.locked_at,
            ours,
        })
        .collect();
    within_contract(LfsLocks {
        remote: remote.to_owned(),
        truncated: locks.len() >= LOCK_LIMIT,
        locks,
    })
}

/// The table `git lfs locks --verify` prints for these locks: sorted by path, columns padded by
/// byte length, `O` before the caller's own.
fn lock_table(entries: &[(bool, ServerLock)]) -> String {
    let owner = |lock: &ServerLock| lock.owner_name().unwrap_or_default().to_owned();
    let width = entries.iter().map(|(_, lock)| lock.path.len()).max().unwrap_or(0);
    let owner_width = entries.iter().map(|(_, lock)| owner(lock).len()).max().unwrap_or(0);
    let mut sorted: Vec<&(bool, ServerLock)> = entries.iter().collect();
    sorted.sort_by(|(_, left), (_, right)| left.path.as_bytes().cmp(right.path.as_bytes()));
    sorted
        .into_iter()
        .map(|(ours, lock)| {
            let owner = owner(lock);
            format!(
                "{}{}{}\t{owner}{}\tID:{}\n",
                if *ours { "O " } else { "  " },
                lock.path,
                " ".repeat(width - lock.path.len()),
                " ".repeat(owner_width - owner.len()),
                lock.id
            )
        })
        .collect()
}

/// Applies one management action to the state the user reviewed.
///
/// A changed snapshot is refused with `STALE_SNAPSHOT`. A command Git LFS fails becomes a failed
/// outcome with a reason; a cancellation is always reported as one, whatever failed first.
pub async fn apply_lfs_operation(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &LfsOperationRequest,
    handle: &dyn LfsProgressHandle,
) -> Result<OperationOutcome> {
    let runner = &SignalledRunner::until(runner, handle.cancellation());
    let context = read_lfs_context(runner, cwd, &request.id).await?;
    if context.snapshot != request.snapshot {
        return Err(Error::stale_snapshot(
            "LFS settings or the checkout changed. Refresh and review the action again.",
        ));
    }
    if !context.available {
        return Err(Error::unavailable("Install Git LFS to use this action."));
    }
    if matches!(
        request.action,
        LfsAction::Fetch {
            refetch: Some(true),
            ..
        }
    ) && !context.supports_refetch
    {
        return Err(Error::unavailable(
            "This Git LFS installation does not support downloading cached objects again. Update Git LFS to use this option.",
        ));
    }
    if let Some(selected) = request.action.remote() {
        if !context.remotes.iter().any(|remote| remote.name == selected) {
            return Err(Error::invalid_request("Choose a configured remote."));
        }
    }
    match perform(runner, cwd, request, &context, handle).await {
        Err(error) if error.is_cancelled() || handle.cancellation().is_cancelled() => Err(GitError::Cancelled.into()),
        Err(error) => match error.git_command() {
            Some(command) => {
                let failure = lfs_failure(command);
                let message = format!("Git LFS: {}", failure.message);
                Ok(OperationOutcome::failed(truncate_utf16(&message, 512), "").reason(failure.reason))
            }
            None => Err(error),
        },
        outcome => outcome,
    }
}

async fn perform(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &LfsOperationRequest,
    context: &LfsContext,
    handle: &dyn LfsProgressHandle,
) -> Result<OperationOutcome> {
    let report = |phase: &str| {
        handle.set_progress(Some(OperationProgress {
            phase: phase.to_owned(),
            percent: None,
        }));
    };
    let reviewed_head = || {
        context
            .head
            .as_deref()
            .ok_or_else(|| Error::unavailable("Create a commit before transferring LFS objects."))
    };
    match &request.action {
        LfsAction::Locks { remote } => {
            report("Checking lock ownership");
            let locks = read_lfs_locks(runner, cwd, remote, handle).await?;
            Ok(OperationOutcome::succeeded("LFS locks refreshed.", "")
                .result(OperationResult::new("lfs-locks", &locks)?))
        }
        LfsAction::Fetch { remote, refetch } => {
            let head = reviewed_head()?;
            let mut args = git_args![
                "-c",
                "lfs.fetchrecentalways=false",
                "lfs",
                "fetch",
                "--include=",
                "--exclude="
            ];
            if *refetch == Some(true) {
                args.push("--refetch".to_owned());
            }
            args.extend(git_args![remote.as_str(), head]);
            run_lfs_transfer(
                runner,
                cwd,
                TransferDirection::Download,
                args,
                handle,
                TransferExtra::default(),
            )
            .await?;
            Ok(OperationOutcome::succeeded(
                "LFS objects downloaded. The checkout is unchanged.",
                "",
            ))
        }
        LfsAction::Push { remote } => {
            let args = git_args!["lfs", "push", remote.as_str(), reviewed_head()?];
            run_lfs_transfer(
                runner,
                cwd,
                TransferDirection::Upload,
                args,
                handle,
                TransferExtra::default(),
            )
            .await?;
            Ok(OperationOutcome::succeeded(
                "LFS objects uploaded. Git references are unchanged.",
                "",
            ))
        }
        LfsAction::Lock { remote, path } => {
            let locks = review_locks(runner, cwd, remote, path, handle).await?;
            if locks.locks.iter().any(|entry| entry.path == *path) {
                return Err(Error::operation_failed(
                    "This file is already locked. Refresh the lock list to see its owner.",
                ));
            }
            ensure_reviewed(runner, cwd, request, context, path).await?;
            report("Locking file");
            runner
                .run(
                    &git_args![
                        "lfs",
                        "lock",
                        "--json",
                        format!("--remote={remote}"),
                        "--",
                        path.as_str()
                    ],
                    server_options(cwd, handle, 65_536),
                )
                .await?;
            Ok(OperationOutcome::succeeded(
                "File locked. Refresh to see current ownership.",
                "",
            ))
        }
        LfsAction::Unlock { remote, lock_id, path } => {
            let locks = review_locks(runner, cwd, remote, path, handle).await?;
            let selected = locks
                .locks
                .iter()
                .find(|entry| entry.id == *lock_id && entry.path == *path);
            if !selected.is_some_and(|lock| lock.ours) {
                return Err(Error::operation_failed(
                    "Only a lock confirmed as yours can be unlocked. Refresh the lock list.",
                ));
            }
            ensure_reviewed(runner, cwd, request, context, path).await?;
            report("Unlocking file");
            runner
                .run(
                    &git_args![
                        "lfs",
                        "unlock",
                        "--json",
                        format!("--remote={remote}"),
                        format!("--id={lock_id}")
                    ],
                    server_options(cwd, handle, 65_536),
                )
                .await?;
            Ok(OperationOutcome::succeeded(
                "File unlocked. Refresh to see current ownership.",
                "",
            ))
        }
        LfsAction::Track { pattern, lockable } => {
            let option = if *lockable { "--lockable" } else { "--not-lockable" };
            let args = git_args!["lfs", "track", option, "--", pattern.as_str()];
            change_tracking(runner, cwd, request, args, pattern, true, handle).await
        }
        LfsAction::Untrack { pattern } => {
            if !has_root_pattern(context, pattern) {
                return Err(Error::invalid_request(
                    "Only a pattern from the root .gitattributes can be removed here.",
                ));
            }
            let args = git_args!["lfs", "untrack", "--", pattern.as_str()];
            change_tracking(runner, cwd, request, args, pattern, false, handle).await
        }
    }
}

async fn review_locks(
    runner: &dyn GitRun,
    cwd: &Path,
    remote: &str,
    path: &str,
    handle: &dyn LfsProgressHandle,
) -> Result<LfsLocks> {
    assert_lfs_path(runner, cwd, path).await?;
    read_lfs_locks(runner, cwd, remote, handle).await
}

/// Confirms, after the server round trip, that a lock change still goes where the user reviewed.
async fn ensure_reviewed(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &LfsOperationRequest,
    context: &LfsContext,
    path: &str,
) -> Result<()> {
    let reviewed = read_lfs_context(runner, cwd, &request.id).await?;
    // LFS may remember authentication access mode in config; compare the actual reviewed
    // destinations, HEAD and rules again instead of treating that native cache write as a retarget.
    if reviewed.head != context.head || reviewed.remotes != context.remotes || reviewed.patterns != context.patterns {
        return Err(Error::stale_snapshot(
            "The LFS destination or tracking rules changed. Review the action again.",
        ));
    }
    assert_lfs_path(runner, cwd, path).await
}

fn has_root_pattern(context: &LfsContext, pattern: &str) -> bool {
    context
        .patterns
        .iter()
        .any(|item| item.pattern == pattern && item.source == ROOT_ATTRIBUTES)
}

/// Runs `lfs track` or `lfs untrack` and checks that the rule is there, or gone, afterwards.
async fn change_tracking(
    runner: &dyn GitRun,
    cwd: &Path,
    request: &LfsOperationRequest,
    args: Vec<String>,
    pattern: &str,
    expected: bool,
    handle: &dyn LfsProgressHandle,
) -> Result<OperationOutcome> {
    read_attribute_file(cwd).await?;
    runner
        .run(
            &args,
            RunOptions::new(cwd)
                .cancel(Some(handle.cancellation().clone()))
                .timeout_ms(SERVER_TIMEOUT_MS)
                .max_output_bytes(65_536)
                .env("GIT_LFS_TRACK_NO_INSTALL_HOOKS", "1"),
        )
        .await?;
    let after = read_lfs_context(runner, cwd, &request.id).await?;
    if has_root_pattern(&after, pattern) != expected {
        return Err(Error::operation_failed(
            "Git LFS did not update this pattern. Check .gitattributes permissions and pattern syntax.",
        ));
    }
    Ok(OperationOutcome::succeeded(
        "Tracking rules updated. Review and commit .gitattributes in Local Changes.",
        "",
    ))
}

/// Why a Git LFS command failed, in words the user can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LfsFailure {
    pub reason: FailureReason,
    pub message: &'static str,
}

/// Classifies the output of a failed Git LFS command. No part of the output is returned.
pub fn lfs_failure(error: &GitCommandError) -> LfsFailure {
    static AUTHENTICATION: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)401|403|authentication|authorization|credentials"));
    static MISSING: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?iR)404|object.*not found|missing object"));
    static UNSUPPORTED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?iR)501|not implemented|locking.*not supported"));
    static CORRUPT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)hash|checksum|corrupt"));
    let output = format!("{}\n{}", error.stdout_text(), error.stderr);
    let failure = |reason, message| LfsFailure { reason, message };
    if AUTHENTICATION.is_match(&output) {
        return failure(
            FailureReason::Authentication,
            "Authentication failed. Check the account, credential helper and LFS permissions, then retry.",
        );
    }
    if MISSING.is_match(&output) {
        return failure(
            FailureReason::NotFound,
            "The LFS server does not have this object or endpoint. Check the LFS URL and that the payload was pushed.",
        );
    }
    if UNSUPPORTED.is_match(&output) {
        return failure(
            FailureReason::Other,
            "This LFS server does not support the requested operation.",
        );
    }
    if CORRUPT.is_match(&output) {
        return failure(
            FailureReason::Other,
            "The received LFS payload failed verification. Check the server object and retry.",
        );
    }
    let network = classify_network_failure(OperationKind::Lfs, &output);
    if network.reason == FailureReason::Other {
        return failure(
            FailureReason::Other,
            "The LFS operation failed. Check the tool, remote and repository configuration, then retry.",
        );
    }
    failure(network.reason, network.message)
}

/// Refuses to lock or unlock anything but a regular, LFS-tracked file of the working tree.
async fn assert_lfs_path(runner: &dyn GitRun, cwd: &Path, path: &str) -> Result<()> {
    let root = canonicalize(cwd).await?;
    let full = resolve(cwd, Path::new(path));
    if !tokio::fs::symlink_metadata(&full)
        .await
        .is_ok_and(|info| info.is_file())
    {
        return Err(Error::invalid_request(
            "Select a regular working file to lock or unlock.",
        ));
    }
    if !inside(&root, &canonicalize(&full).await?) {
        return Err(Error::invalid_request("The file is outside the repository."));
    }
    drop(open_without_following(&full).await?);
    let attributes = runner
        .run(&git_args!["check-attr", "-z", "filter", "--", path], local_read(cwd))
        .await?;
    if !has_lfs_filter(&attributes.stdout) {
        return Err(Error::invalid_request("This file is not tracked by LFS."));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
