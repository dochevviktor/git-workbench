//! The channels of this slice, called through the router as a window calls them. Remotes are
//! bare repositories in the fixture's temporary directory; nothing here contacts a host.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::backend::testing::TestBackend;
use crate::backend::MutationTrust;
use crate::dto::{
    FailureReason, OperationKind, OperationSource, OperationStatus, RepositoryOperation, RepositorySummary,
};
use crate::error::{BackendError, ErrorCode, GitCommandError, GitError};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::git_args;
use crate::ipc::{channels, Caller, Envelope, InspectorKind, WindowKind};
use crate::repositories::network::fixtures::{DelayedRunner, Fixture};
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;
use crate::repositories::push_preview::RepositoryPushPreview;
use crate::repositories::recovery::{preview_local_changes, read_recovery, RecoveryContext, RepositoryRecoveryState};
use crate::repositories::reference::{
    read_reference_context, ReferenceContextInput, ReferencePurpose, RepositoryReferenceContext,
};
use crate::repositories::remote::{RepositoryRemote, RepositoryRemoteActionResult};
use crate::testing::{test_runner, TempRepo};

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 fixture path")
}

/// A trusted repository in window 1 with a bare remote `origin` beside it.
struct Site {
    app: TestBackend,
    fixture: Fixture,
    id: String,
}

impl Site {
    async fn with(app: TestBackend, fixture: Fixture) -> Self {
        let summary = app.open_trusted(1, &fixture.local).await;
        Self {
            app,
            fixture,
            id: summary.id,
        }
    }

    /// `main` is pushed and tracks `origin/main`.
    async fn published() -> Self {
        Self::with(TestBackend::new(), Fixture::published().await).await
    }

    async fn git(&self, args: &[&str]) -> String {
        self.fixture.local.git(args).await
    }

    async fn start(&self, request: Value) -> Result<RepositoryOperation, BackendError> {
        self.app
            .call(
                1,
                channels::REPOSITORY_START_NETWORK_OPERATION,
                json!({ "id": self.id, "request": request }),
            )
            .await
    }

    /// Starts the operation and waits for its final record.
    async fn network(&self, request: Value) -> RepositoryOperation {
        let accepted = self.start(request).await.expect("the operation is accepted");
        assert_eq!(accepted.status, OperationStatus::Running);
        self.app.finished(1, &accepted.id).await
    }

    async fn remote_action(&self, action: Value) -> RepositoryRemoteActionResult {
        self.app
            .call(
                1,
                channels::REPOSITORY_APPLY_REMOTE_ACTION,
                json!({ "id": self.id, "action": action }),
            )
            .await
            .expect("the remote action is answered")
    }

    async fn remotes(&self) -> Vec<RepositoryRemote> {
        self.app
            .call(1, channels::REPOSITORY_LIST_REMOTES, json!({ "id": self.id }))
            .await
            .expect("the remotes are listed")
    }

    /// What `repository:get-reference-context` answers: the reference service, asked directly.
    async fn references(&self) -> RepositoryReferenceContext {
        let session = self.app.backend.worktree_session(1, &self.id).await.unwrap();
        let worktree = session.require_worktree().unwrap().to_path_buf();
        let input = ReferenceContextInput {
            repository_id: self.id.clone(),
            cwd: worktree.clone(),
            git_dir: session.git_dir().to_path_buf(),
            worktree_path: worktree,
            head: session.summary.head.clone(),
        };
        read_reference_context(self.app.backend.runner().as_ref(), &input, ReferencePurpose::Display)
            .await
            .unwrap()
    }

    /// The token of `repository:preview-local-changes`: the recovery service, asked directly.
    async fn changes_snapshot(&self) -> String {
        let session = self.app.backend.worktree_session(1, &self.id).await.unwrap();
        let context = RecoveryContext {
            id: &self.id,
            cwd: session.cwd(),
            git_dir: session.git_dir(),
            head: &session.summary.head,
        };
        preview_local_changes(self.app.backend.runner().as_ref(), context)
            .await
            .unwrap()
            .snapshot
    }

    /// What `repository:get-recovery` answers: the recovery service, asked directly.
    async fn recovery(&self) -> RepositoryRecoveryState {
        let session = self.app.backend.worktree_session(1, &self.id).await.unwrap();
        let context = RecoveryContext {
            id: &self.id,
            cwd: session.cwd(),
            git_dir: session.git_dir(),
            head: &session.summary.head,
        };
        read_recovery(self.app.backend.runner().as_ref(), context)
            .await
            .unwrap()
    }
}

fn push_main(set_upstream: bool) -> Value {
    json!({
        "kind": "push",
        "remote": "origin",
        "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
        "setUpstream": set_upstream,
        "force": "none",
        "tags": false,
    })
}

// ----- tests/unit/network-service.test.ts -----

#[tokio::test]
async fn pushes_a_branch_sets_its_upstream_and_reports_the_tracking_counts() {
    let site = Site::with(TestBackend::new(), Fixture::new().await).await;
    let pushed = site.network(push_main(true)).await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
    assert_eq!(pushed.kind, OperationKind::Push);
    assert_eq!(pushed.failure_reason, None);
    assert_eq!(
        pushed.command,
        "git push --progress --no-follow-tags --set-upstream -- origin refs/heads/main:refs/heads/main"
    );
    assert_eq!(
        site.fixture.remote_git(&["rev-parse", "refs/heads/main"]).await,
        site.git(&["rev-parse", "HEAD"]).await
    );
    assert_eq!(
        site.git(&["rev-parse", "--abbrev-ref", "main@{upstream}"]).await,
        "origin/main"
    );

    let references = site.references().await;
    let main = &references.branches[0];
    assert_eq!(main.upstream.as_deref(), Some("origin/main"));
    assert_eq!((main.ahead, main.behind), (Some(0), Some(0)));

    site.fixture.local.write("file.txt", "two\n");
    site.git(&["commit", "--quiet", "--all", "-m", "second"]).await;
    let ahead = site.references().await;
    let main = &ahead.branches[0];
    assert_eq!((main.ahead, main.behind, main.upstream_gone), (Some(1), Some(0), false));
}

/// The list of branches the window shows ends at 10,000.
#[tokio::test]
async fn pushes_a_branch_beyond_the_ones_that_are_listed() {
    let site = Site::published().await;
    let head = site.git(&["rev-parse", "HEAD"]).await;
    let created: String = (0..=10_000)
        .map(|number| format!("create refs/heads/branch-{number:05} {head}\n"))
        .chain([format!("create refs/heads/zebra {head}\n")])
        .collect();
    let local = &site.fixture.local;
    local
        .runner
        .run(
            &git_args!["update-ref", "--stdin"],
            RunOptions::new(&local.path).stdin(created),
        )
        .await
        .unwrap();
    let push = |full_name: &str| {
        let mut request = push_main(false);
        request["targets"] = json!([{ "fullName": full_name, "remoteBranch": "pushed" }]);
        request
    };
    assert!(!site
        .references()
        .await
        .branches
        .iter()
        .any(|branch| branch.name == "zebra"));
    let pushed = site.network(push("refs/heads/zebra")).await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
    assert_eq!(site.fixture.remote_git(&["rev-parse", "refs/heads/pushed"]).await, head);

    for name in ["refs/heads/missing", "refs/heads/main~0"] {
        let refused = site.network(push(name)).await;
        assert_eq!(refused.status, OperationStatus::Failed, "{refused:?}");
        assert_eq!(refused.message, "The selected local branch no longer exists.");
    }
}

#[tokio::test]
async fn a_push_that_could_not_save_its_upstream_is_still_a_push() {
    let site = Site::with(TestBackend::new(), Fixture::new().await).await;
    // Another Git process is changing the configuration, or was stopped while it did.
    let lock = site.fixture.local.git_dir().join("config.lock");
    std::fs::write(&lock, "").unwrap();
    let pushed = site.network(push_main(true)).await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
    assert_eq!(
        pushed.message,
        "Pushed. Git could not save the upstream branch. Choose Set Upstream in the menu of the branch to try again."
    );
    assert_eq!(
        site.fixture.remote_git(&["rev-parse", "refs/heads/main"]).await,
        site.fixture.local.head().await
    );
}

