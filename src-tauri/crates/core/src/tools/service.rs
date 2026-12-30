//! Starts the user's editor, diff tool, merge tool or terminal on a repository, a file, the two
//! sides of a change or a conflict.
//!
//! The tool never works on Git's own data. Versions that only exist in the object database, and
//! the sides of a conflict, are written to a temporary directory of their own. It is removed when
//! the run was cancelled or never started a tool, and otherwise kept until the window closes,
//! because a tool can end while a window it handed its files to still shows them. The exception is a
//! working file in an editor or on the working side of a diff: there the tool is given the file
//! itself, and what it saves is the user's edit. A merge tool works on a copy of
//! the conflicted file; what it leaves there is returned as a draft for review, and nothing is
//! written to the working tree or staged. A conflict that cannot be reviewed as a draft, because it
//! is not UTF-8 text or too large for the conflict editor, is merged in the working file, as
//! `git mergetool` does it: the file as it was is kept beside the other versions, and nothing is
//! staged.
//!
//! The tool is a saved definition named by ID and revision, never a program taken from the
//! request. It runs without a shell, in the repository, as the operation of the caller: its output
//! reaches the operation. A person works in it, so it runs for as long as they want and may print
//! what it likes: only cancelling the operation, closing its window or ending the application stops it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::commands::service::{
    is_on_search_path, run_interactive_program, shown_status, InteractiveEnd, InteractiveRun,
};
use crate::dto::{FailureReason, OperationResult, RepositorySummary};
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions, SharedRunner};
use crate::git_args;
use crate::ipc::strict::optional;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_snapshot, Validate, Validation};
use crate::ipc::OwnerId;
use crate::operations::{OperationHandle, OperationOutcome};
use crate::repositories::conflict::text::has_conflict_markers;
use crate::repositories::conflict::{
    is_binary, read_conflict_state, ConflictContext, RepositoryConflictContent, RepositoryConflictContentState,
    RepositoryConflictFile, RepositoryConflictKind, NO_LONGER_CONFLICTED, TOOL_BINARY, TOOL_LIMIT, TOOL_TOO_LARGE,
};
use crate::repositories::pending_operation::ConflictRequestError;
use crate::repositories::raw_changes::{parse_raw_changes, RepositoryCommitChangeStatus};
use crate::repositories::revision::{ensure_commit, read_commit_change};
use crate::repositories::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeArea, RepositoryWorkingChangeStatus,
};
use crate::stores::external_tools::{
    expand_tool_arguments, ExternalTool, ExternalToolKind, ExternalToolSelection, ExternalToolStore,
};
use crate::stores::support::{basename, is_text};
use crate::tools::files::{RunDirectory, ToolFiles};

/// The largest blob or working file a tool is given, and the output limit of the Git reads.
const LIMIT: u64 = 8 * 1024 * 1024;
/// The largest merge result that is returned for review.
const MERGE_OUTPUT_LIMIT: u64 = 2 * 1024 * 1024;
const GIT_TIMEOUT_MS: u64 = 10_000;
const LINE_LIMIT: u32 = 10_000_000;

/// A person does not merge a file in less time than this. A merge tool that closed sooner, with a
/// status that means success and without saving, most likely never waited for one.
const MOMENT: Duration = Duration::from_secs(5);

const OUTPUT_CUT: &str = " Only the first 64 KiB of its output are kept.";
const PROGRAM_MISSING: &str = "There is no file at the configured tool's path. Update External Tools settings.";
const PROGRAM_NOT_FOUND: &str =
    "The configured tool was not found on the search path. Select the program itself in External Tools settings.";
const PROGRAM_PATH_RELATIVE: &str =
    "The path of the configured tool is not absolute. Select the program itself in External Tools settings.";
const PROGRAM_IS_FOLDER: &str =
    "The configured tool is a folder. Select the program itself in External Tools settings.";
const PROGRAM_NOT_EXECUTABLE: &str =
    "The configured tool may not be executed. Make the file executable or select another one in External Tools settings.";
const PROGRAM_OUT_OF_REACH: &str =
    "The configured tool cannot be reached with your permissions. Update External Tools settings.";
const MERGE_READY: &str = "Merge output is ready for review. Nothing has been written or staged.";
const MERGE_NOT_SAVED: &str = "The tool closed without saving a merge. The conflicted file is unchanged.";
const MERGE_HANDED_OVER: &str = " It closed at once: if it handed the file to a window that was already open, add the option \
                                 that makes it wait (often --wait) to its arguments in External Tools and launch it again.";
const MERGE_OF_CHANGED_CONFLICT: &str =
    "The conflict changed while the tool was open. Compare the merge with the file as it is now before you stage it.";
const MERGE_WITHOUT_CONFLICT: &str = "The file is no longer in conflict, so the merge the tool saved was not used.";
const MERGE_UNCHECKED: &str =
    "The conflict could not be read again after the tool closed. Compare the merge with the file as it is now before you stage it.";
const MERGE_DELETED: &str = "The tool deleted its output file, so there is no merge to review.";
const MERGE_REPLACED: &str =
    "The tool put a link or a folder in the place of its output file, so there is no merge to review.";
