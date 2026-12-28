//! Trust, the Git that is installed, and the queue of mutations per repository.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Notify;

use super::support::{directory, failure, refused, text, Switch, Unsupported};
use crate::backend::testing::TestBackend;
use crate::backend::{operation_cancellation, GitStatus, MutationTrust};
use crate::dto::{HeadState, OperationKind, OperationSource, OperationStatus, WorkingTreeState};
use crate::error::{Error, ErrorCode, GitError};
use crate::git::capabilities::MINIMUM_GIT_VERSION;
use crate::git::{GitRun, GitRunner, GitRunnerOptions, RunOptions};
use crate::git_args;
use crate::ipc::{channels, Caller, Envelope, InspectorKind, WindowKind};
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::testing::{isolated_environment, test_runner, TempRepo};

/// A repository with three commits and a linked worktree next to it.
async fn fixture() -> (TempRepo, PathBuf) {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("second.txt", "two\n", "second").await;
    repository.commit_file("third.txt", "three\n", "third").await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", &text(&linked)])
        .await;
    (repository, linked)
}

fn descriptor(owner_id: u32, repository_id: &str, title: &str) -> OperationDescriptor {
    OperationDescriptor {
        owner_id,
        repository_id: repository_id.to_owned(),
        kind: OperationKind::CustomCommand,
        source: OperationSource::User,
        title: title.to_owned(),
        command: String::new(),
    }
}

#[tokio::test]
async fn keeps_git_ownership_checks_intact() {
    let (repository, _linked) = fixture().await;
    let global = repository.sibling("global-config");
    std::fs::write(&global, "").unwrap();
    let before = std::fs::read(repository.git_dir().join("config")).unwrap();
    let mut environment = isolated_environment();
    environment.set("GIT_CONFIG_GLOBAL", global.clone().into_os_string());
    environment.set("GIT_CONFIG_NOSYSTEM", "1");
    environment.set("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
    let suspicious: Arc<dyn GitRun> = Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    }));
    let runner = Switch::new(suspicious, test_runner());
    let app = TestBackend::builder().runner(runner.clone()).build();

    let refused = failure(
        app.backend.open(1, &text(&repository.path), None).await,
        ErrorCode::OperationFailed,
    );
    assert!(refused.message.contains("ownership"), "{}", refused.message);
    assert_eq!(std::fs::read_to_string(&global).unwrap(), "");
    assert_eq!(std::fs::read(repository.git_dir().join("config")).unwrap(), before);
    assert_eq!(app.backend.list_open(1).await.unwrap(), Vec::new());

    runner.flip();
    let opened = app.backend.open(1, &text(&repository.path), None).await.unwrap();
    app.backend.set_trust(1, &opened.id, true).await.unwrap();
    assert_eq!(std::fs::read(repository.git_dir().join("config")).unwrap(), before);
}

