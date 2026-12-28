//! The diff of one file: of a working-tree change, of what an amended commit would contain, or of
//! a commit.
//!
//! All Git argument construction stays here; a target's paths are data and never pathspecs or
//! options. A read is bounded in time and output, runs no external diff driver or text
//! conversion, and never writes to the repository. A working-tree diff also carries the
//! compare-and-swap token that a later staging or discard request must present.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::file_history::js_trim;
use super::image_diff::{
    has_image_extension, read_diff_blob_ids, read_images_of_blobs, DiffBlobIds, RepositoryDiffImages,
};
use super::raw_changes::{resolve_amend_base, RevisionNotFoundError};
use super::revision::{ensure_commit, RevisionPathError};
use super::working_snapshot::create_working_snapshot;
use super::working_tree::{
    is_revision_path, read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChange,
    RepositoryWorkingChangeArea, RepositoryWorkingChangeStatus, RepositoryWorkingChangeTarget,
};
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_snapshot, is_uuid, Validate, Validation};
use crate::text::utf16_len;

const DIFF_READ_TIMEOUT_MS: u64 = 15_000;
/// The largest patch Git may print, and the largest `byteLength` the contract carries.
const DIFF_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// A text diff longer than this, in UTF-16 code units, is shown only on request.
const INLINE_LENGTH_LIMIT: usize = 512 * 1024;
/// A text diff with more lines than this is shown only on request.
const INLINE_LINE_LIMIT: usize = 10_000;
/// The context that shows a whole file.
const ENTIRE_FILE_CONTEXT: u32 = 1_000_000;
const DEFAULT_CONTEXT: u32 = 3;
const MAXIMUM_CONTEXT_LINES: u8 = 100;
const MAXIMUM_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The headers Git prints in place of a text patch.
static BINARY_DIFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\n)(?:Binary files [^\n\r\x{2028}\x{2029}]* differ|GIT binary patch|Subproject commit )")
        .expect("a valid built-in pattern")
});

/// `repositoryDiffWhitespaceSchema`: how white space takes part in the comparison.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryDiffWhitespace {
    #[default]
    Normal,
    IgnoreAll,
    IgnoreSpaceChange,
    IgnoreSpaceAtEol,
}

/// `repositoryDiffTargetSchema`: which file's diff to read. A diff target is issued by the
/// repository views; paths remain data, never command strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryDiffTarget {
    /// One change of the working tree, as the working-changes response lists it.
    Working {
        area: RepositoryWorkingChangeArea,
        path: String,
        #[serde(deserialize_with = "strict::nullable")]
        previous_path: Option<String>,
    },
    /// What an amended commit would contain for one path: the index compared with `HEAD`'s parent.
    Amend {
        path: String,
        #[serde(deserialize_with = "strict::nullable")]
        previous_path: Option<String>,
    },
    /// One file of a commit, compared with each parent (or with the empty tree for a root commit).
    Commit {
        commit_id: String,
        path: String,
        #[serde(deserialize_with = "strict::nullable")]
        previous_path: Option<String>,
    },
}

impl RepositoryDiffTarget {
    pub fn path(&self) -> &str {
        match self {
            Self::Working { path, .. } | Self::Amend { path, .. } | Self::Commit { path, .. } => path,
        }
    }

    /// The path a rename or copy came from.
    pub fn previous_path(&self) -> Option<&str> {
        match self {
            Self::Working { previous_path, .. }
            | Self::Amend { previous_path, .. }
            | Self::Commit { previous_path, .. } => previous_path.as_deref(),
        }
    }

    /// The working-tree change this target names, when it names one.
    pub fn working_target(&self) -> Option<RepositoryWorkingChangeTarget> {
        match self {
            Self::Working {
                area,
                path,
                previous_path,
            } => Some(RepositoryWorkingChangeTarget {
                area: *area,
                path: path.clone(),
                previous_path: previous_path.clone(),
            }),
            _ => None,
        }
    }
}