const MERGE_TOO_LARGE: &str = "The merge the tool saved is larger than 2 MiB, the most that can be reviewed here.";
const MERGE_NOT_TEXT: &str = "The merge the tool saved is not UTF-8 text, so it cannot be reviewed here.";
const MERGE_IN_PLACE: &str =
    "The merge was saved in the working file. Check it, then choose Use working file to stage it.";
const MERGE_IN_PLACE_MARKERS: &str = "The tool saved the working file, but it still contains conflict markers.";
const MERGE_IN_PLACE_STOPPED: &str = "The working file was changed before the tool was stopped.";
const MERGE_IN_PLACE_RESOLVED: &str = "The working file was changed, and it is no longer in conflict.";
const MERGE_IN_PLACE_GONE: &str = "The working file is no longer there or can no longer be read.";

fn unavailable(message: &str) -> Error {
    Error::unavailable(message)
}

/// The `path` of the external-tool schemas: 1 to 4,096 code points without NUL, relative, with
/// `/` as the only separator and no empty, `.` or `..` segment.
fn is_tool_path(value: &str) -> bool {
    !value.is_empty()
        && is_text(value, 4096)
        && !value.starts_with('/')
        && !value.contains('\\')
        && !value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn default_line() -> u32 {
    1
}

/// The side of the working tree a diff tool is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalWorkingArea {
    Staged,
    #[default]
    Unstaged,
    Untracked,
}

impl ExternalWorkingArea {
    fn area(self) -> RepositoryWorkingChangeArea {
        match self {
            ExternalWorkingArea::Staged => RepositoryWorkingChangeArea::Staged,
            ExternalWorkingArea::Unstaged => RepositoryWorkingChangeArea::Unstaged,
            ExternalWorkingArea::Untracked => RepositoryWorkingChangeArea::Untracked,
        }
    }
}

/// `externalTargetSchema`: what a tool is started on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ExternalTarget {
    /// The repository folder, for a terminal.
    Repository {},
    /// A file of the working tree, for an editor, or its change in one area, for a diff tool.
    Working {
        path: String,
        #[serde(default)]
        area: ExternalWorkingArea,
        #[serde(default = "default_line")]
        line: u32,
    },
    /// A file as a commit has it, for an editor, or as the commit changed it, for a diff tool.
    Revision {
        path: String,
        commit_id: String,
        #[serde(default = "default_line")]
        line: u32,
    },
    /// A conflicted file in the state the caller last read, for a merge tool.
    Conflict { path: String, snapshot: String },
}

impl ExternalTarget {
    fn path(&self) -> Option<&str> {
        match self {
            ExternalTarget::Repository {} => None,
            ExternalTarget::Working { path, .. }
            | ExternalTarget::Revision { path, .. }
            | ExternalTarget::Conflict { path, .. } => Some(path),
        }
    }

    fn line(&self) -> u32 {
        match self {
            ExternalTarget::Working { line, .. } | ExternalTarget::Revision { line, .. } => *line,
            ExternalTarget::Repository {} | ExternalTarget::Conflict { .. } => 1,
        }
    }
}

impl Validate for ExternalTarget {
    fn validate(&self) -> Validation {
        if let Some(path) = self.path() {
            check(is_tool_path(path), "tool target path")?;
        }
        match self {
            ExternalTarget::Repository {} => Ok(()),
            ExternalTarget::Working { line, .. } => check((1..=LINE_LIMIT).contains(line), "tool target line"),
            ExternalTarget::Revision { commit_id, line, .. } => {
                check(is_object_id(commit_id), "tool target commit")?;
                check((1..=LINE_LIMIT).contains(line), "tool target line")
            }
            ExternalTarget::Conflict { snapshot, .. } => check(is_snapshot(snapshot), "tool target snapshot"),
        }
    }
}

/// `externalToolRunSchema`: a saved tool, as the caller last saw it, and what to start it on. The
/// request names the tool; it never carries a program or arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalToolRun {
    pub repository_id: String,
    pub tool: ExternalToolSelection,
    pub target: ExternalTarget,
}

impl Validate for ExternalToolRun {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.repository_id), "repository id")?;
        self.tool.validate()?;
        self.target.validate()
    }
}

/// `externalMergeDraftSchema`: what a merge tool left, for review in the conflict editor. It is
/// the value of the operation result of kind `external-merge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalMergeDraft {
    pub path: String,
    /// The conflict state the merge fits: the one read when the tool had closed, provided the file
    /// was still what the tool was given, otherwise the one the tool was started from.
    pub snapshot: String,
    pub content: String,
    /// The file the tool saved. It stays there until the window closes.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "optional")]
    pub kept_path: Option<String>,
}

/// Opens what is at `path` itself for reading: a link is not followed and a pipe does not block.
async fn open_in_place(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    options.open(path).await
}

/// The place of a repository path in the working tree, provided no part of it is a symbolic link
/// and it is a regular file the user may read. Its size does not matter: it is not copied.
async fn working_path(root: &str, path: &str) -> Result<PathBuf> {
    let mut current = PathBuf::from(root);
    for part in path.split('/') {
        current.push(part);
        if tokio::fs::symlink_metadata(&current).await?.file_type().is_symlink() {
            return Err(unavailable("External tools do not follow repository symlinks."));
        }
    }
    if !open_in_place(&current).await?.metadata().await?.is_file() {
        return Err(unavailable("External tools open regular files only."));
    }
    Ok(current)
}

