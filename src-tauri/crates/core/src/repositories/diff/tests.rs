use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::error::{GitCommandError, GitError, OutputStream};
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::ipc::validate::Invalid;
use crate::repositories::image_diff::fixtures::{png_fixture, svg_fixture};
use crate::repositories::image_diff::RepositoryImageSide;
use crate::repositories::working_tree::RepositoryWorkingChanges;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

use RepositoryWorkingChangeArea::{Ignored, Staged, Unstaged, Untracked};

fn repository_id() -> String {
    format!("repo-{}", "f".repeat(64))
}

fn working(area: RepositoryWorkingChangeArea, path: &str) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Working {
        area,
        path: path.to_owned(),
        previous_path: None,
    }
}

fn commit_target(commit_id: &str, path: &str) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Commit {
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
        previous_path: None,
    }
}

fn amend(path: &str) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Amend {
        path: path.to_owned(),
        previous_path: None,
    }
}

fn input(repository: &TempRepo, target: RepositoryDiffTarget) -> ReadRepositoryDiffInput {
    ReadRepositoryDiffInput::new(repository_id(), &repository.path, target)
}

/// A request that no test lets reach a real repository.
fn detached(target: RepositoryDiffTarget) -> ReadRepositoryDiffInput {
    ReadRepositoryDiffInput::new(repository_id(), "/unused-disposable-target", target)
}

async fn read(repository: &TempRepo, input: ReadRepositoryDiffInput) -> RepositoryDiff {
    let diff = read_repository_diff(&*repository.runner, input).await.unwrap();
    sample("repositoryDiffSchema", &diff);
    sample("repositoryDiffTargetSchema", &diff.target);
    diff
}

async fn diff(repository: &TempRepo, target: RepositoryDiffTarget) -> RepositoryDiff {
    read(repository, input(repository, target)).await
}

async fn everything(repository: &TempRepo) -> RepositoryWorkingChanges {
    read_working_changes(
        &*repository.runner,
        ReadWorkingChangesInput::new(repository_id(), &repository.path)
            .untracked(true)
            .ignored(true),
    )
    .await
    .unwrap()
}

fn is_snapshot_token(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn succeeded(stdout: impl Into<Vec<u8>>) -> Result<CommandResult> {
    Ok(CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: 0,
    })
}

fn failed(exit_code: i32, stdout: impl Into<Vec<u8>>) -> Error {
    GitError::Command(Box::new(GitCommandError {
        args: Vec::new(),
        exit_code: Some(exit_code),
        signal: None,
        stdout: stdout.into(),
        stderr: String::from("fatal: scripted"),
    }))
    .into()
}

type Step = Box<dyn Fn(&[String], &RunOptions) -> Result<CommandResult> + Send + Sync>;

/// Answers the commands it is asked to run one after the other, each from its own step, and
/// records them. A command beyond the last step fails the test.
struct Sequence {
    steps: Mutex<VecDeque<Step>>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Sequence {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(args, _)| args.clone())
            .collect()
    }
}

fn step(answer: impl Fn(&[String], &RunOptions) -> Result<CommandResult> + Send + Sync + 'static) -> Step {
    Box::new(answer)
}

fn answer(stdout: impl Into<Vec<u8>>) -> Step {
    let stdout = stdout.into();
    step(move |_, _| succeeded(stdout.clone()))
}

fn failure(error: impl Fn() -> Error + Send + Sync + 'static) -> Step {
    step(move |_, _| Err(error()))
}

/// Cancels `controller` and fails as a Git process stopped by its own token does. The command
/// must have been given that token.
fn cancelled_by(controller: &CancellationToken) -> Step {
    let controller = controller.clone();
    step(move |_, options| {
        let token = options.cancel.as_ref().expect("the command carries the token");
        assert!(!token.is_cancelled());
        controller.cancel();
        assert!(token.is_cancelled(), "the command carries the owner's token");
        Err(GitError::Cancelled.into())
    })
}

#[async_trait]
impl GitRun for Sequence {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected command {args:?}"));
        let result = step(args, &options);
        self.calls.lock().unwrap().push((args.to_vec(), options));
        result
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

/// Runs real Git, records every command, and keeps the output of the last `status`.
struct Observing {
    inner: Arc<GitRunner>,
    status_output: Mutex<String>,
    status_runs: Mutex<Vec<f64>>,
    extra_env: Vec<(&'static str, &'static str)>,
}

impl Observing {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: repository.runner.clone(),
            status_output: Mutex::new(String::new()),
            status_runs: Mutex::new(Vec::new()),
            extra_env: Vec::new(),
        }
    }

    fn status_output(&self) -> String {
        self.status_output.lock().unwrap().clone()
    }
}

