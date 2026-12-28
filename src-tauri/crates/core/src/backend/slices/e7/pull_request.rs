//! `repository:open-pull-request`: opens the hosting service's page for a new pull request from a
//! local branch.

use serde::Deserialize;

use crate::backend::{map_git_failure, Backend};
use crate::error::{Error, Result};
use crate::git::RunOptions;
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
        .ok_or_else(|| Error::invalid_request("Choose a local branch and a configured hosting remote."))?;
    let output = runner
        .run(
            &git_args!["remote", "get-url", "--push", "--", &request.remote],
            RunOptions::new(&worktree),
        )
        .await?
        .text();
    let remote = output.trim_matches(is_ecmascript_whitespace);
    let source = branch
        .upstream_branch
        .as_ref()
        .filter(|_| branch.upstream_remote.as_ref() == Some(&request.remote))
        .unwrap_or(&branch.name);
    let url = match pull_request_url(remote, source) {
        Some(url) => Some(url),
        None => service.pull_request_url(remote, source).await?,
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
    // Unlike the hosting channels, a browser that does not open is not explained to the user.
    backend
        .shell()
        .open_external(&url)
        .await
        .map_err(|error| Error::internal(format!("The pull request page could not be opened: {error}")))
}
