use std::collections::BTreeSet;
use std::fs;
use std::sync::mpsc;

use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind, RemoveKind, RenameMode};

use super::*;
use crate::testing::{contract, temporary_directory, TempRepo};

/// The modes a watcher's callback received, in order.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<WatchMode>>>);

impl Events {
    fn callback(&self) -> impl Fn(WatchMode) + Send + Sync + 'static {
        let events = self.clone();
        move |mode| lock(&events.0).push(mode)
    }

    fn all(&self) -> Vec<WatchMode> {
        lock(&self.0).clone()
    }

    fn take(&self) -> Vec<WatchMode> {
        std::mem::take(&mut *lock(&self.0))
    }

    fn count(&self) -> usize {
        lock(&self.0).len()
    }

    fn includes(&self, mode: WatchMode) -> bool {
        lock(&self.0).contains(&mode)
    }
}

/// A backend that records what it is asked to watch and reports only what a test tells it to.
/// Real directories are still enumerated; no native notification is involved, because the
/// operating system does not promise an event for a change made right after registration.
#[derive(Clone, Default)]
struct Fake(Arc<Mutex<FakeState>>);

#[derive(Default)]
struct FakeState {
    sink: Option<EventSink>,
    opened: usize,
    unavailable: bool,
    deferred: bool,
    refused: HashSet<PathBuf>,
    watch_calls: Vec<PathBuf>,
    unwatch_calls: Vec<PathBuf>,
    watching: BTreeSet<PathBuf>,
    queued: Vec<PathBuf>,
    commits: usize,
    gate: Option<Gate>,
}

/// Holds a walk inside `watch` for one directory until the test lets it go.
struct Gate {
    path: PathBuf,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

struct FakeBackend(Arc<Mutex<FakeState>>);

impl Backend for FakeBackend {
    fn watch(&mut self, path: &Path) -> bool {
        let gate = {
            let mut fake = lock(&self.0);
            fake.watch_calls.push(path.to_owned());
            if fake.gate.as_ref().is_some_and(|gate| gate.path == path) {
                fake.gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.recv();
        }
        let mut fake = lock(&self.0);
        if fake.deferred {
            fake.queued.push(path.to_owned());
            return true;
        }
        if fake.refused.contains(path) {
            return false;
        }
        fake.watching.insert(path.to_owned());
        true
    }

    fn unwatch(&mut self, path: &Path, _replaced: bool) {
        let mut fake = lock(&self.0);
        fake.unwatch_calls.push(path.to_owned());
        fake.watching.remove(path);
    }

    fn commit(&mut self) -> Commit {
        let mut fake = lock(&self.0);
        fake.commits += 1;
        let mut commit = Commit::default();
        for path in std::mem::take(&mut fake.queued) {
            if fake.refused.contains(&path) {
                commit.failed.push(path);
            } else {
                fake.watching.insert(path);
                commit.installed = true;
            }
        }
        commit
    }
}

impl Drop for FakeBackend {
    fn drop(&mut self) {
        let sink = lock(&self.0).sink.take();
        drop(sink);
    }
}

impl Fake {
    fn open(&self) -> OpenBackend {
        let state = Arc::clone(&self.0);
        Box::new(move |sink| {
            let mut fake = lock(&state);
            fake.opened += 1;
            if fake.unavailable {
                return None;
            }
            fake.sink = Some(sink);
            Some(Box::new(FakeBackend(Arc::clone(&state))) as Box<dyn Backend>)
        })
    }

    fn watcher(&self, roots: Vec<WatchRoot>, events: &Events, limit: usize) -> DirectoryWatcher {
        DirectoryWatcher::start(
            roots,
            Box::new(events.callback()),
            Box::new(move |_| limit),
            self.open(),
        )
    }

    fn emit(&self, kind: EventKind, path: &Path) {
        let event = notify::Event::new(kind).add_path(path.to_owned());
        lock(&self.0).sink.as_ref().expect("an open backend").event(&event);
    }

    fn watch_calls(&self) -> Vec<PathBuf> {
        let mut calls = lock(&self.0).watch_calls.clone();
        calls.sort();
        calls
    }

    fn watch_count(&self, path: &Path) -> usize {
        lock(&self.0).watch_calls.iter().filter(|call| *call == path).count()
    }

    fn watching(&self) -> Vec<PathBuf> {
        lock(&self.0).watching.iter().cloned().collect()
    }

    fn unwatch_calls(&self) -> Vec<PathBuf> {
        lock(&self.0).unwatch_calls.clone()
    }
}

/// The hub of the tests that watch natively: one native instance for the whole test process,
/// whatever else is running on the machine.
fn hub() -> &'static WatchHub {
    static HUB: std::sync::OnceLock<WatchHub> = std::sync::OnceLock::new();
    HUB.get_or_init(WatchHub::new)
}

/// A hub that watches the way it does on Windows and macOS, on every system.
fn recursive_hub() -> &'static WatchHub {
    static HUB: std::sync::OnceLock<WatchHub> = std::sync::OnceLock::new();
    HUB.get_or_init(new_recursive_hub)
}

fn new_recursive_hub() -> WatchHub {
    WatchHub::of(Hub::new(true))
}

/// Runs tests with a watch for each directory, and with one for each root.
macro_rules! with_each_hub {
    ($($name:ident,)*) => {
        #[cfg(not(any(windows, target_os = "macos")))]
        mod by_directory {
            $(#[tokio::test]
            async fn $name() {
                super::$name(super::hub()).await;
            })*
        }

        mod by_root {
            $(#[tokio::test]
            async fn $name() {
                super::$name(super::recursive_hub()).await;
            })*
        }
    };
}

with_each_hub! {
    repeated_background_status_reads_do_not_invalidate_a_clean_checkout,
    watches_replacement_directories_and_ordinary_worktree_lock_files_without_following_moved_handles,
    notices_nested_edits_atomic_replacement_and_shared_references_and_is_silent_once_disposed,
    a_root_that_disappears_is_reported_as_fallback_until_it_returns,
    keeps_watching_a_directory_that_is_moved_away_and_back,
    a_watcher_below_a_directory_that_another_watcher_sees_moving_keeps_watching,
    a_replaced_directory_is_watched_again_for_every_watcher_that_shares_it,
}

/// What the hub watches natively.
#[cfg(not(target_os = "macos"))]
fn trees(hub: &WatchHub) -> Vec<(PathBuf, RecursiveMode)> {
    let native = lock(&hub.hub.native);
    let trees = native.iter().flat_map(|instance| &instance.trees);
    trees.map(|(path, mode)| (path.clone(), *mode)).collect()
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths
}

