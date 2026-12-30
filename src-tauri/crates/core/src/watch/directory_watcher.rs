//! Notices that something changed under a repository's directories.
//!
//! A [`DirectoryWatcher`] tells its owner *that* files or Git state changed, never what: the owner
//! re-reads whatever it shows. Native events are debounced and coalesced into one callback, and a
//! periodic poll covers whatever the operating system does not report: every five minutes while
//! every directory is watched, every 30 seconds otherwise, 30 seconds after the start, and when the
//! owner asks for one ([`DirectoryWatcher::refresh`]).
//!
//! On Linux every directory gets its own native watch. On Windows and macOS one recursive watch
//! serves a whole root ([`Hub::recursive`]), and the directories decide only what is reported. The
//! walk that finds them is bounded, so that a very large tree costs a fixed amount instead of
//! exhausting the operating system's watch limit:
//!
//! - on Linux, the watchers of one [`WatchHub`] together take no more than half of the user's
//!   inotify watches that other programs have left, and each of them no more than half of what
//!   the others leave ([`Hub::allowance`]); elsewhere at most 1,024 directories each;
//! - the directories nearest to each root come first;
//! - at most 200,000 directory entries read per walk, and no directory nested deeper than 24;
//! - symbolic links are never followed, `.git` is never entered from a working tree, and the
//!   object store of a Git directory is never watched.
//!
//! A tree that does not fit those bounds, a watch the operating system refuses and a directory
//! that has disappeared all leave the watcher *degraded*: it keeps the watches it has, reports
//! [`WatchMode::Fallback`] instead of [`WatchMode::Active`], and relies on the poll for the rest.
//! Walks happen at start, after an event that adds, removes or renames an entry, and at every
//! poll; never more than one at a time.
//!
//! All watchers created from one [`WatchHub`] share a single native watch instance and its one
//! thread, however many repositories are open: on Linux a user has few such instances (128 by
//! default, shared with every other program). A directory that several watchers want is watched
//! once and reported to each of them. On macOS every watcher has its own ([`WatchHub::instance`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::future::Future;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use notify::event::{EventKind, ModifyKind};
use notify::{RecursiveMode, Watcher as _};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

/// How many directories one watcher watches where nothing else sets a limit.
#[cfg(not(target_os = "linux"))]
const WATCH_LIMIT: usize = 1024;
/// How many directories the watchers of one hub watch together on Linux, however many inotify
/// watches the user may have. Each one keeps about a kilobyte of kernel memory.
#[cfg(target_os = "linux")]
const MAXIMUM_WATCHES: usize = 32_768;
/// Directory entries one walk reads before it gives up on the rest of the tree.
const MAXIMUM_ENTRIES: usize = 200_000;
const MAXIMUM_DEPTH: usize = 24;
/// Events closer together than this are one change.
const QUIET_PERIOD: Duration = Duration::from_millis(180);
/// A steady stream of events is reported at least this often.
const MAXIMUM_DELAY: Duration = Duration::from_millis(1000);
/// The time between two polls while part of the tree is not watched.
const FALLBACK_INTERVAL: Duration = Duration::from_secs(30);
/// The time between two polls while everything is watched. Some file systems, those of a network
/// above all, do not report every change.
const SAFETY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A poll the owner asks for follows the one before after at least this time.
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// How a change was noticed: `watching` of `repositoryInvalidationSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WatchMode {
    /// A native event, while every directory under the roots is watched.
    Active,
    /// The periodic poll, or any change while part of the tree is not watched.
    Fallback,
}

/// `repositoryInvalidationSchema`: the payload of the `repository:invalidated` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryInvalidation {
    /// An open repository changed on disk.
    Repository {
        id: String,
        revision: u64,
        watching: WatchMode,
    },
    /// The repository manager's source directories changed.
    Manager { revision: u64 },
}

/// What a root holds, which decides what is watched below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchRootKind {
    /// A working tree: every directory except `.git`.
    Worktree,
    /// A Git directory: every directory except `objects`; lock files and `objects` are ignored.
    Git,
    /// A source directory of the repository manager: folders are followed until a repository is
    /// found, and of a repository only its marker (`.git`, or `HEAD` when bare) is watched.
    Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRoot {
    /// Absolute and canonical: events are matched against the paths the walk builds from it.
    pub path: PathBuf,
    pub kind: WatchRootKind,
}

impl WatchRoot {
    pub fn new(path: impl Into<PathBuf>, kind: WatchRootKind) -> Self {
        Self {
            path: path.into(),
            kind,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The native watch instance that [`DirectoryWatcher`]s share. Create one for the application and
/// hand it to every watcher; clones refer to the same instance.
///
/// The instance is opened with the first watch and closed when the last watcher has gone.
#[derive(Clone)]
pub struct WatchHub {
    hub: Arc<Hub>,
}

impl WatchHub {
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        inotify::measure();
        Self::of(Hub::new(cfg!(any(windows, target_os = "macos"))))
    }

    /// The native instance for a new watcher. FSEvents ends its event stream and starts another one
    /// when the watched paths change, and what it has not reported by then is lost. So that no
    /// watcher loses events because another one starts or stops, each has its own stream on macOS.
    fn instance(&self) -> Arc<Hub> {
        if cfg!(target_os = "macos") {
            return Arc::new(Hub::new(self.hub.recursive));
        }
        Arc::clone(&self.hub)
    }

    fn of(hub: Hub) -> Self {
        Self { hub: Arc::new(hub) }
    }
}

impl Default for WatchHub {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WatchHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WatchHub").finish_non_exhaustive()
    }
}

/// Bounded, symlink-safe native invalidation with a polling fallback for missed events and limits.
///
/// Must be created within a Tokio runtime. The callback is called from the watcher's own task on
/// that runtime, one call at a time; it should return quickly and must not block.
///
/// [`dispose`](Self::dispose) (also run when the watcher is dropped) stops new work at once and
/// releases the native watches; [`settled`](Self::settled) resolves when nothing is left.
pub struct DirectoryWatcher {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DirectoryWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectoryWatcher")
            .field("roots", &self.shared.roots)
            .field("closed", &self.shared.is_closed())
            .finish_non_exhaustive()
    }
}

