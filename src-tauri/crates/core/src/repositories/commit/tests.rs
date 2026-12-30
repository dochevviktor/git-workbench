use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::RepositoryCommitFailureReason as Reason;
use super::RepositoryCommitPendingOperation as Pending;
use super::*;
use crate::error::{GitCommandError, GitError, OutputStream};
use crate::git::{CommandResult, GitRunner, GitRunnerOptions, GitVersion};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::repositories::raw_changes::RepositoryCommitChangeStatus;
use crate::repositories::signing::fixture::SigningFixture;
use crate::repositories::signing::{
    verify_signature, RepositorySignatureStatus, RepositoryVerifySignatureRequest, SignedObjectKind,
};
use crate::repositories::stash_application::{begin_stash_application, STASH_APPLICATION_FILE};
use crate::testing::contract::sample;
use crate::testing::{isolated_environment, TempRepo};

fn repository_id() -> String {
    format!("repo-{}", "d".repeat(64))
}

async fn repository() -> TempRepo {
    let repository = TempRepo::init().await;
    repository.git(&["config", "user.name", "Commit Author"]).await;
    repository.git(&["config", "user.email", "commit@example.test"]).await;
    repository
}

/// Git's output without its last line ending, or `None` when the command fails or prints nothing.
async fn read_in(runner: &dyn GitRun, cwd: &Path, args: &[&str]) -> Option<String> {
    let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
    let result = runner.run(&args, RunOptions::new(cwd)).await.ok()?;
    Some(result.line()).filter(|line| !line.is_empty())
}

async fn read(repository: &TempRepo, args: &[&str]) -> Option<String> {
    read_in(&*repository.runner, &repository.path, args).await
}

async fn input_in(runner: &dyn GitRun, cwd: &Path) -> CommitContextInput {
    let git_dir = read_in(runner, cwd, &["rev-parse", "--absolute-git-dir"])
        .await
        .unwrap();
    CommitContextInput {
        repository_id: repository_id(),
        cwd: cwd.to_owned(),
        git_dir: PathBuf::from(git_dir),
        head: RepositoryHead::from_parts(
            read_in(runner, cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await,
            read_in(runner, cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        ),
    }
}

async fn input(repository: &TempRepo) -> CommitContextInput {
    input_in(&*repository.runner, &repository.path).await
}

async fn context_of(runner: &dyn GitRun, input: &CommitContextInput) -> RepositoryCommitContext {
    let context = read_commit_context(runner, input).await.unwrap();
    sample("repositoryCommitContextSchema", &context);
    context
}

async fn context(repository: &TempRepo) -> RepositoryCommitContext {
    context_of(&*repository.runner, &input(repository).await).await
}

fn request(subject: &str, snapshot: &str) -> RepositoryCommitRequest {
    RepositoryCommitRequest {
        id: repository_id(),
        signing: None,
        subject: subject.to_owned(),
        body: String::new(),
        amend: false,
        snapshot: snapshot.to_owned(),
        skip_hooks: false,
    }
}

/// Reads the context and commits with its token, as the composer does.
async fn commit_with(
    repository: &TempRepo,
    subject: &str,
    change: impl FnOnce(&mut RepositoryCommitRequest),
) -> Result<RepositoryCommitResult> {
    commit_through(&*repository.runner, repository, subject, change).await
}

async fn commit_through(
    runner: &dyn GitRun,
    repository: &TempRepo,
    subject: &str,
    change: impl FnOnce(&mut RepositoryCommitRequest),
) -> Result<RepositoryCommitResult> {
    let input = input(repository).await;
    let mut request = request(subject, &context(repository).await.snapshot);
    change(&mut request);
    let outcome = commit_changes(runner, &input, &request, None, None).await?;
    sample("repositoryCommitRequestSchema", &request);
    sample("repositoryCommitResultSchema", &outcome.result);
    assert!(
        outcome.follow_up_failures.is_empty(),
        "{:?}",
        outcome.follow_up_failures
    );
    Ok(outcome.result)
}

/// Like [`commit_through`], for a commit after which something goes wrong.
async fn commit_with_failures(
    runner: &dyn GitRun,
    repository: &TempRepo,
    subject: &str,
    amend: bool,
) -> (RepositoryCommitResult, Vec<CommitFollowUpStep>) {
    let input = input(repository).await;
    let mut request = request(subject, &context(repository).await.snapshot);
    request.amend = amend;
    let outcome = commit_changes(runner, &input, &request, None, None).await.unwrap();
    sample("repositoryCommitResultSchema", &outcome.result);
    let steps = outcome.follow_up_failures.iter().map(|failure| failure.step).collect();
    (outcome.result, steps)
}

async fn commit(repository: &TempRepo, subject: &str) -> RepositoryCommitResult {
    commit_with(repository, subject, |_| {}).await.unwrap()
}

/// Commits and returns the new commit's ID. Panics when the commit is refused.
async fn committed(repository: &TempRepo, subject: &str) -> String {
    committed_id(&commit(repository, subject).await)
}

fn committed_id(result: &RepositoryCommitResult) -> String {
    match result {
        RepositoryCommitResult::Committed { commit_id, .. } => commit_id.clone(),
        failed => panic!("expected a commit, got {failed:?}"),
    }
}

/// Reason, message, output and whether hooks can be skipped.
fn failure(result: RepositoryCommitResult) -> (Reason, String, String, bool) {
    match result {
        RepositoryCommitResult::Failed {
            reason,
            message,
            output,
            can_skip_hooks,
            ..
        } => (reason, message, output, can_skip_hooks),
        committed => panic!("expected a failure, got {committed:?}"),
    }
}

async fn stage(repository: &TempRepo, path: &str, content: &str) {
    repository.write(path, content);
    repository.git(&["add", "--", path]).await;
}

/// The message exactly as the commit object stores it.
async fn stored_message(repository: &TempRepo) -> Vec<u8> {
    let object = repository
        .try_git(&["cat-file", "commit", "HEAD"])
        .await
        .unwrap()
        .stdout;
    let start = object.windows(2).position(|pair| pair == b"\n\n").unwrap() + 2;
    object[start..].to_vec()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

fn write_hook(repository: &TempRepo, name: &str, body: &str) {
    let path = repository.write(&format!(".git/hooks/{name}"), body);
    set_mode(&path, 0o755);
}

fn git_file(repository: &TempRepo, name: &str) -> PathBuf {
    repository.git_dir().join(name)
}

/// Runs a step that must stop, as Git reports with a failure status.
async fn stops(repository: &TempRepo, args: &[&str]) {
    let error = repository.try_git(args).await.expect_err("the operation stops");
    assert!(error.is_git_command(), "{error}");
}

type Script = Box<dyn Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync>;

/// Records every command and answers those the script knows instead of running them.
struct Scripted {
    inner: Arc<GitRunner>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
    script: Script,
}

impl Scripted {
    fn new(
        repository: &TempRepo,
        script: impl Fn(&[String]) -> Option<Result<CommandResult>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::clone(&repository.runner),
            calls: Mutex::default(),
            script: Box::new(script),
        }
    }

    /// Answers `git commit`, with or without global options before it.
    fn commit(repository: &TempRepo, answer: impl Fn() -> Result<CommandResult> + Send + Sync + 'static) -> Self {
        Self::new(repository, move |args| is_commit(args).then(&answer))
    }

    fn commits(&self) -> Vec<(Vec<String>, RunOptions)> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|(args, _)| is_commit(args)).cloned().collect()
    }
}

fn is_commit(args: &[String]) -> bool {
    args.iter().any(|argument| argument == "commit")
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        match (self.script)(args) {
            Some(answer) => answer,
            None => self.inner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn command_failure(stdout: &str, stderr: &str) -> Error {
    GitError::Command(Box::new(GitCommandError {
        args: git_args!["commit"],
        exit_code: Some(1),
        signal: None,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.to_owned(),
    }))
    .into()
}

/// The same failure of Git once more.
fn error_again(error: &Error) -> Error {
    match error {
        Error::Git(error) => error.clone().into(),
        other => panic!("no failure of Git: {other:?}"),
    }
}

/// Waits until `ready` holds, for as long as a loaded machine may need.
async fn eventually(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..600 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

// Message assembly.

#[test]
fn separates_the_subject_and_body_with_one_blank_line() {
    assert_eq!(build_commit_message("Subject", "Body line"), "Subject\n\nBody line\n");
}

#[test]
fn keeps_a_subject_on_one_line_and_drops_surrounding_blank_lines() {
    assert_eq!(
        build_commit_message("  Multi\nline  ", "\n\nBody\n\n"),
        "Multi line\n\nBody\n"
    );
}

#[test]
fn normalizes_crlf_input_from_the_composer() {
    assert_eq!(
        build_commit_message("Subject\r\n", "First\r\nSecond"),
        "Subject\n\nFirst\nSecond\n"
    );
}

#[test]
fn returns_an_empty_message_for_blank_fields() {
    assert_eq!(build_commit_message("   ", "  \n "), "");
}

#[test]
fn trims_what_javascript_trims_and_keeps_indentation_of_the_body() {
    // The expected values are what the Electron backend produced for the same input.
    assert_eq!(
        build_commit_message("\u{feff} a\r\rb\u{85} ", "\n \n x \u{a0}\n"),
        "a  b\u{85}\n\n \n x\n"
    );
    assert_eq!(build_commit_message("Subject", "\n    code\n"), "Subject\n\n    code\n");
    assert_eq!(build_commit_message(" ", "Only a body\n"), "Only a body\n");
}

// Committing.

#[tokio::test]
async fn creates_the_first_commit_of_an_unborn_repository_and_records_the_staged_tree() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;

    let before = context(&repository).await;
    assert_eq!(before.head.state, HeadState::Unborn);
    assert_eq!(before.amend, None);
    assert_eq!(before.staged_count, 1);
    assert!(before.recent_messages.is_empty());

    let result = commit_with(&repository, "Add file", |request| request.body = "Details here".into())
        .await
        .unwrap();
    committed_id(&result);
    assert_eq!(
        read(&repository, &["log", "-1", "--format=%B"]).await.unwrap(),
        "Add file\n\nDetails here\n"
    );
    assert_eq!(
        read(&repository, &["ls-tree", "-r", "--name-only", "HEAD"])
            .await
            .unwrap(),
        "file.txt"
    );
    assert_eq!(read(&repository, &["status", "--porcelain"]).await, None);
}

#[tokio::test]
async fn commits_only_the_staged_part_of_a_partially_staged_file() {
    let repository = repository().await;
    stage(&repository, "file.txt", "first\n").await;
    committed(&repository, "base").await;

    stage(&repository, "file.txt", "first\nsecond\n").await;
    repository.write("file.txt", "first\nsecond\nthird\n");

    committed(&repository, "Add second line").await;
    assert_eq!(
        read(&repository, &["show", "HEAD:file.txt"]).await.unwrap(),
        "first\nsecond"
    );
    assert_eq!(
        read(&repository, &["status", "--porcelain"]).await.unwrap(),
        " M file.txt"
    );
}

#[tokio::test]
async fn amends_the_previous_commit_without_changing_its_author() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    // An author date in the past, so that a reset author would show.
    repository
        .runner
        .run(
            &git_args!["commit", "-qm", "Original subject", "-m", "Original body"],
            RunOptions::new(&repository.path).env("GIT_AUTHOR_DATE", "2001-02-03T04:05:06+02:00"),
        )
        .await
        .unwrap();
    let original = repository.head().await;

    let amend = context(&repository).await.amend.unwrap();
    assert_eq!(amend.commit_id, original);
    assert_eq!(amend.subject, "Original subject");
    assert_eq!(amend.body, "Original body");
    assert_eq!(amend.author.name, "Commit Author");
    assert_eq!(amend.author.date, "2001-02-03T04:05:06+02:00");
    assert_eq!(amend.parent_count, 0);
    assert_eq!(amend.published, Some(false));

    let result = commit_with(&repository, "Corrected subject", |request| request.amend = true)
        .await
        .unwrap();
    assert_ne!(committed_id(&result), original);
    assert!(matches!(
        result,
        RepositoryCommitResult::Committed { amended: true, .. }
    ));
    assert_ne!(repository.head().await, original);
    assert_eq!(
        repository.git(&["log", "-1", "--format=%s%n%aI"]).await,
        "Corrected subject\n2001-02-03T04:05:06+02:00"
    );
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "1");
}

