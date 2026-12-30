//! Reads the Git-flow configuration, the topics and the saved finish, and derives what can be done
//! next and the compare-and-swap token.

use std::path::Path;

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    GitFlowContextInput, RepositoryGitFlowBranch, RepositoryGitFlowCapabilities, RepositoryGitFlowConfig,
    RepositoryGitFlowContext, RepositoryGitFlowFailureReason as Reason, RepositoryGitFlowLocalBranch,
    RepositoryGitFlowPendingFinish, RepositoryGitFlowStatus as Status, RepositoryGitFlowStoredConfig,
    RepositoryGitFlowType, BRANCH_NAMESPACE, FULL_NAME_LIMIT, MESSAGE_LIMIT, READ_TIMEOUT_MS,
};
use crate::dto::{HeadState, RepositoryHead};
use crate::git::{GitRun, RunOptions};
use crate::ipc::validate::{
    is_ecmascript_whitespace, is_object_id, is_reference_name, is_repository_id, is_repository_path,
};
use crate::repositories::gitflow_journal::{
    is_git_flow_prefix, read_git_flow_journal, GitFlowJournal, GitFlowJournalTarget,
};
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::repositories::reference::{
    read_reference_context, ReferenceContextInput, ReferencePurpose, RepositoryBranch, RepositoryReferenceContext,
};
use crate::text::{contract_len, truncate_utf16, utf16_len};
use crate::{git_args, Error, Result};

const READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const LOCAL_BRANCH_LIMIT: usize = 10_000;
/// The most topics the contract carries.
const TOPIC_LIMIT: usize = 1_000;

const PRODUCTION_KEY: &str = "gitflow.branch.master";
const DEVELOP_KEY: &str = "gitflow.branch.develop";
const FEATURE_KEY: &str = "gitflow.prefix.feature";
const RELEASE_KEY: &str = "gitflow.prefix.release";
const HOTFIX_KEY: &str = "gitflow.prefix.hotfix";
const TAG_KEY: &str = "gitflow.prefix.versiontag";

pub(super) const SAVED_FINISH_MESSAGE: &str = "Continue or stop the saved Git-flow finish first.";
pub(super) const SAME_BASE_MESSAGE: &str = "Production and develop must be different branches.";
pub(super) const SAME_PREFIX_MESSAGE: &str = "Feature, release, and hotfix prefixes must be different.";

struct ConfigRead {
    status: Status,
    config: Option<RepositoryGitFlowConfig>,
    message: &'static str,
    /// The values that are there when others are missing and initializing again can add them.
    repairable: Option<StoredConfiguration>,
}

/// The six values as they are stored. An absent key is `None`; a key that is present without a
/// value is an empty string, which only the tag prefix may be.
pub(super) struct StoredConfiguration {
    production: Option<String>,
    develop: Option<String>,
    feature: Option<String>,
    release: Option<String>,
    hotfix: Option<String>,
    tag: Option<String>,
}

impl StoredConfiguration {
    pub(super) async fn read(runner: &dyn GitRun, cwd: &Path) -> Result<Self> {
        let read = |key: &'static str| output_if_found(runner, cwd, git_args!["config", "--local", "--get", key]);
        let (production, develop, feature, release, hotfix, tag) = tokio::try_join!(
            read(PRODUCTION_KEY),
            read(DEVELOP_KEY),
            read(FEATURE_KEY),
            read(RELEASE_KEY),
            read(HOTFIX_KEY),
            read(TAG_KEY),
        )?;
        Ok(Self {
            production,
            develop,
            feature,
            release,
            hotfix,
            tag,
        })
    }

    fn into_stored(self) -> RepositoryGitFlowStoredConfig {
        RepositoryGitFlowStoredConfig {
            production_branch: self.production,
            develop_branch: self.develop,
            feature_prefix: self.feature,
            release_prefix: self.release,
            hotfix_prefix: self.hotfix,
            tag_prefix: self.tag,
        }
    }

    fn required(&self) -> [&Option<String>; 5] {
        [
            &self.production,
            &self.develop,
            &self.feature,
            &self.release,
            &self.hotfix,
        ]
    }

