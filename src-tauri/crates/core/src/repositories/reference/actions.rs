//! Applies one reference action: foreseeable refusals first, then exactly one local Git command,
//! and around it the pushes that publish or delete the reference on remotes.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use regex::Regex;

use super::read::{conforming_head, read_head, read_options, trim};
use super::{
    read_reference_context, ReferenceActionInput, ReferenceContextInput, ReferencePurpose, RepositoryBranch,
    RepositoryReferenceAction as Action, RepositoryReferenceActionResult, RepositoryReferenceContext,
    RepositoryReferenceFailureReason as Reason, RepositoryReferenceStartPoint, RepositoryReferenceTracking,
    StaleReferenceSnapshotError, REFERENCE_READ_TIMEOUT_MS,
};
use crate::dto::{FailureReason, HeadState, OperationKind, RepositoryHead};
use crate::git::{redact_url_credentials, AuthPolicy, GitRun, RunOptions};
use crate::ipc::validate::is_repository_id;
use crate::repositories::branch_deletion::{
    branch_in_use, branches_changed, deletion_command, deletion_output, forget_configuration, ReviewedBranch,
};
use crate::repositories::files_in_the_way::{refuse_overwriting_ignored, Incoming, KEEP_IGNORED};
use crate::repositories::network::{classify_network_failure, last_fetched_commit, ProgressCollector};
use crate::repositories::remote::is_allowed_remote_url;
use crate::repositories::signing::RepositorySigningMode;
use crate::text::{contract_len, truncate_utf16, utf16_len};
use crate::{git_args, Error, Result};

/// A checkout writes the working tree and can run filters and post-checkout hooks.
const REFERENCE_WRITE_TIMEOUT_MS: u64 = 120_000;
const REFERENCE_WRITE_OUTPUT_LIMIT: usize = 1024 * 1024;
const PUSH_TIMEOUT_MS: u64 = 10 * 60_000;
const OUTPUT_DISPLAY_LIMIT: usize = 64 * 1024;
const BLOCKED_PATH_LIMIT: usize = 200;
const MESSAGE_LIMIT: usize = 512;
const REMOTE_DELETED_ONLY: &str =
    "Remote deletion completed, but local references changed. The local reference was retained; review it again.";

/// One local Git invocation with backend-owned arguments.
struct ActionPlan {
    args: Vec<String>,
    message: String,
    /// A write touches the working tree, so it gets the longer bound and may run hooks.
    write: bool,
    stdin: Option<String>,
}

impl ActionPlan {
    fn new(args: Vec<String>, message: String) -> Self {
        Self {
            args,
            message,
            write: false,
            stdin: None,
        }
    }

    fn write(args: Vec<String>, message: String) -> Self {
        Self {
            write: true,
            ..Self::new(args, message)
        }
    }
}

struct ActionRefusal {
    reason: Reason,
    message: String,
    can_force: bool,
}

impl ActionRefusal {
    fn new(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            can_force: false,
        }
    }

    fn forceable(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            can_force: true,
            ..Self::new(reason, message)
        }
    }
}

fn not_found(message: &str) -> ActionRefusal {
    ActionRefusal::new(Reason::NotFound, message)
}

/// The pushes that belong to an action.
struct RemoteUpdate {
    remotes: Vec<String>,
    /// The reference on the remote, which for a branch is its configured upstream.
    full_name: String,
    deleting: bool,
    /// The object the reference may be deleted at on the remote. For a branch that is the commit the
    /// last fetch brought here. What a tag is on the remote is not known here; the user reviewed the
    /// tag of this repository.
    reviewed: Option<String>,
}