#[async_trait]
impl GitRun for Observing {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], mut options: RunOptions) -> Result<CommandResult> {
        for (name, value) in &self.extra_env {
            options = options.env(name, *value);
        }
        let started = std::time::Instant::now();
        let result = self.inner.run(args, options).await?;
        if args.iter().any(|argument| argument == "status") {
            *self.status_output.lock().unwrap() = result.text();
            self.status_runs
                .lock()
                .unwrap()
                .push(started.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(result)
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn message(error: &Error) -> String {
    error.to_string()
}

// ---------------------------------------------------------------------------------------------
// tests/unit/diff-service.test.ts
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_only_the_needed_visibility_while_preserving_rename_snapshots_and_untracked_and_ignored_diffs() {
    let repository = TempRepo::init().await;
    repository.write("old name.txt", "base\n");
    repository.write(".gitignore", "*.cache\n");
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository.git(&["mv", "old name.txt", "new name.txt"]).await;
    repository.write("new name.txt", "changed\n");
    repository.write("untracked.txt", "new\n");
    repository.write("ignored.cache", "cached\n");
    let full = everything(&repository).await;
    let runner = Observing::new(&repository);
    for area in [Staged, Unstaged, Untracked, Ignored] {
        let change = &full.area(area)[0];
        let target = change.target();
        let diff = read_repository_diff(&runner, input(&repository, target.clone().into()))
            .await
            .unwrap();
        sample("repositoryDiffSchema", &diff);
        assert_eq!(
            diff.snapshot,
            Some(
                create_working_snapshot(&repository.path, &target, change)
                    .await
                    .unwrap()
            )
        );
        assert_eq!(diff.state, RepositoryDiffState::Text);
        let expected = match area {
            Staged => "rename from old name.txt",
            Unstaged => "+changed",
            Untracked => "+new",
            Ignored => "+cached",
        };
        assert!(diff.content.contains(expected), "{area:?}: {}", diff.content);
        let status_output = runner.status_output();
        match area {
            Staged | Unstaged => {
                assert_eq!(change.previous_path.as_deref(), Some("old name.txt"));
                assert!(!status_output.contains("? untracked.txt"));
                assert!(!status_output.contains("! ignored.cache"));
            }
            Untracked => {
                assert!(status_output.contains("? untracked.txt"));
                assert!(!status_output.contains("! ignored.cache"));
            }
            Ignored => assert!(status_output.contains("! ignored.cache")),
        }
    }
    assert_eq!(
        repository.git(&["diff", "--cached", "--name-status"]).await,
        "R100\told name.txt\tnew name.txt"
    );
}

#[tokio::test]
async fn cancels_the_status_scan_before_reading_a_working_file_diff() {
    let controller = CancellationToken::new();
    let runner = Sequence::new(vec![cancelled_by(&controller)]);
    let error = read_repository_diff(
        &runner,
        detached(working(Unstaged, "file.txt")).cancel(Some(controller.clone())),
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(runner.count(), 1);
}

async fn preserves_unstaged_submodule_diffs_and_snapshots(state: &str) {
    let repository = TempRepo::init().await;
    let source = repository.sibling("source");
    std::fs::create_dir(&source).unwrap();
    repository
        .git_in(&source, &["init", "--quiet", "--initial-branch=main"])
        .await;
    std::fs::write(source.join("tracked.txt"), "base\n").unwrap();
    repository.git_in(&source, &["add", "."]).await;
    let author = ["-c", "user.name=Diff Author", "-c", "user.email=diff@example.test"];
    let committed = |message: &'static str| [&author[..], &["commit", "--quiet", "-m", message]].concat();
    repository.git_in(&source, &committed("child")).await;
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            "--",
            source.to_str().unwrap(),
            "module",
        ])
        .await;
    repository.git(&["commit", "--quiet", "-m", "parent"]).await;
    if state == "staged" {
        let child = repository.path.join("module");
        std::fs::write(child.join("tracked.txt"), "advanced\n").unwrap();
        repository.git_in(&child, &["add", "tracked.txt"]).await;
        repository.git_in(&child, &committed("advance child")).await;
        repository.git(&["add", "module"]).await;
    }
    repository.write("module/untracked.txt", "new\n");
    if state == "mixed" {
        repository.write("module/tracked.txt", "changed\n");
    }
    if state == "renamed" {
        repository.git(&["mv", "module", "renamed-module"]).await;
    }
    let path = if state == "renamed" { "renamed-module" } else { "module" };
    let full = everything(&repository).await;
    let change = full.unstaged.iter().find(|candidate| candidate.path == path).unwrap();
    assert_eq!(change.old_mode.as_deref(), Some("160000"));
    assert_eq!(change.new_mode.as_deref(), Some("160000"));
    let target = RepositoryWorkingChangeTarget {
        area: Unstaged,
        path: path.to_owned(),
        previous_path: change.previous_path.clone(),
    };
    let expected_snapshot = create_working_snapshot(&repository.path, &target, change)
        .await
        .unwrap();
    let diff = diff(&repository, target.clone().into()).await;
    assert_eq!(diff.state, RepositoryDiffState::Text);
    assert_eq!(diff.snapshot, Some(expected_snapshot));
    if state == "mixed" {
        assert!(diff.content.contains("-dirty"), "{}", diff.content);
    } else {
        assert_eq!(diff.content, "");
    }
    if state == "renamed" || state == "staged" {
        let staged_change = full.staged.iter().find(|candidate| candidate.path == path).unwrap();
        let staged_target = RepositoryWorkingChangeTarget {
            area: Staged,
            ..target.clone()
        };
        let staged = read(&repository, input(&repository, staged_target.clone().into())).await;
        assert_eq!(
            staged.snapshot,
            Some(
                create_working_snapshot(&repository.path, &staged_target, staged_change)
                    .await
                    .unwrap()
            )
        );
    }
    assert_eq!(repository.read(&format!("{path}/untracked.txt")), "new\n");
}

#[tokio::test]
async fn preserves_unstaged_submodule_diffs_and_snapshots_with_untracked_child_changes() {
    preserves_unstaged_submodule_diffs_and_snapshots("untracked").await;
}

#[tokio::test]
async fn preserves_unstaged_submodule_diffs_and_snapshots_with_mixed_child_changes() {
    preserves_unstaged_submodule_diffs_and_snapshots("mixed").await;
}

#[tokio::test]
async fn preserves_unstaged_submodule_diffs_and_snapshots_with_renamed_child_changes() {
    preserves_unstaged_submodule_diffs_and_snapshots("renamed").await;
}

#[tokio::test]
async fn preserves_unstaged_submodule_diffs_and_snapshots_with_staged_child_changes() {
    preserves_unstaged_submodule_diffs_and_snapshots("staged").await;
}

#[tokio::test]
async fn keeps_missing_unstaged_targets_rejected_after_a_fresh_untracked_aware_status_read() {
    let repository = TempRepo::init().await;
    repository.write("untracked.txt", "new\n");
    let error = read_repository_diff(
        &*repository.runner,
        input(&repository, working(Unstaged, "untracked.txt")),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<RevisionPathError>(),
        Some(&RevisionPathError(String::from(
            "That file is no longer in the selected working-tree changes. Refresh and try again."
        )))
    );
    assert!(message(&error).contains("no longer in the selected working-tree changes"));
}

#[tokio::test]
async fn propagates_cancellation_to_the_untracked_aware_submodule_fallback() {
    let controller = CancellationToken::new();
    let runner = Sequence::new(vec![answer(""), cancelled_by(&controller)]);
    let error = read_repository_diff(
        &runner,
        detached(working(Unstaged, "module")).cancel(Some(controller.clone())),
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(runner.count(), 2);
    // The first scan leaves untracked files out; only the recheck lists them.
    let untracked: Vec<bool> = runner
        .commands()
        .iter()
        .map(|args| {
            assert!(args.contains(&"status".to_owned()));
            assert!(!args.iter().any(|argument| argument.starts_with("--ignored")));
            args.contains(&"--untracked-files=all".to_owned())
        })
        .collect();
    assert_eq!(untracked, [false, true]);
}

#[tokio::test]
async fn reads_the_status_once_for_an_ordinary_change_and_scans_only_the_area_of_the_target() {
    let repository = TempRepo::init().await;
    repository.write("new.txt", "new\n");
    let object = "3e757656cf36eca53338e520d134963a44f793f8";
    let tracked = format!("1 MM N... 100644 100644 100644 {object} {object} new.txt\0");
    for (area, status, untracked, ignored) in [
        (Staged, tracked.as_str(), false, false),
        (Unstaged, tracked.as_str(), false, false),
        (Untracked, "? new.txt\0", true, false),
        // Git lists ignored files only together with untracked ones.
        (Ignored, "! new.txt\0", true, true),
    ] {
        let runner = Sequence::new(vec![answer(status), answer("")]);
        let diff = read_repository_diff(&runner, input(&repository, working(area, "new.txt")))
            .await
            .unwrap();
        assert_eq!(diff.state, RepositoryDiffState::Text, "{area:?}");
        let commands = runner.commands();
        assert_eq!(commands.len(), 2, "{area:?}");
        assert_eq!(
            commands[0].contains(&"--untracked-files=all".to_owned()),
            untracked,
            "{area:?}"
        );
        assert_eq!(
            commands[0].iter().any(|argument| argument.starts_with("--ignored")),
            ignored,
            "{area:?}"
        );
        assert_eq!(commands[1][0], "diff");
    }
    // A staged target that is gone is not looked for a second time.
    let runner = Sequence::new(vec![answer("")]);
    let error = read_repository_diff(&runner, input(&repository, working(Staged, "new.txt")))
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<RevisionPathError>().is_some());
    // A submodule is read again with untracked files, whatever its area.
    let gitlink = format!("1 M. S... 160000 160000 160000 {object} {object} new.txt\0");
    let runner = Sequence::new(vec![answer(gitlink.clone()), answer(gitlink), answer("")]);
    read_repository_diff(&runner, input(&repository, working(Staged, "new.txt")))
        .await
        .unwrap();
    let commands = runner.commands();
    assert_eq!(commands.len(), 3);
    assert!(commands[0].contains(&"--untracked-files=no".to_owned()));
    assert!(commands[1].contains(&"--untracked-files=all".to_owned()));
    assert_eq!(commands[2][0], "diff");
}

#[tokio::test]
async fn cancels_the_bounded_git_read_when_its_owner_cancels_a_large_diff() {
    let controller = CancellationToken::new();
    let runner = Sequence::new(vec![answer(""), cancelled_by(&controller)]);
    let request = detached(commit_target(&"a".repeat(40), "large.txt"))
        .options(RepositoryDiffOptions {
            load_large: Some(true),
            ..RepositoryDiffOptions::default()
        })
        .cancel(Some(controller.clone()));
    let error = read_repository_diff(&runner, request).await.unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(runner.count(), 2);
}

fn context(lines: u8) -> RepositoryDiffOptions {
    RepositoryDiffOptions {
        context_lines: Some(lines),
        ..RepositoryDiffOptions::default()
    }
}

fn numbered(count: usize, prefix: &str, first: usize) -> String {
    (0..count)
        .map(|index| format!("{prefix} {}\n", index + first))
        .collect()
}

#[tokio::test]
async fn changes_context_and_exposes_the_full_file_while_large_diffs_require_an_explicit_bounded_load() {
    let repository = TempRepo::init().await;
    let base = numbered(80, "line", 1);
    repository.commit_file("file.txt", &base, "base").await;
    repository.write("file.txt", base.replace("line 40\n", "changed 40\n"));
    let target = || working(Unstaged, "file.txt");
    let with = |options: RepositoryDiffOptions| read(&repository, input(&repository, target()).options(options));
    let narrow = with(context(0)).await;
    let wide = with(context(6)).await;
    let entire = with(RepositoryDiffOptions {
        entire_file: Some(true),
        ..RepositoryDiffOptions::default()
    })
    .await;
    assert!(!narrow.content.contains("\n line 39\n"));
    assert!(wide.content.contains("line 34"));
    assert!(entire.content.contains("line 80"));
    assert_eq!(entire.snapshot, narrow.snapshot);
    // The whole file wins over a number of lines.
    let both = with(RepositoryDiffOptions {
        entire_file: Some(true),
        context_lines: Some(0),
        ..RepositoryDiffOptions::default()
    })
    .await;
    assert_eq!(both.content, entire.content);

    repository.write("file.txt", numbered(60_000, "new line", 0));
    let refused = diff(&repository, target()).await;
    assert_eq!(refused.state, RepositoryDiffState::TooLarge);
    assert_eq!(refused.content, "");
    assert_eq!(refused.byte_length, None);
    assert_eq!(
        refused.message.as_deref(),
        Some("This diff is too large to display inline.")
    );
    assert!(refused.snapshot.as_deref().is_some_and(is_snapshot_token));
    let loaded = with(RepositoryDiffOptions {
        load_large: Some(true),
        ..RepositoryDiffOptions::default()
    })
    .await;
    assert_eq!(loaded.state, RepositoryDiffState::Text);
    assert!(loaded.content.contains("+new line 59999"));
    assert_eq!(loaded.byte_length, Some(loaded.content.len() as u32));
    assert_eq!(loaded.snapshot, refused.snapshot);
}

#[tokio::test]
async fn diffs_an_amend_target_against_the_commits_parent_including_files_only_in_the_commit() {
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "base\n", "base").await;
    repository.commit_file("file.txt", "amended\n", "commit to amend").await;
    repository.write("extra.txt", "staged later\n");
    repository.git(&["add", "--", "extra.txt"]).await;

    let committed = diff(&repository, amend("file.txt")).await;
    assert_eq!(committed.state, RepositoryDiffState::Text);
    assert_eq!(committed.target, amend("file.txt"));
    assert_eq!(committed.snapshot, None);
    assert!(committed.content.contains("-base"));
    assert!(committed.content.contains("+amended"));

    let also_staged = diff(&repository, amend("extra.txt")).await;
    assert!(also_staged.content.contains("+staged later"));
}

#[tokio::test]
async fn diffs_an_amend_target_of_a_root_commit_against_the_empty_tree() {
    let repository = TempRepo::with_commit().await;
    let root = diff(&repository, amend("file.txt")).await;
    assert_eq!(root.state, RepositoryDiffState::Text);
    assert!(root.content.contains("new file mode 100644"));
    assert!(root.content.contains("+one"));
}

#[tokio::test]
async fn reports_an_amend_diff_as_unavailable_before_the_first_commit() {
    let repository = TempRepo::init().await;
    let unavailable = diff(&repository, amend("file.txt")).await;
    assert_eq!(
        unavailable,
        RepositoryDiff {
            repository_id: repository_id(),
            target: amend("file.txt"),
            state: RepositoryDiffState::Unavailable,
            content: String::new(),
            byte_length: None,
            message: Some("This branch has no commit to amend.".to_owned()),
            snapshot: None,
            binary_metadata: None,
            images: None,
        }
    );
}

#[tokio::test]
async fn reads_staged_unstaged_untracked_and_committed_text_diffs_with_literal_paths() {
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "first\nkept\n", "base").await;

    repository.write("file.txt", "changed\nkept\n");
    let unstaged = diff(&repository, working(Unstaged, "file.txt")).await;
    assert_eq!(unstaged.state, RepositoryDiffState::Text);
    assert_eq!(unstaged.target, working(Unstaged, "file.txt"));
    assert_eq!(unstaged.repository_id, repository_id());
    assert!(unstaged.snapshot.as_deref().is_some_and(is_snapshot_token));
    assert!(unstaged.content.contains("-first"));
    assert!(unstaged.content.contains("+changed"));
    assert_eq!(unstaged.message, None);
    assert_eq!(unstaged.byte_length, Some(unstaged.content.len() as u32));
    assert_eq!(unstaged.binary_metadata, None);
    assert_eq!(unstaged.images, None);

    repository.git(&["add", "--", "file.txt"]).await;
    let staged = diff(&repository, working(Staged, "file.txt")).await;
    assert!(staged.content.contains("-first"));
    assert!(staged.content.contains("+changed"));

    repository.write("untracked.txt", "new file\n");
    let untracked = diff(&repository, working(Untracked, "untracked.txt")).await;
    assert_eq!(untracked.state, RepositoryDiffState::Text);
    assert!(untracked.content.contains("+new file"));

    let commit_id = repository.head().await;
    let committed = diff(&repository, commit_target(&commit_id, "file.txt")).await;
    assert_eq!(committed.state, RepositoryDiffState::Text);
    assert_eq!(committed.snapshot, None);
    assert!(committed.content.contains("+first"));
}

