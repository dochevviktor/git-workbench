//! What the AI channels add to the service: the file dialogs of a setup, and the rule that a
//! preview or a transmission belongs to a repository open in the calling window.

use std::sync::Arc;

use super::{pick_file, Services};
use crate::ai::openai_provider::AiResult;
use crate::ai::service::{
    AiCancel, AiConfigure, AiFileKind, AiPreview, AiPreviewRequest, AiSend, AiSettings, AiTarget,
};
use crate::backend::Backend;
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::shell::OpenDialog;

/// Sets up a provider. The user selects the key file or the agent program in a dialog.
pub(super) async fn configure(backend: &Arc<Backend>, owner_id: OwnerId, request: AiConfigure) -> Result<AiSettings> {
    let services = backend.extension::<Services>();
    let before = services.ai.get_settings().await?;
    let settings = services
        .ai
        .configure(owner_id, request, |kind| {
            let title = match kind {
                AiFileKind::Key => "Select AI API key file (session only)",
                AiFileKind::Executable => "Select installed AI agent executable",
            };
            let dialog = OpenDialog {
                title: Some(title.to_owned()),
                ..OpenDialog::default()
            };
            async move { pick_file(backend, owner_id, dialog).await }
        })
        .await?;
    // A dismissed dialog changed nothing.
    if settings != before {
        backend.settings_changed();
    }
    Ok(settings)
}

/// Turns AI off in every window.
pub(super) fn disable(backend: &Arc<Backend>) -> AiSettings {
    let settings = backend.extension::<Services>().ai.disable();
    backend.settings_changed();
    settings
}

/// Collects what would be sent, for review. Nothing is transmitted, and nothing in the repository
/// changes: an operation that runs there keeps nobody from asking.
pub(super) async fn preview(backend: &Arc<Backend>, owner_id: OwnerId, request: AiPreviewRequest) -> Result<AiPreview> {
    // This can be the first request of a window whose tabs are still being restored.
    backend.ensure_sessions(owner_id).await?;
    let session = backend.cached_session(owner_id, &request.id)?;
    if !matches!(request.target, AiTarget::Range { .. }) && session.worktree_path().is_none() {
        return Err(Error::unavailable("Staged AI messages require a working tree."));
    }
    let services = backend.extension::<Services>();
    let preview = services
        .ai
        .preview(backend.runner().as_ref(), owner_id, session.cwd(), request)
        .await?;
    // A tab that closed between the lookup and the service's registration cancelled nothing.
    if let Err(closed) = backend.cached_session(owner_id, session.id()) {
        services.ai.cancel(owner_id, Some(session.id()));
        return Err(closed);
    }
    Ok(preview)
}

/// Transmits a reviewed preview.
pub(super) async fn send(backend: &Arc<Backend>, owner_id: OwnerId, request: AiSend) -> Result<AiResult> {
    backend.ensure_sessions(owner_id).await?;
    backend.cached_session(owner_id, &request.id)?;
    backend.extension::<Services>().ai.send(owner_id, request).await
}

pub(super) fn cancel(backend: &Arc<Backend>, owner_id: OwnerId, request: &AiCancel) {
    backend
        .extension::<Services>()
        .ai
        .cancel(owner_id, request.id.as_deref());
}
