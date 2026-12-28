//! The seam the feature slices build on: a complete slice in miniature, and the hooks, ports and
//! scopes it relies on.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::support::{failure, refused, text};
use crate::backend::testing::TestBackend;
use crate::backend::{
    inherit_scopes, map_git_failure, operation_cancellation, Backend, BackgroundFetch, CommitDetailsTab, Extension,
    InspectionRequest, InspectorReads, InspectorTheme, MutationTrust, RepositoryLocation, WorktreeLocator,
    NOT_CONNECTED_MESSAGE,
};
use crate::dto::{OperationKind, OperationSource, OperationStatus, RepositoryOperation};
use crate::error::{BackendError, Error, ErrorCode, Result};
use crate::git::credential_broker::{Credential, CredentialContext, CredentialSource};
use crate::git::RunOptions;
use crate::git_args;
use crate::ipc::validate::{check, is_repository_id, len_between};
use crate::ipc::{channels, Caller, Envelope, OwnerId, RepositorySession, Router, Validate, Validation};
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::repositories::remote::RepositoryRemote;
use crate::testing::TempRepo;
use crate::watch::background_fetch_scheduler::BackgroundFetchTarget;

// ----- A slice in miniature -----

/// What the example slice keeps for the lifetime of the backend: the branch each window asked
/// for last, and what the backend told it.
#[derive(Default)]
struct Branches {
    requested: Mutex<HashMap<OwnerId, String>>,
    told: Mutex<Vec<String>>,
}

impl Branches {
    fn told(&self) -> Vec<String> {
        self.told.lock().unwrap().clone()
    }

    fn tell(&self, event: String) {
        self.told.lock().unwrap().push(event);
    }
}

impl Extension for Branches {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self::default()
    }

    fn repository_closed(&self, owner_id: OwnerId, repository_id: &str) {
        self.tell(format!("closed {owner_id} {}", &repository_id[..9]));
    }

    fn window_disposed(&self, owner_id: OwnerId) {
        self.requested.lock().unwrap().remove(&owner_id);
        self.tell(format!("disposed {owner_id}"));
    }

    fn document_loading(&self, owner_id: OwnerId) {
        self.tell(format!("loading {owner_id}"));
    }

    fn main_window_opened(&self, owner_id: OwnerId) {
        self.tell(format!("opened {owner_id}"));
    }

    fn shutdown(&self) {
        self.tell("shutdown".to_owned());
    }

    fn settled(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// `{ id, name }`: the repository and the branch to create in it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchRequest {
    id: String,
    name: String,
}

impl Validate for BranchRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        len_between(&self.name, 1, 200, "branch name")?;
        check(!self.name.starts_with('-'), "branch name")
    }
}

