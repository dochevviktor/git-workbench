//! `repository:clone` and `repository:test-connection`: operations that have no open repository
//! behind them, so they are started in the operation registry directly.

use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::network::url_refusal;
use crate::backend::{Backend, REPOSITORY_READ_TIMEOUT_MS};
use crate::dto::{FailureReason, OperationKind, OperationResult, OperationSource, RepositoryOperation};
use crate::error::{Error, Result};
use crate::git::{AuthPolicy, RunOptions};
use crate::git_args;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_remote_name, is_repository_id, is_repository_path, len_between, Validate,
    Validation,
};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationHandle, OperationOutcome, OperationStart};
use crate::repositories::network::{display_command, run_network_operation, NetworkPlan};
use crate::repositories::remote::{is_remote_url, is_standalone_repository_url, read_remotes};
use crate::repositories::unfinished_clone::{remove_unfinished_clone, Leftover};

/// Without the white space JavaScript's `trim` removes from both ends.
fn trimmed(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// One folder name: not `.` or `..`, no separator, no control character, no leading dash.
fn is_folder_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name
            .chars()
            .any(|character| matches!(character, '\\' | '/' | '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// `repositoryCloneRequestSchema`. The schema trims the folder name; so does [`Self::folder`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RepositoryCloneRequest {
    pub url: String,
    pub parent_path: String,
    pub name: String,
}

impl RepositoryCloneRequest {
    /// The name of the folder to create, as the schema hands it on.
    fn folder(&self) -> &str {
        trimmed(&self.name)
    }
}

impl Validate for RepositoryCloneRequest {
    fn validate(&self) -> Validation {
        check(is_remote_url(&self.url), "clone url")?;
        check(is_repository_path(&self.parent_path), "clone parent path")?;
        len_between(self.folder(), 1, 240, "clone folder name")?;
        check(is_folder_name(self.folder()), "clone folder name")
    }
}

/// `repositoryConnectionRequestSchema`: a URL, or a remote of an open repository.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum RepositoryConnectionRequest {
    Url { url: String },
    Remote { id: String, name: String },
}

impl Validate for RepositoryConnectionRequest {
    fn validate(&self) -> Validation {
        match self {
            Self::Url { url } => check(is_remote_url(url), "connection url"),
            Self::Remote { id, name } => {
                check(is_repository_id(id), "repository id")?;
                check(is_remote_name(name), "remote name")
            }
        }
    }
}

/// The identifier of an operation that has no open repository: `repo-` and the SHA-256 of what
/// it works on.
fn synthetic_repository_id(subject: &str) -> String {
    format!("repo-{}", hex::encode(Sha256::digest(subject.as_bytes())))
}

/// Starts an operation in the registry itself: outside any repository's operation scope.
fn start<Work, Fut>(backend: &Backend, descriptor: OperationDescriptor, work: Work) -> Result<RepositoryOperation>
where
    Work: FnOnce(OperationHandle) -> Fut + Send + 'static,
    Fut: Future<Output = Result<OperationOutcome>> + Send + 'static,
{
    backend
        .operations()
        .start(descriptor, work)
        .map_err(|refusal| match refusal {
            OperationStart::Busy => Error::operation_failed("An operation is already running for this repository."),
            OperationStart::ShutDown | OperationStart::TooManyTools => Error::other(refusal),
        })
}

/// `repository:clone`: clones into a new folder and opens it as a tab of the window.
///
/// The folder is created by the operation and must not exist. After a failed or cancelled clone it
/// is removed again, unless it holds a file the clone did not write. The clone is opened only in
/// the window as it was when the request arrived: after the window's document was loaded again or
/// the window was closed, the clone succeeds without opening anything.
pub(super) async fn clone_repository(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryCloneRequest,
) -> Result<RepositoryOperation> {
    backend.require_git().await?;
    backend.ensure_sessions(owner_id).await?;
    if !is_standalone_repository_url(&request.url) {
        return Err(Error::invalid_request(
            "Use an absolute local path, file, HTTPS, SSH or Git URL without embedded credentials.",
        ));
    }
    let name = request.folder().to_owned();
    if !is_folder_name(&name) {
        return Err(Error::invalid_request("Choose a single destination folder name."));
    }
    if backend.list_open_cached(owner_id).len() >= backend.max_open_tabs() {
        return Err(Error::operation_failed(
            "Close a repository tab before cloning another repository.",
        ));
    }
    let parent = backend.canonical_directory(&request.parent_path).await?;
    let destination: PathBuf = Path::new(&parent).join(&name);
    let shown = destination.to_string_lossy().into_owned();
    let generation = backend.owner_generation(owner_id);
    let args = git_args![
        "-c",
        "protocol.ext.allow=never",
        "clone",
        "--progress",
        "--",
        &request.url,
        &shown,
    ];
    let plan = NetworkPlan {
        kind: OperationKind::Clone,
        title: format!("Clone '{name}'"),
        command: display_command(&args),
        args,
    };
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id: synthetic_repository_id(&format!("clone:{shown}")),
        kind: OperationKind::Clone,
        source: OperationSource::User,
        title: plan.title.clone(),
        command: plan.command.clone(),
    };
    let worker = Arc::clone(backend);
    start(backend, descriptor, move |handle| async move {
        let backend = worker;
        if handle.is_cancelled() {
            return Ok(
                OperationOutcome::failed("Clone cancelled before creating the destination.", "")
                    .reason(FailureReason::Cancelled),
            );
        }
        // Creating exactly this directory refuses an existing directory, link or file, also one
        // that appeared after the request was checked.
        if let Err(error) = tokio::fs::create_dir(&destination).await {
            let message = if error.kind() == ErrorKind::AlreadyExists {
                "The destination already exists. Choose a new folder name."
            } else {
                "The destination folder could not be created."
            };
            return Ok(OperationOutcome::failed(message, "").reason(FailureReason::Other));
        }
        let runner = backend.runner();
        let outcome = backend
            .application_action(|| {
                run_network_operation(runner.as_ref(), &plan, Path::new(&parent), &handle, AuthPolicy::Prompt)
            })
            .await;
        let cancelled = handle.is_cancelled();
        let outcome = match outcome {
            Ok(outcome) if outcome.succeeded && !cancelled => outcome,
            unfinished => {
                let left = backend
                    .application_action(|| remove_unfinished_clone(runner.as_ref(), &destination))
                    .await;
                let mut outcome = unfinished?;
                if cancelled {
                    outcome = OperationOutcome::failed("The clone was cancelled.", outcome.output)
                        .reason(FailureReason::Cancelled);
                }
                outcome.message.push_str(match left {
                    Leftover::Nothing => "",
                    Leftover::Removed => " The unfinished folder was removed.",
                    Leftover::Kept => {
                        " The new folder was kept, because it may hold files that are not from the clone. Look through it and delete it, or choose another name."
                    }
                });
                return Ok(outcome);
            }
        };
        if backend.owner_generation(owner_id) != generation || !backend.has_window(owner_id) {
            return Ok(OperationOutcome::succeeded(
                "Cloned. Open the destination to inspect it.",
                outcome.output,
            ));
        }
        // The new repository is trusted without a question. Trust is about configuration and hooks
        // that run programs, and none of them came from the remote: a clone receives objects and
        // references. Its configuration was written by Git from the arguments above, and its hooks
        // are those of the user's own template. The commit that was checked out can name filters
        // and submodules, but only the user's configuration says what a filter runs, and submodules
        // are not cloned with it.
        let opened = async {
            let mut summary = backend.open(owner_id, &shown, None).await?;
            backend.set_trust(owner_id, &summary.id, true).await?;
            summary.trusted = Some(true);
            OperationResult::new("clone", &summary)
        };
        Ok(match opened.await {
            Ok(result) => OperationOutcome {
                message: "Cloned and opened the repository.".to_owned(),
                ..outcome
            }
            .result(result),
            Err(_) => OperationOutcome {
                message: "Cloned. The repository could not be opened automatically; open the destination folder."
                    .to_owned(),
                ..outcome
            },
        })
    })
}

