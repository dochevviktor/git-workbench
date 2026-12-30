//! Fetch, pull, push, fast-forward and remote branch deletion.
//!
//! Each request becomes one planned Git invocation whose every argument is chosen here. While it
//! runs, Git's own progress is reported through the operation registry; when it fails, the output
//! is classified into a reason the user can act on.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::files_in_the_way::{refuse_overwriting_ignored, Incoming, KEEP_IGNORED};
use super::history_operation::{keep_hidden_edits, KeptEdits, Threat};
use super::interactive_rebase::finish_without_dependent_branches;
use super::raw_changes::optional_revision;
use crate::dto::{FailureReason, HeadState, OperationKind, OperationProgress, RepositoryHead};
use crate::error::{ErrorCode, GitCommandError};
use crate::git::{redact_url_credentials, AuthPolicy, CommandResult, GitRun, RunOptions};
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_reference_name, is_remote_name, is_repository_id, is_snapshot,
    is_uuid, items_between, len_between, Validate, Validation,
};
use crate::operations::{OperationHandle, OperationOutcome, CANCELLED};
use crate::process::ChunkCallback;
use crate::text::{contract_len, truncate_utf16, utf16_len};
use crate::{git_args, Error, Result};

/// Network work waits on a remote host, so it gets its own long bound rather than a read timeout.
const NETWORK_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const NETWORK_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const OUTPUT_DISPLAY_LIMIT: usize = 64 * 1024;

const LOCAL_BRANCH_PREFIX: &str = "refs/heads/";

/// The characters JavaScript's `\s` matches, for use inside a character class.
const ECMASCRIPT_SPACE: &str =
    r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `repositoryPushTargetSchema`: one local branch and the branch it is pushed to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPushTarget {
    pub full_name: String,
    /// The branch name on the remote; the local name by default.
    pub remote_branch: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub set_upstream: Option<bool>,
}

impl Validate for RepositoryPushTarget {
    fn validate(&self) -> Validation {
        len_between(&self.full_name, 1, 32_768, "push source")?;
        check(is_reference_name(&self.remote_branch), "push destination branch")
    }
}

/// The `fetch` member of `repositoryNetworkRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkFetchRequest {
    /// `None` fetches every configured remote.
    #[serde(deserialize_with = "strict::nullable")]
    pub remote: Option<String>,
    pub prune: bool,
    pub tags: bool,
}

/// The `pull` member of `repositoryNetworkRequestSchema`. Pull can use Git's ordinary merge or
/// rebase path; unfinished states surface through Recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkPullRequest {
    pub prune: bool,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub into: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_head: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub rebase: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub autostash: Option<bool>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub changes_snapshot: Option<String>,
}

/// The `fast-forward` member of `repositoryNetworkRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkFastForwardRequest {
    pub full_name: String,
    pub snapshot: String,
}

/// `with-lease` is only ever chosen by an explicit confirmation naming the branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PushForce {
    None,
    WithLease,
}

/// The `push` member of `repositoryNetworkRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkPushRequest {
    pub remote: String,
    pub targets: Vec<RepositoryPushTarget>,
    pub set_upstream: bool,
    pub force: PushForce,
    pub tags: bool,
    /// Required for force; binds exact source objects and explicit per-branch leases.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub preview_token: Option<String>,
}

/// The `delete-remote-branch` member of `repositoryNetworkRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkDeleteRemoteBranchRequest {
    pub remote: String,
    pub remote_branch: String,
}

/// `repositoryNetworkRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RepositoryNetworkRequest {
    Fetch(NetworkFetchRequest),
    Pull(NetworkPullRequest),
    FastForward(NetworkFastForwardRequest),
    Push(NetworkPushRequest),
    DeleteRemoteBranch(NetworkDeleteRemoteBranchRequest),
}

/// `z.string().startsWith('refs/heads/').max(32_768)`.
fn is_local_branch_name(value: &str) -> bool {
    value.starts_with(LOCAL_BRANCH_PREFIX) && contract_len(value) <= 32_768
}

impl Validate for NetworkFetchRequest {
    fn validate(&self) -> Validation {
        check(self.remote.as_deref().is_none_or(is_remote_name), "remote name")
    }
}

impl Validate for NetworkPullRequest {
    fn validate(&self) -> Validation {
        check(self.remote.as_deref().is_none_or(is_remote_name), "remote name")?;
        check(
            self.branch.as_deref().is_none_or(is_reference_name),
            "pull source branch",
        )?;
        check(
            self.into.as_deref().is_none_or(is_local_branch_name),
            "pull destination",
        )?;
        check(self.expected_head.as_deref().is_none_or(is_object_id), "expected head")?;
        check(self.snapshot.as_deref().is_none_or(is_snapshot), "reference snapshot")?;
        check(
            self.changes_snapshot.as_deref().is_none_or(is_snapshot),
            "changes snapshot",
        )
    }
}