/// What a slice's `register` looks like: one extension, and one handler per channel.
fn register_example(router: &mut Router, backend: &Arc<Backend>) {
    // Created here, so it exists before the first window does.
    let _ = backend.extension::<Branches>();

    // A read: the session as the tab knows it, then Git through the coordinated runner. For an
    // untrusted repository the runner allows only what cannot run a program of the repository.
    let reads = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_LIST_REMOTES,
        move |caller: Caller, request: RepositorySession| {
            let backend = Arc::clone(&reads);
            async move {
                let session = backend.session_without_head(caller, &request.id).await?;
                let remotes = backend
                    .read_configured_remotes(session.id(), session.cwd())
                    .await
                    .map_err(|error| map_git_failure(error, "Git could not read the remotes of this repository."))?;
                backend.configure_background_fetch(caller, session.id(), &remotes);
                Ok(remotes)
            }
        },
    );

    // A mutation: refused next to a running operation, queued behind every earlier mutation of
    // the repository, and run with the trust gate open.
    let mutations = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_APPLY_REFERENCE_ACTION,
        move |caller: Caller, request: BranchRequest| {
            let backend = Arc::clone(&mutations);
            async move {
                let cached = backend.operation_session(caller, &request.id)?;
                backend
                    .with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
                        // Looked up again inside the queue: an earlier mutation may have moved HEAD.
                        let session = backend.worktree_session(caller, &request.id).await?;
                        backend
                            .runner()
                            .run(
                                &git_args!["branch", "--", &request.name],
                                RunOptions::new(session.cwd()),
                            )
                            .await
                            .map_err(|error| map_git_failure(error, "Git could not create the branch."))?;
                        backend
                            .extension::<Branches>()
                            .requested
                            .lock()
                            .unwrap()
                            .insert(caller.owner_id, request.name.clone());
                        Ok(json!({ "status": "applied", "message": format!("Created {}.", request.name) }))
                    })
                    .await
            }
        },
    );

    // An operation: accepted at once, run on its own task, reported to the window as events.
    let operations = Arc::clone(backend);
    router.register(
        channels::REPOSITORY_START_BISECT_OPERATION,
        move |caller: Caller, request: BranchRequest| {
            let backend = Arc::clone(&operations);
            async move {
                let cached = backend.operation_session(caller, &request.id)?;
                let descriptor = OperationDescriptor {
                    owner_id: caller.owner_id,
                    repository_id: cached.id().to_owned(),
                    kind: OperationKind::Reference,
                    source: OperationSource::User,
                    title: format!("Create {}", request.name),
                    command: format!("git branch -- {}", request.name),
                };
                let work = Arc::clone(&backend);
                backend.start_operation(descriptor, move |handle| async move {
                    work.with_repository_mutation(cached.mutation_key(), MutationTrust::Required, || async {
                        handle.set_command(&format!("git branch -- {}", request.name));
                        let created = work
                            .runner()
                            .run(
                                &git_args!["branch", "--", &request.name],
                                RunOptions::new(cached.cwd()).cancel(Some(handle.cancel.clone())),
                            )
                            .await;
                        Ok(match created {
                            Ok(result) => {
                                OperationOutcome::succeeded(format!("Created {}.", request.name), result.text())
                            }
                            Err(error) if error.is_cancelled() => return Err(error),
                            Err(error) => OperationOutcome::failed(
                                "Git could not create the branch.",
                                error
                                    .git_command()
                                    .map(|failure| failure.stderr.clone())
                                    .unwrap_or_default(),
                            ),
                        })
                    })
                    .await
                })
            }
        },
    );
}

/// A router with the example slice and nothing else, and the backend it talks to.
fn example() -> (TestBackend, Router) {
    let app = TestBackend::new();
    let mut router = Router::new();
    register_example(&mut router, &app.backend);
    (app, router)
}

async fn call<T: serde::de::DeserializeOwned>(
    router: &Router,
    owner: OwnerId,
    channel: &str,
    payload: Value,
) -> std::result::Result<T, BackendError> {
    match router.dispatch(Caller::main(owner), channel, payload).await {
        Envelope::Success { value, .. } => Ok(serde_json::from_value(value).expect("a value of the expected shape")),
        Envelope::Failure { error, .. } => Err(error),
    }
}

