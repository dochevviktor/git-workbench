//! Deleting local branches at the commits that were reviewed.
//!
//! `git branch --delete --force` deletes a branch wherever it points by then. A commit that another
//! program added a moment before would be left without a name. `git update-ref` compares and
//! deletes in one step, but does nothing else of what `git branch` does: refuse a branch that a
//! worktree uses, and remove its configuration. Both are done here.

use std::path::{Path, PathBuf};

use crate::git::{GitRun, RunOptions};
use crate::{git_args, Result};

const TIMEOUT_MS: u64 = 15_000;
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const NAMESPACE: &str = "refs/heads/";
/// The files that say which branch an unfinished operation returns to or moves. The state of a
/// rebase over many branches is still far smaller.
const STATE_FILE_LIMIT: u64 = 4 * 1024 * 1024;

fn options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(TIMEOUT_MS)
        .max_output_bytes(OUTPUT_LIMIT)
}

/// A local branch by its full name, and the commit it was reviewed at.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReviewedBranch<'a> {
    pub full_name: &'a str,
    pub commit: &'a str,
}

impl ReviewedBranch<'_> {
    fn name(&self) -> &str {
        self.full_name.strip_prefix(NAMESPACE).unwrap_or(self.full_name)
    }
}

/// Why one of the branches cannot be deleted: a worktree has it checked out, or an unfinished
/// rebase or bisect returns to it. Those are the cases in which `git branch` refuses.
pub(super) async fn branch_in_use(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    branches: &[ReviewedBranch<'_>],
) -> Result<Option<String>> {
    let mut args = git_args!["for-each-ref", "--format=%(refname)%00%(worktreepath)", "--"];
    args.extend(branches.iter().map(|branch| branch.full_name.to_owned()));
    let listed = runner.run(&args, options(cwd)).await?.text();
    for line in listed.lines() {
        if let Some((full_name, path)) = line.split_once('\0').filter(|(_, path)| !path.is_empty()) {
            if let Some(branch) = branches.iter().find(|branch| branch.full_name == full_name) {
                return Ok(Some(format!(
                    "'{}' is checked out in the worktree at {path}.",
                    branch.name()
                )));
            }
        }
    }
    let git_dir = git_dir.to_owned();
    let used = tokio::task::spawn_blocking(move || branches_of_operations(&git_dir))
        .await
        .map_err(std::io::Error::other)??;
    Ok(branches
        .iter()
        .find(|branch| used.iter().any(|used| used == branch.full_name))
        .map(|branch| {
            format!(
                "'{}' belongs to a rebase or bisect that is not finished in this repository. Finish or abort it first.",
                branch.name()
            )
        }))
}

/// The branches that a rebase or bisect in any worktree returns to, or will move.
fn branches_of_operations(git_dir: &Path) -> std::io::Result<Vec<String>> {
    let common = match read_state(&git_dir.join("commondir"))? {
        Some(common) => git_dir.join(common.trim_end()),
        None => git_dir.to_owned(),
    };
    let mut directories: Vec<PathBuf> = vec![common.clone()];
    match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => {
            for entry in entries {
                directories.push(entry?.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut branches = Vec::new();
    for directory in directories {
        for file in [
            "rebase-merge/head-name",
            "rebase-apply/head-name",
            "rebase-merge/update-refs",
        ] {
            if let Some(state) = read_state(&directory.join(file))? {
                branches.extend(
                    state
                        .lines()
                        .filter(|line| line.starts_with(NAMESPACE))
                        .map(str::to_owned),
                );
            }
        }
        if let Some(start) = read_state(&directory.join("BISECT_START"))? {
            let start = start.trim_end();
            branches.push(format!("{NAMESPACE}{}", start.strip_prefix(NAMESPACE).unwrap_or(start)));
        }
    }
    Ok(branches)
}

fn read_state(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        // Without a rebase its folder is missing. An unrelated file may stand in its place.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(STATE_FILE_LIMIT).read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The command that deletes the branches, and its standard input. It deletes all of them, or none
/// when one no longer points at its commit.
pub(super) fn deletion_command(branches: &[ReviewedBranch<'_>]) -> (Vec<String>, String) {
    let commands = branches
        .iter()
        .map(|branch| format!("delete {}\0{}\0", branch.full_name, branch.commit))
        .collect();
    // A branch that is a symbolic reference is deleted itself, not the one it names.
    (git_args!["update-ref", "--no-deref", "--stdin", "-z"], commands)
}

/// What `git branch` prints. The commit is there in full, to bring the branch back.
pub(super) fn deletion_output(branches: &[ReviewedBranch<'_>]) -> String {
    branches
        .iter()
        .map(|branch| format!("Deleted branch {} (was {}).\n", branch.name(), branch.commit))
        .collect()
}

/// Whether one of the branches is missing or points somewhere else. After a failed deletion that
/// is the reason for the failure.
pub(super) async fn branches_changed(runner: &dyn GitRun, cwd: &Path, branches: &[ReviewedBranch<'_>]) -> Result<bool> {
    let mut args = git_args!["for-each-ref", "--format=%(refname) %(objectname)", "--"];
    args.extend(branches.iter().map(|branch| branch.full_name.to_owned()));
    let listed = runner.run(&args, options(cwd)).await?.text();
    let current: Vec<&str> = listed.lines().collect();
    Ok(branches.iter().any(|branch| {
        let expected = format!("{} {}", branch.full_name, branch.commit);
        !current.contains(&expected.as_str())
    }))
}

/// Removes the configuration of deleted branches, such as their upstream. Usually there is some,
/// but a branch without any is as good, and what cannot be removed harms nobody: the branches are
/// gone. It is not cancelled for the same reason.
pub(super) async fn forget_configuration(runner: &dyn GitRun, cwd: &Path, branches: &[ReviewedBranch<'_>]) {
    for branch in branches {
        let section = format!("branch.{}", branch.name());
        let args = git_args!["config", "--local", "--remove-section", section];
        let _ = runner.run(&args, options(cwd)).await;
    }
}
