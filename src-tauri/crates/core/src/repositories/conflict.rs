//! Merge-conflict inspection and resolution.
//!
//! [`read_conflict_state`] lists the unmerged paths of the index and reads one of them completely:
//! its three stages, the file in the working tree and the conflict regions in it.
//! [`resolve_conflict`] puts one resolution into the working tree and the index.
//!
//! A resolution is guarded by the snapshot issued with the state the user looked at. It covers the
//! operation, `HEAD`, the unmerged stages, and the metadata and content of the working file, and it
//! is recomputed before anything is written: a file changed outside the application is never
//! overwritten. Paths come from the index, which a hostile repository controls, so they are checked
//! lexically and every parent directory is checked on disk; symbolic links are never followed.
//!
//! When staging fails or is cancelled, the working file is put back only while the path is still
//! unmerged. A stopped Git process may have updated the index already, and conflict markers must
//! not return into a resolved file. It is also left alone once it no longer holds what the
//! resolution wrote: another program's edit is never overwritten.
//!
//! One file never makes the whole state unavailable. A file whose regions exceed the bounds of the
//! response is reported as too large to edit. One whose name the application cannot carry exactly is
//! listed under an approximate name, and can be neither read by it nor resolved. One whose location
//! fails a check or cannot be read is listed without its working file and cannot be resolved. For the
//! same reason a resolution that was staged always succeeds, whatever the state after it is like.

pub mod text;

use std::borrow::Cow;
use std::fs::Metadata;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use self::text::{conflict_text_regions, has_conflict_markers};
use super::is_missing;
use super::pending_operation::{
    git_dir_text, optional_trimmed_output, read_operation_info, ConflictRequestError, OperationInfo,
    RepositoryConflictOperation,
};
use super::stash_application::{finish_stash_application, read_stash_application};
use super::working_tree::is_revision_path;
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_snapshot, max_len, Validate, Validation};
use crate::text::{truncate_utf16, utf16_len};

const READ_TIMEOUT_MS: u64 = 15_000;
const WRITE_TIMEOUT_MS: u64 = 120_000;
const WRITE_OUTPUT_LIMIT: usize = 1024 * 1024;
/// The largest file a resolution replaces or writes.
const READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// The limit of the unmerged list: some hundred thousand files.
const LIST_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
/// The largest text the conflict editor shows or accepts.
const CONTENT_LIMIT: usize = 2 * 1024 * 1024;
/// The largest working file whose content takes part in the snapshot; a larger one is represented
/// by its metadata.
const FINGERPRINT_LIMIT: u64 = 256 * 1024 * 1024;
/// The largest version of a file a merge tool is given.
pub(crate) const TOOL_LIMIT: u64 = 64 * 1024 * 1024;
/// How far into a file Git looks for the NUL byte that makes it binary.
const BINARY_PROBE: usize = 8_000;
/// How many files the state lists. It counts the others, and any of them can be selected.
const FILE_LIMIT: usize = 1_000;
/// The contract's bound on the number of conflicted files.
const COUNT_LIMIT: u32 = 100_000;
const REGION_LIMIT: usize = 1_000;
/// The contract's bound on the length of a path, in UTF-16 code units.
const PATH_LIMIT: usize = 32_768;
/// The contract's bound on line numbers.
const LINE_LIMIT: u32 = 100_000;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

const GITLINK_MODE: &str = "160000";
const SYMLINK_MODE: &str = "120000";

/// The message of the failure to read or resolve a path that is not, or no longer, conflicted.
pub(crate) const NO_LONGER_CONFLICTED: &str = "That file is no longer conflicted. Refresh Local Changes.";
const UNREADABLE_WORKING_FILE: &str = "The conflicted worktree file could not be read.";
const SOURCE_TOO_LARGE: &str = "Use an external tool for conflict sources larger than 8 MiB.";
const NOT_INITIALIZED: &str = "Initialize this submodule before selecting its checked-out commit.";
const MARKERS_REMAIN: &str = "Resolve every conflict marker before staging this file.";
const NO_WORKING_FILE: &str = "Choose a source version or deletion for this unavailable worktree result.";
const WORKING_FILE_UNCHECKED: &str =
    "The working file is larger than 256 MiB, too large to look for conflict markers in it. Check it and stage it with git add.";
const BINARY_CONTENT: &str = "Binary content is not editable in the built-in conflict helper.";
const NOT_UTF8_CONTENT: &str = "This text is not UTF-8, so it is not editable in the built-in conflict helper.";
/// Why a merge tool cannot be given the file.
pub(crate) const TOOL_BINARY: &str =
    "This file is binary, so a merge tool cannot merge it. Choose one of its versions.";
const TOOL_SUBMODULE: &str =
    "A submodule is a commit and not a file, so a merge tool cannot merge it. Choose one of its commits.";
const TOOL_LINK: &str =
    "This is a symbolic link and not a file, so a merge tool cannot merge it. Choose one of its versions.";
const TOOL_NO_WORKING_FILE: &str =
    "There is no working file a merge tool could save to. Choose one of the versions first.";
const TOOL_UNREADABLE: &str = "One of the versions could not be read, so a merge tool cannot be given it.";
pub(crate) const TOOL_TOO_LARGE: &str = "Merge tools are given files of up to 64 MiB, and this one is larger.";

/// `repositoryConflictContentSchema.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryConflictContentState {
    Text,
    Binary,
    TooLarge,
    Unavailable,
}

impl RepositoryConflictContentState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Binary => "binary",
            Self::TooLarge => "too-large",
            Self::Unavailable => "unavailable",
        }
    }
}

/// `repositoryConflictContentSchema`: a bounded view of one side of a conflict. `content` is empty
/// unless the state is `Text`, and then it is exactly the bytes of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictContent {
    pub state: RepositoryConflictContentState,
    pub content: String,
    pub byte_length: Option<u64>,
    pub message: Option<String>,
}

/// `repositoryConflictStageSchema`: both fields are `None` when the conflict has no such stage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictStage {
    pub mode: Option<String>,
    pub object_id: Option<String>,
}

/// The three index stages of a conflicted path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryConflictStages {
    pub base: RepositoryConflictStage,
    pub ours: RepositoryConflictStage,
    pub theirs: RepositoryConflictStage,
}

/// `repositoryConflictRegionSchema`: lines `start_line..end_line` (from 0), markers included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictRegion {
    pub id: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub base: Option<String>,
    pub ours: String,
    pub theirs: String,
}

/// `repositoryConflictKindSchema`: how the conflict can be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryConflictKind {
    /// Every side that exists, and the working file, is text within the limit.
    Text,
    Binary,
    Submodule,
    /// Symbolic links, oversized sides, and a missing or unreadable working file.
    Unsupported,
}

/// `repositoryConflictFileSchema.shape`: what the two sides did to the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryConflictShape {
    BothModified,
    AddAdd,
    DeleteModify,
    BothDeleted,
    Rename,
    Symlink,
    Submodule,
}

/// `repositoryConflictFileSummarySchema`. Only the selected file is read, so for the others `kind`
/// is judged by the index modes alone and `unresolved_regions` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictFileSummary {
    pub path: String,
    pub previous_path: Option<String>,
    pub kind: RepositoryConflictKind,
    pub unresolved_regions: Option<u32>,
}

/// `repositoryConflictRefusalsSchema`: why a choice is not possible for the file as it is. A choice
/// without an entry can be made, and a merge tool can be given the file when `tool` has none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryConflictRefusals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ours: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theirs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