#[tokio::test]
async fn a_slice_handler_reads_mutates_and_runs_an_operation_through_the_seam() {
    let repository = TempRepo::with_commit().await;
    repository
        .git(&["remote", "add", "origin", "https://example.test/project.git"])
        .await;
    let (app, router) = example();
    let summary = app.open(1, &repository).await;
    let session = json!({ "id": summary.id });

    // The read works before trust; the mutation and the operation do not.
    let remotes: Vec<RepositoryRemote> = call(&router, 1, channels::REPOSITORY_LIST_REMOTES, session.clone())
        .await
        .unwrap();
    assert_eq!(remotes.len(), 1);
    assert_eq!(remotes[0].name, "origin");
    let branch = |name: &str| json!({ "id": summary.id, "name": name });
    let untrusted = refused(
        call::<Value>(&router, 1, channels::REPOSITORY_APPLY_REFERENCE_ACTION, branch("first")).await,
        ErrorCode::RepositoryUntrusted,
    );
    assert_eq!(
        untrusted.message,
        "Trust this repository before running operations or configured programs."
    );
    let accepted: RepositoryOperation = call(&router, 1, channels::REPOSITORY_START_BISECT_OPERATION, branch("first"))
        .await
        .unwrap();
    let ended = app.finished(1, &accepted.id).await;
    assert_eq!(ended.status, OperationStatus::Failed);
    assert_eq!(
        ended.message,
        "Trust this repository before running operations or configured programs."
    );
    assert_eq!(repository.git(&["branch", "--list", "first"]).await, "");

    app.trust(1, &summary.id).await;
    let applied: Value = call(&router, 1, channels::REPOSITORY_APPLY_REFERENCE_ACTION, branch("first"))
        .await
        .unwrap();
    assert_eq!(applied, json!({ "status": "applied", "message": "Created first." }));
    assert!(repository.git(&["branch", "--list", "first"]).await.contains("first"));
    let again = refused(
        call::<Value>(&router, 1, channels::REPOSITORY_APPLY_REFERENCE_ACTION, branch("first")).await,
        ErrorCode::OperationFailed,
    );
    assert_eq!(again.message, "Git could not create the branch.");

    app.shell.clear_events();
    let accepted: RepositoryOperation = call(
        &router,
        1,
        channels::REPOSITORY_START_BISECT_OPERATION,
        branch("second"),
    )
    .await
    .unwrap();
    assert_eq!(accepted.status, OperationStatus::Running);
    assert_eq!(accepted.repository_id, summary.id);
    let ended = app.finished(1, &accepted.id).await;
    assert_eq!(ended.status, OperationStatus::Succeeded);
    assert_eq!(ended.message, "Created second.");
    assert!(repository.git(&["branch", "--list", "second"]).await.contains("second"));
    let events = app.events(1, channels::EVENT_REPOSITORY_OPERATION_CHANGED);
    assert_eq!(events.last().unwrap()["status"], "succeeded");
    assert!(events.iter().all(|event| event["id"] == accepted.id.as_str()));

    // What the router refuses never reaches the handler; what the session refuses keeps its code.
    for forged in [
        json!({ "id": summary.id, "name": "" }),
        json!({ "id": summary.id, "name": "--force" }),
        json!({ "id": summary.id, "name": "third", "cwd": "/etc" }),
    ] {
        refused(
            call::<Value>(&router, 1, channels::REPOSITORY_APPLY_REFERENCE_ACTION, forged).await,
            ErrorCode::InvalidRequest,
        );
    }
    let other_window = refused(
        call::<Value>(&router, 2, channels::REPOSITORY_APPLY_REFERENCE_ACTION, branch("third")).await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(other_window.message, "That repository is not open in this window.");

    // The slice's own state follows the window.
    let branches = app.backend.extension::<Branches>();
    assert_eq!(
        branches.requested.lock().unwrap().get(&1).map(String::as_str),
        Some("first")
    );
    app.backend.dispose_window(1);
    assert_eq!(branches.requested.lock().unwrap().get(&1), None);
}

#[tokio::test]
async fn a_slice_is_told_about_windows_repositories_and_the_shutdown_in_order() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = &app.backend;
    let branches = backend.extension::<Branches>();
    assert!(Arc::ptr_eq(&branches, &backend.extension::<Branches>()));

    backend.main_window_opened(1, "default").unwrap();
    backend.document_loading(1);
    let summary = app.open(1, &repository).await;
    let id = &summary.id[..9];
    backend.close(1, &summary.id).await.unwrap();
    // A close is announced when it is requested and again when the tab is gone.
    assert_eq!(
        branches.told(),
        [
            "opened 1".to_owned(),
            "loading 1".to_owned(),
            format!("closed 1 {id}"),
            format!("closed 1 {id}")
        ]
    );
    assert_eq!(backend.list_open(1).await.unwrap(), Vec::new());

    let summary = app.open(1, &repository).await;
    backend.dispose_window(1);
    assert_eq!(branches.told().last().map(String::as_str), Some("disposed 1"));
    // The window's sessions were gone before the slice was told.
    failure(backend.cached_session(1, &summary.id), ErrorCode::RepositoryNotOpen);

    backend.dispose();
    backend.dispose();
    let told = branches.told();
    assert_eq!(told.iter().filter(|event| *event == "shutdown").count(), 1);
    assert_eq!(told.last().map(String::as_str), Some("shutdown"));
    backend.settled().await;
}

