//! Changing the submodules of a repository.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::overwritten::refuse_overwriting;
use super::read::{read_child_head, read_sources};
use super::unregistered::{exists, NewClone};
use super::{
    is_safe_submodule_path, read_options, read_submodule_context, resolve, safe_directory_path,
    ApplySubmoduleActionInput, RepositorySubmodule, RepositorySubmoduleAction, RepositorySubmoduleActionKind,
    RepositorySubmoduleActionResult, RepositorySubmoduleContext, RepositorySubmoduleFailureReason,
    RepositorySubmoduleState, StaleSubmoduleSnapshotError, SubmoduleActionError, READ_OUTPUT_LIMIT,
};
use crate::error::{Error, GitError, Result};
use crate::git::{redact_url_credentials, sanitize_git_output, AuthPolicy, CommandResult, GitRun, RunOptions};
use crate::git_args;
use crate::repositories::network::ProgressCollector;
use crate::repositories::remote::{remote_url_problem, RemoteUrlProblem};
use crate::repositories::topology_paths::{
    find_unrelated_repository, RepositorySearch, SearchObstacle, REPOSITORY_SEARCH_TIMEOUT,
};
use crate::repositories::unfinished_clone::Leftover;
use crate::text::truncate_utf16;

const MUTATION_TIMEOUT_MS: u64 = 10 * 60_000;
const MUTATION_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 64 * 1024;
const MESSAGE_LIMIT: usize = 512;
pub(super) const BLOCKED_PATH_LIMIT: usize = 200;
const FAILED_AFTERWARDS: &str = " The change is complete, but Git or a hook reported a failure.";
const NOT_READ_AGAIN: &str = " The submodule list could not be read again. Refresh it.";

/// A refusal decided before any command that changes something.
pub(super) struct Refusal {
    pub(super) reason: RepositorySubmoduleFailureReason,
    pub(super) message: String,
    pub(super) paths: Vec<String>,
}

impl Refusal {
    fn new(reason: RepositorySubmoduleFailureReason, message: impl Into<String>, paths: &[&str]) -> Self {
        Self {
            reason,
            message: message.into(),
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        }
    }
}

/// What the commands of an action came to, before the layout is read again.
struct Execution {
    /// Output of the first command, or of the one that failed.
    output: String,
    /// The first command wrote something to standard output.
    printed: bool,
    /// Why the action stopped, if it did.
    failure: Option<Error>,
}

impl Execution {
    fn failed(error: Error) -> Self {
        let output = error.git_command().map_or_else(String::new, |command| {
            output_text(&command.stdout_text(), &command.stderr)
        });
        Self {
            output,
            printed: false,
            failure: Some(error),
        }
    }
}

/// Applies one explicit submodule action and returns a fresh read for the renderer.
///
/// Call it inside the repository's mutation queue: the layout is read again and compared with the
/// reviewed snapshot first. A refusal and a failure of Git are both
/// [`RepositorySubmoduleActionResult::Blocked`]; see there for what that does not promise.
///
/// What happened is decided from the repository, not from Git's words or its exit status alone.
/// When Git reports a failure after the work is done, as it does for a failing `post-checkout`
/// hook in the child, the result is `Applied` and its message says so. When nothing changed, the
/// message does not claim that something did.
///
/// The error is [`StaleSubmoduleSnapshotError`] when the layout changed, the cancellation or
/// timeout of a command (Git's partial state stays, and an update resumes it), or the failure of
/// the first read or of a filesystem check.
///
/// A clone that did not get as far as being registered is no such state. It is removed again.
pub async fn apply_submodule_action(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
) -> Result<RepositorySubmoduleActionResult> {
    let before = read_submodule_context(runner, &input.repository).await?;
    apply_to_submodule_context(runner, input, before).await
}

