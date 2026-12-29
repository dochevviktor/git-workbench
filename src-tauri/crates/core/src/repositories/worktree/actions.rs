//! Planning and running one worktree action.
//!
//! Every refusal is decided here, before Git is asked to change anything, from the layout that was
//! just read again. Git's own checks remain the last line and are reported as refusals too. What a
//! failed command left behind is read from the repository, not from Git's words, which hooks and
//! content filters share.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::inspection::inspect;
use super::{
    canonical_or_original, directory_exists, read_layout, read_options, read_registrations, worktree_id, Inspection,
    Registration, RepositoryWorktreeAction, RepositoryWorktreeActionKind, RepositoryWorktreeActionResult,
    RepositoryWorktreeFailureReason as Reason, StaleWorktreeSnapshotError, WorktreeActionInput, WorktreeLayout,
    BLOCKED_PATH_LIMIT, MESSAGE_LIMIT, OUTPUT_LIMIT, READ_TIMEOUT_MS,
};
use crate::dto::WorkingTreeState;
use crate::git::{GitRun, RunOptions};
use crate::repositories::network::display_output;
use crate::repositories::signing::{lexically_normal, resolve};
use crate::repositories::topology_paths::{
    find_unrelated_repository, RepositorySearch, SearchObstacle, REPOSITORY_SEARCH_TIMEOUT,
};
use crate::repositories::working_tree::is_revision_path;
use crate::text::truncate_utf16;
use crate::{git_args, Error, Result};

const WRITE_TIMEOUT_MS: u64 = 120_000;
const WRITE_OUTPUT_LIMIT: usize = 1024 * 1024;

const LOCAL_BRANCHES: &str = "refs/heads/";
const REMOTE_BRANCHES: &str = "refs/remotes/";

/// The command that performs an action, and what to report when it succeeds.
struct ActionPlan {
    args: Vec<String>,
    message: String,
    worktree_id: Option<String>,
    path: Option<String>,
}

struct ActionRefusal {
    reason: Reason,
    message: String,
    worktree_id: Option<String>,
    paths: Vec<String>,
}

type Planned = std::result::Result<ActionPlan, ActionRefusal>;

fn refuse(reason: Reason, message: impl Into<String>) -> ActionRefusal {
    ActionRefusal {
        reason,
        message: message.into(),
        worktree_id: None,
        paths: Vec::new(),
    }
}

fn refuse_for(worktree: &Registration, reason: Reason, message: impl Into<String>) -> ActionRefusal {
    ActionRefusal {
        worktree_id: Some(worktree.id.clone()),
        ..refuse(reason, message)
    }
}