impl Validate for NetworkFastForwardRequest {
    fn validate(&self) -> Validation {
        check(is_local_branch_name(&self.full_name), "fast-forward branch")?;
        check(is_snapshot(&self.snapshot), "reference snapshot")
    }
}

impl Validate for NetworkPushRequest {
    fn validate(&self) -> Validation {
        check(is_remote_name(&self.remote), "remote name")?;
        items_between(&self.targets, 1, 50, "push targets")?;
        self.targets.validate()?;
        check(self.preview_token.as_deref().is_none_or(is_uuid), "push preview token")
    }
}

impl Validate for NetworkDeleteRemoteBranchRequest {
    fn validate(&self) -> Validation {
        check(is_remote_name(&self.remote), "remote name")?;
        check(is_reference_name(&self.remote_branch), "remote branch")
    }
}

impl Validate for RepositoryNetworkRequest {
    fn validate(&self) -> Validation {
        match self {
            Self::Fetch(request) => request.validate(),
            Self::Pull(request) => request.validate(),
            Self::FastForward(request) => request.validate(),
            Self::Push(request) => request.validate(),
            Self::DeleteRemoteBranch(request) => request.validate(),
        }
    }
}

/// `repositoryNetworkRequestEnvelopeSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryNetworkRequestEnvelope {
    pub id: String,
    pub request: RepositoryNetworkRequest,
}

impl Validate for RepositoryNetworkRequestEnvelope {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        self.request.validate()
    }
}

/// One planned Git invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPlan {
    pub kind: OperationKind,
    pub args: Vec<String>,
    pub title: String,
    /// The command as it is shown in the activity list, with credentials removed.
    pub command: String,
}

impl NetworkPlan {
    /// Lets the deletion of a remote branch go through only while the branch is at `commit`.
    pub(crate) fn lease_deletion(&mut self, remote_branch: &str, commit: &str) {
        let lease = format!("--force-with-lease={LOCAL_BRANCH_PREFIX}{remote_branch}:{commit}");
        self.args.insert(1, lease);
        self.command = display_command(&self.args);
    }
}

/// A request that cannot become a Git command. Its message is written for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct NetworkRequestError {
    pub message: String,
    pub reason: FailureReason,
}

impl NetworkRequestError {
    fn new(message: &str, reason: FailureReason) -> Self {
        Self {
            message: message.to_owned(),
            reason,
        }
    }
}

impl From<NetworkRequestError> for Error {
    fn from(error: NetworkRequestError) -> Self {
        Error::other(error)
    }
}

/// What follows the first `units` UTF-16 code units, like `value.slice(units)`.
fn after_utf16_units(value: &str, units: usize) -> &str {
    let mut seen = 0;
    for (index, character) in value.char_indices() {
        if seen >= units {
            return &value[index..];
        }
        seen += character.len_utf16();
    }
    ""
}