/// [`apply_submodule_action`] for a caller that has just read the layout itself, inside the same
/// turn of the mutation queue.
pub async fn apply_to_submodule_context(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
    before: RepositorySubmoduleContext,
) -> Result<RepositorySubmoduleActionResult> {
    let root = &input.repository.cwd;
    if before.snapshot != input.snapshot {
        return Err(StaleSubmoduleSnapshotError.into());
    }
    let action = &input.action;
    let selected = action
        .submodule_id()
        .and_then(|id| before.submodules.iter().find(|item| item.id == id));
    if let Some(refusal) = review(root, action, selected, &before).await? {
        return Ok(blocked(action.kind(), refusal, before, String::new()));
    }
    if let Some(refusal) = refuse_program(runner, root, action, selected).await? {
        return Ok(blocked(action.kind(), refusal, before, String::new()));
    }
    let cwd = match selected {
        Some(submodule) => resolve(root, &submodule.owner_path),
        None => root.clone(),
    };
    let path = match (action, selected) {
        (RepositorySubmoduleAction::Add { path, .. }, _) => path.clone(),
        (_, Some(submodule)) => submodule.path.clone(),
        _ => String::new(),
    };
    let target = resolve(root, &path);
    let existed = exists(&target).await;
    let had_repository = exists(&target.join(".git")).await;
    let new_clone = match action {
        RepositorySubmoduleAction::Add { path, .. } => NewClone::at(runner, root, path).await,
        _ => None,
    };
    // When the list is not whole, nobody knows whether the submodule is missing from it.
    let unregistered = |context: &RepositorySubmoduleContext| {
        !context.truncated && !context.submodules.iter().any(|item| item.path == path)
    };

    let mut examined = Ok(None);
    if let (
        RepositorySubmoduleAction::Init { recursive, .. } | RepositorySubmoduleAction::Update { recursive, .. },
        Some(commit),
    ) = (
        action,
        selected.and_then(|submodule| submodule.revisions.index.as_deref()),
    ) {
        examined = refuse_overwriting(runner, input, &path, commit, *recursive).await;
    }
    let execution = match examined {
        Ok(None) => execute(runner, input, &cwd, &before).await,
        Ok(Some(refusal)) => return Ok(blocked(action.kind(), refusal, before, String::new())),
        Err(error) => Execution::failed(error),
    };
    if let Some(error) = execution
        .failure
        .as_ref()
        .filter(|error| error.is_cancelled() || error.is_timeout())
    {
        if let Some(clone) = &new_clone {
            let context = read_submodule_context(runner, &input.repository).await;
            if context.is_ok_and(|context| unregistered(&context)) {
                clone.remove(runner, root).await;
            }
        }
        return Err(match error.is_cancelled() {
            true => GitError::Cancelled.into(),
            false => GitError::Timeout.into(),
        });
    }
    let output = execution.output;
    let reread = read_submodule_context(runner, &input.repository).await;
    let applied = |message: String, context| RepositorySubmoduleActionResult::Applied {
        repository_id: input.repository.repository_id.clone(),
        kind: action.kind(),
        message: truncate_utf16(&message, MESSAGE_LIMIT).to_owned(),
        output: output.clone(),
        context,
    };

    let Some(error) = execution.failure else {
        return Ok(match reread {
            Ok(context) => {
                let message = success_message(action, &path, execution.printed, &before, &context);
                applied(message, context)
            }
            // The action is done. Its snapshot is out of date, so a next action asks for a refresh.
            Err(_) => applied(format!("{}{NOT_READ_AGAIN}", action_message(action)), before),
        });
    };
    let Ok(context) = reread else {
        let refusal = Refusal {
            reason: RepositorySubmoduleFailureReason::Other,
            message: failure_message(action, NOT_READ_AGAIN, &output),
            paths: Vec::new(),
        };
        return Ok(blocked(action.kind(), refusal, before, output));
    };

    let left = match &new_clone {
        Some(clone) if unregistered(&context) => clone.remove(runner, root).await,
        _ => Leftover::Nothing,
    };
    let refused = if error.is_git_command() {
        refused_local_source(runner, root, action, &path, &context).await
    } else {
        None
    };
    // The selected submodule itself is done, whatever became of the ones in it.
    let selected_done = match action {
        RepositorySubmoduleAction::Add { .. } => context.submodules.iter().any(|item| item.path == path),
        RepositorySubmoduleAction::Init { .. } | RepositorySubmoduleAction::Update { .. } => {
            !in_place(&before, &path, false) && in_place(&context, &path, false)
        }
        _ => false,
    };
    if let Some(refused) = refused {
        let message = format!(
            "Git does not allow submodule '{}' to be fetched from a local path. If you trust that source, set protocol.file.allow to always in your global Git configuration and update it again.",
            truncate_utf16(&refused, 100)
        );
        if selected_done && refused != path {
            return Ok(applied(format!("{}, but {message}", done_so_far(action)), context));
        }
        let refusal = Refusal {
            reason: RepositorySubmoduleFailureReason::Other,
            message,
            paths: vec![refused],
        };
        return Ok(blocked(action.kind(), refusal, context, output));
    }

    // The command may have changed something before it failed.
    let mut note = "";
    match action {
        RepositorySubmoduleAction::Add { .. } => {
            if selected_done {
                let message = if in_place(&context, &path, true) {
                    format!("{}{FAILED_AFTERWARDS}", action_message(action))
                } else {
                    format!(
                        "{}, but not everything in it could be initialized. Update it to try again.",
                        done_so_far(action)
                    )
                };
                return Ok(applied(message, context));
            }
            if left == Leftover::Removed {
                note = " What was cloned to that path was removed again.";
            } else if !had_repository && exists(&target.join(".git")).await {
                note = " The repository was cloned to that path, but it is not registered as a submodule.";
            }
        }
        RepositorySubmoduleAction::Init { recursive, .. } | RepositorySubmoduleAction::Update { recursive, .. } => {
            // When everything was in place before, nothing shows that this command did its work.
            if !in_place(&before, &path, *recursive) && in_place(&context, &path, *recursive) {
                let message = format!("{}{FAILED_AFTERWARDS}", action_message(action));
                return Ok(applied(message, context));
            }
            if selected_done {
                let message = format!(
                    "{}, but not everything in it could be updated. Update it to try again.",
                    done_so_far(action)
                );
                return Ok(applied(message, context));
            }
        }
        RepositorySubmoduleAction::Remove { .. } => {
            let recorded = |context: &RepositorySubmoduleContext| {
                context
                    .submodules
                    .iter()
                    .any(|item| item.path == path && item.revisions.index.is_some())
            };
            if recorded(&before) && !recorded(&context) && !exists(&target).await {
                let message = format!("{}{FAILED_AFTERWARDS}", action_message(action));
                return Ok(applied(message, context));
            }
        }
        RepositorySubmoduleAction::Sync { .. } => {}
    }
    let reason = if error.downcast_ref::<SubmoduleActionError>().is_some() {
        RepositorySubmoduleFailureReason::InvalidPath
    } else if action.kind() == RepositorySubmoduleActionKind::Add {
        // Git adds an existing directory only when it is a repository of its own.
        if (existed && !had_repository) || is_tracked(runner, root, &path).await {
            RepositorySubmoduleFailureReason::Exists
        } else {
            RepositorySubmoduleFailureReason::Other
        }
    } else {
        failure_reason(&path, &before, &context)
    };
    let refusal = Refusal {
        reason,
        message: failure_message(action, note, &output),
        paths: match action {
            RepositorySubmoduleAction::Add { path, .. } => vec![path.clone()],
            _ => Vec::new(),
        },
    };
    Ok(blocked(action.kind(), refusal, context, output))
}

