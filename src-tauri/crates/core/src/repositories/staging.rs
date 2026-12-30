//! Staging, unstaging and discarding working-tree changes: whole files, one hunk, or single lines.
//!
//! These actions are where a client can destroy edits, so none of them trusts what the renderer
//! sends beyond its meaning. A target is looked up again in a fresh status read. A hunk or line
//! selection carries the token of the diff it was made in, and the patch is built from that diff
//! read again, never from text of the request. A discard also needs the token of its preview, saves
//! a Recovery copy first, and is refused where that copy could not bring everything back: when
//! untracked files are in the place of a deleted one, or for the files inside a submodule.
//!
//! Everything here except [`preview_discard`] expects to run inside the repository's mutation queue.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::diff::{
    read_repository_diff, ReadRepositoryDiffInput, RepositoryDiff, RepositoryDiffOptions, RepositoryDiffState,
    RepositoryDiffTarget,
};
use super::image_diff::has_image_extension;
use super::recovery::{forget_discard_recovery, save_discard_recovery, RecoveryContext};
use super::working_snapshot::create_working_snapshot;
use super::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChange, RepositoryWorkingChangeArea,
    RepositoryWorkingChangeStatus, RepositoryWorkingChangeTarget, RepositoryWorkingChanges,
};
use crate::dto::{HeadState, RepositoryHead};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_repository_id, is_snapshot, items_between, Validate, Validation};
use crate::text::truncate_utf16;

mod observed;
mod selection;

pub(super) use observed::{nul_terminated, stage_arguments, Observed, StatusDetails};
pub(super) use selection::{parse_patch, select_patch, Numbering, TargetRange};

const STAGING_TIMEOUT_MS: u64 = 20_000;
const STAGING_OUTPUT_LIMIT: usize = 512 * 1024;
const MAXIMUM_PATCH_BYTES: usize = 8 * 1024 * 1024;
/// The most files one request names, as many as the list of changes shows.
const TARGET_LIMIT: usize = 10_000;
/// The most files whose diffs one preview of a discard shows.
const PREVIEW_FILE_LIMIT: usize = 100;
const HUNK_LIMIT: u32 = 1_000;
const LINE_INDEX_LIMIT: u32 = 100_000;
const SELECTED_LINE_LIMIT: usize = 10_000;
const CONTEXT_LINE_LIMIT: u8 = 100;
/// Keeps the argument list of a command that takes paths only as arguments well inside the
/// 32,767 characters Windows allows.
const PATH_ARGUMENT_BYTES: usize = 16 * 1024;
/// How much of a path a message shows, in UTF-16 code units.
const SHOWN_PATH_LENGTH: usize = 120;

/// `repositoryWorkingChangeActionSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryWorkingChangeAction {
    Stage,
    Unstage,
    Discard,
}

/// `repositoryWorkingChangeSelectionSchema`: how much of a target an action covers.
///
/// Hunks and lines are counted from zero in the diff with normal white space and with the stated
/// context. A line index counts every line after the hunk header, notes included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryWorkingChangeSelection {
    File {},
    Hunk {
        hunk: u32,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        context_lines: Option<u8>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        entire_file: Option<bool>,
    },
    Lines {
        hunk: u32,
        line_indexes: Vec<u32>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        context_lines: Option<u8>,
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        entire_file: Option<bool>,
    },
}

impl RepositoryWorkingChangeSelection {
    pub fn is_file(&self) -> bool {
        matches!(self, Self::File {})
    }

    fn view(&self) -> (Option<u8>, Option<bool>) {
        match self {
            Self::File {} => (None, None),
            Self::Hunk {
                context_lines,
                entire_file,
                ..
            }
            | Self::Lines {
                context_lines,
                entire_file,
                ..
            } => (*context_lines, *entire_file),
        }
    }

    /// The options that read the diff the selection was made in, whatever its size.
    pub(super) fn diff_options(&self) -> RepositoryDiffOptions {
        let (context_lines, entire_file) = self.view();
        RepositoryDiffOptions {
            context_lines,
            entire_file,
            load_large: Some(true),
            ..RepositoryDiffOptions::default()
        }
    }

    /// Whether the diff has no context, so that `git apply` must be told to accept that.
    pub(super) fn has_no_context(&self) -> bool {
        let (context_lines, entire_file) = self.view();
        context_lines == Some(0) && entire_file != Some(true)
    }
}

impl Validate for RepositoryWorkingChangeSelection {
    fn validate(&self) -> Validation {
        check(
            self.view().0.is_none_or(|lines| lines <= CONTEXT_LINE_LIMIT),
            "selection context lines",
        )?;
        match self {
            Self::File {} => Ok(()),
            Self::Hunk { hunk, .. } => check(*hunk <= HUNK_LIMIT, "selection hunk"),
            Self::Lines { hunk, line_indexes, .. } => {
                check(*hunk <= HUNK_LIMIT, "selection hunk")?;
                items_between(line_indexes, 1, SELECTED_LINE_LIMIT, "selection lines")?;
                check(
                    line_indexes.iter().all(|index| *index <= LINE_INDEX_LIMIT),
                    "selection line index",
                )
            }
        }
    }
}