struct Panics;

impl Extension for Panics {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self
    }

    fn window_disposed(&self, _owner_id: OwnerId) {
        panic!("a slice that fails");
    }
}

#[tokio::test]
async fn a_failing_slice_does_not_stop_a_window_from_being_disposed() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let _ = app.backend.extension::<Panics>();
    let branches = app.backend.extension::<Branches>();
    app.open(1, &repository).await;
    app.backend.dispose_window(1);
    assert_eq!(branches.told(), ["disposed 1"]);
    assert!(!app.backend.has_window(1));
    assert!(app.backend.state().watches.is_empty());
}

// ----- Scopes -----

#[tokio::test]
async fn an_operation_keeps_the_authorization_and_the_cancellation_it_was_started_with() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = Arc::clone(&app.backend);
    let summary = app.open(1, &repository).await;
    let descriptor = |title: &str| OperationDescriptor {
        owner_id: 1,
        repository_id: summary.id.clone(),
        kind: OperationKind::Fetch,
        source: OperationSource::User,
        title: title.to_owned(),
        command: String::new(),
    };
    let status = |backend: Arc<Backend>, cwd: PathBuf| async move {
        backend
            .runner()
            .run(&git_args!["status", "--porcelain=v2"], RunOptions::new(cwd))
            .await
    };
    assert!(operation_cancellation().is_none());

    // Without an authorization the operation's Git is restricted like any other.
    let (work, cwd) = (Arc::clone(&backend), repository.path.clone());
    let restricted = backend
        .start_operation(descriptor("Restricted"), move |_handle| async move {
            assert!(operation_cancellation().is_some());
            status(work, cwd).await?;
            Ok(OperationOutcome::succeeded("Read.", ""))
        })
        .unwrap();
    let ended = app.finished(1, &restricted.id).await;
    assert_eq!(ended.status, OperationStatus::Failed);

    // Started inside an application action, the work is authorized on its own task, and so is
    // what it spawns with the scopes carried over.
    let (work, cwd) = (Arc::clone(&backend), repository.path.clone());
    let accepted = backend
        .application_action(|| async {
            backend.start_operation(descriptor("Authorized"), move |handle| async move {
                status(Arc::clone(&work), cwd.clone()).await?;
                let token = handle.cancel.clone();
                let spawned = tokio::spawn(inherit_scopes(async move {
                    let same = operation_cancellation().is_some();
                    (same, status(work, cwd).await.is_ok())
                }));
                let (cancellation, authorized) = spawned.await.map_err(|error| Error::internal(error.to_string()))?;
                assert!(!token.is_cancelled());
                Ok(OperationOutcome::succeeded(format!("{cancellation} {authorized}"), ""))
            })
        })
        .await
        .unwrap();
    let ended = app.finished(1, &accepted.id).await;
    assert_eq!(ended.status, OperationStatus::Succeeded, "{}", ended.message);
    assert_eq!(ended.message, "true true");

    // A task that is spawned without the scopes has neither.
    let (work, cwd) = (Arc::clone(&backend), repository.path.clone());
    let bare = backend
        .application_action(|| async {
            tokio::spawn(async move { status(work, cwd).await.is_ok() })
                .await
                .unwrap()
        })
        .await;
    assert!(!bare);
}

