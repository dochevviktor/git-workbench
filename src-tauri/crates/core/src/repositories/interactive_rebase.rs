//! Interactive rebase: the plan the user reviews, and the rebase that carries it out.
//!
//! [`read_interactive_rebase_plan`] lists the commits of a range with everything the user has to
//! know before rewriting them, and a snapshot that names exactly that state.
//! [`run_interactive_rebase`] reads the same state again, refuses to act on any other, records
//! where the branch was, and lets Git's own sequencer replay the reviewed plan. The plan reaches
//! Git through the application's sequence editor and messages through files, so no editor program
//! is ever opened.
//!
//! The original commits stay reachable whatever happens: the backup is written before Git starts
//! and only the user removes it, in Recovery. A rebase that stops keeps its plan and message files
//! too, because the remaining `exec` lines of Git's todo list still read them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::files_in_the_way::{refuse_overwriting_ignored, Incoming};
use super::history_operation::{keep_hidden_edits, KeptEdits, Threat};
use super::interactive_rebase_artifacts::{
    cleanup_interactive_rebase_artifacts, create_interactive_rebase_artifacts, read_rebase_backups, rebase_backup_ref,
    write_rebase_plan, RepositoryRebaseBackup, INTERACTIVE_REBASE_ARTIFACT_ROOT,
};
use super::network::display_output;
use super::pending_operation::{
    detect_pending_operation, is_javascript_whitespace, read_git_dir_text, RepositoryCommitPendingOperation,
};
use super::person::{contract_date, RepositoryHistoryPerson, RAW_DATES};
use super::recovery::{
    preview_local_changes, read_recovery, with_local_changes, ChangesKeptInRecovery, LocalChangesInput,
    RecoveryContext, RepositoryLocalChangesPolicy, RepositoryLocalChangesPreview,
};
use crate::clock::now_iso;
use crate::dto::{FailureReason, HeadState, RepositoryHead};
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_object_id, is_repository_id, is_snapshot, items_between, max_len, Validate, Validation,
};
use crate::operations::{OperationHandle, OperationOutcome};
use crate::text::{contract_len, truncate_utf16};

mod plan;

use plan::{
    apply_autosquash, build_plan, collect_message_contents, rebase_args, unchanged_base, validate_actions,
    validate_merge_plan, validate_rows,
};

const PLAN_READ_TIMEOUT_MS: u64 = 15_000;
const PLAN_READ_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const REBASE_TIMEOUT_MS: u64 = 15 * 60 * 1000;
const REBASE_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const SMALL_OUTPUT_LIMIT: usize = 64 * 1024;
const MAX_PLAN_COMMITS: usize = 500;
const MAX_REFERENCES: usize = 10_000;
const MAX_BACKUPS: usize = 100;
const SUBJECT_LIMIT: usize = 16_384;
const BODY_LIMIT: usize = 262_144;
const NAME_LIMIT: usize = 4_096;

/// `repositoryInteractiveRebaseCommandSchema`: what happens to one commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryInteractiveRebaseCommand {
    Pick,
    Reword,
    Edit,
    Squash,
    Fixup,
    Drop,
}

/// `repositoryInteractiveRebaseCommitSchema`: one row of the plan. The order of the fields is part
/// of the plan's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebaseCommit {
    pub commit_id: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub body: String,
    pub author: RepositoryHistoryPerson,
    pub committer: RepositoryHistoryPerson,
    pub action: RepositoryInteractiveRebaseCommand,
    /// The reviewed message of the commit that results when others are squashed into this one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub combined_message: Option<String>,
}

/// An entry of the plan's `dependentBranches`: another local branch that points into the range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebaseBranch {
    pub name: String,
    pub full_name: String,
    pub commit_id: String,
    /// Checked out in some worktree. Git does not move such a branch, so neither does the plan.
    pub checked_out: bool,
}

/// `repositoryInteractiveRebasePlanSchema`: a newest-first plan for the current branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebasePlan {
    pub repository_id: String,
    pub branch_name: String,
    pub head_commit: String,
    /// The commit the range starts after; `None` replays the branch from its root.
    #[serde(deserialize_with = "strict::nullable")]
    pub onto_commit_id: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub onto_subject: Option<String>,
    pub root: bool,
    pub commits: Vec<RepositoryInteractiveRebaseCommit>,
    pub working_changes: RepositoryLocalChangesPreview,
    pub merge_commit_count: u32,
    pub dependent_branches: Vec<RepositoryInteractiveRebaseBranch>,
    /// Commits of the range that some remote-tracking branch already contains.
    pub published_commit_count: u32,
    /// Names the branch, the range, its commits and every branch reference as they were read.
    pub snapshot: String,
}

/// One reviewed row of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebaseRow {
    pub commit_id: String,
    pub action: RepositoryInteractiveRebaseCommand,
    pub subject: String,
    pub body: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub combined_message: Option<String>,
}