/// `repositoryWorkingChangeActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChangeActionRequest {
    pub id: String,
    pub action: RepositoryWorkingChangeAction,
    pub targets: Vec<RepositoryWorkingChangeTarget>,
    #[serde(deserialize_with = "strict::nullable")]
    pub snapshot: Option<String>,
    pub selection: RepositoryWorkingChangeSelection,
}

impl Validate for RepositoryWorkingChangeActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        items_between(&self.targets, 1, TARGET_LIMIT, "working change targets")?;
        self.targets.validate()?;
        check(
            self.snapshot.as_deref().is_none_or(is_snapshot),
            "working change snapshot",
        )?;
        self.selection.validate()?;
        check(
            self.selection.is_file() || (self.targets.len() == 1 && self.snapshot.is_some()),
            "A hunk or line action needs exactly one file and its diff snapshot.",
        )
    }
}

/// `repositoryWorkingChangeActionResultSchema`: what was asked for, and the changes afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChangeActionResult {
    pub repository_id: String,
    pub action: RepositoryWorkingChangeAction,
    pub targets: Vec<RepositoryWorkingChangeTarget>,
    pub selection: RepositoryWorkingChangeSelection,
    /// Absent when they could not be read. The action is done all the same.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub changes: Option<RepositoryWorkingChanges>,
}

/// `repositoryDiscardPreviewRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiscardPreviewRequest {
    pub id: String,
    pub targets: Vec<RepositoryWorkingChangeTarget>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub selection: Option<RepositoryWorkingChangeSelection>,
}

impl Validate for RepositoryDiscardPreviewRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        items_between(&self.targets, 1, TARGET_LIMIT, "discard targets")?;
        self.targets.validate()?;
        self.selection.validate()?;
        check(
            self.selection
                .as_ref()
                .is_none_or(|selection| selection.is_file() || self.targets.len() == 1),
            "A hunk or line preview needs exactly one file.",
        )
    }
}

/// `repositoryDiscardPreviewSchema`: what a discard would take away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDiscardPreview {
    /// The token the discard must present. It covers every file that was asked for.
    pub snapshot: String,
    /// The first files whose changes fit into one preview, at least one.
    pub files: Vec<RepositoryDiff>,
}

/// The reviewed content is not the current one. Nothing was changed.
///
/// The repository facade recognises this type and shows its message as `STALE_SNAPSHOT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The file changed after its diff was read. Refresh the changes and try again.")]
pub struct StaleWorkingSnapshotError;

impl From<StaleWorkingSnapshotError> for Error {
    fn from(error: StaleWorkingSnapshotError) -> Self {
        Error::other(error)
    }
}

/// The action cannot be done, or was not done completely; the message says which.
///
/// The repository facade recognises this type and shows its message as `OPERATION_FAILED`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkingChangeActionError(pub String);