/// Applies one explicitly named lifecycle action after re-reading the registration layout.
///
/// Fails with [`StaleWorktreeSnapshotError`] (wrapped, see [`Error::downcast_ref`]) when the layout
/// or any local file of a worktree changed since `snapshot` was taken. A refusal, by these checks
/// or by Git, is an `Ok` result with the status `blocked`. A cancelled command is an error.
///
/// A worktree that was created although Git reported a failure (a `post-checkout` hook decides
/// Git's exit status after the work is done) is `applied`, and the message names the hook. A
/// removal that left files behind is `blocked`, with a message that says so.
pub async fn apply_worktree_action(
    runner: &dyn GitRun,
    input: WorktreeActionInput,
) -> Result<RepositoryWorktreeActionResult> {
    let layout = read_layout(runner, &input.context).await?;
    if layout.context.snapshot != input.snapshot {
        return Err(Error::other(StaleWorktreeSnapshotError));
    }
    let repository_id = input.context.repository_id.clone();
    let kind = input.action.kind();
    let blocked = |refusal: ActionRefusal| {
        conforming(RepositoryWorktreeActionResult::Blocked {
            repository_id: repository_id.clone(),
            kind,
            reason: refusal.reason,
            message: bounded_message(&refusal.message),
            output: String::new(),
            worktree_id: refusal.worktree_id,
            paths: refusal.paths,
        })
    };

    let plan = match plan_action(runner, &input, &layout).await? {
        Ok(plan) => plan,
        Err(refusal) => return blocked(refusal),
    };

    if let Some(on_command) = &input.on_command {
        on_command(&plan.args);
    }
    let options = RunOptions::new(&input.context.cwd)
        .timeout_ms(WRITE_TIMEOUT_MS)
        .max_output_bytes(WRITE_OUTPUT_LIMIT)
        .cancel(input.cancel.clone());
    let error = match runner.run(&plan.args, options).await {
        Ok(result) => {
            let (worktree_id, path) = registered_identity(runner, &input, &plan).await;
            let output = bounded_output(&result.stdout, &result.stderr);
            // With `--verbose` Git prints a line for each registration it prunes, and runs no hook.
            let message = if kind == RepositoryWorktreeActionKind::Prune && output.is_empty() {
                "There were no stale worktree registrations to prune.".to_owned()
            } else {
                plan.message
            };
            return conforming(RepositoryWorktreeActionResult::Applied {
                repository_id,
                kind,
                message: bounded_message(&message),
                output,
                worktree_id,
                path,
            });
        }
        Err(error) => error,
    };
    let command = error.git_command();
    // Without an exit status nothing tells how far Git came: a worktree is registered before its
    // files are written.
    if error.is_timeout() || error.is_output_limit() || command.is_some_and(|command| command.exit_code.is_none()) {
        return blocked(ActionRefusal {
            reason: Reason::Other,
            message: "Git was stopped before it reported the result. Refresh the worktree list before retrying."
                .to_owned(),
            worktree_id: plan.worktree_id,
            paths: Vec::new(),
        });
    }
    let Some(command) = command else {
        return Err(error);
    };
    let output = bounded_output(&command.stdout, &command.stderr);
    match judge_failure(runner, &input, &layout, &plan, &output).await {
        Outcome::Completed(message) => {
            let (worktree_id, path) = registered_identity(runner, &input, &plan).await;
            conforming(RepositoryWorktreeActionResult::Applied {
                repository_id,
                kind,
                message: bounded_message(&message),
                output,
                worktree_id,
                path,
            })
        }
        Outcome::Failed(reason, message) => conforming(RepositoryWorktreeActionResult::Blocked {
            repository_id,
            kind,
            reason,
            message: bounded_message(&message),
            paths: blocked_paths(&output),
            output,
            worktree_id: plan.worktree_id,
        }),
    }
}

/// The ID and path of the worktree the action concerned. Git registers a new worktree under its
/// real path, which is not the requested one when a parent folder is a link, so both are taken from
/// the list. The worktree exists by now: if the list cannot be read, the requested path stands.
async fn registered_identity(
    runner: &dyn GitRun,
    input: &WorktreeActionInput,
    plan: &ActionPlan,
) -> (Option<String>, Option<String>) {
    let planned = (plan.worktree_id.clone(), plan.path.clone());
    let creation = matches!(
        input.action,
        RepositoryWorktreeAction::Create { .. } | RepositoryWorktreeAction::CreateDetached { .. }
    );
    let Some(destination) = plan.path.as_deref().filter(|_| creation) else {
        return planned;
    };
    let real = canonical_or_original(Path::new(destination)).await;
    let Ok(registrations) = read_registrations(runner, &input.context).await else {
        return planned;
    };
    match registrations.into_iter().find(|registration| registration.path == real) {
        // The text of a path that is not Unicode names another directory; the requested one does not.
        Some(registration) if !registration.addressable => (Some(registration.id), planned.1),
        Some(registration) => (Some(registration.id), Some(registration.text)),
        None => planned,
    }
}

/// The action may already be done when these bounds are applied, so a long path or a talkative
/// hook shortens the text instead of failing the response.
fn bounded_message(message: &str) -> String {
    truncate_utf16(message, MESSAGE_LIMIT).to_owned()
}

fn bounded_output(stdout: &[u8], stderr: &str) -> String {
    truncate_utf16(&display_output(stdout, stderr), OUTPUT_LIMIT).to_owned()
}

/// What a command that exited with a failure did to the repository.
enum Outcome {
    Completed(String),
    Failed(Reason, String),
}