#[tokio::test]
async fn refuses_a_second_operation_for_a_repository_and_lists_commands_when_asked_for_verbose_output() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = Arc::clone(&app.backend);
    let summary = app.open_trusted(1, &repository).await;
    let descriptor = |command: &str| OperationDescriptor {
        owner_id: 1,
        repository_id: summary.id.clone(),
        kind: OperationKind::Fetch,
        source: OperationSource::User,
        title: "Fetch".to_owned(),
        command: command.to_owned(),
    };
    let release = Arc::new(Notify::new());
    let hold = Arc::clone(&release);
    let first = backend
        .start_operation(descriptor("git fetch origin"), move |handle| async move {
            hold.notified().await;
            handle.set_command("git fetch --prune origin");
            handle.set_command("git fetch --tags origin");
            Ok(OperationOutcome::succeeded("Fetched.", "done\n"))
        })
        .unwrap();
    let busy = failure(
        backend.start_operation(descriptor("git fetch"), |_handle| async {
            Ok(OperationOutcome::succeeded("Never.", ""))
        }),
        ErrorCode::OperationFailed,
    );
    assert_eq!(busy.message, "An operation is already running for this repository.");
    let session = failure(backend.operation_session(1, &summary.id), ErrorCode::OperationFailed);
    assert_eq!(session.message, busy.message);
    release.notify_one();
    let ended = app.finished(1, &first.id).await;
    // Without the preference the output is Git's alone.
    assert_eq!(ended.output, "done\n");
    assert_eq!(backend.operation_session(1, &summary.id).unwrap().id(), summary.id);

    let preferences = backend.productivity_preferences().read().await.unwrap();
    backend
        .productivity_preferences()
        .save(crate::backend::ProductivityPreferences {
            verbose_git_output: true,
            ..preferences
        })
        .await
        .unwrap();
    let verbose = backend
        .start_operation(descriptor("git fetch origin"), |handle| async move {
            handle.set_command("git fetch --prune origin");
            handle.set_command("git fetch --tags origin");
            Ok(OperationOutcome::succeeded("Fetched.", "done\n"))
        })
        .unwrap();
    let ended = app.finished(1, &verbose.id).await;
    assert_eq!(
        ended.output,
        "$ git fetch origin\n$ git fetch --prune origin\n$ git fetch --tags origin\ndone\n"
    );
}

// ----- Ports -----

struct Reads;

#[async_trait]
impl InspectorReads for Reads {
    async fn context(
        &self,
        backend: &Arc<Backend>,
        source_owner_id: OwnerId,
        request: &InspectionRequest,
    ) -> Result<Value> {
        let session = backend.session(source_owner_id, request.repository_id()).await?;
        Ok(json!({ "id": session.id(), "path": session.summary.path }))
    }
}

struct Worktrees(String);

#[async_trait]
impl WorktreeLocator for Worktrees {
    async fn worktree_path(
        &self,
        backend: &Arc<Backend>,
        owner_id: OwnerId,
        repository_id: &str,
        worktree_id: &str,
    ) -> Result<Option<String>> {
        backend.session_without_head(owner_id, repository_id).await?;
        Ok(worktree_id.ends_with(&"1".repeat(64)).then(|| self.0.clone()))
    }
}