/// Creates, renames, deletes, checks out, or retargets one reference. The context is read again
/// here, inside the caller's per-repository mutation queue, so the renderer's token is a
/// compare-and-swap guard ([`StaleReferenceSnapshotError`]); a refusal Git or this service can
/// foresee comes back as a structured result, not an error.
///
/// A checkout that moved HEAD and then failed in a `post-checkout` hook is applied; its message and
/// output report the hook.
///
/// `Err` is left for what is not Git refusing the action: cancellation of the local command, a
/// process that cannot start, output beyond its budget. A push that does not complete, for
/// whatever reason, is a blocked result that says what was kept.
pub async fn apply_reference_action(
    runner: &dyn GitRun,
    input: &ReferenceActionInput,
) -> Result<RepositoryReferenceActionResult> {
    let action = &input.action;
    let cwd = input.context.cwd.as_path();
    let purpose = if action.checks_out() {
        ReferencePurpose::Checkout
    } else {
        ReferencePurpose::Display
    };
    let context = read_reference_context(runner, &input.context, purpose).await?;
    if context.snapshot != input.snapshot {
        return Err(StaleReferenceSnapshotError.into());
    }

    if let Some(refusal) = refuse_action(runner, cwd, &context, action).await? {
        return blocked(input, refusal);
    }
    let plan = match plan_action(&context, action) {
        Ok(plan) => plan,
        Err(refusal) => return blocked(input, refusal),
    };
    let forced = forced_deletion(&context, action);
    if !forced.is_empty() {
        if let Some(used) = branch_in_use(runner, cwd, &input.context.git_dir, &forced).await? {
            return blocked(input, ActionRefusal::new(Reason::CheckedOut, used));
        }
    }

    let mut update = remote_update(&context, action);
    if let Some(upstream) = deleted_upstream(&context, action) {
        update.reviewed = last_fetched_commit(runner, cwd, upstream).await?;
        if update.reviewed.is_none() {
            return blocked(
                input,
                not_found(
                    "The remote branch is not known in this repository, so its commits cannot be reviewed. Fetch first, or delete only the local branch.",
                ),
            );
        }
    }
    // Retain the local recovery point if a remote refuses deletion or the transfer is cancelled.
    if update.deleting {
        if let Some(failure) = update_remotes(runner, input, &plan, &update).await {
            return conforming(failure);
        }
        if !update.remotes.is_empty() {
            let latest = ReferenceContextInput {
                head: read_head(runner, cwd).await?,
                ..input.context.clone()
            };
            let latest = read_reference_context(runner, &latest, ReferencePurpose::Display).await?;
            if latest.snapshot != input.snapshot {
                return blocked(input, ActionRefusal::new(Reason::Other, REMOTE_DELETED_ONLY));
            }
        }
    }

    if let Some(target) = checkout_target(&context, action).filter(|_| input.context.head.commit.is_some()) {
        let incoming = Incoming::Files(target);
        if let Some(refusal) = refuse_overwriting_ignored(runner, cwd, incoming, "the checkout").await? {
            return blocked(input, ActionRefusal::new(Reason::LocalChanges, refusal));
        }
    }

    let creates_tag = matches!(action, Action::CreateTag { .. });
    let pushes_tag = matches!(action, Action::PushTag { .. });
    let progress = progress_collector(input);
    if let Some(on_command) = &input.on_command {
        on_command(&plan.args);
    }
    let mut options = RunOptions::new(cwd)
        .timeout_ms(if pushes_tag {
            PUSH_TIMEOUT_MS
        } else if plan.write || creates_tag {
            REFERENCE_WRITE_TIMEOUT_MS
        } else {
            REFERENCE_READ_TIMEOUT_MS
        })
        .max_output_bytes(REFERENCE_WRITE_OUTPUT_LIMIT)
        .cancel(input.cancel.clone())
        .authentication(if pushes_tag {
            AuthPolicy::Prompt
        } else {
            AuthPolicy::Silent
        });
    if input.on_output.is_some() {
        options = options.on_stderr(progress.callback());
    }
    if let Some(stdin) = &plan.stdin {
        options = options.stdin(stdin.as_bytes());
    }
    let result = runner.run(&plan.args, options).await;
    progress.flush();
    let result = match result {
        Ok(result) => result,
        Err(error) if action.checks_out() && (error.is_timeout() || error.is_cancelled()) => {
            let head = read_head(runner, cwd).await?;
            if checkout_completed(&input.context.head, &head, action) {
                return conforming(RepositoryReferenceActionResult::Applied {
                    repository_id: input.context.repository_id.clone(),
                    kind: action.kind(),
                    message: message_with_notice(
                        &plan.message,
                        " Git was stopped after the checkout, before it had run its hook to the end.",
                    ),
                    output: String::new(),
                    head,
                    requires_recovery: None,
                });
            }
            let how = if error.is_cancelled() {
                "was cancelled"
            } else {
                "took too long and was stopped"
            };
            let message = match &head.name {
                _ if head != input.context.head => {
                    format!("The checkout {how}. Refresh the repository to see what is checked out now.")
                }
                Some(name) => format!(
                    "The checkout {how}, and '{name}' is still checked out. Files Git had already replaced show in \
                     Local Changes."
                ),
                None => format!(
                    "The checkout {how}, and the same commit is still checked out. Files Git had already replaced \
                     show in Local Changes."
                ),
            };
            return blocked(input, ActionRefusal::new(Reason::Other, bounded_message(&message)));
        }
        Err(error) if error.is_timeout() => {
            return blocked(
                input,
                ActionRefusal::new(
                    Reason::Other,
                    "Git was stopped before it reported the result. Refresh the repository to see what changed.",
                ),
            );
        }
        Err(error) => {
            let Some(command) = error.git_command() else {
                return Err(error);
            };
            let full_output = display_output(&command.stdout_text(), &command.stderr);
            if action.checks_out() {
                let head = read_head(runner, cwd).await?;
                if checkout_completed(&input.context.head, &head, action) {
                    return conforming(RepositoryReferenceActionResult::Applied {
                        repository_id: input.context.repository_id.clone(),
                        kind: action.kind(),
                        message: message_with_notice(
                            &plan.message,
                            " The checkout completed, but a hook reported a failure.",
                        ),
                        output: full_output,
                        head,
                        requires_recovery: None,
                    });
                }
            }
            if !forced.is_empty() && branches_changed(runner, cwd, &forced).await? {
                let message = if update.remotes.is_empty() {
                    "Local references changed at that moment, so nothing was deleted. Review them again."
                } else {
                    REMOTE_DELETED_ONLY
                };
                return blocked(input, ActionRefusal::new(Reason::Other, message));
            }
            let failure = classify_failure(action, &full_output);
            if let Action::DeleteReferences { full_names, .. } = action {
                // Git deletes one after the other and goes on after one it refuses.
                let kept = existing_references(runner, cwd, full_names).await?;
                if kept.is_empty() {
                    return conforming(RepositoryReferenceActionResult::Applied {
                        repository_id: input.context.repository_id.clone(),
                        kind: action.kind(),
                        message: message_with_notice(&plan.message, " Git reported a failure all the same."),
                        output: full_output,
                        head: read_head(runner, cwd).await?,
                        requires_recovery: None,
                    });
                }
                if kept.len() < full_names.len() {
                    return conforming(RepositoryReferenceActionResult::Blocked {
                        repository_id: input.context.repository_id.clone(),
                        kind: action.kind(),
                        reason: failure.reason,
                        message: partly_deleted(full_names, &kept, &failure),
                        output: full_output,
                        // The selection as a whole no longer exists.
                        can_force: false,
                        paths: Vec::new(),
                    });
                }
            }
            // A signer's own words can name keys and agents, so a tag failure shows no output.
            let output = if creates_tag { String::new() } else { full_output };
            return conforming(RepositoryReferenceActionResult::Blocked {
                repository_id: input.context.repository_id.clone(),
                kind: action.kind(),
                reason: failure.reason,
                message: bounded_message(&failure.message),
                paths: blocked_paths(&output),
                output,
                can_force: failure.can_force,
            });
        }
    };

    forget_configuration(runner, cwd, &forced).await;
    // The remote-tracking branch is gone as well, so the commit is named to bring the branch back with.
    let branch = update.full_name.strip_prefix("refs/heads/");
    let deleted_upstream = branch
        .zip(update.reviewed.as_ref())
        .into_iter()
        .flat_map(|deleted| update.remotes.iter().map(move |remote| (remote, deleted)))
        .map(|(remote, (name, commit))| format!("Deleted remote branch {remote}/{name} (was {commit}).\n"))
        .collect::<String>();
    if !update.deleting {
        if let Some(failure) = update_remotes(runner, input, &plan, &update).await {
            return conforming(failure);
        }
    }

    conforming(RepositoryReferenceActionResult::Applied {
        repository_id: input.context.repository_id.clone(),
        kind: action.kind(),
        message: bounded_message(&plan.message),
        output: if creates_tag {
            String::new()
        } else if !forced.is_empty() {
            display_output(&format!("{deleted_upstream}{}", deletion_output(&forced)), "")
        } else {
            display_output(&format!("{deleted_upstream}{}", result.text()), &result.stderr)
        },
        head: read_head(runner, cwd).await?,
        requires_recovery: None,
    })
}

