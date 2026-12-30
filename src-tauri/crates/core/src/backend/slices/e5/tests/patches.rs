//! `patch-service.test.ts`, "F36 patch import and export", and the export case of
//! `stash-service.test.ts`.
//!
//! The original cases handed the bytes of a patch to `previewPatch`. A window cannot: it names a
//! source, so the bytes are in a file the dialog "chooses", or on the clipboard.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{failed, refused, succeeded, Answer, Fixture, Recording};
use crate::backend::testing::TestBackend;
use crate::dto::{FailureReason, OperationStatus, RepositoryOperation};
use crate::error::{ErrorCode, GitError, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::shell::FileFilter;
use crate::testing::{test_runner, TempRepo};

/// `patch-fixture.ts`: a baseline, and a patch that edits, adds and renames.
struct Patch {
    f: Fixture,
    bytes: Vec<u8>,
    /// `git ls-files --stage` with the patch applied.
    index: String,
    /// The file that holds `bytes`.
    path: PathBuf,
    head: String,
}

async fn stdout(repository: &TempRepo, args: &[&str]) -> Vec<u8> {
    repository.try_git(args).await.expect("git output").stdout
}

async fn fixture() -> Patch {
    let repository = TempRepo::init().await;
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
    let bytes = stdout(&repository, &["diff", "--cached", "--binary", "--full-index"]).await;
    let index = repository.git(&["ls-files", "--stage"]).await;
    repository.git(&["reset", "--hard", "HEAD"]).await;
    let path = repository.sibling("mixed.patch");
    std::fs::write(&path, &bytes).unwrap();
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let id = app.open_trusted(1, &repository).await.id;
    Patch {
        f: Fixture { app, repository, id },
        bytes,
        index,
        path,
        head,
    }
}

impl Patch {
    /// Everything of the repository a preflight or a refused patch must leave alone.
    async fn snapshot(&self) -> Vec<Vec<u8>> {
        let repository = &self.f.repository;
        let mut parts = Vec::new();
        for args in [
            &["status", "--porcelain=v2"][..],
            &["show-ref"],
            &["reflog", "--format=%H %gs"],
            &["ls-files", "--stage"],
            &["diff", "--binary"],
            &["diff", "--cached", "--binary"],
        ] {
            parts.push(stdout(repository, args).await);
        }
        parts.push(std::fs::read(repository.path.join("change.txt")).unwrap());
        parts
    }

    /// Previews the patch in the file the user "chooses".
    async fn preview_file(&self, path: &Path) -> Answer {
        self.f.app.shell.reply_open(vec![path.to_path_buf()]);
        let request = json!({ "id": self.f.id, "source": "file" });
        self.f.call(REPOSITORY_PREVIEW_PATCH, request).await
    }

    async fn preview(&self) -> Value {
        self.preview_file(&self.path).await.expect("a preview")
    }

    async fn preview_bytes(&self, bytes: &[u8]) -> Value {
        let path = self.f.repository.sibling("chosen.patch");
        std::fs::write(&path, bytes).unwrap();
        self.preview_file(&path).await.expect("a preview")
    }

    async fn apply(&self, preview: &Value) -> RepositoryOperation {
        let request = json!({ "id": self.f.id, "token": preview["token"] });
        self.f.operation(REPOSITORY_APPLY_PATCH, request).await
    }

    async fn save(&self, target: Value, destination: &Path) -> Answer {
        self.f.app.shell.reply_save(Some(destination.to_path_buf()));
        let request = json!({ "id": self.f.id, "target": target });
        self.f.call(REPOSITORY_SAVE_PATCH, request).await
    }

    async fn copy(&self, target: Value) -> Answer {
        let request = json!({ "id": self.f.id, "target": target });
        self.f.call(REPOSITORY_COPY_PATCH, request).await
    }
}

#[tokio::test]
async fn preflights_and_cancels_without_changing_git_then_stages_exact_mixed_add_edit_rename_bytes() {
    let p = fixture().await;
    let before = p.snapshot().await;
    let first = p.preview().await;
    assert_eq!(first["state"], "clean");
    assert_eq!(first["location"], p.path.to_str().unwrap());
    let (owner, dialog) = p.f.app.shell.open_dialogs().pop().expect("the dialog");
    assert_eq!(owner, 1);
    assert_eq!(dialog.title.as_deref(), Some("Apply Patch"));
    assert_eq!(
        dialog.filters,
        [
            FileFilter::new("Git patches", &["patch", "diff"]),
            FileFilter::new("All files", &["*"]),
        ]
    );
    assert!(!dialog.directories && !dialog.multiple);
    assert_eq!(p.snapshot().await, before);
    let release = json!({ "id": p.f.id, "token": first["token"] });
    assert_eq!(p.f.call(REPOSITORY_RELEASE_PATCH, release).await, Ok(Value::Null));
    assert_eq!(p.snapshot().await, before);
    assert_eq!(p.apply(&first).await.status, OperationStatus::Failed);

    let preview = p.preview().await;
    // Application uses the bytes already reviewed, even if the original file changes.
    std::fs::write(&p.path, "not a patch").unwrap();
    let applied = p.apply(&preview).await;
    succeeded(&applied);
    assert_eq!(applied.message, "Patch applied and staged. No commit was created.");
    assert_eq!(p.f.git(&["ls-files", "--stage"]).await, p.index);
    let staged = stdout(&p.f.repository, &["diff", "--cached", "--binary", "--full-index"]).await;
    assert_eq!(staged, p.bytes);
    assert_eq!(p.f.repository.read("change.txt"), "after\r\n");
    assert_eq!(p.f.git(&["diff"]).await, "");
    assert_eq!(p.f.git(&["rev-parse", "HEAD"]).await, p.head);
    assert_eq!(&p.snapshot().await[1..3], &before[1..3]);
    assert_eq!(p.apply(&preview).await.status, OperationStatus::Failed);
}

#[tokio::test]
async fn rejects_changed_checkout_cross_owner_tokens_malformed_and_unsafe_paths_without_mutation() {
    let p = fixture().await;
    let preview = p.preview().await;
    p.f.app.open(2, &p.f.repository).await;
    let request = json!({ "id": p.f.id, "token": preview["token"] });
    let wrong: RepositoryOperation =
        p.f.app
            .call(2, REPOSITORY_APPLY_PATCH, request)
            .await
            .expect("an accepted operation");
    assert_eq!(p.f.app.finished(2, &wrong.id).await.status, OperationStatus::Failed);
    p.f.repository.write("change.txt", "external edit\n");
    let before = p.snapshot().await;
    let stale = p.apply(&preview).await;
    assert_eq!(stale.status, OperationStatus::Failed);
    assert_eq!(
        stale.message,
        "The repository changed after patch preflight. Select the patch again."
    );
    for bytes in [
        "malformed",
        "--- /tmp/escape\n+++ /tmp/escape\n@@ -0,0 +1 @@\n+bad\n",
        "--- /dev/null\n+++ b/../escape\n@@ -0,0 +1 @@\n+bad\n",
        "--- /dev/null\n+++ b/.git/config\n@@ -0,0 +1 @@\n+bad\n",
    ] {
        let invalid = p.preview_bytes(bytes.as_bytes()).await;
        assert_eq!(invalid["state"], "invalid", "{bytes}");
        assert_eq!(p.apply(&invalid).await.status, OperationStatus::Failed);
    }
    assert_eq!(p.snapshot().await, before);
}

#[tokio::test]
async fn leaves_real_three_way_conflicts_visible_for_resolution_and_does_not_create_commits() {
    let p = fixture().await;
    p.f.repository.write("change.txt", "different\r\n");
    p.f.git(&["add", "."]).await;
    p.f.git(&["commit", "-qm", "Diverged"]).await;
    let head = p.f.git(&["rev-parse", "HEAD"]).await;
    let preview = p.preview().await;
    assert_eq!(preview["state"], "warning");
    let applied = p.apply(&preview).await;
    failed(&applied, FailureReason::Conflict);
    assert_eq!(
        applied.message,
        "The patch was applied with conflicts. Resolve and stage the files in Local Changes, then commit."
    );
    assert!(p.f.git(&["ls-files", "--unmerged"]).await.contains("change.txt"));
    assert_eq!(p.f.git(&["rev-parse", "HEAD"]).await, head);
    refused(
        p.preview_file(&p.path).await,
        ErrorCode::Unavailable,
        "Resolve the current conflicts or finish the pending operation before applying a patch.",
    );
}

#[tokio::test]
async fn bounds_files_refuses_symlink_traversal_and_malformed_mailboxes_and_cleans_up_on_tab_close() {
    let p = fixture().await;
    let from_clipboard = json!({ "id": p.f.id, "source": "clipboard" });
    let bounds = "Choose a nonempty patch no larger than 8 MiB.";
    p.f.app.shell.set_clipboard("");
    let empty = p.f.call(REPOSITORY_PREVIEW_PATCH, from_clipboard.clone()).await;
    refused(empty, ErrorCode::InvalidRequest, bounds);
    p.f.app.shell.set_clipboard(&"x".repeat(8 * 1024 * 1024 + 1));
    let large = p.f.call(REPOSITORY_PREVIEW_PATCH, from_clipboard.clone()).await;
    refused(large, ErrorCode::InvalidRequest, bounds);
    assert!(p.preview_file(&p.f.repository.path).await.is_err());
    #[cfg(unix)]
    {
        let link = p.f.repository.path.join("link");
        std::os::unix::fs::symlink(p.f.repository.root.path(), link).unwrap();
        let unsafe_path = b"--- /dev/null\n+++ b/link/escape\n@@ -0,0 +1 @@\n+bad\n";
        assert_eq!(p.preview_bytes(unsafe_path).await["state"], "invalid");
    }
    let envelope = format!("From {} Mon Sep 17 00:00:00 2001\n", p.head).into_bytes();
    let mailbox = [&envelope[..], &p.bytes, &envelope, &p.bytes].concat();
    assert_eq!(p.preview_bytes(&mailbox).await["state"], "invalid");

    // The clipboard is a source like a file, and is named as such.
    p.f.app.shell.set_clipboard(std::str::from_utf8(&p.bytes).unwrap());
    let valid = p.f.value(REPOSITORY_PREVIEW_PATCH, from_clipboard).await;
    assert_eq!(valid["location"], "Clipboard");
    p.f.value(REPOSITORY_CLOSE, p.f.session()).await;
    p.f.app.open(1, &p.f.repository).await;
    let expired = p.apply(&valid).await;
    assert_eq!(expired.status, OperationStatus::Failed);
    assert_eq!(expired.message, "The patch preview expired. Select the patch again.");
}

#[tokio::test]
async fn preserves_non_utf8_file_export_bytes_and_refuses_lossy_clipboard_conversion() {
    let p = fixture().await;
    p.f.repository.write("change.txt", [0xff_u8, 0x0a]);
    let target = json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": false });
    let destination = p.f.repository.sibling("raw.patch");
    let saved = p.save(target.clone(), &destination).await.expect("a saved patch");
    let written = std::fs::read(&destination).unwrap();
    assert!(written.contains(&0xff));
    assert_eq!(saved["status"], "saved");
    assert_eq!(saved["path"], destination.to_str().unwrap());
    assert_eq!(saved["byteLength"], written.len());
    assert_eq!(saved["message"], format!("Saved {} bytes as a patch.", written.len()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&destination).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    p.f.app.shell.set_clipboard("untouched");
    refused(
        p.copy(target).await,
        ErrorCode::Unavailable,
        "This patch is not UTF-8 text. Save it to a file to preserve its bytes.",
    );
    assert_eq!(p.f.app.shell.clipboard(), "untouched");
    p.f.git(&["reset", "--hard", "HEAD"]).await;
    let preview = p.preview_file(&destination).await.expect("a preview");
    succeeded(&p.apply(&preview).await);
    let applied = std::fs::read(p.f.repository.path.join("change.txt")).unwrap();
    assert_eq!(applied, [0xff, 0x0a]);
}

/// A patch is often the only other copy of the work in it.
#[cfg(unix)]
#[tokio::test]
async fn saving_a_patch_replaces_a_file_whole_and_never_what_a_link_leads_to() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let p = fixture().await;
    p.f.repository.write("change.txt", "changed\n");
    let target = json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": false });
    let destination = p.f.repository.sibling("work.patch");
    std::fs::write(&destination, "an earlier patch").unwrap();
    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut earlier = std::fs::File::open(&destination).unwrap();
    p.save(target.clone(), &destination).await.expect("a saved patch");
    assert!(std::fs::read_to_string(&destination).unwrap().contains("+changed"));
    let details = std::fs::metadata(&destination).unwrap();
    assert_eq!(details.permissions().mode() & 0o777, 0o644);
    // The earlier file was never written to: it was whole until the new one took its name.
    let mut content = String::new();
    earlier.read_to_string(&mut content).unwrap();
    assert_eq!(content, "an earlier patch");

    let (kept, link) = (p.f.repository.sibling("kept"), p.f.repository.sibling("link.patch"));
    std::fs::write(&kept, "kept").unwrap();
    std::os::unix::fs::symlink(&kept, &link).unwrap();
    refused(
        p.save(target, &link).await,
        ErrorCode::InvalidRequest,
        "Choose a regular destination file without links.",
    );
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
    assert!(link.is_symlink());
}

#[tokio::test]
async fn exports_the_exact_root_and_selected_merge_parent_refusing_an_ambiguous_or_invalid_parent() {
    let p = fixture().await;
    let commit = |commit_id: &str| json!({ "kind": "commit", "commitId": commit_id });
    assert_eq!(p.copy(commit(&p.head)).await, Ok(Value::Null));
    let root = p.f.app.shell.clipboard();
    assert!(root.contains("Subject: [PATCH] Baseline"));
    assert!(root.contains("new file mode"));
    p.f.git(&["checkout", "-qb", "side"]).await;
    p.f.repository.write("side.txt", "side\n");
    p.f.git(&["add", "."]).await;
    p.f.git(&["commit", "-qm", "Side"]).await;
    p.f.git(&["checkout", "--quiet", "main"]).await;
    p.f.git(&["merge", "--no-ff", "-m", "Merge side", "side"]).await;
    let commit_id = p.f.git(&["rev-parse", "HEAD"]).await;
    let parent = "Choose a valid parent for the merge commit patch.";
    p.f.app.shell.set_clipboard("untouched");
    refused(p.copy(commit(&commit_id)).await, ErrorCode::Unavailable, parent);
    assert_eq!(p.f.app.shell.clipboard(), "untouched");
    for parent in [1, 2] {
        let target = json!({ "kind": "commit", "commitId": commit_id, "parent": parent });
        assert_eq!(p.copy(target).await, Ok(Value::Null));
        let range = format!("{commit_id}^{parent}");
        let diff = [
            "diff",
            "--no-ext-diff",
            "--binary",
            "--full-index",
            "--find-renames",
            range.as_str(),
            commit_id.as_str(),
            "--",
        ];
        let expected = stdout(&p.f.repository, &diff).await;
        assert_eq!(p.f.app.shell.clipboard().as_bytes(), expected);
    }
    p.f.app.shell.set_clipboard("untouched");
    let third = json!({ "kind": "commit", "commitId": commit_id, "parent": 3 });
    refused(p.copy(third).await, ErrorCode::Unavailable, parent);
    assert_eq!(p.f.app.shell.clipboard(), "untouched");
}

// stash-service.test.ts: "inspects and exports commit, stash, and selected working patches"

/// Saves the patch of `target` in a file of this name beside the repository.
async fn save_to(f: &Fixture, target: Value, name: &str) -> (Value, PathBuf) {
    let destination = f.repository.sibling(name);
    f.app.shell.reply_save(Some(destination.clone()));
    let request = json!({ "id": f.id, "target": target });
    (f.value(REPOSITORY_SAVE_PATCH, request).await, destination)
}

#[tokio::test]
async fn inspects_and_exports_commit_stash_and_selected_working_patches() {
    let f = Fixture::with_files(&[("a.txt", "a base\n"), ("b.txt", "b base\n")]).await;
    f.repository.write("a.txt", "working\n");
    let target = json!({ "kind": "working", "paths": ["a.txt"], "includeUntracked": true });
    let (working, working_patch) = save_to(&f, target, "working.patch").await;
    assert_eq!(working["status"], "saved");
    assert_eq!(working["path"], working_patch.to_str().unwrap());
    assert!(std::fs::read_to_string(&working_patch).unwrap().contains("working"));
    let (owner, dialog) = f.app.shell.save_dialogs().pop().expect("the dialog");
    assert_eq!(owner, 1);
    assert_eq!(dialog.title.as_deref(), Some("Save Patch"));
    assert_eq!(dialog.default_path, Some(PathBuf::from("working-changes.patch")));
    assert_eq!(dialog.filters, [FileFilter::new("Git patches", &["patch", "diff"])]);

    let stash = json!({ "kind": "save", "message": "export me", "includeUntracked": false, "paths": [] });
    let saved = f
        .operation(
            REPOSITORY_START_STASH_OPERATION,
            json!({ "id": f.id, "request": stash }),
        )
        .await;
    succeeded(&saved);
    let stashes = f.value(REPOSITORY_LIST_STASHES, f.session()).await;
    let entry = stashes[0]["commitId"].as_str().expect("a stash");
    let details = json!({ "id": f.id, "stashId": entry });
    let details = f.value(REPOSITORY_GET_STASH_DETAILS, details).await;
    assert_eq!(details["state"], "text");
    assert_eq!(details["entry"]["message"], "export me");
    assert!(details["content"].as_str().unwrap().contains("working"));

    let (_, stash_patch) = save_to(&f, json!({ "kind": "stash", "stashId": entry }), "stash.patch").await;
    assert!(std::fs::read_to_string(&stash_patch).unwrap().contains("working"));
    let suggested = f.app.shell.save_dialogs().pop().unwrap().1.default_path;
    assert_eq!(suggested, Some(PathBuf::from(format!("{}-stash.patch", &entry[..12]))));

    let head = f.git(&["rev-parse", "HEAD"]).await;
    let (_, commit_patch) = save_to(&f, json!({ "kind": "commit", "commitId": head }), "commit.patch").await;
    assert!(std::fs::read_to_string(&commit_patch)
        .unwrap()
        .contains("Subject: [PATCH] base"));
    let suggested = f.app.shell.save_dialogs().pop().unwrap().1.default_path;
    assert_eq!(suggested, Some(PathBuf::from(format!("{}.patch", &head[..12]))));
}

/// The dialog asks before it replaces a file, but not whether the file is Git's or in Git.
#[tokio::test]
async fn saves_a_patch_into_the_working_tree_but_over_no_tracked_file_and_not_into_the_git_folder() {
    let p = fixture().await;
    let target = json!({ "kind": "commit", "commitId": p.head });
    let repository = &p.f.repository;
    let inside = repository.write("notes/mine.patch", "an earlier patch");
    let saved = p.save(target.clone(), &inside).await.expect("a saved patch");
    assert_eq!(saved["path"], inside.to_str().unwrap());
    assert!(repository
        .read("notes/mine.patch")
        .contains("Subject: [PATCH] Baseline"));

    let before = p.snapshot().await;
    let git_dir = repository.git_dir();
    for destination in [
        git_dir.join("config"),
        git_dir.join("refs/heads/new"),
        git_dir.join("x.patch"),
    ] {
        refused(
            p.save(target.clone(), &destination).await,
            ErrorCode::InvalidRequest,
            "Save the patch outside the .git folder of the repository.",
        );
    }
    refused(
        p.save(target.clone(), &repository.path.join("notes/../change.txt"))
            .await,
        ErrorCode::InvalidRequest,
        "Git tracks the selected file, and the patch would replace it. Choose another name.",
    );
    assert_eq!(p.snapshot().await, before);
    assert!(!git_dir.join("x.patch").exists() && !git_dir.join("refs/heads/new").exists());

    // Not in the system's words, which name the file.
    let absent = repository.sibling("absent").join("x.patch");
    refused(
        p.save(target, &absent).await,
        ErrorCode::OperationFailed,
        "The patch could not be saved there. A file or folder this needs does not exist any more.",
    );
}

#[tokio::test]
async fn says_what_is_missing_when_a_patch_is_copied_or_saved() {
    let p = fixture().await;
    let gone = "0123456789abcdef0123456789abcdef01234567";
    for (target, message) in [
        (
            json!({ "kind": "commit", "commitId": gone }),
            "That commit is no longer available. Refresh the history and try again.",
        ),
        (
            json!({ "kind": "stash", "stashId": gone }),
            "That stash is no longer available. Refresh the stash list and try again.",
        ),
        (
            json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": true }),
            "A selected working-tree path is no longer changed. Refresh and try again.",
        ),
    ] {
        refused(p.copy(target.clone()).await, ErrorCode::OperationFailed, message);
        let destination = p.f.repository.sibling("gone.patch");
        refused(p.save(target, &destination).await, ErrorCode::OperationFailed, message);
        assert!(!destination.exists());
    }
    p.f.repository
        .write("change.txt", "more than can be imported\n".repeat(400_000));
    let target = json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": true });
    refused(
        p.copy(target).await,
        ErrorCode::Unavailable,
        "The patch is larger than 8 MiB, which is the most that can be copied or saved.",
    );
}

/// What does not depend on the answer is asked before the dialog.
#[tokio::test]
async fn no_dialog_opens_for_a_repository_that_has_no_patch_to_save() {
    let bare = TempRepo::init_bare().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &bare).await.id;
    let target = json!({ "kind": "working", "paths": ["change.txt"], "includeUntracked": true });
    let answer: Answer = app
        .call(1, REPOSITORY_SAVE_PATCH, json!({ "id": id, "target": target }))
        .await;
    refused(
        answer,
        ErrorCode::Unavailable,
        "This repository has no working tree to export.",
    );
    assert!(app.shell.save_dialogs().is_empty());
}

