//! Git LFS files at a revision: what the history holds, whether the payload is available locally,
//! and saving one payload outside the repository.
//!
//! Reading never changes the checkout and never contacts a server. Saving may retrieve the one
//! object it needs; its content is verified against the pointer before it appears at the chosen
//! destination, so a failed or cancelled save leaves nothing there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use super::lfs_payload::{locate_payload, parse_lfs_pointer, LfsPayload, RepositoryLfsPointer};

use super::lfs_management::{resolve_lfs_remote, run_lfs_transfer, TransferDirection, TransferExtra};
use super::lfs_payload::{inside, parse_payload_size, read_options, MAX_PAYLOAD_SIZE, POINTER_LIMIT};
use super::signing::resolve;
use super::working_tree::is_revision_path;
use crate::dto::OperationProgress;
use crate::error::{Error, GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, len_between, Validate, Validation};
use crate::operations::OperationHandle;
use crate::process::canonicalize;
use crate::text::{truncate_utf16, utf16_len};

const READ_DEADLINE: Duration = Duration::from_secs(10);
const COPY_CHUNK: usize = 256 * 1024;
const PATH_LIMIT: usize = 32_768;
const COPY_PHASE: &str = "Retrieving LFS payload";

/// The requested commit does not exist in the repository. The facade answers with its own message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("The selected revision is not available in this repository.")]
pub struct LfsRevisionNotFoundError;

/// The historical path cannot be read as a file. The facade shows the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LfsPathError(pub String);

/// The payload cannot be retrieved or saved. The facade shows the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LfsPayloadError(pub String);

fn path_error(message: &str) -> Error {
    Error::other(LfsPathError(message.to_owned()))
}

fn payload_error(message: &str) -> Error {
    Error::other(LfsPayloadError(message.to_owned()))
}

/// What a transfer reports to, and is stopped by. [`OperationHandle`] is the one the application
/// uses.
pub trait LfsProgressHandle: Send + Sync {
    fn cancellation(&self) -> &CancellationToken;
    fn set_progress(&self, progress: Option<OperationProgress>);
}

impl LfsProgressHandle for OperationHandle {
    fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    fn set_progress(&self, progress: Option<OperationProgress>) {
        OperationHandle::set_progress(self, progress);
    }
}

/// A runner whose every command also stops on a second signal: a token, or a deadline shared by
/// all of its commands. Either one ends a command as cancelled.
pub struct SignalledRunner<'a> {
    runner: &'a dyn GitRun,
    signal: Signal,
}

enum Signal {
    Token(CancellationToken),
    Deadline(Instant),
}

impl Signal {
    async fn raised(&self) {
        match self {
            Signal::Token(token) => token.cancelled().await,
            Signal::Deadline(deadline) => tokio::time::sleep_until(*deadline).await,
        }
    }
}

impl<'a> SignalledRunner<'a> {
    pub fn until(runner: &'a dyn GitRun, token: &CancellationToken) -> Self {
        Self {
            runner,
            signal: Signal::Token(token.clone()),
        }
    }

    pub fn within(runner: &'a dyn GitRun, limit: Duration) -> Self {
        Self {
            runner,
            signal: Signal::Deadline(Instant::now() + limit),
        }
    }
}

#[async_trait]
impl GitRun for SignalledRunner<'_> {
    fn executable(&self) -> String {
        self.runner.executable()
    }

    async fn run(&self, args: &[String], mut options: RunOptions) -> Result<CommandResult> {
        // A child of the caller's token stops with it, and can be stopped here without
        // cancelling the caller's other work.
        let either = options
            .cancel
            .take()
            .map_or_else(CancellationToken::new, |own| own.child_token());
        let command = self.runner.run(args, options.cancel(Some(either.clone())));
        tokio::pin!(command);
        tokio::select! {
            biased;
            () = self.signal.raised() => {
                either.cancel();
                // The runner answers only once the process tree is gone.
                command.await
            }
            result = &mut command => result,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner.version().await
    }
}

