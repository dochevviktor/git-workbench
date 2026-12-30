//! Repositories and windows that open and close while reads and operations are running.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::join_all;

use super::support::{failure, text, Probe};
use crate::backend::testing::TestBackend;
use crate::backend::{Backend, MutationTrust};
use crate::dto::{OperationKind, OperationSource, OperationStatus};
use crate::error::{Error, ErrorCode, Result};
use crate::git::RunOptions;
use crate::git_args;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::stores::named_workspaces::WorkspaceEdit;
use crate::testing::TempRepo;

/// What a request may fail with when its repository or window goes away underneath it.
fn tolerated<T>(result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            let allowed = error.is_cancelled()
                || error.as_expected().is_some_and(|expected| {
                    matches!(
                        expected.code,
                        ErrorCode::RepositoryNotOpen | ErrorCode::OperationFailed | ErrorCode::RepositoryUntrusted
                    )
                });
            assert!(allowed, "unexpected failure: {error:?}");
            None
        }
    }
}

fn descriptor(owner_id: u32, repository_id: &str) -> OperationDescriptor {
    OperationDescriptor {
        owner_id,
        repository_id: repository_id.to_owned(),
        kind: OperationKind::Fetch,
        source: OperationSource::User,
        title: "Fixture".to_owned(),
        command: "git fixture".to_owned(),
    }
}

/// Gives every window after the first a workspace of its own.
async fn separate_workspaces(backend: &Backend, owners: &[u32]) {
    backend.bind_workspace(owners[0], "default").unwrap();
    let mut revision = 0;
    for owner in &owners[1..] {
        let workspaces = backend
            .edit_workspace(
                owners[0],
                WorkspaceEdit::Create {
                    revision,
                    name: format!("Window {owner}"),
                },
            )
            .await
            .unwrap();
        revision = workspaces.revision;
        let id = workspaces.entries.last().unwrap().workspace.id.clone();
        backend.bind_workspace(*owner, &id).unwrap();
    }
}

