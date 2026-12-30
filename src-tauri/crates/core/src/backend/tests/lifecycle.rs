//! Watching, window disposal and shutdown.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;

use super::support::{directory, failure, text, Probe};
use crate::backend::testing::TestBackend;
use crate::backend::{Backend, Extension, ScanState};
use crate::dto::{OperationKind, OperationSource, OperationStatus};
use crate::error::{Error, ErrorCode, GitError};
use crate::ipc::channels::{EVENT_REPOSITORY_INVALIDATED, EVENT_REPOSITORY_OPERATION_CHANGED};
use crate::ipc::OwnerId;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::stores::manager::RepositoryManagerAction;
use crate::testing::TempRepo;

fn invalidated(events: &[Value], repository_id: &str) -> bool {
    events
        .iter()
        .any(|event| event["kind"] == "repository" && event["id"] == repository_id)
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

/// The open files of this process below `directory`.
#[cfg(target_os = "linux")]
fn open_below(directory: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(directory))
        .collect()
}

#[tokio::test]
async fn invalidates_external_nested_edits_atomic_replacement_refs_and_linked_worktrees_and_releases_closed_owners() {
    let repository = TempRepo::init().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let service = &app.backend;
    service.bind_workspace(1, "default").unwrap();
    let summary = app.open(1, &repository).await;
    std::fs::create_dir(repository.path.join("nested")).unwrap();
    let file = repository.path.join("nested").join("✓.txt");
    std::fs::write(&file, "one\n").unwrap();
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "Initial"]).await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", &text(&linked)])
        .await;
    let second = service.open(2, &text(&linked), None).await.unwrap();

    app.shell.clear_events();
    std::fs::write(&file, "two\n").unwrap();
    let events = |owner: u32| app.events(owner, EVENT_REPOSITORY_INVALIDATED);
    app.eventually(|| invalidated(&events(1), &summary.id).then_some(()))
        .await
        .expect("an edit in a nested folder invalidates the repository");
    let first_event = events(1)
        .into_iter()
        .find(|event| event["id"] == summary.id.as_str())
        .unwrap();
    assert!(first_event["revision"].as_u64().unwrap() >= 1);
    assert_eq!(first_event["watching"], "active");

    app.shell.clear_events();
    std::fs::write(repository.path.join("nested").join("replacement"), "three\n").unwrap();
    std::fs::rename(repository.path.join("nested").join("replacement"), &file).unwrap();
    app.eventually(|| (!events(1).is_empty()).then_some(()))
        .await
        .expect("an atomic replacement invalidates the repository");
    let later = events(1)[0]["revision"].as_u64().unwrap();
    assert!(later > first_event["revision"].as_u64().unwrap());

    app.shell.clear_events();
    repository.git(&["branch", "external"]).await;
    app.eventually(|| invalidated(&events(2), &second.id).then_some(()))
        .await
        .expect("a new reference invalidates the linked worktree");

    service.dispose_window(1);
    service.dispose_window(2);
    app.shell.clear_events();
    std::fs::write(&file, "four\n").unwrap();
    // Longer than the watcher waits before it reports, to prove that nothing escapes disposal.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(events(1), Vec::<Value>::new());
    assert_eq!(events(2), Vec::<Value>::new());
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    Service,
    Window,
    Tab,
}

async fn waits_for_open_watcher_directories(route: Route) {
    let (root, repository) = directory("repository");
    let app = TestBackend::new();
    let service = &app.backend;
    let summary = service.initialize(1, &text(&repository), false).await.unwrap();
    let mut shutdowns = service.watcher_shutdowns.subscribe();
    assert_eq!(*shutdowns.borrow_and_update(), 0);
    match route {
        Route::Service => service.dispose(),
        Route::Window => service.dispose_window(1),
        Route::Tab => service.close(1, &summary.id).await.unwrap(),
    }
    // The watcher's shutdown is counted from the moment it is disposed.
    assert!(shutdowns.has_changed().unwrap(), "{route:?}");
    if route != Route::Tab {
        // Nothing has run since the disposal, so the watcher has not let go yet and the backend
        // is not settled.
        assert_eq!(*service.watcher_shutdowns.borrow(), 1);
        let settled = service.settled();
        tokio::pin!(settled);
        assert!(futures::poll!(settled.as_mut()).is_pending());
        settled.await;
    }
    service.settled().await;
    assert_eq!(*service.watcher_shutdowns.borrow(), 0);
    #[cfg(target_os = "linux")]
    assert_eq!(open_below(&repository), Vec::<std::path::PathBuf>::new());
    std::fs::rename(&repository, root.path().join("moved")).unwrap();
}

#[tokio::test]
async fn waits_for_open_watcher_directories_after_service_shutdown() {
    waits_for_open_watcher_directories(Route::Service).await;
}