    fn is_empty(&self) -> bool {
        self.required()
            .into_iter()
            .chain([&self.tag])
            .all(|value| value.as_deref().unwrap_or_default().is_empty())
    }

    /// Whether adding the missing keys can complete the configuration: some are absent, and those
    /// present could stay as they are.
    pub(super) fn is_repairable(&self) -> bool {
        let usable = |value: &Option<String>, accepts: fn(&str) -> bool| value.as_deref().is_none_or(accepts);
        let distinct =
            |left: &Option<String>, right: &Option<String>| left.is_none() || right.is_none() || left != right;
        self.required().into_iter().any(Option::is_none)
            && [&self.production, &self.develop]
                .into_iter()
                .all(|branch| usable(branch, is_reference_name))
            && [&self.feature, &self.release, &self.hotfix]
                .into_iter()
                .all(|prefix| usable(prefix, is_git_flow_prefix))
            && self
                .tag
                .as_deref()
                .is_none_or(|prefix| contract_len(prefix) <= 128 && is_reference_name(&format!("{prefix}sample")))
            && distinct(&self.production, &self.develop)
            && distinct(&self.feature, &self.release)
            && distinct(&self.feature, &self.hotfix)
            && distinct(&self.release, &self.hotfix)
    }

    /// Each key with its stored value and the value `config` has for it, in the order they are
    /// written. The optional tag prefix comes first: with the five others present the
    /// configuration counts as complete, and an interruption must not lose the prefix unnoticed.
    pub(super) fn compare<'a>(
        &'a self,
        config: &'a RepositoryGitFlowConfig,
    ) -> [(&'static str, Option<&'a str>, &'a str); 6] {
        [
            (
                TAG_KEY,
                self.tag.as_deref(),
                config.tag_prefix.as_deref().unwrap_or_default(),
            ),
            (PRODUCTION_KEY, self.production.as_deref(), &config.production_branch),
            (DEVELOP_KEY, self.develop.as_deref(), &config.develop_branch),
            (FEATURE_KEY, self.feature.as_deref(), &config.feature_prefix),
            (RELEASE_KEY, self.release.as_deref(), &config.release_prefix),
            (HOTFIX_KEY, self.hotfix.as_deref(), &config.hotfix_prefix),
        ]
    }
}

impl ConfigRead {
    fn invalid(message: &'static str) -> Self {
        Self {
            status: Status::Invalid,
            config: None,
            message,
            repairable: None,
        }
    }
}

/// One topic family: the prefix its branches share and the branch they start from.
pub(super) struct FlowDefinition<'a> {
    pub topic: RepositoryGitFlowType,
    pub prefix: &'a str,
    pub base_branch: &'a str,
}

/// A condition that stands in the way of every action that changes something.
pub(super) struct CommonBlock {
    pub reason: Reason,
    pub message: String,
}