/// The revision whose files a checkout brings.
fn checkout_target<'a>(context: &'a RepositoryReferenceContext, action: &'a Action) -> Option<&'a str> {
    match action {
        Action::CreateBranch {
            checkout: true,
            start_point,
            ..
        } => resolve_start_point(context, start_point),
        Action::CheckoutBranch { full_name, .. } => {
            find_branch(context, full_name).map(|branch| branch.target.as_str())
        }
        Action::CheckoutRemoteBranch { full_name, .. } => Some(full_name),
        Action::CheckoutCommit { commit_id, .. } => Some(commit_id),
        _ => None,
    }
}

/// Whether a checkout that Git reported as failed has nevertheless moved HEAD to what was asked for.
/// Git runs `post-checkout` after HEAD, the index and the files are in place and returns the hook's
/// status as its own. A HEAD that was already there proves nothing: a locked index, for example,
/// refuses checking out the detached commit HEAD is on.
fn checkout_completed(before: &RepositoryHead, after: &RepositoryHead, action: &Action) -> bool {
    let on_branch = |name: &str| after.state == HeadState::Branch && after.name.as_deref() == Some(name);
    before != after
        && match action {
            Action::CheckoutBranch { full_name, .. } => full_name.strip_prefix("refs/heads/").is_some_and(on_branch),
            Action::CreateBranch { name, .. } | Action::CheckoutRemoteBranch { name, .. } => on_branch(name),
            Action::CheckoutCommit { commit_id, .. } => {
                after.state == HeadState::Detached && after.commit.as_ref() == Some(commit_id)
            }
            _ => false,
        }
}

fn progress_collector(input: &ReferenceActionInput) -> Arc<ProgressCollector> {
    let on_progress = input.on_progress.clone();
    let on_output = input.on_output.clone();
    Arc::new(ProgressCollector::new(
        move |value| {
            if let Some(on_progress) = &on_progress {
                on_progress(value);
            }
        },
        move |line| {
            if let Some(on_output) = &on_output {
                on_output(&format!("{line}\n"));
            }
        },
    ))
}

fn find_branch<'a>(context: &'a RepositoryReferenceContext, full_name: &str) -> Option<&'a RepositoryBranch> {
    context.branches.iter().find(|branch| branch.full_name == full_name)
}

fn remote_update(context: &RepositoryReferenceContext, action: &Action) -> RemoteUpdate {
    match action {
        Action::CreateTag { name, push_remote, .. } => RemoteUpdate {
            remotes: push_remote.iter().cloned().collect(),
            full_name: format!("refs/tags/{name}"),
            deleting: false,
            reviewed: None,
        },
        Action::DeleteTag {
            full_name,
            remote_names,
        } => {
            let mut seen = HashSet::new();
            let tag = context.tags.iter().find(|tag| tag.full_name == *full_name);
            RemoteUpdate {
                remotes: remote_names
                    .iter()
                    .flatten()
                    .filter(|remote| seen.insert(remote.as_str()))
                    .cloned()
                    .collect(),
                full_name: full_name.clone(),
                deleting: true,
                reviewed: tag.map(|tag| tag.object_id.clone()),
            }
        }
        Action::DeleteBranch {
            full_name,
            delete_upstream,
            ..
        } => {
            let branch = find_branch(context, full_name);
            RemoteUpdate {
                remotes: branch
                    .filter(|_| *delete_upstream == Some(true))
                    .and_then(|branch| branch.upstream_remote.clone())
                    .into_iter()
                    .collect(),
                full_name: format!(
                    "refs/heads/{}",
                    branch
                        .and_then(|branch| branch.upstream_branch.as_deref())
                        .unwrap_or_default()
                ),
                deleting: true,
                reviewed: None,
            }
        }
        _ => RemoteUpdate {
            remotes: Vec::new(),
            full_name: String::new(),
            deleting: false,
            reviewed: None,
        },
    }
}

/// The remote-tracking branch of the upstream that an action deletes on the remote.
fn deleted_upstream<'a>(context: &'a RepositoryReferenceContext, action: &Action) -> Option<&'a str> {
    match action {
        Action::DeleteBranch {
            full_name,
            delete_upstream: Some(true),
            ..
        } => find_branch(context, full_name)?.upstream_full_name.as_deref(),
        _ => None,
    }
}

/// Pushes the reference to each remote in turn, or deletes it there. Stops at the first remote that
/// does not complete and describes what was kept and which remotes were already updated.
async fn update_remotes(
    runner: &dyn GitRun,
    input: &ReferenceActionInput,
    plan: &ActionPlan,
    update: &RemoteUpdate,
) -> Option<RepositoryReferenceActionResult> {
    let full_name = &update.full_name;
    let mut completed: Vec<&str> = Vec::new();
    for remote in &update.remotes {
        let mut args = git_args!["push", "--progress", "--porcelain", "--no-follow-tags"];
        if let Some(commit) = &update.reviewed {
            // What somebody else pushed there meanwhile is nowhere here.
            args.push(format!("--force-with-lease={full_name}:{commit}"));
        }
        args.extend(git_args![
            "--",
            remote.as_str(),
            if update.deleting {
                format!(":{full_name}")
            } else {
                format!("{full_name}:{full_name}")
            },
        ]);
        if let Some(on_command) = &input.on_command {
            on_command(&args);
        }
        let progress = progress_collector(input);
        let options = RunOptions::new(&input.context.cwd)
            .timeout_ms(PUSH_TIMEOUT_MS)
            .max_output_bytes(REFERENCE_WRITE_OUTPUT_LIMIT)
            .cancel(input.cancel.clone())
            .authentication(AuthPolicy::Prompt)
            .on_stderr(progress.callback());
        let result = runner.run(&args, options).await;
        progress.flush();
        let Err(error) = result else {
            completed.push(remote);
            continue;
        };
        let output = error
            .git_command()
            .map(|command| display_output(&command.stdout_text(), &command.stderr))
            .unwrap_or_default();
        let explanation = if output.is_empty() {
            "Remote update did not complete. Refresh before retrying.".to_owned()
        } else {
            let kind = if update.deleting {
                OperationKind::DeleteRemoteBranch
            } else {
                OperationKind::Push
            };
            let failure = classify_network_failure(kind, &output);
            if failure.reason == FailureReason::Lease && full_name.starts_with("refs/tags/") {
                match remote_object(runner, input, remote, full_name).await {
                    // Not there, so there is nothing to delete.
                    Ok(None) => {
                        completed.push(remote);
                        continue;
                    }
                    Ok(Some(object)) => other_tag(
                        remote,
                        &format!("is another one ({})", object.get(..7).unwrap_or(&object)),
                    ),
                    Err(_) => other_tag(remote, "is not the one here"),
                }
            } else {
                failure.message.to_owned()
            }
        };
        let kept = if update.deleting {
            "The local reference was retained."
        } else {
            plan.message.as_str()
        };
        let finished = if completed.is_empty() {
            String::new()
        } else {
            format!(" Completed remotes: {}.", completed.join(", "))
        };
        return Some(RepositoryReferenceActionResult::Blocked {
            repository_id: input.context.repository_id.clone(),
            kind: input.action.kind(),
            reason: Reason::Other,
            message: bounded_message(&format!("{kept} {explanation}{finished}")),
            output,
            can_force: false,
            paths: Vec::new(),
        });
    }
    None
}