/// `repositoryConflictFileSchema`: everything about the selected conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictFile {
    pub path: String,
    /// The path both sides renamed, when this entry is one half of a rename/rename conflict.
    pub previous_path: Option<String>,
    pub kind: RepositoryConflictKind,
    pub unresolved_regions: Option<u32>,
    /// The commit checked out in a conflicted submodule.
    pub working_commit_id: Option<String>,
    pub shape: RepositoryConflictShape,
    pub stages: RepositoryConflictStages,
    pub base: RepositoryConflictContent,
    pub ours: RepositoryConflictContent,
    pub theirs: RepositoryConflictContent,
    /// The file in the working tree, with Git's markers or the user's edits.
    pub result: RepositoryConflictContent,
    pub regions: Vec<RepositoryConflictRegion>,
    /// `None` when every choice is possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusals: Option<RepositoryConflictRefusals>,
}

/// `repositoryConflictStateSchema`: the response of `repository:get-conflicts` and
/// `repository:resolve-conflict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryConflictState {
    pub repository_id: String,
    pub operation: RepositoryConflictOperation,
    pub operation_label: String,
    pub ours_label: String,
    pub theirs_label: String,
    /// The first 1,000 files; `conflicted_count` counts all of them.
    pub files: Vec<RepositoryConflictFileSummary>,
    pub selected: Option<RepositoryConflictFile>,
    pub conflicted_count: u32,
    /// The guard [`resolve_conflict`] compares: 64 lower-case hexadecimal digits.
    pub snapshot: String,
}

/// `repositoryConflictRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryConflictRequest {
    pub id: String,
    /// The file to read; the first conflicted one when absent.
    #[serde(default, deserialize_with = "strict::optional")]
    pub path: Option<String>,
}

impl Validate for RepositoryConflictRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.path.as_deref().is_none_or(is_revision_path), "conflict path")
    }
}

/// A resolution that is not a hand-edited text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryConflictChoice {
    /// Stage 2 as it is, or deletion when the current side deleted the file.
    Ours,
    /// Stage 3 as it is, or deletion when the incoming side deleted the file.
    Theirs,
    Delete,
    /// The working file (or the submodule's checked-out commit) as it is.
    Working,
}

/// What a conflicted path becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryConflictResolution {
    /// The complete text of the file.
    Content(String),
    Choice(RepositoryConflictChoice),
}

/// `repositoryResolveConflictRequestSchema`: `{ id, path, snapshot }` with exactly one of `content`
/// and `choice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryResolveConflictRequest {
    pub id: String,
    pub path: String,
    /// [`RepositoryConflictState::snapshot`] of the state the resolution was made from.
    pub snapshot: String,
    pub resolution: RepositoryConflictResolution,
}

impl<'de> Deserialize<'de> for RepositoryResolveConflictRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            id: String,
            path: String,
            snapshot: String,
            #[serde(default, deserialize_with = "strict::optional")]
            content: Option<String>,
            #[serde(default, deserialize_with = "strict::optional")]
            choice: Option<RepositoryConflictChoice>,
        }

        let fields = Fields::deserialize(deserializer)?;
        let resolution = match (fields.content, fields.choice) {
            (Some(content), None) => RepositoryConflictResolution::Content(content),
            (None, Some(choice)) => RepositoryConflictResolution::Choice(choice),
            _ => {
                return Err(serde::de::Error::custom(
                    "exactly one of `content` and `choice` is required",
                ))
            }
        };
        Ok(Self {
            id: fields.id,
            path: fields.path,
            snapshot: fields.snapshot,
            resolution,
        })
    }
}

impl Validate for RepositoryResolveConflictRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(!self.path.is_empty() && is_revision_path(&self.path), "conflict path")?;
        check(is_snapshot(&self.snapshot), "conflict snapshot")?;
        if let RepositoryConflictResolution::Content(content) = &self.resolution {
            max_len(content, CONTENT_LIMIT, "conflict content length")?;
            check(!content.contains('\0'), "conflict content with a NUL byte")?;
        }
        Ok(())
    }
}

/// The conflict differs from the one the resolution was made for. The facade recognises it with
/// [`Error::downcast_ref`] and answers `STALE_SNAPSHOT` with the same message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The conflict changed after it was read. Refresh the resolver and try again.")]
pub struct StaleConflictSnapshotError;

impl From<StaleConflictSnapshotError> for Error {
    fn from(error: StaleConflictSnapshotError) -> Self {
        Error::other(error)
    }
}

/// The worktree whose conflicts are read or resolved.
#[derive(Debug, Clone, Copy)]
pub struct ConflictContext<'a> {
    /// Echoed in the state; the session ID of the repository.
    pub repository_id: &'a str,
    /// The root of the working tree, absolute and canonical.
    pub cwd: &'a Path,
    /// The worktree's own Git directory.
    pub git_dir: &'a Path,
}

struct RawStage {
    stage: u8,
    mode: String,
    object_id: String,
}

/// Why a path cannot be addressed. Paths travel as text of bounded length, to the renderer and to
/// Git, so such a file has only an approximate name here, and that may be the name of another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unaddressable {
    NotUtf8,
    TooLong,
    /// Absolute, or with empty, `.` or `..` segments. Git creates no such entry.
    NotNormalized,
}

impl Unaddressable {
    fn message(self) -> &'static str {
        match self {
            Self::NotUtf8 => {
                "This file's name is not valid UTF-8, so it cannot be resolved here. Resolve it with Git itself."
            }
            Self::TooLong => "This file's name is too long to be resolved here. Resolve it with Git itself.",
            Self::NotNormalized => {
                "This file's path is not valid, so it cannot be resolved here. Resolve it with Git itself."
            }
        }
    }
}

/// Why the selected file is listed but cannot be resolved here.
#[derive(Debug)]
enum Obstacle {
    Name(Unaddressable),
    /// The place in the working tree is unsafe or unreadable, with the message of the check.
    Location(String),
}

impl Obstacle {
    fn message(&self) -> &str {
        match self {
            Self::Name(reason) => reason.message(),
            Self::Location(message) => message,
        }
    }
}

/// One unmerged path with its one to three stages, in the order Git lists them.
struct ConflictGroup {
    /// The exact path, or what is shown for it when `unaddressable` is set: then nothing may be
    /// read or written under this name.
    path: String,
    unaddressable: Option<Unaddressable>,
    /// The path as Git printed it.
    raw_path: Vec<u8>,
    stages: Vec<RawStage>,
}

impl ConflictGroup {
    fn new(raw_path: &[u8]) -> Self {
        let mut path = String::from_utf8_lossy(raw_path).into_owned();
        let mut unaddressable = std::str::from_utf8(raw_path).is_err().then_some(Unaddressable::NotUtf8);
        if !is_safe_conflict_path(&path) {
            // The response carries normalized paths only.
            let segments: Vec<&str> = path
                .split('/')
                .map(|segment| match segment {
                    "" | "." | ".." => "\u{fffd}",
                    segment => segment,
                })
                .collect();
            path = segments.join("/");
            unaddressable = unaddressable.or(Some(Unaddressable::NotNormalized));
        }
        if utf16_len(&path) > PATH_LIMIT {
            path = truncate_utf16(&path, PATH_LIMIT).to_owned();
            // The cut can leave a separator or a dot segment at the end.
            while !is_revision_path(&path) {
                path.pop();
            }
            unaddressable = unaddressable.or(Some(Unaddressable::TooLong));
        }
        Self {
            path,
            unaddressable,
            raw_path: raw_path.to_owned(),
            stages: Vec::with_capacity(3),
        }
    }

    fn stage(&self, number: u8) -> Option<&RawStage> {
        self.stages.iter().find(|stage| stage.stage == number)
    }

    fn has(&self, number: u8) -> bool {
        self.stage(number).is_some()
    }

    fn has_mode(&self, mode: &str) -> bool {
        self.stages.iter().any(|stage| stage.mode == mode)
    }
}

struct SafeWorkingFile {
    bytes: Vec<u8>,
    mode: u32,
}

