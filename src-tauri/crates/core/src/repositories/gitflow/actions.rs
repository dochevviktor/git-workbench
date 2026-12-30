//! Applies one Git-flow action: foreseeable refusals first, then the Git commands it consists of.
//!
//! A finish trusts the repository, not an exit status, about which steps are done. Git can report a
//! failure for a step it completed (a `post-checkout` hook's status becomes the checkout's), and it
//! can report success for a merge it did not make (`branch.<name>.mergeOptions`). Both would leave
//! the journal describing something that did not happen.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::read::{
    common_block, flow_definition, has_distinct_prefixes, optional_output, topic_of, trim, StoredConfiguration,
    SAME_BASE_MESSAGE, SAME_PREFIX_MESSAGE, SAVED_FINISH_MESSAGE,
};
use super::{
    read_git_flow_context, GitFlowActionInput, GitFlowContextInput, GitFlowRequestError, GitFlowSnapshotError,
    RepositoryGitFlowAction, RepositoryGitFlowActionKind as Kind, RepositoryGitFlowActionResult,
    RepositoryGitFlowConfig, RepositoryGitFlowContext, RepositoryGitFlowFailureReason as Reason,
    RepositoryGitFlowLocalBranch, RepositoryGitFlowStatus as Status, RepositoryGitFlowType, BRANCH_NAMESPACE,
    FULL_NAME_LIMIT, MESSAGE_LIMIT, READ_TIMEOUT_MS,
};
use crate::dto::HeadState;
use crate::git::{CommandResult, GitRun, RunOptions};
use crate::ipc::validate::is_reference_name;
use crate::repositories::branch_deletion::{
    branch_in_use, deletion_command, deletion_output, forget_configuration, ReviewedBranch,
};
use crate::repositories::files_in_the_way::{refuse_overwriting_ignored, Incoming, KEEP_IGNORED};
use crate::repositories::gitflow_journal::{
    clear_git_flow_journal, read_git_flow_journal, write_git_flow_journal, GitFlowJournal, GitFlowJournalTarget,
};
use crate::repositories::history_operation::{keep_hidden_edits, Threat};
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::text::{contract_len, tail_utf16, truncate_utf16, utf16_len};
use crate::{git_args, Error, Result};

/// A merge or a checkout writes the working tree and can run filters and hooks.
const WRITE_TIMEOUT_MS: u64 = 120_000;
const WRITE_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const CHECK_OUTPUT_LIMIT: usize = 4_096;
const DISPLAYED_OUTPUT_LIMIT: usize = 65_536;

const REPAIR_MESSAGE: &str = "Repair the existing gitflow.* configuration before initializing it again.";
const HOOK_NOTICE: &str = " The checkout completed, but a hook reported a failure.";

/// What the action has done so far. It is reported whether the action ends applied or blocked.
#[derive(Default)]
struct Progress {
    output: Vec<String>,
    created_branch: Option<String>,
    deleted_branch: Option<String>,
    tag: Option<String>,
    /// A checkout moved HEAD although Git exited with a failure.
    hook_failed: bool,
    /// The tag this finish had created and somebody has deleted since.
    deleted_tag: Option<String>,
}

impl Progress {
    fn record(&mut self, result: &CommandResult) {
        self.output.push(display_output(&result.text(), &result.stderr));
    }

    /// Keeps what a command said that failed after its work was done.
    fn record_failure(&mut self, error: &Error) {
        self.output.push(failure_output(error));
    }

    fn message(&self, mut message: String) -> String {
        if let Some(tag) = &self.deleted_tag {
            message += &format!(" The tag '{tag}' was deleted before the finish ended and was not created again.");
        }
        if self.hook_failed {
            message += HOOK_NOTICE;
        }
        message
    }
}

struct Refusal {
    reason: Reason,
    message: String,
}

