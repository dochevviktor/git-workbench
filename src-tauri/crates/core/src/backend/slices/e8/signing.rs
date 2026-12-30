//! The signing settings of a repository, and the verification of a signed commit or tag.

use std::sync::Arc;

use crate::backend::{map_git_failure, Backend, MutationTrust};
use crate::error::Result;
use crate::ipc::OwnerId;
use crate::repositories::signing::{
    read_signing_settings, set_signing_key, verify_signature, RepositorySignature, RepositorySigningSettings,
    RepositorySigningSettingsRequest, RepositoryVerifySignatureRequest,
};

/// `getSigningSettings`.
pub(super) async fn signing_settings(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<RepositorySigningSettings> {
    let session = backend.worktree_session(owner_id, repository_id).await?;
    read_signing_settings(backend.runner().as_ref(), session.require_worktree()?, repository_id)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the signing settings."))
}

/// `setSigningKey`.
pub(super) async fn set_key(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &RepositorySigningSettingsRequest,
) -> Result<RepositorySigningSettings> {
    let cached = backend.worktree_session(owner_id, &request.id).await?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.worktree_session(owner_id, &request.id).await?;
            set_signing_key(backend.runner().as_ref(), session.require_worktree()?, request).await
        })
        .await
        .map_err(|error| map_git_failure(error, "Git could not save the signing settings."))
}

/// `verifySignature`: also what a commit window asks for the commit it shows.
pub(super) async fn verify(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: &RepositoryVerifySignatureRequest,
) -> Result<RepositorySignature> {
    let session = backend.cached_session(owner_id, &request.id)?;
    verify_signature(backend.runner().as_ref(), session.cwd(), request)
        .await
        .map_err(|error| map_git_failure(error, "Git could not check the signature."))
}
