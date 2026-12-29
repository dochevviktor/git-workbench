//! The journal of a Git-flow finish in progress.
//!
//! Finishing a topic branch merges it into one or two branches, optionally tags the result and
//! deletes the topic. Any of those steps can stop on a conflict or be interrupted by a restart, so
//! the plan and its progress are written into the Git directory before the first step and after
//! every later one. The journal is what lets the finish be resumed, or stopped, without repeating
//! a merge that already happened.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::stash_application::journal_file::{
    read_regular_file, remove_if_present, temporary_sibling, write_new_private_file, LiteralOne,
};
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{is_object_id, is_reference_name};
use crate::text::contract_len;

/// The journal's name inside the Git directory of the worktree that runs the finish.
pub const GIT_FLOW_JOURNAL_FILE: &str = "git-workbench-gitflow-finish.json";

const JOURNAL_SIZE_LIMIT: u64 = 256 * 1024;

/// `repositoryGitFlowTypeSchema`: the three topic families of the native Git-flow implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryGitFlowType {
    Feature,
    Release,
    Hotfix,
}

/// `repositoryGitFlowConfigSchema`: the branch names and prefixes a repository's Git-flow uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowConfig {
    pub production_branch: String,
    pub develop_branch: String,
    /// Each prefix ends with `/` (`repositoryGitFlowPrefixSchema`).
    pub feature_prefix: String,
    pub release_prefix: String,
    pub hotfix_prefix: String,
    /// Prepended to a release or hotfix name to form its tag. Absent when none is configured.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub tag_prefix: Option<String>,
}

impl RepositoryGitFlowConfig {
    /// Whether the value satisfies every bound of `repositoryGitFlowConfigSchema`.
    pub fn is_valid(&self) -> bool {
        is_reference_name(&self.production_branch)
            && is_reference_name(&self.develop_branch)
            && is_git_flow_prefix(&self.feature_prefix)
            && is_git_flow_prefix(&self.release_prefix)
            && is_git_flow_prefix(&self.hotfix_prefix)
            && self
                .tag_prefix
                .as_deref()
                .is_none_or(|prefix| contract_len(prefix) <= 128)
    }
}

/// `repositoryGitFlowPrefixSchema`: 1 to 128 code points, ending with `/`, not starting with
/// `/` or `-`, and free of control characters.
pub fn is_git_flow_prefix(value: &str) -> bool {
    (1..=128).contains(&contract_len(value))
        && value.ends_with('/')
        && !value.starts_with('/')
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// `repositoryGitFlowBranchSchema`: one topic branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGitFlowBranch {
    #[serde(rename = "type")]
    pub kind: RepositoryGitFlowType,
    /// The topic's name without its prefix.
    pub name: String,
    /// `refs/heads/` and the branch name, at most 32,768 code points.
    pub full_name: String,
    /// The branch the topic was started from and is finished into.
    pub base_branch: String,
    /// The commit the branch points at.
    pub target: String,
    pub is_head: bool,
}

impl RepositoryGitFlowBranch {
    /// Whether the value satisfies every bound of `repositoryGitFlowBranchSchema`.
    pub fn is_valid(&self) -> bool {
        is_reference_name(&self.name)
            && self.full_name.starts_with("refs/heads/")
            && contract_len(&self.full_name) <= 32_768
            && is_reference_name(&self.base_branch)
            && is_object_id(&self.target)
    }
}

/// One branch the finish merges the topic into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitFlowJournalTarget {
    /// The short name of the destination branch.
    pub branch: String,
    /// The destination's commit when the finish started.
    pub before: String,
    /// The commit the merge produced, once it has completed.
    #[serde(deserialize_with = "strict::nullable")]
    pub result: Option<String>,
}

/// The plan and the progress of one Git-flow finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFlowJournal {
    /// The configuration the finish was planned with. A finish does not continue under another.
    pub config: RepositoryGitFlowConfig,
    /// The topic branch being finished.
    pub source: RepositoryGitFlowBranch,
    pub no_fast_forward: bool,
    pub keep_branch: bool,
    /// The message of the annotated tag; at most 65,536 code points.
    pub tag_message: String,
    /// The tag to create on the production merge, if the finish creates one.
    pub tag: Option<String>,
    /// One or two destinations, in the order they are merged.
    pub targets: Vec<GitFlowJournalTarget>,
    /// The index in `targets` of the next merge: 0 to 2, where `targets.len()` means all are done.
    pub next: u8,
    /// Whether the tag has been created.
    pub tagged: bool,
}