/// The name of a copy: that of the repository's file, whose ending tells the tool what is in it.
/// What a name can do besides naming is left out. A launcher script, a list of recent files or a
/// terminal the tool prints to may take a line break for the end of the name and act on the rest.
fn copy_name(path: &str) -> String {
    let harmless = |character: char| match character {
        '\u{2028}' | '\u{2029}' => '_',
        _ if character.is_control() => '_',
        _ => character,
    };
    basename(path).chars().map(harmless).collect()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The single entry `git ls-tree -z` printed for a path, when it is a regular file: its mode, its
/// object ID and its name.
fn regular_tree_entry(listing: &str) -> Option<(&str, &str, &str)> {
    let record = listing.strip_suffix('\0')?;
    let (header, path) = record.split_once('\t')?;
    let (mode, rest) = header.split_once(' ')?;
    let object_id = rest.strip_prefix("blob ")?;
    let is_hex = |value: &str| value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    ((mode == "100644" || mode == "100755")
        && (40..=64).contains(&object_id.len())
        && is_hex(object_id)
        && !path.is_empty()
        && !path.contains('\0'))
    .then_some((mode, object_id, path))
}

/// The files of one run and the values they give the tool's arguments.
struct Materialized<'a> {
    files: &'a ToolFiles,
    /// The directory of the run, once a file was written.
    directory: Option<RunDirectory>,
    /// The name every copy gets inside the folder of its side.
    name: String,
    values: Vec<(&'static str, String)>,
}

impl Materialized<'_> {
    /// Writes one side as `<directory>/<key>/<name>`, readable and writable by the user only, and
    /// gives it to the tool as `$key`.
    async fn write(&mut self, key: &'static str, bytes: &[u8]) -> Result<PathBuf> {
        let file = self.keep(key, bytes).await?;
        self.set(key, path_text(&file));
        Ok(file)
    }

    /// Writes a file beside the sides that the tool is not told about.
    async fn keep(&mut self, key: &'static str, bytes: &[u8]) -> Result<PathBuf> {
        use tokio::io::AsyncWriteExt;
        let directory = match &mut self.directory {
            Some(directory) => directory,
            None => self.directory.insert(self.files.directory()?),
        };
        let folder = directory.path().join(key);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut private = tokio::fs::DirBuilder::new();
        #[cfg(unix)]
        private.mode(0o700);
        private.create(&folder).await?;
        let file = folder.join(&self.name);
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut output = options.open(&file).await?;
        output.write_all(bytes).await?;
        output.flush().await?;
        Ok(file)
    }

    fn set(&mut self, key: &'static str, value: String) {
        match self.values.iter_mut().find(|(name, _)| *name == key) {
            Some(entry) => entry.1 = value,
            None => self.values.push((key, value)),
        }
    }
}

/// Starts saved external tools.
pub struct ExternalToolService {
    store: Arc<ExternalToolStore>,
    git: SharedRunner,
    files: Arc<ToolFiles>,
}

impl ExternalToolService {
    pub fn new(store: Arc<ExternalToolStore>, git: SharedRunner) -> Self {
        Self {
            store,
            git,
            files: ToolFiles::new(std::env::temp_dir()),
        }
    }

    /// Removes the files of tools whose application was killed. Call it at the start.
    pub fn remove_abandoned_files(&self) {
        self.files.remove_abandoned();
    }

    /// Removes the files kept for a window that is gone.
    pub fn dispose_owner(&self, owner: OwnerId) {
        self.files.release_owner(owner);
    }

    /// Removes every kept file and keeps none from now on.
    pub fn dispose(&self) {
        self.files.close();
    }

    /// Completes when the removals that were started have ended.
    pub fn settled(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let files = Arc::clone(&self.files);
        async move { files.settled().await }
    }

    /// The saved tools, for the list, save and remove requests.
    pub fn store(&self) -> &Arc<ExternalToolStore> {
        &self.store
    }