impl From<RepositoryWorkingChangeTarget> for RepositoryDiffTarget {
    fn from(target: RepositoryWorkingChangeTarget) -> Self {
        Self::Working {
            area: target.area,
            path: target.path,
            previous_path: target.previous_path,
        }
    }
}

fn is_diff_file_path(value: &str) -> bool {
    !value.is_empty() && is_revision_path(value)
}

impl Validate for RepositoryDiffTarget {
    fn validate(&self) -> Validation {
        if let Self::Commit { commit_id, .. } = self {
            check(is_object_id(commit_id), "diff commit id")?;
        }
        check(is_diff_file_path(self.path()), "diff file path")?;
        check(self.previous_path().is_none_or(is_diff_file_path), "diff previous path")
    }
}

/// `repositoryDiffOptionsSchema`. An absent option is off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiffOptions {
    /// Also read both sides as images when the file is binary or has an image extension.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_images: Option<bool>,
    /// Unchanged lines around each change, 0 to 100. Three when absent.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_lines: Option<u8>,
    /// Show the whole file as context, whatever `context_lines` says.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub entire_file: Option<bool>,
    /// Return a text diff beyond the inline limits, up to the read budget.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub load_large: Option<bool>,
    /// Names the read so that the renderer can cancel it. Not used by [`read_repository_diff`].
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
}

impl Validate for RepositoryDiffOptions {
    fn validate(&self) -> Validation {
        check(
            self.context_lines.is_none_or(|lines| lines <= MAXIMUM_CONTEXT_LINES),
            "diff context lines",
        )?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "diff read id")
    }
}

/// `repositoryDiffRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiffRequest {
    pub id: String,
    pub target: RepositoryDiffTarget,
    pub whitespace: RepositoryDiffWhitespace,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<RepositoryDiffOptions>,
}

impl Validate for RepositoryDiffRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.target.validate()?;
        self.options.validate()
    }
}

/// `repositoryDiffCancelSchema`: cancels the diff read that was started with the same `read_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiffCancel {
    pub id: String,
    pub read_id: String,
}

impl Validate for RepositoryDiffCancel {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_uuid(&self.read_id), "diff read id")
    }
}

/// How the content of a [`RepositoryDiff`] is presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryDiffState {
    /// `content` is the patch. It is empty when the two sides do not differ.
    Text,
    /// Git printed a binary notice instead of a patch.
    Binary,
    /// The patch is over the inline limits or the read budget.
    TooLarge,
    /// There is nothing to compare; `message` says why.
    Unavailable,
}

/// The sizes of the two sides of a binary or image diff, where they are known. A side that does
/// not exist has size zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiffBinaryMetadata {
    #[serde(deserialize_with = "strict::nullable")]
    pub before_bytes: Option<u64>,
    #[serde(deserialize_with = "strict::nullable")]
    pub after_bytes: Option<u64>,
}

/// `repositoryDiffSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiff {
    pub repository_id: String,
    /// The target that was asked for.
    pub target: RepositoryDiffTarget,
    pub state: RepositoryDiffState,
    /// The patch of a `text` diff, with bytes that are not UTF-8 as U+FFFD; empty otherwise.
    pub content: String,
    /// The size of the patch Git printed, in bytes of UTF-8 text. `None` when it was not read.
    #[serde(deserialize_with = "strict::nullable")]
    pub byte_length: Option<u32>,
    #[serde(deserialize_with = "strict::nullable")]
    pub message: Option<String>,
    /// Working-tree diffs carry a backend-issued compare-and-swap token for mutations.
    #[serde(deserialize_with = "strict::nullable")]
    pub snapshot: Option<String>,
    /// Present for binary diffs and for files with an image extension.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub binary_metadata: Option<RepositoryDiffBinaryMetadata>,
    /// Present under the same condition when the request asked for images.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<RepositoryDiffImages>,
}