impl DirectoryWatcher {
    /// Watches `roots`. `changed` is called after each debounced burst of native events, when the
    /// watch coverage changes, and at every poll.
    pub fn new(hub: &WatchHub, roots: Vec<WatchRoot>, changed: impl Fn(WatchMode) + Send + Sync + 'static) -> Self {
        let shared = Arc::clone(&hub.hub);
        Self::with_limit(hub, roots, changed, Box::new(move |own| shared.allowance(own)))
    }

    fn with_limit(
        hub: &WatchHub,
        roots: Vec<WatchRoot>,
        changed: impl Fn(WatchMode) + Send + Sync + 'static,
        limit: Limit,
    ) -> Self {
        let hub = hub.instance();
        let open = move |sink| Some(Box::new(Hub::join(&hub, sink)) as Box<dyn Backend>);
        Self::start(roots, Box::new(changed), limit, Box::new(open))
    }

    fn start(roots: Vec<WatchRoot>, changed: Changed, limit: Limit, open_backend: OpenBackend) -> Self {
        let shared = Arc::new(Shared {
            roots,
            limit,
            changed,
            open_backend,
            runtime: tokio::runtime::Handle::current(),
            closed: AtomicBool::new(false),
            degraded: AtomicBool::new(false),
            failing: AtomicBool::new(false),
            refresh: AtomicBool::new(false),
            reconcile_again: AtomicBool::new(false),
            filters: Mutex::new(HashMap::new()),
            lost: Mutex::new(HashSet::new()),
            burst: Mutex::new(None),
            wake: Notify::new(),
            stop: CancellationToken::new(),
            topology: Mutex::new(Some(Topology::default())),
            progress: watch::Sender::new(Progress {
                ready: false,
                walks: 0,
                backends: 0,
                actor: true,
            }),
        });
        tokio::spawn(run(ActorGuard(Arc::clone(&shared))));
        Self { shared }
    }

    /// Resolves when the first walk has finished: from then on the watches it could install
    /// report changes. Also resolves when the watcher is disposed before that.
    pub fn ready(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut progress = self.shared.progress.subscribe();
        async move {
            let _ = progress.wait_for(|progress| progress.ready).await;
        }
    }

    /// Polls now, or as soon as [`REFRESH_INTERVAL`] has passed since the last poll. For the moment
    /// in which the user turns to what the watcher keeps up to date.
    pub fn refresh(&self) {
        self.shared.refresh.store(true, Ordering::SeqCst);
        self.shared.wake.notify_one();
    }

    /// Stops the watcher. No callback begins after this returns (one that is already running on
    /// another thread finishes), timers are cancelled, a walk in progress stops at its next step,
    /// and the native watches are released in the background. Idempotent; never blocks.
    pub fn dispose(&self) {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *lock(&self.shared.burst) = None;
        self.shared.stop.cancel();
        // A walk in progress holds the watches and releases them itself when it sees `closed`.
        let topology = lock(&self.shared.topology).take();
        if let Some(topology) = topology {
            // Removing a thousand native watches takes a moment, so not on the caller's thread.
            // A runtime that is shutting down drops the closure, which releases them as well.
            self.shared.runtime.spawn_blocking(move || drop(topology));
        }
        self.shared.progress.send_modify(|_| {});
    }

    /// Resolves when no walk is in progress. After [`dispose`](Self::dispose) it also waits until
    /// the operating system has given up every watch that only this watcher wanted and the last
    /// callback has returned. The future does not borrow the watcher, so it can outlive it.
    pub fn settled(&self) -> impl Future<Output = ()> + Send + 'static {
        let shared = Arc::clone(&self.shared);
        async move {
            let mut progress = shared.progress.subscribe();
            let _ = progress
                .wait_for(|progress| {
                    progress.walks == 0 && (!shared.is_closed() || (progress.backends == 0 && !progress.actor))
                })
                .await;
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.dispose();
    }
}

type Changed = Box<dyn Fn(WatchMode) + Send + Sync>;

/// How many directories a watcher may watch that watches the given number now. The parent of each
/// root counts: it is watched for the root itself appearing, disappearing or being replaced.
type Limit = Box<dyn Fn(usize) -> usize + Send + Sync>;

/// What `settled` and `ready` wait for.
#[derive(Debug, Clone, Copy)]
struct Progress {
    /// The first walk has finished, or never will.
    ready: bool,
    /// Walks that hold directory handles.
    walks: usize,
    /// Native backends that have not yet let go of their event handler, which they do when their
    /// operating-system handles are closed.
    backends: usize,
    /// The task that delivers callbacks is alive.
    actor: bool,
}

/// Which events of one watched directory matter.
#[derive(Debug, Clone)]
struct Filter {
    /// `None` admits every entry; otherwise only the named ones.
    names: Option<HashSet<OsString>>,
    /// The directory is, or lies inside, a Git directory.
    git: bool,
}

/// The events since the last callback.
#[derive(Debug, Clone, Copy)]
struct Burst {
    first: Instant,
    last: Instant,
}

impl Burst {
    fn deadline(&self) -> Instant {
        (self.last + QUIET_PERIOD).min(self.first + MAXIMUM_DELAY)
    }
}

struct Shared {
    roots: Vec<WatchRoot>,
    limit: Limit,
    changed: Changed,
    open_backend: OpenBackend,
    /// Native events arrive on the backend's own thread; the clock is read through the runtime
    /// so that every timestamp comes from the clock the timers use.
    runtime: tokio::runtime::Handle,
    closed: AtomicBool,
    /// Part of the tree is not watched, as far as the last complete walk and the failures since
    /// then tell.
    degraded: AtomicBool,
    /// A watch has failed since the last walk began.
    failing: AtomicBool,
    /// The owner asked for a poll.
    refresh: AtomicBool,
    /// The directory topology may have changed since the last walk began.
    reconcile_again: AtomicBool,
    /// The filters of the watched directories. Never held across a call into the backend, whose
    /// thread takes this lock for every event.
    filters: Mutex<HashMap<PathBuf, Filter>>,
    /// Watched directories that were removed, renamed or replaced, or whose watch failed. The
    /// backend may have dropped or orphaned their watches, and those of everything below; the
    /// next walk installs them afresh.
    lost: Mutex<HashSet<PathBuf>>,
    burst: Mutex<Option<Burst>>,
    wake: Notify,
    stop: CancellationToken,
    /// The watch set, while no walk is working on it. `None` during a walk and after disposal.
    topology: Mutex<Option<Topology>>,
    progress: watch::Sender<Progress>,
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn now(&self) -> Instant {
        let _runtime = self.runtime.enter();
        Instant::now()
    }

