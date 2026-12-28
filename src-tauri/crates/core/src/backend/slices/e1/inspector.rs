//! The reads that decide whether an inspector window can open.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

use super::{read_blame_of, read_file_history_of, read_history_page};
use crate::backend::{Backend, CommitDetailsTab, InspectionRequest, InspectorReads, InspectorTheme};
use crate::error::{Error, Result};
use crate::ipc::OwnerId;
use crate::repositories::file_history::{
    self, RepositoryBlameContext, RepositoryBlameRequest, RepositoryFileHistoryContext, RepositoryFileHistoryRequest,
    RepositoryHistoryCommit,
};
use crate::repositories::history::{RepositoryHistoryFilter, RepositoryHistoryReference, RepositoryHistoryRequest};

/// `repositoryCommitDetailsContextSchema`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CommitDetailsContext {
    repository_id: String,
    commit: RepositoryHistoryCommit,
    references: Vec<RepositoryHistoryReference>,
    tab: CommitDetailsTab,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    theme: InspectorTheme,
}

fn theme_of(theme: InspectorTheme) -> file_history::InspectorTheme {
    match theme {
        InspectorTheme::System => file_history::InspectorTheme::System,
        InspectorTheme::Light => file_history::InspectorTheme::Light,
        InspectorTheme::Dark => file_history::InspectorTheme::Dark,
    }
}

/// Answers the port with the reads of this slice, made as the window that opens the inspector.
pub(super) struct SliceInspectorReads;

#[async_trait]
impl InspectorReads for SliceInspectorReads {
    async fn context(
        &self,
        backend: &Arc<Backend>,
        source_owner_id: OwnerId,
        request: &InspectionRequest,
    ) -> Result<Value> {
        let context = match request.clone() {
            InspectionRequest::CommitDetails {
                id,
                commit_id,
                tab,
                path,
                theme,
            } => {
                let history = RepositoryHistoryRequest {
                    sort_order: None,
                    id: id.clone(),
                    offset: 0,
                    limit: 1,
                    filter: Some(RepositoryHistoryFilter::Reference {
                        target: commit_id.clone(),
                    }),
                    anchor: None,
                    mode: None,
                    read_id: None,
                };
                let page = read_history_page(backend, source_owner_id, history).await?;
                let commit = page
                    .commits
                    .into_iter()
                    .find(|commit| commit.id == commit_id)
                    .ok_or_else(|| Error::invalid_request("That commit is no longer available."))?;
                serde_json::to_value(CommitDetailsContext {
                    repository_id: id,
                    commit,
                    references: page.references,
                    tab,
                    path,
                    theme,
                })
            }
            InspectionRequest::FileHistory {
                id,
                commit_id,
                path,
                scope,
                read_id,
                theme,
            } => {
                let history = RepositoryFileHistoryRequest {
                    id: id.clone(),
                    commit_id: commit_id.clone(),
                    path: path.clone(),
                    scope,
                    read_id,
                };
                read_file_history_of(backend, source_owner_id, history).await?;
                serde_json::to_value(RepositoryFileHistoryContext {
                    repository_id: id,
                    commit_id,
                    path,
                    theme: theme_of(theme),
                    scope,
                })
            }
            // The window that asks for a blame inspector does not name the read: `read_id` is
            // accepted by the contract and has no effect.
            InspectionRequest::Blame {
                id,
                commit_id,
                path,
                read_id: _,
                theme,
            } => {
                let blame = RepositoryBlameRequest {
                    id: id.clone(),
                    commit_id: commit_id.clone(),
                    path: path.clone(),
                    read_id: None,
                };
                read_blame_of(backend, source_owner_id, blame).await?;
                serde_json::to_value(RepositoryBlameContext {
                    repository_id: id,
                    commit_id,
                    path,
                    theme: theme_of(theme),
                })
            }
        };
        Ok(context?)
    }
}