fn other_tag(remote: &str, difference: &str) -> String {
    format!(
        "The tag on '{remote}' {difference}, so it was not deleted there. To review it, delete the tag only here and \
         fetch the tags of that remote."
    )
}

/// The object a reference names on the remote now.
async fn remote_object(
    runner: &dyn GitRun,
    input: &ReferenceActionInput,
    remote: &str,
    full_name: &str,
) -> Result<Option<String>> {
    let options = RunOptions::new(&input.context.cwd)
        .timeout_ms(PUSH_TIMEOUT_MS)
        .max_output_bytes(REFERENCE_WRITE_OUTPUT_LIMIT)
        .cancel(input.cancel.clone())
        .authentication(AuthPolicy::Prompt);
    let listed = runner
        .run(&git_args!["ls-remote", "--refs", "--", remote, full_name], options)
        .await?
        .text();
    Ok(listed.lines().find_map(|line| {
        let (object, name) = line.split_once('\t')?;
        (name == full_name).then(|| object.to_owned())
    }))
}

/// The branches an action deletes whether or not they are merged. Without force Git itself refuses
/// a branch whose commits are nowhere else, whatever was added to it.
fn forced_deletion<'a>(context: &'a RepositoryReferenceContext, action: &'a Action) -> Vec<ReviewedBranch<'a>> {
    let full_names = match action {
        Action::DeleteBranch {
            full_name, force: true, ..
        } => std::slice::from_ref(full_name),
        Action::DeleteReferences {
            full_names,
            force: true,
        } if selects_branches(full_names) => full_names.as_slice(),
        _ => return Vec::new(),
    };
    full_names
        .iter()
        .filter_map(|full_name| find_branch(context, full_name))
        .map(|branch| ReviewedBranch {
            full_name: &branch.full_name,
            commit: &branch.target,
        })
        .collect()
}

/// The selected references that are still there, in the order of the selection.
async fn existing_references<'a>(runner: &dyn GitRun, cwd: &Path, full_names: &'a [String]) -> Result<Vec<&'a str>> {
    let mut args = git_args!["for-each-ref", "--format=%(refname)", "--"];
    args.extend(full_names.iter().cloned());
    let listed = runner.run(&args, read_options(cwd)).await?.text();
    let listed: HashSet<&str> = listed.lines().collect();
    Ok(full_names
        .iter()
        .map(String::as_str)
        .filter(|name| listed.contains(name))
        .collect())
}

/// What became of a selection of which Git deleted only a part.
fn partly_deleted(full_names: &[String], kept: &[&str], failure: &ActionRefusal) -> String {
    const NAMED: usize = 3;
    let branches = selects_branches(full_names);
    let prefix = reference_prefix(branches);
    let mut names = kept
        .iter()
        .take(NAMED)
        .map(|name| format!("'{}'", truncate_utf16(name.strip_prefix(prefix).unwrap_or(name), 80)))
        .collect::<Vec<_>>()
        .join(", ");
    if kept.len() > NAMED {
        names.push_str(&format!(" and {} more", kept.len() - NAMED));
    }
    let why = match failure.reason {
        Reason::NotMerged => {
            "Git keeps a branch with commits that are not merged. To delete it anyway, delete it on its own."
        }
        Reason::Other => "Review them again.",
        _ => failure.message.as_str(),
    };
    bounded_message(&format!(
        "Deleted {} of {} {}. Not deleted: {names}. {why}",
        full_names.len() - kept.len(),
        full_names.len(),
        if branches { "branches" } else { "tags" },
    ))
}