impl RepositoryInteractiveRebaseRow {
    /// The commit with this row's action and message.
    fn applied_to(&self, commit: &RepositoryInteractiveRebaseCommit) -> RepositoryInteractiveRebaseCommit {
        RepositoryInteractiveRebaseCommit {
            commit_id: commit.commit_id.clone(),
            parents: commit.parents.clone(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            author: commit.author.clone(),
            committer: commit.committer.clone(),
            action: self.action,
            combined_message: self.combined_message.clone(),
        }
    }
}

impl From<&RepositoryInteractiveRebaseCommit> for RepositoryInteractiveRebaseRow {
    fn from(commit: &RepositoryInteractiveRebaseCommit) -> Self {
        Self {
            commit_id: commit.commit_id.clone(),
            action: commit.action,
            subject: commit.subject.clone(),
            body: commit.body.clone(),
            combined_message: commit.combined_message.clone(),
        }
    }
}

impl Validate for RepositoryInteractiveRebaseRow {
    fn validate(&self) -> Validation {
        check(is_object_id(&self.commit_id), "rebase commit id")?;
        max_len(&self.subject, SUBJECT_LIMIT, "rebase subject")?;
        max_len(&self.body, BODY_LIMIT, "rebase body")?;
        max_len(
            self.combined_message.as_deref().unwrap_or_default(),
            BODY_LIMIT,
            "rebase combined message",
        )
    }
}

fn validate_actions_list(actions: &[RepositoryInteractiveRebaseRow]) -> Validation {
    items_between(actions, 1, MAX_PLAN_COMMITS, "rebase actions")?;
    actions.iter().try_for_each(Validate::validate)
}

/// The `quickAction` of a plan request: the action chosen on a commit in the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebaseQuickAction {
    pub commit_id: String,
    pub action: RepositoryInteractiveRebaseCommand,
}

/// `repositoryInteractiveRebasePlanRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebasePlanRequest {
    pub id: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub onto_commit_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub autosquash: Option<bool>,
    /// Rows already edited, to be shown again (with autosquash applied). Needs `snapshot`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub actions: Option<Vec<RepositoryInteractiveRebaseRow>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub snapshot: Option<String>,
    /// Chooses the range itself, just large enough for the action; `onto_commit_id` is ignored.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub quick_action: Option<RepositoryInteractiveRebaseQuickAction>,
}

impl Validate for RepositoryInteractiveRebasePlanRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.onto_commit_id.as_deref().is_none_or(is_object_id), "rebase base")?;
        if let Some(actions) = &self.actions {
            validate_actions_list(actions)?;
        }
        check(self.snapshot.as_deref().is_none_or(is_snapshot), "rebase snapshot")?;
        check(
            self.quick_action
                .as_ref()
                .is_none_or(|quick| is_object_id(&quick.commit_id)),
            "rebase commit id",
        )
    }
}

/// `repositoryInteractiveRebaseActionSchema`: the reviewed plan, newest first, and its options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryInteractiveRebaseRequest {
    pub id: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub onto_commit_id: Option<String>,
    pub snapshot: String,
    pub actions: Vec<RepositoryInteractiveRebaseRow>,
    pub autosquash: bool,
    pub autostash: bool,
    /// Move the dependent branches with their commits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub update_refs: Option<bool>,
    /// Also keep the original history as a visible branch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub backup_branch: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub acknowledge_published: Option<bool>,
    /// The token of the reviewed local changes. Required with `autostash`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub changes_snapshot: Option<String>,
}

impl Validate for RepositoryInteractiveRebaseRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.onto_commit_id.as_deref().is_none_or(is_object_id), "rebase base")?;
        check(is_snapshot(&self.snapshot), "rebase snapshot")?;
        validate_actions_list(&self.actions)?;
        check(
            self.changes_snapshot.as_deref().is_none_or(is_snapshot),
            "local changes snapshot",
        )?;
        check(
            !self.autostash || self.changes_snapshot.is_some(),
            "Stashing local changes requires a working-tree snapshot.",
        )
    }
}

/// The worktree a plan is read from or carried out in.
#[derive(Debug, Clone, Copy)]
pub struct InteractiveRebaseContext<'a> {
    pub repository_id: &'a str,
    pub cwd: &'a Path,
    /// The worktree's own Git directory.
    pub git_dir: &'a Path,
}

/// A plan or a repository state this feature refuses. The facade reports it as `OPERATION_FAILED`
/// with the same message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InteractiveRebaseRequestError {
    pub message: String,
}

impl InteractiveRebaseRequestError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl From<InteractiveRebaseRequestError> for Error {
    fn from(error: InteractiveRebaseRequestError) -> Self {
        Error::other(error)
    }
}

/// The repository is no longer in the state the user reviewed. The facade reports it as
/// `STALE_SNAPSHOT` with the same message when a rebase is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The repository changed after the rebase plan was read. Review the plan again.")]
pub struct StaleInteractiveRebasePlanError;

impl From<StaleInteractiveRebasePlanError> for Error {
    fn from(error: StaleInteractiveRebasePlanError) -> Self {
        Error::other(error)
    }
}

/// Carries an unfinished rebase through [`with_local_changes`] as an error, which puts the saved
/// changes back if nothing happened and otherwise keeps them for Recovery.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
struct UnfinishedRebase(OperationOutcome);

fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(InteractiveRebaseRequestError::new(message).into())
}

fn trim(value: &str) -> &str {
    value.trim_matches(is_javascript_whitespace)
}

fn read_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(PLAN_READ_TIMEOUT_MS)
        .max_output_bytes(PLAN_READ_OUTPUT_LIMIT)
}

fn small_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(PLAN_READ_TIMEOUT_MS)
        .max_output_bytes(SMALL_OUTPUT_LIMIT)
}