#[tokio::test]
async fn asks_the_slices_for_what_only_they_know_and_refuses_while_they_are_not_connected() {
    let repository = TempRepo::with_commit().await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", &text(&linked)])
        .await;
    let app = TestBackend::builder().session_core_only().build();
    let backend = &app.backend;
    let summary = app.open(1, &repository).await;
    let request = InspectionRequest::CommitDetails {
        id: summary.id.clone(),
        commit_id: repository.head().await,
        tab: CommitDetailsTab::Commit,
        path: None,
        theme: InspectorTheme::System,
    };
    let worktree = |digit: &str| RepositoryLocation::Worktree {
        repository_id: summary.id.clone(),
        worktree_id: format!("worktree-{}", digit.repeat(64)),
    };

    let missing = failure(backend.inspector_context(1, &request).await, ErrorCode::Unavailable);
    assert_eq!(missing.message, NOT_CONNECTED_MESSAGE);
    failure(
        backend.resolve_location(1, &worktree("1")).await,
        ErrorCode::Unavailable,
    );

    backend.provide_inspector_reads(Arc::new(Reads));
    backend.provide_worktree_locator(Arc::new(Worktrees(text(&linked))));
    let context = backend.inspector_context(1, &request).await.unwrap();
    assert_eq!(context, json!({ "id": summary.id, "path": summary.path }));
    assert_eq!(
        backend.resolve_location(1, &worktree("1")).await.unwrap(),
        text(&linked)
    );
    let unlisted = failure(
        backend.resolve_location(1, &worktree("2")).await,
        ErrorCode::PathNotFound,
    );
    assert_eq!(unlisted.message, "That repository is no longer listed.");

    // The inspector window reads through a session of its own, which goes with either window.
    backend.attach_inspection_session(7, 1, &summary.id).await.unwrap();
    assert_eq!(backend.session(7, &summary.id).await.unwrap().owner_id, 7);
    let twice = failure(
        backend.attach_inspection_session(7, 1, &summary.id).await,
        ErrorCode::InvalidRequest,
    );
    assert_eq!(twice.message, "That inspector already has a repository.");
    failure(
        backend
            .attach_inspection_session(8, 1, &format!("repo-{}", "0".repeat(64)))
            .await,
        ErrorCode::RepositoryNotOpen,
    );
    // The inspector does not take part in the saved tabs.
    assert_eq!(backend.list_open(1).await.unwrap().len(), 1);
    backend.dispose_window(7);
    failure(backend.cached_session(7, &summary.id), ErrorCode::RepositoryNotOpen);
    assert_eq!(backend.session(1, &summary.id).await.unwrap().owner_id, 1);
}

struct Fetches {
    started: Mutex<Vec<BackgroundFetchTarget>>,
    seen: Notify,
}

#[async_trait]
impl BackgroundFetch for Fetches {
    async fn start(&self, backend: &Arc<Backend>, target: BackgroundFetchTarget) -> Result<RepositoryOperation> {
        self.started.lock().unwrap().push(target.clone());
        self.seen.notify_one();
        backend.start_operation(
            OperationDescriptor {
                owner_id: target.owner_id,
                repository_id: target.repository_id,
                kind: OperationKind::Fetch,
                source: OperationSource::Background,
                title: format!("Fetch {}", target.remote),
                command: format!("git fetch {}", target.remote),
            },
            |_handle| async { Ok(OperationOutcome::succeeded("Fetched.", "")) },
        )
    }
}

#[tokio::test]
async fn starts_automatic_fetches_through_the_slice_that_owns_fetching() {
    let repository = TempRepo::with_commit().await;
    repository
        .git(&["remote", "add", "origin", "https://example.test/project.git"])
        .await;
    let app = TestBackend::builder().session_core_only().build();
    let backend = &app.backend;
    let fetches = Arc::new(Fetches {
        started: Mutex::new(Vec::new()),
        seen: Notify::new(),
    });
    backend.provide_background_fetch(fetches.clone());
    let summary = app.open(1, &repository).await;

    // Nothing is fetched for a repository that is not trusted.
    assert_eq!(backend.run_background_fetch_now(1, &summary.id).await, None);
    app.trust(1, &summary.id).await;
    let operation_id = backend
        .run_background_fetch_now(1, &summary.id)
        .await
        .expect("a trusted repository with a remote is fetched");
    let ended = app.finished(1, &operation_id).await;
    assert_eq!(ended.source, OperationSource::Background);
    assert_eq!(ended.status, OperationStatus::Succeeded);
    let targets = fetches.started.lock().unwrap().clone();
    assert_eq!(targets[0].owner_id, 1);
    assert_eq!(targets[0].repository_id, summary.id);
    assert_eq!(targets[0].remote, "origin");

    // Turning automatic fetching off, or closing the tab, takes the repository off the schedule.
    backend.set_automatic_fetch(false).await.unwrap();
    assert_eq!(backend.run_background_fetch_now(1, &summary.id).await, None);
    backend.set_automatic_fetch(true).await.unwrap();
    assert!(backend.run_background_fetch_now(1, &summary.id).await.is_some());
    backend.close(1, &summary.id).await.unwrap();
    assert_eq!(backend.run_background_fetch_now(1, &summary.id).await, None);
}