#[tokio::test]
async fn refuses_a_commit_when_nothing_is_staged() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    committed(&repository, "base").await;
    repository.write("file.txt", "changed\n");

    assert_eq!(
        failure(commit(&repository, "Nothing staged").await),
        (
            Reason::NothingStaged,
            "Stage at least one change before committing.".to_owned(),
            String::new(),
            false
        )
    );
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "1");
}

#[tokio::test]
async fn refuses_an_empty_message_before_running_git() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;

    let runner = Scripted::new(&repository, |_| None);
    let result = commit_through(&runner, &repository, "   ", |request| request.body = "\n".into())
        .await
        .unwrap();
    let (reason, message, ..) = failure(result);
    assert_eq!(reason, Reason::EmptyMessage);
    assert_eq!(message, "Enter a commit message before committing.");
    assert!(runner.commits().is_empty());
    assert_eq!(
        read(&repository, &["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        None
    );
}

#[tokio::test]
async fn rejects_a_snapshot_taken_before_the_staged_set_changed() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let stale = context(&repository).await.snapshot;
    stage(&repository, "other.txt", "two\n").await;

    let runner = Scripted::new(&repository, |_| None);
    let error = commit_through(&runner, &repository, "Stale", |request| request.snapshot = stale)
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<StaleCommitSnapshotError>().is_some());
    assert_eq!(
        error.to_string(),
        "The repository changed after the commit details were read. Refresh and try again."
    );
    assert!(runner.commits().is_empty());
    assert_eq!(
        read(&repository, &["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        None
    );
}

#[tokio::test]
async fn the_snapshot_covers_head_the_pending_operation_and_the_staged_content() {
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    let base = context(&repository).await.snapshot;
    assert_eq!(context(&repository).await.snapshot, base);

    // Edits that are not staged do not end up in the commit, so they do not expire the composer.
    repository.write("file.txt", "three\n");
    repository.write("untracked.txt", "new\n");
    assert_eq!(context(&repository).await.snapshot, base);

    // The same path with other staged content, or another mode, is another commit.
    repository.git(&["add", "--", "file.txt"]).await;
    let content = context(&repository).await.snapshot;
    assert_ne!(content, base);
    repository.git(&["update-index", "--chmod=+x", "--", "file.txt"]).await;
    assert_ne!(context(&repository).await.snapshot, content);
    repository.git(&["update-index", "--chmod=-x", "--", "file.txt"]).await;
    assert_eq!(context(&repository).await.snapshot, content);

    // The same commit on another branch.
    repository.git(&["symbolic-ref", "HEAD", "refs/heads/elsewhere"]).await;
    repository
        .git(&["update-ref", "refs/heads/elsewhere", "refs/heads/main"])
        .await;
    assert_ne!(context(&repository).await.snapshot, content);
    repository.git(&["symbolic-ref", "HEAD", "refs/heads/main"]).await;
    assert_eq!(context(&repository).await.snapshot, content);

    // An operation that began meanwhile gives the commit another meaning.
    let head = repository.head().await;
    std::fs::write(git_file(&repository, "MERGE_HEAD"), format!("{head}\n")).unwrap();
    assert_ne!(context(&repository).await.snapshot, content);
}

/// The expected tokens were computed by the Electron backend for the same repositories.
#[tokio::test]
async fn the_snapshot_is_the_token_the_electron_backend_computed() {
    // Windows has no file with such a name.
    if cfg!(not(windows)) {
        let repository = TempRepo::init().await;
        repository.write("n\u{e4}me \"q\".txt", "one\n");
        repository.write("b.txt", "two\n");
        repository.git(&["add", "."]).await;
        assert_eq!(
            context(&repository).await.snapshot,
            "514fd359bf988c6fb559ea7ec4dd83a378e3e8a94e5886edf038b30f90eb9d84"
        );
    }

    let repository = TempRepo::init().await;
    stage(&repository, "file.txt", "one\ntwo\nthree\nfour\n").await;
    repository
        .runner
        .run(
            &git_args!["commit", "-qm", "first"],
            RunOptions::new(&repository.path)
                .env("GIT_AUTHOR_DATE", "2024-01-02T03:04:05Z")
                .env("GIT_COMMITTER_DATE", "2024-01-02T03:04:05Z"),
        )
        .await
        .unwrap();
    repository.git(&["mv", "file.txt", "moved.txt"]).await;
    let head = repository.head().await;
    assert_eq!(head, "246b8681807bc89f5563ddbb9a70f8a8594cd6b3");
    std::fs::write(git_file(&repository, "MERGE_HEAD"), format!("{head}\n")).unwrap();
    assert_eq!(
        context(&repository).await.snapshot,
        "1b195f522fa13764a67d63c726039cd0ac996a9b48f2a7b13d5fddd268b8c006"
    );
}

#[tokio::test]
async fn refuses_to_commit_while_a_file_is_unmerged() {
    let repository = repository().await;
    stage(&repository, "file.txt", "base\n").await;
    stage(&repository, "second.txt", "base\n").await;
    committed(&repository, "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    stage(&repository, "file.txt", "topic\n").await;
    committed(&repository, "topic change").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    stage(&repository, "file.txt", "main\n").await;
    committed(&repository, "main change").await;
    stops(&repository, &["merge", "--no-ff", "topic"]).await;

    assert_eq!(context(&repository).await.conflicted_count, 1);
    let (reason, message, ..) = failure(commit(&repository, "Commit with conflicts").await);
    assert_eq!(reason, Reason::Conflicts);
    assert_eq!(message, "Resolve the conflicted file and stage it before committing.");

    // The count is part of the message when several files are left.
    repository.git(&["merge", "--abort"]).await;
    stage(&repository, "second.txt", "main\n").await;
    committed(&repository, "second main change").await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    stage(&repository, "second.txt", "topic\n").await;
    committed(&repository, "second topic change").await;
    stops(&repository, &["merge", "--no-ff", "main"]).await;
    let (reason, message, ..) = failure(commit(&repository, "Commit with conflicts").await);
    assert_eq!(reason, Reason::Conflicts);
    assert_eq!(
        message,
        "Resolve the 2 conflicted files and stage them before committing."
    );
}

#[tokio::test]
async fn refuses_to_amend_an_unborn_branch() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;

    let reason = context(&repository).await.amend_blocked_reason.unwrap();
    assert_eq!(reason, "This branch has no commits yet, so there is nothing to amend.");
    let result = commit_with(&repository, "Amend nothing", |request| request.amend = true)
        .await
        .unwrap();
    assert_eq!(failure(result), (Reason::Other, reason, String::new(), false));
}

#[tokio::test]
async fn commits_a_file_whose_name_begins_with_a_dash() {
    let repository = repository().await;
    stage(&repository, "--dashed.txt", "content\n").await;
    committed(&repository, "Add dashed path").await;
    assert_eq!(
        repository.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await,
        "--dashed.txt"
    );
}

#[tokio::test]
async fn preserves_a_message_body_that_contains_comment_characters() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let result = commit_with(&repository, "Fix #42", |request| {
        request.body = "# not a comment\nSecond line".into()
    })
    .await
    .unwrap();
    committed_id(&result);
    assert_eq!(
        read(&repository, &["log", "-1", "--format=%B"]).await.unwrap(),
        "Fix #42\n\n# not a comment\nSecond line\n"
    );
}

#[tokio::test]
async fn stores_the_typed_message_byte_for_byte() {
    let repository = repository().await;
    // A user's own cleanup mode must not strip anything either.
    repository.git(&["config", "commit.cleanup", "strip"]).await;
    let long = "Zeile mit \u{fc}ml\u{e4}ut und \u{1f600} ".repeat(4_000);
    let long = long.trim_end();
    let body = format!(
        "# heading\n#hash\n\n    indented \u{65e5}\u{672c}\u{8a9e}\n\tTab\n{long}\n; -- >8 --\n\nSigned-off-by: J\u{fc}rgen <j@example.test>"
    );
    let subject = "#1 \u{2014} \u{dc}n\u{ef}c\u{f6}de \"quoted\" $(touch pwned) `x` %s --amend";
    stage(&repository, "file.txt", "one\n").await;
    let result = commit_with(&repository, subject, |request| request.body = body.clone())
        .await
        .unwrap();
    assert!(matches!(&result, RepositoryCommitResult::Committed { subject: reported, .. } if reported == subject));
    assert_eq!(
        String::from_utf8(stored_message(&repository).await).unwrap(),
        format!("{subject}\n\n{body}\n")
    );
    let shown = repository
        .try_git(&["log", "-1", "--format=%s%n%b"])
        .await
        .unwrap()
        .text();
    assert_eq!(shown, format!("{subject}\n{body}\n\n"));
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

/// `--cleanup=whitespace` is the one liberty Git takes: white space at line ends and repeated blank
/// lines go, everything else stays.
#[tokio::test]
async fn git_removes_only_trailing_whitespace_and_repeated_blank_lines() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let result = commit_with(&repository, "Subject\r\n", |request| {
        request.body = "First  \r\n\r\n\r\n\r\n# Second\t\r\n  third\r\n".into()
    })
    .await
    .unwrap();
    committed_id(&result);
    assert_eq!(
        stored_message(&repository).await,
        b"Subject\n\nFirst\n\n# Second\n  third\n"
    );
}