    /// Runs the selected tool on the target, to its end, as the operation of `owner` behind `handle`.
    ///
    /// Fails before anything is started when the tool's definition changed since the caller saw
    /// it, when the tool does not fit the target, when its program is missing, and when the
    /// target is not (or no longer) what a tool can be given. A tool that was started gives an
    /// outcome that says how it ended. For a merge tool that saved a merge, the outcome carries it as
    /// an `external-merge` result, whatever the tool's exit status; nothing is written or staged here.
    ///
    /// The temporary files of a tool that ran to its end stay until the window closes, and so do those
    /// of a merge tool that was stopped after it had saved; those of any other run are removed before
    /// this returns. That something cannot be removed changes nothing about how the run ended.
    pub async fn run(
        &self,
        owner: OwnerId,
        summary: &RepositorySummary,
        request: &ExternalToolRun,
        handle: &OperationHandle,
    ) -> Result<OperationOutcome> {
        let tools = self.store.list().await?;
        let tool = self.store.matching(&tools, &request.tool)?;
        let target = &request.target;
        let supported = match tool.kind {
            ExternalToolKind::Terminal => matches!(target, ExternalTarget::Repository {}),
            ExternalToolKind::Merge => matches!(target, ExternalTarget::Conflict { .. }),
            ExternalToolKind::Editor | ExternalToolKind::Diff => {
                matches!(target, ExternalTarget::Revision { .. } | ExternalTarget::Working { .. })
            }
        };
        if !supported {
            return Err(unavailable("This tool does not support the selected target."));
        }
        if let Some(problem) = program_problem(&tool.executable).await {
            return Err(unavailable(problem));
        }
        let mut files = Materialized {
            files: &self.files,
            directory: None,
            name: target.path().map_or_else(|| "content".to_owned(), copy_name),
            values: vec![("REPO", summary.path.clone()), ("LINE", target.line().to_string())],
        };
        let conflict = self.materialize(&mut files, summary, tool, target, handle).await?;
        if handle.is_cancelled() {
            return Ok(OperationOutcome::failed("Cancelled before launch.", "").reason(FailureReason::Cancelled));
        }
        let values: Vec<(&str, &str)> = files
            .values
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let args = expand_tool_arguments(tool.kind, &tool.args, &values)?;
        handle.set_command(&tool.name);
        let started = Instant::now();
        let is_terminal = tool.kind == ExternalToolKind::Terminal;
        let run = run_interactive_program(&tool.executable, &args, &summary.path, is_terminal, handle).await;
        let ended = match (&run.end, &conflict) {
            (InteractiveEnd::NotStarted(_), _) | (InteractiveEnd::Cancelled, None) => return Ok(tool_outcome(run)),
            (InteractiveEnd::Exited(_), None) => Ended::nothing_saved(tool_outcome(run)),
            (InteractiveEnd::Cancelled, Some(conflict)) => {
                let ended = match conflict {
                    Given::Draft(conflict) => stopped_merge(conflict, run).await?,
                    Given::InPlace(conflict) => stopped_merge_in_place(conflict, run).await,
                };
                if !ended.merge_saved {
                    return Ok(ended.outcome);
                }
                ended
            }
            (InteractiveEnd::Exited(_), Some(Given::Draft(conflict))) => {
                self.merge_outcome(summary, conflict, run, started.elapsed(), handle)
                    .await?
            }
            (InteractiveEnd::Exited(_), Some(Given::InPlace(conflict))) => {
                self.merge_in_place_outcome(summary, conflict, run, started.elapsed())
                    .await
            }
        };
        if let Some(directory) = files.directory.take() {
            self.files.keep(owner, directory, ended.merge_saved).await;
        }
        Ok(ended.outcome)
    }

    /// What became of a merge whose tool has ended. What was saved decides, not the exit status: tools
    /// differ in what a status means, and a person who saved has merged. A file that is byte for byte
    /// what the tool was given was not merged, whatever the status says.
    ///
    /// The conflict is read again: the repository was free while the tool was open. A merge whose
    /// conflict changed is still returned, since it may be long work, but as one that needs a
    /// comparison: its snapshot is the old one, which no resolution is accepted for.
    async fn merge_outcome(
        &self,
        summary: &RepositorySummary,
        conflict: &GivenConflict,
        run: InteractiveRun,
        took: Duration,
        handle: &OperationHandle,
    ) -> Result<Ended> {
        let mut notes = run_notes(&run);
        let content = match read_merge(&conflict.output).await {
            Ok(content) if content == conflict.file.result.content => return Ok(merge_not_saved(run, took)),
            Ok(content) => content,
            Err(Unusable::Nothing(message)) => {
                let message = format!("{message}{notes}");
                return Ok(Ended::nothing_saved(OperationOutcome::failed(message, run.output)));
            }
            Err(Unusable::Unreadable(message)) => {
                let message = format!("{message}{}{notes}", kept_at(&conflict.output));
                return Ok(Ended::merge_saved(OperationOutcome::failed(message, run.output)));
            }
        };
        if has_conflict_markers(&content) {
            notes.insert_str(0, " It still contains conflict markers.");
        }
        let context = conflict_context(summary);
        let now = read_conflict_state(&*self.git, &context, Some(&conflict.path));
        let now = tokio::select! {
            now = now => now,
            // Reading it again is not worth making the user wait who cancels now.
            () = handle.cancel.cancelled() => Err(GitError::Cancelled.into()),
        };
        let (snapshot, problem) = match now {
            Ok(now) if now.selected.as_ref().is_some_and(|file| conflict.is_still(file)) => (now.snapshot, None),
            Ok(_) => (conflict.snapshot.clone(), Some(MERGE_OF_CHANGED_CONFLICT)),
            Err(error) if is_no_conflict(&error) => (conflict.snapshot.clone(), Some(MERGE_WITHOUT_CONFLICT)),
            Err(_) => (conflict.snapshot.clone(), Some(MERGE_UNCHECKED)),
        };
        let draft = conflict.draft(snapshot, content)?;
        let outcome = match problem {
            None => OperationOutcome::succeeded(format!("{MERGE_READY}{notes}"), run.output),
            Some(problem) => {
                let message = format!("{problem}{}{notes}", kept_at(&conflict.output));
                let outcome = OperationOutcome::failed(message, run.output);
                // The user need not wait for the check; where the merge is must be said all the same.
                if handle.is_cancelled() {
                    outcome.reason(FailureReason::Cancelled)
                } else {
                    outcome
                }
            }
        };
        Ok(Ended::merge_saved(outcome.result(draft)))
    }

