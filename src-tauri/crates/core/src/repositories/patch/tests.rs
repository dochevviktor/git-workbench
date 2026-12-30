use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::error::{ErrorCode, GitCommandError, GitError, OutputStream};
use crate::ipc::channels;
use crate::ipc::inspector::{can_invoke_inspector, InspectorKind};
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, TempRepo};
use crate::text::utf16_len;

const OWNER: OwnerId = 1;
const SNAPSHOT: &str = "snapshot-at-preflight";

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

/// A repository with one commit and a patch that edits, adds and renames a file.
struct Fixture {
    repository: TempRepo,
    /// The staged difference the patch describes, byte for byte.
    bytes: Vec<u8>,
    /// The index after the patch is applied.
    index: String,
    /// Where the patch is saved.
    path: PathBuf,
    head: String,
    previews: PatchPreviews,
}

async fn raw(repository: &TempRepo, args: &[&str]) -> Vec<u8> {
    repository.try_git(args).await.unwrap().stdout
}

async fn fixture() -> Fixture {
    let repository = TempRepo::init().await;
    repository.git(&["config", "user.name", "Patch Fixture"]).await;
    repository.git(&["config", "user.email", "patch@example.test"]).await;
    repository.git(&["config", "core.autocrlf", "false"]).await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("change.txt", "before\r\n");
    repository.write("old name.txt", "unchanged\n");
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "Baseline"]).await;
    let head = repository.head().await;
    repository.write("change.txt", "after\r\n");
    repository.write("added café.txt", "new file\n");
    repository.git(&["mv", "old name.txt", "new name.txt"]).await;
    repository.git(&["add", "."]).await;
    let bytes = raw(&repository, &["diff", "--cached", "--binary", "--full-index"]).await;
    let index = repository.git(&["ls-files", "--stage"]).await;
    repository.git(&["reset", "--hard", "HEAD"]).await;
    let path = repository.sibling("mixed.patch");
    std::fs::write(&path, &bytes).unwrap();
    Fixture {
        repository,
        bytes,
        index,
        path,
        head,
        previews: PatchPreviews::new(),
    }
}

impl Fixture {
    async fn run(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    /// Everything a preflight must leave alone: status, references, reflog, index, both
    /// differences and the bytes of the edited file.
    async fn snapshot(&self) -> Vec<String> {
        vec![
            self.run(&["status", "--porcelain=v2"]).await,
            self.run(&["show-ref"]).await,
            self.run(&["reflog", "--format=%H %gs"]).await,
            self.run(&["ls-files", "--stage"]).await,
            self.run(&["diff", "--binary"]).await,
            self.run(&["diff", "--cached", "--binary"]).await,
            hex::encode(std::fs::read(self.repository.path.join("change.txt")).unwrap()),
        ]
    }

    async fn preview(&self, bytes: impl Into<Vec<u8>>) -> RepositoryPatchPreview {
        self.try_preview(bytes).await.unwrap()
    }

    async fn try_preview(&self, bytes: impl Into<Vec<u8>>) -> Result<RepositoryPatchPreview> {
        self.previews
            .prepare(
                &*self.repository.runner,
                OWNER,
                &repository_id(),
                &self.repository.path,
                bytes.into(),
                &self.path.to_string_lossy(),
                SNAPSHOT,
            )
            .await
    }

    /// What the repository facade does with a reviewed preview: take it, check it once more and
    /// hand exactly those bytes to Git.
    async fn apply(&self, token: &str) -> Result<CommandResult> {
        let entry = self.previews.take(OWNER, &repository_id(), token)?;
        validate_patch(&*self.repository.runner, &self.repository.path, &entry.bytes).await?;
        self.repository
            .runner
            .run(
                &git_args!["apply", "--3way", "--whitespace=nowarn", "-"],
                RunOptions::new(&self.repository.path)
                    .stdin(entry.bytes)
                    .timeout_ms(120_000)
                    .max_output_bytes(64 * 1024),
            )
            .await
    }

    async fn validate(&self, bytes: &[u8]) -> Result<()> {
        validate_patch(&*self.repository.runner, &self.repository.path, bytes).await
    }
}

fn code(error: &Error) -> ErrorCode {
    error
        .as_expected()
        .unwrap_or_else(|| panic!("expected a user-facing failure, got {error:?}"))
        .code
}

/// The message of a refusal that is the user's to correct.
fn refusal<T: std::fmt::Debug>(result: Result<T>) -> String {
    let error = result.unwrap_err();
    assert_eq!(code(&error), ErrorCode::InvalidRequest, "{error:?}");
    error.to_string()
}

enum Step {
    Output(Vec<u8>),
    Fail(String),
    /// Hangs until the command is cancelled.
    WaitForCancel,
    /// Hangs until notified, deaf to cancellation, then succeeds with this output.
    WaitFor(Arc<Notify>, Vec<u8>),
    Stop(fn() -> Error),
}

type Script = Box<dyn Fn(&[String]) -> Step + Send + Sync>;

/// Answers each command from a script and records what it was asked to run.
struct Scripted {
    script: Script,
    calls: std::sync::Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(script: impl Fn(&[String]) -> Step + Send + Sync + 'static) -> Self {
        Self {
            script: Box::new(script),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// A patch touching `change.txt` that passes every check.
    fn accepting() -> Self {
        Self::new(|args| {
            if has(args, "--numstat") {
                Step::Output(b"1\t1\tchange.txt\0".to_vec())
            } else {
                Step::Output(Vec::new())
            }
        })
    }

    fn calls(&self) -> Vec<(Vec<String>, RunOptions)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        let succeeded = |stdout: Vec<u8>| CommandResult {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        };
        match (self.script)(args) {
            Step::Output(stdout) => Ok(succeeded(stdout)),
            Step::Fail(stderr) => Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(1),
                signal: None,
                stdout: Vec::new(),
                stderr,
            }))
            .into()),
            Step::WaitForCancel => {
                options
                    .cancel
                    .expect("a preflight command can be cancelled")
                    .cancelled()
                    .await;
                Err(GitError::Cancelled.into())
            }
            Step::WaitFor(gate, stdout) => {
                gate.notified().await;
                Ok(succeeded(stdout))
            }
            Step::Stop(error) => Err(error()),
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

/// Forwards to the fixture's runner and records the commands with their options.
struct Recording {
    inner: Arc<crate::git::GitRunner>,
    calls: std::sync::Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Recording {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: Arc::clone(&repository.runner),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Vec<String>, RunOptions)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn has(args: &[String], argument: &str) -> bool {
    args.iter().any(|candidate| candidate == argument)
}

const SMALL_PATCH: &[u8] = b"--- a/change.txt\n+++ b/change.txt\n@@ -1 +1 @@\n-before\n+after\n";
const NUMSTAT: &[u8] = b"1\t1\tchange.txt\0";

/// A preflight of [`SMALL_PATCH`] in an empty directory, where no path is a symbolic link.
async fn scripted_preview(
    previews: &PatchPreviews,
    runner: &Scripted,
    owner: OwnerId,
    id: &str,
) -> Result<RepositoryPatchPreview> {
    let directory = temporary_directory("git-workbench-patch-test-");
    previews
        .prepare(
            runner,
            owner,
            id,
            directory.path(),
            SMALL_PATCH.to_vec(),
            "Clipboard",
            SNAPSHOT,
        )
        .await
}

/// How many previews are kept and how many are in preparation.
fn held(previews: &PatchPreviews) -> (usize, usize) {
    let state = lock(&previews.state);
    (state.entries.len(), state.pending.len())
}

/// Lets timers that are due run their tasks.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------------------------
// The service's own cases.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn preflights_and_cancels_without_changing_git_then_stages_exact_mixed_add_edit_rename_bytes() {
    let f = fixture().await;
    let before = f.snapshot().await;
    let first = f.preview(read_patch_file(&f.path).await.unwrap()).await;
    assert_eq!(first.state, PatchPreviewState::Clean);
    assert_eq!(first.message, "Patch can be applied without conflicts");
    assert_eq!(first.location, f.path.to_string_lossy());
    assert_eq!(first.byte_length as usize, f.bytes.len());
    assert!(is_uuid(&first.token));
    sample("repositoryPatchPreviewSchema", &first);
    assert_eq!(f.snapshot().await, before);
    f.previews.release(OWNER, Some(&repository_id()), Some(&first.token));
    assert_eq!(f.snapshot().await, before);
    let released = f.apply(&first.token).await.unwrap_err();
    assert_eq!(code(&released), ErrorCode::StaleSnapshot);
    assert_eq!(
        released.to_string(),
        "The patch preview expired. Select the patch again."
    );