#[tokio::test]
async fn reports_the_new_commit_and_leaves_the_index_clean_after_committing() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;

    let result = commit(&repository, "Reported commit").await;
    let RepositoryCommitResult::Committed {
        repository_id: id,
        commit_id,
        amended,
        subject,
        output,
    } = result
    else {
        panic!("expected a commit");
    };
    assert_eq!(id, repository_id());
    assert_eq!(commit_id, repository.head().await);
    assert!(!amended);
    assert_eq!(subject, "Reported commit");
    assert!(output.contains("Reported commit"), "{output}");

    let after = context(&repository).await;
    assert_eq!(after.staged_count, 0);
    assert_eq!(after.amend.unwrap().commit_id, commit_id);
}

/// The body's first line becomes the subject when the subject field is blank.
#[tokio::test]
async fn an_over_long_first_body_line_is_cut_in_the_result_and_kept_in_the_commit() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    // The bound falls inside a surrogate pair.
    let line = format!("a{}", "\u{1f600}".repeat(10_000));
    let result = commit_with(&repository, "", |request| request.body = line.clone())
        .await
        .unwrap();
    assert_eq!(committed_id(&result), repository.head().await);
    let RepositoryCommitResult::Committed { subject, .. } = result else {
        unreachable!("committed_id accepts nothing else");
    };
    assert_eq!(utf16_len(&subject), 16_383);
    assert!(line.starts_with(&subject));
    assert_eq!(
        String::from_utf8(stored_message(&repository).await).unwrap(),
        format!("{line}\n")
    );
}

// After the commit.

fn is_commit_id_read(args: &[String]) -> bool {
    args == git_args!["rev-parse", "--verify", "HEAD"]
}

/// A second attempt to commit what is already committed is refused by Git: no duplicate.
async fn assert_nothing_left_to_commit(repository: &TempRepo) {
    let commits = repository.git(&["rev-list", "--count", "HEAD"]).await;
    let again = failure(commit(repository, "Again").await).0;
    assert_eq!(again, Reason::NothingStaged);
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, commits);
}

#[tokio::test]
async fn reads_the_new_id_again_when_the_first_read_fails() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let failed_once = AtomicBool::new(false);
    let runner = Scripted::new(&repository, move |args| {
        (is_commit_id_read(args) && !failed_once.swap(true, Ordering::SeqCst)).then(|| Err(GitError::Spawn.into()))
    });
    let (result, failures) = commit_with_failures(&runner, &repository, "Read twice", false).await;
    assert_eq!(committed_id(&result), repository.head().await);
    assert_eq!(failures, []);
}

#[tokio::test]
async fn a_commit_whose_id_cannot_be_read_is_said_to_exist() {
    let repository = stash_applied().await;
    for answer in ["", "not an object ID\n"] {
        let runner = Scripted::new(&repository, move |args| {
            is_commit_id_read(args).then(|| {
                Ok(CommandResult {
                    stdout: answer.as_bytes().to_vec(),
                    ..CommandResult::default()
                })
            })
        });
        stage(&repository, "file.txt", &format!("staged {answer}\n")).await;
        let before = repository.head().await;
        let (result, failures) = commit_with_failures(&runner, &repository, "No ID", false).await;
        let (reason, message, output, can_skip_hooks) = failure(result);
        assert_eq!(reason, Reason::Other);
        assert_eq!(
            message,
            "The commit was created, but Git did not report its ID. Refresh the repository before committing again."
        );
        // Git's own line names the commit in short form.
        assert!(output.contains("No ID"), "{output}");
        assert!(!can_skip_hooks);
        assert_eq!(failures, [CommitFollowUpStep::ReadCommitId]);
        assert_ne!(repository.head().await, before);
        // The remaining steps do not depend on the ID.
        assert_eq!(context(&repository).await.pending_operation, None);
    }
}

#[tokio::test]
async fn an_amend_that_cannot_be_recorded_is_committed_and_seen_by_its_commit() {
    let repository = stopped_at_edit().await;
    let stopped = repository.head().await;
    std::fs::create_dir(amend_record(&repository)).unwrap();
    let (result, failures) = commit_with_failures(&*repository.runner, &repository, "Add Gamma", true).await;
    assert_eq!(committed_id(&result), repository.head().await);
    assert_eq!(failures, [CommitFollowUpStep::RecordAmend]);
    let after = context(&repository).await;
    assert_eq!(after.pending_operation, Some(Pending::Rebase));
    // Within the same second an amend that changes nothing makes the same commit. Only that one
    // cannot be told from none without the record.
    let expected = if repository.head().await == stopped {
        RebaseEditState::NeedsAmend
    } else {
        RebaseEditState::ReadyToContinue
    };
    assert_eq!(after.rebase_edit, expected);
}

#[tokio::test]
async fn a_stash_journal_that_cannot_be_removed_stays_pending_after_the_commit() {
    let repository = stash_applied().await;
    let journal = git_file(&repository, STASH_APPLICATION_FILE);
    let saved = std::fs::read(&journal).unwrap();
    // A directory in place of the file, from the moment the commit exists, cannot be unlinked.
    let blocked = journal.clone();
    let runner = Scripted::new(&repository, move |args| {
        if is_commit_id_read(args) {
            std::fs::remove_file(&blocked).unwrap();
            std::fs::create_dir(&blocked).unwrap();
        }
        None
    });
    let (result, failures) = commit_with_failures(&runner, &repository, "Apply the stash", false).await;
    assert_eq!(committed_id(&result), repository.head().await);
    assert_eq!(failures, [CommitFollowUpStep::FinishStashApplication]);
    std::fs::remove_dir(&journal).unwrap();
    std::fs::write(&journal, saved).unwrap();
    assert_eq!(context(&repository).await.pending_operation, Some(Pending::Stash));
    assert_nothing_left_to_commit(&repository).await;
}

#[tokio::test]
async fn a_sequencer_that_cannot_be_ended_stays_pending_after_the_commit() {
    let repository = conflicting().await;
    stops(&repository, &["cherry-pick", "--no-commit", "feature^!"]).await;
    stage(&repository, "file.txt", "reviewed\n").await;
    let runner = Scripted::new(&repository, |args| {
        (args.last().is_some_and(|last| last == "--quit")).then(|| Err(command_failure("", "fatal: locked")))
    });
    let (result, failures) = commit_with_failures(&runner, &repository, "Reviewed pick", false).await;
    assert_eq!(committed_id(&result), repository.head().await);
    assert_eq!(failures, [CommitFollowUpStep::EndSequencer]);
    assert_eq!(context(&repository).await.pending_operation, Some(Pending::CherryPick));
    assert_nothing_left_to_commit(&repository).await;
}

// Hooks.

#[tokio::test]
async fn reports_a_failing_pre_commit_hook_with_its_output_and_allows_an_explicit_skip() {
    let repository = repository().await;
    write_hook(
        &repository,
        "pre-commit",
        "#!/bin/sh\necho \"policy check failed\"\nexit 1\n",
    );
    stage(&repository, "file.txt", "one\n").await;

    let (reason, message, output, can_skip_hooks) = failure(commit(&repository, "Blocked by hook").await);
    assert_eq!(reason, Reason::Hook);
    assert_eq!(message, "A commit hook stopped the commit. Its output is shown below.");
    assert!(can_skip_hooks);
    assert!(output.contains("policy check failed"), "{output}");
    assert_eq!(
        read(&repository, &["rev-parse", "--verify", "--quiet", "HEAD"]).await,
        None
    );
    assert_eq!(context(&repository).await.staged_count, 1);

    let skipped = commit_with(&repository, "Committed without hooks", |request| {
        request.skip_hooks = true
    })
    .await
    .unwrap();
    committed_id(&skipped);
    assert_eq!(
        repository.git(&["log", "-1", "--format=%s"]).await,
        "Committed without hooks"
    );
}

#[tokio::test]
async fn lists_the_commit_hooks_a_repository_actually_has() {
    let repository = repository().await;
    assert!(context(&repository).await.hooks.is_empty());

    write_hook(&repository, "commit-msg", "#!/bin/sh\nexit 0\n");
    let disabled = repository.write(".git/hooks/pre-commit", "#!/bin/sh\nexit 0\n");
    set_mode(&disabled, 0o644);

    // A non-executable hook is not run by Git, so it must not be offered as skippable either.
    let expected: &[&str] = if cfg!(windows) {
        &["pre-commit", "commit-msg"]
    } else {
        &["commit-msg"]
    };
    assert_eq!(context(&repository).await.hooks, expected);

    // Hooks that have nothing to do with a commit are not listed, nor is a directory.
    write_hook(&repository, "post-commit", "#!/bin/sh\nexit 0\n");
    write_hook(&repository, "pre-push", "#!/bin/sh\nexit 0\n");
    std::fs::create_dir(git_file(&repository, "hooks/prepare-commit-msg")).unwrap();
    let hooks = context(&repository).await.hooks;
    assert_eq!(hooks.last().unwrap(), "post-commit");
    assert_eq!(hooks.len(), expected.len() + 1);
}

#[tokio::test]
async fn finds_and_runs_hooks_where_core_hooks_path_puts_them() {
    let repository = repository().await;
    write_hook(&repository, "pre-commit", "#!/bin/sh\nexit 1\n");
    let hook = repository.write(
        "tools/hooks/commit-msg",
        "#!/bin/sh\necho 'message refused' >&2\nexit 1\n",
    );
    set_mode(&hook, 0o755);
    repository.git(&["config", "core.hooksPath", "tools/hooks"]).await;
    stage(&repository, "file.txt", "one\n").await;

    assert_eq!(context(&repository).await.hooks, ["commit-msg"]);
    let (reason, _, output, _) = failure(commit(&repository, "Refused").await);
    assert_eq!(reason, Reason::Hook);
    assert_eq!(output, "message refused");
}

#[tokio::test]
async fn keeps_a_message_a_commit_msg_hook_rewrote() {
    let repository = repository().await;
    write_hook(
        &repository,
        "commit-msg",
        "#!/bin/sh\nprintf \"\\nRefs: #7\\n\" >> \"$1\"\n",
    );
    stage(&repository, "file.txt", "one\n").await;

    committed(&repository, "Hooked subject").await;
    assert_eq!(
        read(&repository, &["log", "-1", "--format=%B"]).await.unwrap(),
        "Hooked subject\n\nRefs: #7\n"
    );
}

/// Skipping the hooks would not help here.
#[tokio::test]
async fn a_failure_of_git_itself_is_not_blamed_on_a_hook() {
    let repository = repository().await;
    write_hook(&repository, "pre-commit", "#!/bin/sh\nexit 0\n");
    stage(&repository, "file.txt", "one\n").await;
    // Another Git takes the lock after the commit was prepared.
    let lock = git_file(&repository, "index.lock");
    let taken = lock.clone();
    let runner = InterferingRunner::transforming(repository.runner.clone(), move |args, result| {
        if args[0] == "rev-parse" && args.contains(&"hooks".to_owned()) {
            std::fs::write(&taken, "").unwrap();
        }
        result
    });
    let result = commit_through(&runner, &repository, "Locked", |_| {}).await.unwrap();
    let (reason, message, output, can_skip_hooks) = failure(result);
    assert_eq!((reason, can_skip_hooks), (Reason::Other, false));
    assert_eq!(
        message,
        "Git could not complete the commit. Another Git process is using this repository, or one that stopped left a \
         lock file behind. Try again in a moment."
    );
    assert!(output.contains("index.lock"), "{output}");
    std::fs::remove_file(lock).unwrap();

    // The one failure of its own that Git ends like a hook.
    let full = "error: unable to write file: No space left on device\nerror: Error building trees";
    let result = failing_commit(&repository, |_| {}, move || command_failure("", full))
        .await
        .unwrap();
    let (reason, message, _, can_skip_hooks) = failure(result);
    assert_eq!((reason, can_skip_hooks), (Reason::Other, false));
    assert_eq!(
        message,
        "Git could not complete the commit. The disk is full. Free some space and try again."
    );
}