#[tokio::test]
async fn applies_whitespace_comparison_modes_and_classifies_binary_changes() {
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "value\n", "base").await;

    repository.write("file.txt", "value  \n");
    let normal = diff(&repository, working(Unstaged, "file.txt")).await;
    assert!(normal.content.contains("+value  "));
    let ignored = read(
        &repository,
        input(&repository, working(Unstaged, "file.txt")).whitespace(RepositoryDiffWhitespace::IgnoreSpaceAtEol),
    )
    .await;
    assert_eq!(ignored.state, RepositoryDiffState::Text);
    assert_eq!(ignored.content, "");
    assert_eq!(ignored.byte_length, Some(0));

    repository.write("file.txt", "va lue\n");
    for (whitespace, changed) in [
        (RepositoryDiffWhitespace::Normal, true),
        (RepositoryDiffWhitespace::IgnoreSpaceAtEol, true),
        (RepositoryDiffWhitespace::IgnoreSpaceChange, true),
        (RepositoryDiffWhitespace::IgnoreAll, false),
    ] {
        let read = read(
            &repository,
            input(&repository, working(Unstaged, "file.txt")).whitespace(whitespace),
        )
        .await;
        assert_eq!(!read.content.is_empty(), changed, "{whitespace:?}");
    }

    repository.write("binary.bin", [0_u8, 1, 2, 3]);
    let binary = diff(&repository, working(Untracked, "binary.bin")).await;
    assert_eq!(binary.state, RepositoryDiffState::Binary);
    assert_eq!(binary.content, "");
    assert_eq!(
        binary.message.as_deref(),
        Some("Binary changes do not have an inline text diff.")
    );
    assert!(binary.byte_length.is_some_and(|length| length > 0));
    assert_eq!(
        binary.binary_metadata,
        Some(RepositoryDiffBinaryMetadata {
            before_bytes: Some(0),
            after_bytes: Some(4),
        })
    );
    assert_eq!(binary.images, None, "images are read on request only");
}

#[tokio::test]
async fn returns_an_explicit_oversized_state_when_patch_output_exceeds_the_read_budget() {
    let runner = Sequence::new(vec![
        answer(""),
        failure(|| GitError::OutputLimit(OutputStream::Stdout).into()),
    ]);
    let target = commit_target(&"a".repeat(40), "large.txt");
    let diff = read_repository_diff(
        &runner,
        ReadRepositoryDiffInput::new(repository_id(), "/tmp/repository", target.clone()),
    )
    .await
    .unwrap();
    sample("repositoryDiffSchema", &diff);
    assert_eq!(
        diff,
        RepositoryDiff {
            repository_id: repository_id(),
            target,
            state: RepositoryDiffState::TooLarge,
            content: String::new(),
            byte_length: None,
            message: Some("This diff is too large to display inline.".to_owned()),
            snapshot: None,
            binary_metadata: None,
            images: None,
        }
    );
}

#[tokio::test]
async fn keeps_conflicted_files_out_of_the_ordinary_text_diff_view() {
    let repository = TempRepo::init().await;
    repository.commit_file("conflict.txt", "base\n", "base").await;
    let main_branch = repository.git(&["symbolic-ref", "--short", "HEAD"]).await;
    repository.git(&["checkout", "--quiet", "-b", "conflict-branch"]).await;
    repository.commit_file("conflict.txt", "theirs\n", "theirs").await;
    repository.git(&["checkout", "--quiet", &main_branch]).await;
    repository.commit_file("conflict.txt", "ours\n", "ours").await;
    assert!(repository
        .try_git(&["merge", "--no-commit", "--no-ff", "conflict-branch"])
        .await
        .is_err());

    let diff = diff(&repository, working(Unstaged, "conflict.txt")).await;
    assert_eq!(diff.state, RepositoryDiffState::Unavailable);
    assert_eq!(diff.content, "");
    assert_eq!(
        diff.message.as_deref(),
        Some("This file has conflicts. Choose Resolve conflict to review and stage a resolution.")
    );
    assert_eq!(diff.byte_length, None);
    assert!(diff.snapshot.as_deref().is_some_and(is_snapshot_token));
}

// ---------------------------------------------------------------------------------------------
// Cases of other test files whose behaviour lives here
// ---------------------------------------------------------------------------------------------