    let preview = f.preview(f.bytes.clone()).await;
    // Application uses the bytes already reviewed, even if the original file changes.
    std::fs::write(&f.path, "not a patch").unwrap();
    f.apply(&preview.token).await.unwrap();
    assert_eq!(f.run(&["ls-files", "--stage"]).await, f.index);
    let staged = raw(&f.repository, &["diff", "--cached", "--binary", "--full-index"]).await;
    assert!(staged == f.bytes);
    assert_eq!(f.repository.read("change.txt"), "after\r\n");
    assert_eq!(f.run(&["diff"]).await, "");
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, f.head);
    assert_eq!(f.snapshot().await[1..3], before[1..3]);
    // A preview is applied once.
    assert_eq!(
        code(&f.apply(&preview.token).await.unwrap_err()),
        ErrorCode::StaleSnapshot
    );
}

#[tokio::test]
async fn rejects_cross_owner_tokens_malformed_and_unsafe_paths_without_mutation() {
    let f = fixture().await;
    let preview = f.preview(f.bytes.clone()).await;
    let id = repository_id();
    let other_repository = format!("repo-{}", "b".repeat(64));
    for (owner, repository) in [(2, id.as_str()), (OWNER, other_repository.as_str())] {
        let wrong = f.previews.take(owner, repository, &preview.token).unwrap_err();
        assert_eq!(code(&wrong), ErrorCode::StaleSnapshot);
    }
    // The preview is still its owner's, and carries the snapshot it was checked against, so that
    // a checkout changed since then can be recognised.
    let entry = f.previews.take(OWNER, &id, &preview.token).unwrap();
    assert_eq!(entry.snapshot, SNAPSHOT);
    assert_eq!(entry.owner, OWNER);
    assert_eq!(entry.repository_id, id);
    assert_eq!(entry.preview, preview);
    assert!(entry.bytes == f.bytes);

    f.repository.write("change.txt", "external edit\n");
    let before = f.snapshot().await;
    for bytes in [
        &b"malformed"[..],
        b"--- /tmp/escape\n+++ /tmp/escape\n@@ -0,0 +1 @@\n+bad\n",
        b"--- /dev/null\n+++ b/../escape\n@@ -0,0 +1 @@\n+bad\n",
        b"--- /dev/null\n+++ b/.git/config\n@@ -0,0 +1 @@\n+bad\n",
    ] {
        let invalid = f.preview(bytes).await;
        assert_eq!(invalid.state, PatchPreviewState::Invalid);
        assert_eq!(invalid.byte_length as usize, bytes.len());
        sample("repositoryPatchPreviewSchema", &invalid);
        let refused = f.apply(&invalid.token).await.unwrap_err();
        assert_eq!(code(&refused), ErrorCode::InvalidRequest);
        assert_eq!(refused.to_string(), invalid.message);
        // The refusal consumed the preview.
        assert_eq!(
            code(&f.apply(&invalid.token).await.unwrap_err()),
            ErrorCode::StaleSnapshot
        );
    }
    assert_eq!(f.snapshot().await, before);
    assert_eq!(held(&f.previews), (0, 0));
}

#[tokio::test]
async fn reports_a_warning_on_repeat_and_preserves_the_staged_result_through_a_three_way_application() {
    let f = fixture().await;
    let preview = f.preview(f.bytes.clone()).await;
    f.apply(&preview.token).await.unwrap();
    let before = f.snapshot().await;
    let repeat = f.preview(f.bytes.clone()).await;
    assert_eq!(repeat.state, PatchPreviewState::Warning);
    assert!(
        repeat
            .message
            .starts_with("Patch may conflict. Apply will attempt a three-way merge.\nerror: "),
        "{}",
        repeat.message
    );
    sample("repositoryPatchPreviewSchema", &repeat);
    // Whether Git accepts the repetition or not, what is staged stays as it is.
    let _ = f.apply(&repeat.token).await;
    assert_eq!(f.snapshot().await, before);
}

#[tokio::test]
async fn leaves_real_three_way_conflicts_visible_for_resolution_and_does_not_create_commits() {
    let f = fixture().await;
    f.repository.write("change.txt", "different\r\n");
    f.run(&["add", "."]).await;
    f.run(&["commit", "-qm", "Diverged"]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    let preview = f.preview(f.bytes.clone()).await;
    assert_eq!(preview.state, PatchPreviewState::Warning);
    let failed = f.apply(&preview.token).await.unwrap_err();
    assert!(failed.is_git_command());
    assert!(f.run(&["ls-files", "--unmerged"]).await.contains("change.txt"));
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, head);
}

#[tokio::test]
async fn bounds_files_refuses_symlink_traversal_and_malformed_mailboxes_and_cleans_up_on_tab_close() {
    let f = fixture().await;
    assert_eq!(
        refusal(checked_patch(Vec::new())),
        "Choose a nonempty patch no larger than 8 MiB."
    );
    assert_eq!(
        refusal(checked_patch(vec![0; 8 * 1024 * 1024 + 1])),
        "Choose a nonempty patch no larger than 8 MiB."
    );
    assert_eq!(checked_patch(vec![7; 8 * 1024 * 1024]).unwrap().len(), 8 * 1024 * 1024);
    assert!(read_patch_file(&f.repository.path).await.is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.repository.root.path(), f.repository.path.join("link")).unwrap();
        let unsafe_patch = f
            .preview(&b"--- /dev/null\n+++ b/link/escape\n@@ -0,0 +1 @@\n+bad\n"[..])
            .await;
        assert_eq!(unsafe_patch.state, PatchPreviewState::Invalid);
        assert_eq!(unsafe_patch.message, "Patch paths must not follow symbolic links.");
    }
    let separator = format!("From {} Mon Sep 17 00:00:00 2001\n", f.head);
    let mut twice = Vec::new();
    for _ in 0..2 {
        twice.extend_from_slice(separator.as_bytes());
        twice.extend_from_slice(&f.bytes);
    }
    let mailbox = f.preview(twice).await;
    assert_eq!(mailbox.state, PatchPreviewState::Invalid);
    assert!(
        mailbox.message.starts_with(
            "Mailbox patch 2 of 2 could not be applied. Import and resolve it separately. The index and working files are unchanged.\n"
        ),
        "{}",
        mailbox.message
    );

    let valid = f.preview(f.bytes.clone()).await;
    // Closing the repository tab releases everything the window holds for it.
    f.previews.release(OWNER, Some(&repository_id()), None);
    assert_eq!(
        code(&f.apply(&valid.token).await.unwrap_err()),
        ErrorCode::StaleSnapshot
    );
    assert_eq!(held(&f.previews), (0, 0));
}

#[tokio::test]
async fn applies_a_patch_with_non_utf8_content_byte_for_byte() {
    let f = fixture().await;
    f.repository.write("change.txt", [0xff, 0x0a]);
    let patch = raw(&f.repository, &["diff", "--binary", "--full-index", "--", "change.txt"]).await;
    assert!(patch.contains(&0xff));
    assert!(String::from_utf8(patch.clone()).is_err());
    f.run(&["reset", "--hard", "HEAD"]).await;

    let preview = f.preview(patch.clone()).await;
    assert_eq!(preview.state, PatchPreviewState::Clean);
    assert_eq!(preview.byte_length as usize, patch.len());
    f.apply(&preview.token).await.unwrap();
    assert_eq!(
        std::fs::read(f.repository.path.join("change.txt")).unwrap(),
        [0xff, 0x0a]
    );
}

#[test]
fn keeps_patch_capabilities_out_of_inspectors_and_rejects_renderer_supplied_content_or_flags() {
    for kind in [
        InspectorKind::CommitDetails,
        InspectorKind::FileHistory,
        InspectorKind::Blame,
    ] {
        for channel in [
            channels::REPOSITORY_COPY_PATCH,
            channels::REPOSITORY_PREVIEW_PATCH,
            channels::REPOSITORY_APPLY_PATCH,
            channels::REPOSITORY_RELEASE_PATCH,
        ] {
            assert!(!can_invoke_inspector(kind, channel, &json!({})));
        }
    }
    assert!(serde_json::from_value::<RepositoryPatchApplyRequest>(json!({
        "id": "repo",
        "token": "token",
        "content": "patch",
        "args": ["--unsafe-paths"]
    }))
    .is_err());
    // Without the extras the shape is accepted, and validation refuses the values.
    let request: RepositoryPatchApplyRequest =
        serde_json::from_value(json!({ "id": "repo", "token": "token" })).unwrap();
    assert!(request.validate().is_err());
}