impl Refusal {
    fn new(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// The parameters of a finish.
struct Finish<'a> {
    topic: RepositoryGitFlowType,
    name: &'a str,
    no_fast_forward: bool,
    merge_into_develop: bool,
    tag_message: &'a str,
    keep_branch: bool,
}

/// Runs one explicit Git-flow action. Call it inside the repository's mutation queue: the context
/// is read again here, so the snapshot in the action is a compare-and-swap guard
/// ([`GitFlowSnapshotError`]).
///
/// A refusal, a conflict and any other failure of Git is a blocked result that carries the state
/// the action left. `Err` is left for a stale snapshot, cancellation, a deadline, a process that
/// cannot run, and a journal that cannot be read or written. After any of them, a finish whose
/// journal exists can be continued: each step is recognised as done or not done from the branches.
pub async fn apply_git_flow_action(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
) -> Result<RepositoryGitFlowActionResult> {
    let before = read_git_flow_context(runner, &input.context).await?;
    if before.snapshot != input.action.snapshot() {
        return Err(GitFlowSnapshotError.into());
    }
    let mut progress = Progress::default();
    let error = match run_action(runner, input, &before, &mut progress).await {
        Ok(result) => return result,
        Err(error) => error,
    };
    if let Some(request) = error.downcast_ref::<GitFlowRequestError>() {
        let context = read_git_flow_context(runner, &input.context).await?;
        return blocked(
            input,
            context,
            Refusal::new(Reason::Other, request.0.as_str()),
            progress,
            None,
        );
    }
    if !error.is_git_command() {
        return Err(error);
    }
    let output = failure_output(&error);
    let refusal = classify_failure(&output);
    let after = read_git_flow_context(runner, &input.context).await.unwrap_or(before);
    blocked(input, after, refusal, progress, Some(output))
}

/// The outer error is a step that failed; the inner one a result outside the contract.
async fn run_action(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    before: &RepositoryGitFlowContext,
    progress: &mut Progress,
) -> Result<Result<RepositoryGitFlowActionResult>> {
    let action = &input.action;
    let outcome = if before.pending_finish.is_some() && !matches!(action.kind(), Kind::Continue | Kind::Stop) {
        Err(Refusal::new(Reason::PendingOperation, SAVED_FINISH_MESSAGE))
    } else {
        match action {
            RepositoryGitFlowAction::Continue { .. } => {
                let journal = read_git_flow_journal(&input.context.git_dir)
                    .await?
                    .ok_or_else(|| request_error("There is no saved Git-flow finish."))?;
                Ok(resume_finish(runner, input, journal, progress).await?)
            }
            RepositoryGitFlowAction::Stop { .. } => {
                clear_git_flow_journal(&input.context.git_dir).await?;
                Ok(
                    "Stopped Git-flow finish. Existing branches, tags, and any pending Git merge are retained."
                        .to_owned(),
                )
            }
            RepositoryGitFlowAction::Initialize { config, .. } => {
                initialize(runner, input, before, config, progress).await?
            }
            RepositoryGitFlowAction::Start { topic, name, .. } => {
                start_topic(runner, input, before, *topic, name, progress).await?
            }
            RepositoryGitFlowAction::Finish {
                topic,
                name,
                no_fast_forward,
                merge_into_develop,
                tag_message,
                keep_branch,
                ..
            } => {
                let finish = Finish {
                    topic: *topic,
                    name,
                    no_fast_forward: *no_fast_forward,
                    merge_into_develop: *merge_into_develop,
                    tag_message,
                    keep_branch: *keep_branch,
                };
                match plan_finish(runner, input, before, &finish).await? {
                    Ok(journal) if !journal.fits_when_completed()? => Err(Refusal::new(
                        Reason::Other,
                        "The tag message is too long to be saved with this finish. Shorten it and try again.",
                    )),
                    Ok(journal) => {
                        // From here on the finish is recoverable: nothing has been changed yet.
                        write_git_flow_journal(&input.context.git_dir, &journal).await?;
                        Ok(resume_finish(runner, input, journal, progress).await?)
                    }
                    Err(refusal) => Err(refusal),
                }
            }
        }
    };
    Ok(match outcome {
        Ok(message) => {
            let context = read_git_flow_context(runner, &input.context).await?;
            applied(input, context, &message, std::mem::take(progress))
        }
        // Refusals come before the first change, so the state is still the reviewed one.
        Err(refusal) => blocked(input, before.clone(), refusal, std::mem::take(progress), None),
    })
}

type Outcome<T> = std::result::Result<T, Refusal>;

async fn initialize(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    before: &RepositoryGitFlowContext,
    config: &RepositoryGitFlowConfig,
    progress: &mut Progress,
) -> Result<Outcome<String>> {
    match before.status {
        Status::Configured => {
            return Ok(Err(Refusal::new(
                Reason::AlreadyConfigured,
                "Git-flow is already initialized in this repository.",
            )));
        }
        Status::Invalid | Status::Unconfigured => {}
    }
    let stored = StoredConfiguration::read(runner, &input.context.cwd).await?;
    if before.status == Status::Invalid && !stored.is_repairable() {
        return Ok(Err(Refusal::new(Reason::InvalidConfig, REPAIR_MESSAGE)));
    }
    if let Some(refusal) = common_refusal(before) {
        return Ok(Err(refusal));
    }
    if let Some(problem) = validate_configuration(runner, &input.context.cwd, config).await? {
        return Ok(Err(Refusal::new(Reason::InvalidConfig, problem)));
    }
    let values = stored.compare(config);
    for (key, current, wanted) in values {
        if let Some(current) = current.filter(|current| *current != wanted) {
            let current = if current.is_empty() {
                "an empty value".to_owned()
            } else {
                format!("'{}'", current.replace(char::is_control, "?"))
            };
            return Ok(Err(Refusal::new(
                Reason::InvalidConfig,
                format!("{REPAIR_MESSAGE} The key '{key}' is already set to {current}."),
            )));
        }
    }
    let Some(production) = find_branch(before, &config.production_branch) else {
        return Ok(Err(Refusal::new(
            Reason::MissingBase,
            format!("The production branch '{}' does not exist.", config.production_branch),
        )));
    };
    let develop_exists = find_branch(before, &config.develop_branch).is_some();
    if !develop_exists {
        let args = git_args![
            "branch",
            "--no-track",
            "--",
            config.develop_branch.as_str(),
            production.target.as_str()
        ];
        let result = run_git(runner, input, args, None).await?;
        progress.record(&result);
        progress.created_branch = Some(format!("{BRANCH_NAMESPACE}{}", config.develop_branch));
    }
    for (key, current, wanted) in values {
        if current.is_none() {
            let result = run_git(runner, input, git_args!["config", "--local", key, wanted], None).await?;
            progress.record(&result);
        }
    }
    Ok(Ok(if develop_exists {
        format!(
            "Git-flow is configured for '{}' and '{}'.",
            config.production_branch, config.develop_branch
        )
    } else {
        format!("Git-flow is initialized and created '{}'.", config.develop_branch)
    }))
}

async fn start_topic(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    before: &RepositoryGitFlowContext,
    topic: RepositoryGitFlowType,
    name: &str,
    progress: &mut Progress,
) -> Result<Outcome<String>> {
    let config = match ready_configuration(before, "Initialize Git-flow before starting a topic.") {
        Ok(config) => config,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let definition = flow_definition(topic, config);
    let topic_name = topic_text(topic);
    let Some(base) = find_branch(before, definition.base_branch) else {
        return Ok(Err(Refusal::new(
            Reason::MissingBase,
            format!(
                "The {topic_name} base branch '{}' does not exist.",
                definition.base_branch
            ),
        )));
    };
    if topic == RepositoryGitFlowType::Hotfix
        // Not `before.branches`, which leaves out topics that cannot be listed.
        && before.local_branches.iter().any(|branch| {
            topic_of(&branch.name, config).is_some_and(|(active, _)| active.topic == RepositoryGitFlowType::Hotfix)
        })
    {
        return Ok(Err(Refusal::new(
            Reason::ActiveHotfix,
            "Finish the existing hotfix before starting another hotfix.",
        )));
    }
    let cwd = input.context.cwd.as_path();
    let branch = format!("{}{name}", definition.prefix);
    // The prefix can turn a leading dash into an ordinary character, but then the topic could not
    // be listed under its own name afterwards.
    if !is_reference_name(name) || !is_accepted(runner, cwd, "heads", &branch).await? {
        return Ok(Err(Refusal::new(Reason::InvalidName, refused_branch_name(&branch))));
    }
    let full_name = format!("{BRANCH_NAMESPACE}{branch}");
    if reference_exists(runner, cwd, &full_name).await? {
        return Ok(Err(Refusal::new(
            Reason::BranchExists,
            format!("The branch '{branch}' already exists."),
        )));
    }
    refuse_ignored(runner, input, Incoming::Files(&base.target), "the checkout").await?;
    let args = git_args![
        "checkout",
        KEEP_IGNORED,
        "-b",
        branch.as_str(),
        base.target.as_str(),
        "--"
    ];
    match run_git(runner, input, args, None).await {
        Ok(result) => progress.record(&result),
        Err(error) => {
            // The branch did not exist, so HEAD on it proves that Git created and checked it out.
            if !recover(runner, input, &error, |context| {
                is_on_branch(context, &branch, &base.target)
            })
            .await
            {
                return Err(error);
            }
            progress.record_failure(&error);
            progress.hook_failed = true;
        }
    }
    progress.created_branch = Some(full_name);
    Ok(Ok(progress.message(format!("Started {topic_name} '{name}'."))))
}

/// Every refusal of a finish, and the plan when there is none. Changes nothing.
async fn plan_finish(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    before: &RepositoryGitFlowContext,
    finish: &Finish<'_>,
) -> Result<Outcome<GitFlowJournal>> {
    let config = match ready_configuration(before, "Initialize Git-flow before finishing a topic.") {
        Ok(config) => config,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let topic_name = topic_text(finish.topic);
    let source_branch = format!("{}{}", flow_definition(finish.topic, config).prefix, finish.name);
    let source_full_name = format!("{BRANCH_NAMESPACE}{source_branch}");
    let Some(source) = before
        .branches
        .iter()
        .find(|branch| branch.kind == finish.topic && branch.full_name == source_full_name)
    else {
        return Ok(Err(Refusal::new(
            Reason::BranchNotFound,
            format!("The {topic_name} branch '{source_branch}' no longer exists."),
        )));
    };
    if !source.is_head {
        return Ok(Err(Refusal::new(
            Reason::NotCurrent,
            format!("Check out '{source_branch}' before finishing it."),
        )));
    }
    let (Some(production), Some(develop)) = (
        find_branch(before, &config.production_branch),
        find_branch(before, &config.develop_branch),
    ) else {
        return Ok(Err(Refusal::new(
            Reason::MissingBase,
            "Both the production and develop branches must exist before finishing a Git-flow topic.",
        )));
    };

    let is_feature = finish.topic == RepositoryGitFlowType::Feature;
    let tag = (!is_feature).then(|| format!("{}{}", config.tag_prefix.as_deref().unwrap_or_default(), finish.name));
    let targets = if is_feature {
        vec![develop]
    } else if finish.merge_into_develop {
        vec![production, develop]
    } else {
        vec![production]
    };
    // A branch another worktree has checked out cannot be checked out here. Finding that out at the
    // second merge would leave the finish half done.
    let worktree_path = input.context.worktree_path.to_string_lossy();
    for target in &targets {
        if let Some(path) = target.worktree_path.as_ref().filter(|path| **path != *worktree_path) {
            return Ok(Err(Refusal::new(
                Reason::Other,
                format!(
                    "The destination '{}' is checked out at {path}. Finish from a worktree where the destination is available.",
                    target.name
                ),
            )));
        }
    }
    if !has_committer(runner, input).await? {
        return Ok(Err(Refusal::new(
            Reason::Identity,
            "Configure your Git identity before finishing this topic.",
        )));
    }
    if let Some(tag) = &tag {
        let cwd = input.context.cwd.as_path();
        if !is_accepted(runner, cwd, "tags", tag).await? {
            return Ok(Err(Refusal::new(
                Reason::InvalidName,
                format!("Git does not accept '{tag}' as a tag name."),
            )));
        }
        if reference_exists(runner, cwd, &format!("refs/tags/{tag}")).await? {
            return Ok(Err(Refusal::new(
                Reason::TagExists,
                format!("The tag '{tag}' already exists."),
            )));
        }
    }

    let tag_message = match trim(finish.tag_message) {
        "" => format!("{topic_name} {}", source.name),
        message => message.to_owned(),
    };
    Ok(Ok(GitFlowJournal {
        config: config.clone(),
        source: source.clone(),
        no_fast_forward: finish.no_fast_forward,
        keep_branch: finish.keep_branch,
        tag_message,
        tag,
        targets: targets
            .iter()
            .map(|target| GitFlowJournalTarget {
                branch: target.name.clone(),
                before: target.target.clone(),
                result: None,
            })
            .collect(),
        next: 0,
        tagged: false,
    }))
}

/// Runs the steps of a finish that are not done yet, from whatever state the last attempt left.
/// The journal advances only after a step's result was read back from the repository.
async fn resume_finish(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    mut journal: GitFlowJournal,
    progress: &mut Progress,
) -> Result<String> {
    let git_dir = input.context.git_dir.as_path();
    let mut context = read_git_flow_context(runner, &input.context).await?;
    if context.config.as_ref() != Some(&journal.config) {
        return Err(request_error(
            "Git-flow configuration changed. Stop this finish and review the branches.",
        ));
    }
    match find_source(&context, &journal) {
        Some(source) if source.target != journal.source.target => {
            return Err(if usize::from(journal.next) < journal.targets.len() {
                request_error("The topic changed during this finish. Stop and review it before starting again.")
            } else {
                moved_topic(runner, input, &journal, &source.target).await?
            });
        }
        None if usize::from(journal.next) < journal.targets.len() => {
            return Err(request_error(
                "The topic branch is missing. Stop this finish and review the retained results.",
            ));
        }
        _ => {}
    }
    let worktree_path = input.context.worktree_path.to_string_lossy();
    for (index, target) in journal.targets.iter().enumerate() {
        let actual = find_destination(&context, &target.branch)?;
        if target.result.as_ref().is_some_and(|result| actual.target != *result) {
            return Err(request_error(format!(
                "The completed destination '{}' changed. Stop and review the finish.",
                target.branch
            )));
        }
        if index >= usize::from(journal.next)
            && actual
                .worktree_path
                .as_ref()
                .is_some_and(|path| **path != *worktree_path)
        {
            return Err(request_error(format!(
                "The destination '{}' is checked out in another worktree.",
                target.branch
            )));
        }
    }

    while let Some(target) = journal.targets.get(usize::from(journal.next)).cloned() {
        context = read_git_flow_context(runner, &input.context).await?;
        if context.pending_operation.is_some() {
            continue_merge(runner, input, &context, &journal, &target, progress).await?;
            context = read_git_flow_context(runner, &input.context).await?;
        }
        if !context.clean {
            return Err(request_error(
                "Save or commit local changes before continuing Git-flow.",
            ));
        }
        let tip = &find_destination(&context, &target.branch)?.target;
        if *tip == target.before {
            checkout_branch(runner, input, &context, &target.branch, &target.before, progress).await?;
            merge_topic(runner, input, &journal, &target, progress).await?;
        } else if !is_planned_result(runner, input, &journal, &target, tip).await? {
            // A completed command can outlive the app. Accept only the exact fast-forward result or
            // a merge with the reviewed parents, including a conflict resolved through ordinary
            // Recovery.
            return Err(request_error(format!(
                "The destination '{}' changed outside this finish.",
                target.branch
            )));
        }
        context = read_git_flow_context(runner, &input.context).await?;
        let result = find_destination(&context, &target.branch)?.target.clone();
        if !contains_topic(runner, input, &journal, &result).await? {
            return Err(request_error(format!(
                "Git did not merge the topic into '{}'. Review the repository before continuing Git-flow.",
                target.branch
            )));
        }
        journal.targets[usize::from(journal.next)].result = Some(result);
        journal.next += 1;
        write_git_flow_journal(git_dir, &journal).await?;
        if journal.next == 1 {
            finish_tag(runner, input, &mut journal, progress).await?;
        }
    }
    // Repeated for a finish that was interrupted between the first merge and its tag.
    finish_tag(runner, input, &mut journal, progress).await?;

    context = read_git_flow_context(runner, &input.context).await?;
    if !context.clean || context.pending_operation.is_some() {
        return Err(request_error("Finish the pending Git operation before branch cleanup."));
    }
    let source_exists = match find_source(&context, &journal) {
        Some(source) if source.target != journal.source.target => {
            return Err(moved_topic(runner, input, &journal, &source.target).await?);
        }
        source => source.is_some(),
    };
    if let Some(target) = journal.targets.last() {
        let tip = target.result.as_ref().unwrap_or(&target.before);
        checkout_branch(runner, input, &context, &target.branch, tip, progress).await?;
    }
    if !journal.keep_branch {
        if source_exists {
            delete_topic_branch(runner, input, &journal, progress).await?;
        }
        // Also when an interrupted finish has deleted the branch already.
        forget_configuration(runner, &input.context.cwd, &reviewed_topic(&journal)).await;
    }
    clear_git_flow_journal(git_dir).await?;
    Ok(progress.message(format!(
        "Finished {} '{}'.",
        topic_text(journal.source.kind),
        journal.source.name
    )))
}

/// Commits the merge a conflict stopped, after checking that it is the one this finish started and
/// that nothing is left to resolve.
async fn continue_merge(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    context: &RepositoryGitFlowContext,
    journal: &GitFlowJournal,
    target: &GitFlowJournalTarget,
    progress: &mut Progress,
) -> Result<()> {
    if context.pending_operation != Some(RepositoryCommitPendingOperation::Merge)
        || !is_on_branch(context, &target.branch, &target.before)
        || context.conflicted_count > 0
    {
        return Err(request_error(
            "Resolve the pending merge before continuing Git-flow. Recovery can abort the current merge.",
        ));
    }
    let merge_head = optional_output(
        runner,
        &input.context.cwd,
        git_args!["rev-parse", "--verify", "MERGE_HEAD"],
    )
    .await?;
    if merge_head.as_ref() != Some(&journal.source.target) {
        return Err(request_error("The pending merge belongs to another source."));
    }
    let args = git_args!["-c", "core.editor=:", "merge", "--continue"];
    run_merge(runner, input, journal, target, args, progress).await
}

async fn merge_topic(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    target: &GitFlowJournalTarget,
    progress: &mut Progress,
) -> Result<()> {
    refuse_ignored(runner, input, Incoming::Merge(&journal.source.target), "the merge").await?;
    // `--commit --no-squash` override `branch.<name>.mergeOptions`, with which Git would report
    // success without having moved the branch.
    let args = git_args![
        "merge",
        "--no-edit",
        if journal.no_fast_forward { "--no-ff" } else { "--ff" },
        "--commit",
        "--no-squash",
        "-m",
        format!("Merge branch '{}' into {}", source_branch(journal), target.branch),
        journal.source.target.as_str(),
    ];
    run_merge(runner, input, journal, target, args, progress).await
}

/// Runs a command that completes a merge. A failure after the destination already received exactly
/// the planned result (Git may fail to write the index once the commit exists) is not a failed step.
async fn run_merge(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    target: &GitFlowJournalTarget,
    args: Vec<String>,
    progress: &mut Progress,
) -> Result<()> {
    // A merge that Git refuses is taken back with a hard reset, which also replaces edits the user
    // was never shown.
    let kept = keep_hidden_edits(runner, &input.context.cwd, &input.context.git_dir, Threat::Merge)
        .await
        .map_err(as_request_error)?;
    let result = run_git(runner, input, args, None).await;
    let error = match kept.put_back(runner).await.explain(result) {
        Ok(result) => {
            progress.record(&result);
            return Ok(());
        }
        Err(error) => error,
    };
    if error.is_git_command() {
        if let Ok(context) = read_git_flow_context(runner, &input.context).await {
            if let Some(actual) = find_branch(&context, &target.branch) {
                if context.pending_operation.is_none()
                    && actual.target != target.before
                    && matches!(
                        is_planned_result(runner, input, journal, target, &actual.target).await,
                        Ok(true)
                    )
                {
                    progress.record_failure(&error);
                    return Ok(());
                }
            }
        }
    }
    Err(error)
}

/// Whether `tip` is what merging the topic into the destination as reviewed produces: the topic
/// itself, or a merge of exactly the two reviewed commits.
async fn is_planned_result(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    target: &GitFlowJournalTarget,
    tip: &str,
) -> Result<bool> {
    let source = &journal.source.target;
    if tip == source {
        return Ok(true);
    }
    let args = git_args!["rev-list", "--parents", "-1", tip];
    let listed = optional_output(runner, &input.context.cwd, args)
        .await?
        .unwrap_or_default();
    let parents: Vec<&str> = listed.split(' ').skip(1).collect();
    Ok(parents == [target.before.as_str(), source.as_str()])
}

/// Whether `commit` contains the topic. True after every kind of merge, also one that had nothing
/// to do, and with commits a hook added on top.
async fn contains_topic(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    commit: &str,
) -> Result<bool> {
    let args = git_args!["merge-base", "--is-ancestor", journal.source.target.as_str(), commit];
    succeeds(runner, &input.context.cwd, args).await
}

/// Tags the first destination's result, or accepts the tag an earlier attempt created there. A tag
/// that was created and is gone was deleted on purpose: it stays deleted.
async fn finish_tag(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &mut GitFlowJournal,
    progress: &mut Progress,
) -> Result<()> {
    let Some(tag) = journal.tag.clone() else {
        return Ok(());
    };
    let Some(target) = journal.targets.first().and_then(|target| target.result.clone()) else {
        return Ok(());
    };
    let full_name = format!("refs/tags/{tag}");
    match is_planned_tag(runner, input, &full_name, &target).await? {
        Some(true) => {}
        Some(false) => {
            return Err(request_error(
                "The version tag changed during the finish. Review it before continuing.",
            ));
        }
        None if journal.tagged => {
            progress.tag = None;
            progress.deleted_tag = Some(tag);
            return Ok(());
        }
        None => {
            let args = git_args![
                "tag",
                "--annotate",
                "--cleanup=whitespace",
                "--file=-",
                tag,
                target.as_str()
            ];
            match run_git(runner, input, args, Some(format!("{}\n", journal.tag_message))).await {
                Ok(result) => progress.record(&result),
                Err(error) => {
                    let created = error.is_git_command()
                        && matches!(is_planned_tag(runner, input, &full_name, &target).await, Ok(Some(true)));
                    if !created {
                        return Err(error);
                    }
                    progress.record_failure(&error);
                }
            }
        }
    }
    progress.tag = Some(full_name);
    journal.tagged = true;
    write_git_flow_journal(&input.context.git_dir, journal).await
}

/// Whether the tag is an annotated one on `target`; `None` when there is no such tag.
async fn is_planned_tag(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    full_name: &str,
    target: &str,
) -> Result<Option<bool>> {
    let cwd = input.context.cwd.as_path();
    if !reference_exists(runner, cwd, full_name).await? {
        return Ok(None);
    }
    let commit = git_args!["rev-parse", "--verify", format!("{full_name}^{{commit}}")];
    let actual = optional_output(runner, cwd, commit).await?;
    let kind = optional_output(runner, cwd, git_args!["cat-file", "-t", full_name]).await?;
    Ok(Some(
        actual.as_deref() == Some(target) && kind.as_deref() == Some("tag"),
    ))
}

/// Refuses a step that would replace files Git ignores.
async fn refuse_ignored(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    incoming: Incoming<'_>,
    what: &str,
) -> Result<()> {
    match refuse_overwriting_ignored(runner, &input.context.cwd, incoming, what).await {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(request_error(refusal)),
        Err(error) => Err(as_request_error(error)),
    }
}

/// Checks out a destination at the commit it is known to have. Git runs `post-checkout` after HEAD,
/// the index and the files are in place and returns the hook's status as its own; taking that for a
/// failed checkout would stop the finish at the same point every time it is continued.
async fn checkout_branch(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    before: &RepositoryGitFlowContext,
    branch: &str,
    commit: &str,
    progress: &mut Progress,
) -> Result<()> {
    refuse_ignored(runner, input, Incoming::Files(commit), "the checkout").await?;
    let args = git_args!["checkout", KEEP_IGNORED, "--no-guess", branch, "--"];
    match run_git(runner, input, args, None).await {
        Ok(result) => progress.record(&result),
        Err(error) => {
            if !recover(runner, input, &error, |context| is_on_branch(context, branch, commit)).await {
                return Err(error);
            }
            progress.record_failure(&error);
            // Where HEAD was there before, the failure may have had another cause. The state is the
            // required one either way.
            progress.hook_failed |= !is_on_branch(before, branch, commit);
        }
    }
    Ok(())
}

/// Deletes the topic once it is certain that this loses nothing: every destination contains the
/// commit this finish merged, and the branch still points at it.
///
/// `git branch --delete` alone compares with the branch's upstream instead, and refuses a topic that
/// was pushed before its last commits. With `--force` it would also delete a commit that another
/// program adds at the last moment. The module `branch_deletion` says what is done instead. The upstream
/// itself is not touched.
async fn delete_topic_branch(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    progress: &mut Progress,
) -> Result<()> {
    for target in &journal.targets {
        let destination = format!("{BRANCH_NAMESPACE}{}", target.branch);
        if !contains_topic(runner, input, journal, &destination).await? {
            return Err(request_error(format!(
                "The destination '{}' no longer contains the topic. Its branch has been retained.",
                target.branch
            )));
        }
    }
    let topic = reviewed_topic(journal);
    let GitFlowContextInput { cwd, git_dir, .. } = &input.context;
    if let Some(used) = branch_in_use(runner, cwd, git_dir, &topic).await? {
        return Err(request_error(format!("{used} The topic branch has been retained.")));
    }
    let (args, commands) = deletion_command(&topic);
    match run_git(runner, input, args, Some(commands)).await {
        Ok(_) => progress.output.push(deletion_output(&topic).trim_end().to_owned()),
        Err(error) if error.is_git_command() => {
            let args = git_args!["rev-parse", "--verify", "--quiet", journal.source.full_name.as_str()];
            match optional_output(runner, cwd, args).await? {
                None => progress.record_failure(&error),
                Some(tip) if tip != journal.source.target => {
                    return Err(moved_topic(runner, input, journal, &tip).await?);
                }
                Some(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }
    progress.deleted_branch = Some(journal.source.full_name.clone());
    Ok(())
}

fn reviewed_topic(journal: &GitFlowJournal) -> [ReviewedBranch<'_>; 1] {
    [ReviewedBranch {
        full_name: &journal.source.full_name,
        commit: &journal.source.target,
    }]
}

/// Why a topic that no longer points at the merged commit is kept.
async fn moved_topic(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    journal: &GitFlowJournal,
    tip: &str,
) -> Result<Error> {
    let args = git_args!["merge-base", "--is-ancestor", tip, journal.source.target.as_str()];
    Ok(if succeeds(runner, &input.context.cwd, args).await? {
        request_error("The topic changed before branch cleanup. Its branch has been retained.")
    } else {
        request_error(format!(
            "The branch '{}' has new commits that this finish did not merge. It has been retained. Stop this finish to keep working on it.",
            source_branch(journal)
        ))
    })
}

/// Whether a command that exited with a failure has nevertheless left the state it was run for.
/// A cancelled or timed-out command never counts as completed.
async fn recover(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    error: &Error,
    completed: impl Fn(&RepositoryGitFlowContext) -> bool,
) -> bool {
    error.is_git_command()
        && read_git_flow_context(runner, &input.context)
            .await
            .is_ok_and(|context| completed(&context))
}

/// Runs one command of the action. Merges and tags take their message from the arguments or from
/// standard input, and any editor Git would still start is replaced by a command that does nothing.
async fn run_git(
    runner: &dyn GitRun,
    input: &GitFlowActionInput,
    args: Vec<String>,
    stdin: Option<String>,
) -> Result<CommandResult> {
    if let Some(on_command) = &input.on_command {
        on_command(&args);
    }
    let mut options = RunOptions::new(&input.context.cwd)
        .timeout_ms(WRITE_TIMEOUT_MS)
        .max_output_bytes(WRITE_OUTPUT_LIMIT)
        .cancel(input.cancel.clone())
        .env("GIT_EDITOR", ":")
        .env("GIT_SEQUENCE_EDITOR", ":");
    if let Some(stdin) = stdin {
        options = options.stdin(stdin);
    }
    runner.run(&args, options).await
}

/// `git var` fails when no committer identity can be determined.
async fn has_committer(runner: &dyn GitRun, input: &GitFlowActionInput) -> Result<bool> {
    match run_git(runner, input, git_args!["var", "GIT_COMMITTER_IDENT"], None).await {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

async fn validate_configuration(
    runner: &dyn GitRun,
    cwd: &Path,
    config: &RepositoryGitFlowConfig,
) -> Result<Option<String>> {
    if config.production_branch == config.develop_branch {
        return Ok(Some(SAME_BASE_MESSAGE.to_owned()));
    }
    if !has_distinct_prefixes(config) {
        return Ok(Some(SAME_PREFIX_MESSAGE.to_owned()));
    }
    for branch in [&config.production_branch, &config.develop_branch] {
        if !is_accepted(runner, cwd, "heads", branch).await? {
            return Ok(Some(refused_branch_name(branch)));
        }
    }
    for prefix in [&config.feature_prefix, &config.release_prefix, &config.hotfix_prefix] {
        if !is_accepted(runner, cwd, "heads", &format!("{prefix}sample")).await? {
            return Ok(Some(format!("Git does not accept the Git-flow prefix '{prefix}'.")));
        }
    }
    let tag = format!("{}sample", config.tag_prefix.as_deref().unwrap_or_default());
    if !is_accepted(runner, cwd, "tags", &tag).await? {
        return Ok(Some("Git does not accept that version tag prefix.".to_owned()));
    }
    Ok(None)
}

fn refused_branch_name(name: &str) -> String {
    format!("Git does not accept '{name}' as a branch name.")
}

/// Whether a branch or tag may have this name. Git's own rules decide, except for what they allow
/// and this application cannot use: a name that starts with a dash would be read as an option by
/// the commands that take a short name, and one the contract does not carry could not be listed.
async fn is_accepted(runner: &dyn GitRun, cwd: &Path, namespace: &str, name: &str) -> Result<bool> {
    if !is_reference_name(name) {
        return Ok(false);
    }
    let options = check_options(cwd);
    match runner
        .run(
            &git_args!["check-ref-format", format!("refs/{namespace}/{name}")],
            options,
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(error) if error.is_git_command() => Ok(false),
        Err(error) => Err(error),
    }
}

async fn reference_exists(runner: &dyn GitRun, cwd: &Path, full_name: &str) -> Result<bool> {
    succeeds(runner, cwd, git_args!["show-ref", "--verify", "--quiet", full_name]).await
}

/// Runs a check that answers with status 0 or 1. Any other status is an error.
async fn succeeds(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<bool> {
    match runner.run(&args, check_options(cwd)).await {
        Ok(_) => Ok(true),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn check_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(CHECK_OUTPUT_LIMIT)
}

/// The configuration a topic action works with, or why there is none, or why nothing may run now.
fn ready_configuration<'a>(
    before: &'a RepositoryGitFlowContext,
    unconfigured: &str,
) -> Outcome<&'a RepositoryGitFlowConfig> {
    if before.status == Status::Unconfigured {
        return Err(Refusal::new(Reason::Unconfigured, unconfigured));
    }
    let Some(config) = &before.config else {
        let problem = before.capabilities.start_reason.as_ref().unwrap_or(&before.message);
        return Err(Refusal::new(Reason::InvalidConfig, problem.as_str()));
    };
    common_refusal(before).map_or(Ok(config), Err)
}

fn common_refusal(context: &RepositoryGitFlowContext) -> Option<Refusal> {
    common_block(&context.head, context.clean, context.pending_operation)
        .map(|block| Refusal::new(block.reason, block.message))
}

fn topic_text(topic: RepositoryGitFlowType) -> &'static str {
    match topic {
        RepositoryGitFlowType::Feature => "feature",
        RepositoryGitFlowType::Release => "release",
        RepositoryGitFlowType::Hotfix => "hotfix",
    }
}

fn is_on_branch(context: &RepositoryGitFlowContext, branch: &str, commit: &str) -> bool {
    context.head.state == HeadState::Branch
        && context.head.name.as_deref() == Some(branch)
        && context.head.commit.as_deref() == Some(commit)
}

fn find_branch<'a>(context: &'a RepositoryGitFlowContext, name: &str) -> Option<&'a RepositoryGitFlowLocalBranch> {
    context.local_branches.iter().find(|branch| branch.name == name)
}

fn find_destination<'a>(context: &'a RepositoryGitFlowContext, name: &str) -> Result<&'a RepositoryGitFlowLocalBranch> {
    find_branch(context, name).ok_or_else(|| request_error(format!("The destination '{name}' is missing.")))
}

fn source_branch(journal: &GitFlowJournal) -> &str {
    let full_name = &journal.source.full_name;
    full_name.strip_prefix(BRANCH_NAMESPACE).unwrap_or(full_name)
}

fn find_source<'a>(
    context: &'a RepositoryGitFlowContext,
    journal: &GitFlowJournal,
) -> Option<&'a RepositoryGitFlowLocalBranch> {
    find_branch(context, source_branch(journal))
}

fn request_error(message: impl Into<String>) -> Error {
    GitFlowRequestError(message.into()).into()
}

/// Reports a refusal in its own words.
fn as_request_error(error: Error) -> Error {
    match error.as_expected() {
        Some(expected) => request_error(expected.message.clone()),
        None => error,
    }
}

fn applied(
    input: &GitFlowActionInput,
    context: RepositoryGitFlowContext,
    message: &str,
    progress: Progress,
) -> Result<RepositoryGitFlowActionResult> {
    conforming(RepositoryGitFlowActionResult::Applied {
        repository_id: input.context.repository_id.clone(),
        kind: input.action.kind(),
        message: truncate_utf16(message, MESSAGE_LIMIT).to_owned(),
        output: output_text(progress.output),
        context,
        created_branch: progress.created_branch,
        deleted_branch: progress.deleted_branch,
        tag: progress.tag,
    })
}

fn blocked(
    input: &GitFlowActionInput,
    context: RepositoryGitFlowContext,
    refusal: Refusal,
    mut progress: Progress,
    output: Option<String>,
) -> Result<RepositoryGitFlowActionResult> {
    progress.output.extend(output);
    conforming(RepositoryGitFlowActionResult::Blocked {
        repository_id: input.context.repository_id.clone(),
        kind: input.action.kind(),
        reason: refusal.reason,
        message: truncate_utf16(&refusal.message, MESSAGE_LIMIT).to_owned(),
        output: output_text(progress.output),
        context,
        paths: Vec::new(),
        created_branch: progress.created_branch,
        deleted_branch: progress.deleted_branch,
        tag: progress.tag,
    })
}

/// Refuses a result the renderer's schema would reject, here where the cause is known. The context
/// inside it was checked when it was read.
fn conforming(result: RepositoryGitFlowActionResult) -> Result<RepositoryGitFlowActionResult> {
    let (RepositoryGitFlowActionResult::Applied {
        created_branch,
        deleted_branch,
        tag,
        ..
    }
    | RepositoryGitFlowActionResult::Blocked {
        created_branch,
        deleted_branch,
        tag,
        ..
    }) = &result;
    let named = [created_branch, deleted_branch, tag]
        .into_iter()
        .flatten()
        .all(|name| contract_len(name) <= FULL_NAME_LIMIT);
    if named && !result.message().is_empty() {
        Ok(result)
    } else {
        Err(Error::internal("A Git-flow action result is outside the IPC contract."))
    }
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

fn classify_failure(output: &str) -> Refusal {
    static CONFLICT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)CONFLICT|automatic merge failed|fix conflicts"));
    static IDENTITY: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)please tell me who you are|unable to auto-detect email|empty ident name"));
    static DIRTY: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)would be overwritten|local changes|would overwrite"));
    static EXISTS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)already exists"));
    if CONFLICT.is_match(output) {
        return Refusal::new(
            Reason::Conflict,
            "Git-flow stopped with conflicts. Resolve and continue or abort from Recovery.",
        );
    }
    if IDENTITY.is_match(output) {
        return Refusal::new(
            Reason::Identity,
            "Git needs a configured author identity before it can finish this Git-flow action.",
        );
    }
    if DIRTY.is_match(output) {
        return Refusal::new(
            Reason::Dirty,
            "Git-flow could not switch branches because local changes would be overwritten.",
        );
    }
    if EXISTS.is_match(output) {
        return Refusal::new(Reason::BranchExists, "The requested Git-flow reference already exists.");
    }
    Refusal::new(
        Reason::Other,
        "Git could not complete the Git-flow action. Its output is shown below.",
    )
}