/// `review-regressions.test.ts`, the diff half of "stages and diffs literal wildcard, bracket,
/// and colon filenames without including other paths".
#[cfg(unix)]
#[tokio::test]
async fn diffs_literal_wildcard_bracket_and_colon_filenames_without_including_other_paths() {
    let repository = TempRepo::init().await;
    let names = ["note*.txt", "notes.txt", "[ab].txt", "a.txt", ":(glob)*.txt"];
    for path in names {
        repository.write(path, "original\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "paths"]).await;
    for path in names {
        repository.write(path, format!("edited {path}\n"));
    }
    let mut runner = Observing::new(&repository);
    runner.extra_env.push(("GIT_GLOB_PATHSPECS", "1"));
    for path in ["note*.txt", "[ab].txt", ":(glob)*.txt"] {
        let diff = read_repository_diff(&runner, input(&repository, working(Unstaged, path)))
            .await
            .unwrap();
        let headers = diff
            .content
            .lines()
            .filter(|line| line.starts_with("diff --git "))
            .count();
        assert_eq!(headers, 1, "{path}: {}", diff.content);
        assert!(diff.content.contains(&format!("+edited {path}")));
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "edited"]).await;
    let head = repository.head().await;
    for path in ["note*.txt", "[ab].txt", ":(glob)*.txt"] {
        let diff = read_repository_diff(&runner, input(&repository, commit_target(&head, path)))
            .await
            .unwrap();
        let headers = diff
            .content
            .lines()
            .filter(|line| line.starts_with("diff --git "))
            .count();
        assert_eq!(headers, 1, "{path}: {}", diff.content);
    }
}

/// `file-history-service.test.ts`, the diff step of "follows a committed rename and attributes
/// historical lines without changing the checkout".
#[tokio::test]
async fn reads_the_diff_of_a_committed_rename_from_both_of_its_paths() {
    let repository = TempRepo::init().await;
    repository
        .commit_file("old.txt", "Alpha\nBeta\n", "Create original filename")
        .await;
    repository
        .commit_file("old.txt", "Alpha\nBeta revised\n", "Edit before rename")
        .await;
    repository.git(&["mv", "--", "old.txt", "renamed caf\u{e9}.txt"]).await;
    repository
        .git(&["commit", "--quiet", "-m", "Rename synthetic notes"])
        .await;
    let rename = repository.head().await;
    let target = RepositoryDiffTarget::Commit {
        commit_id: rename.clone(),
        path: "renamed caf\u{e9}.txt".to_owned(),
        previous_path: Some("old.txt".to_owned()),
    };
    let renamed = diff(&repository, target).await;
    assert_eq!(renamed.state, RepositoryDiffState::Text);
    assert!(renamed.content.contains("similarity index 100%"));
    assert!(renamed.content.contains("rename from old.txt"));
    // Without the previous path Git sees an added file.
    let added = diff(&repository, commit_target(&rename, "renamed caf\u{e9}.txt")).await;
    assert!(added.content.contains("new file mode"));
    assert_eq!(repository.head().await, rename);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

// ---------------------------------------------------------------------------------------------
// The commands
// ---------------------------------------------------------------------------------------------

fn arguments(
    target: &RepositoryDiffTarget,
    whitespace: RepositoryDiffWhitespace,
    amend_base: Option<&str>,
    options: Option<&RepositoryDiffOptions>,
) -> Vec<String> {
    diff_arguments(target, whitespace, amend_base, options).unwrap()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

const DIFF: [&str; 9] = [
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--full-index",
    "--patch",
    "--unified=3",
    "-M",
    "-C",
];

fn renamed(area: RepositoryWorkingChangeArea) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Working {
        area,
        path: "new name".to_owned(),
        previous_path: Some("-old".to_owned()),
    }
}

#[test]
fn builds_the_command_of_each_working_tree_area() {
    let normal = RepositoryDiffWhitespace::Normal;
    assert_eq!(
        arguments(&working(Unstaged, "a b.txt"), normal, None, None),
        [&DIFF[..], &["--", "a b.txt"]].concat()
    );
    assert_eq!(
        arguments(&working(Staged, "--cached"), normal, None, None),
        [&DIFF[..], &["--cached", "--", "--cached"]].concat()
    );
    for area in [Untracked, Ignored] {
        assert_eq!(
            arguments(&working(area, "-n"), normal, None, None),
            [&DIFF[..], &["--no-index", "--", "/dev/null", "-n"]].concat(),
            "{area:?}"
        );
    }
    // A staged rename is paired from both paths; an unstaged change is read at its path alone.
    assert_eq!(
        arguments(&renamed(Staged), normal, None, None),
        [&DIFF[..], &["--cached", "--", "-old", "new name"]].concat()
    );
    assert_eq!(
        arguments(&renamed(Unstaged), normal, None, None),
        [&DIFF[..], &["--", "new name"]].concat()
    );
    // A previous path that is empty or the path itself adds nothing.
    for previous in ["", "same"] {
        let target = RepositoryDiffTarget::Working {
            area: Staged,
            path: "same".to_owned(),
            previous_path: Some(previous.to_owned()),
        };
        assert_eq!(
            arguments(&target, normal, None, None),
            [&DIFF[..], &["--cached", "--", "same"]].concat()
        );
    }
}

#[test]
fn builds_the_command_of_a_commit_and_of_an_amended_commit() {
    let normal = RepositoryDiffWhitespace::Normal;
    let commit = "c".repeat(40);
    let expected = strings(&[
        "diff-tree",
        "--root",
        "--no-commit-id",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--full-index",
        "--patch",
        "--unified=3",
        "-M",
        "-C",
        "-m",
        &commit,
        "--",
        "file.txt",
    ]);
    assert_eq!(
        arguments(&commit_target(&commit, "file.txt"), normal, None, None),
        expected
    );
    let renamed = RepositoryDiffTarget::Commit {
        commit_id: commit.clone(),
        path: "new".to_owned(),
        previous_path: Some("old".to_owned()),
    };
    let args = arguments(&renamed, RepositoryDiffWhitespace::IgnoreAll, None, None);
    assert_eq!(
        args[12..],
        strings(&["--ignore-all-space", &commit, "--", "old", "new"])
    );

    let base = "b".repeat(40);
    assert_eq!(
        arguments(&amend("file.txt"), normal, Some(&base), None),
        [&DIFF[..], &["--cached", &base, "--", "file.txt"]].concat()
    );
    let moved = RepositoryDiffTarget::Amend {
        path: "new".to_owned(),
        previous_path: Some("old".to_owned()),
    };
    assert_eq!(
        arguments(&moved, RepositoryDiffWhitespace::IgnoreSpaceChange, Some(&base), None),
        [
            &DIFF[..],
            &["--ignore-space-change", "--cached", &base, "--", "old", "new"]
        ]
        .concat()
    );
    let error = diff_arguments(&amend("file.txt"), normal, None, None).unwrap_err();
    assert!(error.downcast_ref::<RevisionNotFoundError>().is_some());
}

#[test]
fn places_the_whitespace_mode_and_the_context_in_the_command() {
    let target = working(Unstaged, "file.txt");
    for (whitespace, flag) in [
        (RepositoryDiffWhitespace::Normal, None),
        (RepositoryDiffWhitespace::IgnoreAll, Some("--ignore-all-space")),
        (
            RepositoryDiffWhitespace::IgnoreSpaceChange,
            Some("--ignore-space-change"),
        ),
        (
            RepositoryDiffWhitespace::IgnoreSpaceAtEol,
            Some("--ignore-space-at-eol"),
        ),
    ] {
        let args = arguments(&target, whitespace, None, None);
        let expected: Vec<&str> = DIFF.into_iter().chain(flag).chain(["--", "file.txt"]).collect();
        assert_eq!(args, expected, "{whitespace:?}");
    }
    let unified = |options: RepositoryDiffOptions| {
        arguments(&target, RepositoryDiffWhitespace::Normal, None, Some(&options))[6].clone()
    };
    assert_eq!(unified(RepositoryDiffOptions::default()), "--unified=3");
    assert_eq!(unified(context(0)), "--unified=0");
    assert_eq!(unified(context(100)), "--unified=100");
    let entire = |entire_file: bool, lines: Option<u8>| RepositoryDiffOptions {
        entire_file: Some(entire_file),
        context_lines: lines,
        ..RepositoryDiffOptions::default()
    };
    assert_eq!(unified(entire(true, None)), "--unified=1000000");
    assert_eq!(unified(entire(true, Some(2))), "--unified=1000000");
    assert_eq!(unified(entire(false, Some(2))), "--unified=2");
    assert_eq!(unified(entire(false, None)), "--unified=3");
}

#[tokio::test]
async fn bounds_the_patch_read_and_forbids_a_lazy_fetch_only_when_images_are_read() {
    let commit = "a".repeat(40);
    let token = CancellationToken::new();
    for include_images in [None, Some(false), Some(true)] {
        let runner = Sequence::new(vec![answer(""), answer("")]);
        let mut request = detached(commit_target(&commit, "notes.txt")).cancel(Some(token.clone()));
        if include_images.is_some() {
            request = request.options(RepositoryDiffOptions {
                include_images,
                ..RepositoryDiffOptions::default()
            });
        }
        let diff = read_repository_diff(&runner, request).await.unwrap();
        assert_eq!(diff.state, RepositoryDiffState::Text);
        assert_eq!(diff.byte_length, Some(0));
        assert_eq!((diff.binary_metadata, diff.images), (None, None));
        let calls = runner.calls.lock().unwrap();
        let (check, check_options) = &calls[0];
        assert_eq!(check, &strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")]));
        assert_eq!(check_options.timeout_ms, Some(15_000));
        assert_eq!(check_options.max_output_bytes, Some(1_024));
        assert!(check_options.cancel.is_none() && check_options.env.is_empty());
        let (patch, patch_options) = &calls[1];
        assert_eq!(patch[0], "diff-tree");
        assert_eq!(patch_options.cwd, std::path::PathBuf::from("/unused-disposable-target"));
        assert_eq!(patch_options.timeout_ms, Some(15_000));
        assert_eq!(patch_options.max_output_bytes, Some(8 * 1024 * 1024));
        assert!(patch_options.cancel.is_some());
        assert!(patch_options.stdin.is_none());
        let expected_env: Vec<(String, std::ffi::OsString)> = if include_images == Some(true) {
            vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]
        } else {
            Vec::new()
        };
        assert_eq!(patch_options.env, expected_env, "{include_images:?}");
    }
}

#[tokio::test]
async fn refuses_a_commit_that_is_not_named_by_a_full_id_or_does_not_exist() {
    let silent = Sequence::new(Vec::new());
    for commit_id in ["", "HEAD", "abc1234", &"A".repeat(40), &"a".repeat(41), "--all"] {
        let error = read_repository_diff(&silent, detached(commit_target(commit_id, "file.txt")))
            .await
            .unwrap_err();
        assert!(
            error.downcast_ref::<RevisionNotFoundError>().is_some(),
            "{commit_id:?}: {error:?}"
        );
    }
    assert_eq!(silent.count(), 0);

    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    let tree = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    for commit_id in ["0".repeat(40), "1".repeat(40), tree] {
        let error = read_repository_diff(
            &*repository.runner,
            input(&repository, commit_target(&commit_id, "file.txt")),
        )
        .await
        .unwrap_err();
        assert!(
            error.downcast_ref::<RevisionNotFoundError>().is_some(),
            "{commit_id}: {error:?}"
        );
        assert_eq!(
            message(&error),
            "The selected revision is not available in this repository."
        );
    }
    // A path the commit does not touch is an empty diff, not an error.
    let absent = diff(&repository, commit_target(&head, "absent.txt")).await;
    assert_eq!(
        (absent.state, absent.content.as_str(), absent.byte_length),
        (RepositoryDiffState::Text, "", Some(0))
    );
    // Any other failure of the check is passed on as it is.
    let broken = Sequence::new(vec![failure(|| GitError::Timeout.into())]);
    assert!(
        read_repository_diff(&broken, detached(commit_target(&head, "file.txt")))
            .await
            .unwrap_err()
            .is_timeout()
    );
}

#[tokio::test]
async fn compares_a_merge_with_each_parent_and_a_root_commit_with_nothing() {
    let repository = TempRepo::with_commit().await;
    let root = repository.head().await;
    let added = diff(&repository, commit_target(&root, "file.txt")).await;
    assert!(added.content.contains("new file mode 100644"));
    assert!(added.content.contains("+one"));

    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("file.txt", "one\nfeature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("other.txt", "main\n", "main").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "merge", "feature"])
        .await;
    let merge = repository.head().await;
    // The file differs from the first parent only.
    let merged = diff(&repository, commit_target(&merge, "file.txt")).await;
    assert_eq!(merged.content.matches("diff --git ").count(), 1);
    assert!(merged.content.contains("+feature"));
    let other = diff(&repository, commit_target(&merge, "other.txt")).await;
    assert_eq!(other.content.matches("diff --git ").count(), 1);
    assert!(other.content.contains("+main"));
}

// ---------------------------------------------------------------------------------------------
// What a patch is taken for
// ---------------------------------------------------------------------------------------------

/// The diff of a commit target whose patch is `stdout`. Further commands fail the test unless
/// `more` answers them.
async fn diff_of(
    stdout: impl Into<Vec<u8>>,
    path: &str,
    options: Option<RepositoryDiffOptions>,
    more: Vec<Step>,
) -> RepositoryDiff {
    let mut steps = vec![answer(""), answer(stdout)];
    steps.extend(more);
    let runner = Sequence::new(steps);
    let mut request = detached(commit_target(&"a".repeat(40), path));
    if let Some(options) = options {
        request = request.options(options);
    }
    let diff = read_repository_diff(&runner, request).await.unwrap();
    sample("repositoryDiffSchema", &diff);
    diff
}

fn load_large() -> Option<RepositoryDiffOptions> {
    Some(RepositoryDiffOptions {
        load_large: Some(true),
        ..RepositoryDiffOptions::default()
    })
}

#[tokio::test]
async fn recognises_the_notices_git_prints_in_place_of_a_binary_patch() {
    let header = "diff --git a/x b/x\nindex 1111111..2222222 100644\n";
    for notice in [
        "Binary files a/x and b/x differ\n",
        "Binary files /dev/null and b/x differ\n",
        "Binary files  differ",
        "GIT binary patch\nliteral 4\n",
        "Subproject commit 0123456\n",
    ] {
        // The IDs of this patch are abbreviations Git does not know, so no size is known.
        let unknown = || failure(|| failed(128, ""));
        let diff = diff_of(format!("{header}{notice}"), "x", None, vec![unknown(), unknown()]).await;
        assert_eq!(diff.state, RepositoryDiffState::Binary, "{notice:?}");
        assert_eq!(diff.content, "");
        assert_eq!(diff.byte_length, Some((header.len() + notice.len()) as u32));
        assert_eq!(
            diff.message.as_deref(),
            Some("Binary changes do not have an inline text diff.")
        );
        assert_eq!(
            diff.binary_metadata,
            Some(RepositoryDiffBinaryMetadata {
                before_bytes: None,
                after_bytes: None,
            })
        );
        // The same words at the very start are a notice too.
        assert_eq!(
            diff_of(notice, "x", None, Vec::new()).await.state,
            RepositoryDiffState::Binary
        );
    }
    for text in [
        // Content lines carry a prefix, and the notice ends on its own line.
        "+Binary files a/x and b/x differ\n",
        " GIT binary patch\n",
        "-Subproject commit 0123456\n",
        "Binary files a/x and b/x\n differ\n",
        "Binary files a/x and b/x\r differ\n",
        "Binary files a/x and b/x\u{2028} differ\n",
        "binary files a/x and b/x differ\n",
        "Binary files differ\n",
        "\rGIT binary patch\n",
        "Subproject commit\n",
    ] {
        let diff = diff_of(format!("{header}@@ -1 +1 @@\n{text}"), "x", None, Vec::new()).await;
        assert_eq!(diff.state, RepositoryDiffState::Text, "{text:?}");
        assert_eq!(diff.binary_metadata, None);
        assert_eq!(diff.message, None);
    }
}

#[tokio::test]
async fn keeps_a_text_diff_inline_up_to_10000_lines_and_524288_characters() {
    // 9,999 line ends make 10,000 pieces, which is the most.
    let lines = |count: usize| "+\n".repeat(count);
    let within = diff_of(lines(9_999), "x", None, Vec::new()).await;
    assert_eq!(within.state, RepositoryDiffState::Text);
    assert_eq!(within.content.len(), 2 * 9_999);
    let over = diff_of(lines(10_000), "x", None, Vec::new()).await;
    assert_eq!(over.state, RepositoryDiffState::TooLarge);
    assert_eq!((over.content.as_str(), over.byte_length), ("", None));
    assert_eq!(
        diff_of(lines(10_000), "x", load_large(), Vec::new()).await.state,
        RepositoryDiffState::Text
    );
    // Carriage returns alone do not end a line here.
    assert_eq!(
        diff_of("+\r".repeat(20_000), "x", None, Vec::new()).await.state,
        RepositoryDiffState::Text
    );

    let limit = 512 * 1024;
    let within = diff_of("a".repeat(limit), "x", None, Vec::new()).await;
    assert_eq!(within.state, RepositoryDiffState::Text);
    assert_eq!(within.byte_length, Some(limit as u32));
    assert_eq!(
        diff_of("a".repeat(limit + 1), "x", None, Vec::new()).await.state,
        RepositoryDiffState::TooLarge
    );
    // The length is counted as the renderer counts it: in UTF-16 code units.
    let wide = "\u{e9}".repeat(limit);
    let counted = diff_of(wide.clone(), "x", None, Vec::new()).await;
    assert_eq!(counted.state, RepositoryDiffState::Text);
    assert_eq!(counted.byte_length, Some(2 * limit as u32));
    let astral = "\u{1f600}".repeat(limit / 2);
    assert_eq!(
        diff_of(astral.clone(), "x", None, Vec::new()).await.state,
        RepositoryDiffState::Text
    );
    assert_eq!(
        diff_of(format!("{astral}a"), "x", None, Vec::new()).await.state,
        RepositoryDiffState::TooLarge
    );
    // A binary notice is never too large to report.
    let notice = format!("GIT binary patch\n{}", lines(20_000));
    assert_eq!(
        diff_of(notice, "x", None, Vec::new()).await.state,
        RepositoryDiffState::Binary
    );
}

#[tokio::test]
async fn decodes_a_patch_that_is_not_utf8_as_the_renderer_received_it() {
    let patch = b"diff --git a/caf\xe9.txt b/caf\xe9.txt\n@@ -1 +1 @@\n-\xff\xfe\n+ok\n".to_vec();
    let diff = diff_of(patch, "caf\u{fffd}.txt", None, Vec::new()).await;
    assert_eq!(diff.state, RepositoryDiffState::Text);
    assert_eq!(
        diff.content,
        "diff --git a/caf\u{fffd}.txt b/caf\u{fffd}.txt\n@@ -1 +1 @@\n-\u{fffd}\u{fffd}\n+ok\n"
    );
    // The size is that of the text handed out, where each replaced byte takes three.
    assert_eq!(diff.byte_length, Some(diff.content.len() as u32));
}

#[tokio::test]
async fn answers_text_that_outgrows_a_response_once_decoded_as_too_large() {
    // Three mebibytes that are not UTF-8 are within the read budget, and nine as text: each byte
    // becomes U+FFFD, which takes three. That is a diff too large to show, not a failure.
    let large = diff_of(vec![0xff_u8; 3 * 1024 * 1024], "x", load_large(), Vec::new()).await;
    assert_eq!(
        (large.state, large.content.as_str(), large.byte_length),
        (RepositoryDiffState::TooLarge, "", None)
    );
    assert_eq!(
        large.message.as_deref(),
        Some("This diff is too large to display inline.")
    );
    assert_eq!((large.binary_metadata, large.images), (None, None));

    // Exactly what a response carries is still text; one byte more is not.
    let limit = 8 * 1024 * 1024;
    let replaced = limit / 3;
    let bytes = |padding: usize| [vec![0xff_u8; replaced], vec![b'a'; padding]].concat();
    let exact = diff_of(bytes(limit - replaced * 3), "x", load_large(), Vec::new()).await;
    assert_eq!(exact.state, RepositoryDiffState::Text);
    assert_eq!(exact.byte_length, Some(limit as u32));
    assert_eq!(exact.content.len(), limit);
    let over = diff_of(bytes(limit - replaced * 3 + 1), "x", load_large(), Vec::new()).await;
    assert_eq!(over.state, RepositoryDiffState::TooLarge);

    // The answer does not depend on the kind of target, and keeps the snapshot of a working one.
    let repository = TempRepo::init().await;
    repository.write("new.txt", "new\n");
    let runner = Sequence::new(vec![
        answer("? new.txt\0"),
        failure(|| failed(1, vec![0xff_u8; 3 * 1024 * 1024])),
    ]);
    let request = input(&repository, working(Untracked, "new.txt")).options(load_large().unwrap());
    let untracked = read_repository_diff(&runner, request).await.unwrap();
    sample("repositoryDiffSchema", &untracked);
    assert_eq!(untracked.state, RepositoryDiffState::TooLarge);
    assert!(untracked.snapshot.as_deref().is_some_and(is_snapshot_token));

    // No size is asked for a diff that is not shown, even of an image.
    let runner = Sequence::new(vec![answer(""), answer(vec![0xff_u8; 3 * 1024 * 1024])]);
    let request = detached(commit_target(&"a".repeat(40), "shape.svg")).options(RepositoryDiffOptions {
        include_images: Some(true),
        load_large: Some(true),
        ..RepositoryDiffOptions::default()
    });
    let image = read_repository_diff(&runner, request).await.unwrap();
    assert_eq!(image.state, RepositoryDiffState::TooLarge);
    assert_eq!(runner.count(), 2);
}

#[tokio::test]
async fn refuses_a_response_the_contract_could_not_carry() {
    let runner = Sequence::new(vec![answer(""), answer("")]);
    let request = ReadRepositoryDiffInput::new("repo-1", "/unused", commit_target(&"a".repeat(40), "x"));
    let error = read_repository_diff(&runner, request).await.unwrap_err();
    assert_eq!(message(&error), "The diff response names an invalid repository.");
    let runner = Sequence::new(vec![answer(""), answer("")]);
    let error = read_repository_diff(&runner, detached(commit_target(&"a".repeat(40), "../x")))
        .await
        .unwrap_err();
    assert_eq!(message(&error), "The diff response names an invalid target.");
    // The same holds for the answers without content.
    let runner = Sequence::new(vec![
        answer(""),
        failure(|| GitError::OutputLimit(OutputStream::Stdout).into()),
    ]);
    let error = read_repository_diff(&runner, detached(commit_target(&"a".repeat(40), "")))
        .await
        .unwrap_err();
    assert_eq!(message(&error), "The diff response names an invalid target.");
}

#[tokio::test]
async fn takes_the_output_of_a_comparison_without_an_index_from_its_exit_status_of_one() {
    let status = "? new.txt\0";
    let patch =
        "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n";
    let repository = TempRepo::init().await;
    repository.write("new.txt", "new\n");
    for area in [Untracked, Ignored] {
        let status = if area == Ignored { "! new.txt\0" } else { status };
        let request = || input(&repository, working(area, "new.txt"));
        let differing = Sequence::new(vec![answer(status), failure(move || failed(1, patch))]);
        let diff = read_repository_diff(&differing, request()).await.unwrap();
        assert_eq!(diff.state, RepositoryDiffState::Text);
        assert_eq!(diff.content, patch);
        assert_eq!(diff.byte_length, Some(patch.len() as u32));
        // An empty file equals the empty side: Git exits with zero and prints nothing.
        let equal = Sequence::new(vec![answer(status), answer("")]);
        let diff = read_repository_diff(&equal, request()).await.unwrap();
        assert_eq!((diff.state, diff.content.as_str()), (RepositoryDiffState::Text, ""));
        // Any other status is a failure.
        for exit_code in [2, 128, 129] {
            let broken = Sequence::new(vec![answer(status), failure(move || failed(exit_code, patch))]);
            let error = read_repository_diff(&broken, request()).await.unwrap_err();
            assert_eq!(
                error.git_command().and_then(|command| command.exit_code),
                Some(exit_code)
            );
        }
    }
    // A tracked comparison never exits with one for a difference.
    repository.git(&["add", "new.txt"]).await;
    let staged = "1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 3e757656cf36eca53338e520d134963a44f793f8 new.txt\0";
    let broken = Sequence::new(vec![answer(staged), failure(move || failed(1, patch))]);
    let error = read_repository_diff(&broken, input(&repository, working(Staged, "new.txt")))
        .await
        .unwrap_err();
    assert!(error.is_git_command());
}

// ---------------------------------------------------------------------------------------------
// Sizes and images
// ---------------------------------------------------------------------------------------------

fn sizes(before: Option<u64>, after: Option<u64>) -> Option<RepositoryDiffBinaryMetadata> {
    Some(RepositoryDiffBinaryMetadata {
        before_bytes: before,
        after_bytes: after,
    })
}

fn binary_patch(before: &str, after: &str) -> String {
    format!("diff --git a/data.bin b/data.bin\nindex {before}..{after} 100644\nBinary files a/data.bin and b/data.bin differ\n")
}

#[tokio::test]
async fn reports_the_sizes_of_both_blobs_of_a_binary_change() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let zero = "0".repeat(40);
    let size_of = |expected: &str, output: &'static str| {
        let expected = expected.to_owned();
        step(move |args, options| {
            assert_eq!(args, strings(&["cat-file", "-s", &expected]));
            assert_eq!(options.timeout_ms, Some(15_000));
            assert_eq!(options.max_output_bytes, Some(1_024));
            assert_eq!(options.env, vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]);
            succeeded(output)
        })
    };
    let read = diff_of(
        binary_patch(&a, &b),
        "data.bin",
        None,
        vec![size_of(&a, "12\n"), size_of(&b, " 9007199254740991 \n")],
    )
    .await;
    assert_eq!(read.binary_metadata, sizes(Some(12), Some(9_007_199_254_740_991)));
    assert_eq!(read.images, None);
    // A side that does not exist has no bytes and is not looked up.
    let added = diff_of(binary_patch(&zero, &b), "data.bin", None, vec![size_of(&b, "7")]).await;
    assert_eq!(added.binary_metadata, sizes(Some(0), Some(7)));
    let removed = diff_of(binary_patch(&a, "0"), "data.bin", None, vec![size_of(&a, "7")]).await;
    assert_eq!(removed.binary_metadata, sizes(Some(7), Some(0)));
    // Only decimal digits that can be represented exactly are a size. Anything else, also no
    // output at all, is an unknown size and never a size of zero.
    for output in [
        "",
        " \n",
        "abc",
        "-1",
        "+1",
        "1.5",
        "9007199254740992",
        "99999999999999999999999999",
        "1e3",
        "1e400",
        "0x10",
        "12 13",
        "NaN",
        "Infinity",
        "\u{661}\u{662}",
    ] {
        let read = diff_of(
            binary_patch(&a, &b),
            "data.bin",
            None,
            vec![answer(output), answer(output)],
        )
        .await;
        assert_eq!(read.binary_metadata, sizes(None, None), "{output:?}");
    }
    let empty = diff_of(binary_patch(&a, &b), "data.bin", None, vec![answer("0\n"), answer("")]).await;
    assert_eq!(empty.binary_metadata, sizes(Some(0), None));
    // A size that cannot be read is unknown; the diff itself is still answered.
    for error in [GitError::Timeout, GitError::OutputLimit(OutputStream::Stdout)] {
        let failing = error.clone();
        let read = diff_of(
            binary_patch(&a, &b),
            "data.bin",
            None,
            vec![failure(move || failing.clone().into()), failure(|| failed(128, ""))],
        )
        .await;
        assert_eq!(read.state, RepositoryDiffState::Binary);
        assert_eq!(read.binary_metadata, sizes(None, None), "{error:?}");
    }
    // Two patches name no single pair.
    let both = format!("{}{}", binary_patch(&a, &b), binary_patch(&b, &a));
    let read = diff_of(both, "data.bin", None, Vec::new()).await;
    assert_eq!(read.binary_metadata, sizes(None, None));
    // One blob on both sides is measured once.
    let same = diff_of(binary_patch(&a, &a), "data.bin", None, vec![size_of(&a, "7")]).await;
    assert_eq!(same.binary_metadata, sizes(Some(7), Some(7)));
}

