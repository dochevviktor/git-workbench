//! Coalesces simultaneous identical reads, without retaining stale completed results or sharing
//! writes.
//!
//! Many parts of the interface ask the same question at the same moment (which branches exist,
//! what `HEAD` is). One Git process answers all of them. Nothing is cached: once a read has
//! finished, the next identical request runs Git again, and a write makes every read that began
//! before it ineligible for sharing. A result never crosses the trust boundary either: a request
//! made inside an authorized scope and one made outside it run Git separately.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use tokio::sync::{watch, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use super::auth::AuthPolicy;
use super::repository_runner::authorized_runners;
use super::runner::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::error::{Error, GitError, Result};

/// How many reads run at once unless the owner chooses otherwise.
const DEFAULT_CONCURRENCY: usize = 6;

const READ_COMMANDS: [&str; 16] = [
    "rev-parse",
    "for-each-ref",
    "status",
    "diff",
    "diff-tree",
    "diff-index",
    "ls-tree",
    "cat-file",
    "log",
    "show-ref",
    "blame",
    "rev-list",
    "ls-files",
    "check-attr",
    "merge-base",
    "check-ref-format",
];

/// Whether the command only inspects the repository. Everything else counts as a write.
fn is_read(args: &[String]) -> bool {
    let command = args
        .get(git_command_index(args))
        .map(String::as_str)
        .unwrap_or_default();
    let at = |index: usize| args.get(index).map(String::as_str);
    READ_COMMANDS.contains(&command)
        || (at(0) == Some("symbolic-ref")
            && args.len() > 1
            && at(args.len() - 1) == Some("HEAD")
            && args[1..args.len() - 1]
                .iter()
                .all(|argument| argument == "--quiet" || argument == "--short"))
        || (at(0) == Some("remote") && (args.len() == 1 || at(1) == Some("get-url")))
        || (matches!(at(0), Some("worktree" | "stash")) && at(1) == Some("list"))
        || (at(0) == Some("config")
            && args
                .iter()
                .any(|argument| ["--get", "--get-regexp", "--get-all"].contains(&argument.as_str())))
}

/// What makes two reads the same read: the write epoch, the trust gates that are open for the
/// request, the command and every option that can change its result.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ReadKey {
    epoch: u64,
    /// The trust gate below decides by the scope of the task that runs Git whether a command is
    /// restricted or refused. Requests in different scopes would get different answers, so they
    /// never share one.
    scope: Arc<[u64]>,
    args: Vec<String>,
    cwd: PathBuf,
    timeout_ms: Option<u64>,
    max_output_bytes: Option<usize>,
    env: Vec<(String, OsString)>,
    index_file: Option<PathBuf>,
    prompting: bool,
    discard_stdout: bool,
}

impl ReadKey {
    /// The key of a read requested by the current task.
    fn new(epoch: u64, args: &[String], options: &RunOptions) -> Self {
        Self {
            epoch,
            scope: authorized_runners(),
            args: args.to_vec(),
            cwd: options.cwd.clone(),
            timeout_ms: options.timeout_ms,
            max_output_bytes: options.max_output_bytes,
            env: options.env.clone(),
            index_file: options.index_file.clone(),
            prompting: options.authentication == AuthPolicy::Prompt,
            discard_stdout: options.discard_stdout,
        }
    }
}

/// The result of a read as the requests that joined it receive it.
type Shared = std::result::Result<CommandResult, Arc<Error>>;

/// A copy of a failure for another request of the same read.
fn duplicate(error: &Error) -> Error {
    match error {
        Error::Expected(expected) => Error::Expected(expected.clone()),
        Error::Git(git) => Error::Git(git.clone()),
        Error::Io(io) => Error::Io(std::io::Error::new(io.kind(), io.to_string())),
        other => Error::Internal(other.to_string()),
    }
}

struct Pending {
    id: u64,
    outcome: watch::Receiver<Option<Shared>>,
}

#[derive(Default)]
struct State {
    /// Advances at every write and invalidation. Reads of different epochs are never shared.
    epoch: u64,
    sequence: u64,
    pending: HashMap<ReadKey, Pending>,
    /// Requests that have started and not yet finished.
    tasks: BTreeSet<u64>,
}