#[tokio::test]
async fn opens_without_trust_persists_shared_worktree_trust_and_revokes_it() {
    let (repository, linked_path) = fixture().await;
    let app = TestBackend::new();
    let service = &app.backend;
    let opened = service.open(1, &text(&repository.path), None).await.unwrap();
    assert_eq!(opened.trusted, Some(false));
    assert_eq!(opened.working_tree.state, WorkingTreeState::Unknown);
    assert_eq!(opened.head.state, HeadState::Branch);

    // Before trust the repository's objects can be read and its working tree cannot.
    let session = service.session(1, &opened.id).await.unwrap();
    assert!(!session.trusted());
    let log = service
        .runner()
        .run(
            &git_args!["rev-list", "--count", "HEAD"],
            RunOptions::new(session.cwd()),
        )
        .await
        .unwrap();
    assert_eq!(log.text().trim(), "3");
    let status = service
        .runner()
        .run(&git_args!["status", "--porcelain=v2"], RunOptions::new(session.cwd()))
        .await;
    let untrusted = failure(status, ErrorCode::RepositoryUntrusted);
    assert_eq!(
        untrusted.message,
        "Trust this repository to inspect working changes, run Git operations or launch configured programs."
    );
    let gate_closed = failure(
        service.authorized(session.common_dir(), || async { Ok(()) }).await,
        ErrorCode::RepositoryUntrusted,
    );
    assert_eq!(
        gate_closed.message,
        "Trust this repository before running operations or configured programs."
    );
    let queue_closed = failure(
        service
            .with_repository_mutation(session.mutation_key(), MutationTrust::Required, || async { Ok(()) })
            .await,
        ErrorCode::RepositoryUntrusted,
    );
    assert_eq!(queue_closed.message, gate_closed.message);

    let other_window = failure(
        service.set_trust(2, &opened.id, true).await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(other_window.message, "Open this repository before changing its trust.");
    service.set_trust(1, &opened.id, true).await.unwrap();
    let trusted = service.list_open(1).await.unwrap().remove(0);
    assert_eq!(trusted.trusted, Some(true));
    assert_eq!(trusted.working_tree.state, WorkingTreeState::Clean);
    let session = service.session(1, &opened.id).await.unwrap();
    assert!(session.trusted());
    let status = service
        .authorized(session.common_dir(), || async {
            service
                .runner()
                .run(&git_args!["status", "--porcelain=v2"], RunOptions::new(session.cwd()))
                .await
        })
        .await
        .unwrap();
    assert_eq!(status.text(), "");

    let linked = service.open(1, &text(&linked_path), None).await.unwrap();
    assert_eq!(linked.trusted, Some(true));
    let restored = TestBackend::builder().profile(app.profile()).build();
    let again = restored.backend.open(3, &text(&repository.path), None).await.unwrap();
    assert_eq!(again.trusted, Some(true));

    service.set_trust(1, &linked.id, false).await.unwrap();
    let open = service.list_open(1).await.unwrap();
    assert_eq!(open.len(), 2);
    assert!(open.iter().all(|entry| entry.trusted == Some(false)));
    assert!(open
        .iter()
        .all(|entry| entry.working_tree.state == WorkingTreeState::Unknown));

    let inspector = Caller {
        owner_id: 1,
        kind: WindowKind::Inspector(InspectorKind::CommitDetails),
    };
    let request = json!({ "id": opened.id, "trusted": true });
    match app.call_as(inspector, channels::REPOSITORY_SET_TRUST, request).await {
        Envelope::Failure { error, .. } => assert_eq!(error.code, ErrorCode::Forbidden),
        Envelope::Success { .. } => panic!("an inspector must not change trust"),
    }
    refused(
        app.call::<Value>(
            1,
            channels::REPOSITORY_SET_TRUST,
            json!({ "id": opened.id, "trusted": "yes" }),
        )
        .await,
        ErrorCode::InvalidRequest,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let trust = app.profile().join("recent-repositories.json.trust");
        assert_eq!(std::fs::metadata(trust).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn reports_unsupported_git_and_refuses_to_open_with_it() {
    let (_root, cwd) = directory("repository");
    let app = TestBackend::builder()
        .runner(Arc::new(Unsupported { version: "2.24.9" }))
        .build();
    let info = app.backend.git_info().await;
    assert_eq!(info.status, GitStatus::Unsupported);
    assert_eq!(info.minimum_version.as_deref(), Some(MINIMUM_GIT_VERSION));
    assert_eq!(info.version.as_deref(), Some("2.24.9"));
    let unavailable = failure(app.backend.open(1, &text(&cwd), None).await, ErrorCode::GitUnavailable);
    assert!(unavailable.message.contains("2.43.0"), "{}", unavailable.message);
    failure(
        app.backend.initialize(1, &text(&cwd), false).await,
        ErrorCode::GitUnavailable,
    );
    let routed: Value = app.call(1, channels::GIT_GET_INFO, Value::Null).await.unwrap();
    assert_eq!(routed["status"], "unsupported");
    assert_eq!(routed["minimumVersion"], "2.43.0");
    assert_eq!(routed["capabilities"]["supported"], false);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Topology {
    LinkedWorktree,
    Submodule,
}

async fn serializes_with_its_parent(topology: Topology) {
    let (repository, linked_path) = fixture().await;
    let other = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2, 3]).build();
    let service = Arc::clone(&app.backend);
    let first = app.open_trusted(1, &repository).await;
    let child_path: PathBuf = match topology {
        Topology::LinkedWorktree => linked_path,
        Topology::Submodule => {
            repository
                .git(&[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "--quiet",
                    &text(&other.path),
                    "child",
                ])
                .await;
            repository.path.join("child")
        }
    };
    let linked = service.open(2, &text(&child_path), None).await.unwrap();
    if topology == Topology::Submodule {
        service.set_trust(2, &linked.id, true).await.unwrap();
    }
    let independent = app.open_trusted(3, &other).await;
    match topology {
        Topology::LinkedWorktree => assert_eq!(linked.common_dir, first.common_dir),
        Topology::Submodule => assert!(Path::new(&linked.common_dir).starts_with(&first.common_dir)),
    }

    // A job holds its repository's queue until it is released or cancelled, and leaves a marker
    // once its turn has come.
    let job = |owner: u32, summary: &crate::dto::RepositorySummary, marker: &Path, hold: Option<Arc<Notify>>| {
        let (backend, key, marker) = (Arc::clone(&service), summary.common_dir.clone(), marker.to_owned());
        service
            .start_operation(
                descriptor(owner, &summary.id, "P01 fixture"),
                move |_handle| async move {
                    backend
                        .with_repository_mutation(&key, MutationTrust::Required, || async {
                            std::fs::write(&marker, "ran").map_err(Error::from)?;
                            if let Some(hold) = hold {
                                let cancel = operation_cancellation().expect("an operation is in scope");
                                tokio::select! {
                                    () = hold.notified() => {}
                                    () = cancel.cancelled() => return Err(Error::from(GitError::Cancelled)),
                                }
                            }
                            Ok(OperationOutcome::succeeded("Done.", ""))
                        })
                        .await
                },
            )
            .unwrap()
    };
    let marker = repository.sibling("active");
    let queued_marker = repository.sibling("queued");
    let independent_marker = repository.sibling("independent");
    let never = Arc::new(Notify::new());
    let active = job(1, &first, &marker, Some(Arc::clone(&never)));
    app.eventually(|| marker.exists().then_some(()))
        .await
        .expect("the first job starts");

    let queued = job(2, &linked, &queued_marker, None);
    // The queued job is waiting behind the first one, not running.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!queued_marker.exists());
    service.cancel_operation(2, &queued.id);
    assert_eq!(app.finished(2, &queued.id).await.status, OperationStatus::Cancelled);
    assert!(!queued_marker.exists());

    let concurrent = job(3, &independent, &independent_marker, None);
    assert_eq!(app.finished(3, &concurrent.id).await.status, OperationStatus::Succeeded);
    let running = service
        .list_operations(1)
        .into_iter()
        .find(|operation| operation.id == active.id)
        .unwrap();
    assert_eq!(running.status, OperationStatus::Running);

    // The queue is free again for the child once the cancelled job has left it: a job that
    // arrives later still waits for the first one only.
    let later_marker = repository.sibling("later");
    let later = job(2, &linked, &later_marker, None);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!later_marker.exists());

    service.dispose();
    service.settled().await;
    assert!(!queued_marker.exists());
    assert!(!later_marker.exists());
    let _ = later;
}

#[tokio::test]
async fn serializes_a_linked_worktree_with_its_parent_cancels_queued_jobs_and_leaves_other_repositories_independent() {
    serializes_with_its_parent(Topology::LinkedWorktree).await;
}

#[tokio::test]
async fn serializes_a_submodule_with_its_parent_cancels_queued_jobs_and_leaves_other_repositories_independent() {
    serializes_with_its_parent(Topology::Submodule).await;
}

#[tokio::test]
async fn mutations_of_one_repository_run_in_the_order_they_were_requested_and_drop_shared_reads() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let service = Arc::clone(&app.backend);
    let summary = app.open_trusted(1, &repository).await;
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gate = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    let mut tasks = Vec::new();
    for index in 0..4 {
        let (service, key, order) = (Arc::clone(&service), summary.common_dir.clone(), Arc::clone(&order));
        let (gate, entered) = (Arc::clone(&gate), Arc::clone(&entered));
        tasks.push(tokio::spawn(async move {
            service
                .with_repository_mutation(&key, MutationTrust::Required, || async {
                    if index == 0 {
                        entered.notify_one();
                        gate.notified().await;
                    }
                    order.lock().unwrap().push(index);
                    Ok(index)
                })
                .await
        }));
        // Each request takes its place before the next one is made.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }
    entered.notified().await;
    assert_eq!(*order.lock().unwrap(), Vec::<i32>::new());
    gate.notify_one();
    for (index, task) in tasks.into_iter().enumerate() {
        assert_eq!(task.await.unwrap().unwrap(), index as i32);
    }
    assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3]);

    // A failing mutation releases the queue, and one that needs no trust runs for any repository.
    let failed: crate::error::Result<()> = service
        .with_repository_mutation(&summary.common_dir, MutationTrust::Required, || async {
            Err(Error::operation_failed("Refused."))
        })
        .await;
    failure(failed, ErrorCode::OperationFailed);
    let ran = AtomicBool::new(false);
    service
        .with_repository_mutation("/not/a/repository", MutationTrust::NotRequired, || async {
            ran.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
    assert!(ran.load(Ordering::SeqCst));
}