/// Builds the single Git invocation for one network request. Every argument comes from this file:
/// the renderer names a remote, branches, and options, never a refspec or a transport flag.
pub fn plan_network_operation(
    head: &RepositoryHead,
    request: &RepositoryNetworkRequest,
) -> std::result::Result<NetworkPlan, NetworkRequestError> {
    match request {
        RepositoryNetworkRequest::Fetch(request) => {
            let mut args = vec!["fetch".to_owned(), "--progress".to_owned(), "--no-auto-gc".to_owned()];
            if request.prune {
                args.push("--prune".to_owned());
            }
            args.push(if request.tags { "--tags" } else { "--no-tags" }.to_owned());
            match &request.remote {
                None => args.push("--all".to_owned()),
                Some(remote) => args.extend(["--".to_owned(), remote.clone()]),
            }
            Ok(NetworkPlan {
                kind: OperationKind::Fetch,
                title: match &request.remote {
                    None => "Fetch all remotes".to_owned(),
                    Some(remote) => format!("Fetch '{remote}'"),
                },
                command: display_command(&args),
                args,
            })
        }
        RepositoryNetworkRequest::Pull(request) => {
            let remote = request.remote.as_deref().filter(|remote| !remote.is_empty());
            let branch = request.branch.as_deref().filter(|branch| !branch.is_empty());
            if remote.is_some() != branch.is_some() {
                return Err(NetworkRequestError::new(
                    "Choose a remote and a source branch together.",
                    FailureReason::NotFound,
                ));
            }
            let on_branch =
                head.name.as_deref().is_some_and(|name| !name.is_empty()) && head.state == HeadState::Branch;
            if !on_branch && request.into.as_deref().is_none_or(str::is_empty) {
                return Err(NetworkRequestError::new(
                    "Check out a branch before pulling; a detached HEAD has no upstream to pull from.",
                    FailureReason::NoUpstream,
                ));
            }
            // The caller chooses ordinary merge or rebase explicitly; an unfinished operation remains in
            // Git and is surfaced through the shared Recovery controls.
            let mut args = vec!["pull".to_owned(), "--progress".to_owned()];
            args.extend(
                match request.rebase {
                    None => ["--ff-only", "--no-rebase"].as_slice(),
                    Some(true) => ["--rebase"].as_slice(),
                    Some(false) => ["--no-rebase", "--ff"].as_slice(),
                }
                .iter()
                .map(|argument| (*argument).to_owned()),
            );
            args.push("--no-autostash".to_owned());
            if request.prune {
                args.push("--prune".to_owned());
            }
            // The checks above leave no pull without a branch to pull into.
            let destination = match request.into.as_deref() {
                Some(into) => after_utf16_units(into, LOCAL_BRANCH_PREFIX.len()),
                None => head.name.as_deref().unwrap_or("HEAD"),
            };
            let title = match (remote, branch) {
                (Some(remote), Some(branch)) => {
                    args.extend([
                        "--".to_owned(),
                        remote.to_owned(),
                        format!("{LOCAL_BRANCH_PREFIX}{branch}"),
                    ]);
                    format!("Pull '{remote}/{branch}' into '{destination}'")
                }
                _ => format!("Pull '{destination}'"),
            };
            Ok(NetworkPlan {
                kind: OperationKind::Pull,
                title,
                command: display_command(&args),
                args,
            })
        }
        RepositoryNetworkRequest::FastForward(request) => Ok(NetworkPlan {
            kind: OperationKind::FastForward,
            args: Vec::new(),
            title: format!(
                "Fast-Forward '{}'",
                after_utf16_units(&request.full_name, LOCAL_BRANCH_PREFIX.len())
            ),
            command: String::new(),
        }),
        RepositoryNetworkRequest::Push(request) => {
            let mut args = vec![
                "push".to_owned(),
                "--progress".to_owned(),
                "--no-follow-tags".to_owned(),
            ];
            if request.set_upstream {
                args.push("--set-upstream".to_owned());
            }
            // The repository service replaces force plans with the reviewed, explicit leases before execution.
            if request.tags {
                args.push("--tags".to_owned());
            }
            args.extend(["--".to_owned(), request.remote.clone()]);
            for target in &request.targets {
                // Only a local branch may be pushed, and only to a branch name. The renderer never supplies a
                // refspec, so no other ref of this repository can be written to the remote.
                if !is_local_branch_ref(&target.full_name) {
                    return Err(NetworkRequestError::new(
                        "Only local branches can be pushed by this application.",
                        FailureReason::NotFound,
                    ));
                }
                args.push(format!(
                    "{}:{LOCAL_BRANCH_PREFIX}{}",
                    target.full_name, target.remote_branch
                ));
            }
            let title = match request.targets.as_slice() {
                [target] => format!("Push '{}' to '{}'", target.remote_branch, request.remote),
                targets => format!("Push {} branches to '{}'", targets.len(), request.remote),
            };
            Ok(NetworkPlan {
                kind: OperationKind::Push,
                title,
                command: display_command(&args),
                args,
            })
        }
        RepositoryNetworkRequest::DeleteRemoteBranch(request) => {
            let args = vec![
                "push".to_owned(),
                "--progress".to_owned(),
                "--no-follow-tags".to_owned(),
                "--".to_owned(),
                request.remote.clone(),
                format!(":{LOCAL_BRANCH_PREFIX}{}", request.remote_branch),
            ];
            Ok(NetworkPlan {
                kind: OperationKind::DeleteRemoteBranch,
                title: format!("Delete '{}/{}'", request.remote, request.remote_branch),
                command: display_command(&args),
                args,
            })
        }
    }
}

/// Refuses `name` as a branch with `message` when Git does not accept it.
pub(crate) async fn check_branch_name(
    runner: &dyn GitRun,
    options: RunOptions,
    name: &str,
    message: &str,
) -> Result<()> {
    let args = git_args!["check-ref-format", format!("{LOCAL_BRANCH_PREFIX}{name}")];
    match runner.run(&args, options).await {
        Ok(_) => Ok(()),
        Err(error) if error.is_git_command() => Err(Error::invalid_request(message)),
        Err(error) => Err(error),
    }
}