fn worktree(path: &Path) -> Vec<WatchRoot> {
    vec![WatchRoot::new(path, WatchRootKind::Worktree)]
}

/// Lets the tasks that are ready run, waits for a walk in progress, and lets its result be
/// handled. For tests on the paused clock, where a sleep would move time.
async fn idle(watcher: &DirectoryWatcher) {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    watcher.settled().await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Moves the paused clock past everything due within `milliseconds`, walks included.
async fn pass(watcher: &DirectoryWatcher, milliseconds: u64) {
    tokio::time::sleep(Duration::from_millis(milliseconds)).await;
    idle(watcher).await;
}

/// Polls with a generous deadline: native events arrive when the operating system and a busy
/// machine get round to them.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until no callback has arrived for longer than a debounced burst and its walk take.
async fn quiet(events: &Events) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let before = events.count();
        tokio::time::sleep(Duration::from_millis(600)).await;
        if events.count() == before {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "callbacks kept arriving: {:?}",
            events.all()
        );
    }
}

/// Asserts that nothing was reported since `since`, apart from the polls a very slow run of the
/// test would have seen.
fn assert_silent(events: &Events, since: std::time::Instant) {
    let reported = events.all();
    let polls = since.elapsed().as_secs() / FALLBACK_INTERVAL.as_secs();
    assert!(
        reported.iter().all(|mode| *mode == WatchMode::Fallback) && reported.len() as u64 <= polls,
        "unexpected callbacks: {reported:?}"
    );
}

async fn settle(watcher: &DirectoryWatcher) {
    watcher.dispose();
    tokio::time::timeout(Duration::from_secs(20), watcher.settled())
        .await
        .expect("the watcher releases everything after disposal");
}

/// The inotify watches of this process on any of the given directories.
#[cfg(target_os = "linux")]
fn inotify_watches_on(directories: &[&Path]) -> usize {
    use std::os::unix::fs::MetadataExt;
    let inodes: Vec<u64> = directories
        .iter()
        .filter_map(|directory| fs::metadata(directory).ok())
        .map(|info| info.ino())
        .collect();
    let mut found = 0;
    for descriptor in fs::read_dir("/proc/self/fdinfo").unwrap().flatten() {
        let Ok(text) = fs::read_to_string(descriptor.path()) else {
            continue;
        };
        for line in text.lines().filter(|line| line.starts_with("inotify ")) {
            let inode = line
                .split_whitespace()
                .find_map(|field| field.strip_prefix("ino:"))
                .and_then(|inode| u64::from_str_radix(inode, 16).ok());
            if inode.is_some_and(|inode| inodes.contains(&inode)) {
                found += 1;
            }
        }
    }
    found
}

/// The paths below `root` that this process holds open.
#[cfg(target_os = "linux")]
fn open_handles_below(root: &Path) -> Vec<PathBuf> {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|descriptor| fs::read_link(descriptor.path()).ok())
        .filter(|target| target.starts_with(root))
        .collect()
}