    /// Records a change. The callback follows after a quiet period, or after the maximum delay
    /// when events keep coming. `rename` says that an entry appeared, disappeared or was renamed,
    /// so the directories have to be walked again.
    fn notify(&self, rename: bool) {
        if self.is_closed() {
            return;
        }
        if rename {
            self.reconcile_again.store(true, Ordering::SeqCst);
        }
        let now = self.now();
        let started = {
            let mut burst = lock(&self.burst);
            match burst.as_mut() {
                Some(burst) => {
                    burst.last = now;
                    false
                }
                None => {
                    *burst = Some(Burst { first: now, last: now });
                    true
                }
            }
        };
        if started {
            self.wake.notify_one();
        }
    }

    /// Ends the current burst if its callback is due.
    fn take_due_burst(&self) -> bool {
        let now = Instant::now();
        let mut burst = lock(&self.burst);
        if burst.as_ref().is_some_and(|burst| burst.deadline() <= now) {
            *burst = None;
            true
        } else {
            false
        }
    }

    fn deliver(&self, mode: WatchMode) {
        if self.is_closed() {
            return;
        }
        (self.changed)(mode);
    }

    /// Until the first walk has finished nobody knows what is watched.
    fn mode(&self) -> WatchMode {
        if self.degraded.load(Ordering::SeqCst) || !self.progress.borrow().ready {
            WatchMode::Fallback
        } else {
            WatchMode::Active
        }
    }

    /// How long after one poll, or after the start, the next one is due. The first one comes early
    /// in any case: no event has announced what changed before the first walk came by.
    fn poll_interval(&self, first: bool) -> Duration {
        if self.refresh.load(Ordering::SeqCst) {
            REFRESH_INTERVAL
        } else if !first && self.mode() == WatchMode::Active {
            SAFETY_INTERVAL
        } else {
            FALLBACK_INTERVAL
        }
    }

    /// Starts a walk, or asks the one in progress to be followed by another.
    fn request_reconcile(self: &Arc<Self>, walk: &mut Option<JoinHandle<()>>) {
        if self.is_closed() {
            return;
        }
        if walk.is_some() {
            self.reconcile_again.store(true, Ordering::SeqCst);
            return;
        }
        self.reconcile_again.store(false, Ordering::SeqCst);
        let guard = WalkGuard::new(self);
        *walk = Some(tokio::task::spawn_blocking(move || reconcile(&guard.0)));
    }

    fn sink(self: &Arc<Self>) -> EventSink {
        self.progress.send_modify(|progress| progress.backends += 1);
        EventSink {
            shared: Arc::clone(self),
        }
    }
}

/// Counts a walk from the moment it is requested until its thread has let go of everything,
/// whether it ran, panicked or was never started.
struct WalkGuard(Arc<Shared>);

impl WalkGuard {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.progress.send_modify(|progress| progress.walks += 1);
        Self(Arc::clone(shared))
    }
}

impl Drop for WalkGuard {
    fn drop(&mut self) {
        self.0.progress.send_modify(|progress| progress.walks -= 1);
    }
}

struct ActorGuard(Arc<Shared>);

impl Drop for ActorGuard {
    fn drop(&mut self) {
        self.0.progress.send_modify(|progress| {
            progress.actor = false;
            progress.ready = true;
        });
    }
}

/// Owns the timers and delivers the callbacks, one at a time.
async fn run(actor: ActorGuard) {
    let shared = &actor.0;
    let mut polled = Instant::now();
    let mut first = true;
    let mut walk: Option<JoinHandle<()>> = None;
    shared.request_reconcile(&mut walk);
    loop {
        let flush_at = lock(&shared.burst).as_ref().map(Burst::deadline);
        tokio::select! {
            biased;
            () = shared.stop.cancelled() => break,
            () = finished(&mut walk) => {
                walk = None;
                shared.progress.send_if_modified(|progress| !std::mem::replace(&mut progress.ready, true));
                if shared.reconcile_again.load(Ordering::SeqCst) {
                    shared.request_reconcile(&mut walk);
                }
            }
            () = tokio::time::sleep_until(polled + shared.poll_interval(first)) => {
                polled = Instant::now();
                first = false;
                shared.refresh.store(false, Ordering::SeqCst);
                shared.deliver(WatchMode::Fallback);
                shared.request_reconcile(&mut walk);
            }
            () = wait_until(flush_at) => {
                // More events may have arrived while waiting; then the quiet period starts over.
                if shared.take_due_burst() {
                    shared.deliver(shared.mode());
                    if shared.reconcile_again.load(Ordering::SeqCst) {
                        shared.request_reconcile(&mut walk);
                    }
                }
            }
            () = shared.wake.notified() => {}
        }
    }
}