#[tokio::test]
async fn waits_for_open_watcher_directories_after_window_shutdown() {
    waits_for_open_watcher_directories(Route::Window).await;
}

#[tokio::test]
async fn waits_for_open_watcher_directories_after_tab_shutdown() {
    waits_for_open_watcher_directories(Route::Tab).await;
}

/// What the operating system does not report is found when the user turns to the window, and only
/// that window is told about its own repositories.
#[tokio::test]
async fn a_window_that_gets_the_focus_looks_at_its_repositories_again() {
    let (first, second) = (TempRepo::with_commit().await, TempRepo::with_commit().await);
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let service = &app.backend;
    service.bind_workspace(1, "default").unwrap();
    let named = service
        .edit_workspace(
            1,
            crate::stores::named_workspaces::WorkspaceEdit::Create {
                revision: 0,
                name: "Second".to_owned(),
            },
        )
        .await
        .unwrap();
    service.bind_workspace(2, &named.entries[1].workspace.id).unwrap();
    app.open(1, &first).await;
    let shown = app.open(2, &second).await;
    service.refresh_window(2);
    app.eventually(|| invalidated(&app.events(2, EVENT_REPOSITORY_INVALIDATED), &shown.id).then_some(()))
        .await
        .expect("the window is told to read again");
    assert_eq!(app.events(1, EVENT_REPOSITORY_INVALIDATED), Vec::<Value>::new());
}

#[tokio::test]
async fn a_repository_stays_watched_until_its_last_window_lets_go() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let service = &app.backend;
    let summary = app.open(1, &repository).await;
    // Both windows show the default workspace, so the second one restores the same tab.
    assert_eq!(service.list_open(2).await.unwrap().len(), 1);
    service.close(1, &summary.id).await.unwrap();
    assert_eq!(*service.watcher_shutdowns.borrow(), 0);
    assert!(service.state().watches.contains_key(&summary.id));

    app.shell.clear_events();
    repository.write("file.txt", "changed\n");
    app.eventually(|| invalidated(&app.events(2, EVENT_REPOSITORY_INVALIDATED), &summary.id).then_some(()))
        .await
        .expect("the remaining window is still told");
    assert_eq!(app.events(1, EVENT_REPOSITORY_INVALIDATED), Vec::<Value>::new());

    service.dispose_window(2);
    assert!(service.state().watches.is_empty());
    service.settled().await;
}

#[tokio::test]
async fn cleans_up_a_destroyed_window_once_and_leaves_other_windows_alone() {
    let first = TempRepo::with_commit().await;
    let second = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let service = Arc::clone(&app.backend);
    service.bind_workspace(1, "default").unwrap();
    let named = service
        .edit_workspace(
            1,
            crate::stores::named_workspaces::WorkspaceEdit::Create {
                revision: 0,
                name: "Second".to_owned(),
            },
        )
        .await
        .unwrap();
    service.bind_workspace(2, &named.entries[1].workspace.id).unwrap();
    let one = app.open_trusted(1, &first).await;
    let two = app.open_trusted(2, &second).await;
    service
        .edit_manager(
            1,
            RepositoryManagerAction::AddSource {
                path: text(first.root.path()),
            },
        )
        .await
        .unwrap();
    service.start_manager_scan(1);

    let hold = |owner: u32, id: &str| {
        service
            .start_operation(descriptor(owner, id), |handle| async move {
                handle.cancel.cancelled().await;
                Err(Error::from(GitError::Cancelled))
            })
            .unwrap()
    };
    let cancelled = hold(1, &one.id);
    let kept = hold(2, &two.id);
    assert!(service.has_running_operation(1));

    service.dispose_window(1);
    // Everything of the window is gone at once, and nothing of the other window is.
    assert!(!service.has_window(1));
    assert!(service.has_window(2));
    assert_eq!(service.manager_scan(1).state, ScanState::Idle);
    failure(service.cached_session(1, &one.id), ErrorCode::RepositoryNotOpen);
    assert_eq!(service.list_operations(1), Vec::new());
    assert!(!service.has_running_operation(1));
    let closed = failure(service.list_open(1).await, ErrorCode::RepositoryNotOpen);
    assert_eq!(closed.message, "The workspace window closed.");
    assert!(service.has_running_operation(2));
    assert_eq!(service.session(2, &two.id).await.unwrap().id(), two.id);

    // A second disposal of the same window changes nothing.
    service.dispose_window(1);
    assert!(service.has_running_operation(2));
    let last = app
        .events(1, EVENT_REPOSITORY_OPERATION_CHANGED)
        .into_iter()
        .rfind(|event| event["id"] == cancelled.id.as_str());
    assert!(last.is_some());
    service.cancel_operation(2, &kept.id);
    assert_eq!(app.finished(2, &kept.id).await.status, OperationStatus::Cancelled);
    assert!(app
        .events(1, EVENT_REPOSITORY_OPERATION_CHANGED)
        .iter()
        .all(|event| event["id"] != kept.id.as_str()));
}