impl WorkingChangeActionError {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<WorkingChangeActionError> for Error {
    fn from(error: WorkingChangeActionError) -> Self {
        Error::other(error)
    }
}

fn refused<T>(message: impl Into<String>) -> Result<T> {
    Err(WorkingChangeActionError::new(message).into())
}

/// One action on the working tree or the index.
#[derive(Debug, Clone)]
pub struct ApplyWorkingChangeInput {
    pub repository_id: String,
    /// The root of the working tree.
    pub cwd: PathBuf,
    pub action: RepositoryWorkingChangeAction,
    /// Whole-file actions may name several files; a hunk or line selection names exactly one.
    pub targets: Vec<RepositoryWorkingChangeTarget>,
    /// The token of the diff or of the discard preview. Optional only for staging and unstaging
    /// whole files.
    pub snapshot: Option<String>,
    pub selection: RepositoryWorkingChangeSelection,
}

/// What a discard would remove.
#[derive(Debug, Clone)]
pub struct PreviewDiscardInput {
    pub repository_id: String,
    /// The root of the working tree.
    pub cwd: PathBuf,
    pub targets: Vec<RepositoryWorkingChangeTarget>,
    /// `None` is the same as whole files.
    pub selection: Option<RepositoryWorkingChangeSelection>,
}

/// Applies one validated working-tree selection.
///
/// A hunk or line selection re-reads that file's diff immediately before the mutation, so the
/// renderer's snapshot is a compare-and-swap guard rather than an instruction to trust stale patch
/// text. Whole-file actions revalidate every named file against a fresh status read and then run
/// as one Git invocation.
///
/// `Ok` means the action is done. Fails with [`StaleWorkingSnapshotError`] when a token does not
/// match, with [`super::revision::RevisionPathError`] when a file whose diff is needed is no longer
/// changed, and with [`WorkingChangeActionError`] for everything else the user can act on,
/// including an action that would change or has changed nothing. A Git failure that changed nothing
/// is returned as [`Error::Git`].
pub async fn apply_working_change(runner: &dyn GitRun, input: &ApplyWorkingChangeInput) -> Result<()> {
    for target in &input.targets {
        validate_action(input.action, target, &input.selection)?;
    }
    match (input.selection.is_file(), input.action) {
        (true, RepositoryWorkingChangeAction::Discard) => discard_files(runner, input).await,
        (true, _) => update_index(runner, input).await,
        (false, _) => apply_selection(runner, input).await,
    }
}

fn validate_action(
    action: RepositoryWorkingChangeAction,
    target: &RepositoryWorkingChangeTarget,
    selection: &RepositoryWorkingChangeSelection,
) -> Result<()> {
    use RepositoryWorkingChangeAction as Action;
    use RepositoryWorkingChangeArea as Area;
    let message = match (action, target.area) {
        (_, Area::Ignored) => "Ignored files cannot be staged or discarded from this view.",
        (Action::Stage, Area::Staged) => "Only unstaged files can be staged.",
        (Action::Unstage, Area::Unstaged | Area::Untracked) => "Only staged files can be unstaged.",
        (Action::Discard, Area::Staged | Area::Untracked) => {
            "Only unstaged tracked files can be discarded by hunk or line."
        }
        (Action::Stage, Area::Untracked) if !selection.is_file() => {
            "Untracked files can only be staged as a complete file."
        }
        _ => return Ok(()),
    };
    refused(message)
}

/// A path for a message.
pub(super) fn shown_path(path: &str) -> String {
    let short = truncate_utf16(path, SHOWN_PATH_LENGTH);
    if short.len() == path.len() {
        format!("'{path}'")
    } else {
        format!("'{short}…'")
    }
}

/// `'a', 'b', 'c' and 2 more`.
pub(crate) fn shown_paths(paths: &[String]) -> String {
    let mut named = paths
        .iter()
        .take(3)
        .map(|path| shown_path(path))
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > 3 {
        named.push_str(&format!(" and {} more", paths.len() - 3));
    }
    named
}

fn mutation(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(STAGING_TIMEOUT_MS)
        .max_output_bytes(STAGING_OUTPUT_LIMIT)
}

/// The changes of a status read by area, path and previous path. The first of two equal entries
/// counts.
struct ChangeIndex<'a>(HashMap<(RepositoryWorkingChangeArea, &'a str, Option<&'a str>), &'a RepositoryWorkingChange>);

impl<'a> ChangeIndex<'a> {
    fn new(changes: &'a RepositoryWorkingChanges) -> Self {
        let mut index = HashMap::new();
        for change in changes
            .staged
            .iter()
            .chain(&changes.unstaged)
            .chain(&changes.untracked)
            .chain(&changes.ignored)
        {
            index
                .entry((change.area, change.path.as_str(), change.previous_path.as_deref()))
                .or_insert(change);
        }
        Self(index)
    }

    fn find(&self, target: &RepositoryWorkingChangeTarget) -> Option<&'a RepositoryWorkingChange> {
        self.0
            .get(&(target.area, target.path.as_str(), target.previous_path.as_deref()))
            .copied()
    }
}