/// Refuses a submodule whose URL names a program instead of a repository, such as `ext::`. Git would
/// refuse the clone as well, but only after it has recorded that URL in the user's configuration.
/// A submodule that is there already is not cloned, so only `sync` would record it.
async fn refuse_program(
    runner: &dyn GitRun,
    root: &Path,
    action: &RepositorySubmoduleAction,
    selected: Option<&RepositorySubmodule>,
) -> Result<Option<Refusal>> {
    let Some(submodule) = selected else {
        return Ok(None);
    };
    let url = match action {
        RepositorySubmoduleAction::Sync { .. } => Some(submodule.url.clone()),
        RepositorySubmoduleAction::Init { .. } | RepositorySubmoduleAction::Update { .. } if !submodule.initialized => {
            let sources = read_sources(runner, &resolve(root, &submodule.owner_path)).await?;
            sources
                .into_iter()
                .find(|(path, _)| *path == submodule.relative_path)
                .map(|(_, url)| url)
        }
        _ => None,
    };
    if url.as_deref().and_then(remote_url_problem) != Some(RemoteUrlProblem::Transport) {
        return Ok(None);
    }
    let message = format!(
        "The URL of submodule '{}' makes Git run a program instead of contacting a repository, so this application does not use it. Correct the URL in .gitmodules.",
        truncate_utf16(&submodule.path, 200)
    );
    Ok(Some(Refusal::new(
        RepositorySubmoduleFailureReason::Other,
        message,
        &[&submodule.path],
    )))
}