#[tokio::test]
async fn refuses_a_read_whose_window_closed_while_git_was_running() {
    let repository = TempRepo::with_commit().await;
    let probe = Probe::new();
    let app = TestBackend::builder().runner(probe.clone()).build();
    let service = Arc::clone(&app.backend);
    let summary = app.open_trusted(1, &repository).await;

    probe.hold_next("symbolic-ref");
    let (reader, id) = (Arc::clone(&service), summary.id.clone());
    let pending = tokio::spawn(async move { reader.session(1, &id).await });
    probe.entered.notified().await;
    service.dispose_window(1);
    probe.release.notify_one();
    let refused = failure(pending.await.unwrap(), ErrorCode::RepositoryNotOpen);
    assert_eq!(
        refused.message,
        "That repository tab was closed while it was being read."
    );
    assert!(!service.has_window(1));
}

#[tokio::test]
async fn shuts_down_once_cancels_what_is_running_and_stays_quiet_afterwards() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let service = Arc::clone(&app.backend);
    let summary = app.open_trusted(1, &repository).await;
    let started = Arc::new(Notify::new());
    let entered = Arc::clone(&started);
    let operation = service
        .start_operation(descriptor(1, &summary.id), move |handle| async move {
            entered.notify_one();
            handle.cancel.cancelled().await;
            Ok(OperationOutcome::succeeded("Too late.", ""))
        })
        .unwrap();
    started.notified().await;
    assert_eq!(operation.status, OperationStatus::Running);

    service.dispose();
    service.dispose();
    service.settled().await;
    assert!(!service.has_running_operation(1));
    assert_eq!(service.list_operations(1), Vec::new());
    assert!(!service.has_window(1));
    assert!(service.state().watches.is_empty());
    assert_eq!(*service.watcher_shutdowns.borrow(), 0);

    // Nothing reaches a window after the shutdown, and nothing new is accepted.
    app.shell.clear_events();
    repository.write("file.txt", "late\n");
    service.publish_repository_invalidation(1, &summary.id);
    let refused = service.start_operation(descriptor(1, &summary.id), |_handle| async {
        Ok(OperationOutcome::succeeded("Never.", ""))
    });
    assert!(refused.is_err());
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(app.shell.events(), Vec::new());
    service.drain().await;
}

/// A slice whose every hook starts a task, as one does that cancels requests or starts polling.
#[derive(Default)]
struct Spawner {
    started: Arc<AtomicUsize>,
}

impl Spawner {
    fn spawn(&self) {
        let started = Arc::clone(&self.started);
        tokio::spawn(async move {
            started.fetch_add(1, Ordering::SeqCst);
        });
    }
}

impl Extension for Spawner {
    fn create(_backend: &Arc<Backend>) -> Self {
        Self::default()
    }

    fn window_disposed(&self, _owner_id: OwnerId) {
        self.spawn();
    }

    fn document_loading(&self, _owner_id: OwnerId) {
        self.spawn();
    }

    fn main_window_opened(&self, _owner_id: OwnerId) {
        self.spawn();
    }

    fn shutdown(&self) {
        self.spawn();
    }
}

#[test]
fn window_notifications_do_not_need_a_runtime_of_their_own() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (app, summary, repository) = runtime.block_on(async {
        let repository = TempRepo::with_commit().await;
        let app = TestBackend::new();
        let summary = app.open_trusted(1, &repository).await;
        (app, summary, repository)
    });
    let started = Arc::clone(&app.backend.extension::<Spawner>().started);
    // The shell calls these from its own threads, outside any runtime.
    let service = Arc::clone(&app.backend);
    std::thread::spawn(move || {
        service.main_window_opened(5, "default").unwrap();
        service.document_loading(5);
        assert!(!service.has_running_operation(5));
        service.dispose_window(5);
        service.dispose_window(1);
        service.dispose();
    })
    .join()
    .unwrap();
    runtime.block_on(async {
        app.backend.settled().await;
        // One window opened and loaded, two windows closed, one shutdown: each hook started its task.
        app.eventually(|| (started.load(Ordering::SeqCst) == 5).then_some(()))
            .await
            .expect("the hooks of a slice can start tasks");
        assert!(!app.backend.has_window(1));
        failure(app.backend.cached_session(1, &summary.id), ErrorCode::RepositoryNotOpen);
    });
    drop(repository);
    runtime.block_on(async { drop(app) });
}