/// Stages or unstages whole files.
///
/// Whole-file actions do not depend on the exact bytes the renderer displayed, but they must still
/// act on the files the user actually selected, in the area they were selected from.
async fn update_index(runner: &dyn GitRun, input: &ApplyWorkingChangeInput) -> Result<()> {
    if input.targets.is_empty() {
        return refused("Select at least one changed file.");
    }
    let observed = Observed::new(runner);
    let read = || {
        read_working_changes(
            &observed,
            ReadWorkingChangesInput::new(input.repository_id.clone(), input.cwd.clone()).untracked(true),
        )
    };
    let changes = read().await?;
    let details = observed.status();
    let index = ChangeIndex::new(&changes);
    let mut current = Vec::with_capacity(input.targets.len());
    let mut missing = Vec::new();
    for target in &input.targets {
        match index.find(target) {
            Some(change) => current.push(change),
            None => missing.push(target),
        }
    }
    if let [first, rest @ ..] = &missing[..] {
        return refused(if rest.is_empty() {
            format!(
                "{} is no longer among the {} changes. Refresh and try again.",
                first.path,
                area_name(first.area)
            )
        } else {
            format!(
                "{} selected files are no longer in the expected changes. Refresh and try again.",
                missing.len()
            )
        });
    }
    if let (Some(expected), [target], [change]) = (&input.snapshot, &input.targets[..], &current[..]) {
        // A single file staged from its diff keeps the exact content guard the renderer was shown.
        if create_working_snapshot(&input.cwd, target, change).await? != *expected {
            return Err(StaleWorkingSnapshotError.into());
        }
    }

    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for change in &current {
        // Unstaging a rename restores its old name. The origin of a copy is another file, whose own
        // staged changes are not part of the selection.
        let origin = change
            .previous_path
            .as_deref()
            .filter(|_| input.action == RepositoryWorkingChangeAction::Unstage)
            .filter(|_| change.status != RepositoryWorkingChangeStatus::Copied);
        for path in origin.into_iter().chain([change.path.as_str()]) {
            if seen.insert(path) {
                names.extend(details.names(path));
            }
        }
    }
    let options = mutation(&input.cwd).stdin(nul_terminated(names));
    if input.action == RepositoryWorkingChangeAction::Unstage {
        // On a branch without a commit Git compares with the empty tree and removes the entries,
        // whatever the files contain by now.
        runner
            .run(
                &git_args![
                    "--literal-pathspecs",
                    "reset",
                    "--quiet",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul"
                ],
                options,
            )
            .await?;
        return Ok(());
    }

    if current.iter().all(|change| details.is_only_dirty_inside(&change.path)) {
        return refused(
            "Nothing was staged: only files inside the submodule changed. Commit them in the submodule first.",
        );
    }
    let output = runner.run(&stage_arguments(), options).await?;
    if !output.stderr.is_empty() {
        // Git passes over a name it refuses to track with no more than a warning.
        let changes = read().await?;
        let index = ChangeIndex::new(&changes);
        let same = |(target, before): (&RepositoryWorkingChangeTarget, &&RepositoryWorkingChange)| {
            index.find(target) == Some(*before)
        };
        if input.targets.iter().zip(&current).all(same) {
            return refused(format!(
                "Git staged none of the selected files: {}.",
                shown_paths(
                    &input
                        .targets
                        .iter()
                        .map(|target| target.path.clone())
                        .collect::<Vec<_>>()
                )
            ));
        }
    }
    Ok(())
}

fn area_name(area: RepositoryWorkingChangeArea) -> &'static str {
    match area {
        RepositoryWorkingChangeArea::Staged => "staged",
        RepositoryWorkingChangeArea::Unstaged => "unstaged",
        RepositoryWorkingChangeArea::Untracked => "untracked",
        RepositoryWorkingChangeArea::Ignored => "ignored",
    }
}

/// Read-only, exact-content preview of a discard. The shared snapshot guards every file in a
/// multi-file discard.
///
/// Fails with [`WorkingChangeActionError`] when no file can be shown completely or one could not be
/// discarded with a Recovery copy, and with [`super::revision::RevisionPathError`] or
/// [`StaleWorkingSnapshotError`] when a file is no longer changed.
pub async fn preview_discard(runner: &dyn GitRun, input: &PreviewDiscardInput) -> Result<RepositoryDiscardPreview> {
    Ok(review_discard(runner, input).await?.0)
}

/// The preview, and the token of each file that was asked for, shown or not.
async fn review_discard(
    runner: &dyn GitRun,
    input: &PreviewDiscardInput,
) -> Result<(RepositoryDiscardPreview, Vec<Option<String>>)> {
    if input.targets.is_empty() || input.targets.len() > TARGET_LIMIT {
        return refused("Select between 1 and 10,000 tracked files.");
    }
    for target in &input.targets {
        validate_action(
            RepositoryWorkingChangeAction::Discard,
            target,
            &RepositoryWorkingChangeSelection::File {},
        )?;
        // Before anything reads the file: what is in its place is not the file.
        refuse_obstacle(&input.cwd, &target.path)?;
    }
    let observed = Observed::new(runner);
    let changes = read_working_changes(
        &observed,
        ReadWorkingChangesInput::new(input.repository_id.clone(), input.cwd.clone()),
    )
    .await?;
    let details = observed.status();
    let index = ChangeIndex::new(&changes);
    let current: Vec<Option<&RepositoryWorkingChange>> =
        input.targets.iter().map(|target| index.find(target)).collect();
    // A conflicted target says so itself, through its diff.
    let shown = match current.iter().position(|change| change.is_some_and(is_unmerged)) {
        Some(position) => position..position + 1,
        None => {
            for target in &input.targets {
                refuse_undiscardable(&details, target)?;
            }
            0..input.targets.len().min(PREVIEW_FILE_LIMIT)
        }
    };

    let selection = input.selection.as_ref().filter(|selection| !selection.is_file());
    let mut diffs = if selection.is_none() {
        read_plain_diffs(&observed, input, &current[..shown.end]).await?
    } else {
        HashMap::new()
    };
    let mut files = Vec::with_capacity(shown.len());
    let mut tokens = Vec::with_capacity(input.targets.len());
    let mut total_bytes = 0;
    for (position, target) in input.targets.iter().enumerate().take(shown.end).skip(shown.start) {
        let mut diff = match diffs.remove(&position) {
            Some(diff) => diff,
            None => {
                let options = selection.map_or_else(
                    || RepositoryDiffOptions {
                        load_large: Some(true),
                        ..RepositoryDiffOptions::default()
                    },
                    RepositoryWorkingChangeSelection::diff_options,
                );
                read_diff(&observed, &input.repository_id, &input.cwd, target, options).await?
            }
        };
        let too_large = diff.state == RepositoryDiffState::TooLarge;
        if diff.state == RepositoryDiffState::Unavailable || (too_large && input.targets.len() == 1) {
            return refused(
                diff.message
                    .unwrap_or_else(|| String::from("This file cannot be previewed safely.")),
            );
        }
        tokens.push(diff.snapshot.clone());
        // Of several files, one that is too long to show is named without its changes.
        if too_large || total_bytes + diff.content.len() > MAXIMUM_PATCH_BYTES {
            continue;
        }
        total_bytes += diff.content.len();
        if let Some(selection) = selection {
            let content = observed.diff();
            refuse_partial_link(&details, target, &content, selection)?;
            let patch = select_patch(&content, selection, true, Numbering::Shown)?;
            diff.content = String::from_utf8_lossy(&patch.bytes).into_owned();
        }
        files.push(diff);
    }
    if files.is_empty() {
        return refused("The changes of the selected files are too large to preview. Discard the files one by one.");
    }
    for (target, change) in input.targets.iter().zip(&current).skip(shown.end) {
        let change = change.ok_or(StaleWorkingSnapshotError)?;
        tokens.push(Some(create_working_snapshot(&input.cwd, target, change).await?));
    }
    let snapshot = match (selection, &tokens[..]) {
        (Some(_), [first, ..]) => first.clone().unwrap_or_default(),
        _ => {
            let states: Vec<_> = input
                .targets
                .iter()
                .map(|target| RepositoryDiffTarget::from(target.clone()))
                .zip(&tokens)
                .collect();
            hex::encode(Sha256::digest(serde_json::to_vec(&states)?))
        }
    };
    Ok((RepositoryDiscardPreview { snapshot, files }, tokens))
}