/// The first submodule the failed command had to fetch from a local path although the user's
/// configuration does not allow that.
///
/// Decided from the state after the failure: the submodule is still not checked out, or still
/// lacks its recorded commit; its source is a local path; and the configuration Git goes by does
/// not say `always`. Git ignores the owning repository's own configuration for a clone, and goes
/// by the child's for a fetch.
async fn refused_local_source(
    runner: &dyn GitRun,
    root: &Path,
    action: &RepositorySubmoduleAction,
    path: &str,
    context: &RepositorySubmoduleContext,
) -> Option<String> {
    let recursive = match action {
        RepositorySubmoduleAction::Add { recursive, .. }
        | RepositorySubmoduleAction::Init { recursive, .. }
        | RepositorySubmoduleAction::Update { recursive, .. } => *recursive,
        _ => return None,
    };
    for item in &context.submodules {
        if item.path != path && !(recursive && is_below(&item.path, path)) {
            continue;
        }
        let source = if !item.initialized {
            let owner = resolve(root, &item.owner_path);
            let sources = read_sources(runner, &owner).await.ok()?;
            let source = sources.into_iter().find(|(path, _)| *path == item.relative_path);
            source.map(|(_, url)| (owner, url))
        } else if item.state == RepositorySubmoduleState::MissingCommit {
            let child = resolve(root, &item.path);
            let arguments = git_args!["config", "--get", "remote.origin.url"];
            let url = runner.run(&arguments, read_options(&child, READ_OUTPUT_LIMIT)).await;
            url.ok().map(|url| (child, url.line()))
        } else {
            None
        };
        if let Some((cwd, url)) = source {
            if is_local_source(&url) && !allows_local_sources(runner, &cwd, item.initialized).await {
                return Some(item.path.clone());
            }
        }
    }
    None
}

/// A path on this computer or a `file:` URL. `./` and `../` are relative to the repository's own
/// remote, which may be local too.
fn is_local_source(url: &str) -> bool {
    let bytes = url.as_bytes();
    let drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\');
    drive
        || url.starts_with(['/', '\\'])
        || url.starts_with("./")
        || url.starts_with("../")
        || url.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// `protocol.file.allow`, else `protocol.allow`, says `always`. Git's default for local paths,
/// `user`, does not extend to submodules.
async fn allows_local_sources(runner: &dyn GitRun, cwd: &Path, own_configuration: bool) -> bool {
    let arguments = git_args![
        "config",
        "--null",
        "--show-scope",
        "--get-regexp",
        r"^protocol\.(file\.)?allow$"
    ];
    let Ok(output) = runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await else {
        // Nothing is configured.
        return false;
    };
    let output = output.text();
    let fields: Vec<&str> = output.split('\0').collect();
    let mut specific = None;
    let mut general = None;
    for entry in fields.chunks_exact(2) {
        let Some((key, value)) = entry[1].split_once('\n') else {
            continue;
        };
        if matches!(entry[0], "local" | "worktree") && !own_configuration {
            continue;
        }
        let setting = if key == "protocol.allow" {
            &mut general
        } else {
            &mut specific
        };
        *setting = Some(value.eq_ignore_ascii_case("always"));
    }
    specific.or(general).unwrap_or(false)
}

/// The submodule at `path` stands on the commit its index records; with `recursive`, so does every
/// submodule below it.
fn in_place(context: &RepositorySubmoduleContext, path: &str, recursive: bool) -> bool {
    let current = |item: &RepositorySubmodule| item.initialized && !item.working_changed;
    context.submodules.iter().any(|item| item.path == path && current(item))
        && (!recursive
            || !context.truncated
                && context
                    .submodules
                    .iter()
                    .filter(|item| is_below(&item.path, path))
                    .all(current))
}

/// The index holds an ordinary entry at `path` or below it.
async fn is_tracked(runner: &dyn GitRun, cwd: &Path, path: &str) -> bool {
    let arguments = git_args!["--literal-pathspecs", "ls-files", "-z", "--", path];
    runner
        .run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT))
        .await
        .is_ok_and(|output| !output.stdout.is_empty())
}

