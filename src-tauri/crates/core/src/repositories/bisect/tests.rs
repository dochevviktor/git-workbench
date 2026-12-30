use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use super::RepositoryBisectAction as Action;
use super::*;
use crate::error::{ErrorCode, GitCommandError, GitError};
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::testing::contract::sample;
use crate::testing::{test_runner, TempRepo};

struct Fixture {
    repository: TempRepo,
    input: BisectContextInput,
    /// `Step 0` to `Step 8`; `value.txt` holds the number.
    commits: Vec<String>,
}

async fn fixture() -> Fixture {
    let repository = TempRepo::init().await;
    let mut commits = Vec::new();
    for index in 0..9 {
        repository.write("value.txt", format!("{index}\n"));
        repository.git(&["add", "."]).await;
        repository
            .runner
            .run(
                &git_args!["commit", "-qm", format!("Step {index}")],
                RunOptions::new(&repository.path)
                    .env("GIT_AUTHOR_DATE", "2024-01-02T03:04:05Z")
                    .env("GIT_COMMITTER_DATE", "2024-01-02T03:04:05Z"),
            )
            .await
            .unwrap();
        commits.push(repository.head().await);
    }
    let input = input(&repository);
    Fixture {
        repository,
        input,
        commits,
    }
}

fn input(repository: &TempRepo) -> BisectContextInput {
    BisectContextInput {
        repository_id: format!("repo-{}", "b".repeat(64)),
        cwd: repository.path.clone(),
        git_dir: repository.git_dir(),
    }
}

async fn context_of(runner: &dyn GitRun, input: &BisectContextInput) -> RepositoryBisectContext {
    let context = read_bisect_context(runner, input).await.unwrap();
    sample("repositoryBisectContextSchema", &context);
    context
}

fn request(action: Action, snapshot: &str) -> RepositoryBisectActionRequest {
    let request = RepositoryBisectActionRequest {
        id: format!("repo-{}", "b".repeat(64)),
        action,
        snapshot: snapshot.to_owned(),
    };
    sample("repositoryBisectActionRequestSchema", &request);
    request
}

async fn apply_in(runner: &dyn GitRun, input: &BisectContextInput, action: Action) -> Result<RepositoryBisectContext> {
    let before = context_of(runner, input).await;
    apply_bisect_action(runner, input, &request(action, &before.snapshot), None).await
}

impl Fixture {
    async fn read(&self) -> RepositoryBisectContext {
        context_of(&*self.repository.runner, &self.input).await
    }

    async fn try_apply(&self, action: Action) -> Result<RepositoryBisectContext> {
        apply_in(&*self.repository.runner, &self.input, action).await
    }

    async fn apply(&self, action: Action) -> RepositoryBisectContext {
        self.try_apply(action).await.unwrap()
    }

    /// Starts a bisect between the first and the last commit.
    async fn begin(&self) -> RepositoryBisectContext {
        self.apply(Action::Start).await;
        self.apply(Action::Bad).await;
        self.repository
            .git(&["checkout", "--quiet", "--detach", &self.commits[0]])
            .await;
        self.apply(Action::Good).await
    }
}

fn expected(error: Error) -> (ErrorCode, String) {
    let error = error.as_expected().expect("an expected failure");
    (error.code, error.message.clone())
}