#[tokio::test]
async fn preflights_a_mailbox_using_a_temporary_index_preserves_cancel_and_stages_its_net_result_without_commits() {
    let f = fixture().await;
    f.repository.write("change.txt", "first change\r\n");
    f.run(&["add", "."]).await;
    f.run(&["commit", "-qm", "First mailed change"]).await;
    f.repository.write("change.txt", "second change\r\n");
    f.repository.write("mail.txt", "mail content\n");
    f.run(&["add", "."]).await;
    f.run(&["commit", "-qm", "Second mailed change"]).await;
    let expected = f.run(&["ls-files", "--stage"]).await;
    let bytes = raw(&f.repository, &["format-patch", "--stdout", "--binary", "-2"]).await;
    f.run(&["reset", "--hard", &f.head]).await;
    let before = f.snapshot().await;

    let cancelled = f.preview(bytes.clone()).await;
    assert_eq!(cancelled.state, PatchPreviewState::Clean);
    assert_eq!(
        cancelled.message,
        "2 patches can be applied and staged together without creating commits"
    );
    // The preview reports the size of the mailbox that was read, not of the delta it stages.
    assert_eq!(cancelled.byte_length as usize, bytes.len());
    sample("repositoryPatchPreviewSchema", &cancelled);
    assert_eq!(f.snapshot().await, before);
    f.previews
        .release(OWNER, Some(&repository_id()), Some(&cancelled.token));
    assert_eq!(f.snapshot().await, before);

    let preview = f.preview(bytes.clone()).await;
    f.apply(&preview.token).await.unwrap();
    assert_eq!(f.run(&["ls-files", "--stage"]).await, expected);
    assert_eq!(f.run(&["rev-parse", "HEAD"]).await, f.head);
    assert_eq!(f.run(&["diff"]).await, "");
    assert_eq!(f.repository.read("change.txt"), "second change\r\n");
}

#[cfg(unix)]
#[tokio::test]
async fn round_trips_quoted_tab_newline_backslash_and_leading_dash_paths() {
    let f = fixture().await;
    let paths = [
        "line\nbreak.txt",
        "tab\tname.txt",
        "back\\slash.txt",
        "-option café.txt",
    ];
    for path in paths {
        f.repository.write(path, [255, 13, 10, 97]);
    }
    let mut add = vec!["add", "--"];
    add.extend(paths);
    f.run(&add).await;
    let expected = f.run(&["ls-files", "--stage"]).await;
    let patch = raw(
        &f.repository,
        &[
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
    )
    .await;
    f.run(&["reset", "--hard", "HEAD"]).await;

    let preview = f.preview(patch).await;
    assert_eq!(preview.state, PatchPreviewState::Clean, "{}", preview.message);
    f.apply(&preview.token).await.unwrap();
    assert_eq!(f.run(&["ls-files", "--stage"]).await, expected);
    for path in paths {
        assert_eq!(std::fs::read(f.repository.path.join(path)).unwrap(), [255, 13, 10, 97]);
    }
}

#[tokio::test]
async fn round_trips_binary_additions_deletions_and_header_like_hunk_text_without_rewriting_bytes() {
    let f = fixture().await;
    let binary = [0, 1, 255, 128, 13, 10];
    f.repository.write("binary.bin", binary);
    f.repository
        .write("change.txt", "++ /etc/not-a-patch-path\n-- /etc/not-a-patch-path\n");
    f.run(&["rm", "old name.txt"]).await;
    f.run(&["add", "."]).await;
    let patch = raw(
        &f.repository,
        &[
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
    )
    .await;
    assert!(String::from_utf8_lossy(&patch).contains("\n+++ /etc/not-a-patch-path\n"));
    let index = f.run(&["ls-files", "--stage"]).await;
    f.run(&["reset", "--hard", "HEAD"]).await;

    let preview = f.preview(patch).await;
    assert_eq!(preview.state, PatchPreviewState::Clean, "{}", preview.message);
    f.apply(&preview.token).await.unwrap();
    assert_eq!(f.run(&["ls-files", "--stage"]).await, index);
    assert_eq!(std::fs::read(f.repository.path.join("binary.bin")).unwrap(), binary);
    assert_eq!(f.run(&["diff"]).await, "");
}

// ---------------------------------------------------------------------------------------------
// Reading a patch file.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_only_regular_files_within_the_size_limit() {
    let directory = temporary_directory("git-workbench-patch-test-");
    let path = |name: &str| directory.path().join(name);
    let limit = 8 * 1024 * 1024;

    std::fs::write(path("small.patch"), [0xff, 0, b'\r', b'\n']).unwrap();
    assert_eq!(
        read_patch_file(&path("small.patch")).await.unwrap(),
        [0xff, 0, b'\r', b'\n']
    );
    std::fs::write(path("exact.patch"), vec![b'x'; limit]).unwrap();
    assert_eq!(read_patch_file(&path("exact.patch")).await.unwrap().len(), limit);
    std::fs::write(path("over.patch"), vec![b'x'; limit + 1]).unwrap();
    assert_eq!(
        refusal(read_patch_file(&path("over.patch")).await),
        "Choose a nonempty patch no larger than 8 MiB."
    );
    std::fs::write(path("empty.patch"), "").unwrap();
    assert_eq!(
        refusal(read_patch_file(&path("empty.patch")).await),
        "Choose a nonempty patch no larger than 8 MiB."
    );
    let missing = read_patch_file(&path("missing.patch")).await.unwrap_err();
    assert!(missing.is_not_found() && !missing.is_expected());
    #[cfg(unix)]
    {
        assert_eq!(
            refusal(read_patch_file(directory.path()).await),
            "Choose a regular patch file."
        );
        // A link to a regular file is read as that file.
        std::os::unix::fs::symlink(path("small.patch"), path("linked.patch")).unwrap();
        assert_eq!(read_patch_file(&path("linked.patch")).await.unwrap().len(), 4);
    }
    #[cfg(target_os = "linux")]
    {
        // A pipe without a writer is refused without waiting for one.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            path("pipe.patch").as_path(),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(5), read_patch_file(&path("pipe.patch")))
            .await
            .expect("a pipe is not waited for");
        assert_eq!(refusal(refused), "Choose a regular patch file.");
    }
}

// ---------------------------------------------------------------------------------------------
// Checking a patch.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn names_the_reason_a_patch_is_refused() {
    let f = fixture().await;
    let malformed = f.preview(&b"malformed"[..]).await;
    assert_eq!(malformed.state, PatchPreviewState::Invalid);
    assert!(
        malformed.message.contains("No valid patches in input"),
        "{}",
        malformed.message
    );
    for bytes in [
        &b"--- /tmp/escape\n+++ /tmp/escape\n@@ -0,0 +1 @@\n+bad\n"[..],
        b"--- /dev/null\n+++ b/../escape\n@@ -0,0 +1 @@\n+bad\n",
        b"--- /dev/null\n+++ b/.git/config\n@@ -0,0 +1 @@\n+bad\n",
        b"--- /dev/null\n+++ b/sub/.GIT/hooks/pre-commit\n@@ -0,0 +1 @@\n+bad\n",
        b"--- /dev/null\n+++ b/C:/escape\n@@ -0,0 +1 @@\n+bad\n",
    ] {
        let invalid = f.preview(bytes).await;
        assert_eq!(invalid.state, PatchPreviewState::Invalid);
        assert_eq!(invalid.message, "The patch contains an unsafe or unsupported path.");
    }
}

#[test]
fn accepts_only_relative_paths_inside_the_working_tree() {
    for path in [
        "file.txt",
        "dir/file.txt",
        "-option café.txt",
        ".gitignore",
        ".github/workflows/ci.yml",
        "a/.gitx/b",
        "git/.gi",
        "...",
        "1:colon.txt",
        "é:colon.txt",
        "ab:colon.txt",
    ] {
        assert!(safe_path(path).is_ok(), "{path:?}");
    }
    for path in [
        "",
        "/etc/passwd",
        "C:/Windows",
        "c:relative",
        "z:",
        "a:b",
        "\u{17f}:long-s",
        "\u{212a}:kelvin",
        "a/../b",
        "..",
        ".",
        "./a",
        "a/./b",
        "a//b",
        "a/",
        ".git",
        ".git/config",
        "sub/.GIT/config",
        "sub/.Git",
        "nul\0byte",
    ] {
        assert_eq!(
            refusal(safe_path(path)),
            "The patch contains an unsafe or unsupported path.",
            "{path:?}"
        );
    }
    // Backslashes and line endings are part of a name everywhere but on Windows.
    for path in ["line\nbreak.txt", "back\\slash.txt", "a\\..\\b", "a\rb"] {
        assert_eq!(safe_path(path).is_ok(), !cfg!(windows), "{path:?}");
    }
}