fn with_images() -> RepositoryDiffOptions {
    RepositoryDiffOptions {
        include_images: Some(true),
        ..RepositoryDiffOptions::default()
    }
}

#[tokio::test]
async fn stops_at_a_cancelled_size_read_without_starting_another_command() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let request = |token: &CancellationToken| {
        detached(commit_target(&"c".repeat(40), "data.bin"))
            .options(with_images())
            .cancel(Some(token.clone()))
    };
    // The commit is there, the patch is read, and so is the first size. Then the owner cancels:
    // the second size read is stopped by its token. The two image reads are never started; the
    // runner would fail the test on a fifth command.
    let token = CancellationToken::new();
    let owner = token.clone();
    let runner = Sequence::new(vec![
        answer(""),
        answer(binary_patch(&a, &b)),
        step(move |_, _| {
            owner.cancel();
            succeeded("12\n")
        }),
        step(|args, options| {
            assert_eq!(args[..2], strings(&["cat-file", "-s"]));
            assert!(options.cancel.as_ref().is_some_and(CancellationToken::is_cancelled));
            Err(GitError::Cancelled.into())
        }),
    ]);
    let error = read_repository_diff(&runner, request(&token)).await.unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(runner.count(), 4);

    // Cancelled during the first size read: the second is not started either.
    let token = CancellationToken::new();
    let runner = Sequence::new(vec![answer(""), answer(binary_patch(&a, &b)), cancelled_by(&token)]);
    let error = read_repository_diff(&runner, request(&token)).await.unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(runner.count(), 3);

    // A process that was stopped may report an ordinary failure; the token decides.
    let token = CancellationToken::new();
    let owner = token.clone();
    let runner = Sequence::new(vec![
        answer(""),
        answer(binary_patch(&a, &b)),
        step(move |_, _| {
            owner.cancel();
            Err(failed(128, ""))
        }),
    ]);
    let error = read_repository_diff(&runner, request(&token)).await.unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(runner.count(), 3);

    // Without a cancellation the same failure only leaves that size unknown, and the read goes on.
    let token = CancellationToken::new();
    let runner = Sequence::new(vec![
        answer(""),
        answer(binary_patch(&a, &b)),
        failure(|| failed(128, "")),
        answer("9\n"),
        answer(png_fixture()),
        answer(png_fixture()),
    ]);
    let read = read_repository_diff(&runner, request(&token)).await.unwrap();
    assert_eq!(read.binary_metadata, sizes(None, Some(9)));
    assert!(read
        .images
        .is_some_and(|images| images.before.is_ready() && images.after.is_ready()));
    assert_eq!(runner.count(), 6);
}