#[tokio::test]
async fn keeps_linked_worktree_bisect_state_separate_and_restores_a_detached_origin() {
    let f = fixture().await;
    let runner = &*f.repository.runner;
    let linked = f.repository.sibling("linked");
    f.repository
        .git(&["worktree", "add", "--detach", &linked.to_string_lossy(), &f.commits[8]])
        .await;
    let git_dir = f.repository.git_in(&linked, &["rev-parse", "--absolute-git-dir"]).await;
    let input = BisectContextInput {
        cwd: linked.clone(),
        git_dir: PathBuf::from(git_dir),
        ..f.input.clone()
    };
    let started = apply_in(runner, &input, Action::Start).await.unwrap();
    assert_eq!(started.original.as_ref(), Some(&f.commits[8]));
    assert!(started.active);
    apply_in(runner, &input, Action::Bad).await.unwrap();
    let main = f.read().await;
    assert_eq!((main.active, main.bad), (false, None));

    f.repository
        .git_in(&linked, &["checkout", "--detach", &f.commits[0]])
        .await;
    apply_in(runner, &input, Action::Good).await.unwrap();
    std::fs::write(linked.join("value.txt"), "local test edit").unwrap();
    let (code, message) = expected(apply_in(runner, &input, Action::Bad).await.unwrap_err());
    assert_eq!(code, ErrorCode::InvalidRequest);
    assert_eq!(
        message,
        "Commit or stash local changes, including untracked files, before bisecting."
    );
    // Git ends a bisect only where it can keep the edit.
    let (code, message) = expected(apply_in(runner, &input, Action::Reset).await.unwrap_err());
    assert_eq!(code, ErrorCode::OperationFailed);
    assert_eq!(
        message,
        "The original checkout would overwrite local changes. Commit or stash them, then abort the bisect again."
    );
    assert!(context_of(runner, &input).await.active);
    assert_eq!(
        std::fs::read_to_string(linked.join("value.txt")).unwrap(),
        "local test edit"
    );
    f.repository.git_in(&linked, &["restore", "value.txt"]).await;
    let reset = apply_in(runner, &input, Action::Reset).await.unwrap();
    assert!(!reset.active);
    assert_eq!(reset.head.as_ref(), Some(&f.commits[8]));
    assert_eq!(f.repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
}

#[tokio::test]
async fn matches_p2_006_skip_subcase_and_restores_the_original_branch_and_index() {
    let f = fixture().await;
    let refs = f.repository.git(&["show-ref"]).await;
    let tree = f.repository.git(&["write-tree"]).await;
    let started = f.apply(Action::Start).await;
    assert!(started.active);
    assert_eq!(started.original.as_deref(), Some("main"));
    assert_eq!(started.bad, None);
    assert_eq!(
        expected(f.try_apply(Action::Good).await.unwrap_err()),
        (
            ErrorCode::InvalidRequest,
            "Mark a bad commit, then check out a known good commit first.".to_owned()
        )
    );
    f.apply(Action::Bad).await;
    f.repository.git(&["checkout", "--detach", &f.commits[0]]).await;
    let midpoint = f.apply(Action::Good).await;
    assert_eq!(midpoint.head.as_ref(), Some(&f.commits[4]));
    assert_eq!(midpoint.bad.as_ref(), Some(&f.commits[8]));
    assert_eq!(midpoint.good, [f.commits[0].clone()]);
    let skipped = f.apply(Action::Skip).await;
    assert_eq!(skipped.skipped, [f.commits[4].clone()]);
    assert_ne!(skipped.head, midpoint.head);
    assert!(f
        .repository
        .git(&["bisect", "log"])
        .await
        .contains(&format!("git bisect skip {}", f.commits[4])));
    // Read again with a fresh runner: no application memory is needed for recovery.
    assert_eq!(context_of(&*test_runner(), &f.input).await, skipped);
    let reset = f.apply(Action::Reset).await;
    assert!(!reset.active);
    assert_eq!(reset.head.as_ref(), Some(&f.commits[8]));
    assert!(reset.skipped.is_empty());
    assert_eq!(f.repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
    assert_eq!(f.repository.git(&["show-ref"]).await, refs);
    assert_eq!(f.repository.git(&["write-tree"]).await, tree);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn finds_the_known_first_bad_commit_and_retains_the_successful_outcome_across_restart() {
    let f = fixture().await;
    f.begin().await;
    for _ in 0..8 {
        if f.read().await.first_bad.is_some() {
            break;
        }
        let value: u32 = f.repository.read("value.txt").trim().parse().unwrap();
        f.apply(if value >= 5 { Action::Bad } else { Action::Good }).await;
    }
    let found = context_of(&*test_runner(), &f.input).await;
    assert!(found.active);
    assert_eq!(found.first_bad.as_ref(), Some(&f.commits[5]));
    assert_eq!(
        expected(f.try_apply(Action::Good).await.unwrap_err()),
        (
            ErrorCode::InvalidRequest,
            "Bisect has finished. Abort to restore the original checkout.".to_owned()
        )
    );
    f.apply(Action::Reset).await;
}

#[tokio::test]
async fn reports_ambiguous_skipped_candidates_as_an_outcome() {
    let f = fixture().await;
    f.begin().await;
    for _ in 0..10 {
        if !f.read().await.candidates.is_empty() {
            break;
        }
        f.apply(Action::Skip).await;
    }
    let state = f.read().await;
    assert_eq!(state.first_bad, None);
    assert!(state.candidates.contains(&f.commits[8]));
    assert!(state.candidates.len() > 1);
    f.apply(Action::Reset).await;
}

#[tokio::test]
async fn refuses_stale_dirty_and_pending_operation_requests_without_changing_state() {
    let f = fixture().await;
    let runner = &*f.repository.runner;
    let stale = (
        ErrorCode::StaleSnapshot,
        "Bisect or the checkout changed. Refresh and try again.".to_owned(),
    );
    let old_branch = f.read().await;
    f.repository.git(&["checkout", "-b", "same-target"]).await;
    let refused = apply_bisect_action(runner, &f.input, &request(Action::Start, &old_branch.snapshot), None).await;
    assert_eq!(expected(refused.unwrap_err()), stale);
    f.repository.git(&["checkout", "main"]).await;
    let before = f.read().await;
    let untracked = f.repository.write("untracked.txt", "keep me");
    let refused = apply_bisect_action(runner, &f.input, &request(Action::Start, &before.snapshot), None).await;
    assert_eq!(expected(refused.unwrap_err()), stale);
    assert!(expected(f.try_apply(Action::Start).await.unwrap_err())
        .1
        .contains("local changes"));
    assert_eq!(f.repository.read("untracked.txt"), "keep me");
    std::fs::remove_file(untracked).unwrap();

    let merge_head = f.input.git_dir.join("MERGE_HEAD");
    std::fs::write(&merge_head, &f.commits[0]).unwrap();
    assert_eq!(
        expected(f.try_apply(Action::Start).await.unwrap_err()),
        (ErrorCode::InvalidRequest, "Finish or abort the merge first.".to_owned())
    );
    std::fs::remove_file(merge_head).unwrap();

    f.apply(Action::Start).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = apply_bisect_action(
        runner,
        &f.input,
        &request(Action::Bad, &f.read().await.snapshot),
        Some(cancel),
    )
    .await;
    assert!(cancelled.unwrap_err().is_cancelled());
    assert_eq!(f.read().await.bad, None);
    f.apply(Action::Reset).await;
}

#[tokio::test]
async fn refuses_actions_that_do_not_fit_the_state() {
    let f = fixture().await;
    let not_started = (ErrorCode::InvalidRequest, "Start a bisect first.".to_owned());
    for action in [Action::Bad, Action::Good, Action::Skip, Action::Reset] {
        assert_eq!(expected(f.try_apply(action).await.unwrap_err()), not_started);
    }
    f.apply(Action::Start).await;
    assert_eq!(
        expected(f.try_apply(Action::Start).await.unwrap_err()),
        (ErrorCode::InvalidRequest, "A bisect is already active.".to_owned())
    );
    let both_ends = (
        ErrorCode::InvalidRequest,
        "Mark both ends of the range before skipping.".to_owned(),
    );
    assert_eq!(expected(f.try_apply(Action::Skip).await.unwrap_err()), both_ends);
    f.apply(Action::Bad).await;
    assert_eq!(expected(f.try_apply(Action::Skip).await.unwrap_err()), both_ends);
    // The commit just marked bad cannot be the good one as well.
    assert_eq!(
        expected(f.try_apply(Action::Good).await.unwrap_err()).1,
        "Mark a bad commit, then check out a known good commit first."
    );
}

/// The expected tokens were computed by the Electron backend for the same repository.
#[tokio::test]
async fn the_snapshot_is_the_token_the_electron_backend_computed() {
    let f = fixture().await;
    assert_eq!(
        f.read().await.snapshot,
        "de66afd92e71006dce8ea2257b64e418efde9ec5b57caafa4c059b619e9066ad"
    );
    f.begin().await;
    // The token covers Git's log, and Git 2.43 writes its comments without these quotation marks.
    let log = f.repository.git_dir().join("BISECT_LOG");
    let text = std::fs::read_to_string(&log)
        .unwrap()
        .replace("both good and bad commits", "both 'good' and 'bad' commits")
        .replace("for good commit(s), bad commit", "for 'good' commit(s), 'bad' commit");
    std::fs::write(&log, text).unwrap();
    assert_eq!(
        f.read().await.snapshot,
        "30711ffd35332226ffa0208ede9b326f19144309e5ea89707fc5df58acc905f2"
    );
}

#[tokio::test]
async fn an_unborn_branch_cannot_be_bisected() {
    let repository = TempRepo::init().await;
    let context = context_of(&*repository.runner, &input(&repository)).await;
    assert_eq!(context.head, None);
    assert_eq!(
        context.blocked_reason.as_deref(),
        Some("Create a commit before bisecting.")
    );
}

#[tokio::test]
async fn ends_a_bisect_beside_local_changes_and_keeps_them() {
    let f = fixture().await;
    f.repository.commit_file("other.txt", "one\n", "Another file").await;
    f.apply(Action::Start).await;
    f.repository.write("other.txt", "staged\n");
    f.repository.git(&["add", "other.txt"]).await;
    f.repository.write("other.txt", "edited\n");
    f.repository.write("untracked.txt", "keep me");
    let context = f.read().await;
    assert_eq!(context.can_reset, Some(true));
    assert!(context.blocked_reason.is_some());
    let reset = f.apply(Action::Reset).await;
    assert_eq!((reset.active, reset.can_reset), (false, None));
    assert_eq!(f.repository.git(&["show", ":other.txt"]).await, "staged");
    assert_eq!(f.repository.read("other.txt"), "edited\n");
    assert_eq!(f.repository.read("untracked.txt"), "keep me");
    assert_eq!(f.repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
}

#[tokio::test]
async fn an_external_bisect_it_does_not_understand_can_only_be_ended() {
    let unsupported = "This externally started bisect uses unsupported terms or no-checkout mode. \
                       Continue it with Git, or abort it here.";
    let f = fixture().await;
    let terms = ["bisect", "start", "--term-new=broken", "--term-old=working"];
    f.repository
        .git(&[&terms[..], &[f.commits[8].as_str(), f.commits[0].as_str()]].concat())
        .await;
    assert_eq!(f.read().await.blocked_reason.as_deref(), Some(unsupported));
    assert_eq!(f.repository.head().await, f.commits[4]);
    assert_eq!(
        expected(f.try_apply(Action::Bad).await.unwrap_err()),
        (ErrorCode::InvalidRequest, unsupported.to_owned())
    );
    assert!(!f.apply(Action::Reset).await.active);
    assert_eq!(f.repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");

    f.repository
        .git(&["bisect", "start", "--no-checkout", &f.commits[8], &f.commits[0]])
        .await;
    assert_eq!(f.read().await.blocked_reason.as_deref(), Some(unsupported));
    // Another operation in progress has to end first.
    let merge_head = f.input.git_dir.join("MERGE_HEAD");
    std::fs::write(&merge_head, &f.commits[0]).unwrap();
    assert_eq!(f.read().await.can_reset, Some(false));
    assert_eq!(
        expected(f.try_apply(Action::Reset).await.unwrap_err()),
        (ErrorCode::InvalidRequest, "Finish or abort the merge first.".to_owned())
    );
    std::fs::remove_file(merge_head).unwrap();
    assert!(!f.apply(Action::Reset).await.active);
    assert_eq!(f.repository.git(&["for-each-ref", "refs/bisect/"]).await, "");
}

/// An external bisect with the usual terms is continued like the application's own.
#[tokio::test]
async fn continues_a_bisect_started_on_the_command_line() {
    let f = fixture().await;
    f.repository
        .git(&["bisect", "start", &f.commits[8], &f.commits[0]])
        .await;
    let context = f.read().await;
    assert!(context.active);
    assert_eq!(context.blocked_reason, None);
    assert_eq!(context.head.as_ref(), Some(&f.commits[4]));
    let next = f.apply(Action::Bad).await;
    assert_eq!(next.bad.as_ref(), Some(&f.commits[4]));
}

#[tokio::test]
async fn refuses_state_files_it_cannot_trust() {
    let f = fixture().await;
    let log = f.input.git_dir.join("BISECT_LOG");
    let read = || read_bisect_context(&*f.repository.runner, &f.input);
    std::fs::write(&log, "x".repeat(1024 * 1024)).unwrap();
    assert!(read().await.is_ok());
    std::fs::write(&log, "x".repeat(1024 * 1024 + 1)).unwrap();
    assert_eq!(
        read().await.unwrap_err().to_string(),
        "Bisect state exceeds the supported size."
    );
    // 41 digits are neither a SHA-1 nor a SHA-256 name.
    std::fs::write(&log, format!("# first bad commit: [{}] x\n", "a".repeat(41))).unwrap();
    assert!(matches!(read().await, Err(Error::Internal(_))));
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    assert!(matches!(read().await, Err(Error::Io(_))));
}

#[tokio::test]
async fn reads_outcomes_with_and_without_quoted_terms() {
    let f = fixture().await;
    let (one, two) = ("a".repeat(40), "b".repeat(64));
    let write = |text: String| std::fs::write(f.input.git_dir.join("BISECT_LOG"), text).unwrap();
    write(format!("git bisect start\n# first 'bad' commit: [{one}] x\n"));
    assert_eq!(f.read().await.first_bad.as_ref(), Some(&one));
    write(format!(
        "# possible first bad commit: [{one}] x\n# possible first 'bad' commit: [{two}] y\n"
    ));
    let context = f.read().await;
    assert_eq!(context.candidates, [one.clone(), two]);
    assert_eq!(context.first_bad, None);
    // The text of a commit subject is not an outcome.
    write(format!("# bad: [{one}] # first bad commit: [{one}]\n"));
    assert_eq!(f.read().await.first_bad, None);
    for separator in ['\r', '\u{2028}', '\u{2029}'] {
        write(format!(
            "# bad: [{one}] x{separator}# first bad commit: [{one}] y{separator}# possible first bad commit: [{one}]\n"
        ));
        let context = f.read().await;
        assert_eq!(
            (context.first_bad, context.candidates),
            (None, Vec::new()),
            "{separator:?}"
        );
    }
}

/// Answers `git bisect` with one fixed failure.
struct FailingStep {
    inner: Arc<GitRunner>,
    exit_code: i32,
    stdout: &'static str,
    stderr: String,
}

#[async_trait]
impl GitRun for FailingStep {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args[0] != "bisect" {
            return self.inner.run(args, options).await;
        }
        assert_eq!(options.timeout_ms, Some(120_000));
        assert_eq!(options.max_output_bytes, Some(2 * 1024 * 1024));
        Err(GitError::Command(Box::new(GitCommandError {
            args: args.to_vec(),
            exit_code: Some(self.exit_code),
            signal: None,
            stdout: self.stdout.as_bytes().to_vec(),
            stderr: self.stderr.clone(),
        }))
        .into())
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn explains_a_step_git_rejects() {
    let f = fixture().await;
    let fail = |exit_code, stdout, stderr: String| FailingStep {
        inner: Arc::clone(&f.repository.runner),
        exit_code,
        stdout,
        stderr,
    };
    let runner = fail(
        1,
        "ignored",
        "\nfatal: https://user:secret@example.test failed\n".to_owned(),
    );
    assert_eq!(
        expected(apply_in(&runner, &f.input, Action::Start).await.unwrap_err()),
        (
            ErrorCode::OperationFailed,
            "Bisect could not complete: fatal: https://<redacted>@example.test failed".to_owned()
        )
    );
    // Without diagnostics the output explains the failure. Exit status 2 alone is no outcome.
    let runner = fail(2, "from stdout\n", String::new());
    assert_eq!(
        expected(apply_in(&runner, &f.input, Action::Start).await.unwrap_err()).1,
        "Bisect could not complete: from stdout"
    );
    let runner = fail(1, "", "\u{e4}".repeat(5_000));
    assert_eq!(
        expected(apply_in(&runner, &f.input, Action::Start).await.unwrap_err()).1,
        format!("Bisect could not complete: {}", "\u{e4}".repeat(1_500))
    );
}

#[test]
fn action_requests_follow_the_contract() {
    let parse = |value: serde_json::Value| {
        serde_json::from_value::<RepositoryBisectActionRequest>(value).is_ok_and(|request| request.validate().is_ok())
    };
    let id = format!("repo-{}", "b".repeat(64));
    let snapshot = "a".repeat(64);
    for action in [Action::Start, Action::Bad, Action::Good, Action::Skip, Action::Reset] {
        assert!(parse(
            json!({ "id": id, "action": action.as_str(), "snapshot": snapshot })
        ));
        assert_eq!(serde_json::to_value(action).unwrap(), action.as_str());
    }
    assert!(!parse(json!({ "id": id, "action": "start", "snapshot": "HEAD" })));
    assert!(!parse(
        json!({ "id": "repo-1", "action": "start", "snapshot": snapshot })
    ));
    assert!(!parse(json!({ "id": id, "action": "run", "snapshot": snapshot })));
    assert!(!parse(
        json!({ "id": id, "action": "start", "snapshot": snapshot, "extra": 1 })
    ));
}

#[tokio::test]
async fn the_futures_can_run_on_any_thread() {
    fn assert_send<T: Send>(_: &T) {}
    let repository = TempRepo::init().await;
    let input = input(&repository);
    assert_send(&read_bisect_context(&*repository.runner, &input));
    let request = request(Action::Start, &"0".repeat(64));
    assert_send(&apply_bisect_action(&*repository.runner, &input, &request, None));
}