/// Refuses a discard that Git would not do, or of which it could not save a Recovery copy first.
fn refuse_undiscardable(details: &StatusDetails, target: &RepositoryWorkingChangeTarget) -> Result<()> {
    if details.is_submodule(target) {
        return refused(format!(
            "Changes in the submodule {} cannot be discarded from this view. Open the submodule and discard them there.",
            shown_path(&target.path)
        ));
    }
    if details.is_odd(&target.path) {
        return refused(format!(
            "The name of {} is not valid Unicode, so the file cannot be discarded safely from this view.",
            shown_path(&target.path)
        ));
    }
    if !details.unmerged.is_empty() {
        return refused(format!(
            "Git cannot save a Recovery copy while files have conflicts. Resolve and stage {} before discarding changes.",
            shown_paths(&details.unmerged)
        ));
    }
    if !details.intended.is_empty() {
        return refused(format!(
            "Git cannot save a Recovery copy while a file is only marked to be added. Stage or unmark {} before discarding changes.",
            shown_paths(&details.intended)
        ));
    }
    Ok(())
}

fn is_unmerged(change: &RepositoryWorkingChange) -> bool {
    change.status == RepositoryWorkingChangeStatus::Unmerged
}

/// Refuses a discard when something else is where the file belongs. Git removes it, a directory
/// with everything in it, without a word, and a Recovery copy holds tracked files only.
fn refuse_obstacle(cwd: &Path, path: &str) -> Result<()> {
    let mut place = cwd.to_owned();
    let mut parts = path.split('/').peekable();
    let mut walked = String::new();
    while let Some(part) = parts.next() {
        place.push(part);
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(part);
        let details = match std::fs::symlink_metadata(&place) {
            Ok(details) => details,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let in_the_way = if parts.peek().is_some() {
            !details.is_dir()
        } else if details.is_dir() {
            // The working tree of a submodule is recognised by its mode afterwards.
            !place.join(".git").exists() && contains_file(&place)?
        } else {
            false
        };
        if in_the_way {
            return refused(format!(
                "{} is in the place of {}, so discarding could overwrite it without a Recovery copy. Move or delete it first.",
                shown_path(&walked),
                if walked == path {
                    String::from("the deleted file")
                } else {
                    shown_path(path)
                }
            ));
        }
    }
    Ok(())
}

/// Whether there is anything but directories below `directory`.
fn contains_file(directory: &Path) -> Result<bool> {
    let mut pending = vec![directory.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                return Ok(true);
            }
            pending.push(entry.path());
        }
    }
    Ok(false)
}

async fn read_diff(
    runner: &Observed<'_>,
    repository_id: &str,
    cwd: &Path,
    target: &RepositoryWorkingChangeTarget,
    options: RepositoryDiffOptions,
) -> Result<RepositoryDiff> {
    let input = ReadRepositoryDiffInput::new(repository_id, cwd, RepositoryDiffTarget::from(target.clone()));
    read_repository_diff(runner, input.options(options)).await
}