/// Turns one validated action into exactly one Git invocation with backend-owned arguments.
fn plan_action(
    context: &RepositoryReferenceContext,
    action: &Action,
) -> std::result::Result<ActionPlan, ActionRefusal> {
    let branch = |full_name: &str| {
        find_branch(context, full_name)
            .map(|branch| branch.name.as_str())
            .ok_or_else(|| not_found("That branch is no longer in this repository."))
    };
    let tag = |full_name: &str| {
        context
            .tags
            .iter()
            .find(|tag| tag.full_name == full_name)
            .ok_or_else(|| not_found("That tag is no longer in this repository."))
    };
    let forced = forced_deletion(context, action);
    let forced_plan = |message: String| {
        let (args, commands) = deletion_command(&forced);
        ActionPlan {
            stdin: Some(commands),
            ..ActionPlan::new(args, message)
        }
    };
    Ok(match action {
        Action::DeleteReferences { full_names, .. } => {
            let branches = selects_branches(full_names);
            let noun = if branches { "branches" } else { "tags" };
            let message = format!("Deleted {} {noun} locally.", full_names.len());
            if !forced.is_empty() {
                return Ok(forced_plan(message));
            }
            let prefix = reference_prefix(branches);
            let mut args = git_args![if branches { "branch" } else { "tag" }, "-d", "--"];
            args.extend(
                full_names
                    .iter()
                    .map(|name| name.strip_prefix(prefix).unwrap_or(name).to_owned()),
            );
            ActionPlan::new(args, message)
        }
        Action::CreateBranch {
            name,
            start_point,
            checkout,
            tracking,
            ..
        } => {
            let revision = start_revision(context, start_point)?;
            let tracking = match tracking {
                RepositoryReferenceTracking::Track => Some("--track".to_owned()),
                RepositoryReferenceTracking::NoTrack => Some("--no-track".to_owned()),
                RepositoryReferenceTracking::Auto => None,
            };
            if *checkout {
                let mut args = git_args!["checkout", KEEP_IGNORED, "-b", name.as_str()];
                args.extend(tracking);
                args.extend(git_args![revision, "--"]);
                ActionPlan::write(args, format!("Created and checked out '{name}'."))
            } else {
                let mut args = git_args!["branch"];
                args.extend(tracking);
                args.extend(git_args![name.as_str(), revision]);
                ActionPlan::new(args, format!("Created branch '{name}'."))
            }
        }
        Action::RenameBranch { full_name, name } => {
            let current = branch(full_name)?;
            ActionPlan::new(
                git_args!["branch", "--move", current, name.as_str()],
                format!("Renamed '{current}' to '{name}'."),
            )
        }
        Action::DeleteBranch { full_name, force, .. } => {
            let name = branch(full_name)?;
            let message = format!("Deleted branch '{name}'.");
            if *force {
                forced_plan(message)
            } else {
                ActionPlan::new(git_args!["branch", "--delete", name], message)
            }
        }
        Action::SetUpstream { full_name, upstream } => {
            let name = branch(full_name)?;
            let Some(upstream) = upstream else {
                return Ok(ActionPlan::new(
                    git_args!["branch", "--unset-upstream", name],
                    format!("'{name}' no longer tracks a branch."),
                ));
            };
            let remote_branches = context
                .remote_branches
                .iter()
                .map(|name| (name.as_str(), format!("refs/remotes/{name}")));
            let branches = context
                .branches
                .iter()
                .map(|branch| (branch.name.as_str(), branch.full_name.clone()));
            let mut candidates = remote_branches
                .chain(branches)
                .filter(|(name, full_name)| full_name == upstream || *name == upstream.as_str());
            let (Some((_, target)), None) = (candidates.next(), candidates.next()) else {
                return Err(not_found(
                    "Choose an unambiguous upstream reference from the refreshed list.",
                ));
            };
            ActionPlan::new(
                git_args!["branch", format!("--set-upstream-to={target}"), name],
                format!("'{name}' now tracks '{upstream}'."),
            )
        }
        Action::CheckoutBranch { full_name, .. } => {
            let name = branch(full_name)?;
            ActionPlan::write(
                git_args!["checkout", KEEP_IGNORED, "--no-guess", name, "--"],
                format!("Checked out '{name}'."),
            )
        }
        Action::CheckoutRemoteBranch { full_name, name, .. } => {
            let remote = short_remote_name(full_name);
            if !context.remote_branches.iter().any(|branch| branch == remote) {
                return Err(not_found("That remote branch is no longer in this repository."));
            }
            ActionPlan::write(
                git_args![
                    "checkout",
                    KEEP_IGNORED,
                    "-b",
                    name.as_str(),
                    "--track",
                    full_name.as_str(),
                    "--"
                ],
                format!("Checked out '{name}' tracking '{remote}'."),
            )
        }
        Action::CheckoutCommit { commit_id, .. } => ActionPlan::write(
            git_args!["checkout", KEEP_IGNORED, "--detach", commit_id.as_str(), "--"],
            format!("Checked out {} with a detached HEAD.", truncate_utf16(commit_id, 7)),
        ),
        Action::CreateTag {
            signing,
            name,
            start_point,
            message,
            ..
        } => {
            let revision = start_revision(context, start_point)?;
            let message = message.replace("\r\n", "\n").replace('\r', "\n");
            let mut args = Vec::new();
            if *signing == Some(RepositorySigningMode::Gpg) {
                args.extend(git_args!["-c", "gpg.format=openpgp"]);
            }
            args.extend(git_args!["tag", "--annotate"]);
            match signing {
                Some(RepositorySigningMode::Gpg) => args.push("--sign".to_owned()),
                Some(RepositorySigningMode::Unsigned) => args.push("--no-sign".to_owned()),
                Some(RepositorySigningMode::Inherit) | None => {}
            }
            args.extend(git_args!["--cleanup=whitespace", "--file=-", name.as_str(), revision]);
            ActionPlan {
                stdin: Some(format!("{}\n", trim(&message))),
                ..ActionPlan::new(args, format!("Created annotated tag '{name}'."))
            }
        }
        Action::DeleteTag { full_name, .. } => {
            let name = tag(full_name)?.name.as_str();
            ActionPlan::new(git_args!["tag", "--delete", name], format!("Deleted tag '{name}'."))
        }
        Action::PushTag { full_name, remote } => {
            let name = tag(full_name)?.name.as_str();
            ActionPlan::write(
                git_args![
                    "push",
                    "--progress",
                    "--porcelain",
                    "--no-follow-tags",
                    "--",
                    remote.as_str(),
                    format!("{full_name}:{full_name}")
                ],
                format!("Pushed tag '{name}' to '{remote}'."),
            )
        }
    })
}

/// A selection is of one kind, decided by its first entry.
fn selects_branches(full_names: &[String]) -> bool {
    full_names.first().is_some_and(|name| name.starts_with("refs/heads/"))
}

fn reference_prefix(branches: bool) -> &'static str {
    if branches {
        "refs/heads/"
    } else {
        "refs/tags/"
    }
}

