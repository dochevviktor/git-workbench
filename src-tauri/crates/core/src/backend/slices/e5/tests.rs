//! Tests of the slice, through the router as a window calls it.
//!
//! The cases are those of the TypeScript suite that reach this slice's channels. A step a case
//! takes through a channel of a slice that is not in the build (references, network) is taken
//! with Git itself, and the comment says so.

mod history_operations;
mod interactive_rebase;
mod merge_modes;
mod patches;
mod recovery;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::backend::testing::TestBackend;
use crate::dto::{FailureReason, OperationKind, OperationStatus, RepositoryOperation};
use crate::error::{BackendError, ErrorCode, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::ipc::channels::*;
use crate::ipc::{Caller, Envelope, InspectorKind, WindowKind};
use crate::testing::{test_runner, TempRepo};

type Answer = std::result::Result<Value, BackendError>;

const NOT_VALID: &str = "The request was not valid.";
const TOKEN: &str = "6f1c1d6e-6f0b-4c53-8a52-0d7c8a8f4b11";

#[track_caller]
fn refused(answer: Answer, code: ErrorCode, message: &str) {
    let error = answer.expect_err("a refusal");
    assert_eq!((error.code, error.message.as_str()), (code, message));
}

#[track_caller]
fn succeeded(operation: &RepositoryOperation) {
    assert_eq!(
        operation.status,
        OperationStatus::Succeeded,
        "{} {}",
        operation.message,
        operation.output
    );
}

#[track_caller]
fn failed(operation: &RepositoryOperation, reason: FailureReason) {
    assert_eq!(
        (operation.status, operation.failure_reason),
        (OperationStatus::Failed, Some(reason)),
        "{} {}",
        operation.message,
        operation.output
    );
}

/// Git, with every command recorded.
struct Recording {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Recording {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: test_runner(),
            calls: Mutex::default(),
        })
    }

    /// How often `command` ran since the last time this was asked.
    fn count(&self, command: &str) -> usize {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        calls
            .iter()
            .filter(|call| call.iter().any(|argument| argument == command))
            .count()
    }
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        self.inner.run(args, options).await
    }
}

/// Installs a hook. POSIX only: Git runs it through its `#!` line.
#[cfg(unix)]
fn hook(repository: &TempRepo, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = repository.write(&format!(".git/hooks/{name}"), format!("#!/bin/sh\n{script}\n"));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("an executable hook");
}

/// A backend with one trusted repository open in window 1.
struct Fixture {
    app: TestBackend,
    repository: TempRepo,
    id: String,
}

impl Fixture {
    async fn over(repository: TempRepo) -> Self {
        let app = TestBackend::new();
        let id = app.open_trusted(1, &repository).await.id;
        Self { app, repository, id }
    }

    /// A repository whose first commit holds `files`.
    async fn with_files(files: &[(&str, &str)]) -> Self {
        let repository = TempRepo::init().await;
        for (path, content) in files {
            repository.write(path, content);
        }
        repository.git(&["add", "--all"]).await;
        repository.git(&["commit", "--quiet", "-m", "base"]).await;
        Self::over(repository).await
    }

    /// The same repository in a backend that was started again on the same profile.
    async fn restarted(self) -> Self {
        let app = self.app.restart().await;
        let id = app.open(1, &self.repository).await.id;
        assert_eq!(id, self.id);
        Self { app, ..self }
    }