/// Reads Git's unmerged index stages and the selected worktree result.
///
/// `path` selects the file to read completely; `None` selects the first one that can be resolved
/// here (or the first one, when none can), and an empty path none. A file whose name is not valid
/// UTF-8 is listed with replacement characters and without its working file; when another conflicted
/// file really has that name, `path` means the other one. A file whose location is unsafe or cannot
/// be read is described by its stages, with an unavailable working file that says why.
///
/// Fails with [`ConflictRequestError`] when the path is not (or no longer) conflicted; any other
/// error is a failure of Git or of the file system.
pub async fn read_conflict_state(
    runner: &dyn GitRun,
    context: &ConflictContext<'_>,
    path: Option<&str>,
) -> Result<RepositoryConflictState> {
    Ok(read_state(runner, context, path).await?.0)
}

/// The state, and why its selected file cannot be resolved here, if so.
async fn read_state(
    runner: &dyn GitRun,
    context: &ConflictContext<'_>,
    path: Option<&str>,
) -> Result<(RepositoryConflictState, Option<Obstacle>)> {
    if !is_repository_id(context.repository_id) {
        return Err(Error::internal("The conflict state names an invalid repository."));
    }
    let groups = read_unmerged_groups(runner, context.cwd).await?;
    let operation = read_operation_info(runner, context.cwd, context.git_dir).await?;
    let group = match path {
        Some("") => None,
        Some(path) => Some(
            find_addressable(&groups, path)
                .or_else(|| groups.iter().find(|group| group.path == path))
                .ok_or_else(|| ConflictRequestError::new(NO_LONGER_CONFLICTED))?,
        ),
        None => groups.first(),
    };
    let mut inspected = match group {
        Some(group) => Some((group, inspect_location(context.cwd, group).await)),
        None => None,
    };
    if path.is_none() && matches!(inspected, Some((_, Err(_)))) {
        for group in groups.iter().take(FILE_LIMIT).skip(1) {
            let location = inspect_location(context.cwd, group).await;
            if location.is_ok() {
                inspected = Some((group, location));
                break;
            }
        }
    }
    let group = inspected.as_ref().map(|(group, _)| *group);
    let selected_path = path.or_else(|| group.map(|group| group.path.as_str()));

    let selected = match &inspected {
        Some((group, location)) => {
            let mut file = read_conflict_file(runner, context.cwd, group, location.as_ref().err()).await?;
            if let Some(origin) = rename_origin(&groups, group) {
                file.shape = RepositoryConflictShape::Rename;
                file.previous_path = Some(origin.to_owned());
            }
            file.refusals = choice_refusals(context.cwd, &file, location.as_ref().err()).await;
            Some(file)
        }
        None => None,
    };
    let files = groups
        .iter()
        .take(FILE_LIMIT)
        .map(|entry| {
            match selected
                .as_ref()
                .filter(|_| group.is_some_and(|group| std::ptr::eq(group, entry)))
            {
                Some(file) => RepositoryConflictFileSummary {
                    path: entry.path.clone(),
                    previous_path: file.previous_path.clone(),
                    kind: file.kind,
                    unresolved_regions: file.unresolved_regions,
                },
                None => RepositoryConflictFileSummary {
                    path: entry.path.clone(),
                    previous_path: None,
                    kind: classify_stage_kind(entry).unwrap_or(RepositoryConflictKind::Text),
                    unresolved_regions: None,
                },
            }
        })
        .collect();

    let head_args = git_args!["rev-parse", "--verify", "HEAD"];
    let metadata = [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge/onto",
        "sequencer/head",
    ];
    let (head, metadata) = tokio::try_join!(optional_trimmed_output(runner, context.cwd, &head_args), async {
        let anchors = metadata.iter().map(|name| operation_anchor(context.git_dir, name));
        Ok(futures::future::join_all(anchors).await)
    },)?;
    let anchors: Vec<Option<String>> = std::iter::once(head).chain(metadata).collect();
    let anchors = serde_json::to_string(&anchors)?;
    let location = inspected.map(|(_, location)| location);
    let working_state = match (&selected, &location) {
        (Some(file), Some(location)) => {
            let fingerprint = location.as_deref().unwrap_or("unavailable");
            let commit = file.working_commit_id.as_deref().unwrap_or_default();
            format!("{fingerprint}:{commit}:{anchors}")
        }
        _ => anchors,
    };
    let snapshot = conflict_snapshot(
        &operation,
        &groups,
        selected_path,
        selected.as_ref().map(|file| &file.result),
        &working_state,
    )?;
    let state = RepositoryConflictState {
        repository_id: context.repository_id.to_owned(),
        operation: operation.operation,
        operation_label: operation.operation_label,
        ours_label: operation.ours_label,
        theirs_label: operation.theirs_label,
        files,
        selected,
        conflicted_count: u32::try_from(groups.len()).unwrap_or(COUNT_LIMIT).min(COUNT_LIMIT),
        snapshot,
    };
    Ok((state, location.and_then(Result::err)))
}

/// What the snapshot takes from one file about the operation. A file that cannot be read safely is
/// represented by its metadata: it must stay the same, but does not hide the conflicts.
async fn operation_anchor(git_dir: &Path, name: &str) -> Option<String> {
    match git_dir_text(git_dir, name).await {
        Ok(text) => text,
        Err(_) => Some(match tokio::fs::symlink_metadata(git_dir.join(name)).await {
            Ok(details) => format!(
                "unreadable:{}:{}:{}",
                file_mode(&details),
                details.len(),
                file_times(&details)
            ),
            Err(_) => String::from("unreadable"),
        }),
    }
}

/// Which choices [`resolve_conflict`] refuses for the file as it is, and whether a merge tool can be
/// given it, so that what is refused is not offered. It is checked again: the file can change until then.
async fn choice_refusals(
    cwd: &Path,
    file: &RepositoryConflictFile,
    obstacle: Option<&Obstacle>,
) -> Option<RepositoryConflictRefusals> {
    let refusals = if let Some(obstacle) = obstacle {
        let message = Some(obstacle.message().to_owned());
        RepositoryConflictRefusals {
            ours: message.clone(),
            theirs: message.clone(),
            delete: message.clone(),
            working: message.clone(),
            tool: message,
        }
    } else {
        let details = match checked_worktree_path(cwd, &file.path, false).await {
            Ok(target) => entry_details(&target).await.unwrap_or(None),
            Err(_) => None,
        };
        let refusal = |stage: Option<&RepositoryConflictStage>, content: Option<&RepositoryConflictContent>| {
            let length = content.and_then(|content| content.byte_length);
            replacement_refusal(file, chosen_object(stage), length, details.as_ref()).map(str::to_owned)
        };
        RepositoryConflictRefusals {
            ours: refusal(Some(&file.stages.ours), Some(&file.ours)),
            theirs: refusal(Some(&file.stages.theirs), Some(&file.theirs)),
            delete: refusal(None, None),
            working: working_refusal(cwd, file).await.map(str::to_owned),
            tool: tool_refusal(file).map(str::to_owned),
        }
    };
    (refusals != RepositoryConflictRefusals::default()).then_some(refusals)
}

/// The mode and ID of what a choice puts at the path; `None` when it deletes the path.
fn chosen_object(stage: Option<&RepositoryConflictStage>) -> Option<(&str, &str)> {
    stage.and_then(|stage| stage.mode.as_deref().zip(stage.object_id.as_deref()))
}

/// Why the entry at the path cannot be replaced by the chosen side, or removed when that is `None`.
fn replacement_refusal(
    file: &RepositoryConflictFile,
    source: Option<(&str, &str)>,
    source_length: Option<u64>,
    details: Option<&Metadata>,
) -> Option<&'static str> {
    if matches!(source, Some((GITLINK_MODE, _))) {
        return None;
    }
    if let Some(details) = details {
        if details.is_dir() {
            return (file.kind != RepositoryConflictKind::Submodule || source.is_some())
                .then_some("A directory occupies this path. Move its contents before resolving this entry.");
        }
        if !details.is_file() && !details.is_symlink() {
            return Some("This worktree entry cannot be replaced safely.");
        }
        if details.len() > READ_OUTPUT_LIMIT as u64 {
            return Some("Use an external tool for worktree conflict files larger than 8 MiB.");
        }
    }
    let (mode, _) = source?;
    if !["100644", "100755", SYMLINK_MODE].contains(&mode) {
        return Some("This index mode cannot be selected as a file.");
    }
    source_length
        .is_some_and(|length| length > READ_OUTPUT_LIMIT as u64)
        .then_some(SOURCE_TOO_LARGE)
}

