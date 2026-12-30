//! `repository:preview-discard`, `repository:apply-working-change`,
//! `repository:get-commit-context`, `repository:commit` and `repository:get-amend-changes`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use super::{refused, succeeded, valid_requests, Fixture, BUSY};
use crate::backend::testing::TestBackend;
use crate::dto::{OperationKind, OperationStatus, RepositoryOperation};
use crate::error::{ErrorCode, GitError, Result};
use crate::git::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::testing::{test_runner, TempRepo};

fn is_snapshot(value: &Value) -> bool {
    let text = value.as_str().unwrap_or_default();
    text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn paths(changes: &Value) -> Vec<&str> {
    let changes = changes.as_array().expect("a list of changes").iter();
    changes.map(|change| change["path"].as_str().unwrap()).collect()
}

// repository-service.test.ts

#[tokio::test]
async fn applies_a_validated_working_tree_hunk_through_the_repository_service() {
    let f = Fixture::with_files(&[("file.txt", "one\ntwo\n")]).await;
    let repository = &f.repository;
    repository.write("file.txt", "one changed\ntwo\n");

    let diff = f.diff("unstaged", "file.txt").await;
    assert!(is_snapshot(&json!(diff.snapshot)));
    let request = json!({
        "id": f.id,
        "action": "stage",
        "targets": [Fixture::target("unstaged", "file.txt")],
        "snapshot": diff.snapshot,
        "selection": { "kind": "hunk", "hunk": 0 },
    });
    let result = f.call(REPOSITORY_APPLY_WORKING_CHANGE, request.clone()).await.unwrap();
    assert_eq!(
        (&result["repositoryId"], &result["action"]),
        (&json!(f.id), &json!("stage"))
    );
    assert_eq!(result["targets"], request["targets"]);
    assert_eq!(result["selection"], request["selection"]);
    assert_eq!(paths(&result["changes"]["staged"]), ["file.txt"]);
    assert_eq!(paths(&result["changes"]["unstaged"]), [] as [&str; 0]);
    let staged = repository.try_git(&["diff", "--cached", "--exit-code"]).await;
    let exit_code = staged
        .expect_err("a staged difference")
        .git_command()
        .unwrap()
        .exit_code;
    assert_eq!(exit_code, Some(1));
    assert_eq!(repository.git(&["diff", "--exit-code"]).await, "");

    // The reviewed hunk is staged by now, so the same request is no longer current.
    let stale = f.call(REPOSITORY_APPLY_WORKING_CHANGE, request).await;
    assert_eq!(stale.expect_err("a refusal").code, ErrorCode::StaleSnapshot);
}

/// An error would say that nothing was staged.
#[tokio::test]
async fn a_change_is_done_even_if_the_changes_cannot_be_read_afterwards() {
    let repository = TempRepo::with_commit().await;
    let added = AtomicBool::new(false);
    let runner = InterferingRunner::transforming(repository.runner.clone(), move |args, result| {
        let is = |name: &str| args.iter().any(|argument| argument == name);
        added.fetch_or(is("update-index"), Ordering::SeqCst);
        if is("status") && added.load(Ordering::SeqCst) {
            return Err(GitError::Timeout.into());
        }
        result
    });
    let app = TestBackend::builder().runner(Arc::new(runner)).build();
    let f = Fixture::over(repository, app).await;
    f.repository.write("file.txt", "two\n");
    let result = f.stage("unstaged", "file.txt").await.unwrap();
    assert_eq!(result["action"], "stage");
    assert_eq!(result.get("changes"), None);
    let staged = f.repository.git(&["diff", "--cached", "--name-only"]).await;
    assert_eq!(staged, "file.txt");
    let logged = f.app.logged.lock().unwrap().join(" ");
    assert!(logged.contains("reading the changes failed"), "{logged}");
}

#[tokio::test]
async fn commits_staged_changes_through_the_repository_service_and_rejects_a_stale_composer() {
    let repository = TempRepo::init().await;
    repository.write("file.txt", "one\n");
    repository.git(&["add", "--", "file.txt"]).await;
    let f = Fixture::over(repository, TestBackend::new()).await;

    let context = f.commit_context().await;
    assert_eq!(
        (&context["repositoryId"], &context["stagedCount"], &context["amend"]),
        (&json!(f.id), &json!(1), &Value::Null)
    );
    // Only a repository this window has open can be addressed.
    let foreign = json!({ "id": format!("repo-{}", "7".repeat(64)) });
    refused(
        f.call(REPOSITORY_GET_COMMIT_CONTEXT, foreign).await,
        ErrorCode::RepositoryNotOpen,
        "That repository tab is not open in this window.",
    );

    let request = f.commit_request("Service commit", false, &context["snapshot"]);
    let committed = f.operation(REPOSITORY_COMMIT, request).await;
    succeeded(&committed);
    let head = f.repository.head().await;
    assert_eq!(
        (committed.kind, committed.title.as_str(), committed.message.as_str()),
        (
            OperationKind::Commit,
            "Commit",
            format!("Created commit {}.", &head[..7]).as_str()
        )
    );
    assert!(
        committed.command.starts_with("git \"commit\" "),
        "{}",
        committed.command
    );
    let result = committed.result.expect("the commit's result");
    assert_eq!(result.kind, "commit");
    assert_eq!(
        (
            &result.value["status"],
            &result.value["amended"],
            &result.value["subject"],
            &result.value["commitId"]
        ),
        (
            &json!("committed"),
            &json!(false),
            &json!("Service commit"),
            &json!(head)
        )
    );
    assert_eq!(f.repository.git(&["log", "-1", "--format=%s"]).await, "Service commit");

    let stale = f.commit_request("Stale commit", true, &context["snapshot"]);
    let stale = f.operation(REPOSITORY_COMMIT, stale).await;
    assert_eq!(
        (
            stale.status,
            stale.title.as_str(),
            stale.command.as_str(),
            stale.message.as_str()
        ),
        (
            OperationStatus::Failed,
            "Amend commit",
            "git commit --amend",
            "The repository changed after the commit details were read. Refresh and try again."
        )
    );
    assert_eq!(f.repository.head().await, head);
}

/// What an amend would contain, and the refusal on a branch without a commit.
#[tokio::test]
async fn reads_what_an_amended_commit_would_contain() {
    let repository = TempRepo::init().await;
    repository.write("file.txt", "one\n");
    repository.git(&["add", "--", "file.txt"]).await;
    let f = Fixture::over(repository, TestBackend::new()).await;
    refused(
        f.call(REPOSITORY_GET_AMEND_CHANGES, f.session()).await,
        ErrorCode::Unavailable,
        "This branch has no commit to amend.",
    );
    succeeded(&f.commit("first").await);
    let amend = f.call(REPOSITORY_GET_AMEND_CHANGES, f.session()).await.unwrap();
    assert_eq!(
        (&amend["commitId"], &amend["parentId"]),
        (&json!(f.repository.head().await), &Value::Null)
    );
    assert_eq!(paths(&amend["changes"]), ["file.txt"]);
}

// staging-service.test.ts, through the channels

#[tokio::test]
async fn previews_a_discard_without_mutation_and_rejects_stale_bytes() {
    let f = Fixture::with_files(&[("file.txt", "base\n"), ("other.txt", "other base\n")]).await;
    let repository = &f.repository;
    repository.write("file.txt", "discard one\n");
    repository.write("other.txt", "discard two\n");
    let targets = json!([
        Fixture::target("unstaged", "file.txt"),
        Fixture::target("unstaged", "other.txt")
    ]);
    let before = repository.git(&["diff", "--binary"]).await;
    let request = json!({ "id": f.id, "targets": targets });
    let preview = f.call(REPOSITORY_PREVIEW_DISCARD, request.clone()).await.unwrap();
    let previewed: Vec<&str> = preview["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["target"]["path"].as_str().unwrap())
        .collect();
    assert_eq!(previewed, ["file.txt", "other.txt"]);
    assert!(is_snapshot(&preview["snapshot"]));
    assert_eq!(repository.git(&["diff", "--binary"]).await, before);

    let unchanged = json!({ "id": f.id, "targets": [Fixture::target("unstaged", "missing.txt")] });
    let unchanged = f.call(REPOSITORY_PREVIEW_DISCARD, unchanged).await;
    assert!(unchanged.is_err());

    repository.write("other.txt", "new external edit\n");
    let discard = |snapshot: &Value| {
        json!({
            "id": f.id,
            "action": "discard",
            "targets": targets,
            "selection": { "kind": "file" },
            "snapshot": snapshot,
        })
    };
    refused(
        f.call(REPOSITORY_APPLY_WORKING_CHANGE, discard(&preview["snapshot"]))
            .await,
        ErrorCode::StaleSnapshot,
        "The file changed after its diff was read. Refresh the changes and try again.",
    );
    assert_eq!(repository.read("file.txt"), "discard one\n");
    let fresh = f.call(REPOSITORY_PREVIEW_DISCARD, request).await.unwrap();
    let result = f
        .call(REPOSITORY_APPLY_WORKING_CHANGE, discard(&fresh["snapshot"]))
        .await
        .unwrap();
    assert_eq!(paths(&result["changes"]["unstaged"]), [] as [&str; 0]);
    assert_eq!(repository.read("file.txt"), "base\n");
    assert_eq!(repository.read("other.txt"), "other base\n");
}

// p01-infrastructure.test.ts

/// The lock-file half of "keeps Git ownership checks and existing lock files intact".
#[tokio::test]
async fn keeps_existing_lock_files_intact() {
    let f = Fixture::with_files(&[("file.txt", "one\n")]).await;
    let repository = &f.repository;
    let lock = repository.git_dir().join("index.lock");
    std::fs::write(&lock, "owned by another Git process").unwrap();
    repository.write("new.txt", "new\n");
    refused(
        f.stage("untracked", "new.txt").await,
        ErrorCode::OperationFailed,
        "Git could not update the working tree changes. Another Git process is using this repository, or one that stopped left a lock file behind. Try again in a moment.",
    );
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "owned by another Git process");
    assert_eq!(repository.git(&["ls-files", "--", "new.txt"]).await, "");
}

/// The half of "opens history without executing repository programs, persists shared worktree
/// trust and revokes it" that concerns this slice: nothing of an untrusted repository is run.
#[cfg(unix)]
#[tokio::test]
async fn runs_no_repository_program_before_the_repository_is_trusted() {
    use std::os::unix::fs::PermissionsExt;

    let repository = TempRepo::with_commit().await;
    let marker = repository.sibling("program-ran");
    let hooks = repository.git_dir().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    std::fs::write(&hook, format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let app = TestBackend::new();
    let id = app.open(1, &repository).await.id;
    let f = Fixture { app, repository, id };
    f.repository.write("new.txt", "new\n");

    let untrusted = f.stage("untracked", "new.txt").await.expect_err("a refusal");
    assert_eq!(untrusted.code, ErrorCode::RepositoryUntrusted);
    assert_eq!(f.repository.git(&["ls-files", "--", "new.txt"]).await, "");
    f.repository.git(&["add", "--", "new.txt"]).await;
    let request = f.commit_request("untrusted", false, &json!("0".repeat(64)));
    let ended = f.operation(REPOSITORY_COMMIT, request).await;
    assert_eq!(ended.status, OperationStatus::Failed, "{}", ended.message);
    assert!(!marker.exists());

    f.app.trust(1, &f.id).await;
    succeeded(&f.commit("trusted").await);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran");
}

// review-regressions.test.ts

/// The staging half of "stages and diffs literal wildcard, bracket, and colon filenames without
/// including other paths".
#[cfg(unix)]
#[tokio::test]
async fn stages_literal_wildcard_bracket_and_colon_filenames_without_including_other_paths() {
    let names = ["note*.txt", "notes.txt", "[ab].txt", "a.txt", ":(glob)*.txt"];
    let files: Vec<(&str, &str)> = names.iter().map(|name| (*name, "original\n")).collect();
    let f = Fixture::with_files(&files).await;
    for name in names {
        f.repository.write(name, format!("edited {name}\n"));
    }
    for name in ["note*.txt", "[ab].txt", ":(glob)*.txt"] {
        f.stage("unstaged", name).await.unwrap();
    }
    let staged = f.repository.git(&["diff", "--cached", "--name-only"]).await;
    let mut staged: Vec<&str> = staged.split('\n').collect();
    staged.sort_unstable();
    assert_eq!(staged, [":(glob)*.txt", "[ab].txt", "note*.txt"]);
    assert_eq!(f.repository.git(&["diff", "--name-only"]).await, "a.txt\nnotes.txt");
}

/// The installed Git, with every `git commit` held until it is released.
struct Gate {
    inner: Arc<dyn GitRun>,
    entered: Semaphore,
    release: Semaphore,
}

#[async_trait]
impl GitRun for Gate {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.get(git_command_index(args)).map(String::as_str) == Some("commit") {
            self.entered.add_permits(1);
            self.release.acquire().await.expect("an open gate").forget();
        }
        self.inner.run(args, options).await
    }
}

#[tokio::test]
async fn returns_a_commit_job_before_the_control_deadline_and_retains_the_final_result() {
    let gate = Arc::new(Gate {
        inner: test_runner(),
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let app = TestBackend::builder().runner(gate.clone()).build();
    let f = Fixture::over(TempRepo::with_commit().await, app).await;
    f.repository.write("file.txt", "commit me\n");
    f.repository.git(&["add", "--all"]).await;
    let context = f.commit_context().await;
    let request = f.commit_request("slow job", false, &context["snapshot"]);
    let accepted: RepositoryOperation = f.app.call(1, REPOSITORY_COMMIT, request).await.unwrap();
    assert_eq!(accepted.status, OperationStatus::Running);
    gate.entered.acquire().await.unwrap().forget();
    assert_eq!(f.app.backend.list_operations(1_u32)[0].status, OperationStatus::Running);

    // While it runs, the repository takes no second operation and no resolution of its own.
    for (channel, request) in valid_requests(&f.id) {
        match channel {
            REPOSITORY_COMMIT | REPOSITORY_START_STASH_OPERATION | REPOSITORY_START_CONFLICT_RESOLUTION => {
                refused(f.call(channel, request).await, ErrorCode::OperationFailed, BUSY);
            }
            REPOSITORY_RESOLVE_CONFLICT => refused(
                f.call(channel, request).await,
                ErrorCode::OperationFailed,
                "Wait for the current Git operation to finish before staging a conflict resolution.",
            ),
            _ => {}
        }
    }

    gate.release.add_permits(1);
    let finished = f.app.finished(1, &accepted.id).await;
    succeeded(&finished);
    let result = finished.result.expect("the commit's result");
    assert_eq!(
        (result.kind.as_str(), &result.value["status"]),
        ("commit", &json!("committed"))
    );
    assert_eq!(f.repository.git(&["log", "-1", "--format=%s"]).await, "slow job");
}

// merge-modes.test.ts

/// The repository of `merge-modes.test.ts`. Returns `HEAD` of `main` and of `feature`.
async fn merge_modes(divergent: bool) -> (Fixture, String, String) {
    let f = Fixture::with_files(&[("base.txt", "base\n")]).await;
    let repository = &f.repository;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    let source = repository
        .commit_file("feature.txt", "feature\n", "feature addition")
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    if divergent {
        repository.commit_file("main.txt", "main\n", "main addition").await;
    }
    let before = repository.head().await;
    (f, before, source)
}

#[tokio::test]
async fn pauses_a_divergent_no_commit_merge_and_completes_through_the_ordinary_composer() {
    let (f, before, source) = merge_modes(true).await;
    let repository = &f.repository;
    // The original pauses the merge through a merge operation of another slice.
    repository
        .git(&["merge", "--quiet", "--no-commit", "--no-ff", "feature"])
        .await;
    assert_eq!(repository.head().await, before);
    assert_eq!(repository.git(&["rev-parse", "MERGE_HEAD"]).await, source);
    let context = f.commit_context().await;
    assert_eq!(
        (&context["pendingOperation"], &context["stagedCount"]),
        (&json!("merge"), &json!(1))
    );
    let pending = context["pendingMessage"].as_str().unwrap();
    assert!(pending.contains("Merge branch 'feature'"), "{pending}");
    let request = f.commit_request("Merge branch 'feature'", false, &context["snapshot"]);
    succeeded(&f.operation(REPOSITORY_COMMIT, request).await);
    assert_eq!(
        repository.git(&["show", "-s", "--format=%P", "HEAD"]).await,
        format!("{before} {source}")
    );
    assert_eq!(f.commit_context().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn persists_a_squash_pause_across_a_fresh_service_and_completes_as_a_single_parent_commit() {
    let (f, before, _) = merge_modes(false).await;
    // The original pauses the merge through a merge operation of another slice.
    f.repository.git(&["merge", "--quiet", "--squash", "feature"]).await;
    assert_eq!(f.repository.head().await, before);
    assert!(f
        .repository
        .try_git(&["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
        .await
        .is_err());
    let f = f.restarted().await;
    let context = f.commit_context().await;
    assert_eq!(context["pendingOperation"], json!("squash"));
    let pending = context["pendingMessage"].as_str().unwrap();
    assert!(pending.contains("feature addition"), "{pending}");
    let request = f.commit_request("Squashed feature", false, &context["snapshot"]);
    succeeded(&f.operation(REPOSITORY_COMMIT, request).await);
    assert_eq!(f.repository.git(&["show", "-s", "--format=%P", "HEAD"]).await, before);
    assert_eq!(f.commit_context().await["pendingOperation"], Value::Null);
}