/// Which historical file to read, and in which open repository.
#[derive(Debug, Clone)]
pub struct ReadLfsFileInput {
    /// Echoed in the response.
    pub repository_id: String,
    pub cwd: PathBuf,
    /// `None` for a bare repository.
    pub worktree_path: Option<PathBuf>,
    pub commit_id: String,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct LfsSaveInput {
    pub file: ReadLfsFileInput,
    /// The remote a missing payload is retrieved from; the default LFS remote when `None`.
    pub remote: Option<String>,
}

/// `repositoryLfsFileSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsFile {
    pub repository_id: String,
    pub commit_id: String,
    pub path: String,
    /// Whether the attributes of the checkout assign the LFS filter to this path.
    pub tracked: bool,
    pub history: LfsHistory,
    pub worktree: LfsWorktree,
    pub git_lfs: GitLfsTool,
}

/// What the commit holds at the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LfsHistory {
    Lfs {
        pointer: RepositoryLfsPointer,
        pointer_byte_length: u64,
        payload_state: LfsPayloadState,
        /// Size of the object in the local cache, when there is one.
        payload_byte_length: Option<u64>,
    },
    Regular {
        byte_length: u64,
    },
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LfsPayloadState {
    Available,
    Missing,
    /// The cached object does not have the size the pointer states.
    Invalid,
}

/// What the working tree holds at the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LfsWorktree {
    pub state: LfsWorktreeState,
    pub byte_length: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LfsWorktreeState {
    Pointer,
    Materialized,
    Missing,
    /// Something that is no regular file, such as a folder or a link, is in its place.
    NotLfs,
    Unavailable,
}

/// The installed Git LFS program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitLfsTool {
    pub available: bool,
    pub version: Option<String>,
}

impl Validate for RepositoryLfsFile {
    fn validate(&self) -> Validation {
        let bounded = |size: Option<u64>| check(size.is_none_or(|size| size <= MAX_PAYLOAD_SIZE), "LFS file size");
        check(is_repository_id(&self.repository_id), "repository id")?;
        check(is_object_id(&self.commit_id), "commit id")?;
        check(is_file_path(&self.path), "LFS path")?;
        if let LfsHistory::Lfs {
            payload_byte_length, ..
        } = &self.history
        {
            bounded(*payload_byte_length)?;
        }
        bounded(self.worktree.byte_length)
    }
}

/// `repositoryLfsSaveResultSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsSaveResult {
    pub path: String,
    pub byte_length: u64,
    pub sha256: String,
}

/// `repositoryLfsFileRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsFileRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
}

impl Validate for RepositoryLfsFileRequest {
    fn validate(&self) -> Validation {
        validate_selection(&self.id, &self.commit_id, &self.path)
    }
}

/// `repositoryLfsInitializationRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsInitializationRequest {
    pub id: String,
}

impl Validate for RepositoryLfsInitializationRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")
    }
}

/// `repositoryLfsSaveRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryLfsSaveRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote: Option<String>,
}

impl Validate for RepositoryLfsSaveRequest {
    fn validate(&self) -> Validation {
        validate_selection(&self.id, &self.commit_id, &self.path)?;
        match &self.remote {
            Some(remote) => len_between(remote, 1, 256, "LFS remote"),
            None => Ok(()),
        }
    }
}

fn validate_selection(id: &str, commit_id: &str, path: &str) -> Validation {
    check(is_repository_id(id), "repository id")?;
    check(is_object_id(commit_id), "commit id")?;
    check(is_file_path(path), "LFS path")
}

fn is_file_path(path: &str) -> bool {
    !path.is_empty() && is_revision_path(path)
}

/// Reads pointer metadata and local object availability without changing the checkout.
pub async fn read_lfs_file(runner: &dyn GitRun, input: &ReadLfsFileInput) -> Result<RepositoryLfsFile> {
    let runner = SignalledRunner::within(runner, READ_DEADLINE);
    if !is_file_path(&input.path) {
        return Err(path_error("The LFS path is not a normalized repository-relative file."));
    }
    ensure_commit(&runner, input).await?;
    let (history, tracked, worktree, git_lfs) = tokio::try_join!(
        read_historical_state(&runner, input),
        read_tracked_attribute(&runner, input),
        read_worktree_state(input),
        async { Ok(probe_git_lfs(&runner, &input.cwd).await) },
    )?;
    let response = RepositoryLfsFile {
        repository_id: input.repository_id.clone(),
        commit_id: input.commit_id.clone(),
        path: input.path.clone(),
        tracked,
        history,
        worktree,
        git_lfs,
    };
    response
        .validate()
        .map_err(|invalid| Error::internal(format!("The LFS file state is outside the contract: {}.", invalid.0)))?;
    Ok(response)
}