/// Reads the diffs of ordinary modified and deleted files together, by position in the targets.
///
/// Each is what [`read_repository_diff`] returns for the file alone; that takes two or more Git
/// processes per file. A file that needs more than its patch (an image, a binary file, a change of
/// type, a conflict) is left out, and so is everything when the output is not exactly one patch for
/// each file. The caller reads what is missing one by one.
async fn read_plain_diffs(
    runner: &Observed<'_>,
    input: &PreviewDiscardInput,
    current: &[Option<&RepositoryWorkingChange>],
) -> Result<HashMap<usize, RepositoryDiff>> {
    use RepositoryWorkingChangeStatus as Status;
    let mut positions: HashMap<&str, Vec<usize>> = HashMap::new();
    for (position, change) in current.iter().enumerate() {
        if let Some(change) = change {
            if matches!(change.status, Status::Modified | Status::Deleted) && !has_image_extension(&change.path) {
                positions.entry(&change.path).or_default().push(position);
            }
        }
    }
    let mut paths: Vec<&str> = positions.keys().copied().collect();
    if paths.len() < 2 {
        return Ok(HashMap::new());
    }
    // The order of the index, in which Git prints the patches.
    paths.sort_unstable();
    let mut diffs = HashMap::new();
    for batch in path_batches(&paths) {
        let mut args = git_args![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--patch",
            "--unified=3",
            "-M",
            "-C",
            "-O/dev/null",
            "--",
        ];
        args.extend(batch.iter().map(|path| (*path).to_owned()));
        let options = RunOptions::new(&input.cwd)
            .timeout_ms(STAGING_TIMEOUT_MS)
            .max_output_bytes(MAXIMUM_PATCH_BYTES);
        let output = match runner.run(&args, options).await {
            Ok(output) => output.text(),
            Err(error) if error.is_output_limit() => return Ok(HashMap::new()),
            Err(error) => return Err(error),
        };
        let patches = split_patches(&output);
        let matches = patches.len() == batch.len() && patches.iter().zip(batch).all(|(patch, path)| names(patch, path));
        if !matches {
            return Ok(HashMap::new());
        }
        for (patch, path) in patches.into_iter().zip(batch) {
            if is_binary(patch) {
                continue;
            }
            for &position in &positions[*path] {
                let target = &input.targets[position];
                let Some(change) = current[position] else {
                    continue;
                };
                diffs.insert(
                    position,
                    RepositoryDiff {
                        repository_id: input.repository_id.clone(),
                        target: RepositoryDiffTarget::from(target.clone()),
                        state: RepositoryDiffState::Text,
                        content: patch.to_owned(),
                        byte_length: u32::try_from(patch.len()).ok(),
                        message: None,
                        snapshot: Some(create_working_snapshot(&input.cwd, target, change).await?),
                        binary_metadata: None,
                        images: None,
                    },
                );
            }
        }
    }
    Ok(diffs)
}

/// Splits paths so that each part fits on a command line.
pub(super) fn path_batches<'a, 'b>(paths: &'a [&'b str]) -> Vec<&'a [&'b str]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut length = 0;
    for (index, path) in paths.iter().enumerate() {
        if index > start && length + path.len() + 1 > PATH_ARGUMENT_BYTES {
            batches.push(&paths[start..index]);
            (start, length) = (index, 0);
        }
        length += path.len() + 1;
    }
    if start < paths.len() {
        batches.push(&paths[start..]);
    }
    batches
}

/// Splits a diff into its files. Inside a hunk every line starts with a marker, so a line that
/// starts with the header is one.
fn split_patches(output: &str) -> Vec<&str> {
    const HEADER: &str = "diff --git ";
    let mut starts: Vec<usize> = output
        .match_indices("\ndiff --git ")
        .map(|(index, _)| index + 1)
        .collect();
    if output.starts_with(HEADER) {
        starts.insert(0, 0);
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, start)| &output[*start..starts.get(index + 1).copied().unwrap_or(output.len())])
        .collect()
}

/// Whether the header of a patch names exactly this path on both sides.
fn names(patch: &str, path: &str) -> bool {
    let header = patch.split('\n').next().unwrap_or_default();
    [true, false].into_iter().any(|quote_high| {
        header
            == format!(
                "diff --git {} {}",
                quoted_path(&format!("a/{path}"), quote_high),
                quoted_path(&format!("b/{path}"), quote_high)
            )
    })
}

/// A path as Git prints it in a header. `quote_high` is its `core.quotePath` setting.
pub(super) fn quoted_path(path: &str, quote_high: bool) -> String {
    let plain =
        |byte: u8| !(byte < 0x20 || byte == b'"' || byte == b'\\' || byte == 0x7f || (quote_high && byte > 0x7f));
    if path.bytes().all(plain) {
        return path.to_owned();
    }
    let mut quoted = vec![b'"'];
    for byte in path.bytes() {
        let escape = match byte {
            b'"' => b'"',
            b'\\' => b'\\',
            0x07 => b'a',
            0x08 => b'b',
            b'\t' => b't',
            b'\n' => b'n',
            0x0b => b'v',
            0x0c => b'f',
            b'\r' => b'r',
            _ if plain(byte) => {
                quoted.push(byte);
                continue;
            }
            _ => {
                quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes());
                continue;
            }
        };
        quoted.extend_from_slice(&[b'\\', escape]);
    }
    quoted.push(b'"');
    String::from_utf8_lossy(&quoted).into_owned()
}