/// Runs Git through another runner: identical concurrent reads share one process, at most a
/// fixed number of reads run at once, and writes pass straight through.
pub struct ReadCoordinator {
    runner: Arc<dyn GitRun>,
    slots: Semaphore,
    lifetime: CancellationToken,
    state: Mutex<State>,
    finished: Notify,
}

/// One request between its start and its end, however it ends.
struct Task<'a> {
    coordinator: &'a ReadCoordinator,
    id: u64,
}

impl Drop for Task<'_> {
    fn drop(&mut self) {
        self.coordinator.state().tasks.remove(&self.id);
        self.coordinator.finished.notify_waiters();
    }
}

/// Advances the epoch when a write ends, including when it is abandoned.
struct WriteEnd<'a>(&'a ReadCoordinator);

impl Drop for WriteEnd<'_> {
    fn drop(&mut self) {
        self.0.invalidate();
    }
}

/// The request that runs Git for a shared read.
struct Lead<'a> {
    coordinator: &'a ReadCoordinator,
    key: ReadKey,
    id: u64,
    outcome: watch::Sender<Option<Shared>>,
}

impl Lead<'_> {
    /// Stops offering this read to new requests.
    fn retire(&self) {
        let mut state = self.coordinator.state();
        if state
            .pending
            .get(&self.key)
            .is_some_and(|pending| pending.id == self.id)
        {
            state.pending.remove(&self.key);
        }
    }

    fn publish(self, result: &Result<CommandResult>) {
        self.retire();
        if self.outcome.receiver_count() > 0 {
            let shared = match result {
                Ok(output) => Ok(output.clone()),
                Err(error) => Err(Arc::new(duplicate(error))),
            };
            let _ = self.outcome.send(Some(shared));
        }
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        // An abandoned read must not keep later requests waiting for a result that never comes.
        self.retire();
    }
}

enum Role<'a> {
    Leader(Lead<'a>),
    Follower(watch::Receiver<Option<Shared>>),
}

/// Waits for the leading request's result. `None` means it was abandoned before it finished.
async fn follow(mut outcome: watch::Receiver<Option<Shared>>) -> Option<Shared> {
    loop {
        let published = outcome.borrow_and_update().clone();
        if published.is_some() {
            return published;
        }
        if outcome.changed().await.is_err() {
            return outcome.borrow().clone();
        }
    }
}

fn is_cancelled(token: &Option<CancellationToken>) -> bool {
    token.as_ref().is_some_and(CancellationToken::is_cancelled)
}