/// Fails with the reason when [`save_lfs_payload`] cannot save the file, whatever the destination, as
/// far as local state tells.
pub async fn check_lfs_save(runner: &dyn GitRun, input: &LfsSaveInput) -> Result<()> {
    let file = &input.file;
    if needs_retrieval(&read_lfs_file(runner, file).await?)? {
        resolve_lfs_remote(runner, &file.cwd, input.remote.as_deref()).await?;
    }
    Ok(())
}

/// Whether the payload must be downloaded before it can be saved; an error when it cannot be had.
fn needs_retrieval(file: &RepositoryLfsFile) -> Result<bool> {
    let LfsHistory::Lfs { payload_state, .. } = &file.history else {
        return Err(payload_error("The selected historical file is not a Git LFS pointer."));
    };
    match payload_state {
        LfsPayloadState::Available => Ok(false),
        LfsPayloadState::Missing if file.git_lfs.available => Ok(true),
        LfsPayloadState::Missing => Err(payload_error("Install Git LFS to retrieve this payload.")),
        LfsPayloadState::Invalid => Err(payload_error(
            "The local LFS object is missing or does not match the pointer size.",
        )),
    }
}

/// Retrieves exactly one historical object and writes it to `destination`, an absolute path the
/// user chose. Smudge output is drained, never written to the checkout.
///
/// The destination must lie outside the working tree and the Git directory and must not be a
/// directory or a link. The payload is written to a private file beside it, checked against the
/// pointer's SHA-256 and only then renamed into place, which replaces an existing file.
pub async fn save_lfs_payload(
    runner: &dyn GitRun,
    input: &LfsSaveInput,
    destination: &Path,
    handle: &dyn LfsProgressHandle,
) -> Result<RepositoryLfsSaveResult> {
    let runner = SignalledRunner::until(runner, handle.cancellation());
    let file = &input.file;
    let text = destination.to_string_lossy();
    if !destination.is_absolute() || text.contains('\0') || utf16_len(&text) > PATH_LIMIT {
        return Err(payload_error(
            "Choose a valid absolute destination for the LFS payload.",
        ));
    }
    let destination = validate_destination(&runner, file, destination).await?;
    ensure_active(handle)?;
    let mut metadata = read_lfs_file(&runner, file).await?;
    let retrieve = needs_retrieval(&metadata)?;
    let LfsHistory::Lfs { pointer, .. } = &metadata.history else {
        return Err(payload_error("The selected historical file is not a Git LFS pointer."));
    };
    if retrieve {
        let remote = resolve_lfs_remote(&runner, &file.cwd, input.remote.as_deref()).await?;
        run_lfs_transfer(
            &runner,
            &file.cwd,
            TransferDirection::Download,
            git_args![
                "-c",
                format!("remote.lfsdefault={remote}"),
                "-c",
                "lfs.remote.autodetect=false",
                "-c",
                "lfs.remote.searchall=false",
                "-c",
                "lfs.fetchinclude=",
                "-c",
                "lfs.fetchexclude=",
                "-c",
                "lfs.skipdownloaderrors=false",
                "lfs",
                "smudge",
                "--",
                file.path.as_str(),
            ],
            handle,
            TransferExtra {
                discard_stdout: true,
                env: vec![("GIT_LFS_SKIP_SMUDGE".to_owned(), "0".into())],
                stdin: Some(
                    format!(
                        "version {}\noid {}\nsize {}\n",
                        pointer.version, pointer.oid, pointer.size
                    )
                    .into_bytes(),
                ),
            },
        )
        .await?;
        metadata = read_lfs_file(&runner, file).await?;
    }
    let LfsHistory::Lfs {
        pointer,
        payload_state: LfsPayloadState::Available,
        ..
    } = &metadata.history
    else {
        return Err(payload_error(
            "The local LFS object is missing or does not match the pointer size.",
        ));
    };
    let Some(source) = locate_payload(&runner, &file.cwd, pointer).await? else {
        return Err(payload_error(
            "The LFS payload is no longer available in the local object cache.",
        ));
    };
    if let Ok(details) = tokio::fs::symlink_metadata(&destination).await {
        if details.is_dir() {
            return Err(payload_error("The selected destination is a directory."));
        }
        if details.is_symlink() {
            return Err(payload_error("The selected destination is a symbolic link."));
        }
    }

    let temporary = TemporaryFile::beside(&destination)?;
    let sha256 = copy_verified(&source, pointer, &temporary, handle).await?;
    ensure_active(handle)?;
    if validate_destination(&runner, file, &destination).await? != destination {
        return Err(payload_error("The destination directory changed during retrieval."));
    }
    temporary.persist(&destination).await?;
    Ok(RepositoryLfsSaveResult {
        path: destination.to_string_lossy().into_owned(),
        byte_length: source.byte_length,
        sha256,
    })
}