async fn finished(walk: &mut Option<JoinHandle<()>>) {
    match walk {
        Some(walk) => {
            let _ = walk.await;
        }
        None => std::future::pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Where a backend delivers what the operating system reports. The backend owns it for as long
/// as it holds native resources: dropping it is how the watcher learns that they are released.
struct EventSink {
    shared: Arc<Shared>,
}

impl EventSink {
    /// Called for every native event, on the backend's thread.
    fn event(&self, event: &notify::Event) {
        let shared = &self.shared;
        if shared.is_closed() {
            return;
        }
        let Some(rename) = renames(event.kind) else {
            return;
        };
        if event.need_rescan() {
            // The operating system dropped events. Anything may have changed, anywhere.
            shared.notify(true);
            return;
        }
        let mut admitted = false;
        let mut lost = Vec::new();
        {
            let filters = lock(&shared.filters);
            for path in &event.paths {
                let name = path.file_name();
                // The path names an entry of a watched directory, is a watched directory itself,
                // or both; a directory and its parent each report what happens to the directory.
                let watched = filters.get(path.as_path());
                admitted |= path
                    .parent()
                    .and_then(|directory| filters.get(directory))
                    .is_some_and(|filter| admits(filter, name))
                    || watched.is_some_and(|filter| admits(filter, name));
                if rename && watched.is_some() {
                    lost.push(path.clone());
                }
            }
        }
        if !lost.is_empty() {
            lock(&shared.lost).extend(lost);
        }
        if admitted {
            shared.notify(rename);
        }
    }

    /// Called when the backend reports that it failed, for the given directories if it says so.
    fn failed(&self, paths: &[PathBuf]) {
        let shared = &self.shared;
        if shared.is_closed() {
            return;
        }
        lock(&shared.lost).extend(paths.iter().cloned());
        // In this order: a walk that ends now reads them the other way round.
        shared.failing.store(true, Ordering::SeqCst);
        shared.degraded.store(true, Ordering::SeqCst);
        shared.notify(true);
    }

    /// Called when a directory above the watched directory `path` was removed, renamed or
    /// replaced, which no event of the directory itself announces.
    fn lose(&self, path: &Path) {
        let shared = &self.shared;
        if shared.is_closed() {
            return;
        }
        lock(&shared.lost).insert(path.to_owned());
        shared.notify(true);
    }
}

/// Whether the event says only that the entries of the directory `path` changed. Windows reports that
/// for the entry of the directory, beside what happened to the entries themselves. Taken for a change
/// of its own, it would announce every lock file that Git makes in `.git`.
fn tells_of_entries(kind: EventKind, path: &Path, is_watched: bool) -> bool {
    kind == EventKind::Modify(ModifyKind::Any) && (is_watched || path.file_name().is_some_and(|name| name == ".git"))
}

/// Whether an event of this kind adds, removes or renames an entry, which changes what there is
/// to watch. `None` for an event that changes nothing.
fn renames(kind: EventKind) -> Option<bool> {
    match kind {
        // Reading a file or listing a directory changes nothing. Git's own status reads open
        // every watched directory, and reporting them would make each refresh cause another.
        EventKind::Access(_) => None,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => Some(true),
        EventKind::Modify(_) => Some(false),
        EventKind::Any | EventKind::Other => Some(true),
    }
}

impl Drop for EventSink {
    fn drop(&mut self) {
        self.shared.progress.send_modify(|progress| progress.backends -= 1);
    }
}

/// Whether an event for the entry `name` of a watched directory is a change worth reporting.
/// An event without a name passes.
fn admits(filter: &Filter, name: Option<&OsStr>) -> bool {
    let Some(name) = name else {
        return true;
    };
    if filter.names.as_ref().is_some_and(|names| !names.contains(name)) {
        return false;
    }
    // Git takes and releases lock files around every update, and writes objects before the
    // reference that makes them reachable: neither is a change of repository state.
    !(filter.git && (name == "objects" || name.as_encoded_bytes().ends_with(b".lock")))
}

/// A set of native, non-recursive directory watches.
trait Backend: Send {
    /// Starts reporting changes to the directory's entries. `false` when it cannot be watched.
    fn watch(&mut self, path: &Path) -> bool;

    /// Stops reporting them. `replaced` says that another directory has taken the path, so that
    /// the native watch, if others still share it, follows the wrong directory.
    fn unwatch(&mut self, path: &Path, replaced: bool);

    /// Applies what the backend held back, at the end of a walk.
    fn commit(&mut self) -> Commit;
}

/// What a backend that defers its work reports once it has applied it.
#[derive(Debug, Default)]
struct Commit {
    /// Directories whose watch was accepted by `watch` and then could not be installed.
    failed: Vec<PathBuf>,
    /// Watches were installed only now, after their directories had been listed.
    installed: bool,
    /// The backend reports nothing any more and has to be replaced.
    broken: bool,
}

type OpenBackend = Box<dyn Fn(EventSink) -> Option<Box<dyn Backend>> + Send + Sync>;

enum Queued {
    Watch(PathBuf),
    Unwatch { path: PathBuf, replaced: bool },
}

/// What the native watcher has to do for a change to the routes.
enum Native {
    Install(PathBuf),
    /// The watch that exists is no longer attached to the directory at the path.
    Reinstall(PathBuf),
    Remove(PathBuf),
}

/// The open native watcher.
struct Instance {
    watcher: notify::RecommendedWatcher,
    /// What it watches, if the hub is [recursive](Hub::recursive).
    trees: BTreeMap<PathBuf, RecursiveMode>,
}

/// One native watcher for any number of [`DirectoryWatcher`]s.
struct Hub {
    /// One native watch covers a root and everything below it, instead of one for each directory.
    /// On Windows a watch is an open directory, and no directory in which another one is open can
    /// be renamed. On macOS every new directory would end the event stream ([`WatchHub::instance`]).
    ///
    /// A walk applies its changes all at once then, because only the end shows what one watch has to
    /// cover. Otherwise a watch is installed before its directory is listed, which leaves no gap
    /// between the listing and the first event.
    recursive: bool,
    /// Held across calls into the native watcher, which wait for its thread. That thread never
    /// takes this lock.
    native: Mutex<Option<Instance>>,
    /// Taken by the native watcher's thread for every event, so never held across a call into
    /// the native watcher.
    routes: Arc<Mutex<Routes>>,
}

/// The inotify watches of the user, which all of the user's programs share. A program that takes
/// the last one leaves the others, such as an editor, without a way to notice changes.
#[cfg(target_os = "linux")]
mod inotify {
    use std::sync::{Once, OnceLock};

    /// What Linux allowed before it took the size of the memory into account.
    const FORMER_DEFAULT: usize = 8_192;
    /// What this process takes until it knows better.
    const PROVISIONAL_SHARE: usize = 2_048;

    static SHARE: OnceLock<usize> = OnceLock::new();

    /// How many watches this process may take: half of those that nobody used when it started, up
    /// to [`MAXIMUM_WATCHES`](super::MAXIMUM_WATCHES). Does not wait for [`measure`]; a watcher
    /// that wants more looks again at its next walk.
    pub(super) fn share() -> usize {
        SHARE.get().copied().unwrap_or(PROVISIONAL_SHARE)
    }

    /// Finds out, once and on a thread of its own, what the system allows and what is in use: that
    /// takes a tenth of a second or more, and nobody should wait for it to open a repository.
    pub(super) fn measure() {
        static STARTED: Once = Once::new();
        STARTED.call_once(|| {
            std::thread::spawn(|| {
                let allowed = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                    .unwrap_or(FORMER_DEFAULT);
                SHARE.get_or_init(|| share_of(allowed, used_by_others()));
            });
        });
    }

    #[cfg(test)]
    pub(super) fn measured() -> bool {
        SHARE.get().is_some()
    }

    pub(super) fn share_of(allowed: usize, used: usize) -> usize {
        (allowed.saturating_sub(used) / 2).min(super::MAXIMUM_WATCHES)
    }

    /// The watches of the other processes this one may look into, which are those of the same
    /// user.
    fn used_by_others() -> usize {
        let own = std::process::id().to_string();
        let mut used = 0;
        for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let name = process.file_name();
            let is_process = name.as_encoded_bytes().iter().all(u8::is_ascii_digit);
            if !is_process || name == own.as_str() {
                continue;
            }
            let descriptors = std::fs::read_dir(process.path().join("fd"));
            for descriptor in descriptors.into_iter().flatten().flatten() {
                if std::fs::read_link(descriptor.path()).is_ok_and(|target| target.as_os_str() == "anon_inode:inotify")
                {
                    let details = process.path().join("fdinfo").join(descriptor.file_name());
                    let text = std::fs::read_to_string(details).unwrap_or_default();
                    used += text.lines().filter(|line| line.starts_with("inotify ")).count();
                }
            }
        }
        used
    }
}

/// Who is told about which directory.
#[derive(Default)]
struct Routes {
    joined: u64,
    sinks: HashMap<u64, EventSink>,
    /// The natively watched directories. Ordered, so that everything below a directory follows
    /// it directly.
    paths: BTreeMap<PathBuf, Route>,
}

#[derive(Default)]
struct Route {
    subscribers: Vec<u64>,
    /// The directory was removed, renamed or replaced since its watch was installed. The native
    /// watcher drops or orphans such a watch; the next subscriber installs it afresh.
    stale: bool,
}

impl Routes {
    fn sink(&self, id: u64) -> Option<&EventSink> {
        self.sinks.get(&id)
    }

    /// Passes on what the native watcher reports, on its thread.
    fn dispatch(&mut self, result: notify::Result<notify::Event>, targets: &mut Vec<u64>) {
        let event = match result {
            Ok(event) => event,
            Err(error) => {
                if error.paths.is_empty() {
                    self.sinks.values().for_each(|sink| sink.failed(&[]));
                }
                for path in &error.paths {
                    if let Some(route) = self.paths.get_mut(path) {
                        route.stale = true;
                        for id in &route.subscribers {
                            if let Some(sink) = self.sinks.get(id) {
                                sink.failed(std::slice::from_ref(path));
                            }
                        }
                    }
                }
                return;
            }
        };
        if event.need_rescan() {
            self.sinks.values().for_each(|sink| sink.event(&event));
            return;
        }
        let Some(rename) = renames(event.kind) else {
            return;
        };
        targets.clear();
        let mut target = |route: &Route| {
            for id in &route.subscribers {
                if !targets.contains(id) {
                    targets.push(*id);
                }
            }
        };
        for path in &event.paths {
            let path = path.as_path();
            if tells_of_entries(event.kind, path, self.paths.contains_key(path)) {
                continue;
            }
            if let Some(route) = path.parent().and_then(|directory| self.paths.get(directory)) {
                target(route);
            }
            if !rename {
                if let Some(route) = self.paths.get(path) {
                    target(route);
                }
                continue;
            }
            // A watched directory came, went or was renamed. Its watch, and the watches of
            // everything below it, belong to whatever was at those paths before.
            let below = self
                .paths
                .range_mut::<Path, _>((Bound::Included(path), Bound::Unbounded));
            for (watched, route) in below.take_while(|(watched, _)| watched.starts_with(path)) {
                route.stale = true;
                if watched == path {
                    target(route);
                    continue;
                }
                for id in &route.subscribers {
                    if let Some(sink) = self.sinks.get(id) {
                        sink.lose(watched);
                    }
                }
            }
        }
        for id in targets.iter() {
            if let Some(sink) = self.sink(*id) {
                sink.event(&event);
            }
        }
    }
}

impl Routes {
    /// The fewest native watches that cover every directory: a recursive one for each root that no
    /// other root contains, and one for each directory outside of them.
    fn trees(&self) -> BTreeMap<PathBuf, RecursiveMode> {
        let roots: HashSet<&Path> = self
            .sinks
            .values()
            .flat_map(|sink| sink.shared.roots.iter().map(|root| root.path.as_path()))
            .collect();
        let mut trees = BTreeMap::new();
        let mut covered: Option<&Path> = None;
        // What is below a directory follows it directly.
        for path in self.paths.keys() {
            if covered.is_some_and(|tree| path.starts_with(tree)) {
                continue;
            }
            let is_root = roots.contains(path.as_path());
            if is_root {
                covered = Some(path);
            }
            let mode = match is_root {
                true => RecursiveMode::Recursive,
                false => RecursiveMode::NonRecursive,
            };
            trees.insert(path.clone(), mode);
        }
        trees
    }
}

impl Hub {
    fn new(recursive: bool) -> Self {
        Self {
            recursive,
            native: Mutex::default(),
            routes: Arc::default(),
        }
    }

    fn join(hub: &Arc<Self>, sink: EventSink) -> HubBackend {
        let mut routes = lock(&hub.routes);
        routes.joined += 1;
        let id = routes.joined;
        routes.sinks.insert(id, sink);
        HubBackend {
            hub: Arc::clone(hub),
            id,
            queued: Vec::new(),
            may_open: true,
        }
    }

    /// How many directories a watcher may watch that watches `own` of them now: half of what the
    /// others leave of the application's share, so that there is always something left for the
    /// next repository. Watchers that all want more end up with equal parts.
    #[cfg(target_os = "linux")]
    fn allowance(&self, own: usize) -> usize {
        let others = lock(&self.routes).paths.len().saturating_sub(own);
        inotify::share().saturating_sub(others) / 2
    }

    #[cfg(not(target_os = "linux"))]
    fn allowance(&self, _own: usize) -> usize {
        WATCH_LIMIT
    }

    /// Fails when the operating system has no watch instance left to give.
    fn open(&self) -> Option<Instance> {
        // The routes, not the hub: the watcher's thread must never be the one to drop the watcher.
        let routes = Arc::clone(&self.routes);
        let mut targets = Vec::new();
        let handler = move |result: notify::Result<notify::Event>| {
            // Nearly all events are reads; they are not worth the lock.
            if matches!(&result, Ok(event) if renames(event.kind).is_none() && !event.need_rescan()) {
                return;
            }
            lock(&routes).dispatch(result, &mut targets);
        };
        let watcher = notify::RecommendedWatcher::new(handler, notify::Config::default()).ok()?;
        Some(Instance {
            watcher,
            trees: BTreeMap::new(),
        })
    }

    /// Changes what the subscriber `id` is told about, and with it what is watched natively.
    /// `may_open` is cleared when no native watcher could be opened, so that a walk asks once.
    fn apply(&self, id: u64, changes: Vec<Queued>, may_open: &mut bool) -> Commit {
        let mut native = lock(&self.native);
        let mut work = Vec::new();
        {
            let mut routes = lock(&self.routes);
            for change in changes {
                match change {
                    // Subscribed before the watch exists, so that its first event has a taker.
                    Queued::Watch(path) => {
                        let route = routes.paths.entry(path.clone()).or_default();
                        let unwatched = route.subscribers.is_empty();
                        if !route.subscribers.contains(&id) {
                            route.subscribers.push(id);
                        }
                        if unwatched {
                            work.push(Native::Install(path));
                        } else if std::mem::take(&mut route.stale) {
                            work.push(Native::Reinstall(path));
                        }
                    }
                    Queued::Unwatch { path, replaced } => {
                        let Some(route) = routes.paths.get_mut(&path) else {
                            continue;
                        };
                        route.subscribers.retain(|subscriber| *subscriber != id);
                        if route.subscribers.is_empty() {
                            routes.paths.remove(&path);
                            work.push(Native::Remove(path));
                        } else if replaced {
                            route.stale = true;
                        }
                    }
                }
            }
        }
        let mut commit = self.carry_out(&mut native, work, may_open);
        if commit.broken {
            self.start_over(&mut native, Some(id));
            return commit;
        }
        self.give_up(&mut commit.failed, id);
        commit
    }

    /// Ends the subscription `id` to the directories that could not be watched, and tells the
    /// others. Keeps those in `failed` that `id` wanted.
    fn give_up(&self, failed: &mut Vec<PathBuf>, id: u64) {
        let mut routes = lock(&self.routes);
        let Routes { sinks, paths, .. } = &mut *routes;
        failed.retain(|path| {
            let Some(route) = paths.get_mut(path) else {
                return true;
            };
            let wanted = route.subscribers.contains(&id);
            route.subscribers.retain(|subscriber| *subscriber != id);
            if route.subscribers.is_empty() {
                paths.remove(path);
                return wanted;
            }
            // The others shared a watch that could not be put back.
            route.stale = true;
            for subscriber in &route.subscribers {
                if let Some(sink) = sinks.get(subscriber) {
                    sink.failed(std::slice::from_ref(path));
                }
            }
            wanted
        });
    }

    /// The native watcher reports nothing any more: closes it and tells every subscriber, except
    /// the one that found out, that all of its watches are gone.
    fn start_over(&self, native: &mut Option<Instance>, except: Option<u64>) {
        // Closed before the routes are locked: closing may wait for the watcher's thread, which
        // may be waiting for the routes.
        *native = None;
        let mut routes = lock(&self.routes);
        let Routes { sinks, paths, .. } = &mut *routes;
        let mut lost: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        for (path, route) in std::mem::take(paths) {
            for subscriber in route.subscribers {
                lost.entry(subscriber).or_default().push(path.clone());
            }
        }
        for (subscriber, paths) in lost {
            if let Some(sink) = sinks.get(&subscriber).filter(|_| Some(subscriber) != except) {
                sink.failed(&paths);
            }
        }
    }

    fn carry_out(&self, native: &mut Option<Instance>, work: Vec<Native>, may_open: &mut bool) -> Commit {
        let mut commit = Commit::default();
        let installs = work.iter().any(|step| !matches!(step, Native::Remove(_)));
        if native.is_none() && installs && *may_open {
            *native = self.open();
            *may_open = native.is_some();
        }
        let Some(instance) = native else {
            let unwatched = |step| match step {
                Native::Install(path) | Native::Reinstall(path) => Some(path),
                Native::Remove(_) => None,
            };
            commit.failed = work.into_iter().filter_map(unwatched).collect();
            return commit;
        };
        if work.is_empty() {
            return commit;
        }
        if self.recursive {
            return self.cover(instance, work);
        }
        let mut paths = instance.watcher.paths_mut();
        for step in work {
            // Removing fails for a directory that no longer exists: the native watcher has
            // dropped that watch already.
            let path = match step {
                Native::Remove(path) => {
                    let _ = paths.remove(&path);
                    continue;
                }
                // Removed first, never watched twice: where every watch has its own handle, the
                // first one would stay open for as long as the watcher lives.
                Native::Reinstall(path) => {
                    let _ = paths.remove(&path);
                    path
                }
                Native::Install(path) => path,
            };
            match paths.add(&path, RecursiveMode::NonRecursive) {
                Ok(()) => commit.installed = true,
                Err(_) => commit.failed.push(path),
            }
        }
        commit.broken = paths.commit().is_err();
        commit
    }

    /// Brings the recursive watches in line with the routes. A watch of a directory that `work`
    /// names is replaced: another directory may be at its path now.
    fn cover(&self, instance: &mut Instance, work: Vec<Native>) -> Commit {
        let mut commit = Commit::default();
        let named: HashSet<PathBuf> = work
            .into_iter()
            .map(|step| match step {
                Native::Install(path) | Native::Reinstall(path) | Native::Remove(path) => path,
            })
            .collect();
        let wanted = lock(&self.routes).trees();
        let Instance { watcher, trees } = instance;
        let is_in_line = |(path, mode): (&PathBuf, _)| trees.get(path) == Some(mode) && !named.contains(path);
        if trees.len() == wanted.len() && wanted.iter().all(is_in_line) {
            // The next line alone would end the event stream of FSEvents.
            return commit;
        }
        let mut paths = watcher.paths_mut();
        // Never watched twice, as in `carry_out`. Where a watch has its own handle, one that is not
        // wanted any more stays until the others are there, so that nothing is missed in between.
        // inotify keeps one watch for a directory, which the first removal takes from both.
        let overlaps = cfg!(windows);
        trees.retain(|path, mode| {
            let stays = match wanted.get(path) {
                Some(wanted) => wanted == mode && !named.contains(path),
                None => overlaps,
            };
            if !stays {
                let _ = paths.remove(path);
            }
            stays
        });
        let mut failed = Vec::new();
        for (path, mode) in &wanted {
            if trees.contains_key(path) {
                continue;
            }
            match paths.add(path, *mode) {
                Ok(()) => {
                    commit.installed = true;
                    trees.insert(path.clone(), *mode);
                }
                Err(_) => failed.push(path),
            }
        }
        trees.retain(|path, _| {
            let stays = wanted.contains_key(path);
            if !stays {
                let _ = paths.remove(path);
            }
            stays
        });
        commit.broken = paths.commit().is_err();
        for tree in failed {
            // Without its watch a root covers nothing below it either.
            let routes = lock(&self.routes);
            let below = routes
                .paths
                .range::<Path, _>((Bound::Included(tree.as_path()), Bound::Unbounded));
            let covered = below.take_while(|(path, _)| match wanted[tree] {
                RecursiveMode::Recursive => path.starts_with(tree),
                RecursiveMode::NonRecursive => *path == tree,
            });
            commit.failed.extend(covered.map(|(path, _)| path.clone()));
        }
        commit
    }

    /// Ends the subscription `id`: removes the watches nobody else wants and lets go of its sink.
    fn leave(&self, id: u64) {
        let mut native = lock(&self.native);
        let (sink, work, unused) = {
            let mut routes = lock(&self.routes);
            let sink = routes.sinks.remove(&id);
            let mut work = Vec::new();
            routes.paths.retain(|path, route| {
                route.subscribers.retain(|subscriber| *subscriber != id);
                if route.subscribers.is_empty() {
                    work.push(Native::Remove(path.clone()));
                }
                !route.subscribers.is_empty()
            });
            (sink, work, routes.sinks.is_empty())
        };
        let removes = !work.is_empty();
        let mut commit = self.carry_out(&mut native, work, &mut false);
        if commit.broken {
            self.start_over(&mut native, None);
        } else {
            self.give_up(&mut commit.failed, id);
        }
        if let Some(instance) = native.as_mut().filter(|_| removes) {
            // Some native watchers take removals without waiting for them. They answer this
            // only after they have carried them out.
            let _ = instance.watcher.configure(notify::Config::default());
        }
        if unused {
            *native = None;
        }
        drop(native);
        // Last: this is what tells `settled` that the watches are gone.
        drop(sink);
    }
}

/// One watcher's share of the hub.
struct HubBackend {
    hub: Arc<Hub>,
    id: u64,
    queued: Vec<Queued>,
    may_open: bool,
}

impl Backend for HubBackend {
    fn watch(&mut self, path: &Path) -> bool {
        let change = Queued::Watch(path.to_owned());
        if self.hub.recursive {
            self.queued.push(change);
            return true;
        }
        self.hub
            .apply(self.id, vec![change], &mut self.may_open)
            .failed
            .is_empty()
    }

    fn unwatch(&mut self, path: &Path, replaced: bool) {
        let change = Queued::Unwatch {
            path: path.to_owned(),
            replaced,
        };
        if self.hub.recursive {
            self.queued.push(change);
        } else {
            self.hub.apply(self.id, vec![change], &mut self.may_open);
        }
    }

    fn commit(&mut self) -> Commit {
        let commit = match self.queued.is_empty() {
            true => Commit::default(),
            false => self
                .hub
                .apply(self.id, std::mem::take(&mut self.queued), &mut self.may_open),
        };
        self.may_open = true;
        commit
    }
}

impl Drop for HubBackend {
    fn drop(&mut self) {
        self.hub.leave(self.id);
    }
}

/// What tells a directory from another one that later takes its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity(u64, u64);

impl Identity {
    #[cfg(unix)]
    fn of(info: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self(info.dev(), info.ino())
    }

    /// The volume and file index are not available without opening the directory; its creation
    /// time changes whenever another directory takes the path.
    #[cfg(windows)]
    fn of(info: &Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self(info.creation_time(), 0)
    }

    #[cfg(not(any(unix, windows)))]
    fn of(_info: &Metadata) -> Self {
        Self(0, 0)
    }
}

/// The watches that exist. Exactly one walk, or nobody, works on it at a time.
#[derive(Default)]
struct Topology {
    /// Opened with the first watch; `None` again when it could not be opened or broke.
    backend: Option<Box<dyn Backend>>,
    /// Directories with an installed watch.
    watchers: HashSet<PathBuf>,
    identities: HashMap<PathBuf, Identity>,
}

impl Topology {
    /// Whether there was a watch to remove.
    fn unwatch(&mut self, path: &Path, replaced: bool) -> bool {
        let watched = self.watchers.remove(path);
        if watched {
            if let Some(backend) = &mut self.backend {
                backend.unwatch(path, replaced);
            }
        }
        watched
    }
}

/// One pass over the roots: decides which directories are wanted and installs their watches.
struct Walk<'a> {
    shared: &'a Arc<Shared>,
    topology: &'a mut Topology,
    /// How many directories may be wanted.
    limit: usize,
    /// Part of the tree is not watched.
    degraded: bool,
    wanted: HashSet<PathBuf>,
    filters: HashMap<PathBuf, Filter>,
    /// Directories whose watch this pass removed because it no longer served them.
    dropped: Vec<PathBuf>,
    entries: usize,
    /// No backend could be opened during this pass. Asking again for every directory would only
    /// repeat the failure; the next walk asks again.
    backend_unavailable: bool,
}

