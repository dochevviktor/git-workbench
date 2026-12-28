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
}

#[async_trait]
impl GitRun for HeldLog {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let is_log = args.get(git_command_index(args)).map(String::as_str) == Some("log");
        if is_log && self.held.load(Ordering::SeqCst) {
            options.cancel.expect("a read that can be cancelled").cancelled().await;
            return Err(GitError::Cancelled.into());
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[track_caller]
fn cancelled(answer: Answer) {
    refused(answer, ErrorCode::OperationFailed, "The Git operation was cancelled.");
}

#[tokio::test]
async fn enforces_window_ownership_and_aborts_active_reads_on_cancel_tab_close_and_window_disposal() {
    let repository = TempRepo::with_commit().await;
    let runner = Arc::new(HeldLog {
        inner: test_runner(),
        held: AtomicBool::new(false),
    });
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