/// The commit a remote-tracking branch points at, or `None` when it does not exist. It is the last
/// state of the branch on the remote that anybody could see here.
pub(crate) async fn last_fetched_commit(runner: &dyn GitRun, cwd: &Path, full_name: &str) -> Result<Option<String>> {
    let args = git_args!["rev-parse", "--verify", "--quiet", full_name];
    match runner.run(&args, RunOptions::new(cwd)).await {
        Ok(result) => Ok(Some(result.text().trim().to_owned()).filter(|commit| is_object_id(commit))),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Runs the planned command, reporting Git's own progress while it works. A failure is classified
/// into an actionable reason; nothing is retried, because a network write that was interrupted may
/// already have been applied on the other side.
///
/// `authentication` is [`AuthPolicy::Prompt`] for work the user started and [`AuthPolicy::Silent`]
/// for background work.
pub async fn run_network_operation(
    runner: &dyn GitRun,
    plan: &NetworkPlan,
    cwd: &Path,
    handle: &OperationHandle,
    authentication: AuthPolicy,
) -> Result<OperationOutcome> {
    let options = RunOptions::new(cwd).authentication(authentication);
    match run_step(runner, &plan.args, options, handle).await {
        Ok(result) => Ok(OperationOutcome::succeeded(
            success_message(plan, &result),
            display_output(&result.stdout, &result.stderr),
        )),
        Err(error) => failed_network_step(plan, error),
    }
}

/// Runs one Git command and reports its progress to the operation.
async fn run_step(
    runner: &dyn GitRun,
    args: &[String],
    options: RunOptions,
    handle: &OperationHandle,
) -> Result<CommandResult> {
    let progress = handle.clone();
    let output = handle.clone();
    let collector = Arc::new(ProgressCollector::new(
        move |update| progress.set_progress(Some(update)),
        move |line| output.append_output(&format!("{line}\n")),
    ));
    let options = options
        .timeout_ms(NETWORK_TIMEOUT_MS)
        .max_output_bytes(NETWORK_OUTPUT_LIMIT)
        .cancel(Some(handle.cancel.clone()))
        .on_stderr(collector.callback());
    let result = runner.run(args, options).await;
    collector.flush();
    result
}

/// The outcome of a command that contacted a remote and failed.
fn failed_network_step(plan: &NetworkPlan, error: Error) -> Result<OperationOutcome> {
    failed_step(error, |output| {
        let failure = classify_network_failure(plan.kind, output);
        let leased = plan
            .args
            .iter()
            .any(|argument| argument.starts_with("--force-with-lease"));
        NetworkFailure {
            can_force_with_lease: failure.can_force_with_lease && !leased,
            ..failure
        }
    })
}

/// The outcome of a command that failed. `classify` reads what Git printed.
fn failed_step(error: Error, classify: impl FnOnce(&str) -> NetworkFailure) -> Result<OperationOutcome> {
    if let Some(expected) = error
        .as_expected()
        .filter(|expected| expected.code == ErrorCode::HostingAuth)
    {
        return Ok(OperationOutcome::failed(expected.message.clone(), "").reason(FailureReason::Authentication));
    }
    if error.is_cancelled() {
        return Ok(OperationOutcome::failed(CANCELLED, "").reason(FailureReason::Cancelled));
    }
    if error.is_timeout() {
        return Ok(OperationOutcome::failed(
            "Git stopped responding. Refresh the repository to see what it had already done.",
            "",
        )
        .reason(FailureReason::Timeout));
    }
    let Some(command) = error.git_command() else {
        return Err(error);
    };
    let output = display_output(&command.stdout, &command.stderr);
    let failure = classify(&output);
    Ok(OperationOutcome::failed(failure.message, output)
        .reason(failure.reason)
        .force_with_lease(failure.can_force_with_lease))
}

/// Runs a planned pull in the steps `git pull` consists of: a fetch, and then a merge or a rebase.
///
/// In between, what was fetched is examined: Git would replace files it ignores with it, and one
/// `git pull` leaves no moment to ask. When Git refuses the merge, it takes it back with a hard
/// reset, which also replaces edits it was told to ignore; those are kept.
pub async fn run_pull(
    runner: &dyn GitRun,
    plan: &NetworkPlan,
    cwd: &Path,
    git_dir: &Path,
    handle: &OperationHandle,
    authentication: AuthPolicy,
) -> Result<OperationOutcome> {
    let has = |flag: &str| plan.args.iter().any(|argument| argument == flag);
    let (rebases, fast_forward_only) = (has("--rebase"), has("--ff-only"));
    // `--`, a remote and the full name of its branch, or nothing for the upstream.
    let named = plan.args.iter().position(|argument| argument == "--");
    let source = named.map_or(&[][..], |separator| &plan.args[separator..]);

    let fork = if rebases {
        fork_point(runner, cwd, source).await?
    } else {
        None
    };
    let mut fetch = git_args!["fetch", "--progress", "--no-auto-gc"];
    if has("--prune") {
        fetch.push("--prune".to_owned());
    }
    if source.is_empty() {
        // The setting `fetch.all` is not for a pull.
        fetch.push("--no-all".to_owned());
    }
    fetch.extend_from_slice(source);
    let fetch_command = display_command(&fetch);
    handle.set_command(&fetch_command);
    let options = RunOptions::new(cwd).authentication(authentication);
    let fetched = match run_step(runner, &fetch, options.clone(), handle).await {
        Ok(result) => display_output(&result.stdout, &result.stderr),
        Err(error) => return failed_network_step(plan, error),
    };
    let failed = |message: &str, reason| Ok(OperationOutcome::failed(message, fetched.as_str()).reason(reason));

    let heads = fetched_heads(git_dir).await?;
    let Some(head) = heads.first() else {
        return if source.is_empty() && !has_upstream(runner, cwd).await? {
            failed(NO_UPSTREAM_BRANCH, FailureReason::NoUpstream)
        } else {
            failed(MISSING_ON_REMOTE, FailureReason::NotFound)
        };
    };
    let unborn = optional_revision(runner, cwd, "HEAD").await?.is_none();
    if heads.len() > 1 && (rebases || unborn) {
        return failed(
            if unborn {
                "This branch has several upstream branches and no commits yet, so they cannot be merged. Choose a \
                 remote and a branch to pull."
            } else {
                "This branch has several upstream branches, so it cannot be rebased. Choose a remote and a branch to \
                 pull."
            },
            FailureReason::Other,
        );
    }
    // A branch without commits takes over those of its upstream.
    let fast_forwards = heads.len() == 1 && (unborn || is_ancestor(runner, cwd, "HEAD", head).await?);
    for head in &heads {
        let incoming = match () {
            () if fast_forwards => Incoming::Files(head),
            () if rebases => Incoming::Rebase(head),
            // Git refuses this one itself.
            () if fast_forward_only => break,
            () => Incoming::Merge(head),
        };
        if let Some(refusal) = refuse_overwriting_ignored(runner, cwd, incoming, "the pull").await? {
            return failed(&refusal, FailureReason::LocalChanges);
        }
    }

    let replays = rebases && !fast_forwards;
    let integrate = if replays {
        // When the upstream was rewritten, only the commits made here since then are applied again.
        let upstream = match &fork {
            Some(fork) if !is_ancestor(runner, cwd, fork, head).await? => fork,
            _ => head,
        };
        git_args!["rebase", "--no-autostash", "--onto", head, upstream]
    } else {
        let mode = if rebases || fast_forward_only {
            "--ff-only"
        } else {
            "--ff"
        };
        git_args![
            "merge",
            "--progress",
            "--no-autostash",
            mode,
            KEEP_IGNORED,
            "FETCH_HEAD"
        ]
    };
    handle.set_command(&format!("{fetch_command} && {}", display_command(&integrate)));
    let kept = if fast_forwards {
        KeptEdits::default()
    } else {
        // A rebase resets hard as well when it merges several branches again.
        let threat = if replays { Threat::Reset } else { Threat::Merge };
        keep_hidden_edits(runner, cwd, git_dir, threat).await?
    };
    // The reflog names the pull, as after `git pull`.
    let options = options.env("GIT_REFLOG_ACTION", plan.args.join(" "));
    let mut result = run_step(runner, &integrate, options.clone(), handle).await;
    if result.is_ok() && recurses_into_submodules(runner, cwd).await? {
        let mode = if rebases { "--rebase" } else { "--checkout" };
        let update = git_args!["submodule", "update", "--recursive", mode];
        if let Err(error) = run_step(runner, &update, options, handle).await {
            result = Err(error);
        }
    }
    let put_back = kept.put_back(runner).await;
    // The branch is rebased, but one that depends on it could not be moved along.
    let left_behind = match &result {
        Err(error) if replays && error.is_git_command() => {
            finish_without_dependent_branches(runner, cwd, git_dir).await
        }
        _ => None,
    };
    let outcome = match (result, left_behind) {
        (Ok(result), _) => Ok(OperationOutcome::succeeded(
            success_message(plan, &result),
            display_output(&result.stdout, &result.stderr),
        )),
        (Err(error), Some(note)) => {
            let output = error
                .git_command()
                .map(|command| display_output(&command.stdout, &command.stderr));
            Ok(OperationOutcome::succeeded(
                format!("Pulled changes with rebase. {note}"),
                output.unwrap_or_default(),
            ))
        }
        (Err(error), None) => failed_step(error, refused_integration),
    };
    let mut outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => return Err(put_back.left.map_or(error, Error::operation_failed)),
    };
    if !fetched.is_empty() {
        outcome.output = format!("{fetched}\n{}", outcome.output).trim_end().to_owned();
    }
    put_back.report(&mut outcome);
    Ok(outcome)
}

/// The commits the last fetch brought to be merged, which are not all it fetched.
async fn fetched_heads(git_dir: &Path) -> Result<Vec<String>> {
    let fetched = tokio::fs::read(git_dir.join("FETCH_HEAD")).await?;
    Ok(String::from_utf8_lossy(&fetched)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let commit = fields.next().filter(|commit| is_object_id(commit))?;
            (fields.next() == Some("")).then(|| commit.to_owned())
        })
        .collect())
}