#[tokio::test]
async fn a_patch_that_cannot_be_applied_says_that_no_file_was_changed() {
    let p = fixture().await;
    let context = b"diff --git a/change.txt b/change.txt\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n--- a/change.txt\n+++ b/change.txt\n@@ -1 +1 @@\n-nothing like it\n+after\n";
    let preview = p.preview_bytes(context).await;
    assert_eq!(preview["state"], "warning");
    let before = p.snapshot().await;
    let refused = p.apply(&preview).await;
    failed(&refused, FailureReason::Other);
    assert_eq!(refused.message, "Git could not apply the patch. No file was changed.");
    assert_ne!(refused.output, "");
    assert_eq!(p.snapshot().await, before);
}

/// Git, stopped once `git apply` has done its work, or before it has begun.
struct Stopping {
    inner: std::sync::Arc<dyn GitRun>,
    applies: std::sync::atomic::AtomicBool,
    error: fn() -> GitError,
}

#[async_trait::async_trait]
impl GitRun for Stopping {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.first().is_some_and(|command| command == "apply") && args.contains(&"--3way".to_owned()) {
            if self.applies.load(std::sync::atomic::Ordering::SeqCst) {
                self.inner.run(args, options).await?;
            }
            return Err((self.error)().into());
        }
        self.inner.run(args, options).await
    }
}