async fn cancelled(token: &Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

impl ReadCoordinator {
    pub fn new(runner: Arc<dyn GitRun>) -> Self {
        Self::with_concurrency(runner, DEFAULT_CONCURRENCY)
    }

    /// `concurrency` is the number of reads that may run at the same time.
    pub fn with_concurrency(runner: Arc<dyn GitRun>, concurrency: usize) -> Self {
        Self {
            runner,
            slots: Semaphore::new(concurrency),
            lifetime: CancellationToken::new(),
            state: Mutex::new(State::default()),
            finished: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Declares that the repository changed: reads that are running now are not shared with
    /// requests made from here on.
    pub fn invalidate(&self) {
        self.state().epoch += 1;
    }

    /// Cancels everything that is running or queued and refuses every later request.
    pub fn dispose(&self) {
        self.lifetime.cancel();
        self.state().pending.clear();
    }

    /// Completes once every request that was in progress at the time of the call has ended.
    pub async fn settled(&self) {
        let Some(last) = self.state().tasks.last().copied() else {
            return;
        };
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            // Register before looking, so an end between the look and the wait is not missed.
            finished.as_mut().enable();
            if self.state().tasks.range(..=last).next().is_none() {
                return;
            }
            finished.await;
        }
    }

    fn begin(&self) -> Task<'_> {
        let mut state = self.state();
        state.sequence += 1;
        let id = state.sequence;
        state.tasks.insert(id);
        Task { coordinator: self, id }
    }

    /// Joins the identical read that is already running, or becomes the one that runs it.
    fn join(&self, args: &[String], options: &RunOptions) -> Role<'_> {
        let mut state = self.state();
        let key = ReadKey::new(state.epoch, args, options);
        if let Some(pending) = state.pending.get(&key) {
            return Role::Follower(pending.outcome.clone());
        }
        state.sequence += 1;
        let id = state.sequence;
        let (outcome, subscription) = watch::channel(None);
        state.pending.insert(
            key.clone(),
            Pending {
                id,
                outcome: subscription,
            },
        );
        Role::Leader(Lead {
            coordinator: self,
            key,
            id,
            outcome,
        })
    }

    async fn schedule(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        loop {
            if self.lifetime.is_cancelled() || is_cancelled(&options.cancel) {
                return Err(GitError::Cancelled.into());
            }
            if !is_read(args) {
                self.invalidate();
                let _end = WriteEnd(self);
                return self.forward(args, options).await;
            }
            // A read with its own input, cancellation or progress listener belongs to one caller.
            if options.stdin.is_some() || options.cancel.is_some() || options.on_stderr.is_some() {
                return self.execute(args, options).await;
            }
            match self.join(args, &options) {
                Role::Leader(lead) => {
                    let result = self.execute(args, options).await;
                    lead.publish(&result);
                    return result;
                }
                Role::Follower(outcome) => {
                    let shared = tokio::select! {
                        biased;
                        () = self.lifetime.cancelled() => return Err(GitError::Cancelled.into()),
                        shared = follow(outcome) => shared,
                    };
                    match shared {
                        Some(shared) => return shared.map_err(|error| duplicate(&error)),
                        // The request that was running Git was abandoned. Start over, possibly
                        // as the one that runs it.
                        None => continue,
                    }
                }
            }
        }
    }

    /// Runs a read once one of the bounded slots is free.
    async fn execute(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let _slot = tokio::select! {
            biased;
            () = self.lifetime.cancelled() => return Err(GitError::Cancelled.into()),
            () = cancelled(&options.cancel) => return Err(GitError::Cancelled.into()),
            slot = self.slots.acquire() => slot.map_err(|_| Error::internal("The read queue is closed."))?,
        };
        if self.lifetime.is_cancelled() || is_cancelled(&options.cancel) {
            return Err(GitError::Cancelled.into());
        }
        self.forward(args, options).await
    }

    /// Runs the command with a cancellation that follows both the caller and this coordinator.
    async fn forward(&self, args: &[String], mut options: RunOptions) -> Result<CommandResult> {
        let caller = options.cancel.take();
        let either = self.lifetime.child_token();
        options.cancel = Some(either.clone());
        let run = self.runner.run(args, options);
        let Some(caller) = caller else {
            return run.await;
        };
        tokio::pin!(run);
        tokio::select! {
            biased;
            () = caller.cancelled() => {
                either.cancel();
                run.await
            }
            result = &mut run => result,
        }
    }
}

#[async_trait]
impl GitRun for ReadCoordinator {
    fn executable(&self) -> String {
        self.runner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.runner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let _task = self.begin();
        self.schedule(args, options).await
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::task::JoinHandle;

    use super::*;
    use crate::error::{ErrorCode, GitCommandError};
    use crate::git::repository_runner::RepositoryGitRunner;
    use crate::git::trust_store::RepositoryTrustStore;
    use crate::git_args;
    use crate::testing::temporary_directory;

    /// A runner whose behaviour is a closure, like the object literals the cases were written with.
    struct FakeRunner<F>(F);

    #[async_trait]
    impl<F, Fut> GitRun for FakeRunner<F>
    where
        F: Fn(Vec<String>, RunOptions) -> Fut + Send + Sync,
        Fut: Future<Output = Result<CommandResult>> + Send,
    {
        fn executable(&self) -> String {
            "git".to_owned()
        }

        async fn version(&self) -> Result<GitVersion> {
            Ok(GitVersion {
                executable: "git".to_owned(),
                version: "2.55.0".to_owned(),
            })
        }

        async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
            (self.0)(args.to_vec(), options).await
        }
    }

    fn output(text: &str) -> CommandResult {
        CommandResult {
            stdout: text.as_bytes().to_vec(),
            stderr: String::new(),
            exit_code: 0,
        }
    }

    fn fixture() -> RunOptions {
        RunOptions::new(std::env::temp_dir())
    }