    /// What became of a merge made in the working file. As for a draft, what was saved decides.
    async fn merge_in_place_outcome(
        &self,
        summary: &RepositorySummary,
        conflict: &GivenWorkingFile,
        run: InteractiveRun,
        took: Duration,
    ) -> Ended {
        let state = conflict.state().await;
        if state == WorkingFileState::Unchanged {
            return merge_not_saved(run, took);
        }
        let now = read_conflict_state(&*self.git, &conflict_context(summary), Some(&conflict.path)).await;
        let markers = now.as_ref().ok().and_then(|now| {
            let file = now.selected.as_ref()?;
            (file.result.state != RepositoryConflictContentState::Unavailable
                && file.refusals.as_ref()?.working.is_some())
            .then_some(())
        });
        let message = match &now {
            _ if state == WorkingFileState::Gone => MERGE_IN_PLACE_GONE,
            Err(error) if is_no_conflict(error) => MERGE_IN_PLACE_RESOLVED,
            _ if markers.is_some() => MERGE_IN_PLACE_MARKERS,
            _ => MERGE_IN_PLACE,
        };
        let succeeded = message == MERGE_IN_PLACE;
        let message = format!("{message}{}{}", conflict.original_at(), run_notes(&run));
        Ended::merge_saved(if succeeded {
            OperationOutcome::succeeded(message, run.output)
        } else {
            OperationOutcome::failed(message, run.output)
        })
    }

    /// The Git reads of a run: bounded, stopped with the operation, and never fetching an object
    /// a partial clone does not have.
    fn options(&self, summary: &RepositorySummary, handle: &OperationHandle) -> RunOptions {
        RunOptions::new(&summary.path)
            .timeout_ms(GIT_TIMEOUT_MS)
            .cancel(Some(handle.cancel.clone()))
            .env("GIT_NO_LAZY_FETCH", "1")
    }

    /// The content of a blob of a regular file, or nothing for a side that does not exist.
    async fn blob(&self, options: &RunOptions, id: Option<&str>, mode: Option<&str>) -> Result<Vec<u8>> {
        self.blob_within(options, id, mode, LIMIT, "External tools support blobs up to 8 MiB.")
            .await
    }

    async fn blob_within(
        &self,
        options: &RunOptions,
        id: Option<&str>,
        mode: Option<&str>,
        limit: u64,
        too_large: &str,
    ) -> Result<Vec<u8>> {
        let Some(id) = id else {
            return Ok(Vec::new());
        };
        if !matches!(mode, Some("100644" | "100755")) {
            return Err(unavailable(
                "Symlinks and submodules are not external-tool file targets.",
            ));
        }
        let git: &dyn GitRun = &*self.git;
        let reported = git.run(&git_args!["cat-file", "-s", id], options.clone()).await?.text();
        let reported = reported.trim();
        // An empty answer counts as zero, as it does for the conversion this replaces.
        let size = if reported.is_empty() {
            Some(0)
        } else {
            reported.parse::<u64>().ok()
        };
        if !size.is_some_and(|size| size <= limit) {
            return Err(unavailable(too_large));
        }
        Ok(git
            .run(
                &git_args!["cat-file", "blob", id],
                options.clone().max_output_bytes(limit as usize),
            )
            .await?
            .stdout)
    }