/// Decides whether the action may run at all. The order of the checks is part of the behaviour:
/// each one relies on what the ones before it established.
async fn review(
    root: &Path,
    action: &RepositorySubmoduleAction,
    selected: Option<&RepositorySubmodule>,
    before: &RepositorySubmoduleContext,
) -> Result<Option<Refusal>> {
    use RepositorySubmoduleFailureReason as Reason;

    if before.truncated {
        return Ok(Some(Refusal::new(
            Reason::Other,
            "The submodule list is incomplete. Open the owning child repository to work on a smaller scope.",
            &[],
        )));
    }
    if let RepositorySubmoduleAction::Add { path, url, branch, .. } = action {
        if !is_safe_submodule_path(path) || !safe_directory_path(root, path).await? {
            return Ok(Some(Refusal::new(
                Reason::InvalidPath,
                "Choose a normalized relative submodule path.",
                &[path],
            )));
        }
        // `git submodule add` hands the path to `git add` without `--`, so it is read as an option
        // there although it follows `--` here.
        if path.starts_with('-') {
            return Ok(Some(Refusal::new(
                Reason::InvalidPath,
                "A submodule path cannot begin with a dash.",
                &[path],
            )));
        }
        if url.starts_with('-') {
            return Ok(Some(Refusal::new(
                Reason::Other,
                "A remote URL cannot begin with a dash.",
                &[],
            )));
        }
        if branch.as_deref().is_some_and(|branch| branch.starts_with('-')) {
            return Ok(Some(Refusal::new(
                Reason::Other,
                "A branch name cannot begin with a dash.",
                &[],
            )));
        }
        // The URL is written to `.gitmodules`, which is committed and shared.
        if let Some(problem) = remote_url_problem(url) {
            return Ok(Some(Refusal::new(Reason::Other, problem.advice(), &[])));
        }
        let registered = before
            .submodules
            .iter()
            .any(|submodule| is_same_or_below(path, &submodule.path));
        if registered {
            return Ok(Some(Refusal::new(
                Reason::Exists,
                "A submodule is already registered at that path.",
                &[path],
            )));
        }
        return Ok(None);
    }

    let Some(submodule) = selected else {
        return Ok(Some(Refusal::new(
            Reason::NotFound,
            "That submodule is no longer registered. Refresh the repository.",
            &[],
        )));
    };
    let uninspected = Refusal::new(
        Reason::Other,
        "The selected worktree could not be fully inspected. Refresh before continuing.",
        &[&submodule.path],
    );
    let safe = match safe_directory_path(root, &submodule.path).await {
        // What kept the path from being examined is also why the child is unknown.
        Err(_) if submodule.state == RepositorySubmoduleState::Unknown => return Ok(Some(uninspected)),
        other => other?,
    };
    if !safe {
        return Ok(Some(Refusal::new(
            Reason::InvalidPath,
            "The submodule path contains a symbolic link or is not a directory.",
            &[&submodule.path],
        )));
    }
    let (removes, recursive, force) = match action {
        RepositorySubmoduleAction::Remove { force, .. } => (true, true, *force),
        RepositorySubmoduleAction::Init { recursive, .. }
        | RepositorySubmoduleAction::Update { recursive, .. }
        | RepositorySubmoduleAction::Sync { recursive, .. } => (false, *recursive, false),
        RepositorySubmoduleAction::Add { .. } => (false, false, false),
    };
    if !removes {
        // Git ignores such entries of `.gitmodules`, but `sync` then reports success and records
        // an empty URL. Removal stays possible: `git rm` takes the path after `--`.
        if submodule.relative_path.starts_with('-') {
            return Ok(Some(Refusal::new(
                Reason::InvalidPath,
                "A submodule path cannot begin with a dash.",
                &[&submodule.path],
            )));
        }
        if submodule.url.starts_with('-') {
            return Ok(Some(Refusal::new(
                Reason::Other,
                "A remote URL cannot begin with a dash.",
                &[&submodule.path],
            )));
        }
    }
    let scope: Vec<&RepositorySubmodule> = before
        .submodules
        .iter()
        .filter(|item| item.id == submodule.id || (recursive && is_below(&item.path, &submodule.path)))
        .collect();
    if scope.iter().any(|item| {
        item.state == RepositorySubmoduleState::Unknown || (item.initialized && item.dirty_file_count.is_none())
    }) {
        return Ok(Some(uninspected));
    }
    if removes {
        let known: Vec<PathBuf> = scope.iter().map(|item| resolve(root, &item.path)).collect();
        let refusal = refuse_unrelated_repository(root, &submodule.path, &known, REPOSITORY_SEARCH_TIMEOUT).await?;
        if refusal.is_some() {
            return Ok(refusal);
        }
    }
    let synchronizes = matches!(action, RepositorySubmoduleAction::Sync { .. });
    if !synchronizes && !(removes && force) {
        let mut with_content = Vec::new();
        for item in &scope {
            // Git takes no part in what lies in a directory that is not the submodule's repository.
            if removes && !item.initialized && has_entries(&resolve(root, &item.path)).await? {
                with_content.push(&item.id);
            }
        }
        // For a removal this covers the selected submodule itself and everything below it:
        // conflicts, uncommitted and ignored files, and commits the parent does not record. A
        // submodule that is not checked out has none of these.
        let unsafe_item = scope.iter().find(|item| {
            item.state == RepositorySubmoduleState::Conflicted
                || item.dirty_file_count.is_some_and(|count| count > 0)
                || (removes
                    && (!item.ignored_paths.is_empty()
                        || (item.initialized && item.working_changed)
                        || item.index_changed
                        || with_content.contains(&&item.id)))
        });
        if let Some(item) = unsafe_item {
            let mut paths: Vec<String> = item
                .dirty_paths
                .iter()
                .chain(&item.ignored_paths)
                .take(BLOCKED_PATH_LIMIT)
                .map(|path| format!("{}/{path}", item.path))
                .collect();
            if paths.is_empty() {
                paths.push(item.path.clone());
            }
            return Ok(Some(Refusal {
                reason: if item.state == RepositorySubmoduleState::Conflicted {
                    Reason::Conflict
                } else {
                    Reason::Dirty
                },
                message: format!(
                    "Save or resolve changes in '{}' before {} it.",
                    item.path,
                    if removes { "removing" } else { "updating" }
                ),
                paths,
            }));
        }
    }
    Ok(None)
}