/// Where the branch left the upstream it is about to be rebased on, as `git pull --rebase` finds it:
/// by what the upstream was here before, so it is asked before the fetch.
async fn fork_point(runner: &dyn GitRun, cwd: &Path, source: &[String]) -> Result<Option<String>> {
    let upstream = match source {
        [_, remote, branch] => {
            let branch = branch.strip_prefix(LOCAL_BRANCH_PREFIX).unwrap_or(branch);
            format!("refs/remotes/{remote}/{branch}")
        }
        _ => "@{upstream}".to_owned(),
    };
    let args = git_args!["merge-base", "--fork-point", upstream, "HEAD"];
    match runner.run(&args, RunOptions::new(cwd)).await {
        Ok(result) => Ok(Some(result.line()).filter(|commit| is_object_id(commit))),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn is_ancestor(runner: &dyn GitRun, cwd: &Path, ancestor: &str, commit: &str) -> Result<bool> {
    let args = git_args!["merge-base", "--is-ancestor", ancestor, commit];
    match runner.run(&args, RunOptions::new(cwd)).await {
        Ok(_) => Ok(true),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the checked-out branch is set to merge a branch of a remote.
async fn has_upstream(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    let branch = runner
        .run(&git_args!["symbolic-ref", "--short", "HEAD"], RunOptions::new(cwd))
        .await?
        .line();
    let args = git_args!["config", "--get-all", format!("branch.{branch}.merge")];
    match runner.run(&args, RunOptions::new(cwd)).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

/// `git pull` updates the submodules when this setting is on; a merge or a rebase does not.
async fn recurses_into_submodules(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    let args = git_args!["config", "--type=bool", "--get", "submodule.recurse"];
    match runner.run(&args, RunOptions::new(cwd)).await {
        Ok(result) => Ok(result.line() == "true"),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_local_branch_ref(full_name: &str) -> bool {
    let Some(name) = full_name.strip_prefix(LOCAL_BRANCH_PREFIX) else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('-')
        && !name
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}') || is_ecmascript_whitespace(character))
}

static EVERYTHING_UP_TO_DATE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)Everything up-to-date"));
static ALREADY_UP_TO_DATE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)Already up to date"));

fn success_message(plan: &NetworkPlan, result: &CommandResult) -> &'static str {
    let text = format!("{}\n{}", result.text(), result.stderr);
    if EVERYTHING_UP_TO_DATE.is_match(&text) {
        return "Everything is up to date.";
    }
    if ALREADY_UP_TO_DATE.is_match(&text) {
        return "Already up to date.";
    }
    let has = |flag: &str| plan.args.iter().any(|argument| argument == flag);
    match plan.kind {
        OperationKind::Fetch => {
            if text.chars().any(|character| !is_ecmascript_whitespace(character)) {
                "Fetched new changes."
            } else {
                "Already up to date."
            }
        }
        OperationKind::Pull => {
            if has("--ff-only") {
                "Fast-forwarded to the upstream branch."
            } else if has("--rebase") {
                "Pulled changes with rebase."
            } else {
                "Pulled remote changes."
            }
        }
        OperationKind::Push => "Pushed.",
        OperationKind::DeleteRemoteBranch => "Deleted the branch on the remote.",
        _ => "Completed.",
    }
}

/// Why a network command failed, as one actionable sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkFailure {
    pub reason: FailureReason,
    pub message: &'static str,
    /// The push was rejected only because the remote branch has other commits.
    pub can_force_with_lease: bool,
}

static HOST_KEY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)host key verification failed|remote host identification has changed"));
static AUTHENTICATION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)authentication failed|could not read username|could not read password|unable to get password|credential helper[^\n]*told us to quit|permission denied \(publickey|terminal prompts disabled|invalid username or password|access denied|403 forbidden|returned error: (?:401|403)|authentication cancel|user cancel",
    )
});
static UNREACHABLE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)could not resolve host|connection refused|connection timed out|failed to connect|network is unreachable|operation timed out|unable to access",
    )
});
static LEASE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)stale info|remote ref is at but expected"));
static NO_SOURCE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)src refspec .* does not match any"));
static NON_FAST_FORWARD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\[rejected\](?s:.)*non-fast-forward|fetch first|updates were rejected"));
static REMOTE_REJECTED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\[remote rejected\]|pre-receive hook declined|protected branch"));
static NO_UPSTREAM: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)no tracking information|has no upstream branch|no upstream configured"));
const NO_UPSTREAM_BRANCH: &str = "This branch has no upstream branch yet. Push it with \"Set upstream\" to create one.";
static DIVERGED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)not possible to fast-forward|diverging branches"));
const UPSTREAM_DIVERGED: &str =
    "The upstream branch has diverged, so a fast-forward pull is not possible. Choose Merge or Rebase, then resolve any conflicts in Recovery.";