/// Copies the object into the temporary file, reports progress and returns the digest once it
/// matches the pointer. Both files are closed when this returns.
async fn copy_verified(
    source: &LfsPayload,
    pointer: &RepositoryLfsPointer,
    temporary: &TemporaryFile,
    handle: &dyn LfsProgressHandle,
) -> Result<String> {
    let mut reader = open_without_following(&source.path).await?;
    let details = reader.metadata().await?;
    if !details.is_file() || details.len() != pointer.size {
        return Err(payload_error(
            "The local LFS object changed. Retry after checking the cache.",
        ));
    }
    let mut writer = temporary.create().await?;
    let report = |percent: u8| {
        handle.set_progress(Some(OperationProgress {
            phase: COPY_PHASE.to_owned(),
            percent: Some(percent),
        }));
    };
    report(0);
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; COPY_CHUNK];
    let mut offset: u64 = 0;
    while offset < source.byte_length {
        ensure_active(handle)?;
        let wanted = buffer
            .len()
            .min(usize::try_from(source.byte_length - offset).unwrap_or(usize::MAX));
        let count = reader.read(&mut buffer[..wanted]).await?;
        if count == 0 {
            return Err(payload_error("The local LFS object ended before the expected size."));
        }
        let chunk = &buffer[..count];
        digest.update(chunk);
        writer.write_all(chunk).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::WriteZero {
                payload_error("The destination could not be written.")
            } else {
                error.into()
            }
        })?;
        // The write itself happens in the background; its failure is only reported here.
        writer.flush().await?;
        offset += count as u64;
        report((offset as f64 / source.byte_length as f64 * 100.0).floor() as u8);
    }
    if source.byte_length == 0 {
        report(100);
    }
    writer.sync_all().await?;
    let sha256 = hex::encode(digest.finalize());
    if pointer.oid.strip_prefix("sha256:") != Some(sha256.as_str()) {
        return Err(payload_error("The local LFS object failed its SHA-256 check."));
    }
    Ok(sha256)
}

fn ensure_active(handle: &dyn LfsProgressHandle) -> Result<()> {
    if handle.cancellation().is_cancelled() {
        return Err(GitError::Cancelled.into());
    }
    Ok(())
}

/// The unfinished file beside the destination. It is removed on every way out except a successful
/// [`TemporaryFile::persist`], including when the save itself is dropped.
struct TemporaryFile {
    path: PathBuf,
    persisted: bool,
}

impl TemporaryFile {
    fn beside(destination: &Path) -> Result<Self> {
        let (Some(directory), Some(name)) = (destination.parent(), destination.file_name()) else {
            return Err(payload_error(
                "Choose a valid absolute destination for the LFS payload.",
            ));
        };
        let mut temporary = OsString::from(".");
        temporary.push(name);
        temporary.push(format!(".git-workbench-{}.tmp", hex::encode(rand::random::<[u8; 8]>())));
        Ok(Self {
            path: directory.join(temporary),
            persisted: false,
        })
    }

    async fn create(&self) -> Result<tokio::fs::File> {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        Ok(options.open(&self.path).await?)
    }