    #[tokio::test]
    async fn bounds_signalled_reads_removes_queued_cancellations_and_drains_shutdown() {
        let gate = Arc::new(Semaphore::new(0));
        let entered = Arc::new(Notify::new());
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let reads = Arc::new(ReadCoordinator::with_concurrency(
            Arc::new(FakeRunner({
                let (gate, entered, seen) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&seen));
                move |args: Vec<String>, options: RunOptions| {
                    let (gate, entered, seen) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&seen));
                    async move {
                        seen.lock().unwrap().push(args[1].clone());
                        if args[1] == "first" {
                            entered.notify_one();
                            gate.acquire().await.unwrap().forget();
                        }
                        if is_cancelled(&options.cancel) {
                            return Err(GitError::Cancelled.into());
                        }
                        Ok(output(""))
                    }
                }
            })),
            1,
        ));
        let signalled = |cwd: &str, token: &CancellationToken| RunOptions::new(cwd).cancel(Some(token.clone()));

        let a = tokio::spawn({
            let reads = Arc::clone(&reads);
            let options = signalled("/fixture", &CancellationToken::new());
            async move { reads.run(&git_args!["log", "first"], options).await }
        });
        entered.notified().await;
        let controller = CancellationToken::new();
        let b = tokio::spawn({
            let reads = Arc::clone(&reads);
            let options = signalled("/fixture", &controller);
            async move { reads.run(&git_args!["log", "cancelled"], options).await }
        });
        // Let the second read reach the queue before it is cancelled there.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!b.is_finished());
        controller.cancel();
        assert!(b.await.unwrap().unwrap_err().is_cancelled());
        assert_eq!(*seen.lock().unwrap(), ["first"]);
        gate.add_permits(1);
        a.await.unwrap().unwrap();
        reads
            .run(
                &git_args!["log", "next"],
                signalled("/other", &CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["first", "next"]);
        reads.dispose();
        reads.settled().await;
        let refused = reads
            .run(&git_args!["log"], RunOptions::new("/fixture"))
            .await
            .unwrap_err();
        assert!(refused.is_cancelled());
    }

    #[tokio::test]
    async fn coalesces_reads_but_never_coalesces_writes_that_happen_to_name_a_branch_status() {
        let reads = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let coordinator = ReadCoordinator::new(Arc::new(FakeRunner({
            let (reads, writes) = (Arc::clone(&reads), Arc::clone(&writes));
            move |args: Vec<String>, _options: RunOptions| {
                let counter = if args[0] == "for-each-ref" { &reads } else { &writes };
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    // Stay pending for a moment, as a process would.
                    tokio::task::yield_now().await;
                    Ok(output(""))
                }
            }
        })));
        let args = git_args!["for-each-ref"];
        for result in futures::future::join_all((0..10).map(|_| coordinator.run(&args, fixture()))).await {
            result.unwrap();
        }
        let args = git_args!["branch", "status"];
        for result in futures::future::join_all((0..2).map(|_| coordinator.run(&args, fixture()))).await {
            result.unwrap();
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        // Nothing is retained: the same read asked again runs again.
        coordinator.run(&git_args!["for-each-ref"], fixture()).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn never_shares_a_pre_mutation_read_with_mutation_time_revalidation() {
        let gate = Arc::new(Semaphore::new(0));
        let entered = Arc::new(Notify::new());
        let reads = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(ReadCoordinator::new(Arc::new(FakeRunner({
            let (gate, entered, reads) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&reads));
            move |args: Vec<String>, _options: RunOptions| {
                let (gate, entered, reads) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&reads));
                async move {
                    let mut stdout = "";
                    if args[0] == "for-each-ref" {
                        let count = reads.fetch_add(1, Ordering::SeqCst) + 1;
                        stdout = if count == 1 { "old" } else { "new" };
                        if count == 1 {
                            entered.notify_one();
                            gate.acquire().await.unwrap().forget();
                        }
                    }
                    Ok(output(stdout))
                }
            }
        }))));
        let stale = tokio::spawn({
            let coordinator = Arc::clone(&coordinator);
            async move { coordinator.run(&git_args!["for-each-ref"], fixture()).await }
        });
        entered.notified().await;
        coordinator.run(&git_args!["branch", "new"], fixture()).await.unwrap();
        let fresh = coordinator.run(&git_args!["for-each-ref"], fixture()).await.unwrap();
        assert_eq!(fresh.text(), "new");
        gate.add_permits(1);
        assert_eq!(stale.await.unwrap().unwrap().text(), "old");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reads_on_either_side_of_a_running_write_are_never_shared() {
        let gates: Arc<Vec<Semaphore>> = Arc::new((0..4).map(|_| Semaphore::new(0)).collect());
        let runs = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(ReadCoordinator::new(Arc::new(FakeRunner({
            let (gates, runs) = (Arc::clone(&gates), Arc::clone(&runs));
            move |_args: Vec<String>, _options: RunOptions| {
                let (gates, runs) = (Arc::clone(&gates), Arc::clone(&runs));
                async move {
                    let run = runs.fetch_add(1, Ordering::SeqCst);
                    gates[run].acquire().await.unwrap().forget();
                    Ok(output(&run.to_string()))
                }
            }
        }))));
        let request = |args: Vec<String>| {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move { coordinator.run(&args, fixture()).await })
        };
        let started = |count: usize| {
            let runs = Arc::clone(&runs);
            async move {
                for _ in 0..1000 {
                    if runs.load(Ordering::SeqCst) == count {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                // Anything that was going to start has had its chance by now.
                for _ in 0..10 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(runs.load(Ordering::SeqCst), count);
            }
        };
        let before = request(git_args!["for-each-ref"]);
        started(1).await;
        let write = request(git_args!["branch", "new"]);
        started(2).await;
        // The write has begun: what was read before it may already be out of date.
        let during = request(git_args!["for-each-ref"]);
        started(3).await;
        gates[1].add_permits(1);
        write.await.unwrap().unwrap();
        // The write has ended: what was read while it ran may be out of date as well.
        let after = request(git_args!["for-each-ref"]);
        started(4).await;
        // Two requests on the same side of every write still share one run.
        let joined = request(git_args!["for-each-ref"]);
        started(4).await;
        for gate in gates.iter() {
            gate.add_permits(1);
        }
        assert_eq!(before.await.unwrap().unwrap().text(), "0");
        assert_eq!(during.await.unwrap().unwrap().text(), "2");
        assert_eq!(after.await.unwrap().unwrap().text(), "3");
        assert_eq!(joined.await.unwrap().unwrap().text(), "3");
    }

    /// A coordinator over a trust gate over a runner that waits to be released and then tells
    /// whether the command it was given was the restricted form.
    struct Boundary {
        _root: tempfile::TempDir,
        /// A directory of a repository that is not trusted.
        work: PathBuf,
        /// The common directory of another repository, which is trusted.
        trusted: PathBuf,
        gate: Arc<RepositoryGitRunner>,
        coordinator: Arc<ReadCoordinator>,
        runs: Arc<AtomicUsize>,
        release: Arc<Semaphore>,
    }

    async fn boundary() -> Boundary {
        let root = temporary_directory("git-workbench-boundary-");
        let work = root.path().join("untrusted");
        let trusted = root.path().join("trusted").join(".git");
        std::fs::create_dir_all(work.join(".git")).unwrap();
        std::fs::create_dir_all(&trusted).unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let runner = Arc::new(FakeRunner({
            let (runs, release) = (Arc::clone(&runs), Arc::clone(&release));
            move |args: Vec<String>, _options: RunOptions| {
                let (runs, release) = (Arc::clone(&runs), Arc::clone(&release));
                async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    release.acquire().await.unwrap().forget();
                    let restricted = args.iter().any(|argument| argument == "core.hooksPath=/dev/null");
                    Ok(output(if restricted { "restricted" } else { "unrestricted" }))
                }
            }
        }));
        let trust = Arc::new(RepositoryTrustStore::new(root.path().join("trust")));
        trust.set(&trusted, true).await.unwrap();
        let gate = Arc::new(RepositoryGitRunner::new(runner, trust));
        gate.register(work.join(".git"), [work.clone()]);
        let coordinator = Arc::new(ReadCoordinator::new(Arc::clone(&gate) as Arc<dyn GitRun>));
        Boundary {
            _root: root,
            work,
            trusted,
            gate,
            coordinator,
            runs,
            release,
        }
    }

    impl Boundary {
        /// A request in the untrusted repository from outside any scope.
        fn outside(&self, args: Vec<String>) -> JoinHandle<Result<CommandResult>> {
            let (coordinator, work) = (Arc::clone(&self.coordinator), self.work.clone());
            tokio::spawn(async move { coordinator.run(&args, RunOptions::new(work)).await })
        }

        /// The same request made by an application action.
        fn action(&self, args: Vec<String>) -> JoinHandle<Result<CommandResult>> {
            let (gate, coordinator, work) = (Arc::clone(&self.gate), Arc::clone(&self.coordinator), self.work.clone());
            tokio::spawn(async move {
                gate.application_action(|| async { coordinator.run(&args, RunOptions::new(&work)).await })
                    .await
            })
        }

        /// The same request made by work that is authorized for the trusted repository.
        fn authorized(&self, args: Vec<String>) -> JoinHandle<Result<CommandResult>> {
            let (gate, coordinator, work, trusted) = (
                Arc::clone(&self.gate),
                Arc::clone(&self.coordinator),
                self.work.clone(),
                self.trusted.clone(),
            );
            tokio::spawn(async move {
                gate.authorized(&trusted, || async {
                    coordinator.run(&args, RunOptions::new(&work)).await
                })
                .await
            })
        }

        /// Waits until `requests` requests are in progress and `runs` commands have reached the
        /// runner. A request has joined or begun its own read by the time it counts as in progress.
        async fn reached(&self, requests: usize, runs: usize) {
            let mut seen = (0, 0);
            for _ in 0..5000 {
                let in_progress = self.coordinator.state().tasks.len();
                seen = (in_progress, self.runs.load(Ordering::SeqCst));
                if seen == (requests, runs) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            panic!("expected {requests} requests and {runs} runs, found {seen:?}");
        }
    }

    #[tokio::test]
    async fn identical_reads_are_shared_only_between_requests_in_the_same_authorization_scope() {
        let boundary = boundary().await;
        let args = git_args!["rev-parse", "HEAD"];
        let outside = boundary.outside(args.clone());
        boundary.reached(1, 1).await;
        // Inside a scope the command runs unrestricted, so it cannot be the read that is running.
        let action = boundary.action(args.clone());
        boundary.reached(2, 2).await;
        // Requests with the same gates open still share: each of these joins a running read.
        let later = boundary.outside(args.clone());
        let authorized = boundary.authorized(args.clone());
        boundary.reached(4, 2).await;
        boundary.release.add_permits(8);
        for request in [outside, later] {
            assert_eq!(request.await.unwrap().unwrap().text(), "restricted");
        }
        for request in [action, authorized] {
            assert_eq!(request.await.unwrap().unwrap().text(), "unrestricted");
        }
        assert_eq!(boundary.runs.load(Ordering::SeqCst), 2);
        boundary.coordinator.settled().await;
    }

    #[tokio::test]
    async fn a_request_outside_a_scope_never_receives_what_was_read_inside_one() {
        let boundary = boundary().await;
        // Working changes may be inspected only with the gate open.
        let status = git_args!["status", "--porcelain=v2"];
        let inside = boundary.action(status.clone());
        boundary.reached(1, 1).await;
        let refused = tokio::time::timeout(Duration::from_secs(5), boundary.outside(status))
            .await
            .expect("an answer of its own while the other read is still running")
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.as_expected().unwrap().code, ErrorCode::RepositoryUntrusted);
        assert_eq!(boundary.runs.load(Ordering::SeqCst), 1);

        // A read that is allowed outside runs in its restricted form instead of sharing.
        let head = git_args!["rev-parse", "HEAD"];
        let authorized = boundary.authorized(head.clone());
        boundary.reached(2, 2).await;
        let outside = boundary.outside(head);
        boundary.reached(3, 3).await;
        boundary.release.add_permits(8);
        assert_eq!(inside.await.unwrap().unwrap().text(), "unrestricted");
        assert_eq!(authorized.await.unwrap().unwrap().text(), "unrestricted");
        assert_eq!(outside.await.unwrap().unwrap().text(), "restricted");
        assert_eq!(boundary.runs.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn only_inspecting_commands_are_reads() {
        for read in [
            git_args!["rev-parse", "HEAD"],
            git_args!["-c", "core.quotePath=false", "status", "--porcelain=v2"],
            git_args!["--no-optional-locks", "diff", "--stat"],
            git_args!["cat-file", "-p", "HEAD"],
            git_args!["symbolic-ref", "HEAD"],
            git_args!["symbolic-ref", "--quiet", "--short", "HEAD"],
            git_args!["remote"],
            git_args!["remote", "get-url", "origin"],
            git_args!["worktree", "list", "--porcelain"],
            git_args!["stash", "list", "-z", "--format=%H"],
            git_args!["config", "--get", "user.name"],
            git_args!["config", "--local", "--get-regexp", "^remote\\."],
            git_args!["config", "--get-all", "remote.origin.fetch"],
        ] {
            assert!(is_read(&read), "{read:?}");
        }
        for write in [
            git_args![],
            git_args!["branch", "status"],
            git_args!["commit", "-m", "log"],
            git_args!["symbolic-ref"],
            git_args!["symbolic-ref", "HEAD", "refs/heads/main"],
            git_args!["symbolic-ref", "--delete", "HEAD"],
            git_args!["-c", "a=b", "symbolic-ref", "HEAD"],
            git_args!["remote", "add", "origin", "url"],
            git_args!["remote", "-v"],
            git_args!["worktree", "add", "path"],
            git_args!["config", "user.name", "Name"],
            git_args!["config", "--list"],
            git_args!["stash"],
            git_args!["stash", "drop", "stash@{0}"],
            git_args!["fetch", "origin"],
        ] {
            assert!(!is_read(&write), "{write:?}");
        }
    }

    #[tokio::test]
    async fn reads_that_differ_in_any_option_or_have_their_own_listener_run_separately() {
        let runs = Arc::new(AtomicUsize::new(0));
        let coordinator = ReadCoordinator::new(Arc::new(FakeRunner({
            let runs = Arc::clone(&runs);
            move |_args: Vec<String>, _options: RunOptions| {
                runs.fetch_add(1, Ordering::SeqCst);
                async move {
                    tokio::task::yield_now().await;
                    Ok(output(""))
                }
            }
        })));
        let args = git_args!["status"];
        let variants = vec![
            fixture(),
            fixture(),
            fixture().timeout_ms(1_000),
            fixture().max_output_bytes(64),
            fixture().env("GIT_INDEX_VERSION", "4"),
            fixture().index_file("/fixture/index"),
            fixture().authentication(AuthPolicy::Prompt),
            fixture().discard_stdout(),
            RunOptions::new("/elsewhere"),
            fixture().stdin(""),
            fixture().stdin(""),
            fixture().cancel(Some(CancellationToken::new())),
            fixture().cancel(Some(CancellationToken::new())),
            fixture().on_stderr(Arc::new(|_: &str| {})),
            fixture().on_stderr(Arc::new(|_: &str| {})),
        ];
        let count = variants.len();
        let pending = variants.into_iter().map(|options| coordinator.run(&args, options));
        for result in futures::future::join_all(pending).await {
            result.unwrap();
        }
        // Only the two plain requests shared a run.
        assert_eq!(runs.load(Ordering::SeqCst), count - 1);
        let other = git_args!["status", "--short"];
        let (first, second) = tokio::join!(coordinator.run(&args, fixture()), coordinator.run(&other, fixture()));
        first.unwrap();
        second.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), count + 1);
    }

    #[tokio::test]
    async fn every_request_of_a_shared_read_receives_its_failure() {
        let runs = Arc::new(AtomicUsize::new(0));
        let coordinator = ReadCoordinator::new(Arc::new(FakeRunner({
            let runs = Arc::clone(&runs);
            move |args: Vec<String>, _options: RunOptions| {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                async move {
                    tokio::task::yield_now().await;
                    if run == 0 {
                        Err(GitError::Command(Box::new(GitCommandError {
                            args,
                            exit_code: Some(128),
                            signal: None,
                            stdout: Vec::new(),
                            stderr: "fatal: bad revision".to_owned(),
                        }))
                        .into())
                    } else {
                        Err(Error::expected(ErrorCode::RepositoryUntrusted, "Not trusted."))
                    }
                }
            }
        })));
        let args = git_args!["rev-parse", "missing"];
        let results = futures::future::join_all((0..3).map(|_| coordinator.run(&args, fixture()))).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        for result in results {
            let error = result.unwrap_err();
            let command = error.git_command().expect("the command failure");
            assert_eq!(command.exit_code, Some(128));
            assert_eq!(command.stderr, "fatal: bad revision");
            assert_eq!(command.args, args);
        }
        let results = futures::future::join_all((0..2).map(|_| coordinator.run(&args, fixture()))).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        for result in results {
            assert_eq!(
                result.unwrap_err().as_expected().unwrap().code,
                ErrorCode::RepositoryUntrusted
            );
        }
    }

    #[tokio::test]
    async fn a_joined_request_takes_over_when_the_running_one_is_abandoned() {
        let gate = Arc::new(Semaphore::new(0));
        let entered = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(ReadCoordinator::new(Arc::new(FakeRunner({
            let (gate, entered, runs) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&runs));
            move |_args: Vec<String>, _options: RunOptions| {
                let (gate, entered, runs) = (Arc::clone(&gate), Arc::clone(&entered), Arc::clone(&runs));
                async move {
                    let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
                    entered.notify_one();
                    if run == 1 {
                        gate.acquire().await.unwrap().forget();
                    }
                    Ok(output(&run.to_string()))
                }
            }
        }))));
        let request = |coordinator: &Arc<ReadCoordinator>| {
            let coordinator = Arc::clone(coordinator);
            tokio::spawn(async move { coordinator.run(&git_args!["status"], fixture()).await })
        };
        let leader = request(&coordinator);
        entered.notified().await;
        let follower = request(&coordinator);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        assert_eq!(follower.await.unwrap().unwrap().text(), "2");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        coordinator.settled().await;
    }

    #[tokio::test]
    async fn disposal_cancels_running_commands_and_waits_for_them() {
        let entered = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicUsize::new(0));
        let coordinator = Arc::new(ReadCoordinator::new(Arc::new(FakeRunner({
            let (entered, stopped) = (Arc::clone(&entered), Arc::clone(&stopped));
            move |_args: Vec<String>, options: RunOptions| {
                let (entered, stopped) = (Arc::clone(&entered), Arc::clone(&stopped));
                async move {
                    entered.notify_one();
                    cancelled(&options.cancel).await;
                    // A real process needs a moment to stop after the signal.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    stopped.fetch_add(1, Ordering::SeqCst);
                    Err::<CommandResult, _>(GitError::Cancelled.into())
                }
            }
        }))));
        let request = |args: Vec<String>| {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move { coordinator.run(&args, fixture()).await })
        };
        let read = request(git_args!["status"]);
        entered.notified().await;
        let joined = request(git_args!["status"]);
        let write = request(git_args!["commit", "-m", "message"]);
        entered.notified().await;
        coordinator.dispose();
        coordinator.settled().await;
        assert_eq!(stopped.load(Ordering::SeqCst), 2);
        for request in [read, joined, write] {
            assert!(request.await.unwrap().unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn a_callers_cancellation_reaches_a_running_command() {
        let entered = Arc::new(Notify::new());
        let coordinator = Arc::new(ReadCoordinator::new(Arc::new(FakeRunner({
            let entered = Arc::clone(&entered);
            move |_args: Vec<String>, options: RunOptions| {
                let entered = Arc::clone(&entered);
                async move {
                    entered.notify_one();
                    cancelled(&options.cancel).await;
                    Err::<CommandResult, _>(GitError::Cancelled.into())
                }
            }
        }))));
        for args in [git_args!["log"], git_args!["push", "origin"]] {
            let token = CancellationToken::new();
            let request = tokio::spawn({
                let coordinator = Arc::clone(&coordinator);
                let options = fixture().cancel(Some(token.clone()));
                async move { coordinator.run(&args, options).await }
            });
            entered.notified().await;
            token.cancel();
            assert!(request.await.unwrap().unwrap_err().is_cancelled());
        }
        // The coordinator itself is still usable: only those requests were cancelled.
        assert!(!coordinator.lifetime.is_cancelled());
    }

    #[tokio::test]
    async fn passes_the_executable_and_version_through() {
        let coordinator = ReadCoordinator::new(Arc::new(FakeRunner(|_: Vec<String>, _: RunOptions| async {
            Ok(output(""))
        })));
        assert_eq!(coordinator.executable(), "git");
        assert_eq!(coordinator.version().await.unwrap().version, "2.55.0");
        // With nothing in progress there is nothing to wait for.
        coordinator.settled().await;
    }
}