impl Walk<'_> {
    fn install(&mut self, path: &Path) -> bool {
        if self.topology.backend.is_none() {
            if self.backend_unavailable {
                return false;
            }
            self.topology.backend = (self.shared.open_backend)(self.shared.sink());
            self.backend_unavailable = self.topology.backend.is_none();
        }
        self.topology
            .backend
            .as_mut()
            .is_some_and(|backend| backend.watch(path))
    }

    /// Wants `path` watched: for the entry `child` only, or for everything when `None`. Watching
    /// everything wins over any number of named entries.
    fn add(&mut self, path: &Path, child: Option<&OsStr>) {
        if self.shared.is_closed() {
            return;
        }
        let shared = self.shared;
        let filter = self.filters.entry(path.to_owned()).or_insert_with(|| Filter {
            names: Some(HashSet::new()),
            git: shared
                .roots
                .iter()
                .any(|root| root.kind == WatchRootKind::Git && path.starts_with(&root.path)),
        });
        match child {
            None => filter.names = None,
            Some(child) => {
                if let Some(names) = &mut filter.names {
                    names.insert(child.to_owned());
                }
            }
        }
        // The filter applies from now on, not only once the walk is complete: a watch installed
        // below starts reporting at once.
        lock(&shared.filters).insert(path.to_owned(), filter.clone());
        if self.wanted.contains(path) {
            return;
        }
        if self.wanted.len() >= self.limit {
            self.degraded = true;
            return;
        }
        self.wanted.insert(path.to_owned());
        if self.topology.watchers.contains(path) {
            return;
        }
        if self.install(path) {
            self.topology.watchers.insert(path.to_owned());
        } else {
            self.degraded = true;
        }
    }

    /// Watches the directories of a root, the nearest ones first.
    fn visit(&mut self, root: &Path, kind: WatchRootKind) {
        let mut pending = VecDeque::from([(root.to_owned(), 0)]);
        while let Some((path, depth)) = pending.pop_front() {
            if self.shared.is_closed()
                || self.wanted.len() >= self.limit
                || self.entries >= MAXIMUM_ENTRIES
                || depth > MAXIMUM_DEPTH
            {
                self.degraded = true;
                return;
            }
            // A directory that has vanished or cannot be read is a gap in the coverage.
            if self.visit_directory(&path, kind, depth, &mut pending).is_err() {
                self.degraded = true;
            }
        }
    }

    /// Watches one directory and adds those in it to the ones still to visit.
    fn visit_directory(
        &mut self,
        path: &Path,
        kind: WatchRootKind,
        depth: usize,
        pending: &mut VecDeque<(PathBuf, usize)>,
    ) -> std::io::Result<()> {
        // Not followed: a symbolic link is not a directory here, whatever it points at.
        let info = std::fs::symlink_metadata(path)?;
        if !info.is_dir() || self.shared.is_closed() {
            return Ok(());
        }
        let identity = Identity::of(&info);
        if self
            .topology
            .identities
            .get(path)
            .is_some_and(|known| *known != identity)
        {
            // Another directory has taken this path. The old watch follows the old directory,
            // wherever it went.
            if self.topology.unwatch(path, true) {
                self.dropped.push(path.to_owned());
            }
        }
        self.topology.identities.insert(path.to_owned(), identity);
        if kind == WatchRootKind::Source {
            let marker = std::fs::symlink_metadata(path.join(".git")).ok();
            let bare = std::fs::symlink_metadata(path.join("objects")).ok();
            if marker.is_some() || bare.is_some_and(|objects| objects.is_dir()) {
                let name = if marker.is_some() { ".git" } else { "HEAD" };
                self.add(path, Some(OsStr::new(name)));
                return Ok(());
            }
        }
        self.add(path, None);
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            self.entries += 1;
            if self.shared.is_closed() || self.entries >= MAXIMUM_ENTRIES {
                self.degraded = true;
                break;
            }
            let file_type = entry.file_type()?;
            let name = entry.file_name();
            if !file_type.is_dir() || name == ".git" || (kind == WatchRootKind::Git && name == "objects") {
                continue;
            }
            if self.wanted.len() + pending.len() >= self.limit {
                self.degraded = true;
                break;
            }
            pending.push_back((entry.path(), depth + 1));
        }
        Ok(())
    }
}