#[tokio::test]
async fn a_read_that_waits_for_git_holds_up_nothing_else() {
    let held = TempRepo::with_commit().await;
    let free = TempRepo::with_commit().await;
    let third = TempRepo::with_commit().await;
    let probe = Probe::new();
    let app = TestBackend::builder()
        .runner(probe.clone())
        .main_windows(&[1, 2])
        .build();
    let backend = Arc::clone(&app.backend);
    separate_workspaces(&backend, &[1, 2]).await;
    let a = app.open_trusted(1, &held).await;
    let b = app.open_trusted(1, &free).await;

    probe.hold_next("symbolic-ref");
    let (reader, id) = (Arc::clone(&backend), a.id.clone());
    let pending = tokio::spawn(async move { reader.session(1, &id).await });
    probe.entered.notified().await;

    // While Git is still answering for the first repository, the same window reads another one,
    // opens a third, changes its tabs and trust, another window opens and closes, and a mutation
    // of the first repository runs.
    assert_eq!(backend.session(1, &b.id).await.unwrap().id(), b.id);
    let c = app.open_trusted(1, &third).await;
    backend.select_tab(1, &b.id).await.unwrap();
    backend
        .reorder_tabs(1, &[c.id.clone(), a.id.clone(), b.id.clone()])
        .await
        .unwrap();
    backend.set_trust(1, &b.id, false).await.unwrap();
    backend.close(1, &b.id).await.unwrap();
    let other = app.open(2, &free).await;
    assert_eq!(backend.session(2, &other.id).await.unwrap().owner_id, 2);
    backend.dispose_window(2);
    backend
        .with_repository_mutation(&a.common_dir, MutationTrust::Required, || async {
            backend
                .runner()
                .run(&git_args!["branch", "during-read"], RunOptions::new(&held.path))
                .await
                .map(|_| ())
        })
        .await
        .unwrap();
    assert!(!pending.is_finished());

    probe.release.notify_one();
    let session = pending.await.unwrap().unwrap();
    assert_eq!(session.id(), a.id);
    let open = backend.list_open(1).await.unwrap();
    assert_eq!(
        open.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        [c.id.as_str(), a.id.as_str()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_opens_do_not_pass_the_tab_limit() {
    let repositories = join_all((0..6).map(|_| TempRepo::with_commit())).await;
    let app = TestBackend::builder().max_open_tabs(2).build();
    let backend = Arc::clone(&app.backend);
    let opened = join_all(repositories.iter().map(|repository| {
        let (backend, path) = (Arc::clone(&backend), text(&repository.path));
        tokio::spawn(async move { backend.open(1, &path, None).await })
    }))
    .await;
    let mut accepted = 0;
    for outcome in opened {
        match outcome.unwrap() {
            Ok(_) => accepted += 1,
            Err(error) => assert!(error.as_expected().unwrap().message.starts_with("Close ")),
        }
    }
    assert_eq!(accepted, 2);
    assert_eq!(backend.list_open(1).await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_opens_of_one_repository_make_one_tab_and_one_watch() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = Arc::clone(&app.backend);
    let path = text(&repository.path);
    let opened = join_all((0..12).map(|_| {
        let (backend, path) = (Arc::clone(&backend), path.clone());
        tokio::spawn(async move { backend.open(1, &path, None).await })
    }))
    .await;
    let ids: Vec<String> = opened.into_iter().map(|joined| joined.unwrap().unwrap().id).collect();
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(backend.list_open(1).await.unwrap().len(), 1);
    assert_eq!(backend.state().watches.len(), 1);
    assert_eq!(
        backend
            .tab_preferences(1)
            .await
            .unwrap()
            .active_repository_id
            .as_deref(),
        Some(ids[0].as_str())
    );
    let restarted = app.restart().await;
    assert_eq!(restarted.backend.list_open(1).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_requests_of_a_window_restore_its_tabs_once() {
    let first = TempRepo::with_commit().await;
    let second = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let a = app.open(1, &first).await;
    let b = app.open(1, &second).await;
    let restarted = app.restart().await;
    let probe_free = Arc::clone(&restarted.backend);

    let listed = join_all((0..16).map(|index| {
        let (backend, id) = (
            Arc::clone(&probe_free),
            if index % 2 == 0 { a.id.clone() } else { b.id.clone() },
        );
        tokio::spawn(async move {
            if index % 4 == 0 {
                backend.list_open(1).await.map(|open| open.len())
            } else {
                backend.session(1, &id).await.map(|_| 2)
            }
        })
    }))
    .await;
    for joined in listed {
        assert_eq!(joined.unwrap().unwrap(), 2);
    }
    assert_eq!(restarted.backend.state().watches.len(), 2);
    let order: Vec<String> = restarted
        .backend
        .list_open(1)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(order, [a.id, b.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opens_closes_and_disposes_while_reads_mutations_and_operations_run() {
    const WINDOWS: u32 = 4;
    const ROUNDS: usize = 12;
    let repositories = [
        TempRepo::with_commit().await,
        TempRepo::with_commit().await,
        TempRepo::with_commit().await,
    ];
    let owners: Vec<u32> = (1..=WINDOWS).collect();
    let app = TestBackend::builder().main_windows(&owners).build();
    let backend = Arc::clone(&app.backend);
    separate_workspaces(&backend, &owners).await;
    for repository in &repositories {
        app.open_trusted(1, repository).await;
    }
    let paths: Vec<String> = repositories.iter().map(|repository| text(&repository.path)).collect();
    let mutations = Arc::new(AtomicUsize::new(0));
    // How many mutations are inside each repository's queue right now, and whether two ever were.
    let inside: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let overlapping = Arc::new(AtomicUsize::new(0));

    let mut tasks = Vec::new();
    for owner in owners.clone() {
        // Opens and closes every repository in turn.
        let (service, list) = (Arc::clone(&backend), paths.clone());
        tasks.push(tokio::spawn(async move {
            for round in 0..ROUNDS {
                let path = &list[(round + owner as usize) % list.len()];
                if let Some(summary) = tolerated(service.open(owner, path, None).await) {
                    tolerated(service.select_tab(owner, &summary.id).await);
                    tokio::task::yield_now().await;
                    if round % 3 != 0 {
                        tolerated(service.close(owner, &summary.id).await);
                    }
                }
            }
        }));
        // Reads whatever is open.
        let service = Arc::clone(&backend);
        tasks.push(tokio::spawn(async move {
            for _ in 0..ROUNDS {
                let Some(open) = tolerated(service.list_open(owner).await) else {
                    continue;
                };
                for summary in open {
                    if let Some(session) = tolerated(service.session(owner, &summary.id).await) {
                        let head = service
                            .runner()
                            .run(&git_args!["rev-parse", "HEAD"], RunOptions::new(session.cwd()))
                            .await;
                        assert!(head.is_ok(), "{head:?}");
                    }
                }
                tolerated(service.list_recent(owner).await);
                tolerated(service.tab_preferences(owner).await);
            }
        }));
        // Mutates and runs operations. Mutations of one repository must never overlap, whichever
        // window asks.
        let (service, count, inside, overlap) = (
            Arc::clone(&backend),
            Arc::clone(&mutations),
            Arc::clone(&inside),
            Arc::clone(&overlapping),
        );
        tasks.push(tokio::spawn(async move {
            for round in 0..ROUNDS {
                let open = service.list_open_cached(owner);
                let Some(summary) = open.get(round % open.len().max(1)).cloned() else {
                    tokio::task::yield_now().await;
                    continue;
                };
                let (work, key) = (Arc::clone(&service), summary.common_dir.clone());
                let (count, inside, overlap) = (Arc::clone(&count), Arc::clone(&inside), Arc::clone(&overlap));
                let started = service.start_operation(descriptor(owner, &summary.id), move |_handle| async move {
                    work.with_repository_mutation(&key, MutationTrust::Required, || async {
                        {
                            let mut inside = inside.lock().unwrap();
                            let entered = inside.entry(key.clone()).or_insert(0);
                            *entered += 1;
                            if *entered > 1 {
                                overlap.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        tokio::task::yield_now().await;
                        *inside.lock().unwrap().get_mut(&key).expect("the entry above") -= 1;
                        count.fetch_add(1, Ordering::SeqCst);
                        Ok(OperationOutcome::succeeded("Done.", ""))
                    })
                    .await
                });
                if let Some(operation) = tolerated(started) {
                    if round % 4 == 0 {
                        service.cancel_operation(owner, &operation.id);
                    }
                }
                tokio::task::yield_now().await;
            }
        }));
    }
    // Windows go away in the middle of all of it.
    let service = Arc::clone(&backend);
    tasks.push(tokio::spawn(async move {
        for owner in [WINDOWS, WINDOWS - 1] {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            service.dispose_window(owner);
        }
    }));
    for task in tasks {
        task.await.expect("no task panics");
    }

    assert_eq!(
        overlapping.load(Ordering::SeqCst),
        0,
        "two mutations of one repository ran at once"
    );
    for owner in [WINDOWS, WINDOWS - 1] {
        assert!(!backend.has_window(owner));
        assert_eq!(backend.list_operations(owner), Vec::new());
        failure(backend.list_open(owner).await, ErrorCode::RepositoryNotOpen);
    }
    // What survived is consistent: every session is watched for its window and nothing else is.
    app.eventually(|| (!owners.iter().any(|owner| backend.has_running_operation(*owner))).then_some(()))
        .await
        .expect("the operations end");
    {
        let state = backend.state();
        for owner in [1, 2] {
            for summary in state
                .sessions
                .get(&owner)
                .map(|sessions| sessions.values().to_vec())
                .unwrap_or_default()
            {
                let watch = state.watches.get(&summary.id).expect("an open repository is watched");
                assert!(watch.owners.lock().unwrap().contains(&owner));
            }
        }
        for (id, watch) in &state.watches {
            for owner in watch.owners.lock().unwrap().iter() {
                assert!(
                    state.session(*owner, id).is_some(),
                    "window {owner} watches {id} without a tab"
                );
            }
        }
    }
    backend.dispose();
    backend.settled().await;
    assert_eq!(*backend.watcher_shutdowns.borrow(), 0);
    assert!(backend.state().watches.is_empty());
    assert!(mutations.load(Ordering::SeqCst) > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mutations_of_one_repository_never_overlap_whichever_window_or_thread_asks() {
    let repository = TempRepo::with_commit().await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", &text(&linked)])
        .await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let backend = Arc::clone(&app.backend);
    separate_workspaces(&backend, &[1, 2]).await;
    let main = app.open_trusted(1, &repository).await;
    let other = backend.open(2, &text(&linked), None).await.unwrap();
    assert_eq!(main.common_dir, other.common_dir);

    let inside = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let tasks = (0..40).map(|index| {
        let (backend, inside, done) = (Arc::clone(&backend), Arc::clone(&inside), Arc::clone(&done));
        let (key, cwd) = if index % 2 == 0 {
            (main.common_dir.clone(), repository.path.clone())
        } else {
            (other.common_dir.clone(), linked.clone())
        };
        tokio::spawn(async move {
            backend
                .with_repository_mutation(&key, MutationTrust::Required, || async {
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "two mutations ran at once");
                    let result = backend
                        .runner()
                        .run(
                            &git_args!["update-ref", format!("refs/fixture/{index}"), "HEAD"],
                            RunOptions::new(cwd),
                        )
                        .await;
                    inside.fetch_sub(1, Ordering::SeqCst);
                    done.fetch_add(1, Ordering::SeqCst);
                    result
                        .map(|_| ())
                        .map_err(|error| Error::internal(format!("{error:?}")))
                })
                .await
        })
    });
    for joined in join_all(tasks).await {
        joined.unwrap().unwrap();
    }
    assert_eq!(done.load(Ordering::SeqCst), 40);
    let references = repository.git(&["for-each-ref", "refs/fixture"]).await;
    assert_eq!(references.lines().count(), 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tab_that_closes_under_a_running_operation_is_gone_at_once_and_reopens_clean() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = Arc::clone(&app.backend);
    for _ in 0..8 {
        let summary = app.open_trusted(1, &repository).await;
        let generation = backend.session_generation(1, &summary.id);
        let operation = backend
            .start_operation(descriptor(1, &summary.id), |handle| async move {
                handle.cancel.cancelled().await;
                Err(Error::from(crate::error::GitError::Cancelled))
            })
            .unwrap();
        // The tab closes although the operation is still running; the operation stays with the
        // window and keeps the repository busy.
        backend.close(1, &summary.id).await.unwrap();
        assert!(backend.session_generation(1, &summary.id) > generation);
        failure(backend.session(1, &summary.id).await, ErrorCode::RepositoryNotOpen);
        assert!(backend.has_running_operation(1));
        let reopened = app.open(1, &repository).await;
        assert_eq!(reopened.id, summary.id);
        failure(backend.operation_session(1, &summary.id), ErrorCode::OperationFailed);
        backend.cancel_operation(1, &operation.id);
        assert_eq!(app.finished(1, &operation.id).await.status, OperationStatus::Cancelled);
        assert_eq!(backend.operation_session(1, &summary.id).unwrap().id(), summary.id);
        backend.close(1, &summary.id).await.unwrap();
    }
    assert!(backend.state().watches.is_empty());
    backend.settled().await;
}