async fn judge_failure(
    runner: &dyn GitRun,
    input: &WorktreeActionInput,
    before: &WorktreeLayout,
    plan: &ActionPlan,
    output: &str,
) -> Outcome {
    let kind = input.action.kind();
    let Ok(after) = read_layout(runner, &input.context).await else {
        // Git's words are all there is left.
        let (reason, message) = classify_failure(kind, output);
        return Outcome::Failed(reason, message);
    };
    let failed = |reason, message: &str| Outcome::Failed(reason, message.to_owned());
    let unexplained = || failed(Reason::Other, &format!("Git could not {}.", action_description(kind)));
    let registered = |id: &str| after.registrations.iter().position(|worktree| worktree.id == id);
    match &input.action {
        RepositoryWorktreeAction::Create {
            source_full_name,
            branch_name,
            ..
        } => {
            let destination = Path::new(plan.path.as_deref().unwrap_or_default());
            let new_branch = branch_name.as_ref().map(|name| format!("{LOCAL_BRANCHES}{name}"));
            let branch = new_branch.as_deref().unwrap_or(source_full_name);
            if let Some(worktree) = created_worktree(before, &after, destination).await {
                if worktree.branch_full_name.as_deref() == Some(branch) {
                    return Outcome::Completed(format!("{} {HOOK_FAILED}", plan.message));
                }
            }
            if after
                .registrations
                .iter()
                .any(|worktree| worktree.branch_full_name.as_deref() == Some(branch))
            {
                return failed(
                    Reason::CheckedOut,
                    "That branch is already checked out in another worktree.",
                );
            }
            let references = read_branch_references(runner, &input.context.cwd).await.ok();
            let (reason, message) = if let Some(obstacle) = destination_obstacle(destination).await {
                obstacle
            } else if references
                .as_ref()
                .is_some_and(|names| !names.contains(source_full_name))
            {
                (Reason::NotFound, "The selected branch is no longer available.")
            } else {
                (Reason::Other, "Git could not create the worktree.")
            };
            // Git makes the branch first and keeps it when the worktree cannot be created.
            match branch_name {
                Some(name) if references.is_some_and(|names| names.contains(branch)) => failed(
                    reason,
                    &format!("{message} The new local branch '{name}' exists and was not removed."),
                ),
                _ => failed(reason, message),
            }
        }
        RepositoryWorktreeAction::CreateDetached { commit_id, .. } => {
            let destination = Path::new(plan.path.as_deref().unwrap_or_default());
            if let Some(worktree) = created_worktree(before, &after, destination).await {
                if worktree.branch_full_name.is_none() && worktree.head.as_deref() == Some(commit_id) {
                    return Outcome::Completed(format!("{} {HOOK_FAILED}", plan.message));
                }
            }
            match destination_obstacle(destination).await {
                Some((reason, message)) => failed(reason, message),
                None => unexplained(),
            }
        }
        RepositoryWorktreeAction::Lock { worktree_id, .. } | RepositoryWorktreeAction::Unlock { worktree_id } => {
            if registered(worktree_id).is_some() {
                unexplained()
            } else {
                failed(Reason::NotFound, "That worktree is no longer registered.")
            }
        }
        RepositoryWorktreeAction::Remove { worktree_id, force } => {
            let Some(index) = registered(worktree_id) else {
                // Git deletes the registration even when it could not delete every file.
                let path = plan.path.as_deref().unwrap_or_default();
                return if tokio::fs::symlink_metadata(path).await.is_ok() {
                    failed(
                        Reason::Other,
                        &format!("Git no longer registers the worktree, but could not delete all of its files. The rest is at '{path}'."),
                    )
                } else {
                    Outcome::Completed(plan.message.clone())
                };
            };
            let was_locked = before
                .registrations
                .iter()
                .any(|other| other.id == *worktree_id && other.locked);
            let state = after
                .inspections
                .get(index)
                .map(|inspection| inspection.working_tree.state);
            if after.registrations[index].locked && !(*force && was_locked) {
                failed(Reason::Locked, "Git refused to remove the locked worktree.")
            } else if state == Some(WorkingTreeState::Dirty) && !force {
                failed(Reason::Dirty, "Git refused to remove the dirty worktree.")
            } else {
                unexplained()
            }
        }
        RepositoryWorktreeAction::Prune {} => unexplained(),
    }
}