/// What to read, and for which open repository.
#[derive(Debug, Clone)]
pub struct ReadRepositoryDiffInput {
    /// Echoed in the response; the session ID of the repository (`repo-` and 64 hex digits).
    pub repository_id: String,
    /// The working tree, or the common directory of a bare repository for a commit target.
    pub cwd: PathBuf,
    pub target: RepositoryDiffTarget,
    pub whitespace: RepositoryDiffWhitespace,
    pub options: Option<RepositoryDiffOptions>,
    /// Stops the status scan, the patch read and the image reads.
    pub cancel: Option<CancellationToken>,
}

impl ReadRepositoryDiffInput {
    /// A read with normal white space handling, three lines of context and no images.
    pub fn new(repository_id: impl Into<String>, cwd: impl Into<PathBuf>, target: RepositoryDiffTarget) -> Self {
        Self {
            repository_id: repository_id.into(),
            cwd: cwd.into(),
            target,
            whitespace: RepositoryDiffWhitespace::Normal,
            options: None,
            cancel: None,
        }
    }

    pub fn whitespace(mut self, whitespace: RepositoryDiffWhitespace) -> Self {
        self.whitespace = whitespace;
        self
    }

    pub fn options(mut self, options: RepositoryDiffOptions) -> Self {
        self.options = Some(options);
        self
    }

    pub fn cancel(mut self, token: Option<CancellationToken>) -> Self {
        self.cancel = token;
        self
    }

    fn include_images(&self) -> bool {
        self.options.as_ref().and_then(|options| options.include_images) == Some(true)
    }

    fn load_large(&self) -> bool {
        self.options.as_ref().and_then(|options| options.load_large) == Some(true)
    }
}