/// Why the working file, or the commit checked out in a submodule, cannot be taken as it is.
async fn working_refusal(cwd: &Path, file: &RepositoryConflictFile) -> Option<&'static str> {
    if file.kind == RepositoryConflictKind::Submodule {
        return file.working_commit_id.is_none().then_some(NOT_INITIALIZED);
    }
    match file.result.state {
        RepositoryConflictContentState::Text => has_conflict_markers(&file.result.content).then_some(MARKERS_REMAIN),
        RepositoryConflictContentState::Unavailable => Some(NO_WORKING_FILE),
        // The editor does not show it, but Git may have put conflict regions into it all the same.
        RepositoryConflictContentState::Binary | RepositoryConflictContentState::TooLarge => {
            if file.result.byte_length.is_some_and(|length| length > FINGERPRINT_LIMIT) {
                return Some(WORKING_FILE_UNCHECKED);
            }
            let Ok(target) = checked_worktree_path(cwd, &file.path, false).await else {
                return Some(NO_WORKING_FILE);
            };
            match blocking(move || holds_conflict_region(&target)).await {
                Ok(true) => Some(MARKERS_REMAIN),
                Ok(false) => None,
                Err(_) => Some(NO_WORKING_FILE),
            }
        }
    }
}

/// Whether a text of any encoding and size holds a complete conflict region. Git writes none into a
/// binary file.
fn holds_conflict_region(path: &Path) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let mut file = BufReader::with_capacity(64 * 1024, std::fs::File::open(path)?);
    if is_binary(file.fill_buf()?) {
        return Ok(false);
    }
    // Regions are told by their marker lines alone, so the text between them is not kept.
    let mut markers = String::new();
    let mut line = Vec::new();
    while file.read_until(b'\n', &mut line)? > 0 {
        if [b"<<<<<<<", b"|||||||", b"=======", b">>>>>>>"]
            .iter()
            .any(|marker| line.starts_with(*marker))
        {
            markers.push_str(&String::from_utf8_lossy(&line));
        }
        line.clear();
    }
    Ok(!conflict_text_regions(&markers).is_empty())
}

/// Why a merge tool cannot be given the file. It gets files and not text, so neither the encoding nor
/// the limits of the editor matter to it.
fn tool_refusal(file: &RepositoryConflictFile) -> Option<&'static str> {
    if file.kind == RepositoryConflictKind::Submodule {
        return Some(TOOL_SUBMODULE);
    }
    if file.shape == RepositoryConflictShape::Symlink {
        return Some(TOOL_LINK);
    }
    if file.result.state == RepositoryConflictContentState::Unavailable {
        return Some(TOOL_NO_WORKING_FILE);
    }
    let versions = [
        (&file.stages.base, &file.base),
        (&file.stages.ours, &file.ours),
        (&file.stages.theirs, &file.theirs),
    ];
    let mut contents = vec![&file.result];
    contents.extend(
        versions
            .iter()
            .filter(|(stage, _)| stage.object_id.is_some())
            .map(|(_, content)| *content),
    );
    let any = |is: &dyn Fn(&RepositoryConflictContent) -> bool| contents.iter().any(|content| is(content));
    if any(&|content| content.message.as_deref() == Some(BINARY_CONTENT)) {
        Some(TOOL_BINARY)
    } else if any(&|content| content.state == RepositoryConflictContentState::Unavailable) {
        Some(TOOL_UNREADABLE)
    } else if any(&|content| content.byte_length.is_some_and(|length| length > TOOL_LIMIT)) {
        Some(TOOL_TOO_LARGE)
    } else {
        None
    }
}

/// Git's rule: a NUL byte near the beginning.
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_PROBE).any(|byte| *byte == 0)
}

/// The fingerprint of the working file, or why it must be left alone.
async fn inspect_location(cwd: &Path, group: &ConflictGroup) -> Result<String, Obstacle> {
    if let Some(reason) = group.unaddressable {
        return Err(Obstacle::Name(reason));
    }
    working_fingerprint(cwd, &group.path).await.map_err(|error| {
        Obstacle::Location(match error.downcast_ref::<ConflictRequestError>() {
            Some(refused) => refused.message.clone(),
            None => String::from(UNREADABLE_WORKING_FILE),
        })
    })
}

/// The unmerged entry with exactly this path.
fn find_addressable<'a>(groups: &'a [ConflictGroup], path: &str) -> Option<&'a ConflictGroup> {
    groups
        .iter()
        .find(|group| group.unaddressable.is_none() && group.path == path)
}

/// The path a rename/rename entry came from. Git leaves the old path unmerged with only a base
/// stage, and each new path with the same blob as its only side.
fn rename_origin<'a>(groups: &'a [ConflictGroup], group: &ConflictGroup) -> Option<&'a str> {
    if group.has(1) {
        return None;
    }
    let mut origins = groups.iter().filter(|candidate| {
        !std::ptr::eq(*candidate, group)
            && candidate.stage(1).is_some_and(|base| {
                [group.stage(2), group.stage(3)]
                    .into_iter()
                    .flatten()
                    .any(|side| side.object_id == base.object_id)
            })
    });
    let origin = origins.next()?;
    origins.next().is_none().then_some(origin.path.as_str())
}

/// Puts one resolution into the working tree and the index, guarded by the state the resolver
/// showed, and returns the state that follows, with the next conflicted file selected.
///
/// Resolving the last conflict of a stash application removes its journal, unless the application
/// followed a checkout: Recovery still offers the way back then.
///
/// Fails with [`StaleConflictSnapshotError`] when anything the snapshot covers has changed, with
/// [`ConflictRequestError`] when the resolution is not possible (always for a file whose name is
/// not valid UTF-8 or whose location is unsafe), and with a cancelled
/// [`GitError`] through `cancel`. Stop it only through `cancel`: dropping the future between the
/// two writes would leave the working file without its index entry.
///
/// Once the resolution is staged the call succeeds. Should the conflicts not be readable then, the
/// returned state is the previous one without the resolved file and with nothing selected.
pub async fn resolve_conflict(
    runner: &dyn GitRun,
    context: &ConflictContext<'_>,
    request: &RepositoryResolveConflictRequest,
    cancel: Option<CancellationToken>,
) -> Result<RepositoryConflictState> {
    let (before, obstacle) = read_state(runner, context, Some(&request.path)).await?;
    if let Some(Obstacle::Location(message)) = obstacle {
        return Err(ConflictRequestError::new(message).into());
    }
    if before.snapshot != request.snapshot {
        return Err(StaleConflictSnapshotError.into());
    }
    if let Some(obstacle) = obstacle {
        return Err(ConflictRequestError::new(obstacle.message()).into());
    }
    check_cancelled(cancel.as_ref())?;
    let Some(selected) = &before.selected else {
        return Err(ConflictRequestError::new(NO_LONGER_CONFLICTED).into());
    };
    match &request.resolution {
        RepositoryConflictResolution::Choice(choice) => {
            resolve_choice(runner, context.cwd, selected, *choice, cancel).await?;
        }
        RepositoryConflictResolution::Content(content) => {
            resolve_content(runner, context.cwd, selected, content, cancel).await?;
        }
    }
    Ok(after_resolution(runner, context, before).await)
}