/// Reads the native `gitflow.*` configuration, the topic branches it governs, and the finish that
/// is saved in this worktree.
///
/// A branch whose name the contract does not carry (a leading dash, more than 255 code
/// points) and the topics beyond the first 1,000 are left out, and `message` says so: one such
/// branch must not take Git-flow away from the rest of the repository. `Err` when Git fails and
/// when the saved finish cannot be read.
pub async fn read_git_flow_context(
    runner: &dyn GitRun,
    input: &GitFlowContextInput,
) -> Result<RepositoryGitFlowContext> {
    let cwd = input.cwd.as_path();
    let head = read_current_head(runner, cwd).await?;
    let reference_input = ReferenceContextInput {
        repository_id: input.repository_id.clone(),
        cwd: input.cwd.clone(),
        git_dir: input.git_dir.clone(),
        worktree_path: input.worktree_path.clone(),
        head: head.clone(),
    };
    // Nothing here uses tracking counts, merged branches or tag text.
    let (configuration, references) = tokio::try_join!(
        read_configuration(runner, cwd),
        read_reference_context(runner, &reference_input, ReferencePurpose::Checkout),
    )?;
    let local_branches: Vec<RepositoryGitFlowLocalBranch> = references
        .branches
        .iter()
        .filter(|branch| is_reference_name(&branch.name))
        .take(LOCAL_BRANCH_LIMIT)
        .map(|branch| RepositoryGitFlowLocalBranch {
            name: branch.name.clone(),
            target: branch.target.clone(),
            is_head: branch.is_head,
            worktree_path: branch.worktree_path.clone(),
        })
        .collect();
    let journal = read_git_flow_journal(&input.git_dir).await?;
    let topics = configuration
        .config
        .as_ref()
        .map(|config| flow_branches(&references.branches, config))
        .unwrap_or_default();
    let unlisted = references
        .branches
        .iter()
        .filter(|branch| !is_reference_name(&branch.name))
        .count();
    let omitted = omissions(unlisted + topics.unusable, topics.omitted);
    let message = match &omitted {
        Some(omitted) => format!("{} {omitted}", configuration.message),
        None => configuration.message.to_owned(),
    };
    let branches = topics.listed;
    let clean = !references.dirty && references.untracked_count == 0 && references.conflicted_count == 0;
    let mut capabilities = capabilities_for(
        &configuration,
        &references,
        &head,
        clean,
        &branches,
        topics.head_unusable,
    );
    if journal.is_some() {
        let reason = Some(SAVED_FINISH_MESSAGE.to_owned());
        capabilities = RepositoryGitFlowCapabilities {
            can_initialize: false,
            initialize_reason: reason.clone(),
            can_start: false,
            start_reason: reason.clone(),
            can_finish: false,
            finish_reason: reason,
        };
    }
    let snapshot = create_snapshot(
        &Token {
            status: configuration.status,
            config: configuration.config.as_ref(),
            head: &head,
            local_branches: &local_branches,
            branches: &branches,
            clean,
            untracked_count: references.untracked_count,
            conflicted_count: references.conflicted_count,
            pending_operation: references.pending_operation,
        },
        journal.as_ref(),
    )?;
    conforming(RepositoryGitFlowContext {
        repository_id: input.repository_id.clone(),
        status: configuration.status,
        configured: configuration.status == Status::Configured,
        config: configuration.config,
        stored: configuration.repairable.map(StoredConfiguration::into_stored),
        head,
        local_branches,
        branches,
        clean,
        untracked_count: references.untracked_count,
        conflicted_count: references.conflicted_count,
        pending_operation: references.pending_operation,
        capabilities,
        pending_finish: journal.as_ref().map(pending_finish),
        message,
        omitted,
        snapshot,
    })
}

fn pending_finish(journal: &GitFlowJournal) -> RepositoryGitFlowPendingFinish {
    RepositoryGitFlowPendingFinish {
        topic: journal.source.kind,
        name: journal.source.name.clone(),
        source_full_name: journal.source.full_name.clone(),
        step: match journal.targets.get(usize::from(journal.next)) {
            Some(target) => format!("Merge into {}", target.branch),
            None => "Tag and branch cleanup".to_owned(),
        },
    }
}

/// Refuses a context the renderer's schema would reject, here where the cause is known.
fn conforming(context: RepositoryGitFlowContext) -> Result<RepositoryGitFlowContext> {
    let short = |value: &str| contract_len(value) <= MESSAGE_LIMIT;
    let reason = |value: &Option<String>| value.as_deref().is_none_or(short);
    let acceptable = is_repository_id(&context.repository_id)
        && context.config.as_ref().is_none_or(RepositoryGitFlowConfig::is_valid)
        && context.head.commit.as_deref().is_none_or(is_object_id)
        && context.local_branches.iter().all(|branch| {
            is_reference_name(&branch.name)
                && is_object_id(&branch.target)
                && branch.worktree_path.as_deref().is_none_or(is_repository_path)
        })
        && context.branches.len() <= TOPIC_LIMIT
        && context.branches.iter().all(RepositoryGitFlowBranch::is_valid)
        && context.untracked_count <= 100_000
        && context.conflicted_count <= 100_000
        && reason(&context.capabilities.initialize_reason)
        && reason(&context.capabilities.start_reason)
        && reason(&context.capabilities.finish_reason)
        && context.pending_finish.as_ref().is_none_or(|finish| {
            is_reference_name(&finish.name)
                && contract_len(&finish.source_full_name) <= FULL_NAME_LIMIT
                && short(&finish.step)
        })
        && reason(&context.omitted)
        && short(&context.message);
    if acceptable {
        Ok(context)
    } else {
        Err(Error::internal("A Git-flow context is outside the IPC contract."))
    }
}