#[test]
fn reads_header_paths_plain_or_quoted() {
    let path = |value: &str| header_path(value).unwrap();
    assert_eq!(path("a/plain name.txt"), "a/plain name.txt");
    assert_eq!(path("a/file.txt\t2026-01-02 03:04:05 +0000"), "a/file.txt");
    assert_eq!(path("a/file.txt\r"), "a/file.txt\r");
    assert_eq!(path(""), "");
    assert_eq!(path("\ttab first"), "");
    assert_eq!(path("\"a/tab\\tname.txt\""), "a/tab\tname.txt");
    assert_eq!(path("\"a/line\\nbreak.txt\"\ttrailing"), "a/line\nbreak.txt");
    assert_eq!(
        path("\"a/back\\\\slash \\\"quoted\\\".txt\""),
        "a/back\\slash \"quoted\".txt"
    );
    assert_eq!(path("\"a/caf\\303\\251.txt\""), "a/café.txt");
    assert_eq!(path("\"a/\\r\\777\\18\""), "a/\r\u{fffd}\u{1}8");
    // Every escape that Git writes. Any other character stands for itself.
    assert_eq!(path("\"\\a\\b\\f\\v\\q\""), "\u{7}\u{8}\u{c}\u{b}q");
    assert_eq!(path("\"a\\𝄞b\""), "a𝄞b");
    assert_eq!(path("\"\" rest"), "");
    assert_eq!(path("\"multi\nline\""), "multi\nline");
    for invalid in [
        "\"unterminated",
        "\"",
        "\"ends in backslash\\",
        "\"bad \\\r escape\"",
        "\"\\\u{2028}\"",
    ] {
        assert_eq!(
            refusal(header_path(invalid)),
            "Invalid quoted patch path.",
            "{invalid:?}"
        );
    }
}

#[test]
fn collects_header_paths_and_skips_hunk_bodies_by_their_length() {
    let paths = |text: &str| header_paths(text).unwrap();
    assert_eq!(
        paths(concat!(
            "diff --git a/old name.txt b/new name.txt\n",
            "similarity index 100%\n",
            "rename from old name.txt\n",
            "rename to new name.txt\n",
            "diff --git a/change.txt b/change.txt\n",
            "--- a/change.txt\n",
            "+++ b/change.txt\n",
            "@@ -1,2 +1,3 @@ context\n",
            " kept\n",
            "--- /etc/passwd\n",
            "+++ /etc/shadow\n",
            "+rename from /etc/group\n",
            "\\ No newline at end of file\n",
            "diff --git \"a/tab\\tname.txt\" \"b/tab\\tname.txt\"\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ \"b/tab\\tname.txt\"\n",
            "@@ -0,0 +1 @@\n",
            "+x\n",
            "copy from a/b/c.txt\n",
            "copy to b/c.txt\n",
        )),
        [
            "old name.txt",
            "new name.txt",
            "change.txt",
            "tab\tname.txt",
            "a/b/c.txt",
            "b/c.txt"
        ]
    );
    // Only one leading `a/` or `b/` is removed, and only from `---` and `+++` lines.
    assert_eq!(paths("--- a/a/x\n+++ b/b/y\n--- c/z\n"), ["a/x", "b/y", "c/z"]);
    // A hunk without counts has one line on each side.
    assert_eq!(paths("@@ -1 +1 @@\n--- /inside\n+++ /inside\n--- a/after\n"), ["after"]);
    // A side with no lines needs none; the other side still consumes its own.
    assert_eq!(
        paths("@@ -0,0 +1,2 @@\n+++ /inside\n-/not counted\n+second\n+++ b/after\n"),
        ["after"]
    );
    // Lines that are neither context, removal nor addition do not count towards a hunk.
    assert_eq!(
        paths("@@ -1,1 +1,1 @@\n\\ a note\nrename to /skipped\n--- /skipped too\n+++ /and this\n+++ b/after\n"),
        ["after"]
    );
    // An empty context line may have lost its space, as in an e-mail. It still counts.
    let next = "--- a/next.txt\n+++ b/next.txt\n";
    assert_eq!(paths(&format!("@@ -1,2 +1,2 @@\n\n-a\n+b\n{next}")), ["next.txt"]);
    let outside = header_paths("@@ -1,2 +1,2 @@\n\n-a\n+b\n--- a/../x\n");
    assert_eq!(refusal(outside), "The patch contains an unsafe or unsupported path.");
    // A count no patch could reach never runs out.
    assert!(paths("@@ -1,99999999999999999999999 +1 @@\n--- /never/a/header\n+++ /never\n").is_empty());

    for text in [
        "--- /tmp/escape\n",
        "+++ b/../escape\n",
        "rename from .git/config\n",
        "rename to a/../../b\n",
        "copy from /etc/passwd\n",
        "copy to sub/.git/x\n",
        "--- \n",
        "+++ a/\n",
    ] {
        assert_eq!(
            refusal(header_paths(text)),
            "The patch contains an unsafe or unsupported path.",
            "{text:?}"
        );
    }
    for text in [
        "diff --git old.txt new.txt\n",
        "diff --git a/x y\n",
        "diff --git x b/y\n",
        "diff --git a/ b/y\n",
        "diff --git a/x\r b/y\n",
        "diff --git \"a/x\"\u{2028} \"b/y\"\n",
        "diff --git i/x w/x\n",
    ] {
        assert_eq!(
            refusal(header_paths(text)),
            "Use a Git patch with relative a/ and b/ path prefixes.",
            "{text:?}"
        );
    }
    assert!(paths("diff --git a/x b/y trailing\ndiff --git \"a/x b/\ndiff --cc x\n").is_empty());
    assert_eq!(
        refusal(header_paths("+++ \"b/unterminated\n")),
        "Invalid quoted patch path."
    );
    assert_eq!(numstat_path("1\t2\tsome\tpath"), "some\tpath");
    assert_eq!(numstat_path("-\t-\tbinary.bin"), "binary.bin");
    assert_eq!(numstat_path("no tabs"), "no tabs");
    assert_eq!(numstat_path("one\ttab"), "one\ttab");
    assert_eq!(numstat_path("\t\t"), "");
}

