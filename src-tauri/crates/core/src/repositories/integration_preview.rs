//! Predicts whether a merge, rebase, cherry-pick or revert would stop on conflicts.
//!
//! The prediction only simulates trees with `git merge-tree`. Nothing the user can see changes:
//! no checkout, no index, no branch, no hook and no sequencer state. It is advice shown before
//! the operation is confirmed, so every failure to predict is reported as "unknown", never as an
//! error, and the whole prediction gives up after eight seconds.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, GitCommandError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::validate::is_object_id;

/// One deadline for the whole preview, and the timeout of each command in it.
const PREVIEW_TIMEOUT_MS: u64 = 8_000;
const PREVIEW_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;

/// The longest series of commits a rebase preview replays.
const REBASE_PREVIEW_COMMIT_LIMIT: usize = 50;

/// `repositoryIntegrationPreviewSchema`: the predicted outcome and a sentence describing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryIntegrationPreview {
    pub state: IntegrationPreviewState,
    /// At most 512 UTF-16 code units; the messages produced here are fixed sentences.
    pub message: String,
}

/// The `state` of a [`RepositoryIntegrationPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IntegrationPreviewState {
    Clean,
    Conflicts,
    /// The outcome could not be predicted; the operation itself will find out.
    Unknown,
}

/// The operation whose outcome is predicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegrationKind {
    /// Merge `target` into `head`.
    Merge,
    /// Replay the commits of `head` that are not in `target` onto `target`.
    Rebase,
    /// Apply the change `parent..target` to `head`.
    CherryPick,
    /// Apply the reverse of the change `parent..target` to `head`.
    Revert,
}

impl IntegrationKind {
    /// The operation's name as it begins a message.
    fn name(self) -> &'static str {
        match self {
            IntegrationKind::Merge => "Merge",
            IntegrationKind::Rebase => "Rebase",
            IntegrationKind::CherryPick => "Cherry-pick",
            IntegrationKind::Revert => "Revert",
        }
    }
}

/// What to simulate. Every revision is passed to Git as an argument: give resolved commit IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntegrationPreviewInput<'a> {
    pub kind: IntegrationKind,
    /// The commit the operation would run on (the current branch tip).
    pub head: &'a str,
    /// The commit being merged or rebased onto, or the commit being picked or reverted.
    pub target: &'a str,
    /// The parent of `target` that a cherry-pick or revert takes the change from. Without it the
    /// outcome of those two is unknown; merge and rebase ignore it.
    pub parent: Option<&'a str>,
}

/// Simulate trees only: no checkout, index, branch, hooks, or sequencer is changed.
///
/// A rebase is replayed commit by commit onto the projected result of the previous one, for at
/// most 50 commits and only when none of them is a merge. The intermediate commits this writes are
/// unreachable objects without any reference.
///
/// Never fails: a conflict Git reports is `conflicts`, anything else that goes wrong, including the
/// eight-second deadline, is `unknown`.
pub async fn preview_integration(
    runner: &dyn GitRun,
    cwd: &Path,
    input: IntegrationPreviewInput<'_>,
) -> RepositoryIntegrationPreview {
    preview_within(runner, cwd, input, PREVIEW_TIMEOUT_MS).await
}

async fn preview_within(
    runner: &dyn GitRun,
    cwd: &Path,
    input: IntegrationPreviewInput<'_>,
    timeout_ms: u64,
) -> RepositoryIntegrationPreview {
    let name = input.kind.name();
    let unknown = || RepositoryIntegrationPreview {
        state: IntegrationPreviewState::Unknown,
        message: format!("{name} conflicts will be checked when the operation starts."),
    };
    // One deadline covers every command; reaching it stops the Git process that is running.
    let deadline = CancellationToken::new();
    let simulation = simulate(runner, cwd, input, &deadline, timeout_ms);
    tokio::pin!(simulation);
    let outcome = tokio::select! {
        outcome = &mut simulation => outcome,
        () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
            deadline.cancel();
            simulation.await
        }
    };
    match outcome {
        Ok(true) => RepositoryIntegrationPreview {
            state: IntegrationPreviewState::Clean,
            message: format!("{name} can be done without conflicts."),
        },
        Ok(false) => unknown(),
        Err(error) if error.git_command().is_some_and(is_conflict) => RepositoryIntegrationPreview {
            state: IntegrationPreviewState::Conflicts,
            message: format!("{name} will cause conflicts."),
        },
        Err(_) => unknown(),
    }
}