/// The state that follows a staged resolution. Nothing that goes wrong here may look like a failed
/// resolution, so nothing here is an error.
async fn after_resolution(
    runner: &dyn GitRun,
    context: &ConflictContext<'_>,
    before: RepositoryConflictState,
) -> RepositoryConflictState {
    let Ok(state) = read_conflict_state(runner, context, None).await else {
        return without_selected(before);
    };
    if state.conflicted_count == 0 && state.operation == RepositoryConflictOperation::Stash {
        // A journal that cannot be read or removed stays, and Recovery offers to finish it.
        let application = read_stash_application(context.git_dir).await;
        if application
            .is_ok_and(|application| application.is_none_or(|application| application.checkout_from.is_none()))
        {
            let _ = finish_stash_application(context.git_dir).await;
        }
    }
    state
}

/// The state once its selected file is resolved, without reading anything. The snapshot is the old
/// one, which no longer matches anything.
fn without_selected(mut state: RepositoryConflictState) -> RepositoryConflictState {
    // Only the selected entry has a region count.
    state.files.retain(|file| file.unresolved_regions.is_none());
    state.selected = None;
    state.conflicted_count = state.conflicted_count.saturating_sub(1);
    state
}

/// Writes a hand-edited text and stages it.
async fn resolve_content(
    runner: &dyn GitRun,
    cwd: &Path,
    file: &RepositoryConflictFile,
    content: &str,
    cancel: Option<CancellationToken>,
) -> Result<()> {
    if file.kind != RepositoryConflictKind::Text || file.result.state != RepositoryConflictContentState::Text {
        return Err(ConflictRequestError::new(
            "This conflict is not a bounded text file. Resolve it with an external tool, then stage it in Local Changes.",
        )
        .into());
    }
    if has_conflict_markers(content) {
        return Err(ConflictRequestError::new(MARKERS_REMAIN).into());
    }
    let bytes = content.as_bytes();
    if bytes.len() > CONTENT_LIMIT {
        return Err(
            ConflictRequestError::new("The resolved file is too large for the built-in conflict helper.").into(),
        );
    }

    let target = checked_worktree_path(cwd, &file.path, false).await?;
    let Some(original) = read_safe_working_file(&target).await? else {
        return Err(ConflictRequestError::new("The conflicted worktree file is no longer available.").into());
    };
    if String::from_utf8_lossy(&original.bytes) != file.result.content {
        return Err(StaleConflictSnapshotError.into());
    }
    let written = async {
        replace_working_file(&target, bytes, original.mode).await?;
        runner
            .run(&git_args!["add", "--", file.path.as_str()], write_options(cwd, cancel))
            .await
    }
    .await;
    let Err(error) = written else {
        return Ok(());
    };
    // A stopped process may have committed the index already. Never put markers back into a
    // resolved file, or overwrite an external edit made while a filter was running.
    if still_unmerged(runner, cwd, &file.path).await? {
        let current = read_safe_working_file(&target).await?;
        if current.is_some_and(|current| current.bytes == bytes) {
            replace_working_file(&target, &original.bytes, original.mode).await?;
        }
    }
    if error.is_git_command() {
        return Err(ConflictRequestError::new(
            "Git could not stage the resolved conflict. Review the file and try again.",
        )
        .into());
    }
    Err(error)
}

/// What occupied the path before a whole-side choice, so that it can be put back.
enum Occupant {
    Nothing,
    File(SafeWorkingFile),
    /// A symbolic link and its target, unresolved.
    Link(PathBuf),
}

/// What a whole-side choice has done to the path so far.
enum Written {
    Nothing,
    Removed,
    File,
    Link(PathBuf),
}

/// Whole-side choices are explicit, including binary, gitlink and deletion cases with no text
/// markers.
async fn resolve_choice(
    runner: &dyn GitRun,
    cwd: &Path,
    file: &RepositoryConflictFile,
    choice: RepositoryConflictChoice,
    cancel: Option<CancellationToken>,
) -> Result<()> {
    let target = checked_worktree_path(cwd, &file.path, false).await?;
    let path = file.path.as_str();
    let options = || write_options(cwd, cancel.clone());
    let stage = match choice {
        RepositoryConflictChoice::Working => {
            return resolve_with_working_state(runner, cwd, file, &target, cancel).await;
        }
        RepositoryConflictChoice::Ours => Some(&file.stages.ours),
        RepositoryConflictChoice::Theirs => Some(&file.stages.theirs),
        RepositoryConflictChoice::Delete => None,
    };
    // `None` deletes the path: chosen explicitly, or because the chosen side did.
    let source = chosen_object(stage);
    if let Some((GITLINK_MODE, object_id)) = source {
        // Selecting a gitlink never checks out or modifies the child repository.
        return stage_object(runner, cwd, path, GITLINK_MODE, object_id, cancel).await;
    }

    let details = entry_details(&target).await?;
    if let Some(refusal) = replacement_refusal(file, source, None, details.as_ref()) {
        return Err(ConflictRequestError::new(refusal).into());
    }
    if details.as_ref().is_some_and(Metadata::is_dir) {
        // Only the entry of a submodule goes; its directory stays.
        runner
            .run(&git_args!["update-index", "--force-remove", "--", path], options())
            .await?;
        return Ok(());
    }
    let occupant = match &details {
        None => Occupant::Nothing,
        Some(details) if details.is_file() => Occupant::File(SafeWorkingFile {
            bytes: tokio::fs::read(&target).await?,
            mode: file_mode(details) & 0o777,
        }),
        Some(_) => Occupant::Link(tokio::fs::read_link(&target).await?),
    };

    let mut native_symlink = matches!(source, Some((SYMLINK_MODE, _)));
    if native_symlink {
        let configured = runner
            .run(&git_args!["config", "--type=bool", "--get", "core.symlinks"], options())
            .await;
        match configured {
            Ok(value) => native_symlink = value.text().trim() != "false",
            // An unset value uses Git's default (true); other failures must precede worktree writes.
            Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => {}
            Err(error) => return Err(error),
        }
    }
    let mut bytes = Vec::new();
    if let Some((_, object_id)) = source {
        let size = runner
            .run(&git_args!["cat-file", "-s", object_id], options())
            .await?
            .text();
        if parse_byte_length(&size).is_none_or(|size| size > READ_OUTPUT_LIMIT as u64) {
            return Err(ConflictRequestError::new(SOURCE_TOO_LARGE).into());
        }
        bytes = runner
            .run(
                &git_args!["cat-file", "blob", object_id],
                options().max_output_bytes(READ_OUTPUT_LIMIT),
            )
            .await?
            .stdout;
    }
    check_cancelled(cancel.as_ref())?;
    if source.is_some() {
        checked_worktree_path(cwd, path, true).await?;
    }

    let mut written = Written::Nothing;
    let staged = async {
        let Some((mode, object_id)) = source else {
            if details.is_some() {
                tokio::fs::remove_file(&target).await?;
                written = Written::Removed;
            }
            runner
                .run(&git_args!["update-index", "--force-remove", "--", path], options())
                .await?;
            return Ok(());
        };
        if native_symlink {
            if details.is_some() {
                tokio::fs::remove_file(&target).await?;
                written = Written::Removed;
            }
            let link = link_target(&bytes);
            create_symlink(&link, &target).await?;
            written = Written::Link(link);
        } else {
            replace_working_file(&target, &bytes, if mode == "100755" { 0o755 } else { 0o644 }).await?;
            written = Written::File;
        }
        stage_object(runner, cwd, path, mode, object_id, cancel.clone()).await
    }
    .await;
    let Err(error) = staged else {
        return Ok(());
    };
    // As for an edited text: a resolved file stays, and so does an edit made meanwhile.
    if !still_unmerged(runner, cwd, path).await? || !is_as_written(&target, &written, &bytes).await? {
        return Err(error);
    }
    match occupant {
        Occupant::File(original) => replace_working_file(&target, &original.bytes, original.mode).await?,
        Occupant::Link(link) => {
            let _ = tokio::fs::remove_file(&target).await;
            create_symlink(&link, &target).await?;
        }
        Occupant::Nothing => {
            let _ = tokio::fs::remove_file(&target).await;
        }
    }
    Err(error)
}