/// Trimmed output; `None` when it is blank or the command exits with a failure.
async fn optional_output(runner: &dyn GitRun, cwd: &Path, args: &[String]) -> Result<Option<String>> {
    match runner.run(args, read_options(cwd)).await {
        Ok(result) => Ok(Some(trim(&result.text()).to_owned()).filter(|output| !output.is_empty())),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn first_parent(runner: &dyn GitRun, cwd: &Path, commit: &str) -> Result<Option<String>> {
    let parents = optional_output(runner, cwd, &git_args!["show", "-s", "--format=%P", commit]).await?;
    Ok(parents.and_then(|parents| parents.split(' ').find(|parent| !parent.is_empty()).map(str::to_owned)))
}

/// The current branch and its commit.
async fn read_branch_head(runner: &dyn GitRun, cwd: &Path) -> Result<(String, String)> {
    let name = optional_output(runner, cwd, &git_args!["symbolic-ref", "--quiet", "--short", "HEAD"]).await?;
    let commit = optional_output(runner, cwd, &git_args!["rev-parse", "--verify", "HEAD"]).await?;
    match (name, commit) {
        (Some(name), Some(commit)) if is_object_id(&commit) => Ok((name, commit)),
        _ => refuse("Check out a named branch with a commit before rebasing it."),
    }
}

fn branch_head(name: &str, commit: &str) -> RepositoryHead {
    RepositoryHead {
        state: HeadState::Branch,
        name: Some(name.to_owned()),
        commit: Some(commit.to_owned()),
    }
}

struct RawCommit {
    commit_id: String,
    parents: Vec<String>,
}

fn invalid_metadata() -> Error {
    Error::internal("Git returned invalid interactive rebase commit metadata.")
}

fn plan_range(head: &str, onto: Option<&str>) -> String {
    onto.map_or_else(|| head.to_owned(), |onto| format!("{onto}..{head}"))
}

/// The commits of the range in replay order.
async fn read_plan_commits(runner: &dyn GitRun, cwd: &Path, head: &str, onto: Option<&str>) -> Result<Vec<RawCommit>> {
    if let Some(onto) = onto {
        if !is_object_id(onto) {
            return refuse("The rebase base is not a valid commit.");
        }
        let ancestor = git_args!["merge-base", "--is-ancestor", onto, head];
        match runner.run(&ancestor, small_options(cwd)).await {
            Ok(_) => {}
            Err(error) if error.is_git_command() => {
                return refuse("The selected commit is not an ancestor of the current branch.");
            }
            Err(error) => return Err(error),
        }
    }
    let args = git_args![
        "rev-list",
        "--reverse",
        "--topo-order",
        "--parents",
        "--max-count=501",
        plan_range(head, onto),
    ];
    let output = runner.run(&args, read_options(cwd)).await?.text();
    let mut commits = Vec::new();
    for line in output.split('\n') {
        let mut fields = line
            .split(is_javascript_whitespace)
            .filter(|field| !field.is_empty())
            .map(str::to_owned);
        let Some(commit_id) = fields.next() else {
            continue;
        };
        let parents: Vec<String> = fields.collect();
        if !is_object_id(&commit_id) || !parents.iter().all(|parent| is_object_id(parent)) {
            return Err(invalid_metadata());
        }
        commits.push(RawCommit { commit_id, parents });
    }
    if commits.is_empty() {
        return refuse("There are no commits after the selected base.");
    }
    if commits.len() > MAX_PLAN_COMMITS {
        return refuse(format!(
            "This interactive rebase contains more than {MAX_PLAN_COMMITS} commits; narrow the selected range first."
        ));
    }
    Ok(commits)
}

/// The commits as unedited rows, in the same order.
async fn read_rows(
    runner: &dyn GitRun,
    cwd: &Path,
    commits: &[RawCommit],
) -> Result<Vec<RepositoryInteractiveRebaseCommit>> {
    // Git ends a message at a NUL, so nothing in a commit can be mistaken for a separator.
    const FIELDS: usize = 9;
    let mut args = git_args![
        "log",
        "-z",
        "--no-walk=unsorted",
        "--no-decorate",
        "--no-color",
        // Seconds and offset: for some dates Git's ISO form is no date, or ends the whole command.
        RAW_DATES,
        "--format=%H%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b",
    ];
    args.extend(commits.iter().map(|commit| commit.commit_id.clone()));
    let output = runner.run(&args, read_options(cwd)).await?.text();
    let mut metadata = HashMap::new();
    let fields: Vec<&str> = match output.strip_suffix('\0') {
        Some(records) => records.split('\0').collect(),
        None if output.is_empty() => Vec::new(),
        None => return Err(invalid_metadata()),
    };
    for record in fields.chunks(FIELDS) {
        let [commit_id, author_name, author_email, author_date, committer_name, committer_email, committer_date, subject, body] =
            record
        else {
            return Err(invalid_metadata());
        };
        if !is_object_id(commit_id) {
            return Err(invalid_metadata());
        }
        let person = |name: &str, email: &str, date: &str| RepositoryHistoryPerson {
            name: name.to_owned(),
            email: email.to_owned(),
            // Shown only: the rebase leaves every commit's own dates to Git.
            date: contract_date(date),
        };
        let row = RepositoryInteractiveRebaseCommit {
            commit_id: (*commit_id).to_owned(),
            parents: Vec::new(),
            subject: (*subject).to_owned(),
            body: body.trim_end_matches('\n').to_owned(),
            author: person(author_name, author_email, author_date),
            committer: person(committer_name, committer_email, committer_date),
            action: RepositoryInteractiveRebaseCommand::Pick,
            combined_message: None,
        };
        metadata.insert(*commit_id, row);
    }
    commits
        .iter()
        .map(|commit| {
            let row = metadata
                .get(commit.commit_id.as_str())
                .ok_or_else(|| Error::internal("Git did not return metadata for every rebase commit."))?;
            Ok(RepositoryInteractiveRebaseCommit {
                parents: commit.parents.clone(),
                ..row.clone()
            })
        })
        .collect()
}

/// What the snapshot of a plan covers.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotDocument<'a> {
    head: &'a RepositoryHead,
    onto_commit_id: Option<&'a str>,
    rows: Vec<&'a RepositoryInteractiveRebaseCommit>,
    references: &'a str,
}

/// Reads a bounded, newest-first interactive plan without changing the repository.
///
/// The snapshot covers the branch, the range with its messages, and every local and
/// remote-tracking branch with its upstream, but not the local changes, which have a token of
/// their own in `working_changes`, and not the actions a request brings along.
///
/// Fails with [`InteractiveRebaseRequestError`] for a repository or a range that cannot be
/// rebased, and with [`StaleInteractiveRebasePlanError`] when `request.actions` were reviewed on
/// another state.
pub async fn read_interactive_rebase_plan(
    runner: &dyn GitRun,
    context: InteractiveRebaseContext<'_>,
    request: &RepositoryInteractiveRebasePlanRequest,
) -> Result<RepositoryInteractiveRebasePlan> {
    let cwd = context.cwd;
    if let Some(pending) = detect_pending_operation(context.git_dir).await? {
        return refuse(format!(
            "Finish or abort the {} before opening an interactive rebase plan.",
            pending.as_str()
        ));
    }
    if read_rebase_backups(context.git_dir).await?.len() >= MAX_BACKUPS {
        return refuse("Review and dismiss older rebase backups in Recovery before starting another rebase.");
    }
    let (branch_name, head_commit) = read_branch_head(runner, cwd).await?;
    let head = branch_head(&branch_name, &head_commit);
    let mut onto_commit_id = request.onto_commit_id.clone();
    if let Some(quick) = &request.quick_action {
        onto_commit_id = first_parent(runner, cwd, &quick.commit_id).await?;
        // These need the commit they are combined with in the range as well.
        if matches!(
            quick.action,
            RepositoryInteractiveRebaseCommand::Squash | RepositoryInteractiveRebaseCommand::Fixup
        ) {
            let Some(parent) = onto_commit_id else {
                return refuse("The root commit has no parent to combine with.");
            };
            onto_commit_id = first_parent(runner, cwd, &parent).await?;
        }
    }
    let onto = onto_commit_id.as_deref();
    let raw_commits = read_plan_commits(runner, cwd, &head_commit, onto).await?;
    let rows = read_rows(runner, cwd, &raw_commits).await?;
    let working_changes = preview_local_changes(
        runner,
        RecoveryContext {
            id: context.repository_id,
            cwd,
            git_dir: context.git_dir,
            head: &head,
        },
    )
    .await?;
    let merge_commit_count = rows.iter().filter(|row| row.parents.len() > 1).count();
    let onto_subject = match onto {
        Some(onto) => optional_output(runner, cwd, &git_args!["show", "-s", "--format=%s", onto]).await?,
        None => None,
    };
    let references = runner
        .run(
            &git_args![
                "for-each-ref",
                "--count=10001",
                "--format=%(refname)%00%(objectname)%00%(if)%(worktreepath)%(then)checked-out%(end)%00%(upstream)",
                "refs/heads",
                "refs/remotes",
            ],
            read_options(cwd),
        )
        .await?
        .text();
    let references = trim(&references);
    let commit_ids: HashSet<&str> = rows.iter().map(|row| row.commit_id.as_str()).collect();
    let mut dependent_branches = Vec::new();
    let mut reference_count = 0;
    for line in references.split('\n').filter(|_| !references.is_empty()) {
        reference_count += 1;
        let mut fields = line.split('\0');
        let mut field = || fields.next().unwrap_or_default();
        let (full_name, commit_id, worktree) = (field(), field(), field());
        let Some(name) = full_name.strip_prefix("refs/heads/") else {
            continue;
        };
        if name != branch_name && commit_ids.contains(commit_id) {
            dependent_branches.push(RepositoryInteractiveRebaseBranch {
                name: name.to_owned(),
                full_name: full_name.to_owned(),
                commit_id: commit_id.to_owned(),
                checked_out: !worktree.is_empty(),
            });
        }
    }
    if reference_count > MAX_REFERENCES {
        return refuse("There are too many references to review safely.");
    }
    let unpublished = runner
        .run(
            &git_args![
                "rev-list",
                "--max-count=501",
                plan_range(&head_commit, onto),
                "--not",
                "--remotes",
            ],
            read_options(cwd),
        )
        .await?
        .text();
    let unpublished: HashSet<&str> = trim(&unpublished).split('\n').collect();
    let published_commit_count = rows
        .iter()
        .filter(|row| !unpublished.contains(row.commit_id.as_str()))
        .count();
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&SnapshotDocument {
        head: &head,
        onto_commit_id: onto,
        rows: rows.iter().rev().collect(),
        references,
    })?));

    let mut proposed = rows.clone();
    if let Some(actions) = &request.actions {
        if request.snapshot.as_deref() != Some(snapshot.as_str()) {
            return Err(StaleInteractiveRebasePlanError.into());
        }
        let originals: HashMap<&str, &RepositoryInteractiveRebaseCommit> =
            rows.iter().map(|row| (row.commit_id.as_str(), row)).collect();
        let seen: HashSet<&str> = actions.iter().map(|row| row.commit_id.as_str()).collect();
        let reviewed: Vec<_> = actions
            .iter()
            .rev()
            .filter_map(|row| Some(row.applied_to(originals.get(row.commit_id.as_str())?)))
            .collect();
        if seen.len() != rows.len() || actions.len() != rows.len() || reviewed.len() != rows.len() {
            return refuse("The plan must contain each reviewed commit once.");
        }
        proposed = reviewed;
    }
    if let Some(quick) = &request.quick_action {
        let Some(row) = proposed.iter_mut().find(|row| row.commit_id == quick.commit_id) else {
            return refuse("The selected commit is not in this branch history.");
        };
        row.action = quick.action;
    }
    if request.autosquash == Some(true) {
        if merge_commit_count > 0 {
            return refuse("Autosquash is available for linear plans. Merge plans preserve their topology.");
        }
        proposed = apply_autosquash(&proposed, &rows);
    }
    proposed.reverse();
    let plan = RepositoryInteractiveRebasePlan {
        repository_id: context.repository_id.to_owned(),
        branch_name,
        head_commit,
        root: onto_commit_id.is_none(),
        onto_commit_id,
        onto_subject,
        commits: proposed,
        working_changes,
        // Both are bounded by the number of commits in a plan.
        merge_commit_count: merge_commit_count as u32,
        dependent_branches,
        published_commit_count: published_commit_count as u32,
        snapshot,
    };
    if !within_contract(&plan) {
        return Err(Error::internal(
            "The interactive rebase plan exceeds the limits of the contract.",
        ));
    }
    Ok(plan)
}