const INCOMPLETE: &str = "Git could not complete the operation. Its output is shown below.";
static LOCAL_CHANGES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        // The files that a branch without commits takes over are refused one by one.
        r"(?im)local changes to the following files would be overwritten|untracked working tree files would be (?:overwritten|removed)|^error: (?:untracked working tree file|entry) '|please commit your changes|cannot rebase|unmerged files",
    )
});
const LOCAL_CHANGES_IN_THE_WAY: &str = "Local changes would be overwritten. Commit or stash them first.";
static MISSING: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)couldn't find remote ref|no such ref was fetched|does not appear to be a git repository|repository not found|remote ref does not exist|no such remote",
    )
});

const MISSING_ON_REMOTE: &str =
    "The remote or its branch no longer exists. Fetch with pruning, then choose another branch or update its tracking settings.";

/// Turns Git's transport and receive-pack messages into one actionable sentence.
pub fn classify_network_failure(kind: OperationKind, output: &str) -> NetworkFailure {
    let output = &without_file_lists(output);
    let plain = |reason, message| NetworkFailure {
        reason,
        message,
        can_force_with_lease: false,
    };

    if HOST_KEY.is_match(output) {
        return plain(
            FailureReason::Authentication,
            "SSH could not verify this host. Check its fingerprint and your known_hosts entry with SSH before retrying.",
        );
    }
    if AUTHENTICATION.is_match(output) {
        return plain(
            FailureReason::Authentication,
            "Authentication failed. For GitHub HTTPS, check the token and repository permissions in Preferences → Accounts. Other remotes use your Git credential helper or SSH key.",
        );
    }
    if UNREACHABLE.is_match(output) {
        return plain(
            FailureReason::Network,
            "The remote host could not be reached. Check the remote URL and your connection, then retry.",
        );
    }
    if LEASE.is_match(output) {
        return plain(
            FailureReason::Lease,
            if kind == OperationKind::DeleteRemoteBranch {
                "The branch on the remote was changed or deleted since the last fetch, so nothing was deleted there. Fetch with pruning and review it first."
            } else {
                "The remote branch moved since it was last fetched, so the lease check refused the push. Fetch and review the new commits first."
            },
        );
    }
    if NO_SOURCE.is_match(output) {
        return plain(
            FailureReason::NotFound,
            "The local branch or tag to push no longer exists. Refresh the repository and choose again.",
        );
    }
    if NON_FAST_FORWARD.is_match(output) {
        return NetworkFailure {
            reason: FailureReason::NotFastForward,
            message: "The remote branch has commits this branch does not. Fetch and integrate them, or push with a lease check.",
            can_force_with_lease: kind == OperationKind::Push,
        };
    }
    if REMOTE_REJECTED.is_match(output) {
        return plain(
            FailureReason::Rejected,
            "The remote rejected the push. Its output is shown below.",
        );
    }
    if NO_UPSTREAM.is_match(output) {
        return plain(FailureReason::NoUpstream, NO_UPSTREAM_BRANCH);
    }
    if DIVERGED.is_match(output) {
        return plain(FailureReason::NotFastForward, UPSTREAM_DIVERGED);
    }
    if LOCAL_CHANGES.is_match(output) {
        return plain(FailureReason::LocalChanges, LOCAL_CHANGES_IN_THE_WAY);
    }
    if MISSING.is_match(output) {
        return plain(FailureReason::NotFound, MISSING_ON_REMOTE);
    }
    plain(FailureReason::Other, INCOMPLETE)
}