/// A removal deletes everything below `path`. It must not delete a repository the review does not
/// name, nor go ahead when that could not be ruled out.
pub(super) async fn refuse_unrelated_repository(
    root: &Path,
    path: &str,
    known: &[PathBuf],
    timeout: Duration,
) -> Result<Option<Refusal>> {
    use RepositorySubmoduleFailureReason as Reason;

    let relative = |directory: &Path| {
        let below = directory.strip_prefix(root).unwrap_or(directory);
        let parts: Vec<_> = below.iter().map(|part| part.to_string_lossy()).collect();
        parts.join("/")
    };
    let (reason, message, named) = match find_unrelated_repository(&resolve(root, path), known, timeout).await? {
        RepositorySearch::Clear => return Ok(None),
        RepositorySearch::Found(directory) => {
            let found = relative(&directory);
            let message = format!(
                "The child contains an unrelated repository at '{}'. Remove that repository separately.",
                truncate_utf16(&found, 300)
            );
            (Reason::InvalidPath, message, found)
        }
        RepositorySearch::Incomplete(SearchObstacle::TimedOut) => {
            let message = format!(
                "The submodule was not removed. Its folder is too large to check for other repositories inside it: the check was not finished after {} seconds.",
                timeout.as_secs()
            );
            (Reason::Other, message, path.to_owned())
        }
        RepositorySearch::Incomplete(SearchObstacle::Unreadable { directory, .. }) => {
            let unreadable = relative(&directory);
            let message = format!(
                "The submodule was not removed. The folder '{}' could not be read, so it could not be checked for other repositories.",
                truncate_utf16(&unreadable, 300)
            );
            (Reason::Other, message, unreadable)
        }
    };
    Ok(Some(Refusal::new(reason, message, &[&named])))
}