async fn reports_initial_coverage_without_a_native_event(limit: usize) {
    let root = temporary_directory("workbench-watcher-coverage-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, limit);
    watcher.ready().await;
    assert_eq!(fake.watch_calls().len(), if limit == 2 { 2 } else { 3 });
    let expected = if limit == 2 {
        vec![WatchMode::Fallback]
    } else {
        Vec::new()
    };
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(events.all(), expected);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(events.all(), expected);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn reports_initial_coverage_with_limit_2_without_a_native_event() {
    reports_initial_coverage_without_a_native_event(2).await;
}

#[tokio::test(start_paused = true)]
async fn reports_initial_coverage_with_limit_10_without_a_native_event() {
    reports_initial_coverage_without_a_native_event(10).await;
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn excludes_symlink_targets_when_there_is_capacity_to_watch_them() {
    let root = temporary_directory("workbench-watcher-symlink-");
    let source = root.path().join("source");
    let outside = root.path().join("outside");
    fs::create_dir_all(source.join("deep")).unwrap();
    fs::create_dir_all(outside.join("nested")).unwrap();
    std::os::unix::fs::symlink(&outside, source.join("link")).unwrap();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &Events::default(), 10);
    watcher.ready().await;
    assert_eq!(
        fake.watch_calls(),
        sorted(vec![root.path().to_owned(), source.clone(), source.join("deep")])
    );
    settle(&watcher).await;
}

// windows-portability.test.ts
async fn repeated_background_status_reads_do_not_invalidate_a_clean_checkout(hub: &WatchHub) {
    let repository = TempRepo::with_commit().await;
    let events = Events::default();
    let watcher = DirectoryWatcher::new(
        hub,
        vec![
            WatchRoot::new(&repository.path, WatchRootKind::Worktree),
            WatchRoot::new(repository.git_dir(), WatchRootKind::Git),
        ],
        events.callback(),
    );
    watcher.ready().await;
    // Nothing is queued by fixture creation, which ended before the watches existed; make sure.
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_silent(&events, started);
    for _ in 0..4 {
        assert_eq!(repository.git(&["status", "--porcelain=v1"]).await, "");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_silent(&events, started);
    settle(&watcher).await;
}

// p02-sessions.test.ts
async fn watches_replacement_directories_and_ordinary_worktree_lock_files_without_following_moved_handles(
    hub: &WatchHub,
) {
    let root = temporary_directory("workbench-p02-replaced-watch-");
    let nested = root.path().join("nested");
    fs::create_dir(&nested).unwrap();
    let events = Events::default();
    let watcher = DirectoryWatcher::new(hub, worktree(root.path()), events.callback());
    watcher.ready().await;
    fs::rename(&nested, root.path().join("previous")).unwrap();
    fs::create_dir(&nested).unwrap();
    eventually("the replacement is noticed", || events.count() > 0).await;
    // Wait for the debounced topology reconciliation, then require a notification from inside
    // the replacement directory. The parent does not receive nested content changes.
    quiet(&events).await;
    events.take();
    fs::write(nested.join("Cargo.lock"), "changed\n").unwrap();
    eventually("a change inside the replacement is noticed", || {
        events.includes(WatchMode::Active)
    })
    .await;
    contract::event_sample(
        "repository:invalidated",
        &RepositoryInvalidation::Repository {
            id: format!("repo-{}", "a".repeat(64)),
            revision: 1,
            watching: events.all()[0],
        },
    );
    settle(&watcher).await;
}

// p02-sessions.test.ts
#[tokio::test]
async fn does_not_follow_directory_symlinks_and_reports_fallback_when_a_watcher_bound_is_reached() {
    let root = temporary_directory("workbench-p02-watch-");
    let source = root.path().join("source");
    let outside = root.path().join("outside");
    fs::create_dir_all(source.join("deep")).unwrap();
    fs::create_dir(&outside).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, source.join("link")).unwrap();
    let events = Events::default();
    let watcher = DirectoryWatcher::with_limit(hub(), worktree(&source), events.callback(), Box::new(|_| 2));
    watcher.ready().await;
    // Reaching the limit is already known after enumeration; it must not need a native event.
    eventually("the bound is reported", || events.includes(WatchMode::Fallback)).await;
    let reported = events.take();
    contract::event_sample(
        "repository:invalidated",
        &RepositoryInvalidation::Repository {
            id: format!("repo-{}", "b".repeat(64)),
            revision: 0,
            watching: reported[0],
        },
    );
    contract::event_sample(
        "repository:invalidated",
        &RepositoryInvalidation::Manager { revision: 2 },
    );
    // macOS still reports the folders that were made just before the watcher started.
    quiet(&events).await;
    events.take();
    let started = std::time::Instant::now();
    fs::write(outside.join("external"), "two").unwrap();
    // Wait beyond the debounce interval: a change behind the link must not be reported.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_silent(&events, started);
    settle(&watcher).await;
}

// The watcher's part of p02-sessions.test.ts, 'invalidates external nested edits, atomic
// replacement, refs and linked worktrees and releases closed owners', with the roots a session
// watches: the Git directory, the common directory when it differs, and the working tree.
async fn notices_nested_edits_atomic_replacement_and_shared_references_and_is_silent_once_disposed(hub: &WatchHub) {
    let repository = TempRepo::init().await;
    let file = repository.write("nested/✓.txt", "one\n");
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "Initial"]).await;
    let linked = repository.sibling("linked");
    let linked_text = linked.to_string_lossy().into_owned();
    repository
        .git(&["worktree", "add", "--quiet", "-b", "linked", &linked_text])
        .await;

    let main_events = Events::default();
    let main = DirectoryWatcher::new(
        hub,
        vec![
            WatchRoot::new(repository.git_dir(), WatchRootKind::Git),
            WatchRoot::new(&repository.path, WatchRootKind::Worktree),
        ],
        main_events.callback(),
    );
    let linked_events = Events::default();
    let second = DirectoryWatcher::new(
        hub,
        vec![
            WatchRoot::new(
                repository.git_dir().join("worktrees").join("linked"),
                WatchRootKind::Git,
            ),
            WatchRoot::new(repository.git_dir(), WatchRootKind::Git),
            WatchRoot::new(&linked, WatchRootKind::Worktree),
        ],
        linked_events.callback(),
    );
    main.ready().await;
    second.ready().await;

    fs::write(&file, "two\n").unwrap();
    eventually("a nested edit is noticed", || main_events.includes(WatchMode::Active)).await;
    quiet(&main_events).await;
    main_events.take();

    fs::write(repository.path.join("nested").join("replacement"), "three\n").unwrap();
    fs::rename(repository.path.join("nested").join("replacement"), &file).unwrap();
    eventually("an atomic replacement is noticed", || {
        main_events.includes(WatchMode::Active)
    })
    .await;
    quiet(&linked_events).await;
    linked_events.take();

    repository.git(&["branch", "external"]).await;
    eventually("a linked worktree notices a new shared reference", || {
        linked_events.includes(WatchMode::Active)
    })
    .await;

    settle(&main).await;
    settle(&second).await;
    main_events.take();
    linked_events.take();
    fs::write(&file, "four\n").unwrap();
    repository.git(&["branch", "late"]).await;
    // Wait beyond the debounce interval to prove no late native event escapes disposal.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(main_events.all(), []);
    assert_eq!(linked_events.all(), []);
}

// The watcher's part of watcher-shutdown.test.ts: a walk that is in the middle of a directory
// when the watcher is disposed is waited for, and leaves nothing open.
#[tokio::test]
async fn shutdown_waits_for_a_walk_in_progress_and_leaves_no_directory_open() {
    let root = temporary_directory("workbench-watcher-shutdown-");
    let repository = root.path().join("repository");
    let nested = repository.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let (entered, has_entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let fake = Fake::default();
    lock(&fake.0).gate = Some(Gate {
        path: nested.clone(),
        entered,
        release: released,
    });
    let events = Events::default();
    let watcher = fake.watcher(worktree(&repository), &events, 10);
    // The walk has listed `repository` and has stopped before it lists `nested`.
    eventually("the walk reaches the nested directory", || {
        has_entered.try_recv().is_ok()
    })
    .await;

    watcher.dispose();
    let mut settled = Box::pin(watcher.settled());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut settled)
            .await
            .is_err(),
        "settled before the walk let go of its directory"
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), settled)
        .await
        .expect("settles once the walk has stopped");

    #[cfg(target_os = "linux")]
    assert_eq!(open_handles_below(root.path()), Vec::<PathBuf>::new());
    fs::rename(&repository, root.path().join("moved")).unwrap();
    // The backend is closed, and the walk did not go on to the rest of the tree.
    assert!(lock(&fake.0).sink.is_none());
    assert_eq!(events.all(), []);
    watcher.ready().await;
    watcher.dispose();
    watcher.settled().await;
}

// The watcher's part of watcher-shutdown.test.ts and of 'releases closed owners': disposal stops
// every callback and gives every native watch back to the operating system.
#[tokio::test]
async fn disposal_stops_callbacks_and_releases_every_native_watch() {
    let root = temporary_directory("workbench-watcher-shutdown-");
    let repository = root.path().join("repository");
    fs::create_dir_all(repository.join("a").join("b")).unwrap();
    let directories = [
        root.path().to_owned(),
        repository.clone(),
        repository.join("a"),
        repository.join("a").join("b"),
    ];
    let directories: Vec<&Path> = directories.iter().map(PathBuf::as_path).collect();
    let events = Events::default();
    let watcher = DirectoryWatcher::new(hub(), worktree(&repository), events.callback());
    watcher.ready().await;
    #[cfg(target_os = "linux")]
    assert_eq!(inotify_watches_on(&directories), 4);

    fs::write(repository.join("a").join("b").join("file"), "one\n").unwrap();
    eventually("a change is noticed while watching", || {
        events.includes(WatchMode::Active)
    })
    .await;
    quiet(&events).await;
    events.take();

    // Dispose in the middle of a burst, with a callback and a walk about to happen.
    fs::write(repository.join("a").join("file"), "two\n").unwrap();
    fs::create_dir(repository.join("c")).unwrap();
    settle(&watcher).await;
    #[cfg(target_os = "linux")]
    assert_eq!(inotify_watches_on(&directories), 0);
    #[cfg(target_os = "linux")]
    assert_eq!(open_handles_below(root.path()), Vec::<PathBuf>::new());

    // Whatever was delivered before disposal, nothing is delivered after it.
    events.take();
    fs::write(repository.join("a").join("b").join("file"), "three\n").unwrap();
    fs::remove_dir(repository.join("c")).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(events.all(), []);

    // Disposing again changes nothing, and nothing waits on a disposed watcher.
    watcher.dispose();
    watcher.ready().await;
    watcher.settled().await;
    drop(watcher);
    fs::rename(&repository, root.path().join("moved")).unwrap();
}