/// The bounds of the plan's schema that repository contents can exceed.
fn within_contract(plan: &RepositoryInteractiveRebasePlan) -> bool {
    let short = |value: &str, limit: usize| contract_len(value) <= limit;
    let person = |person: &RepositoryHistoryPerson| short(&person.name, NAME_LIMIT) && short(&person.email, NAME_LIMIT);
    let paths = |paths: &[String]| paths.len() <= 10_000 && paths.iter().all(|path| short(path, 32_768));
    is_repository_id(&plan.repository_id)
        && short(&plan.branch_name, NAME_LIMIT)
        && short(plan.onto_subject.as_deref().unwrap_or_default(), SUBJECT_LIMIT)
        && plan.commits.iter().all(|row| {
            row.parents.len() <= 128
                && short(&row.subject, SUBJECT_LIMIT)
                && short(&row.body, BODY_LIMIT)
                && short(row.combined_message.as_deref().unwrap_or_default(), BODY_LIMIT)
                && person(&row.author)
                && person(&row.committer)
        })
        && paths(&plan.working_changes.paths)
        && paths(&plan.working_changes.untracked_paths)
        && paths(&plan.working_changes.left_out)
        && plan
            .dependent_branches
            .iter()
            .all(|branch| short(&branch.full_name, NAME_LIMIT))
}