/// Refusals this service can state precisely, before Git produces a message of its own.
async fn refuse_action(
    runner: &dyn GitRun,
    cwd: &Path,
    context: &RepositoryReferenceContext,
    action: &Action,
) -> Result<Option<ActionRefusal>> {
    let Action::DeleteReferences { full_names, force } = action else {
        if let Some(refusal) = refuse_option_like_name(context, action) {
            return Ok(Some(refusal));
        }
        return refuse_single_action(runner, cwd, context, action).await;
    };
    let branches = selects_branches(full_names);
    let prefix = reference_prefix(branches);
    let distinct: HashSet<&String> = full_names.iter().collect();
    if distinct.len() != full_names.len() || full_names.iter().any(|name| !name.starts_with(prefix)) {
        return Ok(Some(not_found(
            "Select distinct local branches or tags, without mixing reference types.",
        )));
    }
    for full_name in full_names {
        if branches {
            if find_branch(context, full_name).is_none() {
                return Ok(Some(not_found("A selected branch no longer exists.")));
            }
            let single = Action::DeleteBranch {
                full_name: full_name.clone(),
                force: *force,
                delete_upstream: None,
            };
            if let Some(refusal) = refuse_single_action(runner, cwd, context, &single).await? {
                return Ok(Some(refusal));
            }
        } else if !context.tags.iter().any(|tag| tag.full_name == *full_name) {
            return Ok(Some(not_found("A selected tag no longer exists.")));
        }
    }
    Ok(None)
}

/// Refuses the actions that hand Git the short name of an existing branch or tag where an option
/// could stand, when that name begins with a dash. The application never creates such a name, but a
/// repository may contain one, and `git checkout --no-guess -f --` discards local changes instead of
/// checking out the branch `-f`. Deleting several references separates the names with `--`, and
/// pushing a tag or starting from a reference uses its full name, so those stay available.
fn refuse_option_like_name(context: &RepositoryReferenceContext, action: &Action) -> Option<ActionRefusal> {
    let (name, advice) = match action {
        Action::CheckoutBranch { full_name, .. }
        | Action::DeleteBranch { full_name, .. }
        | Action::RenameBranch { full_name, .. }
        | Action::SetUpstream { full_name, .. } => (
            &find_branch(context, full_name)?.name,
            " Rename the branch with Git first: git branch -m -- <old name> <new name>.",
        ),
        Action::DeleteTag { full_name, .. } => (
            &context.tags.iter().find(|tag| tag.full_name == *full_name)?.name,
            " Delete the tag with Git instead: git tag -d -- <name>.",
        ),
        _ => return None,
    };
    name.starts_with('-').then(|| {
        let problem = format!("'{name}' begins with a dash, so Git could read it as an option.");
        ActionRefusal::new(Reason::InvalidName, message_with_notice(&problem, advice))
    })
}

async fn refuse_single_action(
    runner: &dyn GitRun,
    cwd: &Path,
    context: &RepositoryReferenceContext,
    action: &Action,
) -> Result<Option<ActionRefusal>> {
    let mut selected_remotes: Vec<&str> = Vec::new();
    match action {
        Action::DeleteBranch {
            full_name,
            delete_upstream: Some(true),
            ..
        } => {
            let upstream = find_branch(context, full_name).and_then(|branch| {
                branch.upstream_branch.as_deref().filter(|name| !name.is_empty())?;
                branch.upstream_remote.as_deref().filter(|remote| *remote != ".")
            });
            let Some(remote) = upstream else {
                return Ok(Some(not_found(
                    "This branch has no configured remote upstream to delete.",
                )));
            };
            selected_remotes.push(remote);
        }
        Action::CreateTag {
            push_remote: Some(remote),
            ..
        }
        | Action::PushTag { remote, .. } => selected_remotes.push(remote),
        Action::DeleteTag {
            remote_names: Some(remotes),
            ..
        } => selected_remotes.extend(remotes.iter().map(String::as_str)),
        _ => {}
    }
    if selected_remotes
        .iter()
        .any(|remote| !context.remotes.iter().any(|configured| configured == remote))
    {
        return Ok(Some(not_found(
            "A selected remote is no longer configured. Review the remote selection again.",
        )));
    }
    let mut checked = HashSet::new();
    for remote in selected_remotes {
        if !checked.insert(remote) {
            continue;
        }
        let urls = runner
            .run(
                &git_args!["remote", "get-url", "--push", "--all", remote],
                read_options(cwd),
            )
            .await?;
        if urls
            .text()
            .split('\n')
            .map(|url| url.strip_suffix('\r').unwrap_or(url))
            .any(|url| !url.is_empty() && !is_allowed_remote_url(url))
        {
            return Ok(Some(ActionRefusal::new(
                Reason::Other,
                format!("The configured transport for '{remote}' is unavailable. Review its URL first."),
            )));
        }
    }

    if let Some(name) = action.new_name() {
        let (namespace, noun) = if matches!(action, Action::CreateTag { .. }) {
            ("tags", "tag")
        } else {
            ("heads", "branch")
        };
        if !is_valid_reference_name(runner, cwd, namespace, name).await? {
            return Ok(Some(ActionRefusal::new(
                Reason::InvalidName,
                format!("Git does not accept '{name}' as a {noun} name."),
            )));
        }
        let branch_exists = || context.branches.iter().any(|branch| branch.name == name);
        let existing = match action {
            Action::CreateBranch { .. } | Action::RenameBranch { .. } if branch_exists() => {
                Some(format!("A branch named '{name}' already exists."))
            }
            Action::CheckoutRemoteBranch { .. } if branch_exists() => Some(format!(
                "A local branch named '{name}' already exists. Check it out instead."
            )),
            Action::CreateTag { .. } if context.tags.iter().any(|tag| tag.name == name) => {
                Some(format!("A tag named '{name}' already exists."))
            }
            _ => None,
        };
        if let Some(message) = existing {
            return Ok(Some(ActionRefusal::new(Reason::Exists, message)));
        }
    }

    let branch = match action {
        Action::CheckoutRemoteBranch { .. } | Action::DeleteTag { .. } => None,
        _ => action.full_name().and_then(|full_name| find_branch(context, full_name)),
    };
    if let Some(branch) = branch {
        let name = &branch.name;
        if let Some(path) = &branch.worktree_path {
            if !matches!(action, Action::SetUpstream { .. }) {
                return Ok(Some(ActionRefusal::new(
                    Reason::CheckedOut,
                    format!("'{name}' is checked out in the worktree at {path}."),
                )));
            }
        }
        match action {
            Action::DeleteBranch { .. } if branch.is_head => {
                return Ok(Some(ActionRefusal::new(
                    Reason::CurrentBranch,
                    format!("'{name}' is the current branch. Check out another branch before deleting it."),
                )));
            }
            Action::CheckoutBranch { .. } if branch.is_head => {
                return Ok(Some(ActionRefusal::new(
                    Reason::Other,
                    format!("'{name}' is already checked out."),
                )));
            }
            Action::DeleteBranch { force: false, .. } if !branch.merged => {
                return Ok(Some(ActionRefusal::forceable(
                    Reason::NotMerged,
                    format!("'{name}' is not fully merged into the current branch."),
                )));
            }
            _ => {}
        }
    }

    if action.checks_out() {
        if let Some(operation) = context.pending_operation {
            return Ok(Some(ActionRefusal::new(
                Reason::PendingOperation,
                format!(
                    "Finish or abort the {} in progress before checking out.",
                    operation.as_str()
                ),
            )));
        }
        if context.conflicted_count > 0 {
            return Ok(Some(ActionRefusal::new(
                Reason::LocalChanges,
                "Resolve the unmerged files before checking out.",
            )));
        }
    }
    Ok(None)
}