/// The only step of `git worktree add` that can fail without undoing the worktree is the hook.
const HOOK_FAILED: &str = "The worktree is complete, but a hook reported a failure.";

/// The worktree at `destination`, when the command registered it.
async fn created_worktree<'a>(
    before: &WorktreeLayout,
    after: &'a WorktreeLayout,
    destination: &Path,
) -> Option<&'a Registration> {
    let path = canonical_or_original(destination).await;
    if before.registrations.iter().any(|worktree| worktree.path == path) || !directory_exists(&path).await {
        return None;
    }
    after.registrations.iter().find(|worktree| worktree.path == path)
}

/// Why nothing can be created at `destination`. A dangling link is an obstacle too.
async fn destination_obstacle(destination: &Path) -> Option<(Reason, &'static str)> {
    if tokio::fs::symlink_metadata(destination).await.is_ok() {
        return Some((
            Reason::Exists,
            "Git refused the worktree because the destination or branch already exists.",
        ));
    }
    let parent = destination.parent().unwrap_or(destination);
    if !directory_exists(parent).await {
        return Some((Reason::InvalidPath, "Git rejected the worktree path."));
    }
    None
}

fn conforming(result: RepositoryWorktreeActionResult) -> Result<RepositoryWorktreeActionResult> {
    if result.within_contract() {
        Ok(result)
    } else {
        Err(Error::internal("A worktree action result is outside the IPC contract."))
    }
}

async fn plan_action(runner: &dyn GitRun, input: &WorktreeActionInput, layout: &WorktreeLayout) -> Result<Planned> {
    match &input.action {
        RepositoryWorktreeAction::Create {
            path,
            source_full_name,
            branch_name,
        } => {
            let destination = match check_destination(input, layout, path).await? {
                Ok(destination) => destination,
                Err(refusal) => return Ok(Err(refusal)),
            };
            plan_branch_worktree(
                runner,
                input,
                layout,
                destination,
                source_full_name,
                branch_name.as_deref(),
            )
            .await
        }
        RepositoryWorktreeAction::CreateDetached { path, commit_id } => {
            let destination = match check_destination(input, layout, path).await? {
                Ok(destination) => destination,
                Err(refusal) => return Ok(Err(refusal)),
            };
            plan_detached_worktree(runner, input, destination, commit_id).await
        }
        RepositoryWorktreeAction::Lock { worktree_id, reason } => {
            Ok(plan_lock(layout, worktree_id, true, Some(reason.as_str())))
        }
        RepositoryWorktreeAction::Unlock { worktree_id } => Ok(plan_lock(layout, worktree_id, false, None)),
        RepositoryWorktreeAction::Remove { worktree_id, force } => {
            plan_removal(runner, input, layout, worktree_id, *force).await
        }
        RepositoryWorktreeAction::Prune {} => Ok(Ok(ActionPlan {
            args: git_args!["worktree", "prune", "--verbose", "--expire", "now"],
            message: "Pruned stale worktree registrations.".to_owned(),
            worktree_id: None,
            path: None,
        })),
    }
}

/// Where a new worktree may be created: at an absolute path that does not exist yet, in an existing
/// folder, and outside every registered worktree and the Git directory once links in the parent
/// are followed. The answer is the normalized path as text, which is what Git is given.
async fn check_destination(
    input: &WorktreeActionInput,
    layout: &WorktreeLayout,
    path: &str,
) -> Result<std::result::Result<String, ActionRefusal>> {
    let requested = Path::new(path);
    if !requested.is_absolute() || path.contains('\0') {
        return Ok(Err(refuse(
            Reason::InvalidPath,
            "Choose an absolute worktree destination.",
        )));
    }
    let destination = resolve(requested, requested);
    let parent = destination.parent().unwrap_or(&destination);
    if !directory_exists(parent).await {
        return Ok(Err(refuse(
            Reason::InvalidPath,
            "The worktree destination parent folder does not exist.",
        )));
    }
    if tokio::fs::metadata(&destination).await.is_ok() {
        return Ok(Err(refuse(
            Reason::Exists,
            "The worktree destination already exists. Choose an empty path.",
        )));
    }
    let real_parent = crate::process::canonicalize(parent).await?;
    let canonical = match destination.file_name() {
        Some(name) => real_parent.join(name),
        None => real_parent,
    };
    if layout
        .registrations
        .iter()
        .any(|worktree| contains(&worktree.path, &canonical))
        || contains(&input.context.common_dir, &canonical)
    {
        return Ok(Err(refuse(
            Reason::InvalidPath,
            "Choose a location outside the existing worktrees and Git metadata.",
        )));
    }
    Ok(Ok(destination.to_string_lossy().into_owned()))
}