#[tokio::test]
async fn refuses_link_and_submodule_changes_missing_prefixes_and_oversized_patches() {
    let f = fixture().await;
    for patch in [
        "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1 @@\n+target\n",
        "diff --git a/module b/module\nnew file mode 160000\n--- /dev/null\n+++ b/module\n@@ -0,0 +1 @@\n+Subproject commit 0000000000000000000000000000000000000001\n",
        "diff --git a/x b/x\nold mode 100644\nnew mode 120000\n",
        "diff --git a/x b/x\ndeleted file mode 120000\r\n",
        "diff --git a/x b/x\nindex 1111111..2222222 160000\n",
        "old mode 120000\u{2028}rest",
        "anything\rindex  160000",
    ] {
        assert_eq!(
            refusal(f.validate(patch.as_bytes()).await),
            "Symlink and submodule patches are not supported.",
            "{patch:?}"
        );
    }
    // A mode that only resembles one of them is not refused for it.
    assert!(f
        .validate(b"diff --git a/change.txt b/change.txt\nold mode 100644\nnew mode 100755\n")
        .await
        .is_ok());

    f.repository.write("change.txt", "after\r\n");
    let unprefixed = raw(&f.repository, &["diff", "--no-prefix"]).await;
    f.run(&["reset", "--hard", "HEAD"]).await;
    assert!(String::from_utf8_lossy(&unprefixed).starts_with("diff --git change.txt change.txt\n"));
    assert_eq!(
        refusal(f.validate(&unprefixed).await),
        "Use a Git patch with relative a/ and b/ path prefixes."
    );

    let files = |count: usize| -> Vec<u8> {
        (0..count)
            .map(|index| {
                format!(
                    "diff --git a/f{index}.txt b/f{index}.txt\nnew file mode 100644\n--- /dev/null\n+++ b/f{index}.txt\n@@ -0,0 +1 @@\n+x\n"
                )
            })
            .collect::<String>()
            .into_bytes()
    };
    assert!(f.validate(&files(10_000)).await.is_ok());
    assert_eq!(
        refusal(f.validate(&files(10_001)).await),
        "The patch must contain between 1 and 10,000 file changes."
    );
    let malformed = f.validate(b"malformed").await.unwrap_err();
    assert!(malformed.is_git_command());

    // Git reports nothing to change: refused like too many changes.
    let silent = Scripted::new(|_| Step::Output(Vec::new()));
    assert_eq!(
        refusal(validate_patch(&silent, &f.repository.path, SMALL_PATCH).await),
        "The patch must contain between 1 and 10,000 file changes."
    );
    // The paths Git parsed are checked even when the patch's own headers look harmless.
    let escaping = Scripted::new(|_| Step::Output(b"1\t0\tfine.txt\x000\t1\t../outside.txt\0".to_vec()));
    assert_eq!(
        refusal(validate_patch(&escaping, &f.repository.path, SMALL_PATCH).await),
        "The patch contains an unsafe or unsupported path."
    );
    let (args, options) = escaping.calls().remove(0);
    assert_eq!(args, git_args!["apply", "--numstat", "-z", "-"]);
    assert_eq!(options.stdin.as_deref(), Some(SMALL_PATCH));
    assert_eq!(options.max_output_bytes, Some(MAXIMUM_PATCH_BYTES));
    assert_eq!(options.timeout_ms, Some(10_000));
    assert_eq!(options.cwd, f.repository.path);
    assert!(options.index_file.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_paths_with_a_symbolic_link_among_their_components() {
    let f = fixture().await;
    let outside = f.repository.sibling("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(f.repository.path.join("real")).unwrap();
    std::os::unix::fs::symlink(&outside, f.repository.path.join("real/link")).unwrap();
    std::os::unix::fs::symlink("missing-target", f.repository.path.join("dangling")).unwrap();
    let adding = |path: &str| format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+bad\n").into_bytes();

    for path in ["real/link/escape.txt", "real/link", "dangling", "dangling/below.txt"] {
        assert_eq!(
            refusal(f.validate(&adding(path)).await),
            "Patch paths must not follow symbolic links.",
            "{path}"
        );
    }
    assert!(f.validate(&adding("real/new.txt")).await.is_ok());
    assert!(f.validate(&adding("not/yet/there.txt")).await.is_ok());
    // A rename source is checked through the header, though Git reports only the new name.
    let rename =
        b"diff --git a/dangling b/renamed.txt\nsimilarity index 100%\nrename from dangling\nrename to renamed.txt\n";
    assert_eq!(
        refusal(f.validate(rename).await),
        "Patch paths must not follow symbolic links."
    );
    // Nothing is below a file. Git says whether the patch can be applied there.
    assert!(f.validate(&adding("change.txt/below.txt")).await.is_ok());
    assert!(!outside.join("escape.txt").exists());
}

#[tokio::test]
async fn applies_a_patch_that_puts_a_folder_in_the_place_of_a_file() {
    let f = fixture().await;
    f.run(&["reset", "--hard", "--quiet"]).await;
    std::fs::remove_file(f.repository.path.join("change.txt")).unwrap();
    f.repository.write("change.txt/below.txt", "moved\n");
    f.run(&["add", "change.txt"]).await;
    let patch = f
        .run(&["diff", "--cached", "--no-renames", "--binary", "--", "change.txt"])
        .await;
    f.run(&["reset", "--hard", "--quiet"]).await;
    assert!(f.repository.path.join("change.txt").is_file());

    let preview = f.preview(format!("{patch}\n")).await;
    f.apply(&preview.token).await.unwrap();
    assert_eq!(f.repository.read("change.txt/below.txt"), "moved\n");
}

// ---------------------------------------------------------------------------------------------
// Mailboxes.
// ---------------------------------------------------------------------------------------------

#[test]
fn finds_the_separator_lines_of_a_format_patch_mailbox() {
    let short = "a".repeat(40);
    let long = "b".repeat(64);
    let line = |id: &str| format!("From {id} Mon Sep 17 00:00:00 2001");
    assert_eq!(line(&short).len(), 70);
    assert_eq!(mailbox_boundaries(line(&short).as_bytes()), [0]);
    assert_eq!(
        mailbox_boundaries(format!("{}\nbody\n{}\n", line(&short), line(&long)).as_bytes()),
        [0, 76]
    );
    // A line also starts after a lone carriage return, and ends at one.
    assert_eq!(
        mailbox_boundaries(format!("x\r{}\r\n\n{}\rtail", line(&short), line(&short)).as_bytes()),
        [2, 75]
    );
    // Bytes that are not text do not disturb the offsets.
    let mut bytes = vec![0xff, 0xfe, b'\n'];
    bytes.extend_from_slice(line(&short).as_bytes());
    bytes.extend_from_slice(b" \xff\n");
    assert_eq!(mailbox_boundaries(&bytes), [3]);
    for not_a_separator in [
        String::new(),
        format!(" {}", line(&short)),
        format!(">{}", line(&short)),
        format!("From {short} Mon Sep 17 "),
        format!("From {short} Mon Sep 17"),
        format!("From {short} Tue Sep 18 00:00:00 2001"),
        format!("From {} Mon Sep 17 00:00:00 2001", "a".repeat(39)),
        format!("From {} Mon Sep 17 00:00:00 2001", "a".repeat(41)),
        format!("From {} Mon Sep 17 00:00:00 2001", "a".repeat(63)),
        format!("From {} Mon Sep 17 00:00:00 2001", "A".repeat(40)),
        format!("from {short} Mon Sep 17 00:00:00 2001"),
        format!("From  {short} Mon Sep 17 00:00:00 2001"),
        "From someone@example.test Mon Sep 17 00:00:00 2001".to_owned(),
    ] {
        assert!(
            mailbox_boundaries(not_a_separator.as_bytes()).is_empty(),
            "{not_a_separator:?}"
        );
    }
    // Whatever follows the date belongs to the line.
    assert_eq!(mailbox_boundaries(format!("From {short} Mon Sep 17 x").as_bytes()), [0]);
}

#[tokio::test]
async fn treats_a_single_mailed_patch_as_one_patch_and_refuses_malformed_series() {
    let f = fixture().await;
    f.repository.write("change.txt", "mailed\r\n");
    f.run(&["commit", "-qam", "Mailed"]).await;
    let single = raw(&f.repository, &["format-patch", "--stdout", "--binary", "-1"]).await;
    f.repository.write("change.txt", "before\r\n");
    f.run(&["commit", "-qam", "Mailed back"]).await;
    let both = raw(&f.repository, &["format-patch", "--stdout", "--binary", "-2"]).await;
    f.run(&["reset", "--hard", &f.head]).await;
    let before = f.snapshot().await;

    let preview = f.preview(single.clone()).await;
    assert_eq!(preview.state, PatchPreviewState::Clean);
    assert_eq!(preview.message, "Patch can be applied without conflicts");
    // One mailed patch is applied as it was read.
    assert!(f.previews.take(OWNER, &repository_id(), &preview.token).unwrap().bytes == single);

    // A change and its reversal amount to nothing.
    let nothing = f.preview(both.clone()).await;
    assert_eq!(nothing.state, PatchPreviewState::Invalid);
    assert_eq!(nothing.message, "This mailbox has no net changes to apply.");

    // White space before the first patch is not content.
    let mut prefixed = b"\n \t\r\n".to_vec();
    prefixed.extend_from_slice(&both);
    assert_eq!(
        f.preview(prefixed).await.message,
        "This mailbox has no net changes to apply."
    );
    let mut cover = b"Cover letter\n".to_vec();
    cover.extend_from_slice(&both);
    let preview = f.preview(cover).await;
    assert_eq!(preview.state, PatchPreviewState::Invalid);
    assert_eq!(
        preview.message,
        "The mailbox has content before its first commit patch."
    );

    let separators = |count: usize| format!("From {} Mon Sep 17 00:00:00 2001\n", f.head).repeat(count);
    let preview = f.preview(separators(101)).await;
    assert_eq!(preview.state, PatchPreviewState::Invalid);
    assert_eq!(preview.message, "Import at most 100 patches in a mailbox.");
    // A hundred are let through to the checks, which find no patch in them.
    let preview = f.preview(separators(100)).await;
    assert_eq!(preview.state, PatchPreviewState::Invalid);
    assert!(
        preview.message.contains("No valid patches in input"),
        "{}",
        preview.message
    );

    // A part that is unsafe on its own refuses the whole series.
    let mut unsafe_series = both.clone();
    unsafe_series.extend_from_slice(separators(1).as_bytes());
    unsafe_series.extend_from_slice(b"--- /dev/null\n+++ b/.git/hooks/pre-commit\n@@ -0,0 +1 @@\n+bad\n");
    assert_eq!(
        f.preview(unsafe_series).await.message,
        "The patch contains an unsafe or unsupported path."
    );
    assert_eq!(f.snapshot().await, before);
}

#[tokio::test]
async fn stages_a_mailbox_in_a_private_temporary_index_only() {
    let f = fixture().await;
    f.repository.write("change.txt", "first\r\n");
    f.run(&["commit", "-qam", "One"]).await;
    f.repository.write("mail.txt", "second\n");
    f.run(&["add", "."]).await;
    f.run(&["commit", "-qm", "Two"]).await;
    let tip = f.run(&["rev-parse", "HEAD^{tree}"]).await;
    let mailbox = raw(&f.repository, &["format-patch", "--stdout", "--binary", "-2"]).await;
    f.run(&["reset", "--hard", &f.head]).await;
    // Staged work that the series does not touch is part of the base it applies to.
    f.repository.write("staged.txt", "staged before the import\n");
    f.run(&["add", "staged.txt"]).await;
    let before = f.snapshot().await;

    let recording = Recording::new(&f.repository);
    let (delta, count) = mailbox_delta(&recording, &f.repository.path, &mailbox)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(f.snapshot().await, before);

    let calls = recording.calls();
    let commands: Vec<&str> = calls.iter().map(|(args, _)| args[0].as_str()).collect();
    assert_eq!(
        commands,
        [
            "apply",
            "apply",
            "read-tree",
            "ls-files",
            "update-index",
            "write-tree",
            "apply",
            "apply",
            "write-tree",
            "diff"
        ]
    );
    let temporary = calls[2].1.index_file.clone().expect("a temporary index");
    assert!(temporary.is_absolute());
    assert_eq!(temporary.file_name().unwrap(), "index");
    let directory = temporary.parent().unwrap();
    assert!(directory
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("git-workbench-patch-series-"));
    for (index, (args, options)) in calls.iter().enumerate() {
        // The checks of the two parts and the listing of the real index use the real index.
        assert_eq!(options.index_file.is_some(), index == 2 || index > 3, "{args:?}");
        if options.index_file.is_some() {
            assert_eq!(options.index_file.as_ref(), Some(&temporary));
            assert_eq!(options.timeout_ms, Some(10_000));
            assert_eq!(options.max_output_bytes, Some(8 * 1024 * 1024));
        }
    }
    assert_eq!(calls[2].0, git_args!["read-tree", "--empty"]);
    assert_eq!(calls[3].0, git_args!["ls-files", "--stage", "-z"]);
    assert_eq!(calls[3].1.timeout_ms, None);
    assert_eq!(calls[3].1.max_output_bytes, Some(8 * 1024 * 1024));
    assert_eq!(calls[4].0, git_args!["update-index", "-z", "--index-info"]);
    assert_eq!(
        calls[6].0,
        git_args!["apply", "--cached", "--3way", "--whitespace=nowarn", "-"]
    );
    assert_eq!(
        calls[9].0[..9],
        git_args![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            "--full-index",
            "--find-renames",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/"
        ]
    );
    assert_eq!(calls[9].0.len(), 12);
    assert_eq!(calls[9].0[11], "--");
    // The directory is gone with everything in it.
    assert!(!directory.exists());

    // The delta is exactly the difference the series makes, without the staged work around it.
    let expected = raw(
        &f.repository,
        &[
            "diff",
            "--binary",
            "--full-index",
            "--find-renames",
            "--no-color",
            &f.head,
            &tip,
            "--",
        ],
    )
    .await;
    assert!(delta == expected);
    assert!(f.validate(&delta).await.is_ok());

    // A failure inside the series names the part and removes the directory as well.
    let failing = Recording::new(&f.repository);
    let mut series = mailbox.clone();
    series.extend_from_slice(
        format!(
            "From {} Mon Sep 17 00:00:00 2001\n--- a/missing.txt\n+++ b/missing.txt\n@@ -1 +1 @@\n-old\n+new\n",
            f.head
        )
        .as_bytes(),
    );
    let error = mailbox_delta(&failing, &f.repository.path, &series).await.unwrap_err();
    assert_eq!(code(&error), ErrorCode::InvalidRequest);
    let message = error.to_string();
    assert!(
        message.starts_with(
            "Mailbox patch 3 of 3 could not be applied. Import and resolve it separately. The index and working files are unchanged.\n"
        ),
        "{message}"
    );
    assert!(message.contains("missing.txt"), "{message}");
    let leftover = failing
        .calls()
        .iter()
        .find_map(|(_, options)| options.index_file.clone())
        .unwrap();
    assert!(!leftover.parent().unwrap().exists());
    assert_eq!(f.snapshot().await, before);
}

// ---------------------------------------------------------------------------------------------
// Previews.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn runs_the_preflight_commands_with_the_reviewed_bytes_and_a_cancellation() {
    let previews = PatchPreviews::new();
    let runner = Scripted::accepting();
    let id = repository_id();
    let preview = scripted_preview(&previews, &runner, OWNER, &id).await.unwrap();
    assert_eq!(preview.state, PatchPreviewState::Clean);
    assert_eq!(preview.message, "Patch can be applied without conflicts");
    assert_eq!(preview.location, "Clipboard");
    assert_eq!(preview.byte_length as usize, SMALL_PATCH.len());

    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, git_args!["apply", "--numstat", "-z", "-"]);
    assert_eq!(
        calls[1].0,
        git_args!["apply", "--check", "--index", "--whitespace=nowarn", "-"]
    );
    assert_eq!(calls[1].1.timeout_ms, Some(10_000));
    assert_eq!(calls[1].1.max_output_bytes, None);
    for (_, options) in &calls {
        assert_eq!(options.stdin.as_deref(), Some(SMALL_PATCH));
        assert!(options.cancel.as_ref().is_some_and(|cancel| !cancel.is_cancelled()));
    }
    let entry = previews.take(OWNER, &id, &preview.token).unwrap();
    assert_eq!(entry.bytes, SMALL_PATCH);
    assert_eq!(held(&previews), (0, 0));
}

fn timed_out() -> Error {
    GitError::Timeout.into()
}

fn too_much_output() -> Error {
    GitError::OutputLimit(OutputStream::Stdout).into()
}

fn unexpected() -> Error {
    Error::internal("unexpected")
}

#[tokio::test]
async fn words_refusals_and_warnings_from_git_without_credentials_and_within_the_message_limit() {
    let previews = PatchPreviews::new();
    let id = repository_id();

    let silent = Scripted::new(|_| Step::Fail(String::new()));
    let preview = scripted_preview(&previews, &silent, OWNER, &id).await.unwrap();
    assert_eq!(preview.state, PatchPreviewState::Invalid);
    assert_eq!(preview.message, "No valid patch found.");
    // An invalid patch is not checked against the index.
    assert_eq!(silent.calls().len(), 1);

    let leaking = Scripted::new(|_| {
        Step::Fail(String::from(
            "fatal: unable to access 'https://user:secret@example.test/repo.git/': denied",
        ))
    });
    let preview = scripted_preview(&previews, &leaking, OWNER, &id).await.unwrap();
    assert_eq!(
        preview.message,
        "fatal: unable to access 'https://<redacted>@example.test/repo.git/': denied"
    );

    // 4,096 UTF-16 code units are kept, and never half a character.
    let long = Scripted::new(|_| Step::Fail("𝄞".repeat(3_000)));
    let preview = scripted_preview(&previews, &long, OWNER, &id).await.unwrap();
    assert_eq!(preview.message, "𝄞".repeat(2_048));
    assert_eq!(utf16_len(&preview.message), 4_096);
    sample("repositoryPatchPreviewSchema", &preview);
    let odd = Scripted::new(|_| Step::Fail(format!("x{}", "𝄞".repeat(3_000))));
    let preview = scripted_preview(&previews, &odd, OWNER, &id).await.unwrap();
    assert_eq!(preview.message, format!("x{}", "𝄞".repeat(2_047)));
    assert_eq!(utf16_len(&preview.message), 4_095);

    let conflicting = Scripted::new(|args| {
        if has(args, "--numstat") {
            Step::Output(NUMSTAT.to_vec())
        } else {
            Step::Fail(String::from(
                "error: patch failed: change.txt:1\nerror: change.txt: patch does not apply\n",
            ))
        }
    });
    let preview = scripted_preview(&previews, &conflicting, OWNER, &id).await.unwrap();
    assert_eq!(preview.state, PatchPreviewState::Warning);
    assert_eq!(
        preview.message,
        "Patch may conflict. Apply will attempt a three-way merge.\nerror: patch failed: change.txt:1\nerror: change.txt: patch does not apply\n"
    );
    // A warning can still be taken for application.
    assert!(previews.take(OWNER, &id, &preview.token).is_ok());

    // Failures that are neither Git's verdict nor a refusal end the preflight.
    for failure in [timed_out as fn() -> Error, too_much_output, unexpected] {
        let broken = Scripted::new(move |_| Step::Stop(failure));
        let error = scripted_preview(&previews, &broken, OWNER, &id).await.unwrap_err();
        assert!(!error.is_expected() && !error.is_git_command());
    }
    let late = Scripted::new(|args| {
        if has(args, "--numstat") {
            Step::Output(NUMSTAT.to_vec())
        } else {
            Step::Stop(timed_out)
        }
    });
    assert!(scripted_preview(&previews, &late, OWNER, &id)
        .await
        .unwrap_err()
        .is_timeout());
    assert_eq!(held(&previews).1, 0);

    let empty = previews
        .prepare(
            &silent,
            OWNER,
            &id,
            &std::env::temp_dir(),
            Vec::new(),
            "Clipboard",
            SNAPSHOT,
        )
        .await;
    assert_eq!(refusal(empty), "Choose a nonempty patch no larger than 8 MiB.");
    assert_eq!(silent.calls().len(), 1);
}

#[tokio::test]
async fn holds_at_most_sixteen_previews_counting_those_in_preparation() {
    let previews = PatchPreviews::new();
    let runner = Scripted::accepting();
    let id = repository_id();
    let mut tokens = Vec::new();
    for _ in 0..15 {
        tokens.push(scripted_preview(&previews, &runner, OWNER, &id).await.unwrap().token);
    }
    let gate = Arc::new(Notify::new());
    let waiting = {
        let gate = Arc::clone(&gate);
        Scripted::new(move |_| Step::WaitFor(Arc::clone(&gate), NUMSTAT.to_vec()))
    };
    let in_preparation = scripted_preview(&previews, &waiting, 2, &id);
    tokio::pin!(in_preparation);
    assert!(futures::poll!(&mut in_preparation).is_pending());
    assert_eq!(held(&previews), (15, 1));

    let full = scripted_preview(&previews, &runner, OWNER, &id).await.unwrap_err();
    assert_eq!(code(&full), ErrorCode::Unavailable);
    assert_eq!(full.to_string(), "Close an existing patch preview first.");
    // The limit is checked before the patch is looked at.
    assert_eq!(runner.calls().len(), 30);

    previews.release(OWNER, Some(&id), Some(&tokens[0]));
    scripted_preview(&previews, &runner, OWNER, &id).await.unwrap();
    assert_eq!(held(&previews), (15, 1));
    // One notification for each of the two commands of the preflight.
    gate.notify_one();
    gate.notify_one();
    let finished = in_preparation.await.unwrap();
    assert_eq!(held(&previews), (16, 0));
    assert_eq!(
        code(&scripted_preview(&previews, &runner, OWNER, &id).await.unwrap_err()),
        ErrorCode::Unavailable
    );
    assert!(previews.take(2, &id, &finished.token).is_ok());
    assert!(scripted_preview(&previews, &runner, OWNER, &id).await.is_ok());
}

#[tokio::test]
async fn releases_by_window_repository_or_token() {
    let previews = PatchPreviews::new();
    let runner = Scripted::accepting();
    let first = repository_id();
    let second = format!("repo-{}", "b".repeat(64));
    let prepare = |owner: OwnerId, id: &str| {
        let id = id.to_owned();
        let previews = &previews;
        let runner = &runner;
        async move { scripted_preview(previews, runner, owner, &id).await.unwrap().token }
    };
    let a = prepare(1, &first).await;
    let b = prepare(1, &first).await;
    let c = prepare(1, &second).await;
    let d = prepare(2, &first).await;
    let present = |token: &str| lock(&previews.state).entries.contains_key(token);

    // A token of another window or repository releases nothing.
    previews.release(2, Some(&first), Some(&a));
    previews.release(1, Some(&second), Some(&a));
    assert_eq!(held(&previews).0, 4);
    previews.release(1, Some(&first), Some(&a));
    assert!(!present(&a) && present(&b) && present(&c) && present(&d));
    // An empty token or repository narrows nothing.
    previews.release(1, Some(&first), Some(""));
    assert!(!present(&b) && present(&c) && present(&d));
    let e = prepare(1, &first).await;
    previews.release(1, Some(""), None);
    assert!(!present(&e) && !present(&c) && present(&d));
    previews.release(2, None, None);
    assert_eq!(held(&previews), (0, 0));

    let f = prepare(1, &first).await;
    let g = prepare(2, &second).await;
    previews.clear();
    assert_eq!(held(&previews), (0, 0));
    for (owner, id, token) in [(1, &first, &f), (2, &second, &g)] {
        assert_eq!(
            code(&previews.take(owner, id, token).unwrap_err()),
            ErrorCode::StaleSnapshot
        );
    }
}

#[tokio::test]
async fn closes_a_preflight_that_is_released_while_it_runs() {
    let previews = PatchPreviews::new();
    let id = repository_id();

    // Git is stopped, and the preflight ends as a cancelled command.
    let hanging = Scripted::new(|_| Step::WaitForCancel);
    let stopped = scripted_preview(&previews, &hanging, OWNER, &id);
    tokio::pin!(stopped);
    assert!(futures::poll!(&mut stopped).is_pending());
    // Neither another window, another repository nor a token reaches it.
    previews.release(2, None, None);
    previews.release(OWNER, Some(&format!("repo-{}", "b".repeat(64))), None);
    previews.release(OWNER, Some(&id), Some("00000000-0000-4000-8000-000000000001"));
    assert!(futures::poll!(&mut stopped).is_pending());
    previews.release(OWNER, Some(&id), None);
    assert!(stopped.await.unwrap_err().is_cancelled());
    assert_eq!(held(&previews), (0, 0));

    // A command that finishes anyway does not bring the preview back.
    for clear in [false, true] {
        let gate = Arc::new(Notify::new());
        let finishing = {
            let gate = Arc::clone(&gate);
            Scripted::new(move |_| Step::WaitFor(Arc::clone(&gate), NUMSTAT.to_vec()))
        };
        let closed = scripted_preview(&previews, &finishing, OWNER, &id);
        tokio::pin!(closed);
        assert!(futures::poll!(&mut closed).is_pending());
        if clear {
            previews.clear();
        } else {
            previews.release(OWNER, None, None);
        }
        gate.notify_one();
        gate.notify_one();
        let error = closed.await.unwrap_err();
        assert_eq!(code(&error), ErrorCode::RepositoryNotOpen);
        assert_eq!(error.to_string(), "The patch preview was closed.");
        assert!(finishing.calls()[0].1.cancel.as_ref().unwrap().is_cancelled());
        assert_eq!(held(&previews), (0, 0));
    }

    // A preflight that is dropped is forgotten too.
    let abandoned = scripted_preview(&previews, &hanging, OWNER, &id);
    {
        tokio::pin!(abandoned);
        assert!(futures::poll!(&mut abandoned).is_pending());
        assert_eq!(held(&previews), (0, 1));
    }
    assert_eq!(held(&previews), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn cancels_a_preflight_after_twenty_seconds() {
    let previews = PatchPreviews::new();
    let hanging = Scripted::new(|_| Step::WaitForCancel);
    let started = Instant::now();
    let error = scripted_preview(&previews, &hanging, OWNER, &repository_id())
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(20) && elapsed < Duration::from_secs(21),
        "{elapsed:?}"
    );
    assert_eq!(held(&previews), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn forgets_a_preview_ten_minutes_after_its_preflight() {
    let previews = PatchPreviews::new();
    let runner = Scripted::accepting();
    let id = repository_id();
    let early = scripted_preview(&previews, &runner, OWNER, &id).await.unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    let late = scripted_preview(&previews, &runner, OWNER, &id).await.unwrap();

    // Just before its time is up the first preview is still held.
    tokio::time::advance(Duration::from_secs(9 * 60) - Duration::from_millis(5)).await;
    settle().await;
    assert_eq!(held(&previews).0, 2);
    // Just after, its memory is given back although nobody asked for the preview again.
    tokio::time::advance(Duration::from_millis(10)).await;
    settle().await;
    assert_eq!(held(&previews).0, 1);
    let expired = previews.take(OWNER, &id, &early.token).unwrap_err();
    assert_eq!(code(&expired), ErrorCode::StaleSnapshot);
    assert_eq!(
        expired.to_string(),
        "The patch preview expired. Select the patch again."
    );
    // The later preview has a minute left, and taking it stops its timer.
    assert!(previews.take(OWNER, &id, &late.token).is_ok());
    assert_eq!(held(&previews).0, 0);

    // Expired previews do not count towards the limit.
    for _ in 0..16 {
        scripted_preview(&previews, &runner, OWNER, &id).await.unwrap();
    }
    assert_eq!(
        code(&scripted_preview(&previews, &runner, OWNER, &id).await.unwrap_err()),
        ErrorCode::Unavailable
    );
    tokio::time::advance(PREVIEW_LIFETIME + Duration::from_millis(5)).await;
    assert!(scripted_preview(&previews, &runner, OWNER, &id).await.is_ok());
    settle().await;
    assert_eq!(held(&previews).0, 1);
}

// ---------------------------------------------------------------------------------------------
// Requests and the contract.
// ---------------------------------------------------------------------------------------------

#[test]
fn validates_patch_requests_like_the_contract() {
    let id = repository_id();
    let token = "f82f46b0-6fb3-4bcb-a22b-7b28e5a6ad4b";
    let apply: RepositoryPatchApplyRequest = serde_json::from_value(json!({ "id": id, "token": token })).unwrap();
    assert!(apply.validate().is_ok());
    assert_eq!(
        sample("repositoryPatchApplyRequestSchema", &apply),
        json!({ "id": id, "token": token })
    );
    for (id, token) in [
        ("repo", token),
        (id.as_str(), "token"),
        (id.as_str(), ""),
        (id.as_str(), "f82f46b06fb34bcba22b7b28e5a6ad4b"),
        (id.as_str(), "f82f46b0-6fb3-0bcb-a22b-7b28e5a6ad4b"),
        (id.as_str(), "f82f46b0-6fb3-9bcb-a22b-7b28e5a6ad4b"),
        (id.as_str(), "f82f46b0-6fb3-4bcb-722b-7b28e5a6ad4b"),
        (id.as_str(), "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF"),
        (id.as_str(), "f82f46b0-6fb3-4bcb-a22b-7b28e5a6ad4b "),
        (id.as_str(), "g82f46b0-6fb3-4bcb-a22b-7b28e5a6ad4b"),
    ] {
        let request = RepositoryPatchApplyRequest {
            id: id.to_owned(),
            token: token.to_owned(),
        };
        assert!(request.validate().is_err(), "{id} {token}");
    }
    assert!(is_uuid("F82F46B0-6FB3-8BCB-B22B-7B28E5A6AD4B"));
    assert!(is_uuid("00000000-0000-0000-0000-000000000000"));
    assert!(is_uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"));

    for source in ["file", "clipboard"] {
        let import: RepositoryPatchImportRequest =
            serde_json::from_value(json!({ "id": id, "source": source })).unwrap();
        assert!(import.validate().is_ok());
        sample("repositoryPatchImportRequestSchema", &import);
    }
    assert!(serde_json::from_value::<RepositoryPatchImportRequest>(json!({ "id": id, "source": "url" })).is_err());
    assert!(serde_json::from_value::<RepositoryPatchImportRequest>(
        json!({ "id": id, "source": "file", "path": "/tmp/x.patch" })
    )
    .is_err());
    let import: RepositoryPatchImportRequest =
        serde_json::from_value(json!({ "id": "elsewhere", "source": "file" })).unwrap();
    assert!(import.validate().is_err());

    let export = |target: serde_json::Value| {
        serde_json::from_value::<RepositoryPatchExportRequest>(json!({ "id": id, "target": target }))
    };
    let commit = "c".repeat(40);
    let snapshot = "d".repeat(64);
    for target in [
        json!({ "kind": "commit", "commitId": commit }),
        json!({ "kind": "commit", "commitId": commit, "parent": 1 }),
        json!({ "kind": "commit", "commitId": "e".repeat(64), "parent": 64 }),
        json!({ "kind": "stash", "stashId": commit }),
        json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": false }),
        json!({
            "kind": "working",
            "paths": ["a b/ç.txt", ".git/x"],
            "includeUntracked": true,
            "changesSnapshot": snapshot
        }),
    ] {
        let request = export(target.clone()).unwrap();
        assert!(request.validate().is_ok(), "{target}");
        assert_eq!(sample("repositoryPatchExportRequestSchema", &request)["target"], target);
        sample("repositoryPatchTargetSchema", &request.target);
    }
    let many: Vec<String> = (0..10_001).map(|index| format!("f{index}")).collect();
    for target in [
        json!({ "kind": "commit", "commitId": "HEAD" }),
        json!({ "kind": "commit", "commitId": commit, "parent": 0 }),
        json!({ "kind": "commit", "commitId": commit, "parent": 65 }),
        json!({ "kind": "stash", "stashId": "stash@{0}" }),
        json!({ "kind": "working", "paths": [], "includeUntracked": false }),
        json!({ "kind": "working", "paths": many, "includeUntracked": false }),
        json!({ "kind": "working", "paths": [""], "includeUntracked": false }),
        json!({ "kind": "working", "paths": ["../x"], "includeUntracked": false }),
        json!({ "kind": "working", "paths": ["ok", "/abs"], "includeUntracked": false }),
        json!({ "kind": "working", "paths": ["x"], "includeUntracked": false, "changesSnapshot": "short" }),
        json!({ "kind": "working", "paths": ["x"], "includeUntracked": false, "changesSnapshot": "D".repeat(64) }),
    ] {
        assert!(export(target.clone()).unwrap().validate().is_err(), "{target}");
    }
    for target in [
        json!({ "kind": "commit" }),
        json!({ "kind": "commit", "commitId": commit, "parent": 1.5 }),
        json!({ "kind": "commit", "commitId": commit, "parent": 256 }),
        // An optional value is left out, never null.
        json!({ "kind": "commit", "commitId": commit, "parent": null }),
        json!({ "kind": "working", "paths": ["x"], "includeUntracked": false, "changesSnapshot": null }),
        json!({ "kind": "commit", "commitId": commit, "args": ["--unsafe-paths"] }),
        json!({ "kind": "stash", "stashId": commit, "commitId": commit }),
        json!({ "kind": "working", "paths": ["x"] }),
        json!({ "kind": "working", "paths": "x", "includeUntracked": false }),
        json!({ "kind": "index", "paths": ["x"], "includeUntracked": false }),
        json!({ "commitId": commit }),
    ] {
        assert!(export(target.clone()).is_err(), "{target}");
    }
    let wrong_repository: RepositoryPatchExportRequest =
        serde_json::from_value(json!({ "id": "repo", "target": { "kind": "stash", "stashId": commit } })).unwrap();
    assert!(wrong_repository.validate().is_err());
}

#[test]
fn serializes_previews_and_export_results_as_the_contract_spells_them() {
    // No function of this module saves a file; the facade reports the outcome with this type.
    let saved = RepositoryPatchExportResult {
        status: PatchExportStatus::Saved,
        path: Some(String::from("/home/user/working changes.patch")),
        byte_length: 8 * 1024 * 1024,
        message: String::from("Saved 8,388,608 bytes as a patch."),
    };
    assert_eq!(
        sample("repositoryPatchExportResultSchema", &saved),
        json!({
            "status": "saved",
            "path": "/home/user/working changes.patch",
            "byteLength": 8_388_608,
            "message": "Saved 8,388,608 bytes as a patch."
        })
    );
    let cancelled = RepositoryPatchExportResult {
        status: PatchExportStatus::Cancelled,
        path: None,
        byte_length: 0,
        message: String::new(),
    };
    assert_eq!(
        sample("repositoryPatchExportResultSchema", &cancelled),
        json!({ "status": "cancelled", "path": null, "byteLength": 0, "message": "" })
    );
    // The path is null when nothing was saved, never left out.
    assert!(serde_json::from_value::<RepositoryPatchExportResult>(
        json!({ "status": "cancelled", "byteLength": 0, "message": "" })
    )
    .is_err());
    for state in [
        PatchPreviewState::Clean,
        PatchPreviewState::Warning,
        PatchPreviewState::Invalid,
    ] {
        let preview = RepositoryPatchPreview {
            token: String::from("f82f46b0-6fb3-4bcb-a22b-7b28e5a6ad4b"),
            location: String::from("Clipboard"),
            state,
            message: String::from("Ready"),
            byte_length: 10,
        };
        let value = sample("repositoryPatchPreviewSchema", &preview);
        assert_eq!(
            serde_json::from_value::<RepositoryPatchPreview>(value).unwrap(),
            preview
        );
    }
    assert_eq!(
        serde_json::to_value(PatchPreviewState::Warning).unwrap(),
        json!("warning")
    );
    assert!(serde_json::from_value::<RepositoryPatchPreview>(json!({
        "token": "f82f46b0-6fb3-4bcb-a22b-7b28e5a6ad4b",
        "location": "Clipboard",
        "state": "invented",
        "message": "",
        "byteLength": 1
    }))
    .is_err());
}