/// Whether the path still holds what the resolution put there, so that putting the previous entry
/// back loses nobody's work. False when the resolution never changed it.
async fn is_as_written(target: &Path, written: &Written, bytes: &[u8]) -> Result<bool> {
    Ok(match written {
        Written::Nothing => false,
        Written::Removed => entry_details(target).await?.is_none(),
        Written::File => read_safe_working_file(target)
            .await?
            .is_some_and(|current| current.bytes == bytes),
        Written::Link(link) => {
            entry_details(target).await?.is_some_and(|details| details.is_symlink())
                && link_bytes(&tokio::fs::read_link(target).await?) == link_bytes(link)
        }
    })
}

/// Accepts the working file, or the commit checked out in a submodule, as the resolution.
async fn resolve_with_working_state(
    runner: &dyn GitRun,
    cwd: &Path,
    file: &RepositoryConflictFile,
    target: &Path,
    cancel: Option<CancellationToken>,
) -> Result<()> {
    if file.kind != RepositoryConflictKind::Submodule {
        if let Some(refusal) = working_refusal(cwd, file).await {
            return Err(ConflictRequestError::new(refusal).into());
        }
        runner
            .run(&git_args!["add", "--", file.path.as_str()], write_options(cwd, cancel))
            .await?;
        return Ok(());
    }
    let options = || write_options(target, cancel.clone());
    let root = runner
        .run(&git_args!["rev-parse", "--show-toplevel"], options())
        .await?
        .text();
    if normalize(Path::new(root.trim())) != target {
        return Err(ConflictRequestError::new(NOT_INITIALIZED).into());
    }
    let commit = runner
        .run(&git_args!["rev-parse", "--verify", "HEAD^{commit}"], options())
        .await?
        .text();
    let commit = commit.trim();
    if !is_object_id(commit) {
        return Err(ConflictRequestError::new("The submodule has no checked-out commit.").into());
    }
    if file.working_commit_id.as_deref() != Some(commit) {
        return Err(StaleConflictSnapshotError.into());
    }
    stage_object(runner, cwd, &file.path, GITLINK_MODE, commit, cancel).await
}

fn write_options(cwd: &Path, cancel: Option<CancellationToken>) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(WRITE_TIMEOUT_MS)
        .max_output_bytes(WRITE_OUTPUT_LIMIT)
        .cancel(cancel)
}

fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(GitError::Cancelled.into());
    }
    Ok(())
}

/// Replaces the stages of the path with one entry, without going through the working tree: no
/// filter runs, and the object is exactly the chosen one.
async fn stage_object(
    runner: &dyn GitRun,
    cwd: &Path,
    path: &str,
    mode: &str,
    object_id: &str,
    cancel: Option<CancellationToken>,
) -> Result<()> {
    let options = write_options(cwd, cancel).stdin(format!("{mode} {object_id}\t{path}\0"));
    runner
        .run(&git_args!["update-index", "-z", "--index-info"], options)
        .await?;
    Ok(())
}

async fn still_unmerged(runner: &dyn GitRun, cwd: &Path, path: &str) -> Result<bool> {
    let groups = read_unmerged_groups(runner, cwd).await?;
    Ok(find_addressable(&groups, path).is_some())
}

async fn read_unmerged_groups(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<ConflictGroup>> {
    let options = RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(LIST_OUTPUT_LIMIT);
    let result = runner
        .run(&git_args!["ls-files", "--unmerged", "-z", "--"], options)
        .await?;
    parse_unmerged_groups(&result.stdout)
}

fn parse_unmerged_groups(output: &[u8]) -> Result<Vec<ConflictGroup>> {
    let mut groups: Vec<ConflictGroup> = Vec::new();
    let mut positions = std::collections::HashMap::<&[u8], usize>::new();
    for record in output.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err(Error::internal("Git returned an invalid unmerged-file record."));
        };
        let (metadata, path) = (String::from_utf8_lossy(&record[..tab]), &record[tab + 1..]);
        let mut fields = metadata.split(' ');
        let mode = fields.next().filter(|mode| is_mode(mode));
        let object_id = fields.next().filter(|id| is_object_id(id));
        let stage = match fields.next() {
            Some("1") => Some(1),
            Some("2") => Some(2),
            Some("3") => Some(3),
            _ => None,
        };
        let (Some(mode), Some(object_id), Some(stage), false) = (mode, object_id, stage, path.is_empty()) else {
            return Err(Error::internal("Git returned invalid unmerged-file metadata."));
        };
        let position = *positions.entry(path).or_insert_with(|| {
            groups.push(ConflictGroup::new(path));
            groups.len() - 1
        });
        let group = &mut groups[position];
        if group.has(stage) {
            return Err(Error::internal("Git returned duplicate unmerged-file stages."));
        }
        group.stages.push(RawStage {
            stage,
            mode: mode.to_owned(),
            object_id: object_id.to_owned(),
        });
    }
    groups.sort_by_cached_key(|group| (group.path.to_lowercase(), group.path.clone(), group.raw_path.clone()));
    Ok(groups)
}