fn short_remote_name(full_name: &str) -> &str {
    full_name.strip_prefix("refs/remotes/").unwrap_or(full_name)
}

/// A start point is a commit this window already saw or a reference the same read reported. Nothing
/// else reaches Git, so the renderer cannot supply revision syntax such as `HEAD@{1}` or
/// `:/subject`.
fn resolve_start_point<'a>(
    context: &RepositoryReferenceContext,
    start_point: &'a RepositoryReferenceStartPoint,
) -> Option<&'a str> {
    let full_name = match start_point {
        RepositoryReferenceStartPoint::Commit { commit_id } => return Some(commit_id),
        RepositoryReferenceStartPoint::Reference { full_name } => full_name,
    };
    let known = find_branch(context, full_name).is_some()
        || context.tags.iter().any(|tag| tag.full_name == *full_name)
        || full_name
            .strip_prefix("refs/remotes/")
            .is_some_and(|remote| context.remote_branches.iter().any(|branch| branch == remote));
    known.then_some(full_name)
}

fn start_revision<'a>(
    context: &RepositoryReferenceContext,
    start_point: &'a RepositoryReferenceStartPoint,
) -> std::result::Result<&'a str, ActionRefusal> {
    resolve_start_point(context, start_point)
        .ok_or_else(|| not_found("That starting point is no longer in this repository."))
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

static SIGNING_FAILED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)gpg failed|failed to sign|signing failed"));
static ALREADY_EXISTS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)already exists|cannot lock ref|exists; cannot create"));
static INVALID_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)is not a valid branch name|is not a valid (?:ref|tag) name"));
static NOT_MERGED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)not fully merged"));
static USED_BY_WORKTREE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)already used by worktree|used by worktree at"));
static LOCAL_CHANGES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)would be overwritten by checkout|would be overwritten by merge|please commit your changes")
});
static UNKNOWN_REVISION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?i)did not match any file\(s\) known to git|unknown revision|not a valid object name|no such branch")
});
static MISSING_IDENTITY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)please tell me who you are|unable to auto-detect email|empty ident name"));

fn classify_failure(action: &Action, output: &str) -> ActionRefusal {
    if SIGNING_FAILED.is_match(output) {
        return ActionRefusal::new(
            Reason::Other,
            "Signing failed or was cancelled. Check the configured key and native GPG agent before retrying.",
        );
    }
    if ALREADY_EXISTS.is_match(output) {
        return ActionRefusal::new(
            Reason::Exists,
            "Git refused the name because a reference already exists.",
        );
    }
    if INVALID_NAME.is_match(output) {
        return ActionRefusal::new(Reason::InvalidName, "Git does not accept that name.");
    }
    if NOT_MERGED.is_match(output) {
        return ActionRefusal::forceable(
            Reason::NotMerged,
            "That branch is not fully merged, so deleting it would drop its commits.",
        );
    }
    if USED_BY_WORKTREE.is_match(output) {
        return ActionRefusal::new(Reason::CheckedOut, "That branch is checked out in another worktree.");
    }
    if LOCAL_CHANGES.is_match(output) {
        return ActionRefusal::new(
            Reason::LocalChanges,
            "Local changes would be overwritten. Commit, stage, or stash them first.",
        );
    }
    if UNKNOWN_REVISION.is_match(output) {
        return not_found("Git could not find that reference any more.");
    }
    if MISSING_IDENTITY.is_match(output) {
        return ActionRefusal::new(
            Reason::Identity,
            "Git needs a tagger identity. Configure user.name and user.email for this repository.",
        );
    }
    ActionRefusal::new(Reason::Other, format!("Git could not {}.", action_description(action)))
}

fn action_description(action: &Action) -> String {
    match action {
        Action::CreateBranch { name, .. } => format!("create the branch '{name}'"),
        Action::RenameBranch { name, .. } => format!("rename that branch to '{name}'"),
        Action::DeleteBranch { .. } => "delete that branch".to_owned(),
        Action::DeleteReferences { .. } => "delete those references".to_owned(),
        Action::SetUpstream { .. } => "change the upstream branch".to_owned(),
        Action::CheckoutBranch { .. } | Action::CheckoutRemoteBranch { .. } => "check out that branch".to_owned(),
        Action::CheckoutCommit { .. } => "check out that commit".to_owned(),
        Action::CreateTag { name, .. } => format!("create the tag '{name}'"),
        Action::DeleteTag { .. } => "delete that tag".to_owned(),
        Action::PushTag { .. } => "push that tag".to_owned(),
    }
}

/// Collects the tab-indented paths Git lists under a "would be overwritten" refusal.
fn blocked_paths(output: &str) -> Vec<String> {
    output
        .split('\n')
        .filter_map(|line| line.strip_prefix('\t'))
        .filter(|path| !path.is_empty() && !path.contains(['\r', '\u{2028}', '\u{2029}']))
        .take(BLOCKED_PATH_LIMIT)
        .map(str::to_owned)
        .collect()
}

fn blocked(input: &ReferenceActionInput, refusal: ActionRefusal) -> Result<RepositoryReferenceActionResult> {
    conforming(RepositoryReferenceActionResult::Blocked {
        repository_id: input.context.repository_id.clone(),
        kind: input.action.kind(),
        reason: refusal.reason,
        message: bounded_message(&refusal.message),
        output: String::new(),
        can_force: refusal.can_force,
        paths: Vec::new(),
    })
}