    /// Writes what the tool is given and records it in `files`. For a merge tool, returns what its
    /// output is compared with.
    async fn materialize(
        &self,
        files: &mut Materialized<'_>,
        summary: &RepositorySummary,
        tool: &ExternalTool,
        target: &ExternalTarget,
        handle: &OperationHandle,
    ) -> Result<Option<Given>> {
        let git: &dyn GitRun = &*self.git;
        let options = self.options(summary, handle).max_output_bytes(LIMIT as usize);
        match target {
            ExternalTarget::Repository {} => {}
            ExternalTarget::Revision { path, commit_id, .. } => {
                let cwd = Path::new(&summary.path);
                if tool.kind == ExternalToolKind::Diff {
                    let Some(change) = read_commit_change(git, cwd, commit_id, path).await? else {
                        return Err(unavailable("Select a changed file for an external diff."));
                    };
                    let old = self
                        .blob(&options, change.old_object_id.as_deref(), change.old_mode.as_deref())
                        .await?;
                    files.write("REMOTE", &old).await?;
                    let new = self
                        .blob(&options, change.new_object_id.as_deref(), change.new_mode.as_deref())
                        .await?;
                    files.write("LOCAL", &new).await?;
                } else {
                    ensure_commit(git, cwd, commit_id).await?;
                    let listing = git
                        .run(
                            &git_args![
                                "--literal-pathspecs",
                                "ls-tree",
                                "-z",
                                commit_id.as_str(),
                                "--",
                                path.as_str()
                            ],
                            options.clone(),
                        )
                        .await?
                        .text();
                    let Some((mode, object_id, _)) =
                        regular_tree_entry(&listing).filter(|(_, _, listed)| *listed == path.as_str())
                    else {
                        return Err(unavailable(
                            "That revision does not contain a regular file at this path.",
                        ));
                    };
                    let content = self.blob(&options, Some(object_id), Some(mode)).await?;
                    files.write("LOCAL", &content).await?;
                }
            }
            ExternalTarget::Working { path, area, .. } => {
                let Some(worktree) = summary.worktree_path.as_deref() else {
                    return Err(unavailable("This tool requires a working tree."));
                };
                if tool.kind == ExternalToolKind::Editor {
                    let listing = git
                        .run(
                            &git_args![
                                "--literal-pathspecs",
                                "ls-files",
                                "--cached",
                                "--others",
                                "--exclude-standard",
                                "-z",
                                "--",
                                path.as_str()
                            ],
                            options.clone(),
                        )
                        .await?
                        .text();
                    if !listing.split('\0').any(|listed| listed == path.as_str()) {
                        return Err(unavailable("The selected file is no longer available."));
                    }
                    // An editor is given the working file itself: what it saves is the user's edit.
                    files.set("LOCAL", path_text(&working_path(worktree, path).await?));
                } else {
                    // A deletion that is staged is in no list of files, only among the changes.
                    let state = read_working_changes(
                        git,
                        ReadWorkingChangesInput::new(summary.id.clone(), worktree).untracked(true),
                    )
                    .await?;
                    let Some(selected) = state
                        .area(area.area())
                        .iter()
                        .find(|entry| entry.path == *path && entry.status != RepositoryWorkingChangeStatus::Unmerged)
                    else {
                        return Err(unavailable(
                            "This file changed or is conflicted. Refresh Local Changes or use the conflict editor.",
                        ));
                    };
                    let mut args = git_args![
                        "--literal-pathspecs",
                        "diff",
                        "--raw",
                        "--no-abbrev",
                        "-z",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--find-renames",
                    ];
                    if *area == ExternalWorkingArea::Staged {
                        args.push("--cached".to_owned());
                    }
                    args.push("--".to_owned());
                    args.push(path.clone());
                    if let Some(previous) = &selected.previous_path {
                        args.push(previous.clone());
                    }
                    let changes = parse_raw_changes(&git.run(&args, options.clone()).await?.stdout)?;
                    let change = changes.iter().find(|entry| entry.path == *path);
                    if change.is_none() && *area != ExternalWorkingArea::Untracked {
                        return Err(unavailable(
                            "This file has no changes on the selected side. Refresh Local Changes.",
                        ));
                    }
                    let old = self
                        .blob(
                            &options,
                            change.and_then(|change| change.old_object_id.as_deref()),
                            change.and_then(|change| change.old_mode.as_deref()),
                        )
                        .await?;
                    files.write("REMOTE", &old).await?;
                    if *area == ExternalWorkingArea::Staged {
                        let new = self
                            .blob(
                                &options,
                                change.and_then(|change| change.new_object_id.as_deref()),
                                change.and_then(|change| change.new_mode.as_deref()),
                            )
                            .await?;
                        files.write("LOCAL", &new).await?;
                    } else if change.is_some_and(|change| change.status == RepositoryCommitChangeStatus::Deleted) {
                        files.write("LOCAL", &[]).await?;
                    } else {
                        // The working file itself, as `git difftool` gives it: whoever takes a line over
                        // or corrects one while comparing edits the file and not a copy that goes away.
                        files.set("LOCAL", path_text(&working_path(worktree, path).await?));
                    }
                }
            }
            ExternalTarget::Conflict { path, snapshot } => {
                let state = read_conflict_state(git, &conflict_context(summary), Some(path)).await?;
                if state.snapshot != *snapshot {
                    return Err(Error::stale_snapshot(
                        "The conflict changed. Refresh the conflict editor.",
                    ));
                }
                let Some(file) = &state.selected else {
                    return Err(unavailable(NO_LONGER_CONFLICTED));
                };
                if let Some(refusal) = file.refusals.as_ref().and_then(|refusals| refusals.tool.as_deref()) {
                    return Err(unavailable(refusal));
                }
                let readable =
                    |content: &RepositoryConflictContent| content.state == RepositoryConflictContentState::Text;
                let reviewable = file.kind == RepositoryConflictKind::Text
                    && readable(&file.result)
                    && [
                        (&file.stages.base, &file.base),
                        (&file.stages.ours, &file.ours),
                        (&file.stages.theirs, &file.theirs),
                    ]
                    .iter()
                    .all(|&(stage, content)| stage.object_id.is_none() || readable(content));
                if !reviewable {
                    let given = self.give_working_file(files, summary, file, &options).await?;
                    return Ok(Some(Given::InPlace(given)));
                }
                files.write("BASE", file.base.content.as_bytes()).await?;
                files.write("LOCAL", file.ours.content.as_bytes()).await?;
                files.write("REMOTE", file.theirs.content.as_bytes()).await?;
                let output = files.write("MERGED", file.result.content.as_bytes()).await?;
                return Ok(Some(Given::Draft(Box::new(GivenConflict {
                    path: path.clone(),
                    snapshot: snapshot.clone(),
                    file: file.clone(),
                    output,
                }))));
            }
        }
        Ok(None)
    }