fn is_mode(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// A relative path without empty, `.` or `..` segments.
fn is_safe_conflict_path(path: &str) -> bool {
    !path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// Reads the stages and, unless there is an obstacle, the working file.
async fn read_conflict_file(
    runner: &dyn GitRun,
    cwd: &Path,
    group: &ConflictGroup,
    obstacle: Option<&Obstacle>,
) -> Result<RepositoryConflictFile> {
    // Stages are read by object ID, which is exact whatever the name is. The working file is not.
    let (base, ours, theirs, mut result) = tokio::try_join!(
        read_stage_content(runner, cwd, group.stage(1)),
        read_stage_content(runner, cwd, group.stage(2)),
        read_stage_content(runner, cwd, group.stage(3)),
        async {
            Ok(match obstacle {
                Some(obstacle) => unavailable(obstacle.message()),
                None => read_worktree_content(cwd, &group.path).await,
            })
        },
    )?;
    let mut kind = conflict_kind(group, [&base, &ours, &theirs], &result);
    let mut regions = Vec::new();
    if kind == RepositoryConflictKind::Text {
        regions = parse_conflict_regions(&result.content);
        if regions.iter().any(|region| region.end_line > LINE_LIMIT) {
            // The response cannot number these lines. The file is offered like any other that is
            // too large to edit here: by choosing a side.
            regions.clear();
            result = too_large(result.byte_length.unwrap_or_default());
            kind = RepositoryConflictKind::Unsupported;
        }
    }
    let stage = |number| {
        group
            .stage(number)
            .map(|stage| RepositoryConflictStage {
                mode: Some(stage.mode.clone()),
                object_id: Some(stage.object_id.clone()),
            })
            .unwrap_or_default()
    };
    Ok(RepositoryConflictFile {
        path: group.path.clone(),
        previous_path: None,
        kind,
        // At most `REGION_LIMIT`.
        unresolved_regions: Some(u32::try_from(regions.len()).unwrap_or(u32::MAX)),
        working_commit_id: if kind == RepositoryConflictKind::Submodule && obstacle.is_none() {
            working_submodule_commit(runner, cwd, &group.path).await
        } else {
            None
        },
        shape: conflict_shape(group),
        stages: RepositoryConflictStages {
            base: stage(1),
            ours: stage(2),
            theirs: stage(3),
        },
        base,
        ours,
        theirs,
        result,
        regions,
        refusals: None,
    })
}

/// The commit checked out in a conflicted submodule; `None` when it is not initialized or cannot
/// be read. Git run in an uninitialized submodule answers for the parent repository, hence the
/// comparison of the top-level directory.
async fn working_submodule_commit(runner: &dyn GitRun, cwd: &Path, path: &str) -> Option<String> {
    let target = checked_worktree_path(cwd, path, false).await.ok()?;
    if !tokio::fs::symlink_metadata(&target).await.ok()?.is_dir() {
        return None;
    }
    let options = || {
        RunOptions::new(&target)
            .timeout_ms(READ_TIMEOUT_MS)
            .max_output_bytes(32 * 1024)
    };
    let root = runner
        .run(&git_args!["rev-parse", "--show-toplevel"], options())
        .await
        .ok()?
        .text();
    if normalize(Path::new(root.trim())) != target {
        return None;
    }
    let commit = runner
        .run(&git_args!["rev-parse", "--verify", "HEAD^{commit}"], options())
        .await
        .ok()?
        .text();
    let commit = commit.trim();
    is_object_id(commit).then(|| commit.to_owned())
}

fn conflict_kind(
    group: &ConflictGroup,
    sides: [&RepositoryConflictContent; 3],
    result: &RepositoryConflictContent,
) -> RepositoryConflictKind {
    if let Some(kind) = classify_stage_kind(group) {
        return kind;
    }
    // A side without a stage (an added or deleted file) does not decide the kind.
    let states: Vec<RepositoryConflictContentState> = (1..=3)
        .zip(sides)
        .filter(|(stage, _)| group.has(*stage))
        .map(|(_, content)| content.state)
        .chain([result.state])
        .collect();
    if states.contains(&RepositoryConflictContentState::Binary) {
        RepositoryConflictKind::Binary
    } else if states
        .iter()
        .any(|state| *state != RepositoryConflictContentState::Text)
    {
        RepositoryConflictKind::Unsupported
    } else {
        RepositoryConflictKind::Text
    }
}

/// The kind the index modes decide by themselves; `None` for ordinary files.
fn classify_stage_kind(group: &ConflictGroup) -> Option<RepositoryConflictKind> {
    if group.has_mode(GITLINK_MODE) {
        Some(RepositoryConflictKind::Submodule)
    } else if group.has_mode(SYMLINK_MODE) {
        Some(RepositoryConflictKind::Unsupported)
    } else {
        None
    }
}

fn conflict_shape(group: &ConflictGroup) -> RepositoryConflictShape {
    if group.has_mode(GITLINK_MODE) {
        return RepositoryConflictShape::Submodule;
    }
    if group.has_mode(SYMLINK_MODE) {
        return RepositoryConflictShape::Symlink;
    }
    match (group.has(1), group.has(2), group.has(3)) {
        (_, false, false) => RepositoryConflictShape::BothDeleted,
        (_, false, true) | (_, true, false) => RepositoryConflictShape::DeleteModify,
        (false, true, true) => RepositoryConflictShape::AddAdd,
        (true, true, true) => RepositoryConflictShape::BothModified,
    }
}

async fn read_stage_content(
    runner: &dyn GitRun,
    cwd: &Path,
    stage: Option<&RawStage>,
) -> Result<RepositoryConflictContent> {
    let Some(stage) = stage else {
        return Ok(unavailable("This conflict has no version for this side."));
    };
    if stage.mode == GITLINK_MODE {
        return Ok(unavailable("This side is a submodule entry, not text."));
    }
    if stage.mode == SYMLINK_MODE {
        return Ok(unavailable(
            "Symbolic-link conflicts are resolved outside the built-in editor.",
        ));
    }
    match read_blob_content(runner, cwd, &stage.object_id).await {
        // Git answered, or not in time or not sensibly, about this one object.
        Err(error)
            if error.is_git_command()
                || error.is_timeout()
                || error.is_output_limit()
                || matches!(error, Error::Internal(_)) =>
        {
            Ok(unavailable("The staged conflict blob could not be read."))
        }
        content => content,
    }
}

async fn read_blob_content(runner: &dyn GitRun, cwd: &Path, object_id: &str) -> Result<RepositoryConflictContent> {
    let options = RunOptions::new(cwd).timeout_ms(READ_TIMEOUT_MS);
    let size = runner
        .run(
            &git_args!["cat-file", "-s", object_id],
            options.clone().max_output_bytes(128),
        )
        .await?
        .text();
    let byte_length =
        parse_byte_length(&size).ok_or_else(|| Error::internal("Git returned an invalid conflict blob size."))?;
    if byte_length > CONTENT_LIMIT as u64 {
        return Ok(too_large(byte_length));
    }
    let blob = runner
        .run(
            &git_args!["cat-file", "blob", object_id],
            options.max_output_bytes(CONTENT_LIMIT),
        )
        .await?;
    Ok(text_or_binary(blob.stdout, byte_length))
}

async fn read_worktree_content(cwd: &Path, path: &str) -> RepositoryConflictContent {
    let read = async {
        let target = checked_worktree_path(cwd, path, false).await?;
        if let Ok(details) = tokio::fs::symlink_metadata(&target).await {
            if details.is_file() && details.len() > CONTENT_LIMIT as u64 {
                return Ok(too_large(details.len()));
            }
        }
        Ok::<_, Error>(match read_safe_working_file(&target).await? {
            Some(file) => {
                let byte_length = file.bytes.len() as u64;
                if byte_length > CONTENT_LIMIT as u64 {
                    too_large(byte_length)
                } else {
                    text_or_binary(file.bytes, byte_length)
                }
            }
            None => unavailable("The conflicted worktree file is missing."),
        })
    };
    read.await.unwrap_or_else(|_| unavailable(UNREADABLE_WORKING_FILE))
}

/// A regular file of at most 8 MiB, with its permission bits. `None` for anything else, a symbolic
/// link included.
async fn read_safe_working_file(path: &Path) -> Result<Option<SafeWorkingFile>> {
    match entry_details(path).await? {
        Some(details) if details.is_file() && details.len() <= READ_OUTPUT_LIMIT as u64 => Ok(Some(SafeWorkingFile {
            bytes: tokio::fs::read(path).await?,
            mode: file_mode(&details) & 0o777,
        })),
        _ => Ok(None),
    }
}

/// The metadata of the entry itself, never of what a symbolic link leads to. `None` when there is
/// no entry.
async fn entry_details(path: &Path) -> Result<Option<Metadata>> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(details) => Ok(Some(details)),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The path on disk, after checking that it stays in the working tree, outside every `.git`.
fn safe_worktree_path(root: &Path, path: &str) -> Result<PathBuf> {
    if !is_safe_conflict_path(path) || path.split('/').any(|part| part.to_lowercase() == ".git") {
        return Err(ConflictRequestError::new("The conflict path is not valid.").into());
    }
    // On Windows a segment can hold a backslash or a drive, which only shows once it is joined.
    let target = normalize(&root.join(path));
    if !target.starts_with(root) {
        return Err(ConflictRequestError::new("The conflict path is outside the selected repository.").into());
    }
    Ok(target)
}

/// [`safe_worktree_path`], and every parent that exists is a real directory: writing below a
/// symbolic link would leave the working tree. With `create_parents`, missing ones are created.
async fn checked_worktree_path(cwd: &Path, path: &str, create_parents: bool) -> Result<PathBuf> {
    let root = normalize(cwd);
    let target = safe_worktree_path(&root, path)?;
    let mut parent = root;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        parent.push(part);
        if create_parents {
            match tokio::fs::create_dir(&parent).await {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error.into()),
                _ => {}
            }
        }
        if entry_details(&parent)
            .await?
            .is_some_and(|details| !details.is_dir() || details.is_symlink())
        {
            return Err(
                ConflictRequestError::new("A parent of the conflict path is no longer a regular directory.").into(),
            );
        }
    }
    Ok(target)
}