/// Refuses a result the renderer's schema would reject, here where the cause is known.
fn conforming(result: RepositoryReferenceActionResult) -> Result<RepositoryReferenceActionResult> {
    let texts =
        (1..=MESSAGE_LIMIT).contains(&contract_len(result.message())) && contract_len(result.output()) <= 65_536;
    let acceptable = texts
        && match &result {
            RepositoryReferenceActionResult::Applied {
                repository_id, head, ..
            } => is_repository_id(repository_id) && conforming_head(head),
            RepositoryReferenceActionResult::Blocked {
                repository_id, paths, ..
            } => is_repository_id(repository_id) && paths.iter().all(|path| contract_len(path) <= 32_768),
        };
    if acceptable {
        Ok(result)
    } else {
        Err(Error::internal(
            "A reference action result is outside the IPC contract.",
        ))
    }
}

/// A reference name or a worktree path can be longer than one sentence of the result contract.
fn bounded_message(message: &str) -> String {
    if utf16_len(message) <= MESSAGE_LIMIT {
        message.to_owned()
    } else {
        format!("{}…", truncate_utf16(message, MESSAGE_LIMIT - 1))
    }
}

/// Appends a fixed notice, shortening the sentence before it when both do not fit.
fn message_with_notice(message: &str, notice: &str) -> String {
    let available = MESSAGE_LIMIT - utf16_len(notice);
    if utf16_len(message) <= available {
        format!("{message}{notice}")
    } else {
        format!("{}…{notice}", truncate_utf16(message, available - 1))
    }
}

/// Git itself decides whether a name is acceptable, including its platform-specific rules.
async fn is_valid_reference_name(runner: &dyn GitRun, cwd: &Path, namespace: &str, name: &str) -> Result<bool> {
    if name.starts_with('-') || name.contains('\0') {
        return Ok(false);
    }
    let options = RunOptions::new(cwd)
        .timeout_ms(REFERENCE_READ_TIMEOUT_MS)
        .max_output_bytes(4_096);
    let args = git_args!["check-ref-format", format!("refs/{namespace}/{name}")];
    match runner.run(&args, options).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

static TERMINAL_ESCAPE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\[[0-9;?]*[ -/]*[@-~]"));
static CONTROL_CHARACTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]"));

/// Keeps Git and hook output as bounded inert text: no escape sequences, no unbounded growth.
///
/// Unlike the network package's display output it keeps carriage returns, and a cut text including
/// its notice stays within the limit.
fn display_output(stdout: &str, stderr: &str) -> String {
    const NOTICE: &str = "\n… output truncated.";
    let combined = [stdout, stderr]
        .into_iter()
        .map(trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let plain = redact_url_credentials(&combined);
    let plain = TERMINAL_ESCAPE.replace_all(&plain, "");
    let plain = CONTROL_CHARACTER.replace_all(&plain, "");
    if utf16_len(&plain) > OUTPUT_DISPLAY_LIMIT {
        format!(
            "{}{NOTICE}",
            truncate_utf16(&plain, OUTPUT_DISPLAY_LIMIT - utf16_len(NOTICE))
        )
    } else {
        plain.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_output_is_bounded_inert_and_redacted() {
        assert_eq!(
            display_output(
                " out \n",
                "\u{1b}[31mred\u{1b}[0m\u{7} https://user:secret@example.test/x\n"
            ),
            "out\nred https://<redacted>@example.test/x"
        );
        assert_eq!(display_output("", "a\rb\tc"), "a\rb\tc");
        assert_eq!(display_output(" \n", ""), "");
        let exact = "x".repeat(OUTPUT_DISPLAY_LIMIT);
        assert_eq!(display_output(&exact, ""), exact);
        let long = display_output(&format!("{exact}x"), "");
        assert_eq!(utf16_len(&long), OUTPUT_DISPLAY_LIMIT);
        assert!(long.ends_with("x\n… output truncated."));
    }

    #[test]
    fn messages_are_bounded_in_utf16_units() {
        assert_eq!(bounded_message(&"a".repeat(512)), "a".repeat(512));
        let bounded = bounded_message(&"é".repeat(513));
        assert_eq!(bounded, format!("{}…", "é".repeat(511)));
        assert_eq!(utf16_len(&bounded), 512);
    }

    #[test]
    fn blocked_paths_are_the_tab_indented_lines_up_to_a_limit() {
        let output = "error: would be overwritten by checkout:\n\tone.txt\n\ttwo words.txt\n\t\nPlease commit\n\tbad\r";
        assert_eq!(blocked_paths(output), ["one.txt", "two words.txt"]);
        assert_eq!(blocked_paths(&"\tp\n".repeat(300)).len(), BLOCKED_PATH_LIMIT);
        assert!(blocked_paths("").is_empty());
    }

    #[test]
    fn failures_are_classified_by_gits_own_words() {
        let action = Action::DeleteBranch {
            full_name: "refs/heads/topic".into(),
            force: false,
            delete_upstream: None,
        };
        for (output, reason, can_force) in [
            ("error: gpg failed to sign the data", Reason::Other, false),
            ("fatal: a branch named 'x' already exists", Reason::Exists, false),
            ("error: cannot lock ref 'refs/heads/a/b'", Reason::Exists, false),
            ("fatal: 'a..b' is not a valid branch name", Reason::InvalidName, false),
            ("fatal: 'a..b' is not a valid tag name", Reason::InvalidName, false),
            ("error: the branch 'x' is not fully merged", Reason::NotMerged, true),
            (
                "fatal: 'x' is already used by worktree at '/w'",
                Reason::CheckedOut,
                false,
            ),
            ("Please commit your changes or stash them", Reason::LocalChanges, false),
            (
                "error: pathspec 'x' did not match any file(s) known to git",
                Reason::NotFound,
                false,
            ),
            ("fatal: empty ident name (for <>) not allowed", Reason::Identity, false),
            ("something else", Reason::Other, false),
        ] {
            let failure = classify_failure(&action, output);
            assert_eq!((failure.reason, failure.can_force), (reason, can_force), "{output}");
        }
        assert_eq!(
            classify_failure(&action, "x").message,
            "Git could not delete that branch."
        );
    }
}