/// Runs a reviewed plan through Git's sequencer with an application-owned sequence editor.
///
/// Run it inside the mutation queue, as the work of the operation `handle` belongs to; the
/// handle's token cancels the rebase. A rebase that stops for an edit or a conflict, fails, times
/// out or is cancelled is an `Ok` outcome that did not succeed; Recovery shows what can be done
/// next. A completed rebase whose saved changes do not apply again has succeeded, and says that
/// they are kept in Recovery.
///
/// An `Err` before Git started has left the branch as it was and no backup:
/// [`InteractiveRebaseRequestError`] and [`StaleInteractiveRebasePlanError`] for a refused plan,
/// and the errors of [`with_local_changes`]. If something of the backup could not be removed
/// again, the message names it.
pub async fn run_interactive_rebase(
    runner: &dyn GitRun,
    context: InteractiveRebaseContext<'_>,
    request: &RepositoryInteractiveRebaseRequest,
    handle: &OperationHandle,
) -> Result<OperationOutcome> {
    let current = read_interactive_rebase_plan(
        runner,
        context,
        &RepositoryInteractiveRebasePlanRequest {
            id: context.repository_id.to_owned(),
            onto_commit_id: request.onto_commit_id.clone(),
            ..RepositoryInteractiveRebasePlanRequest::default()
        },
    )
    .await?;
    if current.snapshot != request.snapshot {
        return Err(StaleInteractiveRebasePlanError.into());
    }
    if handle.is_cancelled() {
        return Err(GitError::Cancelled.into());
    }
    if current.published_commit_count > 0 && request.acknowledge_published != Some(true) {
        return refuse(
            "This plan contains published commits. Acknowledge the history rewrite after reviewing the warning.",
        );
    }
    let has_local_changes =
        !current.working_changes.paths.is_empty() || !current.working_changes.untracked_paths.is_empty();
    if has_local_changes && !request.autostash {
        return Ok(OperationOutcome::failed(
            "Local changes would be overwritten. Choose Stash and reapply, or commit them first.",
            "",
        )
        .reason(FailureReason::LocalChanges));
    }

    let mut rows = validate_rows(&current, request)?;
    if current.merge_commit_count > 0 {
        validate_merge_plan(&current, &rows, request.autosquash)?;
    }
    if request.autosquash {
        rows = apply_autosquash(&rows, &current.commits);
    }
    validate_actions(&rows)?;
    let kept = unchanged_base(&current, &rows, request.update_refs == Some(true));
    if let Some(refusal) = refuse_overwriting_ignored(runner, context.cwd, Incoming::Replay(kept), "the rebase").await?
    {
        return Ok(OperationOutcome::failed(refusal, "").reason(FailureReason::LocalChanges));
    }

    let backup = Backup {
        runner,
        context,
        id: uuid::Uuid::new_v4().to_string(),
        commit_id: &current.head_commit,
        branch: OnceLock::new(),
    };
    let started = AtomicBool::new(false);
    let result = carry_out(runner, context, request, handle, &current, &rows, &backup, &started).await;
    match result {
        Err(error) if !started.load(Ordering::SeqCst) => Err(backup.discard(error).await),
        Err(error) => {
            // The backup stays in every case; only what nothing can use any more is removed.
            if detect_pending_operation(context.git_dir).await?.is_none() {
                let _ = cleanup_interactive_rebase_artifacts(context.git_dir).await;
            }
            Err(error)
        }
        outcome => outcome,
    }
}

