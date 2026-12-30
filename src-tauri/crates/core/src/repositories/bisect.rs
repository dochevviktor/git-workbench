//! Bisecting: finding the first bad commit by checking out and judging revisions between a known
//! good and a known bad one.
//!
//! Git's own files are the only state. The context is read from the worktree's Git directory each
//! time, so a bisect survives a restart and one started or advanced on the command line is shown as
//! it is. Every action carries the token of the context the user saw and is refused when that
//! context has changed, when there are local changes, or when another operation is in progress.
//! Only the end of a bisect is left to Git, which keeps local changes or refuses to overwrite them.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use super::pending_operation::{detect_pending_operation, RepositoryCommitPendingOperation};
use crate::error::{Error, Result};
use crate::git::{redact_url_credentials, GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_repository_id, is_snapshot, Validate, Validation,
};
use crate::text::{contract_len, truncate_utf16};

const STATE_BYTE_LIMIT: usize = 1024 * 1024;
const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const READ_TIMEOUT_MS: u64 = 15_000;
/// A step checks out a revision, which can run filters and hooks.
const ACTION_TIMEOUT_MS: u64 = 120_000;
const REVISION_LIMIT: usize = 10_000;

/// The worktree that is bisected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectContextInput {
    pub repository_id: String,
    pub cwd: PathBuf,
    /// This worktree's Git directory: each linked worktree has its own bisect.
    pub git_dir: PathBuf,
}

/// `repositoryBisectContextSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBisectContext {
    pub repository_id: String,
    pub active: bool,
    /// The branch or commit that was checked out when the bisect started.
    #[serde(deserialize_with = "strict::nullable")]
    pub original: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub head: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub bad: Option<String>,
    pub good: Vec<String>,
    pub skipped: Vec<String>,
    /// The answer, once Git has found it.
    #[serde(deserialize_with = "strict::nullable")]
    pub first_bad: Option<String>,
    /// The possible answers when skipped commits prevent a unique one.
    pub candidates: Vec<String>,
    /// Why no action is possible at present, except the end of the bisect if `can_reset` says so.
    #[serde(deserialize_with = "strict::nullable")]
    pub blocked_reason: Option<String>,
    /// Whether an active bisect can be ended here, also where `blocked_reason` forbids to go on.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub can_reset: Option<bool>,
    pub snapshot: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryBisectAction {
    Start,
    Bad,
    Good,
    Skip,
    Reset,
}

impl RepositoryBisectAction {
    /// The contract spelling, which is also the `git bisect` subcommand.
    pub fn as_str(self) -> &'static str {
        match self {
            RepositoryBisectAction::Start => "start",
            RepositoryBisectAction::Bad => "bad",
            RepositoryBisectAction::Good => "good",
            RepositoryBisectAction::Skip => "skip",
            RepositoryBisectAction::Reset => "reset",
        }
    }
}

/// `repositoryBisectActionRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBisectActionRequest {
    pub id: String,
    pub action: RepositoryBisectAction,
    pub snapshot: String,
}

impl Validate for RepositoryBisectActionRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_snapshot(&self.snapshot), "bisect snapshot")
    }
}

/// The trimmed text of one of Git's bisect files, empty when the file does not exist.
async fn state_file(git_dir: &Path, name: &str) -> Result<String> {
    let file = match tokio::fs::File::open(git_dir.join(name)).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(STATE_BYTE_LIMIT as u64 + 1).read_to_end(&mut bytes).await?;
    if bytes.len() > STATE_BYTE_LIMIT {
        return Err(Error::internal("Bisect state exceeds the supported size."));
    }
    Ok(trim(&String::from_utf8_lossy(&bytes)).to_owned())
}