/// The list ends at 10,000, but the branch that is checked out is always part of it.
#[tokio::test]
async fn pulls_and_fast_forwards_a_checked_out_branch_beyond_the_ones_that_are_listed() {
    let site = Site::published().await;
    let local = &site.fixture.local;
    site.git(&["checkout", "--quiet", "-b", "zebra"]).await;
    site.git(&["push", "--quiet", "-u", "origin", "zebra"]).await;
    let head = local.head().await;
    let created: String = (0..=10_000)
        .map(|number| format!("create refs/heads/branch-{number:05} {head}\n"))
        .collect();
    let options = RunOptions::new(&local.path).stdin(created);
    local
        .runner
        .run(&git_args!["update-ref", "--stdin"], options)
        .await
        .unwrap();
    let peer = site.fixture.peer("peer").await;
    local.git_in(&peer, &["checkout", "--quiet", "zebra"]).await;

    let listed = site.references().await;
    assert!(listed.truncated);
    assert_eq!(listed.branches.len(), 10_000);
    assert!(listed
        .branches
        .iter()
        .any(|branch| branch.is_head && branch.name == "zebra"));

    site.fixture.peer_commit(&peer, "one.txt", "one\n", "one").await;
    let pulled = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
    assert_eq!(local.read("one.txt"), "one\n");

    site.fixture.peer_commit(&peer, "two.txt", "two\n", "two").await;
    let snapshot = site.references().await.snapshot;
    let forwarded = site
        .network(json!({ "kind": "fast-forward", "fullName": "refs/heads/zebra", "snapshot": snapshot }))
        .await;
    assert_eq!(forwarded.status, OperationStatus::Succeeded, "{forwarded:?}");
    assert_eq!(local.read("two.txt"), "two\n");
}

#[tokio::test]
async fn pushes_from_a_bare_repository() {
    let app = TestBackend::new();
    let bare = TempRepo::init_bare().await;
    let source = TempRepo::with_commit().await;
    source
        .git(&["push", "--quiet", text(&bare.path), "main:refs/heads/main"])
        .await;
    let backup = bare.sibling("backup.git");
    bare.git_in(bare.root.path(), &["init", "--quiet", "--bare", text(&backup)])
        .await;
    bare.git(&["remote", "add", "origin", text(&backup)]).await;
    let opened = app.open_trusted(1, &bare).await;
    assert!(opened.bare);
    let accepted: RepositoryOperation = app
        .call(
            1,
            channels::REPOSITORY_START_NETWORK_OPERATION,
            json!({ "id": opened.id, "request": push_main(false) }),
        )
        .await
        .unwrap();
    let pushed = app.finished(1, &accepted.id).await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
    assert_eq!(
        bare.git_in(&backup, &["rev-parse", "refs/heads/main"]).await,
        source.head().await
    );
}

#[tokio::test]
async fn refuses_a_second_network_operation_while_one_is_running_for_the_same_repository() {
    // A slow fetch keeps the first operation running while the second request arrives.
    let slow = DelayedRunner {
        inner: test_runner(),
        matches: |args| args.first().is_some_and(|argument| argument == "fetch"),
        delay: Duration::from_millis(300),
    };
    let app = TestBackend::builder().runner(Arc::new(slow)).build();
    let site = Site::with(app, Fixture::published().await).await;
    let fetch = json!({ "kind": "fetch", "remote": "origin", "prune": false, "tags": false });

    let first = site.start(fetch.clone()).await.unwrap();
    assert_eq!(first.status, OperationStatus::Running);
    let refused = site.start(fetch).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::OperationFailed);
    assert_eq!(refused.message, "An operation is already running for this repository.");
    site.app.finished(1, &first.id).await;
    assert_eq!(site.app.backend.list_operations(1).len(), 1);
}

#[tokio::test]
async fn refuses_an_existing_local_command_transport_before_running_network_work() {
    let site = Site::published().await;
    site.git(&["config", "remote.danger.url", "ext::sh -c echo-danger"])
        .await;
    let refused = site
        .network(json!({ "kind": "fetch", "remote": "danger", "prune": false, "tags": false }))
        .await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(refused.failure_reason, Some(FailureReason::Other));
    assert!(refused.message.contains("will not run"), "{}", refused.message);

    // A password or an address that is none is not a transport, and has another remedy.
    for (url, expected) in [
        (
            "https://user:secret@example.invalid/repo.git",
            "The URL of 'danger' contains a password, a token or other sign-in details. Remove them from the URL in Remotes; a Git credential helper or an SSH agent can supply them.",
        ),
        (
            "https://exa mple.invalid/repo.git",
            "The URL of 'danger' is not an address Git can use. Correct it in Remotes first.",
        ),
    ] {
        site.git(&["config", "remote.danger.url", url]).await;
        let refused = site
            .network(json!({ "kind": "fetch", "remote": "danger", "prune": false, "tags": false }))
            .await;
        assert_eq!(refused.status, OperationStatus::Failed);
        assert_eq!(refused.message, expected);
        assert_eq!(refused.output, "");
    }
}

/// The push goes to `pushurl`, or where `pushInsteadOf` sends it, not to the URL of a fetch.
#[tokio::test]
async fn checks_the_address_a_push_goes_to() {
    let delete = json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "main" });
    for by_rewriting in [false, true] {
        let site = Site::published().await;
        let ran = site.fixture.local.sibling("ran");
        let command = format!("ext::touch {}", text(&ran));
        if by_rewriting {
            let key = format!("url.{command}.pushInsteadOf");
            site.git(&["config", &key, text(&site.fixture.remote)]).await;
        } else {
            site.git(&["config", "remote.origin.pushurl", &command]).await;
        }
        site.git(&["config", "protocol.ext.allow", "always"]).await;
        for request in [push_main(false), delete.clone()] {
            let refused = site.network(request).await;
            assert_eq!(refused.status, OperationStatus::Failed);
            assert!(refused.message.contains("will not run"), "{}", refused.message);
        }
        assert!(!ran.exists());
        // The address of a fetch is another one, and is fine.
        let fetched = site
            .network(json!({ "kind": "fetch", "remote": "origin", "prune": false, "tags": false }))
            .await;
        assert_eq!(fetched.status, OperationStatus::Succeeded, "{fetched:?}");
    }
}

#[tokio::test]
async fn runs_an_automatic_fetch_after_a_remote_opt_out_is_re_enabled() {
    let app = TestBackend::builder().background_fetch_interval_ms(25).build();
    let site = Site::with(app, Fixture::new().await).await;
    assert_eq!(site.network(push_main(true)).await.status, OperationStatus::Succeeded);
    let other = site.fixture.peer("background-fetch-source").await;
    site.fixture
        .peer_commit(&other, "background.txt", "background\n", "background commit")
        .await;

    let disabled = site
        .remote_action(json!({ "kind": "set-automatic-fetch", "name": "origin", "enabled": false }))
        .await;
    assert!(disabled.is_applied(), "{disabled:?}");
    assert_eq!(disabled.remotes().len(), 1);
    assert_eq!(disabled.remotes()[0].name, "origin");
    assert!(!disabled.remotes()[0].fetch_automatically);
    // Opting out cancels any automatic fetch in flight. Observe the run after re-enabling rather
    // than the cancellation of the old one.
    let prior: HashSet<String> = site
        .app
        .backend
        .list_operations(1)
        .into_iter()
        .map(|operation| operation.id)
        .collect();
    let enabled = site
        .remote_action(json!({ "kind": "set-automatic-fetch", "name": "origin", "enabled": true }))
        .await;
    assert!(enabled.is_applied(), "{enabled:?}");
    assert_eq!(enabled.message(), "Enabled automatic fetching for 'origin'.");
    assert!(enabled.remotes()[0].fetch_automatically);

    let background = site
        .app
        .eventually(|| {
            site.app.backend.list_operations(1).into_iter().find(|operation| {
                operation.source == OperationSource::Background
                    && operation.status != OperationStatus::Running
                    && !prior.contains(&operation.id)
            })
        })
        .await
        .expect("an automatic fetch ran");
    assert_eq!(background.kind, OperationKind::Fetch);
    assert_eq!(background.status, OperationStatus::Succeeded, "{background:?}");
    assert_eq!(
        site.git(&["rev-parse", "refs/remotes/origin/main"]).await,
        site.fixture.local.git_in(&other, &["rev-parse", "main"]).await
    );
}