/// Reads one bounded text diff while keeping all Git argument construction in the backend.
///
/// Fails with [`RevisionNotFoundError`] when a commit target's commit does not exist, and with
/// [`RevisionPathError`] when a working target is no longer among the working-tree changes. A
/// conflicted file, a branch without a commit to amend and a patch over the limits are answered
/// with the `unavailable` and `too-large` states, not with errors.
pub async fn read_repository_diff(runner: &dyn GitRun, input: ReadRepositoryDiffInput) -> Result<RepositoryDiff> {
    let input = &input;
    let mut snapshot: Option<String> = None;
    let mut amend_base: Option<String> = None;
    match &input.target {
        RepositoryDiffTarget::Commit { commit_id, .. } => {
            if !is_object_id(commit_id) {
                return Err(RevisionNotFoundError.into());
            }
            ensure_commit(runner, &input.cwd, commit_id).await?;
        }
        RepositoryDiffTarget::Amend { .. } => {
            let Some(base) = resolve_amend_base(runner, &input.cwd).await? else {
                return unavailable(input, "This branch has no commit to amend.", None);
            };
            amend_base = Some(base.base);
        }
        RepositoryDiffTarget::Working {
            area,
            path,
            previous_path,
        } => {
            let target = RepositoryWorkingChangeTarget {
                area: *area,
                path: path.clone(),
                previous_path: previous_path.clone(),
            };
            let change = ensure_working_target(runner, input, &target).await?;
            snapshot = Some(create_working_snapshot(&input.cwd, &target, &change).await?);
            if change.status == RepositoryWorkingChangeStatus::Unmerged {
                return unavailable(
                    input,
                    "This file has conflicts. Choose Resolve conflict to review and stage a resolution.",
                    snapshot,
                );
            }
        }
    }

    let mut options = RunOptions::new(&input.cwd)
        .timeout_ms(DIFF_READ_TIMEOUT_MS)
        .max_output_bytes(DIFF_READ_OUTPUT_LIMIT)
        .cancel(input.cancel.clone());
    if input.include_images() {
        options = options.env("GIT_NO_LAZY_FETCH", "1");
    }
    let args = diff_arguments(
        &input.target,
        input.whitespace,
        amend_base.as_deref(),
        input.options.as_ref(),
    )?;
    let content = match runner.run(&args, options).await {
        Ok(result) => result.text(),
        Err(error) if error.is_output_limit() => return too_large(input, snapshot),
        Err(error) => {
            let without_index = matches!(
                &input.target,
                RepositoryDiffTarget::Working {
                    area: RepositoryWorkingChangeArea::Untracked | RepositoryWorkingChangeArea::Ignored,
                    ..
                }
            );
            match error.git_command() {
                // `git diff --no-index` deliberately exits with 1 when the two files differ.
                Some(command) if without_index && command.exit_code == Some(1) => command.stdout_text(),
                _ => return Err(error),
            }
        }
    };

    let binary = BINARY_DIFF.is_match(&content);
    let rich_image = binary || has_image_extension(input.target.path());
    // Loading is opt-in above our own resource budget; the captured 60,000-line file is not a threshold.
    if !binary
        && !input.load_large()
        && (utf16_len(&content) > INLINE_LENGTH_LIMIT || content.split('\n').count() > INLINE_LINE_LIMIT)
    {
        return too_large(input, snapshot);
    }
    // Each byte that is not UTF-8 takes three once decoded, so a patch within the read budget can
    // still be more text than a response carries. That is a diff too large to show, like any other.
    let byte_length = content.len();
    if byte_length > DIFF_READ_OUTPUT_LIMIT {
        return too_large(input, snapshot);
    }
    // The blobs are identified once, for their sizes and for their images.
    let ids = if rich_image {
        read_diff_blob_ids(runner, input, &content).await?
    } else {
        None
    };
    let binary_metadata = if rich_image {
        Some(binary_metadata(runner, input, ids.as_ref()).await?)
    } else {
        None
    };
    let images = if rich_image && input.include_images() {
        Some(read_images_of_blobs(runner, input, ids.as_ref()).await?)
    } else {
        None
    };
    checked(RepositoryDiff {
        repository_id: input.repository_id.clone(),
        target: input.target.clone(),
        state: if binary {
            RepositoryDiffState::Binary
        } else {
            RepositoryDiffState::Text
        },
        content: if binary { String::new() } else { content },
        byte_length: u32::try_from(byte_length).ok(),
        message: binary.then(|| String::from("Binary changes do not have an inline text diff.")),
        snapshot,
        binary_metadata,
        images,
    })
}

/// The last step of every response: what the renderer's schema would refuse is refused here.
fn checked(diff: RepositoryDiff) -> Result<RepositoryDiff> {
    if !is_repository_id(&diff.repository_id) {
        return Err(Error::internal("The diff response names an invalid repository."));
    }
    if diff.target.validate().is_err() {
        return Err(Error::internal("The diff response names an invalid target."));
    }
    if !diff.snapshot.as_deref().is_none_or(is_snapshot) {
        return Err(Error::internal("The diff response carries an invalid snapshot."));
    }
    let within_contract =
        |images: &RepositoryDiffImages| images.before.satisfies_contract() && images.after.satisfies_contract();
    if !diff.images.as_ref().is_none_or(within_contract) {
        return Err(Error::internal(
            "The diff response carries an image larger than the contract allows.",
        ));
    }
    Ok(diff)
}