    /// Gives a merge tool the exact bytes of the versions, and the working file itself to save to.
    async fn give_working_file(
        &self,
        files: &mut Materialized<'_>,
        summary: &RepositorySummary,
        file: &RepositoryConflictFile,
        options: &RunOptions,
    ) -> Result<GivenWorkingFile> {
        let working = working_path(&summary.path, &file.path).await?;
        let original = read_at_most(&working, TOOL_LIMIT).await?;
        if original.len() as u64 > TOOL_LIMIT {
            return Err(unavailable(TOOL_TOO_LARGE));
        }
        if is_binary(&original) {
            return Err(unavailable(TOOL_BINARY));
        }
        for (key, stage) in [
            ("BASE", &file.stages.base),
            ("LOCAL", &file.stages.ours),
            ("REMOTE", &file.stages.theirs),
        ] {
            let (id, mode) = (stage.object_id.as_deref(), stage.mode.as_deref());
            let bytes = self.blob_within(options, id, mode, TOOL_LIMIT, TOOL_TOO_LARGE).await?;
            if is_binary(&bytes) {
                return Err(unavailable(TOOL_BINARY));
            }
            files.write(key, &bytes).await?;
        }
        let kept = files.keep("ORIGINAL", &original).await?;
        files.set("MERGED", path_text(&working));
        Ok(GivenWorkingFile {
            path: file.path.clone(),
            working,
            original,
            kept,
        })
    }
}

fn conflict_context(summary: &RepositorySummary) -> ConflictContext<'_> {
    ConflictContext {
        repository_id: &summary.id,
        cwd: Path::new(&summary.path),
        git_dir: Path::new(&summary.git_dir),
    }
}

/// What a merge tool was given.
enum Given {
    /// Copies. What it saves is returned for review.
    Draft(Box<GivenConflict>),
    /// Copies of the versions, and the working file itself.
    InPlace(GivenWorkingFile),
}

/// The working file a merge tool saves to.
struct GivenWorkingFile {
    /// The path in the repository.
    path: String,
    working: PathBuf,
    /// What the file held before, and where a copy of it is.
    original: Vec<u8>,
    kept: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkingFileState {
    Unchanged,
    Changed,
    Gone,
}

impl GivenWorkingFile {
    async fn state(&self) -> WorkingFileState {
        match read_at_most(&self.working, self.original.len() as u64).await {
            Ok(bytes) if bytes == self.original => WorkingFileState::Unchanged,
            Ok(_) => WorkingFileState::Changed,
            Err(_) => WorkingFileState::Gone,
        }
    }

    fn original_at(&self) -> String {
        format!(
            " Until this window closes the file as it was before is {}.",
            path_text(&self.kept)
        )
    }
}

/// What a merge tool was given copies of, and where it saves.
struct GivenConflict {
    path: String,
    /// The conflict state the tool was started from.
    snapshot: String,
    /// The conflicted file. Its result is what the tool found in its output file.
    file: RepositoryConflictFile,
    output: PathBuf,
}

impl GivenConflict {
    /// Whether `now` is what the tool was given. Other conflicted files play no part, although they
    /// do in the snapshot: resolving one must not spoil the merge of another.
    fn is_still(&self, now: &RepositoryConflictFile) -> bool {
        self.file.kind == now.kind
            && self.file.stages == now.stages
            && self.file.base == now.base
            && self.file.ours == now.ours
            && self.file.theirs == now.theirs
            && self.file.result == now.result
    }

    fn draft(&self, snapshot: String, content: String) -> Result<OperationResult> {
        OperationResult::new(
            "external-merge",
            &ExternalMergeDraft {
                path: self.path.clone(),
                snapshot,
                content,
                kept_path: Some(path_text(&self.output)),
            },
        )
    }
}

/// How a run ended whose files are kept.
struct Ended {
    outcome: OperationOutcome,
    /// Whether the files hold a merge, which is the user's work and not a copy.
    merge_saved: bool,
}

impl Ended {
    fn nothing_saved(outcome: OperationOutcome) -> Self {
        Self {
            outcome,
            merge_saved: false,
        }
    }