#[tokio::test]
async fn measures_the_file_itself_for_a_change_that_is_not_staged() {
    let repository = TempRepo::init().await;
    repository.commit_file("data.bin", [0_u8, 1, 2], "base").await;
    let base = repository.git(&["rev-parse", "HEAD:data.bin"]).await;
    repository.write("data.bin", [0_u8, 1, 2, 3, 4]);
    let unstaged = diff(&repository, working(Unstaged, "data.bin")).await;
    assert_eq!(unstaged.state, RepositoryDiffState::Binary);
    assert_eq!(unstaged.binary_metadata, sizes(Some(3), Some(5)));

    repository.git(&["add", "data.bin"]).await;
    repository.write("data.bin", [0_u8; 9]);
    let staged = diff(&repository, working(Staged, "data.bin")).await;
    assert_eq!(
        staged.binary_metadata,
        sizes(Some(3), Some(5)),
        "the index, not the file"
    );
    let unstaged = diff(&repository, working(Unstaged, "data.bin")).await;
    assert_eq!(unstaged.binary_metadata, sizes(Some(5), Some(9)));

    // A deleted file has no bytes; something else in its place has no size.
    std::fs::remove_file(repository.path.join("data.bin")).unwrap();
    let deleted = diff(&repository, working(Unstaged, "data.bin")).await;
    assert_eq!(deleted.binary_metadata, sizes(Some(5), Some(0)));
    let status = format!("1 .M N... 100644 100644 100644 {base} {base} data.bin\0");
    let patch = binary_patch(&base, &"0".repeat(40));
    std::fs::create_dir(repository.path.join("data.bin")).unwrap();
    let runner = Sequence::new(vec![answer(status), answer(patch), answer("3\n")]);
    let replaced = read_repository_diff(&runner, input(&repository, working(Unstaged, "data.bin")))
        .await
        .unwrap();
    assert_eq!(replaced.binary_metadata, sizes(Some(3), None));
}

#[tokio::test]
async fn reports_no_bytes_only_for_a_file_that_is_gone() {
    let repository = TempRepo::init().await;
    let file = repository.write("folder/data.bin", [0_u8; 5]);
    assert_eq!(working_file_size(&file).await, Some(5));
    assert_eq!(working_file_size(&repository.path.join("folder")).await, None);
    assert_eq!(
        working_file_size(&repository.path.join("folder/absent.bin")).await,
        Some(0)
    );
    assert_eq!(
        working_file_size(&repository.path.join("absent/data.bin")).await,
        Some(0)
    );
    // A file is not a folder: nothing can be below it.
    assert_eq!(working_file_size(&file.join("below")).await, Some(0));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        // A link is measured as the link it is, which is not a regular file.
        symlink("data.bin", repository.path.join("folder/link.bin")).unwrap();
        assert_eq!(working_file_size(&repository.path.join("folder/link.bin")).await, None);
        // A file that cannot be examined has an unknown size, not a size of zero.
        let folder = repository.path.join("folder");
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let closed = std::fs::symlink_metadata(&file).is_err();
        let size = working_file_size(&file).await;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        if closed {
            assert_eq!(size, None);
        }
    }
}

#[tokio::test]
async fn reads_images_for_a_binary_change_or_an_image_extension_when_asked() {
    let with_images = Some(RepositoryDiffOptions {
        include_images: Some(true),
        ..RepositoryDiffOptions::default()
    });
    let repository = TempRepo::init().await;
    repository.write("shape.svg", svg_fixture());
    repository.write("picture", png_fixture());
    repository.write("notes.txt", "plain\n");
    // An SVG is text to Git and an image to the viewer.
    let request = |path: &str, options: Option<RepositoryDiffOptions>| {
        let request = input(&repository, working(Untracked, path));
        match options {
            Some(options) => request.options(options),
            None => request,
        }
    };
    let svg = read(&repository, request("shape.svg", with_images.clone())).await;
    assert_eq!(svg.state, RepositoryDiffState::Text);
    assert!(svg.content.contains("+<svg"));
    assert_eq!(svg.binary_metadata, sizes(Some(0), Some(svg_fixture().len() as u64)));
    let images = svg.images.unwrap();
    assert_eq!(images.before, RepositoryImageSide::Missing);
    assert!(images.after.is_ready());
    let unasked = read(&repository, request("shape.svg", None)).await;
    assert_eq!(unasked.binary_metadata, svg.binary_metadata);
    assert_eq!(unasked.images, None);
    // A binary file without an extension is still inspected.
    let picture = read(&repository, request("picture", with_images.clone())).await;
    assert_eq!(picture.state, RepositoryDiffState::Binary);
    assert!(picture.images.unwrap().after.is_ready());
    // Plain text has neither sizes nor images, asked or not.
    let notes = read(&repository, request("notes.txt", with_images)).await;
    assert_eq!((notes.binary_metadata, notes.images), (None, None));
}

// ---------------------------------------------------------------------------------------------
// The contract types
// ---------------------------------------------------------------------------------------------

#[test]
fn writes_the_targets_as_the_contract_describes_them() {
    let commit = "c".repeat(40);
    let cases = [
        (
            working(Unstaged, "a.txt"),
            json!({ "kind": "working", "area": "unstaged", "path": "a.txt", "previousPath": null }),
        ),
        (
            renamed(Staged),
            json!({ "kind": "working", "area": "staged", "path": "new name", "previousPath": "-old" }),
        ),
        (
            working(Untracked, "a.txt"),
            json!({ "kind": "working", "area": "untracked", "path": "a.txt", "previousPath": null }),
        ),
        (
            working(Ignored, "a.txt"),
            json!({ "kind": "working", "area": "ignored", "path": "a.txt", "previousPath": null }),
        ),
        (
            amend("a.txt"),
            json!({ "kind": "amend", "path": "a.txt", "previousPath": null }),
        ),
        (
            commit_target(&commit, "a.txt"),
            json!({ "kind": "commit", "commitId": commit, "path": "a.txt", "previousPath": null }),
        ),
    ];
    for (target, document) in cases {
        assert_eq!(sample("repositoryDiffTargetSchema", &target), document);
        assert_eq!(
            serde_json::from_value::<RepositoryDiffTarget>(document).unwrap(),
            target
        );
        assert_eq!(target.validate(), Ok(()));
    }
    assert_eq!(
        serde_json::to_string(&commit_target(&commit, "a")).unwrap(),
        format!(r#"{{"kind":"commit","commitId":"{commit}","path":"a","previousPath":null}}"#)
    );
}

#[test]
fn refuses_targets_the_contract_refuses() {
    let parse = |document: serde_json::Value| serde_json::from_value::<RepositoryDiffTarget>(document);
    for document in [
        json!({ "kind": "working", "area": "unstaged", "path": "a" }),
        json!({ "kind": "working", "path": "a", "previousPath": null }),
        json!({ "kind": "working", "area": "conflicted", "path": "a", "previousPath": null }),
        json!({ "kind": "working", "area": "unstaged", "path": "a", "previousPath": null, "commitId": "c" }),
        json!({ "kind": "amend", "area": "staged", "path": "a", "previousPath": null }),
        json!({ "kind": "amend", "path": 1, "previousPath": null }),
        json!({ "kind": "commit", "path": "a", "previousPath": null }),
        json!({ "kind": "commit", "commitId": null, "path": "a", "previousPath": null }),
        json!({ "kind": "stash", "path": "a", "previousPath": null }),
        json!({ "path": "a", "previousPath": null }),
        json!("working"),
    ] {
        assert!(parse(document.clone()).is_err(), "{document}");
    }
    let invalid = |target: RepositoryDiffTarget, reason: &'static str| {
        assert_eq!(target.validate(), Err(Invalid(reason)), "{target:?}");
    };
    for path in ["", "/a", "a/", "a//b", "./a", "a/..", "../secret", "a\0b"] {
        invalid(working(Untracked, path), "diff file path");
        invalid(amend(path), "diff file path");
        invalid(commit_target(&"c".repeat(40), path), "diff file path");
        invalid(
            RepositoryDiffTarget::Working {
                area: Staged,
                path: "a".to_owned(),
                previous_path: Some(path.to_owned()),
            },
            "diff previous path",
        );
    }
    invalid(working(Unstaged, &"a".repeat(32_769)), "diff file path");
    assert_eq!(working(Unstaged, &"a".repeat(32_768)).validate(), Ok(()));
    for commit_id in ["", "HEAD", &"c".repeat(39), &"C".repeat(40), &"c".repeat(63)] {
        invalid(commit_target(commit_id, "a"), "diff commit id");
    }
    assert_eq!(commit_target(&"c".repeat(64), "a").validate(), Ok(()));
    assert_eq!(working(Unstaged, "-snow \u{2603}\n.png").validate(), Ok(()));
}