async fn a_root_that_disappears_is_reported_as_fallback_until_it_returns(hub: &WatchHub) {
    let root = temporary_directory("workbench-watcher-root-");
    let repository = root.path().join("repository");
    fs::create_dir_all(repository.join("nested")).unwrap();
    let events = Events::default();
    let watcher = DirectoryWatcher::new(hub, worktree(&repository), events.callback());
    watcher.ready().await;

    fs::remove_dir_all(&repository).unwrap();
    eventually("the missing root is reported", || events.includes(WatchMode::Fallback)).await;
    quiet(&events).await;
    events.take();

    // The parent is still watched for the root's name, so its return is noticed at once.
    fs::create_dir_all(repository.join("nested")).unwrap();
    eventually("the returned root is covered again", || {
        events.includes(WatchMode::Active)
    })
    .await;
    quiet(&events).await;
    events.take();
    fs::write(repository.join("nested").join("file"), "back\n").unwrap();
    // Reported as active: nothing is missing from the coverage any more.
    eventually("a change inside the returned root is noticed", || {
        events.includes(WatchMode::Active)
    })
    .await;
    settle(&watcher).await;
}

// The native backend stops watching a directory that is renamed, even when the same directory
// comes back to the same path, where its identity gives no reason to watch it again.
async fn keeps_watching_a_directory_that_is_moved_away_and_back(hub: &WatchHub) {
    let root = temporary_directory("workbench-watcher-moved-");
    let nested = root.path().join("nested");
    fs::create_dir_all(nested.join("below")).unwrap();
    let events = Events::default();
    let watcher = DirectoryWatcher::new(hub, worktree(root.path()), events.callback());
    watcher.ready().await;
    fs::rename(&nested, root.path().join("aside")).unwrap();
    fs::rename(root.path().join("aside"), &nested).unwrap();
    eventually("the move is noticed", || events.count() > 0).await;
    quiet(&events).await;

    events.take();
    fs::write(nested.join("file"), "changed\n").unwrap();
    eventually("a change in the directory is noticed", || {
        events.includes(WatchMode::Active)
    })
    .await;
    quiet(&events).await;
    events.take();
    fs::write(nested.join("below").join("file"), "changed\n").unwrap();
    eventually("a change below the directory is noticed", || {
        events.includes(WatchMode::Active)
    })
    .await;
    settle(&watcher).await;
}

#[tokio::test]
async fn watchers_of_one_hub_share_the_native_watch_of_a_directory() {
    let root = temporary_directory("workbench-watcher-shared-");
    let repository = root.path().join("repository");
    let nested = repository.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let hub = WatchHub::new();
    let (first_events, second_events) = (Events::default(), Events::default());
    let first = DirectoryWatcher::new(&hub, worktree(&repository), first_events.callback());
    let second = DirectoryWatcher::new(&hub, worktree(&repository), second_events.callback());
    first.ready().await;
    second.ready().await;
    #[cfg(target_os = "linux")]
    for directory in [root.path(), repository.as_path(), nested.as_path()] {
        assert_eq!(inotify_watches_on(&[directory]), 1, "{}", directory.display());
    }

    fs::write(nested.join("file"), "one\n").unwrap();
    eventually("both notice a change", || {
        first_events.includes(WatchMode::Active) && second_events.includes(WatchMode::Active)
    })
    .await;
    quiet(&second_events).await;

    // One of them leaves; the other goes on with the same watches.
    settle(&first).await;
    first_events.take();
    second_events.take();
    #[cfg(target_os = "linux")]
    assert_eq!(inotify_watches_on(&[root.path(), &repository, &nested]), 3);
    fs::write(nested.join("file"), "two\n").unwrap();
    eventually("the remaining watcher notices a change", || {
        second_events.includes(WatchMode::Active)
    })
    .await;
    assert_eq!(first_events.all(), []);

    settle(&second).await;
    #[cfg(target_os = "linux")]
    assert_eq!(inotify_watches_on(&[root.path(), &repository, &nested]), 0);
    // Nobody is left, so the native instance is closed as well.
    assert!(lock(&hub.hub.native).is_none());
    assert!(lock(&hub.hub.routes).paths.is_empty());
}

// Windows renames no directory in which another one is open. On macOS the watchers of a hub have
// nothing in common.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn one_recursive_watch_serves_everything_below_a_root() {
    use RecursiveMode::{NonRecursive, Recursive};
    let root = temporary_directory("workbench-watcher-trees-");
    let source = root.path().join("source");
    let repository = source.join("group").join("repository");
    fs::create_dir_all(repository.join("src").join("deep")).unwrap();
    let hub = new_recursive_hub();
    let (above_events, below_events) = (Events::default(), Events::default());
    let below = DirectoryWatcher::new(&hub, worktree(&repository), below_events.callback());
    below.ready().await;
    below.settled().await;
    let own = vec![(source.join("group"), NonRecursive), (repository.clone(), Recursive)];
    assert_eq!(trees(&hub), own);

    // The watch of a root that holds the other one is enough for both.
    let above = DirectoryWatcher::new(&hub, worktree(&source), above_events.callback());
    above.ready().await;
    above.settled().await;
    assert_eq!(
        trees(&hub),
        [(root.path().to_owned(), NonRecursive), (source.clone(), Recursive)]
    );
    quiet(&below_events).await;
    below_events.take();
    fs::write(repository.join("src").join("deep").join("file"), "one\n").unwrap();
    eventually("both notice a change", || {
        above_events.includes(WatchMode::Active) && below_events.includes(WatchMode::Active)
    })
    .await;
    quiet(&below_events).await;

    // The one that needed it leaves, and the other one goes on.
    settle(&above).await;
    assert_eq!(trees(&hub), own);
    below_events.take();
    fs::write(repository.join("src").join("deep").join("file"), "two\n").unwrap();
    eventually("the remaining watcher notices a change", || {
        below_events.includes(WatchMode::Active)
    })
    .await;
    settle(&below).await;
    assert!(lock(&hub.hub.native).is_none());
}