/// Whether Git printed a notice instead of a text patch.
fn is_binary(patch: &str) -> bool {
    patch.split('\n').any(|line| {
        line.starts_with("GIT binary patch")
            || line.starts_with("Subproject commit ")
            || (line.starts_with("Binary files ") && line.contains(" differ"))
    })
}

/// The copy in Recovery that was made for one discard.
struct SavedCopy {
    git_dir: PathBuf,
    id: String,
}

/// The discard knows files, not where `HEAD` is.
const UNKNOWN_HEAD: RepositoryHead = RepositoryHead {
    state: HeadState::Unknown,
    name: None,
    commit: None,
};

/// Saves the tracked changes to Recovery. Whatever goes wrong, nothing has been discarded.
async fn save_before_discard(runner: &dyn GitRun, input: &ApplyWorkingChangeInput, title: &str) -> Result<SavedCopy> {
    let paths: Vec<String> = input.targets.iter().map(|target| target.path.clone()).collect();
    let git_dir = runner
        .run(
            &git_args!["rev-parse", "--absolute-git-dir"],
            mutation(&input.cwd).max_output_bytes(32_768),
        )
        .await?
        .line();
    let git_dir = PathBuf::from(git_dir);
    let context = RecoveryContext {
        id: &input.repository_id,
        cwd: &input.cwd,
        git_dir: &git_dir,
        head: &UNKNOWN_HEAD,
    };
    match save_discard_recovery(runner, context, title, &paths).await {
        Ok(id) => Ok(SavedCopy { git_dir, id }),
        Err(error) if error.is_git_command() => {
            refused("Git could not save a recovery copy; no changes were discarded.")
        }
        Err(error) => Err(error),
    }
}

/// Removes the copy again after nothing was discarded. One that stays does no harm, and why nothing
/// was discarded is what the user has to know.
async fn forget_copy(runner: &dyn GitRun, input: &ApplyWorkingChangeInput, saved: &SavedCopy) {
    let context = RecoveryContext {
        id: &input.repository_id,
        cwd: &input.cwd,
        git_dir: &saved.git_dir,
        head: &UNKNOWN_HEAD,
    };
    let _ = forget_discard_recovery(runner, context, &saved.id).await;
}