    fn session(&self) -> Value {
        json!({ "id": self.id })
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    /// Writes one file, stages everything and commits. Returns the new commit.
    async fn commit_all(&self, path: &str, content: &str, message: &str) -> String {
        self.repository.write(path, content);
        self.git(&["add", "--all"]).await;
        self.git(&["commit", "--quiet", "-m", message]).await;
        self.repository.head().await
    }

    async fn call(&self, channel: &str, payload: Value) -> Answer {
        self.app.call(1, channel, payload).await
    }

    /// The answer of a request that is expected to be accepted.
    async fn value(&self, channel: &str, payload: Value) -> Value {
        match self.call(channel, payload).await {
            Ok(value) => value,
            Err(error) => panic!("{channel} was refused: {:?} {}", error.code, error.message),
        }
    }

    /// Starts an operation and waits for its end.
    async fn operation(&self, channel: &str, payload: Value) -> RepositoryOperation {
        let accepted: RepositoryOperation = match self.app.call(1, channel, payload).await {
            Ok(accepted) => accepted,
            Err(error) => panic!("{channel} was refused: {:?} {}", error.code, error.message),
        };
        assert_eq!(accepted.status, OperationStatus::Running);
        self.app.finished(1, &accepted.id).await
    }

    async fn local_changes(&self) -> Value {
        self.value(REPOSITORY_PREVIEW_LOCAL_CHANGES, self.session()).await
    }

    async fn recovery(&self) -> Value {
        self.value(REPOSITORY_GET_RECOVERY, self.session()).await
    }

    /// Carries out a recovery action on the state as it is read now.
    async fn recover(&self, action: &str) -> RepositoryOperation {
        let state = self.recovery().await;
        self.recover_from(&state, action).await
    }

    async fn recover_from(&self, state: &Value, action: &str) -> RepositoryOperation {
        let request = json!({ "id": self.id, "action": action, "snapshot": state["snapshot"] });
        self.operation(REPOSITORY_RECOVER, request).await
    }

    async fn commit_context(&self) -> Value {
        self.value(REPOSITORY_GET_COMMIT_CONTEXT, self.session()).await
    }

    /// Commits through `repository:commit`, with the snapshot of a context read just before.
    async fn commit(&self, subject: &str, body: &str, amend: bool) -> RepositoryOperation {
        let context = self.commit_context().await;
        let request = json!({
            "id": self.id,
            "subject": subject,
            "body": body,
            "amend": amend,
            "snapshot": context["snapshot"],
            "skipHooks": false,
        });
        self.operation(REPOSITORY_COMMIT, request).await
    }

    async fn conflicts(&self, path: Option<&str>) -> Value {
        let mut request = self.session();
        if let Some(path) = path {
            request["path"] = json!(path);
        }
        self.value(REPOSITORY_GET_CONFLICTS, request).await
    }
}

/// One request per channel that the contract accepts, for a repository in any state.
fn valid_requests(id: &str) -> Vec<(&'static str, Value)> {
    let snapshot = "a".repeat(64);
    let commit = "b".repeat(40);
    let row = json!({ "commitId": commit, "action": "pick", "subject": "Subject", "body": "" });
    vec![
        (REPOSITORY_PREVIEW_LOCAL_CHANGES, json!({ "id": id })),
        (REPOSITORY_GET_RECOVERY, json!({ "id": id })),
        (
            REPOSITORY_RECOVER,
            json!({ "id": id, "snapshot": snapshot, "action": "abort" }),
        ),
        (
            REPOSITORY_COPY_PATCH,
            json!({ "id": id, "target": { "kind": "commit", "commitId": commit } }),
        ),
        (REPOSITORY_PREVIEW_PATCH, json!({ "id": id, "source": "clipboard" })),
        (REPOSITORY_APPLY_PATCH, json!({ "id": id, "token": TOKEN })),
        (REPOSITORY_RELEASE_PATCH, json!({ "id": id, "token": TOKEN })),
        (
            REPOSITORY_SAVE_PATCH,
            json!({ "id": id, "target": { "kind": "stash", "stashId": commit } }),
        ),
        (
            REPOSITORY_START_MERGE_REBASE,
            json!({ "id": id, "action": {
                "kind": "merge", "sourceFullName": "refs/heads/topic", "snapshot": snapshot, "autostash": false,
            } }),
        ),
        (
            REPOSITORY_GET_MERGE_REBASE_PREVIEW,
            json!({ "id": id, "kind": "rebase", "sourceFullName": "refs/heads/topic" }),
        ),
        (
            REPOSITORY_GET_HISTORY_OPERATION_PREVIEW,
            json!({ "kind": "revert", "id": id, "commitId": commit }),
        ),
        (
            REPOSITORY_START_HISTORY_OPERATION,
            json!({ "id": id, "action": {
                "kind": "reset", "targetCommitId": commit, "mode": "mixed", "snapshot": snapshot,
                "confirmDiscard": false,
            } }),
        ),
        (
            REPOSITORY_GET_INTERACTIVE_REBASE_PLAN,
            json!({ "id": id, "ontoCommitId": null }),
        ),
        (
            REPOSITORY_START_INTERACTIVE_REBASE,
            json!({
                "id": id, "ontoCommitId": commit, "snapshot": snapshot, "actions": [row],
                "autosquash": false, "autostash": false,
            }),
        ),
    ]
}

// commit-inspector-policy.ts, `canInvokeInspector`: none of these channels is an inspector's.
// patch-service.test.ts: "keeps patch capabilities out of inspectors and rejects
// renderer-supplied content or flags"

#[tokio::test]
async fn every_channel_refuses_an_invalid_request_an_inspector_and_a_repository_that_is_not_open() {
    let f = Fixture::over(TempRepo::with_commit().await).await;
    let requests = valid_requests(&f.id);
    assert_eq!(requests.len(), 14);
    for (channel, request) in requests {
        // An unknown field, as the contract's strict objects refuse it.
        let mut unknown = request.clone();
        unknown["unexpected"] = json!(true);
        refused(f.call(channel, unknown).await, ErrorCode::InvalidRequest, NOT_VALID);
        refused(f.call(channel, json!({})).await, ErrorCode::InvalidRequest, NOT_VALID);

        for kind in [
            InspectorKind::CommitDetails,
            InspectorKind::FileHistory,
            InspectorKind::Blame,
        ] {
            let caller = Caller {
                owner_id: 1,
                kind: WindowKind::Inspector(kind),
            };
            let Envelope::Failure { error, .. } = f.app.call_as(caller, channel, request.clone()).await else {
                panic!("{channel} answered an inspector window");
            };
            assert_eq!(
                (error.code, error.message.as_str()),
                (ErrorCode::Forbidden, "The request is not available in this window."),
            );
        }
    }
    // A patch is named by a source or a token, never by its content, a path or Git options.
    for (channel, extra) in [
        (REPOSITORY_PREVIEW_PATCH, json!({ "content": "diff --git a/a b/a" })),
        (REPOSITORY_PREVIEW_PATCH, json!({ "path": "/tmp/a.patch" })),
        (REPOSITORY_APPLY_PATCH, json!({ "flags": ["--unsafe-paths"] })),
    ] {
        let (_, mut request) = valid_requests(&f.id)
            .into_iter()
            .find(|(name, _)| *name == channel)
            .unwrap();
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        refused(f.call(channel, request).await, ErrorCode::InvalidRequest, NOT_VALID);
    }

    // Only a repository this window has open can be addressed. Releasing a preview names nothing
    // that could be refused, and the save dialog opens before the repository is looked up.
    let foreign = format!("repo-{}", "7".repeat(64));
    f.app.shell.set_clipboard("not read");
    for (channel, request) in valid_requests(&foreign) {
        match channel {
            REPOSITORY_RELEASE_PATCH => assert_eq!(f.call(channel, request).await, Ok(Value::Null)),
            REPOSITORY_SAVE_PATCH => {
                let cancelled = f.value(channel, request.clone()).await;
                assert_eq!(cancelled["status"], "cancelled");
                f.app.shell.reply_save(Some(f.repository.sibling("foreign.patch")));
                let error = f.call(channel, request).await.expect_err("a refusal");
                assert_eq!(error.code, ErrorCode::RepositoryNotOpen);
            }
            _ => {
                let error = f.call(channel, request).await.expect_err("a refusal");
                assert_eq!(error.code, ErrorCode::RepositoryNotOpen, "{channel}");
            }
        }
    }
    assert!(f.app.shell.open_dialogs().is_empty());
    assert!(!f.repository.sibling("foreign.patch").exists());
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
}

// The titles and the displayed commands are the original's (`repository-service.ts`,
// `startMergeRebase`, `startHistoryOperation`, `startInteractiveRebase`, `startRecovery`,
// `applyPatch`). Each request names a state that is not the repository's, so each operation is
// accepted and then ends refused: the refused sample of the five operation channels.

#[tokio::test]
async fn operations_carry_the_kind_title_and_command_of_the_original_and_end_refused() {
    use OperationKind::*;
    const STALE_BRANCH: &str = "The branch changed before the merge or rebase could start. Review it again.";
    let f = Fixture::over(TempRepo::with_commit().await).await;
    let snapshot = "a".repeat(64);
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let merge = |kind: &str, source: &str| {
        let action = json!({ "kind": kind, "sourceFullName": source, "snapshot": snapshot, "autostash": false });
        json!({ "id": f.id, "action": action })
    };
    let reset = json!({ "id": f.id, "action": {
        "kind": "reset", "targetCommitId": commit, "mode": "hard", "snapshot": snapshot, "confirmDiscard": true,
    } });
    let pick = json!({ "id": f.id, "action": {
        "kind": "cherry-pick", "commitId": commit, "snapshot": snapshot, "commitChanges": true,
        "appendOrigin": false, "autostash": false,
    } });
    let revert = json!({ "id": f.id, "action": {
        "kind": "revert", "commitId": commit, "snapshot": snapshot, "commitChanges": true, "autostash": false,
    } });
    let row = json!({ "commitId": commit, "action": "pick", "subject": "Subject", "body": "" });
    let rebase = |onto: Value| {
        json!({
            "id": f.id, "ontoCommitId": onto, "snapshot": snapshot, "actions": [row],
            "autosquash": false, "autostash": false,
        })
    };
    let recover = json!({ "id": f.id, "snapshot": snapshot, "action": "abort-checkout" });
    let apply = json!({ "id": f.id, "token": TOKEN });

    let on_a_branch = vec![
        (
            REPOSITORY_START_MERGE_REBASE,
            merge("merge", "refs/heads/feature/one"),
            (Merge, "Merge 'feature/one'", "git merge"),
            Some(STALE_BRANCH),
        ),
        (
            REPOSITORY_START_MERGE_REBASE,
            merge("merge", "refs/remotes/origin/main"),
            (Merge, "Merge 'origin/main'", "git merge"),
            Some(STALE_BRANCH),
        ),
        (
            REPOSITORY_START_MERGE_REBASE,
            merge("rebase", "refs/tags/v1"),
            (Rebase, "Rebase 'main' on 'v1'", "git rebase"),
            Some(STALE_BRANCH),
        ),
        (
            REPOSITORY_START_HISTORY_OPERATION,
            reset.clone(),
            (Reset, "Reset 'main' (hard)", "git reset"),
            None,
        ),
        (
            REPOSITORY_START_HISTORY_OPERATION,
            pick,
            (CherryPick, "Cherry-pick '0123456'", "git cherry-pick"),
            None,
        ),
        (
            REPOSITORY_START_HISTORY_OPERATION,
            revert,
            (Revert, "Revert '0123456'", "git revert"),
            None,
        ),
        (
            REPOSITORY_START_INTERACTIVE_REBASE,
            rebase(json!(commit)),
            (Rebase, "Interactive rebase to 0123456", "git rebase --interactive"),
            None,
        ),
        (
            REPOSITORY_START_INTERACTIVE_REBASE,
            rebase(Value::Null),
            (Rebase, "Interactive rebase from root", "git rebase --interactive"),
            None,
        ),
        (
            REPOSITORY_RECOVER,
            recover,
            (Recovery, "Recover repository", "Git recovery: abort-checkout"),
            Some("The recovery state changed. Review it again before continuing."),
        ),
        (
            REPOSITORY_APPLY_PATCH,
            apply,
            (Patch, "Apply Patch", "git apply --3way --whitespace=nowarn"),
            Some("The patch preview expired. Select the patch again."),
        ),
    ];
    let detached = vec![
        (
            REPOSITORY_START_MERGE_REBASE,
            merge("rebase", "refs/heads/main"),
            (Rebase, "Rebase 'current branch' on 'main'", "git rebase"),
            Some(STALE_BRANCH),
        ),
        (
            REPOSITORY_START_HISTORY_OPERATION,
            reset,
            (Reset, "Reset 'HEAD' (hard)", "git reset"),
            None,
        ),
    ];
    for (phase, cases) in [on_a_branch, detached].into_iter().enumerate() {
        if phase == 1 {
            f.git(&["checkout", "--quiet", "--detach"]).await;
            // A title names `HEAD` as the tab bar last read it, as in the original.
            f.value(REPOSITORY_LIST_OPEN, Value::Null).await;
        }
        for (channel, request, (kind, title, command), message) in cases {
            let accepted: RepositoryOperation = f.app.call(1, channel, request).await.expect("an accepted operation");
            assert_eq!(
                (accepted.kind, accepted.title.as_str(), accepted.command.as_str()),
                (kind, title, command)
            );
            let ended = f.app.finished(1, &accepted.id).await;
            assert_eq!(ended.status, OperationStatus::Failed, "{title}: {}", ended.message);
            if let Some(message) = message {
                assert_eq!(ended.message, message, "{title}");
            }
        }
    }
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
}

/// The request is accepted before the repository is read again, so its title can only be corrected.
#[tokio::test]
async fn a_title_names_the_branch_that_is_checked_out_now() {
    let f = Fixture::over(TempRepo::with_commit().await).await;
    let base = f.repository.head().await;
    f.git(&["branch", "other"]).await;
    f.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let request = json!({ "id": f.id, "kind": "reset", "targetCommitId": base, "mode": "soft" });
    let preview = f.value(REPOSITORY_GET_HISTORY_OPERATION_PREVIEW, request).await;
    let action = json!({
        "kind": "reset", "targetCommitId": base, "mode": "soft", "snapshot": preview["snapshot"],
        "confirmDiscard": false,
    });
    f.git(&["checkout", "--quiet", "main"]).await;
    let reset = f
        .operation(
            REPOSITORY_START_HISTORY_OPERATION,
            json!({ "id": f.id, "action": action }),
        )
        .await;
    assert_eq!(reset.title, "Reset 'main' (soft)");

    f.git(&["checkout", "--quiet", "topic"]).await;
    let action = json!({
        "kind": "rebase", "sourceFullName": "refs/heads/other", "snapshot": "a".repeat(64), "autostash": false,
    });
    let rebase = f
        .operation(REPOSITORY_START_MERGE_REBASE, json!({ "id": f.id, "action": action }))
        .await;
    assert_eq!(rebase.title, "Rebase 'topic' on 'other'");
}

#[tokio::test]
async fn a_preview_says_why_a_merge_or_a_rebase_cannot_be_predicted() {
    let f = Fixture::over(TempRepo::with_commit().await).await;
    for kind in ["merge", "rebase"] {
        let request = json!({ "id": f.id, "kind": kind, "sourceFullName": "refs/heads/gone" });
        refused(
            f.call(REPOSITORY_GET_MERGE_REBASE_PREVIEW, request).await,
            ErrorCode::OperationFailed,
            "That source branch is no longer in the refreshed reference list.",
        );
    }
    f.git(&["branch", "topic"]).await;
    f.repository.write(".git/packed-refs", "not a list of references\n");
    let request = json!({ "id": f.id, "kind": "merge", "sourceFullName": "refs/heads/topic" });
    let error = f.call(REPOSITORY_GET_MERGE_REBASE_PREVIEW, request).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::OperationFailed);
    assert!(
        error.message.starts_with("Git could not prepare the merge or rebase."),
        "{}",
        error.message
    );
}