async fn read_configuration(runner: &dyn GitRun, cwd: &Path) -> Result<ConfigRead> {
    let stored = StoredConfiguration::read(runner, cwd).await?;
    if stored.is_empty() {
        return Ok(ConfigRead {
            status: Status::Unconfigured,
            config: None,
            message: "Git-flow is not initialized in this repository.",
            repairable: None,
        });
    }
    if stored
        .required()
        .into_iter()
        .any(|value| value.as_deref().unwrap_or_default().is_empty())
    {
        return Ok(if stored.is_repairable() {
            ConfigRead {
                repairable: Some(stored),
                ..ConfigRead::invalid(
                    "The gitflow.* configuration is incomplete. Initialize Git-flow again to complete it.",
                )
            }
        } else {
            ConfigRead::invalid("The gitflow.* configuration is incomplete.")
        });
    }
    let text = |value: Option<String>| value.unwrap_or_default();
    let config = RepositoryGitFlowConfig {
        production_branch: text(stored.production),
        develop_branch: text(stored.develop),
        feature_prefix: text(stored.feature),
        release_prefix: text(stored.release),
        hotfix_prefix: text(stored.hotfix),
        tag_prefix: Some(text(stored.tag)),
    };
    if !config.is_valid() {
        return Ok(ConfigRead::invalid("The gitflow.* configuration is invalid."));
    }
    if config.production_branch == config.develop_branch {
        return Ok(ConfigRead::invalid(SAME_BASE_MESSAGE));
    }
    if !has_distinct_prefixes(&config) {
        return Ok(ConfigRead::invalid(SAME_PREFIX_MESSAGE));
    }
    Ok(ConfigRead {
        status: Status::Configured,
        config: Some(config),
        message: "Git-flow is ready.",
        repairable: None,
    })
}

pub(super) fn has_distinct_prefixes(config: &RepositoryGitFlowConfig) -> bool {
    config.feature_prefix != config.release_prefix
        && config.feature_prefix != config.hotfix_prefix
        && config.release_prefix != config.hotfix_prefix
}