fn diff_arguments(
    target: &RepositoryDiffTarget,
    whitespace: RepositoryDiffWhitespace,
    amend_base: Option<&str>,
    options: Option<&RepositoryDiffOptions>,
) -> Result<Vec<String>> {
    let context = if options.and_then(|options| options.entire_file) == Some(true) {
        ENTIRE_FILE_CONTEXT
    } else {
        options
            .and_then(|options| options.context_lines)
            .map_or(DEFAULT_CONTEXT, u32::from)
    };
    let unified = format!("--unified={context}");
    let mut args = match target {
        RepositoryDiffTarget::Commit { .. } => git_args![
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--patch",
            unified,
            "-M",
            "-C",
            "-m",
        ],
        _ => git_args![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--patch",
            unified,
            "-M",
            "-C",
        ],
    };
    args.extend(whitespace_argument(whitespace).map(String::from));
    match target {
        RepositoryDiffTarget::Commit { commit_id, .. } => {
            args.extend(git_args![commit_id.as_str(), "--"]);
            args.extend(paths_for_target(target));
        }
        RepositoryDiffTarget::Amend { .. } => {
            let Some(base) = amend_base else {
                return Err(RevisionNotFoundError.into());
            };
            // What the amended commit would contain for this path: the index against HEAD's parent.
            args.extend(git_args!["--cached", base, "--"]);
            args.extend(paths_for_target(target));
        }
        RepositoryDiffTarget::Working { area, path, .. } => {
            if *area == RepositoryWorkingChangeArea::Staged {
                args.push(String::from("--cached"));
            }
            match area {
                RepositoryWorkingChangeArea::Untracked | RepositoryWorkingChangeArea::Ignored => {
                    // Git for Windows understands /dev/null; the Windows null device is not a Git path.
                    args.extend(git_args!["--no-index", "--", "/dev/null", path.as_str()]);
                }
                RepositoryWorkingChangeArea::Unstaged => args.extend(git_args!["--", path.as_str()]),
                RepositoryWorkingChangeArea::Staged => {
                    args.push(String::from("--"));
                    args.extend(paths_for_target(target));
                }
            }
        }
    }
    Ok(args)
}

/// Both paths of a rename or copy, so that Git can pair them; otherwise the one path.
fn paths_for_target(target: &RepositoryDiffTarget) -> Vec<String> {
    let path = target.path();
    match target.previous_path() {
        Some(previous) if !previous.is_empty() && previous != path => vec![previous.to_owned(), path.to_owned()],
        _ => vec![path.to_owned()],
    }
}

fn whitespace_argument(whitespace: RepositoryDiffWhitespace) -> Option<&'static str> {
    match whitespace {
        RepositoryDiffWhitespace::Normal => None,
        RepositoryDiffWhitespace::IgnoreAll => Some("--ignore-all-space"),
        RepositoryDiffWhitespace::IgnoreSpaceChange => Some("--ignore-space-change"),
        RepositoryDiffWhitespace::IgnoreSpaceAtEol => Some("--ignore-space-at-eol"),
    }
}

/// The change a working target names, as Git reports it now.
async fn ensure_working_target(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    target: &RepositoryWorkingChangeTarget,
) -> Result<RepositoryWorkingChange> {
    let read = |untracked: bool, ignored: bool| {
        read_working_changes(
            runner,
            ReadWorkingChangesInput::new(input.repository_id.clone(), input.cwd.clone())
                .untracked(untracked)
                .ignored(ignored)
                .cancel(input.cancel.clone()),
        )
    };
    // Ordinary tracked files need no untracked/ignored scan. Keep the full tracked set so status retains
    // rename detection and the same snapshot metadata as the Changes view.
    let changes = read(
        target.area == RepositoryWorkingChangeArea::Untracked,
        target.area == RepositoryWorkingChangeArea::Ignored,
    )
    .await?;
    let mut change = changes.find(target).cloned();
    let is_gitlink = |change: &RepositoryWorkingChange| {
        change.old_mode.as_deref() == Some("160000") || change.new_mode.as_deref() == Some("160000")
    };
    if (change.is_none() && target.area == RepositoryWorkingChangeArea::Unstaged)
        || change.as_ref().is_some_and(is_gitlink)
    {
        // --untracked-files=no also hides gitlinks dirty only because of untracked child files.
        // It changes staged gitlinks' worktree status too. Recheck gitlinks and missing unstaged
        // targets through the same bounded reader, retaining rename detection and snapshot metadata
        // without adding a scan to ordinary tracked-file reads.
        change = read(true, false).await?.find(target).cloned();
    }
    change.ok_or_else(|| {
        RevisionPathError(String::from(
            "That file is no longer in the selected working-tree changes. Refresh and try again.",
        ))
        .into()
    })
}