/// Runs a read whose exit status 1 means "there is none".
async fn output_or_none(runner: &dyn GitRun, args: &[String], options: RunOptions) -> Result<String> {
    match runner.run(args, options).await {
        Ok(result) => Ok(result.text()),
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// Reads the state of the worktree's bisect, whether or not one is active.
pub async fn read_bisect_context(runner: &dyn GitRun, input: &BisectContextInput) -> Result<RepositoryBisectContext> {
    static FIRST_BAD: LazyLock<Regex> = LazyLock::new(|| commit_line("first"));
    static CANDIDATE: LazyLock<Regex> = LazyLock::new(|| commit_line("possible first"));

    let options = || {
        RunOptions::new(&input.cwd)
            .max_output_bytes(OUTPUT_LIMIT)
            .timeout_ms(READ_TIMEOUT_MS)
    };
    let git_dir = input.git_dir.as_path();
    let status_args = git_args!["status", "--porcelain=v1", "--untracked-files=normal"];
    let refs_args = git_args!["for-each-ref", "--format=%(refname) %(objectname)", "refs/bisect/"];
    let head_args = git_args!["rev-parse", "--verify", "--quiet", "HEAD"];
    let symbolic_args = git_args!["symbolic-ref", "--quiet", "HEAD"];
    let (original, log, terms, no_checkout, pending, status, refs, raw_head, symbolic_head) = tokio::try_join!(
        state_file(git_dir, "BISECT_START"),
        state_file(git_dir, "BISECT_LOG"),
        state_file(git_dir, "BISECT_TERMS"),
        state_file(git_dir, "BISECT_HEAD"),
        detect_pending_operation(git_dir),
        runner.run(&status_args, options()),
        runner.run(&refs_args, options()),
        output_or_none(runner, &head_args, options()),
        output_or_none(runner, &symbolic_args, options()),
    )?;
    let (status, refs) = (status.text(), refs.text());
    let head = Some(trim(&raw_head).to_owned()).filter(|head| !head.is_empty());

    let entries: Vec<(&str, &str)> = trim(&refs)
        .split('\n')
        .map(|line| {
            let mut fields = line.split(' ');
            (fields.next().unwrap_or_default(), fields.next().unwrap_or_default())
        })
        .collect();
    let marked = |prefix: &str| -> Vec<String> {
        entries
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(_, id)| (*id).to_owned())
            .collect()
    };
    let bad = entries
        .iter()
        .find(|(name, _)| *name == "refs/bisect/bad")
        .map(|(_, id)| (*id).to_owned());
    let first_bad = FIRST_BAD.captures(&log).map(|found| found[1].to_owned());
    let candidates = CANDIDATE.captures_iter(&log).map(|found| found[1].to_owned()).collect();
    let blocked_reason = blocked_reason(head.as_deref(), pending, &status, &terms, &no_checkout);
    let state = (
        &original,
        &log,
        &terms,
        &no_checkout,
        &status,
        &refs,
        &head,
        &symbolic_head,
        pending,
    );
    let snapshot = hex::encode(Sha256::digest(serde_json::to_vec(&state)?));
    let can_reset = (!original.is_empty()).then_some(head.is_some() && pending.is_none());
    let context = RepositoryBisectContext {
        repository_id: input.repository_id.clone(),
        active: !original.is_empty(),
        good: marked("refs/bisect/good-"),
        skipped: marked("refs/bisect/skip-"),
        original: Some(original).filter(|original| !original.is_empty()),
        head,
        bad,
        first_bad,
        candidates,
        blocked_reason,
        can_reset,
        snapshot,
    };
    check_context(&context)?;
    Ok(context)
}

/// Matches the comment Git writes to its bisect log for an outcome. Only a line feed ends a line:
/// every other separator can be part of a commit subject that Git quotes in the log.
fn commit_line(kind: &str) -> Regex {
    Regex::new(&format!(r"(?:^|\n)# {kind} '?bad'? commit: \[([0-9a-f]{{40,64}})\]")).expect("a valid built-in pattern")
}

fn blocked_reason(
    head: Option<&str>,
    pending: Option<RepositoryCommitPendingOperation>,
    status: &str,
    terms: &str,
    no_checkout: &str,
) -> Option<String> {
    if head.is_none() {
        Some("Create a commit before bisecting.".to_owned())
    } else if let Some(pending) = pending {
        Some(format!("Finish or abort the {} first.", pending.as_str()))
    } else if !status.is_empty() {
        Some("Commit or stash local changes, including untracked files, before bisecting.".to_owned())
    } else if !no_checkout.is_empty() || (!terms.is_empty() && terms != "bad\ngood") {
        Some(
            "This externally started bisect uses unsupported terms or no-checkout mode. Continue it with Git, or abort it here."
                .to_owned(),
        )
    } else {
        None
    }
}

/// The bounds of `repositoryBisectContextSchema` that the state files could exceed.
fn check_context(context: &RepositoryBisectContext) -> Result<()> {
    let one = |id: &Option<String>| id.as_deref().is_none_or(is_object_id);
    let many = |ids: &[String]| ids.len() <= REVISION_LIMIT && ids.iter().all(|id| is_object_id(id));
    let valid = is_repository_id(&context.repository_id)
        && context
            .original
            .as_deref()
            .is_none_or(|original| contract_len(original) <= 4_096)
        && one(&context.head)
        && one(&context.bad)
        && one(&context.first_bad)
        && many(&context.good)
        && many(&context.skipped)
        && many(&context.candidates);
    if valid {
        Ok(())
    } else {
        Err(Error::internal("Git returned an unsupported bisect state."))
    }
}

/// Performs one bisect step and returns the state it led to.
///
/// Refuses, before running `git bisect`, a request made against another state (`STALE_SNAPSHOT`) and
/// an action the state does not allow (`INVALID_REQUEST`). A step Git rejects is
/// `OPERATION_FAILED` with Git's own explanation. `cancel` applies to the step, not to the reads.
pub async fn apply_bisect_action(
    runner: &dyn GitRun,
    input: &BisectContextInput,
    request: &RepositoryBisectActionRequest,
    cancel: Option<CancellationToken>,
) -> Result<RepositoryBisectContext> {
    use RepositoryBisectAction as Action;

    let before = read_bisect_context(runner, input).await?;
    if before.snapshot != request.snapshot {
        return Err(Error::stale_snapshot(
            "Bisect or the checkout changed. Refresh and try again.",
        ));
    }
    let ends = request.action == Action::Reset && before.can_reset == Some(true);
    if let Some(reason) = before.blocked_reason.filter(|_| !ends) {
        return Err(Error::invalid_request(reason));
    }
    if (request.action == Action::Start) == before.active {
        return Err(Error::invalid_request(if before.active {
            "A bisect is already active."
        } else {
            "Start a bisect first."
        }));
    }
    if request.action != Action::Reset && (before.first_bad.is_some() || !before.candidates.is_empty()) {
        return Err(Error::invalid_request(
            "Bisect has finished. Abort to restore the original checkout.",
        ));
    }
    if request.action == Action::Good && (before.bad.is_none() || before.bad == before.head) {
        return Err(Error::invalid_request(
            "Mark a bad commit, then check out a known good commit first.",
        ));
    }
    if request.action == Action::Skip && (before.bad.is_none() || before.good.is_empty()) {
        return Err(Error::invalid_request("Mark both ends of the range before skipping."));
    }

    let options = RunOptions::new(&input.cwd)
        .cancel(cancel)
        .timeout_ms(ACTION_TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT);
    let step = runner.run(&git_args!["bisect", request.action.as_str()], options).await;
    if let Err(error) = step {
        let Some(command) = error.git_command() else {
            return Err(error);
        };
        // Git exits 2 when skipped revisions make the answer ambiguous. Its durable log is authoritative.
        let ambiguous =
            command.exit_code == Some(2) && !read_bisect_context(runner, input).await?.candidates.is_empty();
        if !ambiguous {
            if request.action == Action::Reset && command.stderr.contains("would be overwritten by checkout") {
                return Err(Error::operation_failed(
                    "The original checkout would overwrite local changes. Commit or stash them, then abort the bisect again.",
                ));
            }
            let detail = if command.stderr.is_empty() {
                command.stdout_text()
            } else {
                command.stderr.clone()
            };
            let detail = redact_url_credentials(&detail);
            return Err(Error::operation_failed(format!(
                "Bisect could not complete: {}",
                truncate_utf16(trim(&detail), 1_500)
            )));
        }
    }
    read_bisect_context(runner, input).await
}

fn trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

#[cfg(test)]
mod tests;