/// What one start creates to preserve the original history: the reference, the record beside the
/// plan, and the visible branch when the user asked for one.
///
/// A record is never there without its reference: the reference is made first and removed last.
struct Backup<'a> {
    runner: &'a dyn GitRun,
    context: InteractiveRebaseContext<'a>,
    id: String,
    commit_id: &'a str,
    /// The visible branch, once this start tries to create it.
    branch: OnceLock<String>,
}

impl Backup<'_> {
    fn branch_name(&self, branch: &str) -> String {
        format!("rebase-backup/{branch}-{}", truncate_utf16(&self.id, 8))
    }

    async fn create_reference(&self) -> Result<()> {
        let args = git_args!["update-ref", rebase_backup_ref(&self.id), self.commit_id, ""];
        self.runner.run(&args, small_options(self.context.cwd)).await?;
        Ok(())
    }

    async fn create_branch(&self, name: &str) -> Result<()> {
        // Noted first: Git may have made the branch even if it is stopped before it says so.
        let _ = self.branch.set(format!("refs/heads/{name}"));
        let args = git_args!["branch", "--", name, self.commit_id];
        self.runner.run(&args, small_options(self.context.cwd)).await?;
        Ok(())
    }

    /// Deletes a reference this start made, unless it moved. One that does not exist is fine.
    async fn delete_reference(&self, name: &str) -> bool {
        let options = || small_options(self.context.cwd);
        let args = git_args!["update-ref", "-d", name, self.commit_id];
        if self.runner.run(&args, options()).await.is_ok() {
            return true;
        }
        let listing = git_args!["for-each-ref", "--format=%(refname)", name];
        let remaining = self.runner.run(&listing, options()).await;
        remaining.is_ok_and(|result| trim(&result.text()).is_empty())
    }

    /// Takes back everything this start created, because Git's rebase never began and the branch
    /// is where it was. Returns `cause`, which also names what could not be removed.
    async fn discard(&self, cause: Error) -> Error {
        let mut left = Vec::new();
        let directory = self
            .context
            .git_dir
            .join(INTERACTIVE_REBASE_ARTIFACT_ROOT)
            .join(&self.id);
        let remains = |path: PathBuf| async move { tokio::fs::symlink_metadata(path).await.is_ok() };
        let record = directory.join("backup.json");
        let _ = tokio::fs::remove_file(&record).await;
        if remains(record).await {
            // The reference stays with its record: a whole backup can be dismissed in Recovery.
            left.push(format!("the backup {} in Recovery", self.id));
        } else {
            let _ = tokio::fs::remove_dir_all(&directory).await;
            if remains(directory.clone()).await {
                left.push(format!("the folder {}", directory.display()));
            }
            let reference = rebase_backup_ref(&self.id);
            if !self.delete_reference(&reference).await {
                left.push(format!("the reference {reference}"));
            }
        }
        if let Some(branch) = self.branch.get() {
            if !self.delete_reference(branch).await {
                left.push(format!("the branch {branch}"));
            }
        }
        if left.is_empty() {
            return cause;
        }
        let left = format!(
            "The interactive rebase did not start, and part of its backup could not be removed: {}.",
            left.join(", ")
        );
        if let Some(expected) = cause.as_expected() {
            return Error::expected(expected.code, format!("{} {left}", expected.message));
        }
        // The text of an unexpected error is not meant for the user.
        Error::operation_failed(left)
    }
}