// ----- tests/unit/catalogue-foundation.test.ts -----

#[tokio::test]
async fn tests_a_local_remote_and_clones_into_a_new_tab_without_changing_source_refs() {
    let source = TempRepo::init().await;
    source.commit_file("café.txt", "fixture\n", "Baseline").await;
    let before = source.git(&["show-ref"]).await;
    let root = source.root.path().to_path_buf();
    let app = TestBackend::new();

    let check: RepositoryOperation = app
        .call(
            1,
            channels::REPOSITORY_TEST_CONNECTION,
            json!({ "kind": "url", "url": text(&source.path) }),
        )
        .await
        .unwrap();
    assert_eq!(check.kind, OperationKind::Connection);
    assert_eq!(check.title, "Test Connection");
    let check = app.finished(1, &check.id).await;
    assert_eq!(check.status, OperationStatus::Succeeded, "{check:?}");
    assert_eq!(check.message, "Connection succeeded.");

    let request = json!({ "url": text(&source.path), "parentPath": text(&root), "name": "copied repo" });
    let accepted: RepositoryOperation = app.call(1, channels::REPOSITORY_CLONE, request.clone()).await.unwrap();
    assert_eq!(accepted.kind, OperationKind::Clone);
    assert_eq!(accepted.title, "Clone 'copied repo'");
    let copy = root.join("copied repo");
    assert_eq!(
        accepted.command,
        format!(
            "git -c protocol.ext.allow=never clone --progress -- {} {}",
            text(&source.path),
            text(&copy)
        )
    );
    let cloned = app.finished(1, &accepted.id).await;
    assert_eq!(cloned.status, OperationStatus::Succeeded, "{cloned:?}");
    assert_eq!(cloned.message, "Cloned and opened the repository.");
    let result = cloned.result.expect("the clone names the repository it opened");
    assert_eq!(result.kind, "clone");
    assert_eq!(result.value["path"], text(&copy));
    assert_eq!(result.value["trusted"], true);
    assert_eq!(std::fs::read_to_string(copy.join("café.txt")).unwrap(), "fixture\n");
    assert_eq!(source.git_in(&copy, &["status", "--porcelain"]).await, "");
    assert_eq!(
        source
            .git_in(&copy, &["rev-parse", "--abbrev-ref", "@{upstream}"])
            .await,
        "origin/main"
    );
    assert_eq!(source.git(&["show-ref"]).await, before);
    let open: Vec<RepositorySummary> = app.call(1, channels::REPOSITORY_LIST_OPEN, Value::Null).await.unwrap();
    assert!(open.iter().any(|repository| repository.path == text(&copy)));

    // An existing destination is never cloned into, and nothing of it is touched.
    let again: RepositoryOperation = app.call(1, channels::REPOSITORY_CLONE, request).await.unwrap();
    let refused = app.finished(1, &again.id).await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(
        refused.message,
        "The destination already exists. Choose a new folder name."
    );
    assert_eq!(std::fs::read_to_string(copy.join("café.txt")).unwrap(), "fixture\n");

    let escaping = app
        .call::<RepositoryOperation>(
            1,
            channels::REPOSITORY_CLONE,
            json!({ "url": text(&source.path), "parentPath": text(&root), "name": "../escape" }),
        )
        .await
        .unwrap_err();
    assert_eq!(escaping.code, ErrorCode::InvalidRequest);
    assert!(!root.parent().unwrap().join("escape").exists());
}

/// Why a clone can be trusted at once: nothing that runs a program comes with it.
#[tokio::test]
async fn a_clone_takes_over_no_configuration_hook_or_submodule_of_its_source() {
    let source = TempRepo::with_commit().await;
    let root = source.root.path().to_path_buf();
    let ran = root.join("ran");
    let run = format!("touch {}", text(&ran));
    source.write(".gitattributes", "*.txt filter=danger\n");
    source.write(
        ".gitmodules",
        format!(
            "[submodule \"child\"]\n\tpath = child\n\turl = {}\n",
            text(&source.path)
        ),
    );
    source.git(&["add", "--all"]).await;
    let head = source.head().await;
    source
        .git(&["update-index", "--add", "--cacheinfo", &format!("160000,{head},child")])
        .await;
    source.git(&["commit", "--quiet", "-m", "hostile"]).await;
    for key in ["filter.danger.smudge", "core.fsmonitor", "core.sshCommand", "alias.st"] {
        source.git(&["config", key, &run]).await;
    }
    source.git(&["config", "core.hooksPath", "hooks"]).await;
    for folder in ["hooks", ".git/hooks"] {
        let hook = source.write(&format!("{folder}/post-checkout"), format!("#!/bin/sh\n{run}\n"));
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        #[cfg(not(unix))]
        let _ = hook;
    }
    // The commands that prepare the source run its programs; what counts is the clone.
    let _ = std::fs::remove_file(&ran);

    let app = TestBackend::new();
    let accepted: RepositoryOperation = app
        .call(
            1,
            channels::REPOSITORY_CLONE,
            json!({ "url": text(&source.path), "parentPath": text(&root), "name": "copy" }),
        )
        .await
        .unwrap();
    let cloned = app.finished(1, &accepted.id).await;
    assert_eq!(cloned.status, OperationStatus::Succeeded, "{cloned:?}");
    let copy = root.join("copy");
    let configured = std::fs::read_to_string(copy.join(".git/config")).unwrap();
    let sections: Vec<&str> = configured.lines().filter(|line| line.starts_with('[')).collect();
    assert_eq!(
        sections,
        ["[core]", "[remote \"origin\"]", "[branch \"main\"]"],
        "{configured}"
    );
    assert!(
        !configured.contains("touch") && !configured.contains("hooksPath"),
        "{configured}"
    );
    assert!(!copy.join(".git/hooks/post-checkout").exists());
    assert!(!copy.join("child/.git").exists());
    assert!(!ran.exists());
}

/// Clones and then fails, as Git does when only the checkout went wrong. Git keeps the clone then.
struct FailedCheckout {
    inner: Arc<dyn GitRun>,
    /// A file somebody else puts into the folder meanwhile.
    foreign: Option<&'static str>,
}

#[async_trait::async_trait]
impl GitRun for FailedCheckout {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> crate::Result<CommandResult> {
        let result = self.inner.run(args, options).await;
        if !args.iter().any(|argument| argument == "clone") {
            return result;
        }
        result?;
        if let Some(name) = self.foreign {
            std::fs::write(Path::new(args.last().unwrap()).join(name), "mine\n").unwrap();
        }
        Err(GitError::Command(Box::new(GitCommandError {
            args: args.to_vec(),
            exit_code: Some(128),
            signal: None,
            stdout: Vec::new(),
            stderr: "warning: Clone succeeded, but checkout failed.\n".to_owned(),
        }))
        .into())
    }

