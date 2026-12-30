//! `repository:get-statistics` and `repository:cancel-statistics`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use super::*;
use crate::backend::slices::e8::statistics::StatisticsReads;
use crate::error::{GitError, Result};
use crate::git::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::testing::test_runner;

/// The installed Git. While `held`, a `git log` runs until it is cancelled.
struct HeldLog {
    inner: Arc<dyn GitRun>,
    held: AtomicBool,
    /// A `git log` is being held.
    waiting: AtomicBool,
}

impl HeldLog {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: test_runner(),
            held: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl GitRun for HeldLog {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let is_log = args.get(git_command_index(args)).map(String::as_str) == Some("log");
        if is_log && self.held.load(Ordering::SeqCst) {
            self.waiting.store(true, Ordering::SeqCst);
            options.cancel.expect("a read that can be cancelled").cancelled().await;
            return Err(GitError::Cancelled.into());
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// A repository whose statistics are held at the first `git log`.
struct HeldRead {
    app: TestBackend,
    runner: Arc<HeldLog>,
    request: Value,
    _repository: TempRepo,
}

impl HeldRead {
    async fn new() -> Self {
        let repository = TempRepo::with_commit().await;
        let runner = HeldLog::new();
        let app = TestBackend::builder().runner(runner.clone()).build();
        let id = app.open_trusted(1, &repository).await.id;
        runner.held.store(true, Ordering::SeqCst);
        Self {
            request: statistics_request(&id),
            app,
            runner,
            _repository: repository,
        }
    }
}

#[track_caller]
fn cancelled(answer: Answer) {
    refused(answer, ErrorCode::OperationFailed, "The Git operation was cancelled.");
}

#[tokio::test]
async fn enforces_window_ownership_and_aborts_active_reads_on_cancel_tab_close_and_window_disposal() {
    let repository = TempRepo::with_commit().await;
    let runner = HeldLog::new();
    let app = TestBackend::builder()
        .runner(runner.clone())
        .main_windows(&[1, 2])
        .build();
    app.backend
        .ensure_sessions(2_u32)
        .await
        .expect("the second window's tabs");
    let id = app.open_trusted(1, &repository).await.id;
    let request = statistics_request(&id);
    let cancel = json!({ "id": id, "readId": request["readId"] });
    let foreign = app.call::<Value>(2, REPOSITORY_GET_STATISTICS, request.clone()).await;
    assert_eq!(foreign.expect_err("a refusal").code, ErrorCode::RepositoryNotOpen);
    let read = call(&app, REPOSITORY_GET_STATISTICS, request.clone()).await;
    assert_eq!(
        read.expect("the statistics")["commits"].as_array().map(Vec::len),
        Some(1)
    );

    runner.held.store(true, Ordering::SeqCst);
    let mut request = request;
    // The caches of the first read must not answer.
    request["refresh"] = json!(true);
    let reads = app.backend.extension::<StatisticsReads>();
    let running = || app.eventually(|| reads.tokens().pop());

    let (answer, ()) = tokio::join!(call(&app, REPOSITORY_GET_STATISTICS, request.clone()), async {
        let token = running().await.expect("a running read");
        // Another window cannot cancel this read.
        let other = app.call::<Value>(2, REPOSITORY_CANCEL_STATISTICS, cancel.clone()).await;
        assert_eq!(other.expect("an answer"), Value::Null);
        assert!(!token.is_cancelled());
        call(&app, REPOSITORY_CANCEL_STATISTICS, cancel.clone())
            .await
            .expect("an answer");
    });
    cancelled(answer);

    let (answer, ()) = tokio::join!(call(&app, REPOSITORY_GET_STATISTICS, request.clone()), async {
        running().await.expect("a running read");
        call(&app, REPOSITORY_CLOSE, json!({ "id": id }))
            .await
            .expect("a closed tab");
    });
    cancelled(answer);

    app.open(1, &repository).await;
    let (answer, ()) = tokio::join!(call(&app, REPOSITORY_GET_STATISTICS, request), async {
        running().await.expect("a running read");
        app.backend.dispose_window(1_u32);
    });
    cancelled(answer);
    assert!(reads.tokens().is_empty());
}

#[tokio::test]
async fn a_repeated_read_replaces_the_first_one_when_every_place_is_taken() {
    let f = HeldRead::new().await;
    let reads = f.app.backend.extension::<StatisticsReads>();
    let named = |read: u32| {
        let mut request = f.request.clone();
        request["readId"] = json!(format!("00000000-0000-4000-8000-{read:012}"));
        call(&f.app, REPOSITORY_GET_STATISTICS, request)
    };
    let places = || async {
        let taken = || Some(reads.tokens()).filter(|tokens| tokens.len() == 4);
        f.app.eventually(taken).await.expect("four running reads")
    };
    let (first, second, third, fourth, ()) = tokio::join!(named(1), named(2), named(3), named(4), async {
        let before = places().await;
        refused(
            named(5).await,
            ErrorCode::Unavailable,
            "Too many statistics reads. Cancel a read first.",
        );
        let (again, ()) = tokio::join!(named(1), async {
            let replaced = || before.iter().any(|token| token.is_cancelled()).then_some(());
            f.app.eventually(replaced).await.expect("the first read ends");
            for token in places().await {
                token.cancel();
            }
        });
        cancelled(again);
    });
    for answer in [first, second, third, fourth] {
        cancelled(answer);
    }
}

#[tokio::test]
async fn a_read_that_takes_too_long_is_not_called_cancelled() {
    let f = HeldRead::new().await;
    let (answer, ()) = tokio::join!(call(&f.app, REPOSITORY_GET_STATISTICS, f.request.clone()), async {
        let waiting = || f.runner.waiting.load(Ordering::SeqCst).then_some(());
        f.app.eventually(waiting).await.expect("a held read");
        // The clock stands still for everything but this limit.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(24)).await;
        tokio::time::resume();
    });
    refused(
        answer,
        ErrorCode::Unavailable,
        "Calculating the statistics took too long. Narrow the date range or increase the Computation limit.",
    );
}