/// Writes the backup and the plan, runs the rebase and tidies up after a complete one. Sets
/// `started` immediately before Git's rebase runs.
#[allow(clippy::too_many_arguments)]
async fn carry_out(
    runner: &dyn GitRun,
    context: InteractiveRebaseContext<'_>,
    request: &RepositoryInteractiveRebaseRequest,
    handle: &OperationHandle,
    current: &RepositoryInteractiveRebasePlan,
    rows: &[RepositoryInteractiveRebaseCommit],
    backup: &Backup<'_>,
    started: &AtomicBool,
) -> Result<OperationOutcome> {
    let InteractiveRebaseContext {
        repository_id,
        cwd,
        git_dir,
    } = context;
    let update_refs = request.update_refs == Some(true);
    let target = current.onto_commit_id.as_deref().map_or_else(
        || "from root".to_owned(),
        |onto| format!("to {}", truncate_utf16(onto, 7)),
    );
    let title = format!("Interactive rebase '{}' {target}", current.branch_name);
    let backup_branch = (request.backup_branch == Some(true)).then(|| backup.branch_name(&current.branch_name));
    let messages = collect_message_contents(rows)?;
    backup.create_reference().await?;
    let record = RepositoryRebaseBackup {
        id: backup.id.clone(),
        commit_id: current.head_commit.clone(),
        branch_name: current.branch_name.clone(),
        backup_branch: backup_branch.clone(),
        created_at: now_iso(),
    };
    let artifacts = create_interactive_rebase_artifacts(git_dir, &record, &messages).await?;
    if let Some(branch) = backup_branch {
        backup.create_branch(&branch).await?;
    }
    let document = build_plan(
        rows,
        &artifacts.message_files,
        current,
        update_refs,
        &artifacts.message_editor,
    )?;
    write_rebase_plan(&artifacts, &document).await?;

    let args = rebase_args(current, update_refs);
    let shown = args
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    handle.set_command(&format!("git {}", shown.join(" ")));
    let head = branch_head(&current.branch_name, &current.head_commit);
    let completed = OnceLock::new();
    let recovery = RecoveryContext {
        id: repository_id,
        cwd,
        git_dir,
        head: &head,
    };
    // An unreadable state is not a reason to refuse here: `with_local_changes` does that itself as
    // soon as there is something to save.
    let known = if request.autostash {
        pending_copies(runner, recovery).await.ok()
    } else {
        None
    };
    let outcome = with_local_changes(
        runner,
        recovery,
        LocalChangesInput {
            policy: if request.autostash {
                RepositoryLocalChangesPolicy::Stash
            } else {
                RepositoryLocalChangesPolicy::Keep
            },
            expected: request.changes_snapshot.as_deref(),
            title: &title,
            cancel: Some(&handle.cancel),
        },
        || async {
            // Asked for is not saved: a clean worktree has nothing to stash, and an older copy may
            // still wait in Recovery. Only a copy that is new belongs to this start.
            let saved = match &known {
                Some(known) => pending_copies(runner, recovery)
                    .await?
                    .iter()
                    .any(|copy| !known.contains(copy)),
                None => false,
            };
            // A merge of several branches that Git cannot do again is taken back with a hard reset.
            let kept = if current.commits.iter().any(|row| row.parents.len() > 2) {
                keep_hidden_edits(runner, cwd, git_dir, Threat::Reset).await?
            } else {
                KeptEdits::default()
            };
            started.store(true, Ordering::SeqCst);
            let options = RunOptions::new(cwd)
                .timeout_ms(REBASE_TIMEOUT_MS)
                .max_output_bytes(REBASE_OUTPUT_LIMIT)
                .cancel(Some(handle.cancel.clone()))
                .env("GIT_SEQUENCE_EDITOR", &artifacts.sequence_editor);
            let result = runner.run(&args, options).await;
            let put_back = kept.put_back(runner).await;
            let outcome = match result {
                Ok(result) => {
                    let output = display_output(&result.stdout, &result.stderr);
                    rebase_outcome(runner, context, output, true).await
                }
                Err(error) => rebase_failure(runner, context, error).await,
            };
            let mut outcome = match outcome {
                Ok(outcome) => outcome,
                Err(error) => return Err(put_back.left.map_or(error, Error::operation_failed)),
            };
            put_back.report(&mut outcome);
            if outcome.succeeded {
                let _ = completed.set(outcome.clone());
            } else if saved {
                return Err(Error::other(UnfinishedRebase(outcome)));
            }
            Ok(outcome)
        },
        None,
    )
    .await;
    let mut outcome = match (outcome, completed.into_inner()) {
        (Ok(outcome), _) => outcome,
        // Git finished, so what failed is the return of the saved changes. The branch is rewritten
        // and must not read as if it were not.
        (Err(error), Some(outcome)) => changes_not_reapplied(outcome, &error),
        (Err(error), None) => {
            let (cause, kept) = ChangesKeptInRecovery::cause(&error);
            let Some(UnfinishedRebase(outcome)) = cause.downcast_ref() else {
                return Err(ChangesKeptInRecovery::explain(error, "The rebase"));
            };
            let mut outcome = outcome.clone();
            if kept {
                outcome
                    .message
                    .push_str(" The saved changes are available in Recovery.");
            }
            outcome
        }
    };
    // A stash application that waits for the user does not need the files of the rebase.
    if outcome.succeeded
        && detect_pending_operation(git_dir).await? != Some(RepositoryCommitPendingOperation::Rebase)
        && cleanup_interactive_rebase_artifacts(git_dir).await.is_err()
    {
        outcome
            .message
            .push_str(" Recovery files were retained because they could not be cleaned up.");
    }
    Ok(outcome)
}

/// The IDs of the saved copies that still have to be reapplied.
async fn pending_copies(runner: &dyn GitRun, context: RecoveryContext<'_>) -> Result<Vec<String>> {
    let state = read_recovery(runner, context).await?;
    Ok(state
        .copies
        .into_iter()
        .filter(|copy| copy.pending)
        .map(|copy| copy.id)
        .collect())
}

/// A completed rebase whose saved changes are still only in Recovery.
fn changes_not_reapplied(mut outcome: OperationOutcome, error: &Error) -> OperationOutcome {
    outcome
        .message
        .push_str(" The saved changes could not be reapplied and are kept in Recovery.");
    let detail = match (error.as_expected(), error.git_command()) {
        (Some(expected), _) => expected.message.clone(),
        (None, Some(command)) => display_output(&command.stdout, &command.stderr),
        (None, None) => String::new(),
    };
    outcome.output = [outcome.output.as_str(), detail.as_str()]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    outcome
}

/// Whether the index holds a conflict. Git's words are no evidence: a hook can print any of them.
pub(crate) async fn has_conflicts(runner: &dyn GitRun, cwd: &Path) -> Result<bool> {
    match runner
        .run(&git_args!["ls-files", "--unmerged", "-z"], read_options(cwd))
        .await
    {
        Ok(result) => Ok(!result.stdout.is_empty()),
        Err(error) if error.is_output_limit() => Ok(true),
        Err(error) => Err(error),
    }
}

/// What to say when [`conflicts_were_reused`].
pub(crate) const REUSED_RESOLUTIONS: &str = "Git resolved and staged the conflicts as they were resolved before.";

/// Whether the operation stopped at conflicts that Git then resolved and staged itself, as they were
/// resolved before (`rerere.autoUpdate`). Nothing is unmerged then, and Git still waits for the user.
pub(crate) async fn conflicts_were_reused(runner: &dyn GitRun, cwd: &Path) -> bool {
    let setting = git_args!["config", "--type=bool", "--get", "rerere.autoUpdate"];
    let resolved = git_args!["ls-files", "--resolve-undo", "-z"];
    let staged = git_args!["diff-index", "--cached", "--quiet", "HEAD", "--"];
    let is_set = runner.run(&setting, small_options(cwd)).await;
    if !is_set.is_ok_and(|result| result.line() == "true") {
        return false;
    }
    let has_resolved = match runner.run(&resolved, read_options(cwd)).await {
        Ok(result) => !result.stdout.is_empty(),
        Err(error) => error.is_output_limit(),
    };
    // What was resolved for an earlier commit is still listed until Git writes the files anew.
    has_resolved
        && runner
            .run(&staged, read_options(cwd))
            .await
            .is_err_and(|error| error.git_command().is_some_and(|command| command.exit_code == Some(1)))
}

