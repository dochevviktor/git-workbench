//! The remote list, the changes of one remote, and the review of a force push.

use std::sync::Arc;

use super::PushReviews;
use crate::backend::{map_git_failure, Backend, MutationTrust};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::repositories::push_preview::{RepositoryPushPreview, RepositoryPushPreviewRequest};
use crate::repositories::remote::{
    apply_remote_action, RemoteActionInput, RepositoryRemote, RepositoryRemoteAction, RepositoryRemoteActionRequest,
    RepositoryRemoteActionResult, RepositoryRemoteFailureReason,
};

/// `repository:list-remotes`: the remotes with the automatic-fetch preference of each. The list
/// that was read also decides which remotes the scheduler fetches from now on.
pub(super) async fn list_remotes(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    repository_id: &str,
) -> Result<Vec<RepositoryRemote>> {
    let session = backend.session_without_head(owner_id, repository_id).await?;
    let remotes = backend
        .read_configured_remotes(repository_id, session.cwd())
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the remotes of this repository."))?;
    backend.configure_background_fetch(owner_id, repository_id, &remotes);
    Ok(remotes)
}

/// `remotes` with the automatic-fetch preference of each, without asking Git for the list again.
/// Like [`Backend::read_configured_remotes`], it first reads the switch for all repositories,
/// which is what scheduling goes by.
async fn with_fetch_preferences(
    backend: &Backend,
    repository_id: &str,
    remotes: &[RepositoryRemote],
) -> Result<Vec<RepositoryRemote>> {
    backend.automatic_fetch().await?;
    let disabled = backend.fetch_preferences().disabled_remotes(repository_id).await?;
    Ok(remotes
        .iter()
        .cloned()
        .map(|remote| RepositoryRemote {
            fetch_automatically: !disabled.contains(&remote.name),
            ..remote
        })
        .collect())
}

/// `repository:apply-remote-action`: adds, renames, removes or retargets a remote, or turns its
/// automatic fetching on or off, inside the repository's mutation queue.
///
/// The automatic-fetch preference is the application's own: it follows a renamed remote and is
/// forgotten with a removed one. The result carries the remotes as they are afterwards, and the
/// scheduler is told about them.
pub(super) async fn apply_action(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryRemoteActionRequest,
) -> Result<RepositoryRemoteActionResult> {
    let cached = backend.session(owner_id, &request.id).await?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let session = backend.session(owner_id, &request.id).await?;
            let applied = async {
                let cwd = session.cwd();
                if let RepositoryRemoteAction::SetAutomaticFetch { name, enabled } = &request.action {
                    let remotes = backend.read_configured_remotes(&request.id, cwd).await?;
                    if !remotes.iter().any(|remote| remote.name == *name) {
                        backend.configure_background_fetch(owner_id, &request.id, &remotes);
                        return Ok(RepositoryRemoteActionResult::Blocked {
                            repository_id: request.id.clone(),
                            reason: RepositoryRemoteFailureReason::NotFound,
                            message: format!("This repository has no remote named '{name}'."),
                            remotes,
                        });
                    }
                    backend
                        .fetch_preferences()
                        .set_enabled(&request.id, name, *enabled)
                        .await?;
                    let updated = with_fetch_preferences(backend, &request.id, &remotes).await?;
                    backend.configure_background_fetch(owner_id, &request.id, &updated);
                    return Ok(RepositoryRemoteActionResult::Applied {
                        repository_id: request.id.clone(),
                        message: format!(
                            "{} automatic fetching for '{name}'.",
                            if *enabled { "Enabled" } else { "Disabled" }
                        ),
                        remotes: updated,
                    });
                }

                let runner = backend.runner();
                let result = apply_remote_action(
                    runner.as_ref(),
                    RemoteActionInput {
                        repository_id: request.id.clone(),
                        cwd: cwd.to_path_buf(),
                        action: request.action.clone(),
                    },
                )
                .await?;
                let has = |wanted: &str| result.remotes().iter().any(|remote| remote.name == wanted);
                // An edit can be refused after its rename took effect; the preference still moves.
                let renamed = match &request.action {
                    RepositoryRemoteAction::Rename { name, new_name } => {
                        result.is_applied().then_some((name, new_name))
                    }
                    RepositoryRemoteAction::Edit { name, new_name, .. } if new_name != name => {
                        (result.is_applied() || (has(new_name) && !has(name))).then_some((name, new_name))
                    }
                    _ => None,
                };
                if let Some((name, new_name)) = renamed {
                    backend.fetch_preferences().rename(&request.id, name, new_name).await?;
                }
                if let (RepositoryRemoteAction::Remove { name }, true) = (&request.action, result.is_applied()) {
                    backend.fetch_preferences().remove(&request.id, name).await?;
                }
                let remotes = with_fetch_preferences(backend, &request.id, result.remotes()).await?;
                backend.configure_background_fetch(owner_id, &request.id, &remotes);
                Ok(result.with_remotes(remotes))
            };
            applied
                .await
                .map_err(|error| map_git_failure(error, "Git could not change the remotes of this repository."))
        })
        .await
}

/// `repository:preview-push`: reviews a force push and keeps the review for the confirmation.
///
/// The review is made for the tab as it was when the request arrived. When the tab or the window
/// was closed while Git was being asked, the reviews of that window and repository are dropped
/// and the request fails, so a review never outlives the tab it was shown in.
pub(super) async fn preview_push(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryPushPreviewRequest,
) -> Result<RepositoryPushPreview> {
    let session = backend.operation_session(owner_id, &request.id)?;
    let session_generation = backend.session_generation(owner_id, &request.id);
    let owner_generation = backend.owner_generation(owner_id);
    let reviews = backend.extension::<PushReviews>();
    let runner = backend.runner();
    let preview = reviews
        .store()
        .preview(runner.as_ref(), session.cwd(), owner_id, &request)
        .await?;
    let still_open = backend.operation_session(owner_id, &request.id).and_then(|_| {
        if session_generation != backend.session_generation(owner_id, &request.id)
            || owner_generation != backend.owner_generation(owner_id)
        {
            return Err(Error::not_open(
                "This repository session closed during the push review.",
            ));
        }
        Ok(())
    });
    if let Err(error) = still_open {
        reviews.store().release(Some(owner_id), Some(&request.id));
        return Err(error);
    }
    Ok(preview)
}