/// The outcome of the local step of a fast-forward that Git refused.
pub(crate) fn refused_fast_forward(command: &GitCommandError) -> OperationOutcome {
    let output = display_output(&command.stdout, &command.stderr);
    let failure = refused_integration(&output);
    let message = match failure.reason {
        FailureReason::Other => "Git could not move the branch. Its output is shown below.",
        _ => failure.message,
    };
    OperationOutcome::failed(message, output).reason(failure.reason)
}

/// Why Git did not merge or rebase what was fetched. Nothing was contacted, and the output names
/// files, so none of the words about remotes are looked for.
fn refused_integration(output: &str) -> NetworkFailure {
    let output = without_file_lists(output);
    let (reason, message) = if DIVERGED.is_match(&output) {
        (FailureReason::NotFastForward, UPSTREAM_DIVERGED)
    } else if LOCAL_CHANGES.is_match(&output) {
        (FailureReason::LocalChanges, LOCAL_CHANGES_IN_THE_WAY)
    } else {
        (FailureReason::Other, INCOMPLETE)
    };
    NetworkFailure {
        reason,
        message,
        can_force_with_lease: false,
    }
}

/// Git lists files after a tab. Their names are not its words.
fn without_file_lists(output: &str) -> String {
    output
        .lines()
        .filter(|line| !line.starts_with('\t'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Splits Git's stderr, which overwrites progress with carriage returns, into progress updates and
/// the lines worth keeping in a log. Intermediate percentages become progress; only completed
/// phases stay.
///
/// Chunks may arrive from the runner's reader, so the collector is shared: wrap it in an [`Arc`]
/// and hand [`ProgressCollector::callback`] to [`RunOptions::on_stderr`].
pub struct ProgressCollector {
    buffer: Mutex<String>,
    on_progress: Box<dyn Fn(OperationProgress) + Send + Sync>,
    on_line: Box<dyn Fn(&str) + Send + Sync>,
}

impl ProgressCollector {
    /// `on_line` receives each kept line without its line ending, already redacted.
    pub fn new(
        on_progress: impl Fn(OperationProgress) + Send + Sync + 'static,
        on_line: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        Self {
            buffer: Mutex::new(String::new()),
            on_progress: Box::new(on_progress),
            on_line: Box::new(on_line),
        }
    }

    /// A standard-error sink that feeds this collector.
    pub fn callback(self: &Arc<Self>) -> ChunkCallback {
        let collector = Arc::clone(self);
        Arc::new(move |chunk: &str| collector.push(chunk))
    }

    pub fn push(&self, chunk: &str) {
        let complete: Vec<String> = {
            let mut buffer = lock(&self.buffer);
            buffer.push_str(chunk);
            let mut parts = split_lines(&buffer);
            let rest = parts.pop().unwrap_or_default().to_owned();
            let complete = parts.into_iter().map(str::to_owned).collect();
            *buffer = rest;
            complete
        };
        // The callbacks run outside the lock: one may take a while, or push again.
        for part in complete {
            self.handle(&part);
        }
    }

    /// Reports what is left once the stream has ended.
    pub fn flush(&self) {
        let remainder = std::mem::take(&mut *lock(&self.buffer));
        if !remainder.is_empty() {
            self.handle(&remainder);
        }
    }

    fn handle(&self, raw_line: &str) {
        let line = raw_line.trim_end_matches(is_ecmascript_whitespace);
        if line.is_empty() {
            return;
        }
        let Some(progress) = parse_progress(line) else {
            (self.on_line)(&redact_url_credentials(line));
            return;
        };
        (self.on_progress)(progress);
        // A finished phase is worth keeping; the percentages leading to it are not.
        if line.contains("done.") || line.contains("100%") {
            (self.on_line)(&redact_url_credentials(line));
        }
    }
}

/// Splits on `\r\n`, `\r` and `\n`, keeping empty parts, like `text.split(/\r\n|\r|\n/)`.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let width = match bytes[index] {
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => 2,
            b'\r' | b'\n' => 1,
            _ => {
                index += 1;
                continue;
            }
        };
        parts.push(&text[start..index]);
        index += width;
        start = index;
    }
    parts.push(&text[start..]);
    parts
}

