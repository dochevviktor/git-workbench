//! `repository:start-network-operation`: fetch, pull, push, the deletion of a remote branch and
//! fast-forward, and the scheduler's automatic fetch.
//!
//! The request is planned and accepted first; the caller gets the running operation. The work
//! then waits for the repository's mutation queue and checks everything again there: the tab,
//! the remote, its transport, the branches, and for a pull the state the user reviewed.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use super::PushReviews;
use crate::backend::{map_git_failure, Backend, BackgroundFetch, MutationTrust, Session};
use crate::dto::{FailureReason, HeadState, OperationKind, OperationSource, RepositoryOperation};
use crate::error::{Error, GitError, Result};
use crate::git::{AuthPolicy, RunOptions};
use crate::git_args;
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome};
use crate::repositories::files_in_the_way::{refuse_overwriting_ignored, Incoming, KEEP_IGNORED};
use crate::repositories::interactive_rebase::has_conflicts;
use crate::repositories::network::{
    check_branch_name, last_fetched_commit, plan_network_operation, refused_fast_forward, run_network_operation,
    run_pull, NetworkFastForwardRequest, NetworkFetchRequest, NetworkPlan, NetworkPullRequest, NetworkPushRequest,
    PushForce, RepositoryNetworkRequest, RepositoryNetworkRequestEnvelope,
};
use crate::repositories::push_preview::{INVALID_DESTINATION, MISSING_BRANCH};
use crate::repositories::recovery::{
    read_recovery, with_local_changes, ChangesKeptInRecovery, CheckoutRecovery, LocalChangesInput, RecoveryContext,
    RepositoryLocalChangesPolicy,
};
use crate::repositories::reference::{
    apply_reference_action, read_reference_context, ReferenceActionInput, ReferenceContextInput, ReferencePurpose,
    RepositoryReferenceAction, RepositoryReferenceContext,
};
use crate::repositories::remote::{read_remotes, RemoteUrlProblem};
use crate::watch::background_fetch_scheduler::BackgroundFetchTarget;

const LOCAL_BRANCH_PREFIX: &str = "refs/heads/";
const PULL_CONFLICTS: &str =
    "The pull stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.";
/// How long the local step of a fast-forward may take.
const FAST_FORWARD_TIMEOUT_MS: u64 = 120_000;