async fn plan_detached_worktree(
    runner: &dyn GitRun,
    input: &WorktreeActionInput,
    destination: String,
    commit_id: &str,
) -> Result<Planned> {
    let unavailable = || refuse(Reason::NotFound, "The selected commit is no longer available.");
    if commit_id.starts_with('-') {
        return Ok(Err(unavailable()));
    }
    let args = git_args!["cat-file", "-e", format!("{commit_id}^{{commit}}")];
    match runner.run(&args, read_options(&input.context.cwd)).await {
        Ok(_) => {}
        Err(error) if error.is_git_command() => return Ok(Err(unavailable())),
        Err(error) => return Err(error),
    }
    Ok(Ok(ActionPlan {
        args: git_args![
            "worktree",
            "add",
            "--quiet",
            "--detach",
            destination.as_str(),
            commit_id
        ],
        message: "Created a worktree at a detached HEAD.".to_owned(),
        worktree_id: Some(worktree_id(&input.context.common_dir, &destination)),
        path: Some(destination),
    }))
}

async fn plan_branch_worktree(
    runner: &dyn GitRun,
    input: &WorktreeActionInput,
    layout: &WorktreeLayout,
    destination: String,
    source_full_name: &str,
    branch_name: Option<&str>,
) -> Result<Planned> {
    let cwd = &input.context.cwd;
    let references = read_branch_references(runner, cwd).await?;
    if !references.contains(source_full_name) {
        return Ok(Err(refuse(Reason::NotFound, "That branch is no longer available.")));
    }
    let assigned = layout
        .registrations
        .iter()
        .find(|worktree| worktree.branch_full_name.as_deref() == Some(source_full_name));
    if let Some(worktree) = assigned {
        return Ok(Err(refuse_for(
            worktree,
            Reason::CheckedOut,
            format!(
                "That branch is already checked out in the worktree at {}.",
                worktree.text
            ),
        )));
    }

    let (args, name) = if source_full_name.starts_with(REMOTE_BRANCHES) {
        let Some(name) = branch_name.filter(|name| !name.is_empty()) else {
            return Ok(Err(refuse(
                Reason::InvalidPath,
                "Choose a local branch name for the remote worktree.",
            )));
        };
        if !is_valid_branch_name(runner, cwd, name).await? {
            return Ok(Err(refuse(
                Reason::InvalidPath,
                format!("Git does not accept '{name}' as a branch name."),
            )));
        }
        if references.contains(&format!("{LOCAL_BRANCHES}{name}")) {
            return Ok(Err(refuse(
                Reason::Exists,
                format!("A local branch named '{name}' already exists."),
            )));
        }
        let args = git_args![
            "worktree",
            "add",
            "--quiet",
            "-b",
            name,
            "--track",
            destination.as_str(),
            source_full_name
        ];
        (args, name)
    } else {
        if branch_name.is_some() {
            return Ok(Err(refuse(
                Reason::Other,
                "A new local branch name is only used for a remote-tracking source.",
            )));
        }
        let name = source_full_name
            .strip_prefix(LOCAL_BRANCHES)
            .unwrap_or(source_full_name);
        // Git accepts options after the destination. `-Bmain` as a branch would move `main` to the
        // current commit, and `--detach` would leave the chosen branch out, both without an error.
        if name.starts_with('-') {
            return Ok(Err(refuse(
                Reason::Other,
                format!("'{name}' begins with a dash, so Git could read it as an option. Rename the branch with Git first: git branch -m -- <old name> <new name>."),
            )));
        }
        (
            git_args!["worktree", "add", "--quiet", destination.as_str(), name],
            name,
        )
    };
    Ok(Ok(ActionPlan {
        args,
        message: format!("Created worktree '{name}'."),
        worktree_id: Some(worktree_id(&input.context.common_dir, &destination)),
        path: Some(destination),
    }))
}