/// The directory exists and is not empty.
pub(in crate::repositories) async fn has_entries(directory: &Path) -> Result<bool> {
    match tokio::fs::read_dir(directory).await {
        Ok(mut entries) => Ok(entries.next_entry().await?.is_some()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_below(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
}

fn is_same_or_below(path: &str, parent: &str) -> bool {
    path == parent || is_below(path, parent)
}

async fn execute(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
    cwd: &Path,
    before: &RepositorySubmoduleContext,
) -> Execution {
    let mut execution = Execution {
        output: String::new(),
        printed: false,
        failure: None,
    };
    let mut commands = match action_arguments(&input.action, before) {
        Ok(arguments) => vec![arguments],
        Err(error) => {
            execution.failure = Some(error);
            return execution;
        }
    };
    // `submodule add` has no --recursive option. Finish registering the child, then explicitly
    // initialize its descendants. An interruption leaves native Git state available for Update.
    if let RepositorySubmoduleAction::Add {
        path, recursive: true, ..
    } = &input.action
    {
        commands.push(update_arguments(path, true));
    }
    for (step, arguments) in commands.into_iter().enumerate() {
        if step == 1 {
            // An existing repository can be added, with submodules in it that hold files.
            if let Err(error) = examine_added(runner, input).await {
                return Execution {
                    printed: execution.printed,
                    ..Execution::failed(error)
                };
            }
        }
        match run(runner, input, cwd, arguments, false).await {
            Ok(result) if step == 0 => {
                execution.printed = !result.stdout.is_empty();
                execution.output = output_text(&result.text(), &result.stderr);
            }
            Ok(_) => {}
            Err(error) => {
                return Execution {
                    printed: execution.printed,
                    ..Execution::failed(error)
                };
            }
        }
    }
    execution
}

async fn examine_added(runner: &dyn GitRun, input: &ApplySubmoduleActionInput) -> Result<()> {
    let RepositorySubmoduleAction::Add { path, .. } = &input.action else {
        return Ok(());
    };
    let Some(commit) = read_child_head(runner, &resolve(&input.repository.cwd, path)).await? else {
        return Ok(());
    };
    match refuse_overwriting(runner, input, path, &commit, true).await? {
        Some(refusal) => Err(Error::operation_failed(refusal.message)),
        None => Ok(()),
    }
}

/// Runs a command that changes something. `recorded` says that its remote was named by a repository
/// and not by the user, which is what Git goes by for `protocol.*.allow`. `git submodule` sets it
/// for its own commands.
pub(super) async fn run(
    runner: &dyn GitRun,
    input: &ApplySubmoduleActionInput,
    cwd: &Path,
    arguments: Vec<String>,
    recorded: bool,
) -> Result<CommandResult> {
    if let Some(on_command) = &input.on_command {
        let shown: Vec<String> = arguments
            .iter()
            .map(|argument| redact_url_credentials(argument))
            .collect();
        on_command(&shown);
    }
    let on_progress = input.on_progress.clone();
    let on_output = input.on_output.clone();
    let collector = Arc::new(ProgressCollector::new(
        move |progress| {
            if let Some(on_progress) = &on_progress {
                on_progress(progress);
            }
        },
        move |line| {
            if let Some(on_output) = &on_output {
                on_output(&format!("{line}\n"));
            }
        },
    ));
    let mut options = RunOptions::new(cwd)
        .timeout_ms(MUTATION_TIMEOUT_MS)
        .max_output_bytes(MUTATION_OUTPUT_LIMIT)
        .cancel(input.cancel.clone())
        .authentication(AuthPolicy::Prompt)
        .on_stderr(collector.callback());
    if recorded {
        options = options.env("GIT_PROTOCOL_FROM_USER", "0");
    }
    let result = runner.run(&arguments, options).await;
    collector.flush();
    result
}

/// The arguments of the command that does the work. The path is always literal: Git otherwise
/// takes `lib*` for a pattern and also changes the submodules it matches. (The runner sees to that
/// for `rm`.)
fn action_arguments(action: &RepositorySubmoduleAction, context: &RepositorySubmoduleContext) -> Result<Vec<String>> {
    Ok(match action {
        RepositorySubmoduleAction::Add { path, url, branch, .. } => {
            let mut arguments = git_args!["--literal-pathspecs"];
            // Git allows submodules from local paths only when told to. The user typed this one;
            // what the added repository names is fetched by a later command, without this.
            if is_local_source(url) {
                arguments.extend(git_args!["-c", "protocol.file.allow=always"]);
            }
            arguments.extend(git_args!["submodule", "add", "--progress"]);
            if let Some(branch) = branch.as_deref().filter(|branch| !branch.is_empty()) {
                arguments.extend(git_args!["--branch", branch]);
            }
            arguments.extend(git_args!["--", url.as_str(), path.as_str()]);
            arguments
        }
        RepositorySubmoduleAction::Init {
            submodule_id,
            recursive,
        }
        | RepositorySubmoduleAction::Update {
            submodule_id,
            recursive,
        } => update_arguments(submodule_path(context, submodule_id)?, *recursive),
        RepositorySubmoduleAction::Sync {
            submodule_id,
            recursive,
        } => {
            let mut arguments = git_args!["--literal-pathspecs", "submodule", "sync"];
            if *recursive {
                arguments.push("--recursive".to_owned());
            }
            arguments.extend(git_args!["--", submodule_path(context, submodule_id)?]);
            arguments
        }
        RepositorySubmoduleAction::Remove { submodule_id, force } => {
            let mut arguments = git_args!["rm"];
            if *force {
                arguments.push("--force".to_owned());
            }
            arguments.extend(git_args!["--", submodule_path(context, submodule_id)?]);
            arguments
        }
    })
}

fn update_arguments(path: &str, recursive: bool) -> Vec<String> {
    let mut arguments = git_args![
        "--literal-pathspecs",
        "submodule",
        "update",
        "--init",
        "--checkout",
        "--progress",
    ];
    if recursive {
        arguments.push("--recursive".to_owned());
    }
    arguments.extend(git_args!["--", path]);
    arguments
}

fn submodule_path<'a>(context: &'a RepositorySubmoduleContext, id: &str) -> Result<&'a str> {
    context
        .submodules
        .iter()
        .find(|candidate| candidate.id == id)
        .map(|submodule| submodule.relative_path.as_str())
        .ok_or_else(|| {
            SubmoduleActionError("That submodule is no longer registered. Refresh the repository.".to_owned()).into()
        })
}

fn action_message(action: &RepositorySubmoduleAction) -> String {
    match action {
        RepositorySubmoduleAction::Add { path, .. } => format!("Added submodule '{path}'."),
        RepositorySubmoduleAction::Init { .. } => "Initialized the selected submodule.".to_owned(),
        RepositorySubmoduleAction::Update { .. } => "Updated the selected submodule.".to_owned(),
        RepositorySubmoduleAction::Sync { .. } => "Synchronized the selected submodule URL.".to_owned(),
        RepositorySubmoduleAction::Remove { .. } => "Removed the selected submodule.".to_owned(),
    }
}

/// The start of a sentence about an action that completed only for the selected submodule itself.
fn done_so_far(action: &RepositorySubmoduleAction) -> String {
    match action {
        RepositorySubmoduleAction::Add { path, .. } => format!("Added submodule '{}'", truncate_utf16(path, 100)),
        _ => action_message(action).trim_end_matches('.').to_owned(),
    }
}

/// The message of an action Git completed without a complaint, true to what it did.
fn success_message(
    action: &RepositorySubmoduleAction,
    path: &str,
    printed: bool,
    before: &RepositorySubmoduleContext,
    after: &RepositorySubmoduleContext,
) -> String {
    match action {
        RepositorySubmoduleAction::Init { recursive, .. } | RepositorySubmoduleAction::Update { recursive, .. }
            if before.snapshot == after.snapshot =>
        {
            if in_place(after, path, *recursive) {
                "The selected submodule is already at its recorded commit.".to_owned()
            } else {
                "Git left the selected submodule unchanged.".to_owned()
            }
        }
        // Git names each submodule it synchronizes and passes over inactive ones in silence.
        RepositorySubmoduleAction::Sync { .. } if !printed => {
            "The selected submodule is not initialized, so its URL was not synchronized.".to_owned()
        }
        RepositorySubmoduleAction::Remove { .. } if after.submodules.iter().any(|item| item.path == path) => {
            format!("{} Its entry in .gitmodules remains.", action_message(action))
        }
        _ => action_message(action),
    }
}

/// Why Git refused to touch a submodule, as its state after the failure shows.
fn failure_reason(
    path: &str,
    before: &RepositorySubmoduleContext,
    after: &RepositorySubmoduleContext,
) -> RepositorySubmoduleFailureReason {
    let find = |context: &RepositorySubmoduleContext| context.submodules.iter().position(|item| item.path == path);
    let (Some(previous), Some(current)) = (find(before), find(after)) else {
        return RepositorySubmoduleFailureReason::Other;
    };
    let (previous, current) = (&before.submodules[previous], &after.submodules[current]);
    if current.state == RepositorySubmoduleState::Conflicted {
        RepositorySubmoduleFailureReason::Conflict
    } else if current.dirty_file_count.is_some_and(|count| count > 0)
        && previous.revisions.working == current.revisions.working
    {
        RepositorySubmoduleFailureReason::Dirty
    } else {
        RepositorySubmoduleFailureReason::Other
    }
}

/// `note` is empty or a sentence with a leading space.
fn failure_message(action: &RepositorySubmoduleAction, note: &str, output: &str) -> String {
    let prefix = if action.kind() == RepositorySubmoduleActionKind::Remove {
        "The submodule could not be removed."
    } else {
        "The submodule action failed."
    };
    if output.is_empty() {
        format!("{prefix}{note}")
    } else {
        format!("{prefix}{note} {}", truncate_utf16(output, 400))
    }
}

fn blocked(
    kind: RepositorySubmoduleActionKind,
    refusal: Refusal,
    context: RepositorySubmoduleContext,
    output: String,
) -> RepositorySubmoduleActionResult {
    let mut paths = refusal.paths;
    paths.truncate(BLOCKED_PATH_LIMIT);
    RepositorySubmoduleActionResult::Blocked {
        repository_id: context.repository_id.clone(),
        kind,
        reason: refusal.reason,
        message: truncate_utf16(&refusal.message, MESSAGE_LIMIT).to_owned(),
        output,
        paths,
        context,
    }
}

fn output_text(stdout: &str, stderr: &str) -> String {
    let separator = if stdout.is_empty() || stderr.is_empty() {
        ""
    } else {
        "\n"
    };
    let text = sanitize_git_output(&format!("{stdout}{separator}{stderr}"));
    truncate_utf16(&text, OUTPUT_LIMIT).to_owned()
}