/// Windows reports a change of an entry for the directory it is in as well.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn a_directory_whose_entries_changed_is_not_a_change_of_its_own() {
    let root = temporary_directory("workbench-watcher-entries-");
    let repository = root.path().join("repository");
    let git = repository.join(".git");
    fs::create_dir_all(git.join("refs")).unwrap();
    fs::create_dir(repository.join("src")).unwrap();
    for git_directory in [false, true] {
        let hub = new_recursive_hub();
        let events = Events::default();
        let mut roots = worktree(&repository);
        if git_directory {
            roots.push(WatchRoot::new(&git, WatchRootKind::Git));
        }
        let watcher = DirectoryWatcher::new(&hub, roots, events.callback());
        watcher.ready().await;
        quiet(&events).await;
        events.take();
        let report = |kind, path: &Path| {
            let event = notify::Event::new(EventKind::Modify(kind)).add_path(path.to_owned());
            lock(&hub.hub.routes).dispatch(Ok(event), &mut Vec::new());
        };
        let started = std::time::Instant::now();
        for directory in [&repository, &git, &repository.join("src")] {
            report(ModifyKind::Any, directory);
        }
        report(ModifyKind::Any, &git.join("index.lock"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_silent(&events, started);
        // A file, and a directory whose name changed.
        for (kind, name) in [(ModifyKind::Any, "file"), (ModifyKind::Name(RenameMode::To), "src")] {
            report(kind, &repository.join(name));
            eventually("the change is noticed", || events.includes(WatchMode::Active)).await;
            quiet(&events).await;
            events.take();
        }
        settle(&watcher).await;
    }
}

// A native watcher forgets the watches below a watched directory that is renamed. The watcher
// that sees the rename learns that from the event; one that watches only below does not.
async fn a_watcher_below_a_directory_that_another_watcher_sees_moving_keeps_watching(hub: &WatchHub) {
    let root = temporary_directory("workbench-watcher-above-");
    let source = root.path().join("source");
    let group = source.join("group");
    let repository = group.join("repository");
    fs::create_dir_all(repository.join("src")).unwrap();
    let (source_events, repository_events) = (Events::default(), Events::default());
    let above = DirectoryWatcher::new(hub, worktree(&source), source_events.callback());
    let below = DirectoryWatcher::new(hub, worktree(&repository), repository_events.callback());
    above.ready().await;
    below.ready().await;

    fs::rename(&group, source.join("aside")).unwrap();
    fs::rename(source.join("aside"), &group).unwrap();
    eventually("the watcher below is told", || repository_events.count() > 0).await;
    quiet(&repository_events).await;
    quiet(&source_events).await;
    repository_events.take();
    source_events.take();

    fs::write(repository.join("src").join("file"), "changed\n").unwrap();
    eventually("both notice a change below the moved directory", || {
        repository_events.includes(WatchMode::Active) && source_events.includes(WatchMode::Active)
    })
    .await;
    settle(&above).await;
    settle(&below).await;
}

async fn a_replaced_directory_is_watched_again_for_every_watcher_that_shares_it(hub: &WatchHub) {
    let root = temporary_directory("workbench-watcher-replaced-");
    let nested = root.path().join("repository").join("nested");
    fs::create_dir_all(&nested).unwrap();
    let (first_events, second_events) = (Events::default(), Events::default());
    let roots = worktree(&root.path().join("repository"));
    let first = DirectoryWatcher::new(hub, roots.clone(), first_events.callback());
    let second = DirectoryWatcher::new(hub, roots, second_events.callback());
    first.ready().await;
    second.ready().await;

    fs::remove_dir(&nested).unwrap();
    fs::create_dir(&nested).unwrap();
    eventually("both notice the replacement", || {
        first_events.count() > 0 && second_events.count() > 0
    })
    .await;
    quiet(&first_events).await;
    quiet(&second_events).await;
    first_events.take();
    second_events.take();
    #[cfg(target_os = "linux")]
    assert_eq!(inotify_watches_on(&[&nested]), 1);

    fs::write(nested.join("file"), "changed\n").unwrap();
    eventually("both notice a change in the replacement", || {
        first_events.includes(WatchMode::Active) && second_events.includes(WatchMode::Active)
    })
    .await;
    settle(&first).await;
    settle(&second).await;
}

#[tokio::test(start_paused = true)]
async fn a_watch_that_is_attached_again_is_followed_by_a_callback() {
    let root = temporary_directory("workbench-watcher-renewed-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;

    // The directory went and came back between two looks at it.
    fake.emit(EventKind::Remove(RemoveKind::Folder), &deep);
    fake.emit(EventKind::Create(CreateKind::Folder), &deep);
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Active]);
    assert_eq!(fake.unwatch_calls(), std::slice::from_ref(&deep));
    assert_eq!(fake.watch_count(&deep), 2);
    // Whatever happened in it while it was not watched is reported now.
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Active, WatchMode::Active]);
    pass(&watcher, 5_000).await;
    assert_eq!(events.all().len(), 2);
    assert_eq!(lock(&fake.0).commits, 2);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_callback_can_drop_its_own_watcher() {
    let root = temporary_directory("workbench-watcher-own-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let owned: Arc<Mutex<Option<DirectoryWatcher>>> = Arc::default();
    let changed = {
        let (events, owned) = (events.clone(), Arc::clone(&owned));
        move |mode| {
            lock(&events.0).push(mode);
            drop(lock(&owned).take());
        }
    };
    let watcher = DirectoryWatcher::start(worktree(&source), Box::new(changed), Box::new(|_| 10), fake.open());
    watcher.ready().await;
    let settled = watcher.settled();
    *lock(&owned) = Some(watcher);

    let change = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    fake.emit(change, &source.join("file"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(events.all(), [WatchMode::Active]);
    assert!(lock(&owned).is_none());
    tokio::time::timeout(Duration::from_secs(20), settled)
        .await
        .expect("a watcher dropped by its own callback releases everything");
    assert!(lock(&fake.0).sink.is_none());
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(events.all(), [WatchMode::Active]);
}

#[test]
fn watchers_and_their_hub_can_be_shared_between_threads() {
    fn shared<T: Send + Sync + 'static>() {}
    shared::<WatchHub>();
    shared::<DirectoryWatcher>();
}

#[tokio::test(start_paused = true)]
async fn disposal_drops_a_pending_callback_and_ends_the_poll() {
    let root = temporary_directory("workbench-watcher-disposed-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    fs::create_dir(source.join("added")).unwrap();
    fake.emit(EventKind::Create(CreateKind::Folder), &source.join("added"));
    pass(&watcher, 100).await;

    watcher.dispose();
    watcher.settled().await;
    assert!(lock(&fake.0).sink.is_none());
    assert_eq!(fake.watching().len(), 3);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(events.all(), []);
    assert_eq!(lock(&fake.0).commits, 1);
    assert_eq!(fake.watch_calls().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn coalesces_a_burst_of_events_into_one_callback_and_caps_the_delay() {
    let root = temporary_directory("workbench-watcher-debounce-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    let change = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    let advance = |milliseconds| async move {
        tokio::time::advance(Duration::from_millis(milliseconds)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    };

    // Three changes 100 ms apart are one burst, reported 180 ms after the last of them.
    for _ in 0..3 {
        fake.emit(change, &source.join("file"));
        advance(100).await;
    }
    advance(79).await;
    assert_eq!(events.all(), []);
    advance(1).await;
    assert_eq!(events.take(), [WatchMode::Active]);

    // Changes that never pause are reported one second after the first of them.
    for tenth in 0..10 {
        assert_eq!(events.all(), [], "after {tenth} tenths of a second");
        fake.emit(change, &source.join("deep").join("file"));
        advance(100).await;
    }
    assert_eq!(events.take(), [WatchMode::Active]);
    advance(5_000).await;
    assert_eq!(events.all(), []);

    // A change of content does not alter the directories, so nothing was walked again.
    assert_eq!(lock(&fake.0).commits, 1);
    assert_eq!(fake.watch_calls().len(), 3);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn an_added_or_removed_entry_starts_another_walk() {
    let root = temporary_directory("workbench-watcher-topology-");
    let source = root.path().join("source");
    let added = source.join("added");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;

    fs::create_dir(&added).unwrap();
    fake.emit(EventKind::Create(CreateKind::Folder), &added);
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Active]);
    assert_eq!(fake.watch_count(&added), 1);
    // The new watch is a change of coverage: whatever happened in the directory before it was
    // watched is reported by a second callback, without another walk.
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Active, WatchMode::Active]);
    assert_eq!(lock(&fake.0).commits, 2);

    fs::remove_dir(&added).unwrap();
    fake.emit(EventKind::Remove(RemoveKind::Folder), &added);
    pass(&watcher, 200).await;
    assert_eq!(fake.unwatch_calls(), std::slice::from_ref(&added));
    assert_eq!(
        fake.watching(),
        sorted(vec![root.path().to_owned(), source.clone(), source.join("deep")])
    );
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Active, WatchMode::Active]);

    // Lost events may have been about anything: report a change and walk again.
    let overflow = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
    lock(&fake.0).sink.as_ref().unwrap().event(&overflow);
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Active]);
    assert_eq!(lock(&fake.0).commits, 4);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn ignores_reads_lock_files_and_the_object_store_of_a_git_directory() {
    let root = temporary_directory("workbench-watcher-git-");
    let repository = root.path().join("repository");
    let git = repository.join(".git");
    fs::create_dir_all(git.join("objects").join("aa")).unwrap();
    fs::create_dir_all(git.join("refs").join("heads")).unwrap();
    fs::create_dir_all(repository.join("src")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(
        vec![
            WatchRoot::new(&git, WatchRootKind::Git),
            WatchRoot::new(&repository, WatchRootKind::Worktree),
        ],
        &events,
        1_000,
    );
    watcher.ready().await;
    // Neither the object store nor, from the working tree, the Git directory is entered.
    assert_eq!(
        fake.watch_calls(),
        sorted(vec![
            root.path().to_owned(),
            repository.clone(),
            git.clone(),
            git.join("refs"),
            git.join("refs").join("heads"),
            repository.join("src"),
        ])
    );

    let created = EventKind::Create(CreateKind::File);
    let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::To));
    let written = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    let touched = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
    let ignored = [
        (
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            repository.join("src").join("file"),
        ),
        (
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            git.join("HEAD"),
        ),
        (created, git.join("index.lock")),
        (EventKind::Remove(RemoveKind::File), git.join("index.lock")),
        (renamed, git.join("refs").join("heads").join("topic.lock")),
        (created, git.join("objects").join("ab")),
        (touched, git.join("objects")),
        // The parent of a root is watched for the root alone.
        (created, root.path().join("unrelated")),
        (touched, root.path().to_owned()),
    ];
    for (kind, path) in ignored {
        fake.emit(kind, &path);
        pass(&watcher, 400).await;
        assert_eq!(events.all(), [], "{kind:?} {}", path.display());
    }
    let reported = [
        (written, git.join("HEAD")),
        (renamed, git.join("refs").join("heads").join("topic")),
        // A lock file is ordinary content in a working tree.
        (created, repository.join("Cargo.lock")),
        (written, repository.join("src").join("file")),
        (touched, repository.clone()),
        (touched, git.clone()),
    ];
    for (kind, path) in reported {
        fake.emit(kind, &path);
        pass(&watcher, 400).await;
        assert_eq!(events.take(), [WatchMode::Active], "{kind:?} {}", path.display());
    }
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_source_directory_watches_a_repository_for_its_marker_only() {
    let root = temporary_directory("workbench-watcher-source-");
    let source = root.path().join("source");
    let alpha = source.join("group").join("alpha");
    let mirror = source.join("mirror.git");
    fs::create_dir_all(alpha.join(".git").join("refs")).unwrap();
    fs::create_dir_all(alpha.join("src")).unwrap();
    fs::create_dir_all(source.join("group").join("plain")).unwrap();
    fs::create_dir_all(mirror.join("objects")).unwrap();
    fs::create_dir_all(mirror.join("refs")).unwrap();
    fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(vec![WatchRoot::new(&source, WatchRootKind::Source)], &events, 1_000);
    watcher.ready().await;
    assert_eq!(
        fake.watch_calls(),
        sorted(vec![
            root.path().to_owned(),
            source.clone(),
            source.join("group"),
            alpha.clone(),
            source.join("group").join("plain"),
            mirror.clone(),
        ])
    );

    let created = EventKind::Create(CreateKind::Any);
    let written = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    for path in [alpha.join("src"), alpha.join("file.txt"), mirror.join("config")] {
        fake.emit(written, &path);
        pass(&watcher, 400).await;
        assert_eq!(events.all(), [], "{}", path.display());
    }
    for (kind, path) in [
        (EventKind::Remove(RemoveKind::Any), alpha.join(".git")),
        (written, mirror.join("HEAD")),
        (created, source.join("group").join("new")),
        (created, source.join("group").join("plain").join(".git")),
    ] {
        fake.emit(kind, &path);
        pass(&watcher, 400).await;
        assert_eq!(events.take(), [WatchMode::Active], "{}", path.display());
    }
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_watch_is_reported_as_fallback_and_tried_again_at_the_next_poll() {
    let root = temporary_directory("workbench-watcher-refused-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    lock(&fake.0).refused.insert(deep.clone());
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    assert_eq!(fake.watching(), sorted(vec![root.path().to_owned(), source.clone()]));

    // A change is still reported, as one that may not be the only one.
    fake.emit(EventKind::Modify(ModifyKind::Any), &source.join("file"));
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);

    lock(&fake.0).refused.clear();
    pass(&watcher, 30_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);
    assert_eq!(fake.watch_count(&deep), 2);
    assert_eq!(
        fake.watching(),
        sorted(vec![root.path().to_owned(), source.clone(), deep.clone()])
    );
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_backend_that_cannot_be_opened_is_asked_for_once_per_walk() {
    let root = temporary_directory("workbench-watcher-unavailable-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    lock(&fake.0).unavailable = true;
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    assert_eq!(lock(&fake.0).opened, 1);

    lock(&fake.0).unavailable = false;
    pass(&watcher, 30_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);
    assert_eq!(lock(&fake.0).opened, 2);
    assert_eq!(fake.watching().len(), 3);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_failing_watch_degrades_the_watcher_until_the_next_walk_replaces_it() {
    let root = temporary_directory("workbench-watcher-failure-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;

    lock(&fake.0).sink.as_ref().unwrap().failed(std::slice::from_ref(&deep));
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Fallback]);
    assert_eq!(fake.unwatch_calls(), std::slice::from_ref(&deep));
    assert_eq!(fake.watch_count(&deep), 2);
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn the_poll_reports_fallback_and_finds_what_no_event_announced() {
    let root = temporary_directory("workbench-watcher-poll-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    pass(&watcher, 29_900).await;
    assert_eq!(events.all(), []);

    // Another directory takes a watched path, and the old one moves aside, unannounced.
    fs::rename(&deep, source.join("old")).unwrap();
    fs::create_dir(&deep).unwrap();
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Fallback]);
    assert_eq!(fake.unwatch_calls(), std::slice::from_ref(&deep));
    assert_eq!(fake.watch_count(&deep), 2);
    assert_eq!(fake.watch_count(&source.join("old")), 1);
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);

    // Everything is watched, and the next poll is only for what a file system does not report.
    pass(&watcher, 299_000).await;
    assert_eq!(events.all(), []);
    pass(&watcher, 1_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    assert_eq!(fake.watch_calls().len(), 5);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn the_poll_comes_more_often_while_part_of_the_tree_is_not_watched() {
    let root = temporary_directory("workbench-watcher-poll-degraded-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    lock(&fake.0).refused.insert(deep);
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    pass(&watcher, 90_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback; 3]);

    // Everything is watched again from the next poll on.
    lock(&fake.0).refused.clear();
    pass(&watcher, 30_000).await;
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);
    pass(&watcher, 290_000).await;
    assert_eq!(events.all(), []);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_poll_can_be_asked_for_and_follows_the_one_before_after_five_seconds() {
    let root = temporary_directory("workbench-watcher-refresh-");
    let source = root.path().join("source");
    fs::create_dir_all(source.join("deep")).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    pass(&watcher, 60_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    watcher.refresh();
    pass(&watcher, 1).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    assert_eq!(lock(&fake.0).commits, 3);

    for _ in 0..10 {
        watcher.refresh();
        pass(&watcher, 100).await;
    }
    assert_eq!(events.all(), []);
    pass(&watcher, 4_100).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    pass(&watcher, 60_000).await;
    assert_eq!(events.all(), []);
    settle(&watcher).await;
}

#[tokio::test]
async fn nothing_is_reported_as_active_before_a_walk_has_shown_it() {
    let root = temporary_directory("workbench-watcher-walking-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let hold = |fake: &Fake| {
        let (entered, has_entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        lock(&fake.0).gate = Some(Gate {
            path: source.clone(),
            entered,
            release: released,
        });
        (has_entered, release)
    };
    let change = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    let events = Events::default();
    let fake = Fake::default();
    lock(&fake.0).refused.insert(deep.clone());
    let (has_entered, release) = hold(&fake);
    let watcher = fake.watcher(worktree(&source), &events, 10);
    eventually("the first walk begins", || has_entered.try_recv().is_ok()).await;
    fake.emit(change, &source.join("file"));
    eventually("the change is reported", || events.count() > 0).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    release.send(()).unwrap();
    watcher.ready().await;
    quiet(&events).await;
    events.take();

    // Not every directory is watched after the first walk, and the second has not got that far.
    let (has_entered, release) = hold(&fake);
    lock(&fake.0).sink.as_ref().unwrap().lose(&source);
    eventually("the second walk begins", || has_entered.try_recv().is_ok()).await;
    events.take();
    fake.emit(change, &source.join("file"));
    eventually("the change is reported", || events.count() > 0).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    lock(&fake.0).refused.clear();
    release.send(()).unwrap();
    eventually("everything is watched", || events.includes(WatchMode::Active)).await;
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_backend_that_installs_its_watches_late_gets_one_more_walk() {
    let root = temporary_directory("workbench-watcher-batched-");
    let source = root.path().join("source");
    let deep = source.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    {
        let mut fake = lock(&fake.0);
        fake.deferred = true;
        fake.refused.insert(deep.clone());
    }
    let watcher = fake.watcher(worktree(&source), &events, 10);
    watcher.ready().await;
    idle(&watcher).await;
    // The second walk installs nothing new, so there is no third.
    assert_eq!(lock(&fake.0).commits, 2);
    assert_eq!(fake.watching(), sorted(vec![root.path().to_owned(), source.clone()]));
    assert_eq!(fake.watch_count(&source), 1);
    assert_eq!(fake.watch_count(&deep), 2);
    pass(&watcher, 400).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);

    lock(&fake.0).refused.clear();
    pass(&watcher, 30_000).await;
    assert_eq!(events.take(), [WatchMode::Fallback, WatchMode::Active]);
    assert_eq!(lock(&fake.0).commits, 4);
    assert_eq!(fake.watching().len(), 3);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn the_directories_nearest_to_the_root_are_watched_first() {
    let root = temporary_directory("workbench-watcher-nearest-");
    let source = root.path().join("source");
    let names = ["a", "b", "c"].map(|name| source.join(name));
    for near in &names {
        fs::create_dir_all(near.join("deep").join("deeper")).unwrap();
        fs::write(near.join("file"), "content\n").unwrap();
    }
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 5);
    watcher.ready().await;
    let nearest = || {
        let [a, b, c] = names.clone();
        sorted(vec![root.path().to_owned(), source.clone(), a, b, c])
    };
    assert_eq!(fake.watch_calls(), nearest());
    pass(&watcher, 200).await;
    assert_eq!(events.take(), [WatchMode::Fallback]);
    settle(&watcher).await;

    // A tree that just fits is watched completely, whatever files there are besides.
    for near in &names {
        fs::remove_dir_all(near.join("deep")).unwrap();
    }
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 5);
    watcher.ready().await;
    assert_eq!(fake.watch_calls(), nearest());
    pass(&watcher, 200).await;
    assert_eq!(events.all(), []);
    settle(&watcher).await;
}

#[cfg(target_os = "linux")]
#[test]
fn takes_no_more_than_half_of_the_watches_that_are_left() {
    assert_eq!(inotify::share_of(8_192, 0), 4_096);
    assert_eq!(inotify::share_of(8_192, 8_000), 96);
    assert_eq!(inotify::share_of(8_192, 9_000), 0);
    assert_eq!(inotify::share_of(1_048_576, 100_000), 32_768);
    // Others in the same hub count, a watcher's own watches do not.
    let hub = Hub::new(false);
    inotify::measure();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !inotify::measured() {
        assert!(std::time::Instant::now() < deadline, "the system was not measured");
        std::thread::sleep(Duration::from_millis(10));
    }
    let share = inotify::share();
    assert_eq!(hub.allowance(0), share / 2);
    for index in 0..10 {
        let path = PathBuf::from(format!("/{index}"));
        lock(&hub.routes).paths.insert(path, Route::default());
    }
    assert_eq!(hub.allowance(10), share / 2);
    assert_eq!(hub.allowance(4), share.saturating_sub(6) / 2);
}

/// More directories than were watched before the limit of the system was asked for.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_repository_with_many_directories_is_watched_completely() {
    let root = temporary_directory("workbench-watcher-many-");
    let repository = root.path().join("repository");
    for first in 0..40 {
        for second in 0..30 {
            fs::create_dir_all(repository.join(format!("a{first}")).join(format!("b{second}"))).unwrap();
        }
    }
    let events = Events::default();
    let hub = hub();
    eventually("the system is measured", inotify::measured).await;
    let watcher = DirectoryWatcher::new(hub, worktree(&repository), events.callback());
    watcher.ready().await;
    quiet(&events).await;
    assert!(!events.includes(WatchMode::Fallback));
    fs::write(repository.join("a39").join("b29").join("file"), "content\n").unwrap();
    eventually("the change is reported", || events.count() > 0).await;
    assert_eq!(events.all()[0], WatchMode::Active);
    settle(&watcher).await;
}

#[tokio::test(start_paused = true)]
async fn a_tree_deeper_than_the_bound_is_watched_down_to_it() {
    let root = temporary_directory("workbench-watcher-depth-");
    let source = root.path().join("source");
    let mut deepest = source.clone();
    for level in 0..MAXIMUM_DEPTH + 2 {
        deepest.push(format!("d{level}"));
    }
    fs::create_dir_all(&deepest).unwrap();
    let events = Events::default();
    let fake = Fake::default();
    let watcher = fake.watcher(worktree(&source), &events, 1_000);
    watcher.ready().await;
    // The parent, the root at depth 0, and the directories at depths 1 to 24.
    assert_eq!(fake.watch_calls().len(), MAXIMUM_DEPTH + 2);
    assert!(!fake.watch_calls().contains(&deepest));
    pass(&watcher, 200).await;
    assert_eq!(events.all(), [WatchMode::Fallback]);
    settle(&watcher).await;
}

/// Not a test of behaviour: prints what watching a very large tree costs. Run with
/// `cargo test ... measures_a_large_tree -- --ignored --nocapture`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "measurement: builds a tree of 110,000 directories"]
async fn measures_a_large_tree() {
    let root = temporary_directory("workbench-watcher-large-");
    let repository = root.path().join("repository");
    let built = std::time::Instant::now();
    let mut directories = 0_usize;
    for first in 0..100 {
        for second in 0..100 {
            let parent = repository.join(format!("a{first:02}")).join(format!("b{second:02}"));
            for third in 0..10 {
                fs::create_dir_all(parent.join(format!("c{third}"))).unwrap();
                directories += 1;
            }
            fs::write(parent.join("file.txt"), "content\n").unwrap();
            directories += 1;
        }
        directories += 1;
    }
    eprintln!("built {directories} directories in {:?}", built.elapsed());

    let events = Events::default();
    let started = std::time::Instant::now();
    let watcher = DirectoryWatcher::new(hub(), worktree(&repository), events.callback());
    watcher.ready().await;
    eprintln!("first walk, installing the watches: {:?}", started.elapsed());
    let watches: usize = fs::read_dir("/proc/self/fdinfo")
        .unwrap()
        .flatten()
        .filter_map(|descriptor| fs::read_to_string(descriptor.path()).ok())
        .map(|text| text.lines().filter(|line| line.starts_with("inotify ")).count())
        .max()
        .unwrap_or(0);
    eprintln!("inotify watches held: {watches}");
    eventually("the bound is reported", || events.includes(WatchMode::Fallback)).await;

    let mut longest = Duration::ZERO;
    let mut total = Duration::ZERO;
    for _ in 0..20 {
        let walk = std::time::Instant::now();
        reconcile(&watcher.shared);
        longest = longest.max(walk.elapsed());
        total += walk.elapsed();
    }
    eprintln!("later walks: mean {:?}, longest {:?}", total / 20, longest);

    // A directory inside the covered part of the tree: the walk takes them in listing order.
    let watched = lock(&hub().hub.routes)
        .paths
        .keys()
        .rfind(|path| path.starts_with(&repository))
        .cloned()
        .unwrap();
    quiet(&events).await;
    events.take();
    let storm = std::time::Instant::now();
    for index in 0..20_000 {
        fs::write(watched.join(format!("f{}", index % 50)), "x").unwrap();
    }
    eprintln!("20,000 writes into a watched directory took {:?}", storm.elapsed());
    eventually("the writes are reported", || events.count() > 0).await;
    quiet(&events).await;
    eprintln!("callbacks for them: {:?}", events.all());
    settle(&watcher).await;
}