/// `git` followed by each argument in JSON quotes, for the operation's displayed command.
fn quoted_command(args: &[String]) -> String {
    std::iter::once("git".to_owned())
        .chain(
            args.iter()
                .map(|argument| serde_json::Value::from(argument.as_str()).to_string()),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// Why the configured URL of `remote` is not used, and what to do about it.
pub(super) fn url_refusal(remote: &str, problem: RemoteUrlProblem) -> String {
    match problem {
        RemoteUrlProblem::Transport => {
            format!("Git Workbench will not run the configured transport for '{remote}'. Replace its URL first.")
        }
        RemoteUrlProblem::Credentials => format!(
            "The URL of '{remote}' contains a password, a token or other sign-in details. Remove them from the URL in Remotes; a Git credential helper or an SSH agent can supply them."
        ),
        RemoteUrlProblem::Invalid => {
            format!("The URL of '{remote}' is not an address Git can use. Correct it in Remotes first.")
        }
    }
}

fn refused_url(remote: &str, problem: RemoteUrlProblem) -> OperationOutcome {
    OperationOutcome::failed(url_refusal(remote, problem), "").reason(FailureReason::Other)
}

/// What the reference service needs to read the worktree of `session`.
fn context_input(session: &Session) -> Result<ReferenceContextInput> {
    let worktree = session.require_worktree()?.to_path_buf();
    Ok(ReferenceContextInput {
        repository_id: session.id().to_owned(),
        cwd: worktree.clone(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree,
        head: session.summary.head.clone(),
    })
}

/// The branches of the worktree and the token over them. Only identities are used here, so the
/// ahead and behind counts, the merged state and the tag details are not read.
async fn reference_context(backend: &Backend, session: &Session) -> Result<RepositoryReferenceContext> {
    let input = context_input(session)?;
    let runner = backend.runner();
    read_reference_context(runner.as_ref(), &input, ReferencePurpose::Checkout)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the branches and tags."))
}

/// Accepts one network operation and returns it as running. The work continues on its own: the
/// request never decides the outcome of a fetch or a push, which arrives through operation events.
///
/// `source` is [`OperationSource::User`] for a request of a window, which may ask the user for
/// credentials, and [`OperationSource::Background`] for the scheduler, which never does.
pub(super) async fn start(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    mut request: RepositoryNetworkRequestEnvelope,
    source: OperationSource,
) -> Result<RepositoryOperation> {
    let mut session = backend.operation_session(owner_id, &request.id)?;
    if source == OperationSource::Background {
        if let RepositoryNetworkRequest::Fetch(fetch) = &mut request.request {
            fetch.tags = backend.productivity_preferences().read().await?.fetch_all_tags;
            session = backend.operation_session(owner_id, &request.id)?;
        }
    }
    if let RepositoryNetworkRequest::Pull(pull) = &request.request {
        if pull.expected_head.as_deref().is_none_or(str::is_empty) {
            session.summary.head = backend.discover_head(&session.summary.path).await?;
        }
    }
    let plan = plan_network_operation(&session.summary.head, &request.request)
        .map_err(|error| Error::operation_failed(error.message))?;
    // Checked after every await, so two requests that arrive together cannot both be accepted.
    if backend.operations().is_busy_for_repository(&request.id) {
        return Err(Error::operation_failed(
            "A network operation is already running for this repository.",
        ));
    }
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: request.id.clone(),
        kind: plan.kind,
        source,
        title: plan.title.clone(),
        command: plan.command.clone(),
    };
    let job = Job {
        backend: Arc::clone(backend),
        owner_id,
        planned: session,
        request,
        plan,
        authentication: match source {
            OperationSource::Background => AuthPolicy::Silent,
            OperationSource::User => AuthPolicy::Prompt,
        },
    };
    backend.start_operation(descriptor, move |handle| job.run(handle))
}

/// Carries a pull that did not complete through [`with_local_changes`] as an error, which puts the
/// saved changes back if nothing happened and otherwise keeps them for Recovery.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
struct PullStopped(OperationOutcome);

/// One accepted network operation.
struct Job {
    backend: Arc<Backend>,
    owner_id: OwnerId,
    /// The repository as it was when the operation was planned.
    planned: Session,
    request: RepositoryNetworkRequestEnvelope,
    plan: NetworkPlan,
    authentication: AuthPolicy,
}

impl Job {
    async fn run(self, handle: OperationHandle) -> Result<OperationOutcome> {
        let backend = Arc::clone(&self.backend);
        let key = self.planned.mutation_key().to_owned();
        backend
            .with_repository_mutation(&key, MutationTrust::Required, || self.queued(handle))
            .await
    }

    /// The work, once every earlier change of the repository has ended.
    async fn queued(mut self, handle: OperationHandle) -> Result<OperationOutcome> {
        if handle.is_cancelled() {
            return Err(GitError::Cancelled.into());
        }
        let backend = Arc::clone(&self.backend);
        let current = backend.session(self.owner_id, &self.request.id).await?;
        let request = self.request.request.clone();
        if let RepositoryNetworkRequest::FastForward(action) = &request {
            return fast_forward(&backend, &current, action, &handle).await;
        }
        let cwd = self.planned.cwd().to_path_buf();
        let runner = backend.runner();
        let remotes = read_remotes(runner.as_ref(), &cwd).await?;
        let named = match &request {
            RepositoryNetworkRequest::Fetch(action) => action.remote.as_deref(),
            RepositoryNetworkRequest::Pull(action) => action.remote.as_deref(),
            RepositoryNetworkRequest::Push(action) => Some(action.remote.as_str()),
            RepositoryNetworkRequest::DeleteRemoteBranch(action) => Some(action.remote.as_str()),
            RepositoryNetworkRequest::FastForward(_) => None,
        }
        .filter(|remote| !remote.is_empty());
        if named.is_some_and(|named| !remotes.iter().any(|remote| remote.name == named)) {
            return Ok(
                OperationOutcome::failed("Choose a configured remote of this repository.", "")
                    .reason(FailureReason::NotFound),
            );
        }
        let every_remote = matches!(&request, RepositoryNetworkRequest::Fetch(action) if action.remote.is_none());
        let contacted: Vec<&str> = if every_remote {
            remotes.iter().map(|remote| remote.name.as_str()).collect()
        } else {
            named.into_iter().collect()
        };
        let pushes = matches!(
            &request,
            RepositoryNetworkRequest::Push(_) | RepositoryNetworkRequest::DeleteRemoteBranch(_)
        );
        for remote in contacted {
            if let Some(problem) = backend.configured_url_problem(&cwd, remote, pushes).await? {
                return Ok(refused_url(remote, problem));
            }
        }
        let mut reviewed = None;
        match &request {
            RepositoryNetworkRequest::Push(action) => self.prepare_push(action, &handle).await?,
            RepositoryNetworkRequest::DeleteRemoteBranch(action) => {
                check_branch_name(
                    runner.as_ref(),
                    RunOptions::new(&cwd),
                    &action.remote_branch,
                    &format!("Git does not accept '{}' as a branch name.", action.remote_branch),
                )
                .await?;
                // The user saw the branch where the last fetch found it. Commits that somebody else
                // pushed since then are nowhere here, so the deletion holds for that commit only.
                let tracked = format!("refs/remotes/{}/{}", action.remote, action.remote_branch);
                let Some(commit) = last_fetched_commit(runner.as_ref(), &cwd, &tracked).await? else {
                    return Ok(OperationOutcome::failed(
                        "The remote branch is not known in this repository, so its commits cannot be reviewed. Fetch first.",
                        "",
                    )
                    .reason(FailureReason::NotFound));
                };
                self.plan.lease_deletion(&action.remote_branch, &commit);
                handle.set_command(&self.plan.command);
                reviewed = Some(commit);
            }
            RepositoryNetworkRequest::Pull(action) => return self.pull(&current, action, &handle).await,
            RepositoryNetworkRequest::Fetch(_) | RepositoryNetworkRequest::FastForward(_) => {}
        }
        let mut outcome =
            run_network_operation(runner.as_ref(), &self.plan, &cwd, &handle, self.authentication).await?;
        if let Some(commit) = reviewed.filter(|_| outcome.succeeded) {
            // The remote-tracking branch is gone as well: this is the name to bring the commits back with.
            outcome.output = format!("{}\nThe branch was at {commit}.", outcome.output)
                .trim_start()
                .to_owned();
        }
        if let (true, RepositoryNetworkRequest::Push(action)) = (outcome.succeeded, &request) {
            let tracked = action
                .targets
                .iter()
                .filter(|target| target.set_upstream == Some(true) || action.set_upstream);
            let mut saved = true;
            for target in tracked {
                let name = target
                    .full_name
                    .strip_prefix(LOCAL_BRANCH_PREFIX)
                    .unwrap_or(&target.full_name);
                let merge = format!("{LOCAL_BRANCH_PREFIX}{}", target.remote_branch);
                for (key, value) in [("remote", action.remote.as_str()), ("merge", merge.as_str())] {
                    let args = git_args!["config", format!("branch.{name}.{key}"), value];
                    saved &= runner.run(&args, RunOptions::new(&cwd)).await.is_ok();
                }
            }
            // The commits are on the remote, whatever became of this setting.
            if !saved {
                outcome.message.push_str(
                    " Git could not save the upstream branch. Choose Set Upstream in the menu of the branch to try again.",
                );
            }
        }
        Ok(outcome)
    }

    /// Checks the branches of a push. A force push becomes exactly the push that was reviewed:
    /// its arguments are the review's, and a review that no longer fits is refused as stale.
    async fn prepare_push(&mut self, action: &NetworkPushRequest, handle: &OperationHandle) -> Result<()> {
        let cwd = self.planned.cwd();
        let runner = self.backend.runner();
        for target in &action.targets {
            // Asked by name: the list of branches ends at a limit, and needs a working tree.
            // This accepts a complete name only, never an expression that leads to a commit.
            let known = runner
                .run(
                    &git_args!["show-ref", "--verify", "--quiet", &target.full_name],
                    RunOptions::new(cwd),
                )
                .await;
            match known {
                Ok(_) => {}
                Err(error) if error.is_git_command() => return Err(Error::invalid_request(MISSING_BRANCH)),
                Err(error) => return Err(error),
            }
            check_branch_name(
                runner.as_ref(),
                RunOptions::new(cwd),
                &target.remote_branch,
                INVALID_DESTINATION,
            )
            .await?;
        }
        let destinations: HashSet<&str> = action
            .targets
            .iter()
            .map(|target| target.remote_branch.as_str())
            .collect();
        if destinations.len() != action.targets.len() {
            return Err(Error::invalid_request("Choose each destination branch once."));
        }
        if action.force == PushForce::WithLease {
            let reviews = self.backend.extension::<PushReviews>();
            let args = reviews
                .store()
                .consume(runner.as_ref(), cwd, self.owner_id, &self.request.id, action)
                .await?;
            let command = std::iter::once("git")
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            handle.set_command(&command);
            self.plan.command = command;
            self.plan.args = args;
        }
        Ok(())
    }

    /// Pulls into the destination the user reviewed, with the local changes kept or saved and
    /// applied again. A destination that is not checked out is checked out first.
    async fn pull(
        &self,
        current: &Session,
        action: &NetworkPullRequest,
        handle: &OperationHandle,
    ) -> Result<OperationOutcome> {
        let backend = &self.backend;
        let id = self.request.id.as_str();
        let cwd = self.planned.cwd();
        let planned_head = &self.planned.summary.head;
        let runner = backend.runner();
        let context = reference_context(backend, current).await?;
        let wanted = match action.into.as_deref() {
            Some(into) => into.to_owned(),
            None => format!(
                "{LOCAL_BRANCH_PREFIX}{}",
                planned_head.name.as_deref().unwrap_or("null")
            ),
        };
        let stale =
            || Error::stale_snapshot("The destination branch changed before Pull could start. Review the pull again.");
        let Some(destination) = context.branches.iter().find(|branch| branch.full_name == wanted) else {
            return Err(stale());
        };
        let expected = action.expected_head.as_deref().or(planned_head.commit.as_deref());
        let reviewed = match action.snapshot.as_deref().filter(|snapshot| !snapshot.is_empty()) {
            Some(snapshot) => context.snapshot == snapshot,
            None => {
                current.summary.head.state == HeadState::Branch
                    && current.summary.head.name == planned_head.name
                    && destination.is_head
            }
        };
        if current.worktree_path().is_none() || Some(destination.target.as_str()) != expected || !reviewed {
            return Err(stale());
        }
        if destination
            .worktree_path
            .as_deref()
            .is_some_and(|path| !path.is_empty())
        {
            return Err(Error::operation_failed(
                "The destination is checked out in another worktree.",
            ));
        }
        if let Some(branch) = action.branch.as_deref().filter(|branch| !branch.is_empty()) {
            check_branch_name(
                runner.as_ref(),
                RunOptions::new(cwd),
                branch,
                &format!("Git does not accept '{branch}' as a branch name."),
            )
            .await?;
        }
        // A remote the request names was checked with the others; this is the upstream's.
        let named = action.remote.as_deref().is_some_and(|remote| !remote.is_empty());
        let upstream = destination
            .upstream_remote
            .as_deref()
            .filter(|remote| !named && !remote.is_empty());
        if let Some(remote) = upstream {
            if let Some(problem) = backend.configured_url_problem(cwd, remote, false).await? {
                return Ok(refused_url(remote, problem));
            }
        }
        let recovery = read_recovery(
            runner.as_ref(),
            RecoveryContext {
                id,
                cwd: current.require_worktree()?,
                git_dir: current.git_dir(),
                head: &current.summary.head,
            },
        )
        .await?;
        if recovery.pending_operation.is_some() || recovery.copies.iter().any(|copy| copy.pending) {
            return Err(Error::operation_failed(
                "Finish the pending operation or saved changes in Recovery first.",
            ));
        }
        let autostash = action.autostash == Some(true);
        let work = || async {
            if !destination.is_head {
                let mut checkout = ReferenceActionInput::new(
                    ReferenceContextInput {
                        cwd: cwd.to_path_buf(),
                        ..context_input(current)?
                    },
                    RepositoryReferenceAction::CheckoutBranch {
                        full_name: destination.full_name.clone(),
                        local_changes: None,
                        changes_snapshot: None,
                    },
                    context.snapshot.clone(),
                );
                checkout.cancel = Some(handle.cancel.clone());
                let shown = handle.clone();
                checkout.on_command = Some(Arc::new(move |args: &[String]| {
                    shown.set_command(&quoted_command(args));
                }));
                let result = apply_reference_action(runner.as_ref(), &checkout).await?;
                if !result.is_applied() {
                    return Err(Error::operation_failed(result.message()));
                }
            }
            handle.set_command(&self.plan.command);
            let git_dir = current.git_dir();
            let mut result = run_pull(runner.as_ref(), &self.plan, cwd, git_dir, handle, self.authentication).await?;
            // Nothing was in conflict before: an unfinished operation has refused the pull above.
            if !result.succeeded
                && result.failure_reason != Some(FailureReason::Cancelled)
                && has_conflicts(runner.as_ref(), cwd).await.unwrap_or(false)
            {
                result.message = PULL_CONFLICTS.to_owned();
                result.failure_reason = Some(FailureReason::Conflict);
            }
            if autostash && !result.succeeded {
                return Err(Error::other(PullStopped(result)));
            }
            Ok(result)
        };
        let result = with_local_changes(
            runner.as_ref(),
            RecoveryContext {
                id,
                cwd,
                git_dir: current.git_dir(),
                head: &current.summary.head,
            },
            LocalChangesInput {
                policy: if autostash {
                    RepositoryLocalChangesPolicy::Stash
                } else {
                    RepositoryLocalChangesPolicy::Keep
                },
                expected: action.changes_snapshot.as_deref(),
                title: &self.plan.title,
                cancel: Some(&handle.cancel),
            },
            work,
            None::<CheckoutRecovery<'_, OperationOutcome>>,
        )
        .await;
        result.or_else(|error| {
            let (cause, kept) = ChangesKeptInRecovery::cause(&error);
            let Some(PullStopped(outcome)) = cause.downcast_ref() else {
                return Err(ChangesKeptInRecovery::explain(error, "The pull"));
            };
            let mut outcome = outcome.clone();
            if kept {
                outcome.message.push_str(" Saved changes are available in Recovery.");
            }
            Ok(outcome)
        })
    }
}

/// Fetches the upstream of one local branch and moves the branch to it when that is a
/// fast-forward: with a merge when the branch is checked out here, otherwise by moving the
/// reference from the commit that was reviewed.
async fn fast_forward(
    backend: &Arc<Backend>,
    session: &Session,
    action: &NetworkFastForwardRequest,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let cwd: &Path = session.require_worktree()?;
    let context = reference_context(backend, session).await?;
    if context.snapshot != action.snapshot {
        return Err(Error::stale_snapshot(
            "The branch changed. Review the fast-forward again.",
        ));
    }
    let tracked = context
        .branches
        .iter()
        .find(|candidate| candidate.full_name == action.full_name)
        .and_then(|branch| {
            let remote = branch.upstream_remote.as_deref().filter(|remote| !remote.is_empty())?;
            let upstream = branch.upstream_branch.as_deref().filter(|name| !name.is_empty())?;
            Some((branch, remote, upstream))
        });
    let Some((branch, upstream_remote, upstream_branch)) = tracked else {
        return Err(Error::operation_failed(
            "This branch has no upstream to fast-forward from.",
        ));
    };
    if branch.worktree_path.as_deref().is_some_and(|path| !path.is_empty()) {
        return Err(Error::operation_failed(
            "This branch is checked out in another worktree.",
        ));
    }
    if context.pending_operation.is_some() {
        return Err(Error::operation_failed("Finish the pending Git operation first."));
    }
    if let Some(problem) = backend.configured_url_problem(cwd, upstream_remote, false).await? {
        return Ok(refused_url(upstream_remote, problem));
    }
    let runner = backend.runner();
    let fetch = run_network_operation(
        runner.as_ref(),
        &NetworkPlan {
            kind: OperationKind::Fetch,
            args: git_args![
                "fetch",
                "--progress",
                "--no-auto-gc",
                "--",
                upstream_remote,
                format!("{LOCAL_BRANCH_PREFIX}{upstream_branch}"),
            ],
            title: "Fetch upstream".to_owned(),
            command: "git fetch".to_owned(),
        },
        cwd,
        handle,
        AuthPolicy::Prompt,
    )
    .await?;
    if !fetch.succeeded {
        return Ok(fetch);
    }
    let target = runner
        .run(
            &git_args!["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
            RunOptions::new(cwd),
        )
        .await?
        .text()
        .trim()
        .to_owned();
    match runner
        .run(
            &git_args!["merge-base", "--is-ancestor", &branch.target, &target],
            RunOptions::new(cwd),
        )
        .await
    {
        Ok(_) => {}
        Err(error) if error.is_git_command() => {
            return Err(Error::operation_failed(
                "The branch diverged; check it out and merge or rebase instead.",
            ));
        }
        Err(error) => return Err(error),
    }
    if branch.is_head {
        let incoming = Incoming::Files(&target);
        let refusal = refuse_overwriting_ignored(runner.as_ref(), cwd, incoming, "the fast-forward").await?;
        if let Some(refusal) = refusal {
            return Ok(OperationOutcome::failed(refusal, fetch.output).reason(FailureReason::LocalChanges));
        }
    }
    let args = if branch.is_head {
        git_args!["merge", "--ff-only", "--no-autostash", KEEP_IGNORED, &target]
    } else {
        git_args![
            "update-ref",
            "-m",
            "Git Workbench fast-forward",
            &branch.full_name,
            &target,
            &branch.target,
        ]
    };
    handle.set_command(&quoted_command(&args));
    let options = RunOptions::new(cwd)
        .cancel(Some(handle.cancel.clone()))
        .timeout_ms(FAST_FORWARD_TIMEOUT_MS);
    if let Err(error) = runner.run(&args, options).await {
        return match error.git_command() {
            Some(command) => Ok(refused_fast_forward(command)),
            None => Err(error),
        };
    }
    Ok(OperationOutcome::succeeded(
        format!(
            "Fast-forwarded '{}' to '{}'.",
            branch.name,
            branch.upstream.as_deref().unwrap_or("null")
        ),
        fetch.output,
    ))
}

/// The scheduler's fetch of one remote: with pruning, with the tags the user's preference asks
/// for, started in the background and never asking for credentials.
pub(super) struct ScheduledFetch;

#[async_trait]
impl BackgroundFetch for ScheduledFetch {
    async fn start(&self, backend: &Arc<Backend>, target: BackgroundFetchTarget) -> Result<RepositoryOperation> {
        let request = RepositoryNetworkRequestEnvelope {
            id: target.repository_id,
            request: RepositoryNetworkRequest::Fetch(NetworkFetchRequest {
                remote: Some(target.remote),
                prune: true,
                tags: true,
            }),
        };
        start(backend, target.owner_id, request, OperationSource::Background).await
    }
}
