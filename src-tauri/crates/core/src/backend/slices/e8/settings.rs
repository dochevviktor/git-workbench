//! The Git settings of a repository or of the user, and the issue links configured in them.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use crate::backend::{map_git_failure, Backend, Extension, MutationTrust, Session};
use crate::error::{Error, Result};
use crate::git::Environment;
use crate::ipc::OwnerId;
use crate::repositories::settings::{
    global_config_path, read_git_settings, save_git_settings, GitSettings, OpenIssue, SaveGitSettings,
};

/// The environment that names the user's own configuration file: the one the backend was built
/// with ([`Backend::user_environment`]). In the application that is this process's, which its Git
/// processes inherit too; a test backend is built with an isolated one.
pub(super) struct GlobalConfiguration {
    environment: Mutex<Environment>,
}

impl Extension for GlobalConfiguration {
    fn create(backend: &Arc<Backend>) -> Self {
        Self {
            environment: Mutex::new(backend.user_environment()),
        }
    }
}

impl GlobalConfiguration {
    /// Points at a fixture's configuration, so that a test never reads or writes the user's.
    #[cfg(test)]
    pub(super) fn replace_environment(&self, environment: Environment) {
        *self.environment.lock().unwrap_or_else(PoisonError::into_inner) = environment;
    }

    async fn path(&self) -> Result<PathBuf> {
        let environment = self.environment.lock().unwrap_or_else(PoisonError::into_inner).clone();
        global_config_path(&environment).await
    }
}

fn repository_config(session: &Session) -> PathBuf {
    session.common_dir().join("config")
}

/// `getGitSettings`: the settings of an open repository, or the user's when `id` is `None`.
pub(super) async fn git_settings(backend: &Arc<Backend>, owner_id: OwnerId, id: Option<&str>) -> Result<GitSettings> {
    read(backend, owner_id, id)
        .await
        .map_err(|error| map_git_failure(error, "Git could not read the settings."))
}

async fn read(backend: &Arc<Backend>, owner_id: OwnerId, id: Option<&str>) -> Result<GitSettings> {
    let runner = backend.runner();
    let Some(repository_id) = id else {
        let path = backend.extension::<GlobalConfiguration>().path().await?;
        return read_git_settings(runner.as_ref(), None, &std::env::temp_dir(), &path).await;
    };
    // Git replaces its configuration file as a whole, so a running operation never leaves a half
    // written one to read.
    let session = backend.cached_session(owner_id, repository_id)?;
    read_git_settings(
        runner.as_ref(),
        Some(repository_id),
        session.cwd(),
        &repository_config(&session),
    )
    .await
}

/// `saveGitSettings`. The user's configuration belongs to no repository: its save has a queue of
/// its own and needs no repository to be trusted.
pub(super) async fn save(backend: &Arc<Backend>, owner_id: OwnerId, request: &SaveGitSettings) -> Result<GitSettings> {
    write(backend, owner_id, request)
        .await
        .map_err(|error| map_git_failure(error, "Git could not save the settings."))
}

async fn write(backend: &Arc<Backend>, owner_id: OwnerId, request: &SaveGitSettings) -> Result<GitSettings> {
    let runner = backend.runner();
    let Some(repository_id) = request.id.as_deref() else {
        let path = backend.extension::<GlobalConfiguration>().path().await?;
        let directory = std::env::temp_dir();
        return backend
            .with_repository_mutation(&path.to_string_lossy(), MutationTrust::NotRequired, || {
                backend.application_action(|| save_git_settings(runner.as_ref(), &directory, &path, request))
            })
            .await;
    };
    let cached = backend.operation_session(owner_id, repository_id)?;
    backend
        .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
            let current = backend.operation_session(owner_id, repository_id)?;
            save_git_settings(runner.as_ref(), current.cwd(), &repository_config(&current), request).await
        })
        .await
}

/// Opens the page of an issue named in a commit message in the browser.
pub(super) async fn open_issue(backend: &Arc<Backend>, owner_id: OwnerId, request: &OpenIssue) -> Result<()> {
    let settings = git_settings(backend, owner_id, Some(&request.id)).await?;
    let rule = settings
        .issue_rule
        .ok_or_else(|| Error::operation_failed("Configure repository issue links first."))?;
    let url = rule.url.replacen("{id}", &request.number, 1);
    backend.shell().open_external(&url).await
}