/// `--no-verify` skips the two hooks that can refuse a commit, exactly as it does in Git.
#[tokio::test]
async fn skipping_hooks_skips_only_the_verifying_ones() {
    let repository = repository().await;
    for hook in COMMIT_HOOK_NAMES {
        write_hook(
            &repository,
            hook,
            &format!("#!/bin/sh\necho {hook} >> \"$(git rev-parse --git-dir)/ran\"\n"),
        );
    }
    let ran = || {
        let text = std::fs::read_to_string(git_file(&repository, "ran")).unwrap_or_default();
        let _ = std::fs::remove_file(git_file(&repository, "ran"));
        text
    };
    stage(&repository, "file.txt", "one\n").await;
    committed(&repository, "With hooks").await;
    assert_eq!(ran(), "pre-commit\nprepare-commit-msg\ncommit-msg\npost-commit\n");

    stage(&repository, "file.txt", "two\n").await;
    let skipped = commit_with(&repository, "Without hooks", |request| request.skip_hooks = true)
        .await
        .unwrap();
    committed_id(&skipped);
    assert_eq!(ran(), "prepare-commit-msg\npost-commit\n");
}

/// A hook runs with the runner's controlled environment: no editor or prompt can block it, and a
/// redirection inherited by the application does not reach it.
#[tokio::test]
async fn hooks_run_with_the_controlled_environment() {
    let repository = repository().await;
    write_hook(
        &repository,
        "pre-commit",
        "#!/bin/sh\necho \"$GIT_EDITOR|$GIT_TERMINAL_PROMPT|$LC_ALL|$GIT_NAMESPACE\"\nexit 1\n",
    );
    stage(&repository, "file.txt", "one\n").await;
    let mut environment = isolated_environment();
    environment.set("GIT_EDITOR", "false");
    environment.set("GIT_NAMESPACE", "redirected");
    let runner = GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    });
    let result = commit_through(&runner, &repository, "Environment", |_| {})
        .await
        .unwrap();
    assert_eq!(failure(result).2, ":|0|C|");
}

#[tokio::test]
async fn a_failure_with_hooks_skipped_is_never_blamed_on_a_hook() {
    let repository = repository().await;
    write_hook(&repository, "prepare-commit-msg", "#!/bin/sh\necho broken\nexit 1\n");
    stage(&repository, "file.txt", "one\n").await;
    let result = commit_with(&repository, "Skipped", |request| request.skip_hooks = true)
        .await
        .unwrap();
    let (reason, message, output, can_skip_hooks) = failure(result);
    assert_eq!(reason, Reason::Other);
    assert_eq!(message, "Git could not complete the commit.");
    assert_eq!(output, "broken");
    assert!(!can_skip_hooks);
}

// What the composer shows.

#[tokio::test]
async fn offers_a_configured_commit_template_with_its_comment_lines_removed() {
    let repository = repository().await;
    let template = repository.write(".gitmessage", "Subject line\n\n# Explain why\nBody line\n");
    repository
        .git(&["config", "commit.template", &template.to_string_lossy()])
        .await;
    assert_eq!(
        context(&repository).await.template.as_deref(),
        Some("Subject line\n\nBody line")
    );

    // Relative to the worktree, with line endings of another platform and another comment character.
    repository.git(&["config", "commit.template", ".gitmessage"]).await;
    repository.git(&["config", "core.commentChar", ";"]).await;
    repository.write(".gitmessage", "\u{feff}Subject\r\n; comment\r\n# kept\r\n");
    assert_eq!(context(&repository).await.template.as_deref(), Some("Subject\n# kept"));
    repository.git(&["config", "core.commentString", "//"]).await;
    repository.write(".gitmessage", "Subject\n// comment\n; kept\n");
    assert_eq!(context(&repository).await.template.as_deref(), Some("Subject\n; kept"));
    repository.git(&["config", "core.commentString", "auto"]).await;
    repository.write(".gitmessage", "# only a comment\n\n");
    assert_eq!(context(&repository).await.template, None);
}

#[tokio::test]
async fn a_template_that_cannot_be_used_is_left_out() {
    let repository = repository().await;
    repository.git(&["config", "commit.template", "missing"]).await;
    assert_eq!(context(&repository).await.template, None);
    repository.git(&["config", "commit.template", ".git"]).await;
    assert_eq!(context(&repository).await.template, None);
    repository.git(&["config", "commit.template", "large"]).await;
    repository.write("large", "x".repeat(64 * 1024));
    assert_eq!(context(&repository).await.template.unwrap().len(), 64 * 1024);
    repository.write("large", "x".repeat(64 * 1024 + 1));
    assert_eq!(context(&repository).await.template, None);
}

#[tokio::test]
async fn reports_the_identity_git_would_use_and_whether_it_is_configured() {
    let repository = repository().await;
    assert_eq!(
        context(&repository).await.identity,
        RepositoryCommitIdentity {
            name: "Commit Author".into(),
            email: "commit@example.test".into(),
            source: RepositoryCommitIdentitySource::Configured,
        }
    );

    // The fixture's configuration has no identity of its own, so this describes the repository.
    repository.git(&["config", "--unset", "user.email"]).await;
    let identity = context(&repository).await.identity;
    assert_ne!(identity.source, RepositoryCommitIdentitySource::Configured);
    assert_eq!(identity.name, "Commit Author");
}

#[tokio::test]
async fn a_guessed_identity_fills_only_what_is_not_configured() {
    let repository = repository().await;
    repository.git(&["config", "--unset", "user.name"]).await;
    let runner = Scripted::new(&repository, |args| {
        (args[0] == "var").then(|| {
            Ok(CommandResult {
                stdout: b"Guessed Name <guessed@host> 1700000000 +0000\n".to_vec(),
                ..CommandResult::default()
            })
        })
    });
    assert_eq!(
        context_of(&runner, &input(&repository).await).await.identity,
        RepositoryCommitIdentity {
            name: "Guessed Name".into(),
            email: "commit@example.test".into(),
            source: RepositoryCommitIdentitySource::Implicit,
        }
    );
}

#[tokio::test]
async fn a_missing_identity_is_reported_and_explained_when_git_refuses_it() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    repository.git(&["config", "--unset", "user.email"]).await;
    repository.git(&["config", "user.useConfigOnly", "true"]).await;
    assert_eq!(
        context(&repository).await.identity,
        RepositoryCommitIdentity {
            name: "Commit Author".into(),
            email: String::new(),
            source: RepositoryCommitIdentitySource::Missing,
        }
    );
    let (reason, message, output, _) = failure(commit(&repository, "Anonymous").await);
    assert_eq!(reason, Reason::Identity);
    assert_eq!(
        message,
        "Git needs an author identity. Configure user.name and user.email for this repository."
    );
    assert!(!output.is_empty());
}

#[test]
fn parses_the_identity_git_prints() {
    let parsed = |value: &str| parse_ident(value);
    assert_eq!(parsed("A B <a@b> 1 +0000"), Some(("A B".into(), "a@b".into())));
    assert_eq!(parsed(" <a@b> 1 +0000"), Some((String::new(), "a@b".into())));
    assert_eq!(parsed("A <> 1 +0000"), Some(("A".into(), String::new())));
    assert_eq!(parsed("A a@b"), None);
    assert_eq!(parsed("A <a@b"), None);
}

#[tokio::test]
async fn collects_recent_commit_messages_without_duplicates() {
    let repository = repository().await;
    for (path, subject, body) in [
        ("a.txt", "Repeated subject", "Same body"),
        ("b.txt", "Repeated subject", "Same body"),
        ("c.txt", "Newest subject", ""),
    ] {
        stage(&repository, path, path).await;
        let result = commit_with(&repository, subject, |request| request.body = body.into())
            .await
            .unwrap();
        committed_id(&result);
    }
    let messages = context(&repository).await.recent_messages;
    let subjects: Vec<&str> = messages.iter().map(|message| message.subject.as_str()).collect();
    assert_eq!(subjects, ["Newest subject", "Repeated subject"]);
    assert_eq!(messages[1].body, "Same body");
}

/// Creates an empty commit whose message is stored as given.
async fn commit_message(repository: &TempRepo, message: &str) {
    repository
        .runner
        .run(
            &git_args!["commit", "--allow-empty", "--quiet", "--cleanup=verbatim", "--file=-"],
            RunOptions::new(&repository.path).stdin(message),
        )
        .await
        .unwrap();
}

async fn recent(repository: &TempRepo) -> Vec<(String, String)> {
    context(repository)
        .await
        .recent_messages
        .into_iter()
        .map(|message| (message.subject, message.body))
        .collect()
}

#[tokio::test]
async fn offers_every_recent_message_with_and_without_a_body() {
    let repository = repository().await;
    for message in [
        "one",
        "two",
        "three\n\nbody\n\n\nafter blank lines\n",
        "four",
        "five",
        "six\n\n\\0\\0 and %x00%x00 typed out",
        "seven",
    ] {
        commit_message(&repository, message).await;
    }
    let expected = [
        ("seven", ""),
        ("six", "\\0\\0 and %x00%x00 typed out"),
        ("five", ""),
        ("four", ""),
        ("three", "body\n\n\nafter blank lines"),
        ("two", ""),
        ("one", ""),
    ];
    let expected = expected.map(|(subject, body)| (subject.to_owned(), body.to_owned()));
    assert_eq!(recent(&repository).await, expected);
}

/// Only a crafted commit object can hold NUL characters. Git ends its message there.
#[tokio::test]
async fn a_message_with_nul_characters_does_not_shift_the_others() {
    let repository = repository().await;
    commit_message(&repository, "older\n\nolder body").await;
    let tree = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    let parent = repository.head().await;
    let person = "Commit Author <commit@example.test> 1700000000 +0000";
    let object = format!(
        "tree {tree}\nparent {parent}\nauthor {person}\ncommitter {person}\n\ncrafted\n\nbody\0\0hidden\0\0\0\n"
    );
    let crafted = repository
        .runner
        .run(
            &git_args!["hash-object", "--literally", "-w", "-t", "commit", "--stdin"],
            RunOptions::new(&repository.path).stdin(object),
        )
        .await
        .unwrap()
        .line();
    repository.git(&["update-ref", "HEAD", &crafted]).await;
    commit_message(&repository, "newer").await;
    let subjects: Vec<String> = recent(&repository)
        .await
        .into_iter()
        .map(|(subject, _)| subject)
        .collect();
    assert_eq!(subjects, ["newer", "crafted", "older"]);
}