    async fn persist(mut self, destination: &Path) -> Result<()> {
        tokio::fs::rename(&self.path, destination).await?;
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Opens a file for reading without following a link in its place, and without waiting on an entry
/// that is not a regular file after all.
pub(super) async fn open_without_following(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    options.open(path).await
}

async fn read_historical_state(runner: &dyn GitRun, input: &ReadLfsFileInput) -> Result<LfsHistory> {
    let object = format!("{}:{}", input.commit_id, input.path);
    let kind = match runner
        .run(
            &git_args!["cat-file", "-t", object.as_str()],
            read_options(&input.cwd, 1_024),
        )
        .await
    {
        Ok(output) => output.text(),
        Err(error) if error.is_git_command() => return Ok(LfsHistory::Missing),
        Err(error) => return Err(error),
    };
    if kind.trim() != "blob" {
        return Err(path_error("The selected historical path is not a file."));
    }
    let size = runner
        .run(
            &git_args!["cat-file", "-s", object.as_str()],
            read_options(&input.cwd, 1_024),
        )
        .await?
        .text();
    let byte_length = parse_size(size.trim())?;
    if byte_length > POINTER_LIMIT as u64 {
        return Ok(LfsHistory::Regular { byte_length });
    }
    let content = runner
        .run(
            &git_args!["cat-file", "blob", object],
            read_options(&input.cwd, POINTER_LIMIT),
        )
        .await?
        .text();
    let Some(pointer) = parse_lfs_pointer(&content) else {
        return Ok(LfsHistory::Regular { byte_length });
    };
    let payload = locate_payload(runner, &input.cwd, &pointer).await?;
    Ok(LfsHistory::Lfs {
        pointer_byte_length: content.len() as u64,
        payload_state: match &payload {
            None => LfsPayloadState::Missing,
            Some(payload) if payload.byte_length == pointer.size => LfsPayloadState::Available,
            Some(_) => LfsPayloadState::Invalid,
        },
        payload_byte_length: payload.map(|payload| payload.byte_length),
        pointer,
    })
}

async fn read_tracked_attribute(runner: &dyn GitRun, input: &ReadLfsFileInput) -> Result<bool> {
    match runner
        .run(
            &git_args!["check-attr", "-z", "filter", "--", input.path.as_str()],
            read_options(&input.cwd, 4_096),
        )
        .await
    {
        Ok(output) => Ok(has_lfs_filter(&output.stdout)),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `check-attr -z filter` for one path answered `lfs`: `<path> NUL filter NUL <value> NUL`.
pub(super) fn has_lfs_filter(output: &[u8]) -> bool {
    output.split(|byte| *byte == 0).rev().nth(1) == Some(b"lfs".as_slice())
}

async fn read_worktree_state(input: &ReadLfsFileInput) -> Result<LfsWorktree> {
    let state = |state, byte_length| Ok(LfsWorktree { state, byte_length });
    let Some(worktree) = &input.worktree_path else {
        return state(LfsWorktreeState::Unavailable, None);
    };
    let path = input
        .path
        .split('/')
        .fold(worktree.clone(), |path, component| path.join(component));
    let root = canonicalize(worktree).await?;
    match canonicalize(&path).await {
        Ok(canonical) if inside(&root, &canonical) => {}
        Ok(_) => return state(LfsWorktreeState::Unavailable, None),
        Err(_) if is_absent(&root, worktree, &input.path).await => return state(LfsWorktreeState::Missing, None),
        Err(_) => return state(LfsWorktreeState::Unavailable, None),
    }
    let size = match tokio::fs::symlink_metadata(&path).await {
        Ok(details) if details.is_file() => details.len(),
        Ok(_) => return state(LfsWorktreeState::NotLfs, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return state(LfsWorktreeState::Missing, None),
        Err(_) => return state(LfsWorktreeState::Unavailable, None),
    };
    if size > POINTER_LIMIT as u64 {
        return state(LfsWorktreeState::Materialized, Some(size));
    }
    let pointer = tokio::fs::read(&path)
        .await
        .is_ok_and(|content| parse_lfs_pointer(&String::from_utf8_lossy(&content)).is_some());
    state(
        if pointer {
            LfsWorktreeState::Pointer
        } else {
            LfsWorktreeState::Materialized
        },
        Some(size),
    )
}

/// Whether nothing exists at a path of the working tree that could not be resolved.
///
/// The path is followed from the top to the first entry that is not there. A dangling link is an
/// entry that exists. Nothing is concluded from what lies behind a link that leaves the tree.
async fn is_absent(root: &Path, worktree: &Path, path: &str) -> bool {
    use std::io::ErrorKind;
    let mut current = worktree.to_owned();
    for component in path.split('/') {
        current.push(component);
        match canonicalize(&current).await {
            Ok(canonical) if inside(root, &canonical) => {}
            Ok(_) => return false,
            Err(_) => {
                return tokio::fs::symlink_metadata(&current)
                    .await
                    .is_err_and(|error| matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory));
            }
        }
    }
    false
}

/// Asks the installed Git LFS for its version. Every failure means it cannot be used.
pub async fn probe_git_lfs(runner: &dyn GitRun, cwd: &Path) -> GitLfsTool {
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"git-lfs/([^\s]+)").expect("a valid built-in pattern"));
    match runner.run(&git_args!["lfs", "version"], read_options(cwd, 4_096)).await {
        Ok(result) => {
            let stdout = result.text();
            let output = format!("{stdout}\n{}", result.stderr);
            let version = VERSION.captures(&output).map_or_else(
                || stdout.trim(),
                |found| found.get(1).map_or("", |group| group.as_str()),
            );
            let version = truncate_utf16(version, 256);
            GitLfsTool {
                available: true,
                version: (!version.is_empty()).then(|| version.to_owned()),
            }
        }
        Err(_) => GitLfsTool {
            available: false,
            version: None,
        },
    }
}

async fn ensure_commit(runner: &dyn GitRun, input: &ReadLfsFileInput) -> Result<()> {
    match runner
        .run(
            &git_args!["cat-file", "-e", format!("{}^{{commit}}", input.commit_id)],
            read_options(&input.cwd, 1_024),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_git_command() => Err(Error::other(LfsRevisionNotFoundError)),
        Err(error) => Err(error),
    }
}

/// The destination with its directory resolved, once it is known to lie outside the working tree
/// and the Git directory and to be either absent or a regular file with a single name.
async fn validate_destination(runner: &dyn GitRun, input: &ReadLfsFileInput, destination: &Path) -> Result<PathBuf> {
    const NOT_REGULAR: &str = "Choose a regular destination without symbolic or hard links.";
    let (Some(directory), Some(name)) = (destination.parent(), destination.file_name()) else {
        // A root or a path that ends in `..` can only name a directory.
        return Err(payload_error(NOT_REGULAR));
    };
    let target = canonicalize(directory).await?.join(name);
    let common = runner
        .run(
            &git_args!["rev-parse", "--git-common-dir"],
            read_options(&input.cwd, 32_768),
        )
        .await?
        .text();
    let common = resolve(&input.cwd, Path::new(common.trim()));
    for root in input.worktree_path.iter().chain([&common]) {
        if inside(&canonicalize(root).await?, &target) {
            return Err(payload_error(
                "Save the historical payload outside the working tree and Git directory.",
            ));
        }
    }
    if let Ok(details) = tokio::fs::symlink_metadata(&target).await {
        if !details.is_file() || has_other_names(&target, &details) {
            return Err(payload_error(NOT_REGULAR));
        }
    }
    Ok(target)
}

#[cfg(unix)]
fn has_other_names(_path: &Path, details: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(details) > 1
}

/// Windows reports the link count only for an open file. One that cannot be examined is refused.
#[cfg(windows)]
fn has_other_names(path: &Path, _details: &std::fs::Metadata) -> bool {
    winapi_util::Handle::from_path(path)
        .and_then(winapi_util::file::information)
        .map_or(true, |information| information.number_of_links() > 1)
}

fn parse_size(value: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(path_error("Git returned an invalid LFS file size."));
    }
    parse_payload_size(value).ok_or_else(|| path_error("Git returned an unsupported LFS file size."))
}

#[cfg(test)]
pub(super) mod fixtures;
#[cfg(test)]
mod tests;