    async fn version(&self) -> crate::Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn a_clone_that_fails_leaves_no_folder_behind_and_can_be_tried_again() {
    let source = TempRepo::with_commit().await;
    let root = source.root.path().to_path_buf();
    let copy = root.join("copy");
    let clone = |url: &str| json!({ "url": url, "parentPath": text(&root), "name": "copy" });

    let app = TestBackend::new();
    let nowhere = root.join("nowhere");
    let failed: RepositoryOperation = app
        .call(1, channels::REPOSITORY_CLONE, clone(text(&nowhere)))
        .await
        .unwrap();
    let failed = app.finished(1, &failed.id).await;
    assert_eq!(failed.status, OperationStatus::Failed, "{failed:?}");
    assert!(!copy.exists());

    let half = TestBackend::builder()
        .runner(Arc::new(FailedCheckout {
            inner: test_runner(),
            foreign: None,
        }))
        .build();
    let failed: RepositoryOperation = half
        .call(1, channels::REPOSITORY_CLONE, clone(text(&source.path)))
        .await
        .unwrap();
    let failed = half.finished(1, &failed.id).await;
    assert_eq!(failed.status, OperationStatus::Failed, "{failed:?}");
    assert!(
        failed.message.ends_with("The unfinished folder was removed."),
        "{}",
        failed.message
    );
    assert!(!copy.exists());

    let cloned: RepositoryOperation = app
        .call(1, channels::REPOSITORY_CLONE, clone(text(&source.path)))
        .await
        .unwrap();
    let cloned = app.finished(1, &cloned.id).await;
    assert_eq!(cloned.status, OperationStatus::Succeeded, "{cloned:?}");
}

#[tokio::test]
async fn a_clone_that_fails_keeps_a_folder_with_a_file_of_somebody_else() {
    let source = TempRepo::with_commit().await;
    let root = source.root.path().to_path_buf();
    let app = TestBackend::builder()
        .runner(Arc::new(FailedCheckout {
            inner: test_runner(),
            foreign: Some("notes.txt"),
        }))
        .build();
    let failed: RepositoryOperation = app
        .call(
            1,
            channels::REPOSITORY_CLONE,
            json!({ "url": text(&source.path), "parentPath": text(&root), "name": "copy" }),
        )
        .await
        .unwrap();
    let failed = app.finished(1, &failed.id).await;
    assert_eq!(failed.status, OperationStatus::Failed, "{failed:?}");
    assert!(failed.message.contains("The new folder was kept"), "{}", failed.message);
    assert_eq!(std::fs::read_to_string(root.join("copy/notes.txt")).unwrap(), "mine\n");
}

#[tokio::test]
async fn a_cancelled_clone_leaves_no_folder_behind() {
    let source = TempRepo::with_commit().await;
    let root = source.root.path().to_path_buf();
    // The clone waits, so that it is cancelled before it is complete.
    let slow = DelayedRunner {
        inner: test_runner(),
        matches: |args| args.iter().any(|argument| argument == "clone"),
        delay: Duration::from_millis(300),
    };
    let app = TestBackend::builder().runner(Arc::new(slow)).build();
    let accepted: RepositoryOperation = app
        .call(
            1,
            channels::REPOSITORY_CLONE,
            json!({ "url": text(&source.path), "parentPath": text(&root), "name": "copy" }),
        )
        .await
        .unwrap();
    app.eventually(|| root.join("copy").exists().then_some(())).await;
    let _: Value = app
        .call(
            1,
            channels::REPOSITORY_CANCEL_OPERATION,
            json!({ "operationId": accepted.id }),
        )
        .await
        .unwrap();
    let cancelled = app.finished(1, &accepted.id).await;
    assert_eq!(cancelled.status, OperationStatus::Cancelled, "{cancelled:?}");
    assert_eq!(cancelled.message, "The clone was cancelled.");
    assert!(!root.join("copy").exists());
}

// ----- tests/unit/p05-network.test.ts -----

#[tokio::test]
async fn reports_a_pruned_upstream_as_gone_and_a_pull_of_it_as_not_found() {
    let site = Site::published().await;
    site.git(&["branch", "orphaned"]).await;
    site.git(&["push", "--quiet", "-u", "origin", "orphaned"]).await;
    site.git(&["push", "--quiet", "origin", "--delete", "orphaned"]).await;
    let fetched = site
        .network(json!({ "kind": "fetch", "remote": "origin", "prune": true, "tags": false }))
        .await;
    assert_eq!(fetched.status, OperationStatus::Succeeded, "{fetched:?}");
    let references = site.references().await;
    let orphaned = references
        .branches
        .iter()
        .find(|branch| branch.name == "orphaned")
        .unwrap();
    assert!(orphaned.upstream_gone);

    let pull = site
        .network(json!({
            "kind": "pull",
            "remote": "origin",
            "branch": "orphaned",
            "into": "refs/heads/main",
            "expectedHead": references.head.commit,
            "snapshot": references.snapshot,
            "prune": true,
        }))
        .await;
    assert_eq!(pull.status, OperationStatus::Failed, "{pull:?}");
    assert_eq!(pull.failure_reason, Some(FailureReason::NotFound));
    assert!(pull.message.contains("tracking"), "{}", pull.message);
}

/// The first half of "cancels a real askpass process and classifies expired credentials and
/// missing upstreams actionably": the prompt a user-started Git command opened ends with it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancels_a_real_askpass_process() {
    use std::os::unix::fs::PermissionsExt;

    let repository = TempRepo::with_commit().await;
    let helper = repository.sibling("askpass");
    let marker = repository.sibling("askpass.pid");
    // A stand-in for a native prompt: it records its process and waits to be answered.
    std::fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s' \"$$\" > \"$GW_ASKPASS_PID\"\nexec sleep 600\n",
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let runner = test_runner();
    let options = RunOptions::new(&repository.path)
        .stdin("protocol=https\nhost=fixture.invalid\n\n")
        .authentication(crate::git::AuthPolicy::Prompt)
        .cancel(Some(cancel.clone()))
        .env("GIT_ASKPASS", helper.as_os_str())
        .env("GW_ASKPASS_PID", marker.as_os_str());
    let run = tokio::spawn(async move {
        runner
            .run(&git_args!["-c", "credential.helper=", "credential", "fill"], options)
            .await
    });
    let mut pid = String::new();
    for _ in 0..1_000 {
        pid = std::fs::read_to_string(&marker).unwrap_or_default();
        if !pid.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!pid.is_empty(), "the prompt did not start");
    cancel.cancel();
    let error = run.await.unwrap().expect_err("a cancelled command fails");
    assert!(error.is_cancelled(), "{error}");
    let process = Path::new("/proc").join(&pid);
    for _ in 0..1_000 {
        if !process.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!process.exists(), "the prompt outlived its Git command");
}

// ----- tests/unit/ipc-routing.test.ts and the inspector half of tests/unit/p05-network.test.ts -----

#[tokio::test]
async fn authorizes_push_reviews_only_in_main_windows_and_pushes_what_was_reviewed() {
    let site = Site::published().await;
    let remote_tip = site.git(&["rev-parse", "HEAD"]).await;
    site.fixture.local.commit_file("file.txt", "two\n", "local").await;
    let request = json!({
        "id": site.id,
        "remote": "origin",
        "tags": false,
        "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
    });
    let preview: RepositoryPushPreview = site
        .app
        .call(1, channels::REPOSITORY_PREVIEW_PUSH, request.clone())
        .await
        .unwrap();
    assert_eq!(preview.remote, "origin");
    assert_eq!(preview.targets[0].full_name, "refs/heads/main");
    assert_eq!(preview.targets[0].remote_id.as_deref(), Some(remote_tip.as_str()));

    for kind in [
        InspectorKind::CommitDetails,
        InspectorKind::Blame,
        InspectorKind::FileHistory,
    ] {
        let inspector = Caller {
            owner_id: 71,
            kind: WindowKind::Inspector(kind),
        };
        let refused = site
            .app
            .call_as(inspector, channels::REPOSITORY_PREVIEW_PUSH, request.clone())
            .await;
        match refused {
            Envelope::Failure { error, .. } => assert_eq!(error.code, ErrorCode::Forbidden),
            Envelope::Success { .. } => panic!("{kind:?} reviewed a push"),
        }
    }
    let empty = site
        .app
        .call::<Value>(
            1,
            channels::REPOSITORY_PREVIEW_PUSH,
            json!({ "id": site.id, "remote": "origin", "tags": false, "targets": [] }),
        )
        .await
        .unwrap_err();
    assert_eq!(empty.code, ErrorCode::InvalidRequest);

    // The confirmed push is the reviewed one: its lease names the reviewed remote tip.
    let force = |token: &str| {
        json!({
            "kind": "push",
            "remote": "origin",
            "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
            "setUpstream": false,
            "force": "with-lease",
            "tags": false,
            "previewToken": token,
        })
    };
    let pushed = site.network(force(&preview.token)).await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
    assert!(
        pushed
            .command
            .contains(&format!("--force-with-lease=refs/heads/main:{remote_tip}")),
        "{}",
        pushed.command
    );
    assert_eq!(
        site.fixture.remote_git(&["rev-parse", "refs/heads/main"]).await,
        site.git(&["rev-parse", "HEAD"]).await
    );
    // A review is spent by its push.
    let again = site.network(force(&preview.token)).await;
    assert_eq!(again.status, OperationStatus::Failed);
    assert_eq!(again.message, "Review the force push before confirming it.");
}