#[test]
fn names_the_paths_and_the_working_tree_change_of_a_target() {
    let target = renamed(Staged);
    assert_eq!((target.path(), target.previous_path()), ("new name", Some("-old")));
    assert_eq!(
        target.working_target(),
        Some(RepositoryWorkingChangeTarget {
            area: Staged,
            path: "new name".to_owned(),
            previous_path: Some("-old".to_owned()),
        })
    );
    assert_eq!(RepositoryDiffTarget::from(target.working_target().unwrap()), target);
    for target in [amend("a"), commit_target(&"c".repeat(40), "a")] {
        assert_eq!((target.path(), target.previous_path()), ("a", None));
        assert_eq!(target.working_target(), None);
    }
}

#[test]
fn writes_and_checks_requests_as_the_contract_describes_them() {
    for (whitespace, name) in [
        (RepositoryDiffWhitespace::Normal, "normal"),
        (RepositoryDiffWhitespace::IgnoreAll, "ignore-all"),
        (RepositoryDiffWhitespace::IgnoreSpaceChange, "ignore-space-change"),
        (RepositoryDiffWhitespace::IgnoreSpaceAtEol, "ignore-space-at-eol"),
    ] {
        assert_eq!(sample("repositoryDiffWhitespaceSchema", &whitespace), json!(name));
        assert_eq!(
            serde_json::from_value::<RepositoryDiffWhitespace>(json!(name)).unwrap(),
            whitespace
        );
    }
    assert!(serde_json::from_value::<RepositoryDiffWhitespace>(json!("ignore")).is_err());
    assert_eq!(RepositoryDiffWhitespace::default(), RepositoryDiffWhitespace::Normal);

    let read_id = "123e4567-e89b-42d3-a456-426614174000";
    let options = RepositoryDiffOptions {
        include_images: Some(true),
        context_lines: Some(100),
        entire_file: Some(false),
        load_large: Some(true),
        read_id: Some(read_id.to_owned()),
    };
    assert_eq!(
        sample("repositoryDiffOptionsSchema", &options),
        json!({ "includeImages": true, "contextLines": 100, "entireFile": false, "loadLarge": true, "readId": read_id })
    );
    assert_eq!(
        sample("repositoryDiffOptionsSchema", &RepositoryDiffOptions::default()),
        json!({})
    );
    assert_eq!(options.validate(), Ok(()));
    assert_eq!(RepositoryDiffOptions::default().validate(), Ok(()));
    assert_eq!(context(101).validate(), Err(Invalid("diff context lines")));
    let unnamed = RepositoryDiffOptions {
        read_id: Some("not-a-uuid".to_owned()),
        ..RepositoryDiffOptions::default()
    };
    assert_eq!(unnamed.validate(), Err(Invalid("diff read id")));
    let parse = |document: serde_json::Value| serde_json::from_value::<RepositoryDiffOptions>(document);
    assert_eq!(parse(json!({})).unwrap(), RepositoryDiffOptions::default());
    assert_eq!(parse(json!({ "contextLines": 0 })).unwrap(), context(0));
    for document in [
        json!({ "includeImages": null }),
        json!({ "includeImages": "yes" }),
        json!({ "contextLines": -1 }),
        json!({ "contextLines": 1.5 }),
        json!({ "contextLines": 256 }),
        json!({ "contextLines": null }),
        json!({ "readId": null }),
        json!({ "includeImages": true, "url": "file:///secret" }),
    ] {
        assert!(parse(document.clone()).is_err(), "{document}");
    }

    let request = RepositoryDiffRequest {
        id: repository_id(),
        target: commit_target(&"b".repeat(40), "image.png"),
        whitespace: RepositoryDiffWhitespace::Normal,
        options: Some(options),
    };
    let document = sample("repositoryDiffRequestSchema", &request);
    assert_eq!(document["options"]["includeImages"], json!(true));
    assert_eq!(
        serde_json::from_value::<RepositoryDiffRequest>(document.clone()).unwrap(),
        request
    );
    assert_eq!(request.validate(), Ok(()));
    let bare = RepositoryDiffRequest {
        options: None,
        target: working(Untracked, "a.txt"),
        ..request.clone()
    };
    let bare_document = sample("repositoryDiffRequestSchema", &bare);
    assert!(bare_document.get("options").is_none());
    assert_eq!(
        serde_json::from_value::<RepositoryDiffRequest>(bare_document).unwrap(),
        bare
    );
    let changed = |change: fn(&mut RepositoryDiffRequest)| {
        let mut request = request.clone();
        change(&mut request);
        request.validate()
    };
    assert_eq!(
        changed(|request| request.id = "repo-1".to_owned()),
        Err(Invalid("repository id"))
    );
    assert_eq!(
        changed(|request| request.target = working(Untracked, "../secret")),
        Err(Invalid("diff file path"))
    );
    assert_eq!(
        changed(|request| request.options = Some(context(200))),
        Err(Invalid("diff context lines"))
    );
    for (key, value) in [
        ("options", json!(null)),
        ("whitespace", json!(null)),
        ("extra", json!(1)),
    ] {
        let mut altered = document.clone();
        altered[key] = value;
        assert!(
            serde_json::from_value::<RepositoryDiffRequest>(altered).is_err(),
            "{key}"
        );
    }
    for key in ["id", "target", "whitespace"] {
        let mut altered = document.clone();
        altered.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<RepositoryDiffRequest>(altered).is_err(),
            "{key}"
        );
    }

    let cancel = RepositoryDiffCancel {
        id: repository_id(),
        read_id: read_id.to_owned(),
    };
    assert_eq!(
        sample("repositoryDiffCancelSchema", &cancel),
        json!({ "id": repository_id(), "readId": read_id })
    );
    assert_eq!(cancel.validate(), Ok(()));
    let unnamed = RepositoryDiffCancel {
        read_id: "1".to_owned(),
        ..cancel.clone()
    };
    assert_eq!(unnamed.validate(), Err(Invalid("diff read id")));
    let elsewhere = RepositoryDiffCancel {
        id: "repo".to_owned(),
        ..cancel
    };
    assert_eq!(elsewhere.validate(), Err(Invalid("repository id")));
    assert!(serde_json::from_value::<RepositoryDiffCancel>(json!({ "id": repository_id() })).is_err());
    assert!(serde_json::from_value::<RepositoryDiffCancel>(
        json!({ "id": repository_id(), "readId": read_id, "extra": 1 })
    )
    .is_err());
}

#[test]
fn writes_and_reads_a_diff_as_the_contract_describes_it() {
    let target = working(Unstaged, "file.txt");
    let text = RepositoryDiff {
        repository_id: repository_id(),
        target: target.clone(),
        state: RepositoryDiffState::Text,
        content: "@@ -1 +1 @@\n-old\n+new\n".to_owned(),
        byte_length: Some(22),
        message: None,
        snapshot: Some("5".repeat(64)),
        binary_metadata: None,
        images: None,
    };
    let document = sample("repositoryDiffSchema", &text);
    assert_eq!(
        document,
        json!({
            "repositoryId": repository_id(),
            "target": { "kind": "working", "area": "unstaged", "path": "file.txt", "previousPath": null },
            "state": "text",
            "content": "@@ -1 +1 @@\n-old\n+new\n",
            "byteLength": 22,
            "message": null,
            "snapshot": "5".repeat(64),
        })
    );
    assert_eq!(
        serde_json::from_value::<RepositoryDiff>(document.clone()).unwrap(),
        text
    );
    let keys: Vec<&String> = document.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "repositoryId",
            "target",
            "state",
            "content",
            "byteLength",
            "message",
            "snapshot"
        ]
    );

    let binary = RepositoryDiff {
        state: RepositoryDiffState::Binary,
        content: String::new(),
        message: Some("Binary changes do not have an inline text diff.".to_owned()),
        binary_metadata: sizes(None, Some(4)),
        images: Some(RepositoryDiffImages {
            before: RepositoryImageSide::Missing,
            after: RepositoryImageSide::TooLarge,
        }),
        ..text.clone()
    };
    let document = sample("repositoryDiffSchema", &binary);
    assert_eq!(
        document["binaryMetadata"],
        json!({ "beforeBytes": null, "afterBytes": 4 })
    );
    assert_eq!(
        document["images"],
        json!({ "before": { "state": "missing" }, "after": { "state": "too-large" } })
    );
    assert_eq!(
        serde_json::from_value::<RepositoryDiff>(document.clone()).unwrap(),
        binary
    );
    for state in [
        (RepositoryDiffState::Text, "text"),
        (RepositoryDiffState::Binary, "binary"),
        (RepositoryDiffState::TooLarge, "too-large"),
        (RepositoryDiffState::Unavailable, "unavailable"),
    ] {
        assert_eq!(serde_json::to_value(state.0).unwrap(), json!(state.1));
    }
    for (key, value) in [
        ("state", json!("invented")),
        ("binaryMetadata", json!(null)),
        ("binaryMetadata", json!({ "beforeBytes": 1 })),
        ("binaryMetadata", json!({ "beforeBytes": 1, "afterBytes": -1 })),
        ("images", json!(null)),
        (
            "images",
            json!({ "before": { "state": "missing" }, "after": { "state": "ready" } }),
        ),
        ("extra", json!(true)),
    ] {
        let mut altered = document.clone();
        altered[key] = value.clone();
        assert!(
            serde_json::from_value::<RepositoryDiff>(altered).is_err(),
            "{key}: {value}"
        );
    }
    for key in ["byteLength", "message", "snapshot", "content"] {
        let mut altered = document.clone();
        altered.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<RepositoryDiff>(altered).is_err(), "{key}");
    }
}