#[tokio::test]
async fn reaches_every_kind_of_window_with_an_event() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let backend = &app.backend;
    let summary = app.open(1, &repository).await;
    backend.attach_inspection_session(7, 1, &summary.id).await.unwrap();
    app.shell.clear_events();

    backend.emit(Caller::main(2), channels::EVENT_SETTINGS_CHANGED, Value::Null);
    assert_eq!(app.events(2, channels::EVENT_SETTINGS_CHANGED).len(), 1);
    assert_eq!(app.events(1, channels::EVENT_SETTINGS_CHANGED).len(), 0);

    backend.workspaces_changed();
    for owner in [1, 2] {
        assert_eq!(app.events(owner, channels::EVENT_WORKSPACE_CHANGED).len(), 1);
    }
    assert_eq!(app.events(7, channels::EVENT_WORKSPACE_CHANGED).len(), 0);

    app.shell.clear_events();
    backend.settings_changed();
    for owner in [1, 2, 7] {
        assert_eq!(app.events(owner, channels::EVENT_SETTINGS_CHANGED).len(), 1, "{owner}");
    }
    backend.dispose_window(7);
    app.shell.clear_events();
    backend.settings_changed();
    assert_eq!(app.events(7, channels::EVENT_SETTINGS_CHANGED).len(), 0);
}

/// Accounts that answer for one host.
struct Accounts;

#[async_trait]
impl CredentialSource for Accounts {
    async fn available(&self) -> bool {
        true
    }

    async fn scopes(&self) -> Result<Vec<String>> {
        Ok(vec!["https://git.example.test".to_owned()])
    }

    async fn get(&self, context: &CredentialContext) -> Result<Option<Credential>> {
        Ok((context.host == "git.example.test").then(|| Credential {
            username: "fixture".to_owned(),
            password: "secret".to_owned(),
        }))
    }
}

#[tokio::test]
async fn git_asks_the_accounts_a_slice_connected_and_nobody_before_and_after() {
    let app = TestBackend::builder().session_core_only().build();
    let credentials = Arc::clone(app.backend.git_credentials());
    let context = |host: &str| CredentialContext {
        protocol: "https".to_owned(),
        host: host.to_owned(),
        path: "team/project.git".to_owned(),
        username: String::new(),
    };

    assert!(!credentials.available().await);
    assert_eq!(credentials.scopes().await.unwrap(), Vec::<String>::new());
    assert_eq!(credentials.get(&context("git.example.test")).await.unwrap(), None);

    credentials.connect(Arc::new(Accounts));
    assert!(credentials.available().await);
    assert_eq!(credentials.scopes().await.unwrap(), ["https://git.example.test"]);
    let answered = credentials.get(&context("git.example.test")).await.unwrap().unwrap();
    assert_eq!(answered.username, "fixture");
    assert_eq!(credentials.get(&context("other.example.test")).await.unwrap(), None);

    app.backend.dispose();
    assert!(!credentials.available().await);
    assert_eq!(credentials.get(&context("git.example.test")).await.unwrap(), None);
}