impl GitFlowJournal {
    /// Whether the journal satisfies every bound of its format. A journal that does not is neither
    /// written nor accepted when read.
    pub fn is_valid(&self) -> bool {
        self.config.is_valid()
            && self.source.is_valid()
            && contract_len(&self.tag_message) <= 65_536
            && self.tag.as_deref().is_none_or(is_reference_name)
            && (1..=2).contains(&self.targets.len())
            && self.targets.iter().all(|target| {
                is_reference_name(&target.branch)
                    && is_object_id(&target.before)
                    && target.result.as_deref().is_none_or(is_object_id)
            })
            && self.next <= 2
    }
}

/// The journal as it is stored: format marker first, then the fields in their fixed order.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Document {
    version: LiteralOne,
    config: RepositoryGitFlowConfig,
    source: RepositoryGitFlowBranch,
    no_fast_forward: bool,
    keep_branch: bool,
    tag_message: String,
    #[serde(deserialize_with = "strict::nullable")]
    tag: Option<String>,
    targets: Vec<GitFlowJournalTarget>,
    next: u8,
    tagged: bool,
}

impl From<Document> for GitFlowJournal {
    fn from(document: Document) -> Self {
        Self {
            config: document.config,
            source: document.source,
            no_fast_forward: document.no_fast_forward,
            keep_branch: document.keep_branch,
            tag_message: document.tag_message,
            tag: document.tag,
            targets: document.targets,
            next: document.next,
            tagged: document.tagged,
        }
    }
}

impl From<&GitFlowJournal> for Document {
    fn from(journal: &GitFlowJournal) -> Self {
        Self {
            version: LiteralOne,
            config: journal.config.clone(),
            source: journal.source.clone(),
            no_fast_forward: journal.no_fast_forward,
            keep_branch: journal.keep_branch,
            tag_message: journal.tag_message.clone(),
            tag: journal.tag.clone(),
            targets: journal.targets.clone(),
            next: journal.next,
            tagged: journal.tagged,
        }
    }
}

impl GitFlowJournal {
    /// Whether the journal can still be read back in its longest form, with every result filled in.
    /// A finish whose journal its own reader refuses could be neither continued nor stopped, so this
    /// is asked before the first one is written.
    pub fn fits_when_completed(&self) -> Result<bool> {
        let mut completed = self.clone();
        for target in &mut completed.targets {
            target.result = Some(target.before.clone());
        }
        let contents = serde_json::to_vec(&Document::from(&completed))?;
        Ok(contents.len() as u64 <= JOURNAL_SIZE_LIMIT)
    }
}

/// Reads the journal of the finish in progress. `Ok(None)` means there is none.
///
/// A journal that exists but cannot be trusted (not a regular file, larger than 256 KiB, not the
/// expected document) is an internal error whose message says that nothing was deleted: the caller
/// must not treat an unreadable journal as "no finish in progress".
pub async fn read_git_flow_journal(git_dir: &Path) -> Result<Option<GitFlowJournal>> {
    let path = git_dir.join(GIT_FLOW_JOURNAL_FILE);
    let text = match read_regular_file(&path, JOURNAL_SIZE_LIMIT).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    serde_json::from_str::<Document>(&text)
        .ok()
        .map(GitFlowJournal::from)
        .filter(GitFlowJournal::is_valid)
        .map(Some)
        .ok_or_else(unreadable)
}

fn unreadable() -> Error {
    Error::internal("The saved Git-flow finish could not be read. Its branches and tags have been retained.")
}

/// Replaces the journal atomically. The unfinished copy is private to the owner and is removed
/// again when the write fails. An invalid journal is refused before anything is written.
pub async fn write_git_flow_journal(git_dir: &Path, value: &GitFlowJournal) -> Result<()> {
    let temporary = temporary_sibling(git_dir, GIT_FLOW_JOURNAL_FILE);
    let written = async {
        if !value.is_valid() {
            return Err(Error::internal("The Git-flow finish journal is invalid."));
        }
        let contents = serde_json::to_vec(&Document::from(value))?;
        write_new_private_file(&temporary, &contents).await?;
        tokio::fs::rename(&temporary, git_dir.join(GIT_FLOW_JOURNAL_FILE)).await?;
        Ok(())
    }
    .await;
    // After a successful rename there is nothing left to remove.
    remove_if_present(&temporary).await?;
    written
}

/// Removes the journal once the finish has completed or was stopped. A journal that is already
/// gone is not an error.
pub async fn clear_git_flow_journal(git_dir: &Path) -> Result<()> {
    Ok(remove_if_present(&git_dir.join(GIT_FLOW_JOURNAL_FILE)).await?)
}

#[cfg(test)]
mod tests;