// ---------------------------------------------------------------------------------------------
// tests/unit/diff-performance.test.ts
// ---------------------------------------------------------------------------------------------

/// Explicit benchmark:
/// `cargo test -p git-workbench-core --release -- --ignored --nocapture records_working_diff_reads`
#[tokio::test]
#[ignore = "benchmark: 30,000 files"]
async fn records_working_diff_reads_with_10k_tracked_10k_untracked_and_10k_ignored_files() {
    let repository = TempRepo::init().await;
    let mut source = String::from(
        "commit refs/heads/main\ncommitter Scale Author <scale@test.invalid> 1700000000 +0000\ndata 5\nFirst\nM 100644 inline .gitignore\ndata 8\n*.cache\n\n",
    );
    for index in 0..10_000 {
        source.push_str(&format!(
            "M 100644 inline packages/pkg-{}/file-{index}.txt\ndata 5\nbase\n\n",
            index / 10
        ));
    }
    source.push('\n');
    let slow = |args: &[&str]| {
        (
            args.iter().map(|value| (*value).to_owned()).collect::<Vec<String>>(),
            RunOptions::new(&repository.path).timeout_ms(120_000),
        )
    };
    let (args, options) = slow(&["fast-import", "--quiet"]);
    repository.runner.run(&args, options.stdin(source)).await.unwrap();
    let (args, options) = slow(&["reset", "--hard", "HEAD"]);
    repository.runner.run(&args, options).await.unwrap();
    for index in 0..10_000 {
        let folder = format!("packages/pkg-{}", index / 10);
        repository.write(&format!("{folder}/untracked-{index}.txt"), "new\n");
        repository.write(&format!("{folder}/ignored-{index}.cache"), "cached\n");
    }
    let path = "packages/pkg-0/file-0.txt";
    repository.write(path, "changed\n");

    let runner = Observing::new(&repository);
    let mut samples = Vec::new();
    let mut snapshot: Option<String> = None;
    for _ in 0..7 {
        let started = std::time::Instant::now();
        let diff = read_repository_diff(&runner, input(&repository, working(Unstaged, path)))
            .await
            .unwrap();
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        let status_ms = runner.status_runs.lock().unwrap().last().copied().unwrap();
        let status_bytes = runner.status_output().len();
        samples.push(json!({ "totalMs": total_ms, "statusMs": status_ms, "statusBytes": status_bytes }));
        assert!(diff.content.contains("+changed"));
        if let Some(previous) = &snapshot {
            assert_eq!(diff.snapshot.as_ref(), Some(previous));
        }
        snapshot = diff.snapshot;
        // The selected tracked diff must not transport 20,000 unrelated visibility records.
        assert!(status_bytes < 1_024, "{status_bytes} bytes of status");
    }
    let report = json!({
        "platform": std::env::consts::OS,
        "git": repository.git(&["version"]).await,
        "trackedFiles": 10_001,
        "untrackedFiles": 10_000,
        "ignoredFiles": 10_000,
        "directories": 1_002,
        "samples": samples,
    });
    eprintln!("{report}");
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
}

// ---------------------------------------------------------------------------------------------
// The Git processes of a read
// ---------------------------------------------------------------------------------------------

/// Runs real Git and records every command it is asked to run.
struct Counting {
    inner: Arc<GitRunner>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Counting {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: repository.runner.clone(),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// The commands since the last call, each as its name and, for `cat-file`, what it asks.
    fn take(&self) -> Vec<String> {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        calls
            .iter()
            .map(|args| {
                let known = [
                    "status",
                    "diff",
                    "diff-tree",
                    "rev-parse",
                    "cat-file",
                    "config",
                    "ls-files",
                ];
                let at = args
                    .iter()
                    .position(|argument| known.contains(&argument.as_str()))
                    .unwrap_or_else(|| panic!("unexpected command {args:?}"));
                match args[at].as_str() {
                    "cat-file" => format!("cat-file {}", args[at + 1]),
                    name => name.to_owned(),
                }
            })
            .collect()
    }
}

#[async_trait]
impl GitRun for Counting {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn starts_no_more_git_processes_than_a_read_needs() {
    let repository = TempRepo::init().await;
    repository.write("notes.txt", "one\n");
    repository.write("image.png", png_fixture());
    repository.write("moved.png", png_fixture());
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "base"]).await;
    repository.write("notes.txt", "two\n");
    repository.write("image.png", [png_fixture(), vec![0]].concat());
    repository.git(&["mv", "moved.png", "renamed.png"]).await;
    repository.git(&["commit", "-qam", "change"]).await;
    let head = repository.head().await;
    let runner = Counting::new(&repository);
    let read = |target: RepositoryDiffTarget, images: bool| {
        let mut request = input(&repository, target);
        if images {
            request = request.options(with_images());
        }
        let runner = &runner;
        async move {
            let diff = read_repository_diff(runner, request).await.unwrap();
            (diff, runner.take())
        }
    };
    let renamed = |commit_id: &str| RepositoryDiffTarget::Commit {
        commit_id: commit_id.to_owned(),
        path: "renamed.png".to_owned(),
        previous_path: Some("moved.png".to_owned()),
    };

    // Text: one command that checks the target and one that reads the patch, asked for images
    // or not.
    let (diff, commands) = read(commit_target(&head, "notes.txt"), true).await;
    assert_eq!(diff.state, RepositoryDiffState::Text);
    assert_eq!(commands, ["cat-file -e", "diff-tree"]);

    // An image: the size of each blob, and each blob when the images are asked for. The patch
    // names both blobs, so nothing is run to identify them.
    let (diff, commands) = read(commit_target(&head, "image.png"), false).await;
    assert_eq!(diff.binary_metadata, sizes(Some(586), Some(587)));
    assert_eq!(commands, ["cat-file -e", "diff-tree", "cat-file -s", "cat-file -s"]);
    let (diff, commands) = read(commit_target(&head, "image.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(586), Some(587)));
    assert!(diff.images.is_some_and(|images| images.before.is_ready()));
    assert_eq!(
        commands,
        [
            "cat-file -e",
            "diff-tree",
            "cat-file -s",
            "cat-file -s",
            "cat-file blob",
            "cat-file blob"
        ]
    );

    // A rename without changes: the patch names no blob. It is identified once, for the sizes and
    // for the images, and being the same on both sides it is measured and read once.
    let (diff, commands) = read(renamed(&head), false).await;
    assert_eq!(diff.binary_metadata, sizes(Some(586), Some(586)));
    assert_eq!(commands, ["cat-file -e", "diff-tree", "rev-parse", "cat-file -s"]);
    let (diff, commands) = read(renamed(&head), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(586), Some(586)));
    let images = diff.images.unwrap();
    assert!(images.before.is_ready());
    assert_eq!(images.before, images.after);
    assert_eq!(
        commands,
        ["cat-file -e", "diff-tree", "rev-parse", "cat-file -s", "cat-file blob"]
    );

    // The working tree: the status that finds the change, then the patch.
    repository.write("notes.txt", "three\n");
    repository.write("image.png", png_fixture());
    repository.write("new.txt", "new\n");
    repository.write("new.png", png_fixture());
    for target in [working(Unstaged, "notes.txt"), working(Untracked, "new.txt")] {
        let (diff, commands) = read(target, true).await;
        assert_eq!(diff.state, RepositoryDiffState::Text);
        assert_eq!(commands, ["status", "diff"]);
    }
    // The file on disk is the second image: it is measured and read without Git.
    let (diff, commands) = read(working(Unstaged, "image.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(587), Some(586)));
    assert!(diff.images.is_some_and(|images| images.after.is_ready()));
    assert_eq!(commands, ["status", "diff", "cat-file -s", "cat-file blob"]);
    let (diff, commands) = read(working(Untracked, "new.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(0), Some(586)));
    assert!(diff.images.is_some_and(|images| images.after.is_ready()));
    assert_eq!(commands, ["status", "diff"]);

    repository.git(&["add", "."]).await;
    let (diff, commands) = read(working(Staged, "notes.txt"), true).await;
    assert_eq!(diff.state, RepositoryDiffState::Text);
    assert_eq!(commands, ["status", "diff"]);
    let (diff, commands) = read(working(Staged, "image.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(587), Some(586)));
    assert_eq!(
        commands,
        [
            "status",
            "diff",
            "cat-file -s",
            "cat-file -s",
            "cat-file blob",
            "cat-file blob"
        ]
    );
    // A side that does not exist costs nothing.
    let (diff, commands) = read(working(Staged, "new.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(0), Some(586)));
    assert_eq!(commands, ["status", "diff", "cat-file -s", "cat-file blob"]);

    // Amending: two commands find the commit to compare with.
    let (diff, commands) = read(amend("notes.txt"), true).await;
    assert_eq!(diff.state, RepositoryDiffState::Text);
    assert_eq!(commands, ["rev-parse", "rev-parse", "diff"]);
    let (diff, commands) = read(amend("new.png"), true).await;
    assert_eq!(diff.binary_metadata, sizes(Some(0), Some(586)));
    assert_eq!(
        commands,
        ["rev-parse", "rev-parse", "diff", "cat-file -s", "cat-file blob"]
    );
}

/// The working tree has no such path any more, and the system says "not a directory" about it.
#[tokio::test]
async fn shows_the_deletion_of_a_file_whose_folder_is_a_file_now() {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("folder/child.txt", "child\n", "child").await;
    std::fs::remove_dir_all(repository.path.join("folder")).unwrap();
    repository.write("folder", "a file\n");
    let unstaged = diff(&repository, working(Unstaged, "folder/child.txt")).await;
    assert_eq!(unstaged.state, RepositoryDiffState::Text);
    assert!(unstaged.content.contains("\n-child\n"), "{}", unstaged.content);
    assert!(unstaged.snapshot.is_some());
    repository.git(&["add", "--all"]).await;
    let staged = diff(&repository, working(Staged, "folder/child.txt")).await;
    assert!(staged.content.contains("\n-child\n"), "{}", staged.content);
}