/// Brings the watches in line with the directories that exist now. Runs on the blocking pool.
fn reconcile(shared: &Arc<Shared>) {
    if shared.is_closed() {
        return;
    }
    let Some(mut topology) = lock(&shared.topology).take() else {
        return;
    };
    let previous_degraded = shared.degraded.load(Ordering::SeqCst);
    shared.failing.store(false, Ordering::SeqCst);
    let previous_count = topology.watchers.len();

    let lost = std::mem::take(&mut *lock(&shared.lost));
    let mut dropped = Vec::new();
    if !lost.is_empty() {
        let below = |watched: &&PathBuf| watched.ancestors().any(|path| lost.contains(path));
        dropped = topology.watchers.iter().filter(below).cloned().collect();
        for path in &dropped {
            topology.unwatch(path, false);
        }
    }

    let mut walk = Walk {
        shared,
        limit: (shared.limit)(previous_count),
        degraded: false,
        topology: &mut topology,
        wanted: HashSet::new(),
        filters: HashMap::new(),
        dropped,
        entries: 0,
        backend_unavailable: false,
    };
    for root in &shared.roots {
        // The parent tells when the root itself appears, disappears or is replaced. A filesystem
        // root has none.
        if let (Some(parent), Some(name)) = (root.path.parent(), root.path.file_name()) {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            walk.add(parent, Some(name));
        }
        walk.visit(&root.path, root.kind);
    }
    let Walk {
        wanted,
        filters,
        dropped,
        mut degraded,
        ..
    } = walk;

    *lock(&shared.filters) = filters;
    let closed = shared.is_closed();
    let unwanted: Vec<PathBuf> = topology
        .watchers
        .iter()
        .filter(|path| closed || !wanted.contains(*path))
        .cloned()
        .collect();
    for path in unwanted {
        topology.unwatch(&path, false);
    }
    topology.identities.retain(|path, _| wanted.contains(path));

    if let Some(backend) = &mut topology.backend {
        let commit = backend.commit();
        if commit.broken {
            topology.backend = None;
            topology.watchers.clear();
            degraded = true;
        } else {
            for path in &commit.failed {
                topology.watchers.remove(path);
                degraded = true;
            }
            if commit.installed {
                // Entries created between a directory's listing and its watch were seen by
                // neither; one more pass finds them.
                shared.reconcile_again.store(true, Ordering::SeqCst);
            }
        }
    }

    // Only now: until the walk is complete, what the last one found holds.
    shared.degraded.store(degraded, Ordering::SeqCst);
    if shared.failing.load(Ordering::SeqCst) {
        shared.degraded.store(true, Ordering::SeqCst);
    }

    // Publish known coverage changes even if the operating system delivers no native event.
    // Also cover changes made while watches were being installed on newly created
    // subdirectories, and while a watch was being moved to the directory now at its path.
    if shared.degraded.load(Ordering::SeqCst) != previous_degraded
        || (previous_count > 0 && topology.watchers.len() != previous_count)
        || dropped.iter().any(|path| topology.watchers.contains(path))
    {
        shared.notify(false);
    }

    let mut slot = lock(&shared.topology);
    if shared.is_closed() {
        drop(slot);
        drop(topology);
    } else {
        *slot = Some(topology);
    }
}