/// The position and registration of the worktree with this ID, unless the text Git would be given
/// does not name it.
fn find_worktree<'a>(
    layout: &'a WorktreeLayout,
    id: &str,
) -> std::result::Result<(usize, &'a Registration), ActionRefusal> {
    let mut matching = layout
        .registrations
        .iter()
        .enumerate()
        .filter(|(_, worktree)| worktree.id == id)
        .peekable();
    let Some((index, worktree)) = matching.peek().copied() else {
        return Err(ActionRefusal {
            worktree_id: Some(id.to_owned()),
            ..refuse(Reason::NotFound, "That worktree is no longer registered.")
        });
    };
    // Two registrations share an ID when one path is the other's text form with replacement
    // characters, so the check covers every match and not only the first.
    if matching.any(|(_, other)| !other.addressable) {
        return Err(refuse_for(
            worktree,
            Reason::InvalidPath,
            "Git registers this worktree under a path that is not absolute or not valid Unicode. Use Git in a terminal to change it.",
        ));
    }
    Ok((index, worktree))
}

fn plan_lock(layout: &WorktreeLayout, id: &str, lock: bool, reason: Option<&str>) -> Planned {
    let (_, worktree) = find_worktree(layout, id)?;
    if worktree.is_main {
        return Err(refuse_for(
            worktree,
            Reason::Main,
            "The main worktree cannot be locked.",
        ));
    }
    if worktree.locked == lock {
        let state = if worktree.locked { "locked" } else { "unlocked" };
        return Err(refuse_for(
            worktree,
            Reason::Stale,
            format!("The worktree is already {state}. Refresh its state."),
        ));
    }
    let mut args = git_args!["worktree", if lock { "lock" } else { "unlock" }];
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        args.extend(git_args!["--reason", reason]);
    }
    args.push(worktree.text.clone());
    Ok(ActionPlan {
        args,
        message: format!("{} worktree.", if lock { "Locked" } else { "Unlocked" }),
        worktree_id: Some(worktree.id.clone()),
        path: Some(worktree.text.clone()),
    })
}

