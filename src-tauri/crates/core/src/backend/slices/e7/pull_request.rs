//! `repository:open-pull-request`: opens the hosting service's page for a new pull request from a
//! local branch.

use std::path::Path;

use serde::Deserialize;

use super::open_link;
use crate::backend::{map_git_failure, Backend};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::hosting::repository::pull_request_url;
use crate::hosting::service::HostingService;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_remote_name, is_repository_id, max_len, Validate, Validation,
};
use crate::ipc::OwnerId;
use crate::repositories::reference::{read_reference_context, ReferenceContextInput, ReferencePurpose};

/// `repositoryPullRequestHandoffSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RepositoryPullRequestHandoff {
    pub id: String,
    /// The local branch as a full reference name.
    pub full_name: String,
    pub remote: String,
}

impl Validate for RepositoryPullRequestHandoff {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.full_name.starts_with("refs/heads/"), "branch reference")?;
        max_len(&self.full_name, 32_768, "branch reference")?;
        check(is_remote_name(&self.remote), "remote name")
    }
}

fn choose() -> Error {
    Error::invalid_request("Choose a local branch and a configured hosting remote.")
}

/// The address the remote is pushed to.
async fn push_url(runner: &dyn GitRun, worktree: &Path, remote: &str) -> Result<String> {
    let args = git_args!["remote", "get-url", "--push", "--", remote];
    match runner.run(&args, RunOptions::new(worktree)).await {
        Ok(output) => Ok(output.text().trim_matches(is_ecmascript_whitespace).to_owned()),
        // How `git remote` says that it has no such remote.
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(2)) => Err(choose()),
        Err(error) => Err(map_git_failure(error, "Git could not read the address of the remote.")),
    }
}

/// The address of the page. The branch is named as it is called on the remote when it tracks a
/// branch there. The remote's push URL selects the page; it is never opened itself.
async fn address(
    backend: &Backend,
    service: &HostingService,
    owner_id: OwnerId,
    request: &RepositoryPullRequestHandoff,
) -> Result<String> {
    let session = backend.worktree_session(owner_id, &request.id).await?;
    let worktree = session.require_worktree()?.to_path_buf();
    let runner = backend.runner();
    let input = ReferenceContextInput {
        repository_id: session.id().to_owned(),
        cwd: worktree.clone(),
        git_dir: session.git_dir().to_path_buf(),
        worktree_path: worktree.clone(),
        head: session.summary.head.clone(),
    };
    let context = read_reference_context(runner.as_ref(), &input, ReferencePurpose::Display)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the branches and tags."))?;
    let branch = context
        .branches
        .iter()
        .find(|branch| branch.full_name == request.full_name)
        .filter(|_| context.remotes.contains(&request.remote))
        .ok_or_else(choose)?;
    let remote = push_url(runner.as_ref(), &worktree, &request.remote).await?;
    let source = branch
        .upstream_branch
        .as_ref()
        .filter(|_| branch.upstream_remote.as_ref() == Some(&request.remote))
        .unwrap_or(&branch.name);
    let url = match pull_request_url(&remote, source) {
        Some(url) => Some(url),
        None => service.pull_request_url(&remote, source).await?,
    };
    url.ok_or_else(|| {
        Error::unavailable(
            "Choose a supported public hosting remote, or connect an account for this server in Preferences → Accounts.",
        )
    })
}

pub(super) async fn open(
    backend: &Backend,
    service: &HostingService,
    owner_id: OwnerId,
    request: RepositoryPullRequestHandoff,
) -> Result<()> {
    let url = address(backend, service, owner_id, &request).await?;
    open_link(backend, &url).await
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::error::GitError;
    use crate::git::{CommandResult, GitVersion};

    /// A Git that does not answer in time.
    struct Slow;

    #[async_trait]
    impl GitRun for Slow {
        fn executable(&self) -> String {
            "git".to_owned()
        }

        async fn run(&self, _: &[String], _: RunOptions) -> Result<CommandResult> {
            Err(GitError::Timeout.into())
        }

        async fn version(&self) -> Result<GitVersion> {
            Err(GitError::Timeout.into())
        }
    }

    #[tokio::test]
    async fn says_why_the_address_of_the_remote_could_not_be_read() {
        let error = push_url(&Slow, Path::new("/"), "origin").await.unwrap_err();
        let shown = error.as_expected().expect("a message for the user");
        assert!(!shown.message.is_empty());
    }
}