#[tokio::test]
async fn a_patch_that_was_stopped_says_whether_files_were_changed() {
    type Failure = fn() -> GitError;
    let errors: [(Failure, FailureReason, &str); 2] = [
        (
            || GitError::Cancelled,
            FailureReason::Cancelled,
            "Applying the patch was cancelled.",
        ),
        (
            || GitError::Timeout,
            FailureReason::Timeout,
            "Git took too long to apply the patch.",
        ),
    ];
    for (error, reason, what) in errors {
        for (applies, left) in [
            (false, "No file was changed."),
            (
                true,
                "Some of its files may be changed already. Review Local Changes before you apply it again.",
            ),
        ] {
            let mut p = fixture().await;
            let runner = std::sync::Arc::new(Stopping {
                inner: test_runner(),
                applies: applies.into(),
                error,
            });
            let app = TestBackend::builder().runner(runner).build();
            p.f.id = app.open_trusted(1, &p.f.repository).await.id;
            p.f.app = app;
            let preview = p.preview().await;
            let stopped = p.apply(&preview).await;
            assert_eq!(stopped.failure_reason, Some(reason), "{stopped:?}");
            assert_eq!(stopped.message, format!("{what} {left}"));
        }
    }
}

#[tokio::test]
async fn a_preview_reads_the_changes_once() {
    let mut p = fixture().await;
    let recording = Recording::new();
    let app = TestBackend::builder().runner(recording.clone()).build();
    p.f.id = app.open_trusted(1, &p.f.repository).await.id;
    p.f.app = app;
    recording.count("status");
    assert_eq!(p.preview().await["state"], "clean");
    assert_eq!(recording.count("status"), 1);
}