#[tokio::test]
async fn deletes_a_remote_branch_only_at_the_commit_the_last_fetch_brought() {
    let site = Site::published().await;
    site.git(&["push", "--quiet", "origin", "main:topic"]).await;
    let seen = site.git(&["rev-parse", "refs/remotes/origin/topic"]).await;
    let remote = &site.fixture;
    let pushed = remote
        .remote_git(&[
            "-c",
            "user.name=Colleague",
            "-c",
            "user.email=colleague@example.test",
            "commit-tree",
            "-p",
            "topic",
            "-m",
            "elsewhere",
            "topic^{tree}",
        ])
        .await;
    remote.remote_git(&["update-ref", "refs/heads/topic", &pushed]).await;
    let request = json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "topic" });

    let refused = site.network(request.clone()).await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(refused.failure_reason, Some(FailureReason::Lease));
    assert_eq!(
        refused.message,
        "The branch on the remote was changed or deleted since the last fetch, so nothing was deleted there. Fetch with pruning and review it first."
    );
    assert!(refused
        .command
        .contains(&format!("--force-with-lease=refs/heads/topic:{seen}")));
    assert_eq!(remote.remote_git(&["rev-parse", "topic"]).await, pushed);

    site.git(&["fetch", "--quiet", "origin"]).await;
    let deleted = site.network(request.clone()).await;
    assert_eq!(deleted.status, OperationStatus::Succeeded, "{}", deleted.message);
    assert!(
        deleted.output.contains(&format!("The branch was at {pushed}.")),
        "{}",
        deleted.output
    );
    assert_eq!(remote.remote_git(&["branch", "--list", "topic"]).await, "");

    // Its remote-tracking branch went with it, so there is nothing to compare a deletion with.
    let unknown = site.network(request).await;
    assert_eq!(unknown.failure_reason, Some(FailureReason::NotFound));
    assert_eq!(
        unknown.message,
        "The remote branch is not known in this repository, so its commits cannot be reviewed. Fetch first."
    );
}

#[tokio::test]
async fn says_that_a_branch_name_is_not_one_git_accepts() {
    let site = Site::published().await;
    let head = site.git(&["rev-parse", "HEAD"]).await;
    let mut push = push_main(false);
    push["targets"][0]["remoteBranch"] = json!("bad..name");
    for (request, expected) in [
        (
            json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "bad..name" }),
            "Git does not accept 'bad..name' as a branch name.",
        ),
        (
            json!({
                "kind": "pull",
                "remote": "origin",
                "branch": "bad..name",
                "into": "refs/heads/main",
                "expectedHead": head,
                "prune": false,
            }),
            "Git does not accept 'bad..name' as a branch name.",
        ),
        (push, "Enter a valid destination branch name before pushing."),
    ] {
        let refused = site.network(request).await;
        assert_eq!(refused.status, OperationStatus::Failed, "{refused:?}");
        assert_eq!(refused.message, expected);
    }
}

#[tokio::test]
async fn forgets_a_push_review_when_its_tab_closes() {
    let site = Site::published().await;
    let preview: RepositoryPushPreview = site
        .app
        .call(
            1,
            channels::REPOSITORY_PREVIEW_PUSH,
            json!({
                "id": site.id,
                "remote": "origin",
                "tags": false,
                "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
            }),
        )
        .await
        .unwrap();
    site.app
        .call::<Value>(1, channels::REPOSITORY_CLOSE, json!({ "id": site.id }))
        .await
        .unwrap();
    let reopened = site.app.open(1, &site.fixture.local).await;
    assert_eq!(reopened.id, site.id);
    let pushed = site
        .network(json!({
            "kind": "push",
            "remote": "origin",
            "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
            "setUpstream": false,
            "force": "with-lease",
            "tags": false,
            "previewToken": preview.token,
        }))
        .await;
    assert_eq!(pushed.status, OperationStatus::Failed);
    assert_eq!(pushed.message, "Review the force push before confirming it.");
}

/// Whether this is the first time a review asks where a push would go.
fn is_first_destination(args: &[String]) -> bool {
    static ASKED: AtomicBool = AtomicBool::new(false);
    args.iter().any(|argument| argument == "--push") && !ASKED.swap(true, Ordering::SeqCst)
}

#[tokio::test]
async fn a_push_review_of_a_closed_tab_does_not_take_that_of_the_reopened_one_along() {
    let slow = DelayedRunner {
        inner: test_runner(),
        matches: is_first_destination,
        delay: Duration::from_millis(1_500),
    };
    let app = TestBackend::builder().runner(Arc::new(slow)).build();
    let site = Site::with(app, Fixture::published().await).await;
    site.fixture.local.commit_file("file.txt", "two\n", "local").await;
    let request = json!({
        "id": site.id,
        "remote": "origin",
        "tags": false,
        "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
    });
    let review = || {
        site.app
            .call::<RepositoryPushPreview>(1, channels::REPOSITORY_PREVIEW_PUSH, request.clone())
    };
    let (late, current) = tokio::join!(review(), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        site.app
            .call::<Value>(1, channels::REPOSITORY_CLOSE, json!({ "id": site.id }))
            .await
            .unwrap();
        site.app.open(1, &site.fixture.local).await;
        review().await.unwrap()
    });
    assert_eq!(late.unwrap_err().code, ErrorCode::RepositoryNotOpen);
    let pushed = site
        .network(json!({
            "kind": "push",
            "remote": "origin",
            "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
            "setUpstream": false,
            "force": "with-lease",
            "tags": false,
            "previewToken": current.token,
        }))
        .await;
    assert_eq!(pushed.status, OperationStatus::Succeeded, "{pushed:?}");
}

// ----- tests/unit/review-regressions.test.ts -----

#[tokio::test]
async fn rejects_a_pull_queued_behind_checkout_instead_of_changing_the_newly_checked_out_branch() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    site.git(&["branch", "topic"]).await;
    site.git(&["push", "--quiet", "--set-upstream", "origin", "topic"])
        .await;
    std::fs::write(peer.join("peer.txt"), "peer\n").unwrap();
    let local = &site.fixture.local;
    local.git_in(&peer, &["add", "--all"]).await;
    local.git_in(&peer, &["commit", "--quiet", "-m", "peer"]).await;
    local.git_in(&peer, &["push", "--quiet", "origin", "main:topic"]).await;
    let before = site.git(&["rev-parse", "refs/heads/topic"]).await;

    // A checkout holds the repository's queue while the pull is requested.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let checkout = tokio::spawn({
        let backend = Arc::clone(&site.app.backend);
        let key = backend.cached_session(1, &site.id).unwrap().summary.common_dir;
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        let (runner, path) = (local.runner.clone(), local.path.clone());
        async move {
            backend
                .with_repository_mutation(&key, MutationTrust::Required, || async {
                    entered.notify_one();
                    release.notified().await;
                    runner
                        .run(&git_args!["checkout", "--quiet", "topic"], RunOptions::new(&path))
                        .await
                        .map(|_| ())
                })
                .await
        }
    });
    entered.notified().await;
    let accepted = site.start(json!({ "kind": "pull", "prune": false })).await.unwrap();
    release.notify_one();
    checkout.await.unwrap().unwrap();

    let ended = site.app.finished(1, &accepted.id).await;
    assert_eq!(ended.status, OperationStatus::Failed, "{ended:?}");
    assert!(
        ended.message.contains("destination branch changed"),
        "{}",
        ended.message
    );
    assert_eq!(site.git(&["rev-parse", "refs/heads/topic"]).await, before);
}