/// Whether `git merge-tree` found conflicts. It ends with status 1 for a revision it cannot resolve
/// too, but only a merge that took place has a tree to print.
fn is_conflict(command: &GitCommandError) -> bool {
    command.exit_code == Some(1) && command.stdout_text().lines().next().is_some_and(is_object_id)
}

/// `Ok(true)` when every simulated step merged cleanly, `Ok(false)` when the operation is outside
/// what the preview can simulate.
async fn simulate(
    runner: &dyn GitRun,
    cwd: &Path,
    input: IntegrationPreviewInput<'_>,
    deadline: &CancellationToken,
    timeout_ms: u64,
) -> Result<bool> {
    let run = move |args: Vec<String>, stdin: Option<&'static str>| async move {
        let mut options = RunOptions::new(cwd)
            .timeout_ms(timeout_ms)
            .max_output_bytes(PREVIEW_OUTPUT_LIMIT)
            .cancel(Some(deadline.clone()));
        if let Some(stdin) = stdin {
            options = options.stdin(stdin);
        }
        Ok::<String, Error>(runner.run(&args, options).await?.text().trim().to_owned())
    };
    let merge = move |ours: String, theirs: String, base: Option<String>| async move {
        let mut args = git_args!["merge-tree", "--write-tree", "--no-messages"];
        if let Some(base) = base.filter(|base| !base.is_empty()) {
            args.push(format!("--merge-base={base}"));
        }
        args.push(ours);
        args.push(theirs);
        let output = run(args, None).await?;
        let tree = output.split('\n').next().unwrap_or_default();
        if !is_object_id(tree) {
            return Err(Error::internal("Invalid preview tree"));
        }
        Ok(tree.to_owned())
    };

    match input.kind {
        IntegrationKind::Merge => {
            merge(input.head.to_owned(), input.target.to_owned(), None).await?;
        }
        IntegrationKind::Rebase => {
            let listed = run(
                git_args![
                    "rev-list",
                    "--reverse",
                    "--topo-order",
                    "--max-count=51",
                    format!("{}..{}", input.target, input.head),
                ],
                None,
            )
            .await?;
            let commits: Vec<&str> = listed.split('\n').filter(|line| !line.is_empty()).collect();
            if commits.len() > REBASE_PREVIEW_COMMIT_LIMIT {
                return Ok(false);
            }
            let mut onto = input.target.to_owned();
            for commit in commits {
                let shown = run(git_args!["show", "-s", "--format=%P", commit], None).await?;
                let parents: Vec<&str> = shown.split(' ').filter(|parent| !parent.is_empty()).collect();
                let [parent] = parents[..] else {
                    return Ok(false);
                };
                let tree = merge(onto.clone(), commit.to_owned(), Some(parent.to_owned())).await?;
                // Rebase the next patch on the projected result. These unreachable objects have no refs.
                onto = run(
                    git_args![
                        "-c",
                        "user.name=Git Workbench",
                        "-c",
                        "user.email=preview@git-workbench.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "commit-tree",
                        tree,
                        "-p",
                        onto,
                    ],
                    Some("Conflict preview\n"),
                )
                .await?;
            }
        }
        IntegrationKind::CherryPick | IntegrationKind::Revert => {
            let Some(parent) = input.parent.filter(|parent| !parent.is_empty()) else {
                return Ok(false);
            };
            let (theirs, base) = if input.kind == IntegrationKind::Revert {
                (parent, input.target)
            } else {
                (input.target, parent)
            };
            merge(input.head.to_owned(), theirs.to_owned(), Some(base.to_owned())).await?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