/// Resolves `.` and `..` in the text of the path, never through the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The state of the working file for the snapshot: its metadata, and the content of a file or the
/// target of a link. The change time catches an edit that keeps size and modification time.
async fn working_fingerprint(cwd: &Path, path: &str) -> Result<String> {
    let target = checked_worktree_path(cwd, path, false).await?;
    let Some(details) = entry_details(&target).await? else {
        return Ok(String::from("missing"));
    };
    blocking(move || {
        let mut hash = Sha256::new();
        hash.update(format!(
            "{}:{}:{}:",
            file_mode(&details),
            details.len(),
            file_times(&details)
        ));
        if details.is_symlink() {
            hash.update(link_bytes(&std::fs::read_link(&target)?));
        } else if details.is_file() && details.len() <= FINGERPRINT_LIMIT {
            let mut file = std::fs::File::open(&target)?;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => hash.update(&buffer[..read]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(hex::encode(hash.finalize()))
    })
    .await
}

/// Replaces the file by renaming a finished copy over it, so that no reader sees half a file and a
/// symbolic link at the path is replaced instead of followed. The copy is new (`create_new` does
/// not follow a planted link either) and removed again on failure.
async fn replace_working_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let path = path.to_owned();
    let bytes = bytes.to_owned();
    blocking(move || {
        let temporary = path.with_file_name(format!(".git-workbench-resolve-{}", uuid::Uuid::new_v4()));
        let replaced = write_new_file(&temporary, &bytes, mode).and_then(|()| std::fs::rename(&temporary, &path));
        let _ = std::fs::remove_file(&temporary);
        replaced
    })
    .await
}

/// Creates the file with exactly `mode`, whatever the umask of the process is.
fn write_new_file(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    set_mode(&file, mode)?;
    file.write_all(bytes)?;
    // Windows has only the read-only attribute to keep.
    #[cfg(not(unix))]
    if mode & 0o200 == 0 {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::io::ErrorKind;

    if file_mode(&file.metadata()?) & 0o777 == mode {
        return Ok(());
    }
    let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode);
    match file.set_permissions(permissions) {
        // The file is our own, so only a file system without permission bits refuses this.
        Err(error) if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::Unsupported) => Ok(()),
        result => result,
    }
}

/// Runs file system work that is not worth splitting into single asynchronous calls.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> Result<T> {
    let result = tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal("The conflicted file could not be processed."))?;
    Ok(result?)
}

#[cfg(unix)]
async fn create_symlink(link: &Path, path: &Path) -> Result<()> {
    Ok(tokio::fs::symlink(link, path).await?)
}

/// Windows distinguishes links to files and to directories, and does not resolve forward slashes
/// in a relative target.
#[cfg(windows)]
async fn create_symlink(link: &Path, path: &Path) -> Result<()> {
    let link = PathBuf::from(link.to_string_lossy().replace('/', "\\"));
    let destination = path.parent().unwrap_or(path).join(&link);
    let is_directory = tokio::fs::metadata(destination)
        .await
        .is_ok_and(|details| details.is_dir());
    if is_directory {
        tokio::fs::symlink_dir(link, path).await?;
    } else {
        tokio::fs::symlink_file(link, path).await?;
    }
    Ok(())
}

/// The target a symbolic-link blob names. On Unix it is any sequence of bytes.
#[cfg(unix)]
fn link_target(bytes: &[u8]) -> PathBuf {
    PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
}

#[cfg(not(unix))]
fn link_target(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(unix)]
fn link_bytes(link: &Path) -> Vec<u8> {
    std::os::unix::ffi::OsStrExt::as_bytes(link.as_os_str()).to_vec()
}

#[cfg(not(unix))]
fn link_bytes(link: &Path) -> Vec<u8> {
    link.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn file_mode(details: &Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(details)
}

/// Windows has no mode bits. The value has the shape Node reports there: the file type, and read
/// or read-write permission for everyone depending on the read-only attribute.
#[cfg(not(unix))]
fn file_mode(details: &Metadata) -> u32 {
    let kind = if details.is_symlink() {
        0o120000
    } else if details.is_dir() {
        0o040000
    } else {
        0o100000
    };
    kind | if details.permissions().readonly() { 0o444 } else { 0o666 }
}

/// Modification and change time in milliseconds.
#[cfg(unix)]
fn file_times(details: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;

    let milliseconds = |seconds: i64, nanoseconds: i64| seconds as f64 * 1_000.0 + nanoseconds as f64 / 1_000_000.0;
    format!(
        "{}:{}",
        milliseconds(details.mtime(), details.mtime_nsec()),
        milliseconds(details.ctime(), details.ctime_nsec())
    )
}

/// The standard library does not expose the change time here; the creation time at least catches a
/// file that was replaced.
#[cfg(windows)]
fn file_times(details: &Metadata) -> String {
    use std::os::windows::fs::MetadataExt;

    format!("{}:{}", details.last_write_time(), details.creation_time())
}

fn text_or_binary(bytes: Vec<u8>, byte_length: u64) -> RepositoryConflictContent {
    let binary = is_binary(&bytes);
    match String::from_utf8(bytes) {
        Ok(content) if !content.contains('\0') => RepositoryConflictContent {
            state: RepositoryConflictContentState::Text,
            content,
            byte_length: Some(byte_length),
            message: None,
        },
        // Text that does not survive decoding could not be written back unchanged either.
        _ => without_content(
            RepositoryConflictContentState::Binary,
            Some(byte_length),
            if binary { BINARY_CONTENT } else { NOT_UTF8_CONTENT },
        ),
    }
}

/// The number `git cat-file -s` prints; `None` when it is not a whole number JavaScript can hold.
fn parse_byte_length(value: &str) -> Option<u64> {
    let value = value.trim();
    let number = if value.is_empty() {
        0.0
    } else {
        value.parse::<f64>().ok()?
    };
    ((0.0..=MAX_SAFE_INTEGER).contains(&number) && number.fract() == 0.0).then_some(number as u64)
}

fn unavailable(message: &str) -> RepositoryConflictContent {
    without_content(RepositoryConflictContentState::Unavailable, None, message)
}

fn too_large(byte_length: u64) -> RepositoryConflictContent {
    without_content(
        RepositoryConflictContentState::TooLarge,
        Some(byte_length),
        "This conflict side is too large for the built-in conflict helper.",
    )
}

fn without_content(
    state: RepositoryConflictContentState,
    byte_length: Option<u64>,
    message: &str,
) -> RepositoryConflictContent {
    RepositoryConflictContent {
        state,
        content: String::new(),
        byte_length,
        message: Some(message.to_owned()),
    }
}

/// The first 1,000 conflict regions of a text, as ranges the renderer can replace.
pub fn parse_conflict_regions(content: &str) -> Vec<RepositoryConflictRegion> {
    // A line number past `u32` is far past `LINE_LIMIT`, with which the file counts as too large.
    let number = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    conflict_text_regions(content)
        .into_iter()
        .take(REGION_LIMIT)
        .map(|region| RepositoryConflictRegion {
            id: number(region.id),
            start_line: number(region.start_line),
            end_line: number(region.end_line),
            base: region.base,
            ours: region.ours,
            theirs: region.theirs,
        })
        .collect()
}

fn conflict_snapshot(
    operation: &OperationInfo,
    groups: &[ConflictGroup],
    selected_path: Option<&str>,
    result: Option<&RepositoryConflictContent>,
    working_state: &str,
) -> Result<String> {
    type Stage<'a> = (u8, &'a str, &'a str);
    let groups: Vec<(Cow<str>, Vec<Stage>)> = groups
        .iter()
        .map(|group| {
            let stages = group
                .stages
                .iter()
                .map(|stage| (stage.stage, stage.mode.as_str(), stage.object_id.as_str()))
                .collect();
            // Two names can look the same once they are text.
            let path = match group.unaddressable {
                Some(_) => Cow::Owned(hex::encode(&group.raw_path)),
                None => Cow::Borrowed(group.path.as_str()),
            };
            (path, stages)
        })
        .collect();
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(
        operation.operation,
        &operation.ours_label,
        &operation.theirs_label,
        selected_path,
        working_state,
        groups,
    ))?);
    if let Some(result) = result {
        hash.update(result.state.as_str());
        if let Some(byte_length) = result.byte_length {
            hash.update(byte_length.to_string());
        }
        hash.update(&result.content);
    }
    Ok(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests;