async fn discard_files(runner: &dyn GitRun, input: &ApplyWorkingChangeInput) -> Result<()> {
    let request = PreviewDiscardInput {
        repository_id: input.repository_id.clone(),
        cwd: input.cwd.clone(),
        targets: input.targets.clone(),
        selection: None,
    };
    let (preview, tokens) = review_discard(runner, &request).await?;
    if input.snapshot.as_ref() != Some(&preview.snapshot) {
        return Err(StaleWorkingSnapshotError.into());
    }
    let count = input.targets.len();
    let title = format!("Discard {count} selected file{}", if count == 1 { "" } else { "s" });
    let saved = save_before_discard(runner, input, &title).await?;
    let files = match recheck(runner, input, &tokens).await {
        Ok(files) => files,
        Err(error) => {
            forget_copy(runner, input, &saved).await;
            return Err(error);
        }
    };
    // The index already contains staged renames. Its old path may now be unrelated untracked work.
    let paths: HashSet<&str> = input.targets.iter().map(|target| target.path.as_str()).collect();
    let restored = runner
        .run(
            &git_args![
                "--literal-pathspecs",
                "restore",
                "--worktree",
                "--no-recurse-submodules",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            mutation(&input.cwd).stdin(nul_terminated(&paths)),
        )
        .await;
    if let Err(error) = restored {
        // A hook can fail after the files are restored, and one file that cannot be written does not
        // stop the others. What is still changed tells how far Git came.
        let Ok(changes) = read_working_changes(
            runner,
            ReadWorkingChangesInput::new(input.repository_id.clone(), input.cwd.clone()),
        )
        .await
        else {
            return Err(error);
        };
        let remaining = changes
            .unstaged
            .iter()
            .filter(|change| paths.contains(change.path.as_str()))
            .count();
        if remaining == 0 {
            return Ok(());
        }
        if remaining == paths.len() && files_are_unchanged(input, &files, &tokens).await? {
            forget_copy(runner, input, &saved).await;
            return Err(error);
        }
        return refused(format!(
            "Git could not discard all selected files: {remaining} of {} are still changed. The files as they were are kept in Recovery.",
            paths.len()
        ));
    }
    if files_are_unchanged(input, &files, &tokens).await? {
        forget_copy(runner, input, &saved).await;
        return refused(
            "Discarding changed nothing: Git writes the selected files with the content they already have. Check the line-ending and filter settings for them.",
        );
    }
    Ok(())
}

/// Makes sure, after the Recovery copy is saved, that the files and their status are still the
/// reviewed ones: a concurrent external edit during the backup must not be overwritten. Returns the
/// change of each target.
async fn recheck(
    runner: &dyn GitRun,
    input: &ApplyWorkingChangeInput,
    tokens: &[Option<String>],
) -> Result<Vec<RepositoryWorkingChange>> {
    let changes = read_working_changes(
        runner,
        ReadWorkingChangesInput::new(input.repository_id.clone(), input.cwd.clone()),
    )
    .await?;
    let index = ChangeIndex::new(&changes);
    let mut current = Vec::with_capacity(input.targets.len());
    for target in &input.targets {
        refuse_obstacle(&input.cwd, &target.path)?;
        current.push(index.find(target).ok_or(StaleWorkingSnapshotError)?.clone());
    }
    if files_are_unchanged(input, &current, tokens).await? {
        Ok(current)
    } else {
        Err(StaleWorkingSnapshotError.into())
    }
}

/// Whether the files on disk are still those the tokens were issued for. `changes` is their status
/// at that time; what Git says about them by now does not matter.
async fn files_are_unchanged(
    input: &ApplyWorkingChangeInput,
    changes: &[RepositoryWorkingChange],
    tokens: &[Option<String>],
) -> Result<bool> {
    for ((target, change), token) in input.targets.iter().zip(changes).zip(tokens) {
        if *token != Some(create_working_snapshot(&input.cwd, target, change).await?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Refuses to select lines of something that is not a text file. The target of a symbolic link and
/// the commit of a submodule are shown as one line, and part of such a change is neither value.
pub(super) fn refuse_partial_link(
    details: &StatusDetails,
    target: &RepositoryWorkingChangeTarget,
    content: &[u8],
    selection: &RepositoryWorkingChangeSelection,
) -> Result<()> {
    let RepositoryWorkingChangeSelection::Lines { line_indexes, .. } = selection else {
        return Ok(());
    };
    if !details.is_link(target) || selection::selects_everything(content, line_indexes)? {
        return Ok(());
    }
    refused("Select the whole file for this metadata change.")
}

/// Stages, unstages or discards a hunk or lines of one file.
async fn apply_selection(runner: &dyn GitRun, input: &ApplyWorkingChangeInput) -> Result<()> {
    let ([target], Some(expected)) = (&input.targets[..], &input.snapshot) else {
        return refused("A hunk or line action applies to exactly one file.");
    };
    let discard = input.action == RepositoryWorkingChangeAction::Discard;
    let reverse = input.action != RepositoryWorkingChangeAction::Stage;
    if discard {
        refuse_obstacle(&input.cwd, &target.path)?;
    }
    let observed = Observed::new(runner);
    let current = read_diff(
        &observed,
        &input.repository_id,
        &input.cwd,
        target,
        input.selection.diff_options(),
    )
    .await?;
    if current.snapshot.as_ref() != Some(expected) {
        return Err(StaleWorkingSnapshotError.into());
    }
    if current.state != RepositoryDiffState::Text {
        return refused(
            current
                .message
                .unwrap_or_else(|| String::from("Only textual changes can be selected by hunk or line.")),
        );
    }
    let content = observed.diff();
    let details = observed.status();
    if discard {
        refuse_undiscardable(&details, target)?;
    }
    refuse_partial_link(&details, target, &content, &input.selection)?;
    let patch = select_patch(&content, &input.selection, reverse, Numbering::Applied { offset: 0 })?.bytes;
    if patch.is_empty() {
        return refused("Select at least one changed line.");
    }
    if patch.len() > MAXIMUM_PATCH_BYTES {
        return refused("The selected patch is too large to apply safely.");
    }
    let mut args = git_args!["apply", "--whitespace=nowarn"];
    if input.selection.has_no_context() {
        args.push(String::from("--unidiff-zero"));
    }
    if !discard {
        args.push(String::from("--cached"));
    }
    if reverse {
        args.push(String::from("--reverse"));
    }
    let options = mutation(&input.cwd).stdin(patch);
    if !discard {
        runner.run(&args, options).await?;
        return Ok(());
    }

    let saved = save_before_discard(runner, input, "Discard selected lines").await?;
    let tokens = [current.snapshot];
    let files = match recheck(runner, input, &tokens).await {
        Ok(files) => files,
        Err(error) => {
            forget_copy(runner, input, &saved).await;
            return Err(error);
        }
    };
    if let Err(error) = runner.run(&args, options).await {
        // Git writes the file only after the whole patch was accepted.
        if files_are_unchanged(input, &files, &tokens).await.unwrap_or(false) {
            forget_copy(runner, input, &saved).await;
            return Err(error);
        }
        return refused("Git could not finish discarding the selection. The file as it was is kept in Recovery.");
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod fixtures;
#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;