#[tokio::test]
async fn looks_for_recent_messages_in_the_last_hundred_commits_only() {
    let repository = TempRepo::with_commit().await;
    let runner = Scripted::new(&repository, |_| None);
    context_of(&runner, &input(&repository).await).await;
    let calls = runner.calls.lock().unwrap();
    assert!(calls
        .iter()
        .any(|(args, _)| args.contains(&"--max-count=100".to_owned())));
}

/// More text than one read accepts shortens the list.
#[tokio::test]
async fn opens_with_fewer_messages_when_the_history_holds_too_much_text() {
    let repository = repository().await;
    for index in 0..30 {
        commit_message(&repository, &format!("Subject {index}\n\n{}", "x".repeat(60_000))).await;
    }
    let messages = recent(&repository).await;
    // 100, 50 and 25 commits exceed 1 MiB; 12 fit.
    assert_eq!(messages.len(), 12);
    assert_eq!(messages[0].0, "Subject 29");
    assert_eq!(messages[11].0, "Subject 18");
    assert!(messages.iter().all(|(_, body)| body.len() == 60_000));
}

#[tokio::test]
async fn opens_without_recent_messages_when_none_can_be_read_but_reports_other_stops() {
    fn is_recent(args: &[String]) -> bool {
        args[0] == "log" && args.contains(&"-z".to_owned())
    }
    let repository = TempRepo::with_commit().await;
    let input = input(&repository).await;
    let flooded = Scripted::new(&repository, |args| {
        is_recent(args).then(|| Err(GitError::OutputLimit(OutputStream::Stdout).into()))
    });
    let context = context_of(&flooded, &input).await;
    assert!(context.recent_messages.is_empty());
    assert_eq!(context.amend.unwrap().subject, "first");

    let cancelled = Scripted::new(&repository, |args| {
        is_recent(args).then(|| Err(GitError::Cancelled.into()))
    });
    assert!(read_commit_context(&cancelled, &input)
        .await
        .unwrap_err()
        .is_cancelled());
    let missing = Scripted::new(&repository, |args| {
        is_recent(args).then(|| {
            Err(GitError::Executable {
                executable: "git".into(),
            }
            .into())
        })
    });
    assert!(read_commit_context(&missing, &input)
        .await
        .unwrap_err()
        .is_git_executable());
}

#[tokio::test]
async fn leaves_out_a_recent_message_beyond_the_contracts_bounds() {
    let repository = repository().await;
    commit_message(&repository, "oldest").await;
    commit_message(&repository, &format!("long body\n\n{}", "x".repeat(262_145))).await;
    commit_message(&repository, &"s".repeat(16_385)).await;
    commit_message(&repository, &format!("fits\n\n{}", "x".repeat(262_144))).await;
    commit_message(&repository, "newest").await;
    let subjects: Vec<String> = recent(&repository)
        .await
        .into_iter()
        .map(|(subject, _)| subject)
        .collect();
    assert_eq!(subjects, ["newest", "fits", "oldest"]);
}

/// Everything but the amend stays possible.
#[tokio::test]
async fn opens_on_a_commit_whose_message_is_too_long_to_edit() {
    let repository = repository().await;
    // More than the subject, the body and the read of the commit may hold.
    for message in [
        "s".repeat(16_385),
        format!("long body\n\n{}", "x".repeat(262_145)),
        format!("huge\n\n{}", "x".repeat(COMMIT_READ_OUTPUT_LIMIT)),
    ] {
        commit_message(&repository, &message).await;
        stage(&repository, "file.txt", &message[..9]).await;
        let context = context(&repository).await;
        assert_eq!(context.amend, None);
        assert_eq!(
            context.amend_blocked_reason.unwrap(),
            "The message of the current commit is too long to be edited here, so amend it with git commit --amend."
        );
        committed(&repository, "On top").await;
    }

    // The longest name that is shown is cut.
    repository
        .git(&[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "named",
            "--author",
            &format!("{} <a@example.test>", "n".repeat(5_000)),
        ])
        .await;
    let amend = context(&repository).await.amend.unwrap();
    assert_eq!(amend.author.name.len(), IDENTITY_LIMIT);
}

/// Git shows no date for these, and an amend does not need one.
#[tokio::test]
async fn opens_and_amends_a_commit_with_a_date_git_cannot_show() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    committed(&repository, "first").await;
    let tree = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    // Before 1970, no number, no zone, and more than a date can hold.
    for date in [
        "-86400 +0000",
        "garbage +0000",
        "1700000000",
        "99999999999999999999 +0000",
    ] {
        let commit = format!(
            "tree {tree}\nauthor A <a@example.test> {date}\ncommitter A <a@example.test> 1700000000 +0000\n\nodd date\n"
        );
        let args = git_args!["hash-object", "-w", "--literally", "-t", "commit", "--stdin"];
        let options = RunOptions::new(&repository.path).stdin(commit);
        let id = repository.runner.run(&args, options).await.unwrap().line();
        repository.git(&["update-ref", "refs/heads/main", &id]).await;

        let context = context(&repository).await;
        assert_eq!(context.amend.unwrap().subject, "odd date", "{date}");
        let result = commit_with(&repository, "amended", |request| request.amend = true)
            .await
            .unwrap();
        if date.starts_with("999") {
            // Git itself refuses to amend this one, and its reason is shown.
            let (reason, _, output, _) = failure(result);
            assert_eq!(reason, Reason::Other);
            assert!(output.contains("invalid date format"), "{output}");
            continue;
        }
        assert_eq!(committed_id(&result), repository.head().await, "{date}");
        assert_eq!(repository.git(&["log", "-1", "--format=%an %s"]).await, "A amended");
    }
}

#[tokio::test]
async fn offers_at_most_twenty_recent_messages() {
    let repository = repository().await;
    for index in 0..25 {
        repository
            .git(&[
                "commit",
                "--allow-empty",
                "-qm",
                &format!("Subject {index}"),
                "-m",
                "Body",
            ])
            .await;
    }
    let messages = context(&repository).await.recent_messages;
    assert_eq!(messages.len(), 20);
    assert_eq!(messages[0].subject, "Subject 24");
    assert_eq!(messages[19].subject, "Subject 5");
}

#[tokio::test]
async fn marks_a_commit_reachable_from_a_remote_tracking_branch_as_published() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let commit_id = committed(&repository, "base").await;
    repository
        .git(&["update-ref", "refs/remotes/origin/main", &commit_id])
        .await;

    let amend = context(&repository).await.amend.unwrap();
    assert_eq!(amend.published, Some(true));
    assert_eq!(amend.published_refs, ["refs/remotes/origin/main"]);
}

#[tokio::test]
async fn an_unanswered_publication_check_stays_unknown() {
    let repository = TempRepo::with_commit().await;
    let runner = Scripted::new(&repository, |args| {
        (args[0] == "for-each-ref").then(|| Err(GitError::Timeout.into()))
    });
    let amend = context_of(&runner, &input(&repository).await).await.amend.unwrap();
    assert_eq!(amend.published, None);
    assert!(amend.published_refs.is_empty());
}

#[tokio::test]
async fn a_head_commit_git_cannot_show_cannot_be_amended() {
    let repository = TempRepo::with_commit().await;
    let mut input = input(&repository).await;
    input.head.commit = Some("1".repeat(40));
    let context = context_of(&*repository.runner, &input).await;
    assert_eq!(context.amend, None);
    assert_eq!(
        context.amend_blocked_reason.as_deref(),
        Some("The current commit could not be read.")
    );
}

#[tokio::test]
async fn data_beyond_the_contract_fails_the_read_instead_of_the_renderer() {
    let repository = repository().await;
    repository.git(&["config", "user.name", &"n".repeat(4_097)]).await;
    let error = read_commit_context(&*repository.runner, &input(&repository).await)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Internal(_)), "{error}");
}

// Operations in progress.

/// `main` and `topic` each have a commit of their own; `main` is checked out.
async fn branched() -> TempRepo {
    let repository = repository().await;
    stage(&repository, "base.txt", "base\n").await;
    committed(&repository, "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    stage(&repository, "topic.txt", "topic\n").await;
    committed(&repository, "topic change").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    stage(&repository, "main.txt", "main\n").await;
    committed(&repository, "main change").await;
    repository
}

/// `main` and `feature` change `file.txt` differently; `main` is checked out.
async fn conflicting() -> TempRepo {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("file.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("file.txt", "main\n", "main").await;
    repository
}

#[tokio::test]
async fn creates_the_merge_commit_and_prefills_its_message_while_a_merge_is_pending() {
    let repository = branched().await;
    let parents = format!(
        "{} {}",
        repository.head().await,
        repository.git(&["rev-parse", "topic"]).await
    );
    repository.git(&["merge", "--no-commit", "--no-ff", "topic"]).await;

    let pending = context(&repository).await;
    assert_eq!(pending.pending_operation, Some(Pending::Merge));
    assert_eq!(pending.staged_count, 1);
    assert!(pending.pending_message.unwrap().contains("Merge branch 'topic'"));
    assert_eq!(pending.amend, None);
    assert_eq!(
        pending.amend_blocked_reason.as_deref(),
        Some("A merge is in progress, so the previous commit cannot be amended.")
    );
    let refused = commit_with(&repository, "Amend instead", |request| request.amend = true)
        .await
        .unwrap();
    let (reason, message, ..) = failure(refused);
    assert_eq!(reason, Reason::Other);
    assert_eq!(
        message,
        "A merge is in progress, so the previous commit cannot be amended."
    );

    committed(&repository, "Merge branch 'topic'").await;
    assert_eq!(repository.git(&["log", "-1", "--format=%P"]).await, parents);
    assert_eq!(context(&repository).await.pending_operation, None);
}

#[tokio::test]
async fn commits_a_merge_whose_conflict_was_resolved_to_the_current_side() {
    let repository = conflicting().await;
    stops(&repository, &["merge", "feature"]).await;
    // Nothing is staged after this resolution, but the merge itself still has to be recorded.
    repository.git(&["checkout", "--ours", "--", "file.txt"]).await;
    repository.git(&["add", "--", "file.txt"]).await;
    let resolved = context(&repository).await;
    assert_eq!((resolved.staged_count, resolved.conflicted_count), (0, 0));
    committed(&repository, "Merge resolved conflict").await;
    assert_eq!(
        repository.git(&["log", "-1", "--format=%P"]).await.split(' ').count(),
        2
    );
}

#[tokio::test]
async fn completes_a_squash_as_a_single_parent_commit() {
    let repository = branched().await;
    let before = repository.head().await;
    repository.git(&["merge", "--squash", "topic"]).await;
    let pending = context(&repository).await;
    assert_eq!(pending.pending_operation, Some(Pending::Squash));
    assert!(pending.pending_message.unwrap().contains("topic change"));
    assert_eq!(
        pending.amend_blocked_reason.as_deref(),
        Some("A squash merge is in progress, so the previous commit cannot be amended.")
    );
    committed(&repository, "Squashed topic").await;
    assert_eq!(repository.git(&["log", "-1", "--format=%P"]).await, before);
    assert_eq!(context(&repository).await.pending_operation, None);
}

#[tokio::test]
async fn previews_and_cancels_amend_without_writes_then_amends_a_merge_with_its_tree_and_both_parents() {
    let repository = branched().await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "Merge topic", "topic"])
        .await;
    let shape = ["show", "-s", "--format=%T %P", "HEAD"];
    let before = repository.git(&shape).await;
    let head = repository.head().await;
    let index = repository.git(&["ls-files", "--stage"]).await;
    assert_eq!(context(&repository).await.amend.unwrap().parent_count, 2);
    let preview = amend_preview(&repository).await;
    assert_eq!(
        preview
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect::<Vec<_>>(),
        ["topic.txt"]
    );
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    let amended = commit_with(&repository, "Updated merge message", |request| request.amend = true)
        .await
        .unwrap();
    assert_ne!(committed_id(&amended), head);
    assert_eq!(repository.git(&shape).await, before);
}