/// A removal deletes the directory with everything in it. It is planned only for a real directory
/// (not a link) that still belongs to this repository, holds no other worktree or repository, and
/// whose local files could be read and are part of the reviewed snapshot.
async fn plan_removal(
    runner: &dyn GitRun,
    input: &WorktreeActionInput,
    layout: &WorktreeLayout,
    id: &str,
    force: bool,
) -> Result<Planned> {
    let (index, registration) = match find_worktree(layout, id) {
        Ok(found) => found,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let refused = |reason, message: &str| Ok(Err(refuse_for(registration, reason, message)));
    let (Some(worktree), Some(inspection)) = (layout.context.worktrees.get(index), layout.inspections.get(index))
    else {
        return refused(
            Reason::Other,
            "This worktree is not in the list, which holds the first 1,000, so its files were not reviewed. Remove it with Git in a terminal.",
        );
    };
    if worktree.is_current {
        return refused(Reason::Current, "The current worktree cannot be removed.");
    }
    if worktree.is_main {
        return refused(Reason::Main, "The main worktree cannot be removed.");
    }
    if worktree.locked && !force {
        return match &worktree.lock_reason {
            Some(reason) => refused(Reason::Locked, &format!("The worktree is locked: {reason}")),
            None => refused(Reason::Locked, "The worktree is locked."),
        };
    }
    let state = worktree.working_tree.state;
    if state == WorkingTreeState::Dirty && !force {
        return Ok(Err(ActionRefusal {
            paths: inspection.changes.clone(),
            ..refuse_for(registration, Reason::Dirty, local_changes_message(inspection))
        }));
    }
    if !worktree.exists {
        return refused(
            Reason::NotFound,
            "The worktree directory is missing. Prune its stale registration instead.",
        );
    }
    let path = Path::new(&worktree.path);
    let holds_another_worktree = || {
        layout
            .registrations
            .iter()
            .any(|other| other.id != worktree.id && contains(path, &other.path))
    };
    let nested = "This path contains another repository or no longer identifies a worktree directory. Remove nested repositories separately.";
    if !tokio::fs::symlink_metadata(path).await?.is_dir() || holds_another_worktree() {
        return refused(Reason::InvalidPath, nested);
    }
    match holds_another_repository(path, REPOSITORY_SEARCH_TIMEOUT).await? {
        Some(false) => {}
        Some(true) => return refused(Reason::InvalidPath, nested),
        None => {
            return refused(
                Reason::Other,
                "The worktree is too large to search for nested repositories in time, so it was not removed.",
            )
        }
    }
    let actual_common = runner
        .run(
            &git_args!["rev-parse", "--path-format=absolute", "--git-common-dir"],
            read_options(path),
        )
        .await?
        .text();
    let actual_common = canonical_or_original(Path::new(actual_common.trim_end())).await;
    if actual_common != canonical_or_original(&input.context.common_dir).await {
        return refused(
            Reason::InvalidPath,
            "The worktree path now belongs to a different repository.",
        );
    }
    if matches!(state, WorkingTreeState::Unknown | WorkingTreeState::Unavailable) {
        return refused(Reason::Other, inspection.problem);
    }
    // The review above takes time in a large worktree. Git looks for changes itself before it
    // deletes, but not for ignored files or hidden edits, and with `--force` for none at all.
    if inspect(runner, path).await.fingerprint != inspection.fingerprint {
        return Err(Error::other(StaleWorktreeSnapshotError));
    }
    let mut args = git_args!["worktree", "remove"];
    if force {
        args.push("--force".to_owned());
        // Git asks for the option twice before it removes a locked worktree.
        if worktree.locked {
            args.push("--force".to_owned());
        }
    }
    args.push(worktree.path.clone());
    Ok(Ok(ActionPlan {
        args,
        message: format!("Removed worktree '{}'.", worktree.path),
        worktree_id: Some(worktree.id.clone()),
        path: Some(worktree.path.clone()),
    }))
}

/// Names the edits `git status` keeps from the user, and says when the list of paths is not whole.
fn local_changes_message(inspection: &Inspection) -> String {
    const NAMED: usize = 3;
    let mut message =
        "The worktree has uncommitted changes. Choose force removal only if they can be discarded.".to_owned();
    if !inspection.hidden.is_empty() {
        let names: Vec<String> = inspection
            .hidden
            .iter()
            .take(NAMED)
            .map(|path| format!("'{}'", truncate_utf16(path, 80)))
            .collect();
        message.push_str(&format!(" Git status does not show the edits in {}", names.join(", ")));
        if inspection.hidden.len() > NAMED {
            message.push_str(&format!(" and {} more", inspection.hidden.len() - NAMED));
        }
        message.push('.');
    }
    match inspection.total {
        Some(total) if total > inspection.changes.len() => message.push_str(&format!(
            " {} of {total} changed paths are listed.",
            inspection.changes.len()
        )),
        Some(_) => {}
        None => message.push_str(" There are too many changed paths to list."),
    }
    message
}

/// Whether a directory below `root` has a `.git` entry of its own; `None` when `timeout` passes
/// first.
pub(super) async fn holds_another_repository(root: &Path, timeout: Duration) -> Result<Option<bool>> {
    match find_unrelated_repository(root, &[], timeout).await? {
        RepositorySearch::Clear => Ok(Some(false)),
        RepositorySearch::Found(_) => Ok(Some(true)),
        RepositorySearch::Incomplete(SearchObstacle::TimedOut) => Ok(None),
        RepositorySearch::Incomplete(SearchObstacle::Unreadable { error, .. }) => Err(error.into()),
    }
}

/// The full names of all local and remote-tracking branches, without symbolic ones such as
/// `refs/remotes/origin/HEAD`.
async fn read_branch_references(runner: &dyn GitRun, cwd: &Path) -> Result<HashSet<String>> {
    let args = git_args![
        "for-each-ref",
        "--format=%(refname)%00%(symref)",
        "refs/heads",
        "refs/remotes"
    ];
    let output = runner.run(&args, read_options(cwd)).await?.text();
    Ok(output
        .split('\n')
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let name = fields.next().filter(|name| !name.is_empty())?;
            let symbolic = fields.next().is_some_and(|target| !target.trim().is_empty());
            (!symbolic).then(|| name.to_owned())
        })
        .collect())
}