/// Ends a rebase of which only the branches that depend on the rewritten one are left to be moved.
///
/// Git rewrites the checked-out branch first. When it then cannot move another one along
/// (`--update-refs`), because another process holds its lock, it keeps the state of the rebase but
/// can no longer continue it. Returns what to tell the user, or `None` when the rebase is not at
/// that point.
pub(super) async fn finish_without_dependent_branches(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
) -> Option<String> {
    let read = |name: &'static str| read_git_dir_text(git_dir, name);
    let todo = read("rebase-merge/git-rebase-todo").await.unwrap_or_default();
    if todo
        .lines()
        .any(|line| !line.trim().is_empty() && !line.starts_with('#'))
    {
        return None;
    }
    let (branch, original) = (
        read("rebase-merge/head-name").await?,
        read("rebase-merge/orig-head").await?,
    );
    let checked_out = git_args!["symbolic-ref", "--quiet", "HEAD"];
    if optional_output(runner, cwd, &checked_out).await.ok()?? != branch {
        return None;
    }
    let head = git_args!["rev-parse", "--verify", "HEAD^{commit}"];
    if optional_output(runner, cwd, &head).await.ok()?? == original {
        return None;
    }
    // Three lines per branch: its name, the commit it pointed at, and the commit it belongs at now.
    let recorded = read("rebase-merge/update-refs").await?;
    let lines: Vec<&str> = recorded.lines().collect();
    let mut left = Vec::new();
    for entry in lines.chunks_exact(3) {
        let (name, target) = (entry[0], entry[2]);
        let current = git_args!["rev-parse", "--verify", "--quiet", name];
        if is_object_id(target) && optional_output(runner, cwd, &current).await.ok()?.as_deref() != Some(target) {
            let name = name.strip_prefix("refs/heads/").unwrap_or(name);
            left.push(format!(
                "'{}' (to {})",
                truncate_utf16(name, 80),
                truncate_utf16(target, 7)
            ));
        }
    }
    let (what, them) = match left.len() {
        0 => return None,
        1 => (left.remove(0), "It still has its former commits. Reset it"),
        2 | 3 => (left.join(", "), "They still have their former commits. Reset them"),
        count => (
            format!("{} and {} more", left[..3].join(", "), count - 3),
            "They still have their former commits. Reset them",
        ),
    };
    let quit = git_args!["rebase", "--quit"];
    runner.run(&quit, small_options(cwd)).await.ok()?;
    Some(format!(
        "Git could not move {what} along. {them} once no other Git process uses the repository."
    ))
}

/// The outcome of a rebase whose Git process ended, `finished` with status 0. A stop at `edit`
/// ends with that status too, so the state Git left is asked first. A stop without a conflict
/// reads the same whether an `edit` step or a failed command caused it: in both the user reviews
/// the repository, and Recovery says which step waits.
async fn rebase_outcome(
    runner: &dyn GitRun,
    context: InteractiveRebaseContext<'_>,
    output: String,
    finished: bool,
) -> Result<OperationOutcome> {
    if detect_pending_operation(context.git_dir).await? == Some(RepositoryCommitPendingOperation::Rebase) {
        return Ok(if has_conflicts(runner, context.cwd).await? {
            OperationOutcome::failed(
                "Interactive rebase stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.",
                output,
            )
            .reason(FailureReason::Conflict)
        } else if let Some(note) = finish_without_dependent_branches(runner, context.cwd, context.git_dir).await {
            OperationOutcome::succeeded(format!("Interactive rebase completed. {note}"), output)
        } else if conflicts_were_reused(runner, context.cwd).await {
            OperationOutcome::failed(
                format!("Interactive rebase stopped. {REUSED_RESOLUTIONS} Review them in Local Changes, then continue or abort from Recovery."),
                output,
            )
            .reason(FailureReason::Conflict)
        } else {
            OperationOutcome::failed(
                "Interactive rebase paused. Review the repository state and continue or abort from Recovery.",
                output,
            )
            .reason(FailureReason::Other)
        });
    }
    Ok(if finished {
        OperationOutcome::succeeded("Interactive rebase completed.", output)
    } else {
        OperationOutcome::failed(
            "Git could not complete the interactive rebase. Its output is shown below.",
            output,
        )
        .reason(FailureReason::Other)
    })
}

async fn rebase_failure(
    runner: &dyn GitRun,
    context: InteractiveRebaseContext<'_>,
    error: Error,
) -> Result<OperationOutcome> {
    if error.is_cancelled() {
        return Ok(OperationOutcome::failed(
            "Interactive rebase was cancelled. Refresh the repository and inspect Recovery before retrying.",
            "",
        )
        .reason(FailureReason::Cancelled));
    }
    if error.is_timeout() {
        return Ok(OperationOutcome::failed(
            "Git stopped responding during interactive rebase. Inspect Recovery before retrying.",
            "",
        )
        .reason(FailureReason::Timeout));
    }
    let Some(command) = error.git_command() else {
        return Err(error);
    };
    let output = display_output(&command.stdout, &command.stderr);
    rebase_outcome(runner, context, output, false).await
}

#[cfg(test)]
mod tests;