#[tokio::test]
async fn committing_a_no_commit_pick_or_revert_ends_its_sequencer() {
    for (operation, target) in [
        (Pending::CherryPick, "feature^!"),
        // Reverting the commit before the last one conflicts.
        (Pending::Revert, "HEAD~1^!"),
    ] {
        let repository = conflicting().await;
        repository.commit_file("file.txt", "latest\n", "latest").await;
        let before = repository.head().await;
        stops(&repository, &[operation.as_str(), "--no-commit", target]).await;
        assert_eq!(context(&repository).await.conflicted_count, 1);
        stage(&repository, "file.txt", "reviewed\n").await;
        assert_eq!(context(&repository).await.pending_operation, Some(operation));
        committed(&repository, "Reviewed result").await;
        assert_eq!(repository.git(&["log", "-1", "--format=%P"]).await, before);
        assert!(!git_file(&repository, "sequencer").exists(), "{operation:?}");
        assert_eq!(context(&repository).await.pending_operation, None);
    }
}

/// Only the sequencer of a single operation is finished by one commit. The rest of a series stays.
#[tokio::test]
async fn committing_one_pick_of_a_series_keeps_the_remaining_ones() {
    let repository = conflicting().await;
    repository.git(&["checkout", "--quiet", "feature"]).await;
    repository.commit_file("other.txt", "other\n", "second pick").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    stops(&repository, &["cherry-pick", "feature~1", "feature"]).await;
    stage(&repository, "file.txt", "resolved\n").await;
    committed(&repository, "first pick").await;
    assert!(git_file(&repository, "sequencer").exists());
    assert_eq!(context(&repository).await.pending_operation, Some(Pending::CherryPick));
}

/// Applies a stash through the journal, as the stash service does.
async fn stash_applied() -> TempRepo {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "stashed\n");
    repository.git(&["stash", "push", "--quiet"]).await;
    let source = repository.git(&["rev-parse", "stash@{0}"]).await;
    begin_stash_application(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        &source,
        None,
    )
    .await
    .unwrap();
    repository.git(&["stash", "apply", "--quiet"]).await;
    repository.git(&["add", "--all"]).await;
    repository
}

#[tokio::test]
async fn a_commit_finishes_a_stash_application_and_keeps_the_stash() {
    let repository = stash_applied().await;
    // A leftover message of another operation is not offered for a stash application.
    std::fs::write(git_file(&repository, "MERGE_MSG"), "unrelated\n").unwrap();
    let pending = context(&repository).await;
    assert_eq!(pending.pending_operation, Some(Pending::Stash));
    assert_eq!(pending.pending_message, None);
    assert_eq!(
        pending.amend_blocked_reason.as_deref(),
        Some("A stash application is in progress, so the previous commit cannot be amended.")
    );
    committed(&repository, "Apply the stash").await;
    assert!(!git_file(&repository, STASH_APPLICATION_FILE).exists());
    assert_eq!(context(&repository).await.pending_operation, None);
    assert_eq!(repository.git(&["stash", "list"]).await.lines().count(), 1);
}

#[tokio::test]
async fn a_commit_that_fails_keeps_the_stash_application() {
    let repository = stash_applied().await;
    let journal = std::fs::read(git_file(&repository, STASH_APPLICATION_FILE)).unwrap();
    write_hook(&repository, "pre-commit", "#!/bin/sh\nexit 1\n");
    assert_eq!(failure(commit(&repository, "Refused").await).0, Reason::Hook);
    assert_eq!(
        std::fs::read(git_file(&repository, STASH_APPLICATION_FILE)).unwrap(),
        journal
    );
}

#[tokio::test]
async fn an_unreadable_stash_application_stops_the_commit() {
    let repository = stash_applied().await;
    let snapshot = context(&repository).await.snapshot;
    std::fs::write(git_file(&repository, STASH_APPLICATION_FILE), "{").unwrap();
    let error = commit_changes(
        &*repository.runner,
        &input(&repository).await,
        &request("Blocked", &snapshot),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(error.is_expected(), "{error}");
    assert!(git_file(&repository, STASH_APPLICATION_FILE).exists());
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "1");
}

/// Stops an interactive rebase at `edit` on the last commit, "Add Gamma".
async fn stopped_at_edit() -> TempRepo {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("gamma.txt", "gamma\n", "Add Gamma").await;
    repository.commit_file("zeta.txt", "zeta\n", "Add Zeta").await;
    repository
        .runner
        .run(
            &git_args!["rebase", "-i", "HEAD~2"],
            RunOptions::new(&repository.path).env("GIT_SEQUENCE_EDITOR", "sed -i.bak -e 1s/^pick/edit/"),
        )
        .await
        .unwrap();
    repository
}

fn amend_record(repository: &TempRepo) -> PathBuf {
    git_file(repository, "rebase-merge/git-workbench-amended")
}

#[tokio::test]
async fn an_edit_pause_offers_the_amend_and_records_it() {
    let repository = stopped_at_edit().await;
    let paused = context(&repository).await;
    assert_eq!(paused.pending_operation, Some(Pending::Rebase));
    assert_eq!(paused.rebase_edit, RebaseEditState::NeedsAmend);
    assert_eq!(paused.amend.unwrap().subject, "Add Gamma");
    assert_eq!(paused.amend_blocked_reason, None);
    let stopped = repository.head().await;

    stage(&repository, "gamma.txt", "Gamma amended content\n").await;
    let amended = commit_with(&repository, "Gamma amended", |request| {
        request.amend = true;
        request.body = "Amended during rebase".into();
    })
    .await
    .unwrap();
    let amended = committed_id(&amended);
    assert_eq!(
        std::fs::read_to_string(amend_record(&repository)).unwrap(),
        format!("{stopped}\n{amended}\n")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(amend_record(&repository))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let ready = context(&repository).await;
    assert_eq!(ready.rebase_edit, RebaseEditState::ReadyToContinue);
    assert_eq!(
        ready.amend_blocked_reason.as_deref(),
        Some("A rebase is in progress, so the previous commit cannot be amended.")
    );
    repository.git(&["rebase", "--continue"]).await;
    assert_eq!(
        repository.git(&["log", "--format=%s"]).await,
        "Add Zeta\nGamma amended\nfirst"
    );
    assert_eq!(context(&repository).await.pending_operation, None);
}

#[tokio::test]
async fn an_amend_identical_to_the_original_still_counts() {
    let repository = stopped_at_edit().await;
    let result = commit_with(&repository, "Add Gamma", |request| request.amend = true)
        .await
        .unwrap();
    committed_id(&result);
    assert_eq!(context(&repository).await.rebase_edit, RebaseEditState::ReadyToContinue);
}

#[tokio::test]
async fn an_additional_commit_during_an_edit_pause_leaves_no_record() {
    let repository = stopped_at_edit().await;
    stage(&repository, "extra.txt", "extra\n").await;
    committed(&repository, "Extra commit").await;
    assert!(!amend_record(&repository).exists());
}

#[tokio::test]
async fn a_linked_worktree_commits_with_its_own_state() {
    let repository = conflicting().await;
    let linked = repository.sibling("linked");
    let path = linked.to_string_lossy().into_owned();
    repository
        .git(&["worktree", "add", "--quiet", "--detach", &path, "feature"])
        .await;
    write_hook(&repository, "commit-msg", "#!/bin/sh\nexit 0\n");
    stops(&repository, &["merge", "feature"]).await;

    let input = input_in(&*repository.runner, &linked).await;
    assert_eq!(input.head.state, HeadState::Detached);
    std::fs::write(linked.join("linked.txt"), "linked\n").unwrap();
    repository.git_in(&linked, &["add", "--all"]).await;
    let context = context_of(&*repository.runner, &input).await;
    assert_eq!(context.pending_operation, None);
    assert_eq!(context.conflicted_count, 0);
    assert_eq!(context.hooks, ["commit-msg"]);
    let result = commit_changes(
        &*repository.runner,
        &input,
        &request("Linked", &context.snapshot),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        repository.git_in(&linked, &["rev-parse", "HEAD"]).await,
        committed_id(&result.result)
    );
}

// The amend preview.

async fn amend_preview(repository: &TempRepo) -> RepositoryAmendChanges {
    let preview = read_amend_changes(&*repository.runner, &input(repository).await)
        .await
        .unwrap();
    sample("repositoryAmendChangesSchema", &preview);
    preview
}

#[tokio::test]
async fn previews_the_amended_commit_as_the_index_against_the_parent_of_head() {
    let repository = repository().await;
    stage(&repository, "kept.txt", "kept\n").await;
    committed(&repository, "base").await;
    stage(&repository, "committed.txt", "from the commit\n").await;
    committed(&repository, "commit to amend").await;
    stage(&repository, "staged-now.txt", "staged after the commit\n").await;

    let preview = amend_preview(&repository).await;
    assert_eq!(preview.repository_id, repository_id());
    assert_eq!(preview.commit_id, repository.head().await);
    assert_eq!(
        preview.parent_id.unwrap(),
        repository.git(&["rev-parse", "HEAD^"]).await
    );
    // Both the commit's own file and the newly staged one, because both land in the amended commit.
    let mut paths: Vec<&str> = preview.changes.iter().map(|change| change.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["committed.txt", "staged-now.txt"]);
    assert_eq!(preview.staged_paths, ["staged-now.txt"]);
    assert!(!preview.truncated);
    // Nothing moved: the commit is still there and the index still holds only the new file.
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "2");
    assert_eq!(
        repository.git(&["diff", "--cached", "--name-only"]).await,
        "staged-now.txt"
    );
}