/// Git itself decides whether a name is acceptable. A leading dash passes `check-ref-format` for a
/// full reference name, but `worktree add -b` hands the name to `git branch`, which reads an option.
async fn is_valid_branch_name(runner: &dyn GitRun, cwd: &Path, name: &str) -> Result<bool> {
    if name.starts_with('-') {
        return Ok(false);
    }
    let options = RunOptions::new(cwd).timeout_ms(READ_TIMEOUT_MS).max_output_bytes(4_096);
    let args = git_args!["check-ref-format", format!("{LOCAL_BRANCHES}{name}")];
    match runner.run(&args, options).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `child` is `parent` or lies below it, by name alone.
pub(super) fn contains(parent: &Path, child: &Path) -> bool {
    comparable(child).starts_with(comparable(parent))
}

fn comparable(path: &Path) -> PathBuf {
    let normal = lexically_normal(path);
    if cfg!(windows) {
        PathBuf::from(normal.to_string_lossy().to_lowercase())
    } else {
        normal
    }
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

static ALREADY_EXISTS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)already exists|destination path .* already exists|already checked out"));
static CHECKED_OUT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)already used by worktree|is already checked out|used by worktree at"));
static LOCKED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)is locked|locked"));
static LOCAL_CHANGES: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)contains modified or untracked files|working tree .* dirty|local changes"));
static INVALID_PATH: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)not a valid path|no such file or directory|invalid path"));
static NOT_FOUND: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)not a valid object name|does not exist|no such branch"));

/// An indented line of Git's output, the form in which it lists paths. The class is JavaScript's
/// `\s` without the line ending the output was split on.
static INDENTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^[\t\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]+([^\r\u{2028}\u{2029}]+)$",
    )
});

/// Reads the reason from Git's words. Used only when the repository could not be read again after
/// the failure.
pub(super) fn classify_failure(kind: RepositoryWorktreeActionKind, output: &str) -> (Reason, String) {
    let (reason, message) = if ALREADY_EXISTS.is_match(output) {
        (
            Reason::Exists,
            "Git refused the worktree because the destination or branch already exists.",
        )
    } else if CHECKED_OUT.is_match(output) {
        (
            Reason::CheckedOut,
            "That branch is already checked out in another worktree.",
        )
    } else if kind == RepositoryWorktreeActionKind::Remove && LOCKED.is_match(output) {
        (Reason::Locked, "Git refused to remove the locked worktree.")
    } else if LOCAL_CHANGES.is_match(output) {
        (Reason::Dirty, "Git refused to remove the dirty worktree.")
    } else if INVALID_PATH.is_match(output) {
        (Reason::InvalidPath, "Git rejected the worktree path.")
    } else if NOT_FOUND.is_match(output) {
        (Reason::NotFound, "The selected branch is no longer available.")
    } else {
        return (Reason::Other, format!("Git could not {}.", action_description(kind)));
    };
    (reason, message.to_owned())
}

fn action_description(kind: RepositoryWorktreeActionKind) -> &'static str {
    match kind {
        RepositoryWorktreeActionKind::Create | RepositoryWorktreeActionKind::CreateDetached => "create the worktree",
        RepositoryWorktreeActionKind::Lock => "lock the worktree",
        RepositoryWorktreeActionKind::Unlock => "unlock the worktree",
        RepositoryWorktreeActionKind::Remove => "remove the worktree",
        RepositoryWorktreeActionKind::Prune => "prune stale worktrees",
    }
}

/// The repository-relative paths Git listed. Hook output can hold any other indented text.
pub(super) fn blocked_paths(output: &str) -> Vec<String> {
    output
        .split('\n')
        .filter_map(|line| INDENTED.captures(line))
        .map(|captures| captures[1].to_owned())
        .filter(|path| is_revision_path(path))
        .take(BLOCKED_PATH_LIMIT)
        .collect()
}