    fn merge_saved(outcome: OperationOutcome) -> Self {
        Self {
            outcome,
            merge_saved: true,
        }
    }
}

/// How a tool that only shows files or edits them in place ended.
fn tool_outcome(run: InteractiveRun) -> OperationOutcome {
    let mut outcome = match run.end {
        InteractiveEnd::NotStarted(message) => OperationOutcome::failed(message, run.output),
        InteractiveEnd::Cancelled => {
            OperationOutcome::failed("The tool was stopped.", run.output).reason(FailureReason::Cancelled)
        }
        InteractiveEnd::Exited(Some(0)) => OperationOutcome::succeeded("Command completed.", run.output),
        InteractiveEnd::Exited(code) => OperationOutcome::failed(
            format!("Command exited with status {}.", shown_status(code)),
            run.output,
        ),
    };
    if run.output_cut {
        outcome.message.push_str(OUTPUT_CUT);
    }
    outcome
}

/// What is added to the message of a merge about the run itself.
fn run_notes(run: &InteractiveRun) -> String {
    let mut notes = String::new();
    if let InteractiveEnd::Exited(code) = run.end {
        if code != Some(0) {
            notes.push_str(&format!(" The tool exited with status {}.", shown_status(code)));
        }
    }
    if run.output_cut {
        notes.push_str(OUTPUT_CUT);
    }
    notes
}

/// A merge tool that left its output file as it was given it.
fn merge_not_saved(run: InteractiveRun, took: Duration) -> Ended {
    let handed_over = if run.end == InteractiveEnd::Exited(Some(0)) && took < MOMENT {
        MERGE_HANDED_OVER
    } else {
        ""
    };
    let message = format!("{MERGE_NOT_SAVED}{handed_over}{}", run_notes(&run));
    Ended::nothing_saved(OperationOutcome::failed(message, run.output))
}

fn is_no_conflict(error: &Error) -> bool {
    error
        .downcast_ref::<ConflictRequestError>()
        .is_some_and(|refusal| refusal.message == NO_LONGER_CONFLICTED)
}

/// Where the user finds a merge that cannot simply be reviewed.
fn kept_at(path: &Path) -> String {
    format!(" Until this window closes the saved file is {}.", path_text(path))
}

/// Why there is no merge that can be reviewed.
enum Unusable {
    /// Nothing was saved.
    Nothing(&'static str),
    /// The file the tool left is not something the conflict editor can show.
    Unreadable(String),
}

/// The content of a regular file, up to one byte more than `limit`: a longer result says that there
/// is more. The size is taken from what was read, because a file can grow after it was looked at.
async fn read_at_most(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let file = open_in_place(path).await?;
    if !file.metadata().await?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

/// Reads what a merge tool left in its output file.
async fn read_merge(output: &Path) -> std::result::Result<String, Unusable> {
    use tokio::io::AsyncReadExt;
    let unreadable =
        |error: std::io::Error| Unusable::Unreadable(format!("The merge the tool saved could not be read: {error}."));
    let file = match open_in_place(output).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Unusable::Nothing(MERGE_DELETED)),
        // A link at its place is not opened; Unix has no error kind of its own for that.
        Err(_)
            if tokio::fs::symlink_metadata(output)
                .await
                .is_ok_and(|details| !details.is_file()) =>
        {
            return Err(Unusable::Nothing(MERGE_REPLACED));
        }
        Err(error) => return Err(unreadable(error)),
    };
    if !file.metadata().await.map_err(unreadable)?.is_file() {
        return Err(Unusable::Nothing(MERGE_REPLACED));
    }
    // The size is taken from what was read: the file may have grown since it was looked at.
    let mut bytes = Vec::new();
    file.take(MERGE_OUTPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(unreadable)?;
    if bytes.len() as u64 > MERGE_OUTPUT_LIMIT {
        return Err(Unusable::Unreadable(MERGE_TOO_LARGE.to_owned()));
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|content| !content.contains('\0'))
        .ok_or_else(|| Unusable::Unreadable(MERGE_NOT_TEXT.to_owned()))
}

/// What is left when a merge tool was stopped. A merge that had been saved by then is returned: a
/// tool that never seems to end may have to be cancelled although the work in it is done. The
/// operation cuts a long message, so where the merge is goes to its output too.
async fn stopped_merge(conflict: &GivenConflict, run: InteractiveRun) -> Result<Ended> {
    let mut outcome = tool_outcome(run);
    match read_merge(&conflict.output).await {
        Ok(content) if content != conflict.file.result.content => {
            if !outcome.output.is_empty() && !outcome.output.ends_with('\n') {
                outcome.output.push('\n');
            }
            outcome.message = format!(
                "A merge was saved before the tool was stopped.{}",
                kept_at(&conflict.output)
            );
            outcome.output.push_str(&outcome.message);
            outcome.output.push('\n');
            let draft = conflict.draft(conflict.snapshot.clone(), content)?;
            Ok(Ended::merge_saved(outcome.result(draft)))
        }
        _ => Ok(Ended::nothing_saved(outcome)),
    }
}

/// What is left when a tool was stopped that merged in the working file.
async fn stopped_merge_in_place(conflict: &GivenWorkingFile, run: InteractiveRun) -> Ended {
    let mut outcome = tool_outcome(run);
    if conflict.state().await == WorkingFileState::Unchanged {
        return Ended::nothing_saved(outcome);
    }
    outcome.message = format!("{MERGE_IN_PLACE_STOPPED}{}", conflict.original_at());
    Ended::merge_saved(outcome)
}

/// Why `executable` cannot be started, as far as its file tells, in words the user can act on.
///
/// The settings only accept an absolute path, but their file can be edited by hand. A bare name is
/// looked up like the start does it, and any other relative path would lead into the repository.
async fn program_problem(executable: &str) -> Option<&'static str> {
    let path = PathBuf::from(executable);
    if !path.is_absolute() {
        if path.file_name() != Some(path.as_os_str()) {
            return Some(PROGRAM_PATH_RELATIVE);
        }
        return (!is_on_search_path(executable).await).then_some(PROGRAM_NOT_FOUND);
    }
    let looked = tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
        Ok(details) if details.is_dir() => Some(PROGRAM_IS_FOLDER),
        Ok(details) if !details.is_file() || !may_execute(&path) => Some(PROGRAM_NOT_EXECUTABLE),
        Ok(_) => None,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some(PROGRAM_MISSING),
        Err(_) => Some(PROGRAM_OUT_OF_REACH),
    });
    // Without an answer, starting it tells.
    looked.await.unwrap_or(None)
}

#[cfg(unix)]
fn may_execute(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

/// Elsewhere there is no such permission: every regular file counts.
#[cfg(not(unix))]
fn may_execute(_path: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests;