/// The trimmed output of a read, or `None` when it is empty or Git reports "not found" (status 1).
/// Any other failure is an error: a damaged configuration is not an absent one.
pub(super) async fn optional_output(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Option<String>> {
    let output = output_if_found(runner, cwd, args).await?;
    Ok(output.filter(|value| !value.is_empty()))
}

/// Like [`optional_output`], but tells an empty value from one that was not found.
async fn output_if_found(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Option<String>> {
    let options = RunOptions::new(cwd)
        .timeout_ms(READ_TIMEOUT_MS)
        .max_output_bytes(READ_OUTPUT_LIMIT);
    match runner.run(&args, options).await {
        Ok(result) => Ok(Some(trim(&result.text()).to_owned())),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// The branch is read unabbreviated: `symbolic-ref --short` prints `heads/develop` beside a tag
/// named `develop`, and a finish compares this name with its destinations.
async fn read_current_head(runner: &dyn GitRun, cwd: &Path) -> Result<RepositoryHead> {
    let branch = optional_output(runner, cwd, git_args!["symbolic-ref", "--quiet", "HEAD"])
        .await?
        .map(|name| name.strip_prefix(BRANCH_NAMESPACE).unwrap_or(&name).to_owned());
    let commit = optional_output(runner, cwd, git_args!["rev-parse", "--verify", "--quiet", "HEAD"]).await?;
    Ok(RepositoryHead::from_parts(
        branch,
        commit.filter(|commit| is_object_id(commit)),
    ))
}

fn flow_definitions(config: &RepositoryGitFlowConfig) -> [FlowDefinition<'_>; 3] {
    [
        flow_definition(RepositoryGitFlowType::Feature, config),
        flow_definition(RepositoryGitFlowType::Release, config),
        flow_definition(RepositoryGitFlowType::Hotfix, config),
    ]
}

pub(super) fn flow_definition(topic: RepositoryGitFlowType, config: &RepositoryGitFlowConfig) -> FlowDefinition<'_> {
    let (prefix, base_branch) = match topic {
        RepositoryGitFlowType::Feature => (&config.feature_prefix, &config.develop_branch),
        RepositoryGitFlowType::Release => (&config.release_prefix, &config.develop_branch),
        RepositoryGitFlowType::Hotfix => (&config.hotfix_prefix, &config.production_branch),
    };
    FlowDefinition {
        topic,
        prefix,
        base_branch,
    }
}

/// The topic family a branch belongs to, and its name in that family. Where one prefix contains
/// another (`topic/` and `topic/hot/`), the longer one decides.
pub(super) fn topic_of<'a, 'b>(
    branch: &'a str,
    config: &'b RepositoryGitFlowConfig,
) -> Option<(FlowDefinition<'b>, &'a str)> {
    let mut definitions = flow_definitions(config);
    definitions.sort_by_key(|definition| std::cmp::Reverse(utf16_len(definition.prefix)));
    definitions.into_iter().find_map(|definition| {
        let name = branch.strip_prefix(definition.prefix).filter(|name| !name.is_empty())?;
        Some((definition, name))
    })
}

#[derive(Default)]
struct Topics {
    listed: Vec<RepositoryGitFlowBranch>,
    /// Topics whose own name the contract does not carry, although their branch is listed.
    unusable: usize,
    /// Whether the current branch is one of those.
    head_unusable: bool,
    /// Topics beyond the contract's bound.
    omitted: usize,
}

/// The current topic is always listed, because it is the one that can be finished.
fn flow_branches(branches: &[RepositoryBranch], config: &RepositoryGitFlowConfig) -> Topics {
    let mut topics = Topics::default();
    for branch in branches.iter().filter(|branch| is_reference_name(&branch.name)) {
        let Some((definition, name)) = topic_of(&branch.name, config) else {
            continue;
        };
        if !is_reference_name(name) {
            topics.unusable += 1;
            topics.head_unusable |= branch.is_head;
            continue;
        }
        if topics.listed.len() == TOPIC_LIMIT {
            topics.omitted += 1;
            if !branch.is_head {
                continue;
            }
            topics.listed.pop();
        }
        topics.listed.push(RepositoryGitFlowBranch {
            kind: definition.topic,
            name: name.to_owned(),
            full_name: branch.full_name.clone(),
            base_branch: definition.base_branch.to_owned(),
            target: branch.target.clone(),
            is_head: branch.is_head,
        });
    }
    topics
}

/// What the context leaves out of its lists, as a sentence.
fn omissions(unusable: usize, omitted: usize) -> Option<String> {
    let mut parts = Vec::new();
    match unusable {
        0 => {}
        1 => parts.push("1 branch whose name cannot be used with Git-flow here".to_owned()),
        count => parts.push(format!(
            "{count} branches whose names cannot be used with Git-flow here"
        )),
    }
    if omitted > 0 {
        parts.push(format!("{omitted} more topics"));
    }
    (!parts.is_empty()).then(|| format!("Not shown: {}.", parts.join(", ")))
}

fn capabilities_for(
    configuration: &ConfigRead,
    references: &RepositoryReferenceContext,
    head: &RepositoryHead,
    clean: bool,
    branches: &[RepositoryGitFlowBranch],
    head_unusable: bool,
) -> RepositoryGitFlowCapabilities {
    let common = common_block(head, clean, references.pending_operation).map(|block| block.message);
    let find = |name: &str| references.branches.iter().find(|branch| branch.name == name);
    let config = configuration.config.as_ref();
    let bases_exist = config
        .is_some_and(|config| find(&config.production_branch).is_some() && find(&config.develop_branch).is_some());
    let current_topic = branches.iter().find(|branch| branch.is_head);
    let destination = config.zip(current_topic).and_then(|(config, topic)| {
        find(if topic.kind == RepositoryGitFlowType::Feature {
            &config.develop_branch
        } else {
            &config.production_branch
        })
    });
    let occupied = destination
        .filter(|branch| branch.worktree_path.is_some() && !branch.is_head)
        .map(|branch| format!("The destination '{}' is checked out in another worktree.", branch.name));
    let missing_base = || (!bases_exist).then(|| "Both Git-flow base branches must exist.".to_owned());
    let (initialize_reason, start_reason, finish_reason) = match configuration.status {
        Status::Configured => (
            Some("Git-flow is already initialized.".to_owned()),
            common.clone().or_else(missing_base),
            common.clone().or(occupied).or_else(missing_base).or_else(|| {
                current_topic.is_none().then(|| {
                    if head_unusable {
                        "The current topic's name cannot be used with Git-flow here. Rename its branch before finishing it."
                    } else {
                        "Check out a feature, release, or hotfix branch to finish it."
                    }
                    .to_owned()
                })
            }),
        ),
        Status::Invalid => {
            let reason = Some(configuration.message.to_owned());
            let initialize = common.clone().filter(|_| configuration.repairable.is_some()).or(reason.clone());
            (initialize, reason.clone(), reason)
        }
        Status::Unconfigured => (
            common.clone(),
            Some("Initialize Git-flow before starting a topic.".to_owned()),
            Some("Initialize Git-flow before finishing a topic.".to_owned()),
        ),
    };
    RepositoryGitFlowCapabilities {
        can_initialize: (configuration.status == Status::Unconfigured || configuration.repairable.is_some())
            && common.is_none(),
        initialize_reason,
        can_start: start_reason.is_none(),
        start_reason: start_reason.map(bounded),
        can_finish: finish_reason.is_none(),
        finish_reason: finish_reason.map(bounded),
    }
}

fn bounded(reason: String) -> String {
    truncate_utf16(&reason, MESSAGE_LIMIT).to_owned()
}

/// What stands in the way of initializing, starting and finishing alike.
pub(super) fn common_block(
    head: &RepositoryHead,
    clean: bool,
    pending_operation: Option<RepositoryCommitPendingOperation>,
) -> Option<CommonBlock> {
    if let Some(operation) = pending_operation {
        return Some(CommonBlock {
            reason: Reason::PendingOperation,
            message: format!(
                "Finish or abort the {} in progress before using Git-flow.",
                operation.as_str()
            ),
        });
    }
    if !clean {
        return Some(CommonBlock {
            reason: Reason::Dirty,
            message: "Save, commit, or stash local changes before using Git-flow.".to_owned(),
        });
    }
    if head.state != HeadState::Branch {
        return Some(CommonBlock {
            reason: Reason::Detached,
            message: "Check out a committed branch before using Git-flow.".to_owned(),
        });
    }
    if !head.name.as_deref().is_some_and(is_reference_name) {
        return Some(CommonBlock {
            reason: Reason::InvalidName,
            message: "The current branch's name cannot be used with Git-flow here. Check out another branch first."
                .to_owned(),
        });
    }
    None
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Token<'a> {
    status: Status,
    config: Option<&'a RepositoryGitFlowConfig>,
    head: &'a RepositoryHead,
    local_branches: &'a [RepositoryGitFlowLocalBranch],
    branches: &'a [RepositoryGitFlowBranch],
    clean: bool,
    untracked_count: u32,
    conflicted_count: u32,
    pending_operation: Option<RepositoryCommitPendingOperation>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JournalToken<'a> {
    version: u8,
    config: &'a RepositoryGitFlowConfig,
    source: &'a RepositoryGitFlowBranch,
    no_fast_forward: bool,
    keep_branch: bool,
    tag_message: &'a str,
    tag: Option<&'a str>,
    targets: &'a [GitFlowJournalTarget],
    next: u8,
    tagged: bool,
}

/// Hashes the state an action depends on together with the saved finish, so progress made by
/// another window invalidates a dialog as much as a moved branch does.
fn create_snapshot(state: &Token<'_>, journal: Option<&GitFlowJournal>) -> Result<String> {
    let journal = journal.map(|journal| JournalToken {
        version: 1,
        config: &journal.config,
        source: &journal.source,
        no_fast_forward: journal.no_fast_forward,
        keep_branch: journal.keep_branch,
        tag_message: &journal.tag_message,
        tag: journal.tag.as_deref(),
        targets: &journal.targets,
        next: journal.next,
        tagged: journal.tagged,
    });
    let state = hex::encode(Sha256::digest(serde_json::to_vec(state)?));
    let token = Sha256::new()
        .chain_update(state)
        .chain_update(serde_json::to_vec(&journal)?)
        .finalize();
    Ok(hex::encode(token))
}