/// The size Git printed for a blob: decimal digits and nothing else. Anything other than that,
/// also no output at all, is an unknown size and not a size of zero.
fn parse_blob_size(output: &str) -> Option<u64> {
    let digits = js_trim(output);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|size| *size <= MAXIMUM_SAFE_INTEGER)
}

/// The size of the blob `id`. A side that does not exist (an ID of zeros) has no bytes; a size
/// Git cannot tell is unknown. Only a cancelled read fails, so that nothing is started after it.
async fn blob_size(runner: &dyn GitRun, input: &ReadRepositoryDiffInput, id: &str) -> Result<Option<u64>> {
    if id.is_empty() {
        return Ok(None);
    }
    if id.bytes().all(|byte| byte == b'0') {
        return Ok(Some(0));
    }
    let options = RunOptions::new(&input.cwd)
        .timeout_ms(DIFF_READ_TIMEOUT_MS)
        .max_output_bytes(1_024)
        .env("GIT_NO_LAZY_FETCH", "1")
        .cancel(input.cancel.clone());
    match runner.run(&git_args!["cat-file", "-s", id], options).await {
        Ok(result) => Ok(parse_blob_size(&result.text())),
        Err(error) if error.is_cancelled() => Err(error),
        Err(_) if input.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) => Err(GitError::Cancelled.into()),
        Err(_) => Ok(None),
    }
}

/// The size of the file at `path` itself, not of what a link there points to. A file that is gone
/// has no bytes; anything that is not a regular file, or cannot be examined, has no known size.
async fn working_file_size(path: &Path) -> Option<u64> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(details) if details.is_file() => Some(details.len()),
        Ok(_) => None,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(0),
        Err(_) => None,
    }
}

/// The sizes of both sides of the change whose blobs are `ids`. A blob that is on both sides is
/// measured once.
async fn binary_metadata(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    ids: Option<&DiffBlobIds>,
) -> Result<RepositoryDiffBinaryMetadata> {
    let Some(ids) = ids else {
        return Ok(RepositoryDiffBinaryMetadata {
            before_bytes: None,
            after_bytes: None,
        });
    };
    let before_bytes = blob_size(runner, input, &ids.before).await?;
    let after_bytes = match &input.target {
        RepositoryDiffTarget::Working { area, path, .. } if *area != RepositoryWorkingChangeArea::Staged => {
            working_file_size(&input.cwd.join(path)).await
        }
        _ if ids.after == ids.before => before_bytes,
        _ => blob_size(runner, input, &ids.after).await?,
    };
    Ok(RepositoryDiffBinaryMetadata {
        before_bytes,
        after_bytes,
    })
}

fn without_content(
    input: &ReadRepositoryDiffInput,
    state: RepositoryDiffState,
    message: &str,
    snapshot: Option<String>,
) -> Result<RepositoryDiff> {
    checked(RepositoryDiff {
        repository_id: input.repository_id.clone(),
        target: input.target.clone(),
        state,
        content: String::new(),
        byte_length: None,
        message: Some(message.to_owned()),
        snapshot,
        binary_metadata: None,
        images: None,
    })
}

fn too_large(input: &ReadRepositoryDiffInput, snapshot: Option<String>) -> Result<RepositoryDiff> {
    without_content(
        input,
        RepositoryDiffState::TooLarge,
        "This diff is too large to display inline.",
        snapshot,
    )
}

fn unavailable(input: &ReadRepositoryDiffInput, message: &str, snapshot: Option<String>) -> Result<RepositoryDiff> {
    without_content(input, RepositoryDiffState::Unavailable, message, snapshot)
}

#[cfg(test)]
mod tests;