/// The output of every step, one after the other, cut at the front to what the contract carries.
fn output_text(parts: Vec<String>) -> String {
    let value = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if utf16_len(&value) > DISPLAYED_OUTPUT_LIMIT {
        format!("…\n{}", tail_utf16(&value, DISPLAYED_OUTPUT_LIMIT - 2))
    } else {
        value
    }
}

fn failure_output(error: &Error) -> String {
    error
        .git_command()
        .map(|command| display_output(&command.stdout_text(), &command.stderr))
        .unwrap_or_default()
}

fn display_output(stdout: &str, stderr: &str) -> String {
    let separator = if stdout.is_empty() || stderr.is_empty() {
        ""
    } else {
        "\n"
    };
    format!("{stdout}{separator}{stderr}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_keeps_its_end_within_the_contract() {
        assert_eq!(output_text(vec!["one".into(), String::new(), "two".into()]), "one\ntwo");
        let exact = "a".repeat(DISPLAYED_OUTPUT_LIMIT);
        assert_eq!(output_text(vec![exact.clone()]), exact);
        let cut = output_text(vec![exact, "end".into()]);
        assert!(cut.starts_with("…\naaa") && cut.ends_with("\nend"));
        assert_eq!(utf16_len(&cut), DISPLAYED_OUTPUT_LIMIT);
        assert_eq!(display_output("a", "b"), "a\nb");
        assert_eq!(display_output("", "b"), "b");
        assert_eq!(display_output("a", ""), "a");
    }

    #[test]
    fn classifies_what_git_reports() {
        for (output, reason) in [
            ("CONFLICT (content): Merge conflict in a", Reason::Conflict),
            ("Automatic merge failed; fix conflicts", Reason::Conflict),
            ("*** Please tell me who you are.", Reason::Identity),
            ("fatal: empty ident name (for <>) not allowed", Reason::Identity),
            (
                "error: Your local changes to the following files would be overwritten",
                Reason::Dirty,
            ),
            ("fatal: a branch named 'x' already exists", Reason::BranchExists),
            ("fatal: something else", Reason::Other),
        ] {
            assert_eq!(classify_failure(output).reason, reason, "{output}");
        }
    }
}
