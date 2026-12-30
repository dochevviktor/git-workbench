//! Submodules whose URL makes Git run a program, such as `ext::`.
//!
//! Git does not start it unless its configuration allows that. But initializing or synchronizing a
//! submodule copies the URL from `.gitmodules`, which anybody can write, to the configuration of
//! the repository, where a URL is trusted. That is refused, or taken back when the submodule is
//! nested in one that had to be fetched first.

use std::collections::HashSet;
use std::path::Path;

use super::actions::{is_below, Refusal};
use super::read::read_sources;
use super::{
    read_options, resolve, RepositorySubmodule, RepositorySubmoduleAction, RepositorySubmoduleContext,
    RepositorySubmoduleFailureReason, READ_OUTPUT_LIMIT,
};
use crate::error::Result;
use crate::git::GitRun;
use crate::git_args;
use crate::repositories::remote::{remote_url_problem, RemoteUrlProblem};
use crate::text::truncate_utf16;

fn is_program(url: &str) -> bool {
    remote_url_problem(url) == Some(RemoteUrlProblem::Transport)
}

pub(super) fn program_message(path: &str) -> String {
    format!(
        "The URL of submodule '{}' makes Git run a program instead of contacting a repository, so this application does not use it. Correct the URL in .gitmodules.",
        truncate_utf16(path, 200)
    )
}

/// Refuses an action that would record such a URL. A submodule that is there already is not
/// cloned, so only `sync` would record it.
pub(super) async fn refuse_program(
    runner: &dyn GitRun,
    root: &Path,
    action: &RepositorySubmoduleAction,
    selected: Option<&RepositorySubmodule>,
    context: &RepositorySubmoduleContext,
) -> Result<Option<Refusal>> {
    let Some(submodule) = selected else {
        return Ok(None);
    };
    let program = match action {
        RepositorySubmoduleAction::Sync { recursive, .. } => context
            .submodules
            .iter()
            .filter(|item| item.path == submodule.path || *recursive && is_below(&item.path, &submodule.path))
            .find(|item| is_program(&item.url)),
        RepositorySubmoduleAction::Init { .. } | RepositorySubmoduleAction::Update { .. } if !submodule.initialized => {
            read_sources(runner, &resolve(root, &submodule.owner_path))
                .await?
                .into_iter()
                .any(|(path, url)| path == submodule.relative_path && is_program(&url))
                .then_some(submodule)
        }
        _ => None,
    };
    Ok(program.map(|submodule| {
        Refusal::new(
            RepositorySubmoduleFailureReason::Other,
            program_message(&submodule.path),
            &[&submodule.path],
        )
    }))
}

/// The settings that `git submodule init` writes, as they are in the submodules below one before a
/// recursive command.
pub(super) struct RecordedUrls {
    /// The submodule the command starts at. `None` when it does not go further.
    start: Option<String>,
    /// The path of the owning repository and the key.
    keys: HashSet<(String, String)>,
}

impl RecordedUrls {
    pub(super) async fn read(
        runner: &dyn GitRun,
        root: &Path,
        action: &RepositorySubmoduleAction,
        path: &str,
        context: &RepositorySubmoduleContext,
    ) -> Result<Self> {
        let recursive = match action {
            RepositorySubmoduleAction::Add { recursive, .. }
            | RepositorySubmoduleAction::Init { recursive, .. }
            | RepositorySubmoduleAction::Update { recursive, .. } => *recursive,
            _ => false,
        };
        let mut recorded = Self {
            start: recursive.then(|| path.to_owned()),
            keys: HashSet::new(),
        };
        for owner in recorded.owners(context) {
            let settings = settings(runner, &resolve(root, &owner)).await?;
            recorded
                .keys
                .extend(settings.into_iter().map(|(key, _)| (owner.clone(), key)));
        }
        Ok(recorded)
    }

    /// The repositories below the start that have submodules of their own.
    fn owners(&self, context: &RepositorySubmoduleContext) -> Vec<String> {
        let Some(start) = &self.start else {
            return Vec::new();
        };
        let mut owners: Vec<String> = context
            .submodules
            .iter()
            .filter(|item| is_below(&item.path, start))
            .map(|item| item.owner_path.clone())
            .collect();
        owners.sort_unstable();
        owners.dedup();
        owners
    }

    /// Takes the URLs of programs that the command recorded back again. Returns the path of the first
    /// submodule that was not checked out because of one.
    ///
    /// What cannot be read or removed stays: Git still refuses to start the program.
    pub(super) async fn forget_programs(
        &self,
        runner: &dyn GitRun,
        root: &Path,
        context: &RepositorySubmoduleContext,
    ) -> Option<String> {
        for owner in self.owners(context) {
            let directory = resolve(root, &owner);
            let settings = settings(runner, &directory).await.unwrap_or_default();
            let is_new = |key: &str| !self.keys.contains(&(owner.clone(), key.to_owned()));
            for (key, url) in &settings {
                let Some(section) = key.strip_suffix(".url").filter(|_| is_program(url)) else {
                    continue;
                };
                for key in [key.clone(), format!("{section}.active")] {
                    if is_new(&key) && settings.iter().any(|(name, _)| *name == key) {
                        let arguments = git_args!["config", "--local", "--unset-all", key];
                        let _ = runner
                            .run(&arguments, read_options(&directory, READ_OUTPUT_LIMIT))
                            .await;
                    }
                }
            }
        }
        let start = self.start.as_deref()?;
        context
            .submodules
            .iter()
            .find(|item| is_below(&item.path, start) && !item.initialized && is_program(&item.url))
            .map(|item| item.path.clone())
    }
}

/// The recorded URLs, and which submodules are active, of the repository at `cwd`.
async fn settings(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<(String, String)>> {
    let arguments = git_args![
        "config",
        "--local",
        "--null",
        "--get-regexp",
        r"^submodule\..*\.(url|active)$"
    ];
    let listed = match runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await {
        Ok(output) => output.text(),
        // Nothing is recorded.
        Err(error) if error.is_git_command() => String::new(),
        Err(error) => return Err(error),
    };
    Ok(listed
        .split('\0')
        .filter_map(|record| record.split_once('\n'))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}