#[tokio::test]
async fn previews_a_root_commit_against_the_empty_tree() {
    let repository = repository().await;
    stage(&repository, "first.txt", "first\n").await;
    committed(&repository, "root commit").await;

    let preview = amend_preview(&repository).await;
    assert_eq!(preview.parent_id, None);
    assert_eq!(preview.changes.len(), 1);
    assert_eq!(preview.changes[0].path, "first.txt");
    assert_eq!(preview.changes[0].status, RepositoryCommitChangeStatus::Added);
}

#[tokio::test]
async fn refuses_an_amend_preview_before_the_first_commit() {
    let repository = repository().await;
    stage(&repository, "file.txt", "one\n").await;
    let error = read_amend_changes(&*repository.runner, &input(&repository).await)
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<AmendUnavailableError>().is_some());
    assert_eq!(error.to_string(), "This branch has no commit to amend.");
}

#[tokio::test]
async fn caps_an_amend_preview_at_the_contracts_limit() {
    let repository = TempRepo::with_commit().await;
    let runner = Scripted::new(&repository, |args| {
        (args[0] == "diff-index").then(|| {
            let stdout: String = (0..10_001)
                .map(|index| format!(":000000 100644 {} {} A\0file-{index}\0", "0".repeat(40), "1".repeat(40)))
                .collect();
            Ok(CommandResult {
                stdout: stdout.into_bytes(),
                ..CommandResult::default()
            })
        })
    });
    let preview = read_amend_changes(&runner, &input(&repository).await).await.unwrap();
    assert_eq!(preview.changes.len(), 10_000);
    assert!(preview.truncated);
}

// How Git is run, and how its failures are told apart.

#[tokio::test]
async fn passes_the_requested_options_and_the_message_through_standard_input() {
    use RepositorySigningMode::{Gpg, Inherit, Unsigned};
    let plain = ["commit", "--cleanup=whitespace", "--file=-"];
    let gpg = ["-c", "gpg.format=openpgp", "commit", "--cleanup=whitespace", "--file=-"];
    let cases: [(Option<RepositorySigningMode>, bool, bool, Vec<&str>); 6] = [
        (None, false, false, plain.to_vec()),
        (Some(Inherit), false, false, plain.to_vec()),
        (Some(Gpg), false, false, [&gpg[..], &["--gpg-sign"]].concat()),
        (Some(Unsigned), false, false, [&plain[..], &["--no-gpg-sign"]].concat()),
        (
            Some(Gpg),
            true,
            true,
            [&gpg[..], &["--gpg-sign", "--amend", "--no-verify"]].concat(),
        ),
        (None, true, true, [&plain[..], &["--amend", "--no-verify"]].concat()),
    ];
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    let input = input(&repository).await;
    let snapshot = context(&repository).await.snapshot;
    for (signing, amend, skip_hooks, expected) in cases {
        let runner = Scripted::commit(&repository, || Ok(CommandResult::default()));
        let mut request = request("Subject", &snapshot);
        (request.signing, request.amend, request.skip_hooks) = (signing, amend, skip_hooks);
        request.body = "Body".into();
        let observed = Mutex::new(Vec::new());
        let on_command = |args: &[String]| observed.lock().unwrap().push(args.to_vec());
        let cancel = CancellationToken::new();
        commit_changes(&runner, &input, &request, Some(cancel.clone()), Some(&on_command))
            .await
            .unwrap();
        let commits = runner.commits();
        let [(args, options)] = commits.as_slice() else {
            panic!("one commit command");
        };
        assert_eq!(args, &expected);
        assert_eq!(*observed.lock().unwrap(), std::slice::from_ref(args));
        assert_eq!(options.stdin.as_deref(), Some(&b"Subject\n\nBody\n"[..]));
        assert_eq!(options.timeout_ms, Some(120_000));
        assert_eq!(options.max_output_bytes, Some(1024 * 1024));
        assert!(options.env.is_empty());
        cancel.cancel();
        assert!(options.cancel.as_ref().unwrap().is_cancelled());
    }
}

#[tokio::test]
async fn does_not_announce_a_command_it_refuses_to_run() {
    let repository = TempRepo::with_commit().await;
    let announced = AtomicBool::new(false);
    let on_command = |_: &[String]| announced.store(true, Ordering::SeqCst);
    let input = input(&repository).await;
    let snapshot = context(&repository).await.snapshot;
    let result = commit_changes(
        &*repository.runner,
        &input,
        &request("Nothing", &snapshot),
        None,
        Some(&on_command),
    )
    .await
    .unwrap();
    assert_eq!(failure(result.result).0, Reason::NothingStaged);
    let stale = commit_changes(
        &*repository.runner,
        &input,
        &request("Stale", &"0".repeat(64)),
        None,
        Some(&on_command),
    )
    .await;
    assert!(stale.is_err());
    assert!(!announced.load(Ordering::SeqCst));
}

async fn failing_commit(
    repository: &TempRepo,
    change: impl FnOnce(&mut RepositoryCommitRequest),
    error: impl Fn() -> Error + Send + Sync + 'static,
) -> Result<RepositoryCommitResult> {
    let runner = Scripted::commit(repository, move || Err(error()));
    commit_through(&runner, repository, "Subject", change).await
}

/// What a stopped `git commit` ends with.
fn stops_of_git() -> [Error; 3] {
    [
        GitError::Cancelled.into(),
        GitError::Timeout.into(),
        GitError::OutputLimit(OutputStream::Stdout).into(),
    ]
}

#[tokio::test]
async fn a_commit_that_was_stopped_before_it_was_made_says_so() {
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    let [cancelled, timeout, flooded] =
        stops_of_git().map(|error| failing_commit(&repository, |_| {}, move || error_again(&error)));
    assert!(cancelled.await.unwrap_err().is_cancelled());
    assert_eq!(
        failure(timeout.await.unwrap()),
        (
            Reason::Other,
            "Git took too long and was stopped, so nothing was committed. A hook or a signing program may be waiting \
             for an answer."
                .to_owned(),
            String::new(),
            false
        )
    );
    let (reason, message, ..) = failure(flooded.await.unwrap());
    assert_eq!(reason, Reason::Other);
    assert!(message.ends_with("so nothing was committed."), "{message}");
}

#[tokio::test]
async fn a_stopped_commit_is_left_open_when_the_current_commit_cannot_be_read() {
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    for error in stops_of_git() {
        let runner = Scripted::new(&repository, move |args| {
            if is_commit(args) {
                return Some(Err(error_again(&error)));
            }
            (args[0] == "rev-list" && args[1] == "--parents").then(|| Err(GitError::Timeout.into()))
        });
        let result = commit_through(&runner, &repository, "Subject", |_| {}).await.unwrap();
        assert_eq!(
            failure(result).1,
            "Git was stopped before it reported the result. Refresh the repository to see whether the commit was created."
        );
    }
}

#[tokio::test]
async fn a_commit_that_exists_is_reported_however_git_ended() {
    let failed = command_failure("", "fatal: cannot store reflog: No space left on device");
    for (error, note) in stops_of_git().into_iter().chain([failed]).zip([
        "It existed already when Git was stopped.",
        "Git took too long to finish after that and was stopped.",
        "After that, Git or a hook printed more than can be read and was stopped.",
        "Git reported a problem after that. The disk is full. Free some space and try again.",
    ]) {
        // The first commit of a branch, one on top of it, and an amend.
        let repository = repository().await;
        let runner = InterferingRunner::transforming(repository.runner.clone(), move |args, result| {
            if is_commit(args) {
                result.unwrap();
                return Err(error_again(&error));
            }
            result
        });
        for (index, amend) in [false, false, true].into_iter().enumerate() {
            stage(&repository, "file.txt", &format!("{index}\n")).await;
            let input = input(&repository).await;
            let snapshot = read_commit_context(&runner, &input).await.unwrap().snapshot;
            let mut request = request("Made", &snapshot);
            request.amend = amend;
            let outcome = commit_changes(&runner, &input, &request, None, None).await.unwrap();
            assert_eq!(committed_id(&outcome.result), repository.head().await);
            assert_eq!(outcome.notes, [note]);
        }
        assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "2");
    }
}

/// The commit of another program is not taken for the one that failed.
#[tokio::test]
async fn a_commit_that_somebody_else_made_meanwhile_is_not_reported_as_this_one() {
    let repository = TempRepo::with_commit().await;
    let before = repository.head().await;
    repository.commit_file("other.txt", "other\n", "other").await;
    let made = async |before, amend| {
        made_commit(&*repository.runner, &repository.path, before, amend)
            .await
            .unwrap()
    };
    assert!(made(Some(before.as_str()), false).await);
    assert!(!made(Some(before.as_str()), true).await);
    let elsewhere = "1".repeat(40);
    assert!(!made(Some(elsewhere.as_str()), false).await);
}

#[tokio::test]
async fn tells_the_causes_of_a_failed_commit_apart() {
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    for (stderr, reason, message, can_skip_hooks) in [
        (
            "error: gpg failed to sign the data",
            Reason::Signing,
            "Signing failed or was cancelled. Check the configured key and native GPG agent before retrying.",
            false,
        ),
        (
            "Author identity unknown\n\n*** Please tell me who you are.",
            Reason::Identity,
            "Git needs an author identity. Configure user.name and user.email for this repository.",
            false,
        ),
        (
            "Aborting commit due to empty commit message.",
            Reason::EmptyMessage,
            "Git rejected the commit message as empty.",
            false,
        ),
        (
            "error: Committing is not possible because you have unmerged files.",
            Reason::Conflicts,
            "Git cannot commit while the repository has unmerged files.",
            false,
        ),
        (
            "nothing to commit, working tree clean",
            Reason::NothingStaged,
            "Git found nothing staged to commit.",
            false,
        ),
        (
            "The 'pre-commit' hook failed",
            Reason::Hook,
            "A commit hook stopped the commit. Its output is shown below.",
            true,
        ),
        (
            "fatal: could not open webhooks.txt",
            Reason::Other,
            "Git could not complete the commit.",
            false,
        ),
    ] {
        let result = failing_commit(&repository, |_| {}, move || command_failure("", stderr))
            .await
            .unwrap();
        assert_eq!(
            failure(result),
            (reason, message.to_owned(), stderr.to_owned(), can_skip_hooks)
        );
    }
    // Skipping hooks removes the hook as an explanation.
    let skipped = failing_commit(
        &repository,
        |request| request.skip_hooks = true,
        || command_failure("", "The 'pre-commit' hook failed"),
    )
    .await
    .unwrap();
    let (reason, _, _, can_skip_hooks) = failure(skipped);
    assert_eq!((reason, can_skip_hooks), (Reason::Other, false));
}