#[tokio::test]
async fn checks_out_an_explicitly_selected_inactive_pull_destination_and_preserves_local_changes() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    site.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let topic = site.git(&["rev-parse", "HEAD"]).await;
    site.fixture.local.write("file.txt", "work carried to destination\n");
    site.fixture
        .peer_commit(&peer, "remote.txt", "remote update\n", "remote")
        .await;
    let context = site.references().await;
    let pulled = site
        .network(json!({
            "kind": "pull",
            "remote": "origin",
            "branch": "main",
            "into": "refs/heads/main",
            "expectedHead": topic,
            "snapshot": context.snapshot,
            "rebase": false,
            "autostash": true,
            "changesSnapshot": site.changes_snapshot().await,
            "prune": false,
        }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
    assert_eq!(site.git(&["branch", "--show-current"]).await, "main");
    assert_eq!(
        site.git(&["rev-parse", "HEAD"]).await,
        site.fixture.local.git_in(&peer, &["rev-parse", "HEAD"]).await
    );
    assert_eq!(site.git(&["rev-parse", "refs/heads/topic"]).await, topic);
    assert_eq!(site.fixture.local.read("file.txt"), "work carried to destination\n");
}

#[tokio::test]
async fn fast_forwards_an_inactive_branch_without_touching_the_current_worktree() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    site.git(&["checkout", "--quiet", "-b", "topic"]).await;
    site.fixture.local.write("file.txt", "unsaved current work\n");
    site.fixture
        .peer_commit(&peer, "remote.txt", "remote\n", "remote")
        .await;
    let context = site.references().await;
    let moved = site
        .network(json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": context.snapshot }))
        .await;
    assert_eq!(moved.status, OperationStatus::Succeeded, "{moved:?}");
    assert_eq!(moved.kind, OperationKind::FastForward);
    assert_eq!(moved.title, "Fast-Forward 'main'");
    assert_eq!(moved.message, "Fast-forwarded 'main' to 'origin/main'.");
    assert_eq!(site.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(site.fixture.local.read("file.txt"), "unsaved current work\n");
    assert_eq!(
        site.git(&["rev-parse", "refs/heads/main"]).await,
        site.fixture.local.git_in(&peer, &["rev-parse", "HEAD"]).await
    );
}

#[tokio::test]
async fn a_fast_forward_that_would_replace_local_files_says_so_and_changes_nothing() {
    for (incoming, local_name) in [("file.txt", "file.txt"), ("new.txt", "new.txt")] {
        let site = Site::published().await;
        let peer = site.fixture.peer("peer").await;
        site.fixture.peer_commit(&peer, incoming, "remote\n", "remote").await;
        site.fixture.local.write(local_name, "mine\n");
        let before = site.fixture.local.head().await;
        let context = site.references().await;
        let refused = site
            .network(json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": context.snapshot }))
            .await;
        assert_eq!(refused.status, OperationStatus::Failed, "{refused:?}");
        assert_eq!(refused.failure_reason, Some(FailureReason::LocalChanges));
        assert_eq!(
            refused.message,
            "Local changes would be overwritten. Commit or stash them first."
        );
        assert!(refused.output.contains(incoming), "{}", refused.output);
        assert_eq!(site.fixture.local.head().await, before);
        assert_eq!(site.fixture.local.read(local_name), "mine\n");
    }
}

/// A site where the remote added `built`, which is ignored here and there all the same.
async fn with_an_ignored_file(diverged: bool) -> Site {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    if diverged {
        site.fixture.local.commit_file("local.txt", "local\n", "local").await;
    }
    site.fixture.peer_commit(&peer, "built", "remote\n", "remote").await;
    site.fixture.local.ignore("built");
    site.fixture.local.write("built", "mine\n");
    site
}

/// Git replaces an ignored file without a word when the commits it brings track one of that name.
#[tokio::test]
async fn an_ignored_file_that_the_remote_tracks_stops_a_pull_and_a_fast_forward_before_a_file_changes() {
    for (diverged, rebase) in [
        (false, None),
        (false, Some(false)),
        (false, Some(true)),
        (true, Some(false)),
        (true, Some(true)),
    ] {
        let site = with_an_ignored_file(diverged).await;
        let before = site.fixture.local.head().await;
        let mut request = json!({ "kind": "pull", "prune": false });
        if let Some(rebase) = rebase {
            request["rebase"] = json!(rebase);
        }
        let refused = site.network(request.clone()).await;
        assert_eq!(refused.status, OperationStatus::Failed, "{refused:?}");
        assert_eq!(refused.failure_reason, Some(FailureReason::LocalChanges));
        assert_eq!(
            refused.message,
            "Git ignores 'built' here, and the pull would overwrite it, so it was not started. Move or rename it \
             first, then try again."
        );
        assert_eq!(site.fixture.local.head().await, before);
        assert_eq!(site.fixture.local.read("built"), "mine\n");
        assert_eq!(site.recovery().await.pending_operation, None);

        // Out of the way, the same pull completes.
        std::fs::remove_file(site.fixture.local.path.join("built")).unwrap();
        let pulled = site.network(request).await;
        assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
        assert_eq!(site.fixture.local.read("built"), "remote\n");
    }

    let site = with_an_ignored_file(false).await;
    let before = site.fixture.local.head().await;
    let snapshot = site.references().await.snapshot;
    let refused = site
        .network(json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": snapshot }))
        .await;
    assert_eq!(refused.status, OperationStatus::Failed, "{refused:?}");
    assert_eq!(
        refused.message,
        "Git ignores 'built' here, and the fast-forward would overwrite it, so it was not started. Move or rename \
         it first, then try again."
    );
    assert_eq!(site.fixture.local.head().await, before);
    assert_eq!(site.fixture.local.read("built"), "mine\n");
}

/// The pull is carried out in steps, and each has to do what `git pull` does.
#[tokio::test]
async fn a_pull_ends_as_git_pull_does() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    let local = &site.fixture.local;
    let up_to_date = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(up_to_date.status, OperationStatus::Succeeded, "{up_to_date:?}");
    assert_eq!(up_to_date.message, "Already up to date.");

    site.fixture.peer_commit(&peer, "one.txt", "one\n", "one").await;
    let forwarded = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(forwarded.message, "Fast-forwarded to the upstream branch.");
    assert!(
        site.git(&["reflog", "-1", "--format=%gs"])
            .await
            .starts_with("pull --progress --ff-only"),
        "the reflog names the pull"
    );

    // A merge names the branch and where it came from.
    local.commit_file("local.txt", "local\n", "local").await;
    site.fixture.peer_commit(&peer, "two.txt", "two\n", "two").await;
    let diverged = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(
        diverged.failure_reason,
        Some(FailureReason::NotFastForward),
        "{diverged:?}"
    );
    assert_eq!(
        diverged.message,
        "The upstream branch has diverged, so a fast-forward pull is not possible. Choose Merge or Rebase, then \
         resolve any conflicts in Recovery."
    );
    let merged = site
        .network(json!({ "kind": "pull", "rebase": false, "prune": false }))
        .await;
    assert_eq!(merged.message, "Pulled remote changes.", "{merged:?}");
    assert!(merged.output.contains("two.txt"), "{merged:?}");
    assert_eq!(
        merged.command,
        "git fetch --progress --no-auto-gc --no-all && git merge --progress --no-autostash --ff \
         --no-overwrite-ignore FETCH_HEAD"
    );
    let subject = site.git(&["show", "-s", "--format=%s", "HEAD"]).await;
    assert_eq!(
        subject,
        format!(
            "Merge branch 'main' of {}",
            text(&site.fixture.remote).trim_end_matches(".git")
        )
    );

    // The remote dropped a commit that is still below the ones made here: it is not applied again.
    site.git(&["push", "--quiet"]).await;
    local.git_in(&peer, &["pull", "--quiet"]).await;
    let kept = local.git_in(&peer, &["rev-parse", "HEAD"]).await;
    site.fixture
        .peer_commit(&peer, "dropped.txt", "dropped\n", "dropped")
        .await;
    site.network(json!({ "kind": "pull", "prune": false })).await;
    local.commit_file("mine.txt", "mine\n", "mine").await;
    local.git_in(&peer, &["reset", "--quiet", "--hard", &kept]).await;
    local
        .git_in(&peer, &["commit", "--quiet", "--allow-empty", "-m", "instead"])
        .await;
    local.git_in(&peer, &["push", "--quiet", "--force"]).await;
    let rebased = site
        .network(json!({ "kind": "pull", "rebase": true, "prune": false }))
        .await;
    assert_eq!(rebased.message, "Pulled changes with rebase.", "{rebased:?}");
    assert_eq!(
        site.git(&["log", "-3", "--format=%s"])
            .await
            .lines()
            .take(2)
            .collect::<Vec<_>>(),
        ["mine", "instead"]
    );
    assert!(!local.path.join("dropped.txt").exists());
}

/// With `rebase.updateRefs`, Git moves the branches below the pulled one last. When it cannot, it
/// leaves a rebase that has nothing left to do and cannot be continued.
#[tokio::test]
async fn a_pull_with_rebase_ends_although_a_dependent_branch_is_locked() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    let local = &site.fixture.local;
    site.git(&["config", "rebase.updateRefs", "true"]).await;
    local.commit_file("one.txt", "one\n", "one").await;
    site.git(&["branch", "dependent"]).await;
    local.commit_file("two.txt", "two\n", "two").await;
    site.fixture
        .peer_commit(&peer, "theirs.txt", "theirs\n", "theirs")
        .await;
    std::fs::write(local.git_dir().join("refs/heads/dependent.lock"), "").unwrap();

    let pulled = site
        .network(json!({ "kind": "pull", "rebase": true, "prune": false }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
    let target = site.git(&["rev-parse", "HEAD~1"]).await;
    assert_eq!(
        pulled.message,
        format!(
            "Pulled changes with rebase. Git could not move 'dependent' (to {}) along. It still has its former \
             commits. Reset it once no other Git process uses the repository.",
            &target[..7]
        )
    );
    assert_eq!(
        site.git(&["log", "-3", "--format=%s"])
            .await
            .lines()
            .collect::<Vec<_>>(),
        ["two", "one", "theirs"]
    );
    assert!(!local.git_dir().join("rebase-merge").exists());
}

/// With `submodule.recurse`, `git pull` checks out the commits that the new files record.
#[tokio::test]
async fn a_pull_updates_submodules_when_the_repository_asks_for_it() {
    let site = Site::published().await;
    let local = &site.fixture.local;
    let child = TempRepo::with_commit().await;
    let first = child.head().await;
    let second = child.commit_file("second.txt", "second\n", "second").await;
    let file = ["-c", "protocol.file.allow=always"];
    site.git(&[&file[..], &["submodule", "--quiet", "add", text(&child.path), "module"]].concat())
        .await;
    site.git(&["commit", "--quiet", "-m", "add module"]).await;
    site.git(&["push", "--quiet"]).await;
    let peer = site.fixture.peer("peer").await;
    let gitlink = format!("160000,{first},module");
    local.git_in(&peer, &["update-index", "--cacheinfo", &gitlink]).await;
    local.git_in(&peer, &["commit", "--quiet", "-m", "older module"]).await;
    local.git_in(&peer, &["push", "--quiet"]).await;

    let module = local.path.join("module");
    for (recurses, checked_out) in [("false", &second), ("true", &first)] {
        site.git(&["config", "submodule.recurse", recurses]).await;
        let pulled = site.network(json!({ "kind": "pull", "prune": false })).await;
        assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
        assert_eq!(
            local.git_in(&module, &["rev-parse", "HEAD"]).await,
            *checked_out,
            "{recurses}"
        );
    }
}

#[tokio::test]
async fn a_pull_without_an_upstream_says_what_is_missing() {
    let site = Site::published().await;
    site.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let nothing = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(nothing.failure_reason, Some(FailureReason::NoUpstream), "{nothing:?}");
    site.git(&["push", "--quiet", "-u", "origin", "topic"]).await;
    site.git(&["push", "--quiet", "origin", "--delete", "topic"]).await;
    let gone = site.network(json!({ "kind": "pull", "prune": false })).await;
    assert_eq!(gone.failure_reason, Some(FailureReason::NotFound), "{gone:?}");
}

#[tokio::test]
async fn pulls_an_explicit_source_and_preserves_saved_local_edits() {
    for rebase in [false, true] {
        let site = Site::published().await;
        let peer = site.fixture.peer("peer").await;
        site.fixture
            .local
            .commit_file("local.txt", "local commit\n", "local")
            .await;
        site.fixture.local.write("file.txt", "local edits\n");
        site.fixture
            .peer_commit(&peer, "remote.txt", "remote commit\n", "remote")
            .await;
        let context = site.references().await;
        let pulled = site
            .network(json!({
                "kind": "pull",
                "remote": "origin",
                "branch": "main",
                "into": "refs/heads/main",
                "expectedHead": context.head.commit,
                "rebase": rebase,
                "autostash": true,
                "changesSnapshot": site.changes_snapshot().await,
                "prune": true,
            }))
            .await;
        assert_eq!(pulled.status, OperationStatus::Succeeded, "rebase={rebase}: {pulled:?}");
        assert_eq!(pulled.title, "Pull 'origin/main' into 'main'");
        assert_eq!(site.fixture.local.read("file.txt"), "local edits\n");
        assert_eq!(site.fixture.local.read("remote.txt"), "remote commit\n");
        assert_eq!(
            site.git(&["rev-list", "--count", "--merges", "HEAD"]).await,
            if rebase { "0" } else { "1" }
        );
    }
}

#[tokio::test]
async fn a_refused_pull_leaves_an_edit_git_was_told_to_ignore_alone() {
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    let local = &site.fixture.local;
    local.commit_file("local.txt", "local commit\n", "local").await;
    for name in ["file.txt", "local.txt"] {
        site.git(&["update-index", "--assume-unchanged", name]).await;
        local.write(name, "mine\n");
    }
    site.fixture
        .peer_commit(&peer, "file.txt", "remote commit\n", "remote")
        .await;
    let before = site.git(&["rev-parse", "HEAD"]).await;
    let pulled = site
        .network(json!({
            "kind": "pull",
            "remote": "origin",
            "branch": "main",
            "into": "refs/heads/main",
            "expectedHead": before,
            "rebase": false,
            "prune": false,
        }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Failed, "{pulled:?}");
    assert!(
        pulled
            .output
            .ends_with("Git is set to ignore changes to 'file.txt', 'local.txt'. The edits there were put back."),
        "{pulled:?}"
    );
    assert_eq!(site.git(&["rev-parse", "HEAD"]).await, before);
    assert_eq!(local.read("file.txt"), "mine\n");
    assert_eq!(local.read("local.txt"), "mine\n");
}

/// The pull of "aborts a conflicted pull (rebase=%s) and reapplies the pre-pull staged state"
/// (`staged`) and of "continues a resolved pull (rebase=%s) and then reapplies saved changes":
/// it stops in the conflict with the saved changes waiting in Recovery.
#[tokio::test]
async fn a_conflicted_pull_stops_in_recovery_with_the_saved_changes_kept() {
    const STOPPED: &str =
        "The pull stopped with conflicts. Resolve and stage the files, then continue or abort from Recovery.";
    for (rebase, staged) in [(false, true), (true, true), (false, false), (true, false)] {
        let site = Site::published().await;
        let peer = site.fixture.peer("peer").await;
        let local = &site.fixture.local;
        local.write("file.txt", "local commit\n");
        site.git(&["commit", "--quiet", "-am", "local"]).await;
        let before = site.git(&["rev-parse", "HEAD"]).await;
        local.write("saved.txt", "saved\n");
        if staged {
            site.git(&["add", "--", "saved.txt"]).await;
        }
        site.fixture
            .peer_commit(&peer, "file.txt", "remote commit\n", "remote")
            .await;
        let pulled = site
            .network(json!({
                "kind": "pull",
                "remote": "origin",
                "branch": "main",
                "into": "refs/heads/main",
                "expectedHead": before,
                "rebase": rebase,
                "autostash": true,
                "changesSnapshot": site.changes_snapshot().await,
                "prune": false,
            }))
            .await;
        assert_eq!(pulled.status, OperationStatus::Failed, "rebase={rebase}: {pulled:?}");
        assert_eq!(pulled.failure_reason, Some(FailureReason::Conflict));
        assert_eq!(
            pulled.message,
            format!("{STOPPED} Saved changes are available in Recovery.")
        );
        let recovery = site.recovery().await;
        assert_eq!(
            recovery.pending_operation,
            Some(if rebase {
                RepositoryCommitPendingOperation::Rebase
            } else {
                RepositoryCommitPendingOperation::Merge
            })
        );
        assert_eq!(recovery.copies.len(), 1);
        assert!(recovery.copies[0].pending);
        assert!(!local.path.join("saved.txt").exists());
    }

    // The same without anything to save.
    let site = Site::published().await;
    let peer = site.fixture.peer("peer").await;
    let before = site
        .fixture
        .local
        .commit_file("file.txt", "local commit\n", "local")
        .await;
    site.fixture
        .peer_commit(&peer, "file.txt", "remote commit\n", "remote")
        .await;
    let pulled = site
        .network(json!({
            "kind": "pull",
            "remote": "origin",
            "branch": "main",
            "into": "refs/heads/main",
            "expectedHead": before,
            "rebase": false,
            "prune": false,
        }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Failed, "{pulled:?}");
    assert_eq!(pulled.failure_reason, Some(FailureReason::Conflict));
    assert_eq!(pulled.message, STOPPED);
}

/// Nothing happened, so the changes are in the files again, staged as they were.
#[tokio::test]
async fn a_pull_from_a_remote_out_of_reach_gives_the_saved_changes_back() {
    let site = Site::published().await;
    let local = &site.fixture.local;
    let gone = local.sibling("gone");
    site.git(&["remote", "set-url", "origin", text(&gone)]).await;
    let before = site.git(&["rev-parse", "HEAD"]).await;
    local.write("saved.txt", "saved\n");
    site.git(&["add", "--", "saved.txt"]).await;
    local.write("new.txt", "new\n");
    let pulled = site
        .network(json!({
            "kind": "pull",
            "remote": "origin",
            "branch": "main",
            "into": "refs/heads/main",
            "expectedHead": before,
            "rebase": false,
            "autostash": true,
            "changesSnapshot": site.changes_snapshot().await,
            "prune": false,
        }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Failed, "{pulled:?}");
    assert!(!pulled.message.contains("Recovery"), "{}", pulled.message);
    assert!(pulled.output.contains("gone"), "{}", pulled.output);
    assert_eq!(site.git(&["rev-parse", "HEAD"]).await, before);
    assert_eq!(site.git(&["status", "--porcelain"]).await, "A  saved.txt\n?? new.txt");
    assert_eq!(site.git(&["stash", "list"]).await, "");
    let recovery = site.recovery().await;
    assert_eq!(recovery.pending_operation, None);
    assert!(!recovery.copies[0].pending);
}

#[tokio::test]
async fn refuses_fast_forward_when_the_target_is_checked_out_in_another_worktree() {
    let site = Site::published().await;
    site.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let linked = site.fixture.local.sibling("linked");
    site.git(&["worktree", "add", "--quiet", text(&linked), "main"]).await;
    let context = site.references().await;
    let before = site.git(&["rev-parse", "refs/heads/main"]).await;
    let refused = site
        .network(json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": context.snapshot }))
        .await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert!(refused.message.contains("another worktree"), "{}", refused.message);
    assert_eq!(site.git(&["rev-parse", "refs/heads/main"]).await, before);
}

// ----- One accepted and one refused request of the channels not covered above -----

#[tokio::test]
async fn lists_and_changes_remotes_with_their_automatic_fetch_preference() {
    let site = Site::published().await;
    let listed = site.remotes().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "origin");
    assert_eq!(listed[0].fetch_url, text(&site.fixture.remote));
    assert_eq!(listed[0].branch_count, 1);
    assert!(listed[0].fetch_automatically);

    let disabled = site
        .remote_action(json!({ "kind": "set-automatic-fetch", "name": "origin", "enabled": false }))
        .await;
    assert_eq!(disabled.message(), "Disabled automatic fetching for 'origin'.");
    // The opt-out follows the remote to its new name and is forgotten with it.
    let renamed = site
        .remote_action(json!({ "kind": "rename", "name": "origin", "newName": "upstream" }))
        .await;
    assert!(renamed.is_applied(), "{renamed:?}");
    assert_eq!(renamed.remotes()[0].name, "upstream");
    assert!(!renamed.remotes()[0].fetch_automatically);
    assert_eq!(site.remotes().await, renamed.remotes());
    let removed = site
        .remote_action(json!({ "kind": "remove", "name": "upstream" }))
        .await;
    assert!(removed.is_applied(), "{removed:?}");
    assert!(removed.remotes().is_empty());
    let added = site
        .remote_action(json!({ "kind": "add", "name": "upstream", "url": text(&site.fixture.remote) }))
        .await;
    assert!(added.is_applied(), "{added:?}");
    assert!(added.remotes()[0].fetch_automatically);
    assert_eq!(site.git(&["remote"]).await, "upstream");

    let missing = site
        .remote_action(json!({ "kind": "set-automatic-fetch", "name": "gone", "enabled": false }))
        .await;
    assert!(!missing.is_applied());
    assert_eq!(missing.message(), "This repository has no remote named 'gone'.");
    let unsafe_url = site
        .remote_action(json!({ "kind": "add", "name": "danger", "url": "ext::sh -c echo-danger" }))
        .await;
    assert!(!unsafe_url.is_applied());
    assert_eq!(site.git(&["remote"]).await, "upstream");

    let unknown = format!("repo-{}", "0".repeat(64));
    let not_open = site
        .app
        .call::<Vec<RepositoryRemote>>(1, channels::REPOSITORY_LIST_REMOTES, json!({ "id": unknown }))
        .await
        .unwrap_err();
    assert_eq!(not_open.code, ErrorCode::RepositoryNotOpen);
    let not_open = site
        .app
        .call::<RepositoryRemoteActionResult>(
            1,
            channels::REPOSITORY_APPLY_REMOTE_ACTION,
            json!({ "id": unknown, "action": { "kind": "remove", "name": "upstream" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(not_open.code, ErrorCode::RepositoryNotOpen);
    let invalid = site
        .app
        .call::<RepositoryRemoteActionResult>(
            1,
            channels::REPOSITORY_APPLY_REMOTE_ACTION,
            json!({ "id": site.id, "action": { "kind": "remove", "name": "-upstream" } }),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn tests_the_connection_of_a_configured_remote_and_refuses_what_is_not_one() {
    let site = Site::published().await;
    let accepted: RepositoryOperation = site
        .app
        .call(
            1,
            channels::REPOSITORY_TEST_CONNECTION,
            json!({ "kind": "remote", "id": site.id, "name": "origin" }),
        )
        .await
        .unwrap();
    assert_eq!(accepted.repository_id, site.id);
    assert_eq!(
        accepted.command,
        format!(
            "git -c protocol.ext.allow=never ls-remote --symref -- {}",
            text(&site.fixture.remote)
        )
    );
    let checked = site.app.finished(1, &accepted.id).await;
    assert_eq!(checked.status, OperationStatus::Succeeded, "{checked:?}");
    assert_eq!(checked.message, "Connection succeeded.");

    // The rules for a URL are those of a fetch. The scheme of the first runs a program of its name.
    for (url, expected) in [
        (
            "fixture://example.invalid/repo.git",
            "will not run the configured transport",
        ),
        ("https://user:secret@example.invalid/repo.git", "contains a password"),
    ] {
        site.git(&["config", "remote.danger.url", url]).await;
        let refused = site
            .app
            .call::<RepositoryOperation>(
                1,
                channels::REPOSITORY_TEST_CONNECTION,
                json!({ "kind": "remote", "id": site.id, "name": "danger" }),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest);
        assert!(refused.message.contains(expected), "{}", refused.message);
        assert!(!refused.message.contains("secret"), "{}", refused.message);
    }

    let missing = site
        .app
        .call::<RepositoryOperation>(
            1,
            channels::REPOSITORY_TEST_CONNECTION,
            json!({ "kind": "remote", "id": site.id, "name": "gone" }),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidRequest);
    assert_eq!(missing.message, "That remote no longer exists.");
    let relative = site
        .app
        .call::<RepositoryOperation>(
            1,
            channels::REPOSITORY_TEST_CONNECTION,
            json!({ "kind": "url", "url": "relative/repository" }),
        )
        .await
        .unwrap_err();
    assert_eq!(relative.code, ErrorCode::InvalidRequest);
    assert_eq!(
        relative.message,
        "Use an absolute local path or supported repository URL without embedded credentials."
    );
}