/// `repository:test-connection`: lists the references of a URL, or of a remote of an open
/// repository, as an operation. Nothing is fetched and nothing is written.
pub(super) async fn test_connection(
    backend: &Arc<Backend>,
    owner_id: OwnerId,
    request: RepositoryConnectionRequest,
) -> Result<RepositoryOperation> {
    backend.require_git().await?;
    let (cwd, url, repository_id, tab) = match request {
        RepositoryConnectionRequest::Remote { id, name } => {
            let session = backend.session_without_head(owner_id, &id).await?;
            let cwd = session.cwd().to_path_buf();
            let runner = backend.runner();
            let remotes = read_remotes(runner.as_ref(), &cwd).await?;
            if !remotes.iter().any(|remote| remote.name == name) {
                return Err(Error::invalid_request("That remote no longer exists."));
            }
            if let Some(problem) = backend.configured_url_problem(&cwd, &name, false).await? {
                return Err(Error::invalid_request(url_refusal(&name, problem)));
            }
            let url = runner
                .run(
                    &git_args!["remote", "get-url", "--", &name],
                    RunOptions::new(&cwd).timeout_ms(REPOSITORY_READ_TIMEOUT_MS),
                )
                .await?
                .text();
            (cwd, trimmed(&url).to_owned(), id.clone(), Some(id))
        }
        RepositoryConnectionRequest::Url { url } => {
            if !is_standalone_repository_url(&url) {
                return Err(Error::invalid_request(
                    "Use an absolute local path or supported repository URL without embedded credentials.",
                ));
            }
            let repository_id = synthetic_repository_id(&format!("connection:{url}"));
            (std::env::temp_dir(), url, repository_id, None)
        }
    };
    let args = git_args!["-c", "protocol.ext.allow=never", "ls-remote", "--symref", "--", &url];
    let plan = NetworkPlan {
        kind: OperationKind::Connection,
        title: "Test Connection".to_owned(),
        command: display_command(&args),
        args,
    };
    let descriptor = OperationDescriptor {
        owner_id,
        repository_id,
        kind: OperationKind::Connection,
        source: OperationSource::User,
        title: plan.title.clone(),
        command: plan.command.clone(),
    };
    let worker = Arc::clone(backend);
    start(backend, descriptor, move |handle| async move {
        let backend = worker;
        let runner = backend.runner();
        let run = || run_network_operation(runner.as_ref(), &plan, &cwd, &handle, AuthPolicy::Prompt);
        let outcome = match tab {
            // A remote is the repository's own configuration: it is asked only while trusted.
            Some(id) => {
                let session = backend.cached_session(owner_id, &id)?;
                backend.authorized(session.common_dir(), run).await?
            }
            None => backend.application_action(run).await?,
        };
        Ok(if outcome.succeeded {
            OperationOutcome {
                message: "Connection succeeded.".to_owned(),
                ..outcome
            }
        } else {
            outcome
        })
    })
}