#[tokio::test]
async fn withholds_output_whenever_a_signing_program_may_have_written_it() {
    let repository = TempRepo::with_commit().await;
    stage(&repository, "file.txt", "two\n").await;
    repository.git(&["config", "commit.gpgsign", "true"]).await;
    assert!(context(&repository).await.signing);
    let failure_with = |signing: Option<RepositorySigningMode>| {
        failing_commit(
            &repository,
            move |request| request.signing = signing,
            || command_failure("stdout", "stderr"),
        )
    };
    let (_, message, output, _) = failure(failure_with(None).await.unwrap());
    assert_eq!(
        message,
        "Git could not complete the signed commit. Check the configured key and native GPG agent, then retry."
    );
    assert_eq!(output, "");
    let (.., output, _) = failure(failure_with(Some(RepositorySigningMode::Unsigned)).await.unwrap());
    assert_eq!(output, "stdout\nstderr");
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    let (.., output, _) = failure(failure_with(Some(RepositorySigningMode::Gpg)).await.unwrap());
    assert_eq!(output, "");
}

#[test]
fn output_is_bounded_inert_text_without_credentials() {
    assert_eq!(display_output(" \n", "\n"), "");
    assert_eq!(display_output("out\n", "\nerr\n"), "out\nerr");
    assert_eq!(
        display_output(
            "\u{1b}[31mred\u{1b}[0m\u{7}\ttab\r\nhttps://user:secret@example.test/x",
            ""
        ),
        "red\ttab\r\nhttps://<redacted>@example.test/x"
    );
    let exact = "\u{e4}".repeat(64 * 1024);
    assert_eq!(display_output(&exact, ""), exact);
    let long = display_output(&format!("a{}", "\u{1f600}".repeat(64 * 1024)), "");
    assert!(long.ends_with("\n\u{2026} output truncated."));
    // The bound falls inside a surrogate pair, so one more unit is given up.
    assert_eq!(utf16_len(&long), 64 * 1024 - 1);
}

// The contract.

#[test]
fn commit_requests_follow_the_contract() {
    let valid = json!({
        "id": repository_id(),
        "subject": "Subject",
        "body": "",
        "amend": false,
        "snapshot": "a".repeat(64),
        "skipHooks": false,
    });
    let parse = |change: &dyn Fn(&mut serde_json::Value)| -> std::result::Result<(), String> {
        let mut value = valid.clone();
        change(&mut value);
        let request: RepositoryCommitRequest = serde_json::from_value(value).map_err(|error| error.to_string())?;
        request.validate().map_err(|invalid| invalid.0.to_owned())
    };
    assert_eq!(parse(&|_| {}), Ok(()));
    for mode in ["inherit", "gpg", "unsigned"] {
        assert_eq!(parse(&|value| value["signing"] = json!(mode)), Ok(()));
    }
    assert_eq!(
        parse(&|value| value["subject"] = json!("\u{e4}".repeat(16_384))),
        Ok(())
    );
    let refused: [&dyn Fn(&mut serde_json::Value); 9] = [
        &|value| value["signing"] = json!(null),
        &|value| value["signing"] = json!("ssh"),
        &|value| value["id"] = json!("not-a-repository"),
        &|value| value["snapshot"] = json!("short"),
        &|value| value["subject"] = json!("x".repeat(16_385)),
        &|value| value["body"] = json!("x".repeat(262_145)),
        &|value| value["amend"] = json!(null),
        &|value| value["extra"] = json!(1),
        &|value| {
            value.as_object_mut().unwrap().remove("skipHooks");
        },
    ];
    for (index, change) in refused.iter().enumerate() {
        assert!(parse(change).is_err(), "case {index}");
    }
}

#[tokio::test]
async fn the_futures_can_run_on_any_thread() {
    fn assert_send<T: Send>(_: &T) {}
    let repository = TempRepo::init().await;
    let input = input(&repository).await;
    let request = request("Subject", "");
    assert_send(&read_commit_context(&*repository.runner, &input));
    assert_send(&read_amend_changes(&*repository.runner, &input));
    assert_send(&commit_changes(&*repository.runner, &input, &request, None, None));
}

// Signing.

async fn signing_input(f: &SigningFixture) -> CommitContextInput {
    CommitContextInput {
        repository_id: f.repository_id.clone(),
        ..input_in(&*f.runner, &f.cwd).await
    }
}

async fn signed_commit(
    f: &SigningFixture,
    subject: &str,
    amend: bool,
    signing: RepositorySigningMode,
    cancel: Option<CancellationToken>,
) -> Result<RepositoryCommitResult> {
    let input = signing_input(f).await;
    let context = context_of(&*f.runner, &input).await;
    let request = RepositoryCommitRequest {
        id: f.repository_id.clone(),
        signing: Some(signing),
        amend,
        ..request(subject, &context.snapshot)
    };
    let result = commit_changes(&*f.runner, &input, &request, cancel, None).await?.result;
    sample("repositoryCommitRequestSchema", &request);
    sample("repositoryCommitResultSchema", &result);
    Ok(result)
}

async fn signature_of_head(f: &SigningFixture) -> (RepositorySignatureStatus, Option<String>) {
    let request = RepositoryVerifySignatureRequest {
        id: f.repository_id.clone(),
        object_id: f.run(&["rev-parse", "HEAD"]).await,
        kind: SignedObjectKind::Commit,
    };
    let signature = verify_signature(&*f.runner, &f.cwd, &request).await.unwrap();
    (signature.status, signature.fingerprint)
}

fn output_of(result: &RepositoryCommitResult) -> &str {
    match result {
        RepositoryCommitResult::Committed { output, .. } | RepositoryCommitResult::Failed { output, .. } => output,
    }
}

#[tokio::test]
async fn signs_and_amends_commits_with_the_configured_key() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    let valid = (RepositorySignatureStatus::Valid, Some(f.fingerprint.clone()));
    std::fs::write(f.cwd.join("file.txt"), "signed content\n").unwrap();
    f.run(&["add", "."]).await;
    // An explicit GPG signature does not depend on the format configured for other signatures.
    f.run(&["config", "gpg.format", "ssh"]).await;
    let signed = signed_commit(&f, "Signed commit", false, RepositorySigningMode::Gpg, None)
        .await
        .unwrap();
    f.run(&["config", "--unset", "gpg.format"]).await;
    committed_id(&signed);
    assert_eq!(output_of(&signed), "");
    assert_eq!(signature_of_head(&f).await, valid);

    let amended = signed_commit(&f, "Signed amend", true, RepositorySigningMode::Gpg, None)
        .await
        .unwrap();
    assert!(matches!(
        amended,
        RepositoryCommitResult::Committed { amended: true, .. }
    ));
    assert_eq!(f.run(&["log", "-1", "--format=%s"]).await, "Signed amend");
    assert_eq!(signature_of_head(&f).await, valid);

    // The inherited default signs too, and its output is withheld the same way.
    f.run(&["config", "commit.gpgsign", "true"]).await;
    let inherited = signed_commit(&f, "Inherited", true, RepositorySigningMode::Inherit, None)
        .await
        .unwrap();
    committed_id(&inherited);
    assert_eq!(output_of(&inherited), "");
    assert_eq!(signature_of_head(&f).await, valid);
}

#[tokio::test]
async fn reports_unavailable_signing_keys_without_changing_head_or_index_or_disclosing_signer_output() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    f.run(&["config", "user.signingkey", &"0".repeat(40)]).await;
    std::fs::write(f.cwd.join("file"), "staged").unwrap();
    f.run(&["add", "."]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    let tree = f.run(&["write-tree"]).await;
    let refused = signed_commit(&f, "Failure", false, RepositorySigningMode::Gpg, None)
        .await
        .unwrap();
    assert_eq!(
        failure(refused),
        (
            Reason::Signing,
            "Signing failed or was cancelled. Check the configured key and native GPG agent before retrying."
                .to_owned(),
            String::new(),
            false
        )
    );
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, head);
    assert_eq!(f.run(&["write-tree"]).await, tree);

    f.run(&["config", "commit.gpgsign", "true"]).await;
    let unsigned = signed_commit(&f, "Failure", false, RepositorySigningMode::Unsigned, None)
        .await
        .unwrap();
    committed_id(&unsigned);
    assert_eq!(signature_of_head(&f).await.0, RepositorySignatureStatus::Unsigned);
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_a_running_signing_process_while_preserving_staged_work() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    let program = f.root().join("waiting-signer.sh");
    let marker = f.root().join("started");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf 'PRIVATE-PASSPHRASE' >&2\nprintf started > '{}'\nsleep 120\n",
            marker.display()
        ),
    )
    .unwrap();
    set_mode(&program, 0o700);
    f.run(&["config", "gpg.program", &program.to_string_lossy()]).await;
    std::fs::write(f.cwd.join("file"), "staged").unwrap();
    f.run(&["add", "."]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    let cancel = CancellationToken::new();
    let (outcome, ()) = tokio::join!(
        signed_commit(&f, "Cancelled", false, RepositorySigningMode::Gpg, Some(cancel.clone())),
        async {
            eventually("the signer", || {
                std::fs::read_to_string(&marker).is_ok_and(|text| text == "started")
            })
            .await;
            cancel.cancel();
        }
    );
    let error = outcome.unwrap_err();
    assert!(error.is_cancelled());
    assert!(!format!("{error:?}").contains("PRIVATE-PASSPHRASE"));
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, head);
    assert_eq!(f.run(&["diff", "--cached", "--name-only"]).await, "file");
    // The stopped Git left no lock behind: the same work can be committed at once.
    let retried = signed_commit(&f, "Retried", false, RepositorySigningMode::Unsigned, None)
        .await
        .unwrap();
    committed_id(&retried);
}

#[cfg(unix)]
#[tokio::test]
async fn uses_the_native_agent_with_a_protected_key_and_keeps_pinentry_cancellation_out_of_the_output() {
    let Some(f) = SigningFixture::create_protected().await else {
        return;
    };
    let perform = |cancel| signed_commit(&f, "Protected signature", false, RepositorySigningMode::Gpg, cancel);
    std::fs::write(f.cwd.join("file"), "protected content\n").unwrap();
    f.run(&["add", "."]).await;
    f.kill_agent();
    let result = perform(None).await.unwrap();
    committed_id(&result);
    assert_eq!(output_of(&result), "");
    assert!(f.pinentry_started());
    assert_eq!(signature_of_head(&f).await.0, RepositorySignatureStatus::Valid);

    std::fs::write(f.cwd.join("file"), "retained staged content\n").unwrap();
    f.run(&["add", "."]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    let tree = f.run(&["write-tree"]).await;
    f.kill_agent();
    f.set_pinentry_mode("cancel");
    let (reason, _, output, can_skip_hooks) = failure(perform(None).await.unwrap());
    assert_eq!((reason, output.as_str(), can_skip_hooks), (Reason::Signing, "", false));
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, head);
    assert_eq!(f.run(&["write-tree"]).await, tree);

    f.kill_agent();
    f.set_pinentry_mode("wait");
    std::fs::remove_file(f.gnupg.join("pinentry-started")).unwrap();
    let cancel = CancellationToken::new();
    let (outcome, ()) = tokio::join!(perform(Some(cancel.clone())), async {
        eventually("the pinentry", || f.pinentry_started()).await;
        cancel.cancel();
    });
    assert!(outcome.unwrap_err().is_cancelled());
    f.kill_agent();
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, head);
    assert_eq!(f.run(&["write-tree"]).await, tree);
}