static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"^(?:remote:[{ECMASCRIPT_SPACE}]*)?([A-Za-z][A-Za-z ]*?):[{ECMASCRIPT_SPACE}]+([0-9]{{1,3}})%"
    ))
});

/// Reads one line of Git's progress, such as `Receiving objects:  40% (2/5)`.
pub fn parse_progress(line: &str) -> Option<OperationProgress> {
    let captures = PROGRESS.captures(line)?;
    let phase = captures.get(1)?.as_str();
    let percent = captures.get(2)?.as_str().parse::<u16>().ok()?;
    Some(OperationProgress {
        phase: truncate_utf16(phase, 128).to_owned(),
        percent: u8::try_from(percent).ok().filter(|percent| *percent <= 100),
    })
}

/// `git` with the arguments as an operation shows them: without URL credentials, and bounded.
pub(crate) fn display_command(args: &[String]) -> String {
    let command = std::iter::once("git")
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    truncate_utf16(&redact_url_credentials(&command), 4_096).to_owned()
}

static TERMINAL_ESCAPE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\[[0-9;?]*[ -/]*[@-~]"));
static CONTROL_CHARACTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]"));

/// Keeps Git output as bounded inert text with no escape sequences and no embedded credentials.
///
/// Both streams are read as UTF-8, with invalid sequences replaced.
pub fn display_output(stdout: impl AsRef<[u8]>, stderr: impl AsRef<[u8]>) -> String {
    let stdout = String::from_utf8_lossy(stdout.as_ref());
    let stderr = String::from_utf8_lossy(stderr.as_ref());
    let combined = [&*stdout, &*stderr]
        .into_iter()
        .map(|part| part.trim_matches(is_ecmascript_whitespace))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let plain = redact_url_credentials(&combined).replace('\r', "\n");
    let plain = TERMINAL_ESCAPE.replace_all(&plain, "");
    let plain = CONTROL_CHARACTER.replace_all(&plain, "");
    if utf16_len(&plain) > OUTPUT_DISPLAY_LIMIT {
        format!("{}\n… output truncated.", truncate_utf16(&plain, OUTPUT_DISPLAY_LIMIT))
    } else {
        plain.into_owned()
    }
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
