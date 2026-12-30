//! The four submodule channels. Every source of a submodule is a repository beside the fixture's
//! own, addressed by its path.

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::dto::{FailureReason, OperationKind, RepositorySummary};
use crate::error::GitError;
use crate::git::{CommandResult, GitVersion, RunOptions};

const NOT_REGISTERED: &str = "That submodule is no longer registered.";

async fn submodules(f: &Fixture) -> Value {
    f.call(REPOSITORY_GET_SUBMODULES, f.session())
        .await
        .expect("the submodules")
}

/// A repository named `name` beside `beside`, with one committed file.
async fn sibling_repository(beside: &TempRepo, name: &str, file: &str, content: &str) -> PathBuf {
    let path = beside.sibling(name);
    std::fs::create_dir(&path).expect("a repository directory");
    for arguments in [
        &["init", "--quiet", "--initial-branch=main"][..],
        &["config", "user.name", "F23 Author"],
        &["config", "user.email", "f23@example.test"],
    ] {
        beside.git_in(&path, arguments).await;
    }
    std::fs::write(path.join(file), content).expect("a fixture file");
    beside.git_in(&path, &["add", "--", file]).await;
    beside.git_in(&path, &["commit", "--quiet", "-m", "baseline"]).await;
    path
}

// `tests/e2e/submodule.test.ts`: "F23 reads submodule state, shows revision cards, opens the
// child tab, and updates a missing child", as far as the backend takes part in it; then the
// removal of the child, which closes the child's tab.
#[tokio::test]
async fn reads_submodule_state_opens_the_child_tab_updates_a_missing_child_and_removes_it() {
    let source = TempRepo::with_commit().await;
    let parent = sibling_repository(&source, "parent", "parent.txt", "parent\n").await;
    let origin = source.path.to_string_lossy().into_owned();
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "--quiet",
        "--",
        &origin,
        "modules/demo",
    ];
    source.git_in(&parent, &add).await;
    source.git_in(&parent, &["commit", "--quiet", "-m", "add module"]).await;
    let app = TestBackend::builder()
        .runner(consenting_runner(source.root.path()))
        .build();
    let summary = app.open_path(1, &parent).await;
    let session = json!({ "id": summary.id });

    // The children are repositories of their own: nothing is read in them before the user trusts
    // the repository that contains them.
    let untrusted = app.call::<Value>(1, REPOSITORY_GET_SUBMODULES, session.clone()).await;
    assert_eq!(untrusted.expect_err("a refusal").code, ErrorCode::RepositoryUntrusted);
    app.trust(1, &summary.id).await;
    let f = Fixture {
        app,
        repository: source,
        id: summary.id.clone(),
    };

    let initial = submodules(&f).await;
    let listed = initial["submodules"].as_array().expect("the submodules");
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (&listed[0]["path"], &listed[0]["state"]),
        (&json!("modules/demo"), &json!("clean"))
    );
    let submodule_id = listed[0]["id"].as_str().expect("the submodule's id").to_owned();
    let child = parent.join("modules").join("demo");

    std::fs::write(child.join("file.txt"), "dirty from child\n").expect("an edit in the child");
    let dirty = submodules(&f).await;
    assert_eq!(dirty["submodules"][0]["state"], "dirty");
    assert_eq!(dirty["submodules"][0]["dirtyFileCount"], 1);

    let open = json!({ "id": f.id, "submoduleId": submodule_id });
    let opened: RepositorySummary = f
        .app
        .call(1, REPOSITORY_OPEN_SUBMODULE, open.clone())
        .await
        .expect("the child's tab");
    assert_eq!(opened.name, "parent: demo");
    assert_eq!(opened.worktree_path.as_deref().map(Path::new), Some(child.as_path()));
    let activated = f.app.events(1, EVENT_REPOSITORY_ACTIVATED);
    assert_eq!(activated, [serde_json::to_value(&opened).unwrap()]);
    assert_eq!(f.app.backend.list_open_cached(1).len(), 2);
    let unknown = json!({ "id": f.id, "submoduleId": format!("submodule-{}", "b".repeat(64)) });
    let answer = f.call(REPOSITORY_OPEN_SUBMODULE, unknown).await;
    refused(answer, ErrorCode::InvalidRequest, NOT_REGISTERED);

    f.repository
        .git_in(&parent, &["submodule", "deinit", "--force", "--", "modules/demo"])
        .await;
    std::fs::remove_dir_all(&child).expect("the child removed");
    let missing = submodules(&f).await;
    assert_eq!(missing["submodules"][0]["state"], "missing");
    refused(
        f.call(REPOSITORY_OPEN_SUBMODULE, open).await,
        ErrorCode::Unavailable,
        "The submodule 'modules/demo' is not initialized. Update it before opening the child repository.",
    );

    let update = json!({
        "id": f.id,
        "action": { "kind": "update", "submoduleId": submodule_id, "recursive": false },
        "snapshot": missing["snapshot"],
    });
    let accepted: RepositoryOperation = f
        .app
        .call(1, REPOSITORY_START_SUBMODULE_OPERATION, update.clone())
        .await
        .expect("an accepted operation");
    assert_eq!(
        (
            accepted.kind,
            accepted.status,
            accepted.title.as_str(),
            accepted.command.as_str()
        ),
        (
            OperationKind::Submodule,
            OperationStatus::Running,
            "Update submodule",
            "git submodule update"
        )
    );
    let updated = f.app.finished(1, &accepted.id).await;
    assert_eq!(applied(&updated)["kind"], "update");
    assert!(updated.command.starts_with("git "), "{}", updated.command);
    assert_eq!(std::fs::read_to_string(child.join("file.txt")).unwrap(), "one\n");

    // The layout the window reviewed is no longer the repository's.
    let stale = f.operation(REPOSITORY_START_SUBMODULE_OPERATION, update).await;
    assert_eq!(stale.status, OperationStatus::Failed);
    assert_eq!(
        stale.message,
        "The submodule layout changed after it was read. Refresh and try again."
    );

    // The child is still open as a tab. Removing the submodule closes it.
    assert_eq!(f.app.backend.list_open_cached(1).len(), 2);
    let remove = json!({
        "id": f.id,
        "action": { "kind": "remove", "submoduleId": submodule_id, "force": false },
        "snapshot": submodules(&f).await["snapshot"],
    });
    let removed = f.operation(REPOSITORY_START_SUBMODULE_OPERATION, remove).await;
    assert_eq!(applied(&removed)["kind"], "remove");
    assert_eq!(removed.title, "Remove submodule");
    let open_tabs = f.app.backend.list_open_cached(1);
    assert_eq!(open_tabs.len(), 1);
    assert_eq!(open_tabs[0].id, f.id);
    assert!(submodules(&f).await["submodules"].as_array().is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn reads_the_repository_once_for_each_request() {
    let source = TempRepo::with_commit().await;
    let parent = sibling_repository(&source, "parent", "parent.txt", "parent\n").await;
    let origin = source.path.to_string_lossy().into_owned();
    let allow = ["-c", "protocol.file.allow=always"];
    let add = ["submodule", "--quiet", "add", "--", origin.as_str(), "demo"];
    source.git_in(&parent, &[&allow[..], &add[..]].concat()).await;
    source.git_in(&parent, &["commit", "--quiet", "-m", "add module"]).await;
    let runner = super::references::Recording::over(consenting_runner(source.root.path()));
    let app = TestBackend::builder().runner(runner.clone()).build();
    let id = app.open_path(1, &parent).await.id;
    app.trust(1, &id).await;
    let f = Fixture {
        app,
        repository: source,
        id,
    };
    let context = submodules(&f).await;
    let submodule_id = context["submodules"][0]["id"].clone();
    let count = |calls: &[Vec<String>], wanted: &[&str]| calls.iter().filter(|call| call.as_slice() == wanted).count();
    let head = ["symbolic-ref", "--quiet", "HEAD"];

    runner.take();
    let compare = json!({ "id": f.id, "submoduleId": submodule_id, "area": "unstaged" });
    f.call(REPOSITORY_GET_SUBMODULE_COMPARISON, compare)
        .await
        .expect("the comparison");
    assert_eq!(count(&runner.take(), &head), 1);

    let definitions = |calls: &[Vec<String>]| {
        calls
            .iter()
            .filter(|call| call.iter().any(|arg| arg == ".gitmodules"))
            .count()
    };
    submodules(&f).await;
    let one_read = definitions(&runner.take());
    let remove = json!({
        "id": f.id,
        "action": { "kind": "remove", "submoduleId": submodule_id, "force": false },
        "snapshot": context["snapshot"],
    });
    applied(&f.operation(REPOSITORY_START_SUBMODULE_OPERATION, remove).await);
    // The layout before the removal, and the one the window shows after it.
    assert_eq!(definitions(&runner.take()), 2 * one_read);
}

// `p06-workflows.test.ts`: "selects a conflicted submodule gitlink without changing its dirty
// checkout", the two reads of the submodule list; and the comparison of the gitlink afterwards.
#[tokio::test]
async fn reads_a_conflicted_gitlink_and_its_resolution_without_changing_the_dirty_checkout() {
    let repository = base_repository().await;
    let child = sibling_repository(&repository, "child", "file.txt", "base\n").await;
    let base = repository.git_in(&child, &["rev-parse", "HEAD"]).await;
    repository.git_in(&child, &["checkout", "--quiet", "-b", "side"]).await;
    std::fs::write(child.join("file.txt"), "side\n").unwrap();
    repository.git_in(&child, &["commit", "--quiet", "-am", "Side"]).await;
    let theirs = repository.git_in(&child, &["rev-parse", "HEAD"]).await;
    repository.git_in(&child, &["checkout", "--quiet", "main"]).await;
    std::fs::write(child.join("file.txt"), "main\n").unwrap();
    repository.git_in(&child, &["commit", "--quiet", "-am", "Main"]).await;
    let ours = repository.git_in(&child, &["rev-parse", "HEAD"]).await;
    let origin = child.to_string_lossy().into_owned();
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &origin,
            "module",
        ])
        .await;
    let module = repository.path.join("module");
    repository.git_in(&module, &["checkout", "--quiet", &base]).await;
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Submodule base"]).await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.git_in(&module, &["checkout", "--quiet", &theirs]).await;
    repository.git(&["commit", "--quiet", "-am", "Submodule feature"]).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git_in(&module, &["checkout", "--quiet", &ours]).await;
    repository.git(&["commit", "--quiet", "-am", "Submodule main"]).await;
    assert!(repository.try_git(&["merge", "--no-edit", "feature"]).await.is_err());
    std::fs::write(module.join("file.txt"), "keep child work\n").unwrap();

    let f = Fixture::over(repository, TestBackend::new()).await;
    let conflicted = submodules(&f).await;
    assert_eq!(conflicted["submodules"][0]["state"], "conflicted");
    assert_eq!(conflicted["submodules"][0]["revisions"]["index"], Value::Null);
    let submodule_id = conflicted["submodules"][0]["id"].clone();

    // The resolution is the conflict slice's (`resolveConflict` with "theirs"): the gitlink is
    // staged with Git itself, which leaves the child's checkout alone as that slice does.
    let gitlink = format!("160000,{theirs},module");
    f.git(&["update-index", "--cacheinfo", &gitlink]).await;
    assert!(f
        .git(&["ls-files", "--stage", "module"])
        .await
        .contains(&format!("160000 {theirs} 0")));
    assert_eq!(f.repository.git_in(&module, &["rev-parse", "HEAD"]).await, ours);
    assert_eq!(
        std::fs::read_to_string(module.join("file.txt")).unwrap(),
        "keep child work\n"
    );
    let resolved = submodules(&f).await;
    let submodule = &resolved["submodules"][0];
    assert_eq!(
        (&submodule["state"], &submodule["workingChanged"]),
        (&json!("dirty"), &json!(true))
    );
    assert_eq!(submodule["revisions"]["index"], json!(theirs));
    assert_eq!(submodule["revisions"]["working"], json!(ours));

    // What the card of the changed gitlink shows: the index against the child's `HEAD`.
    let compare = json!({ "id": f.id, "submoduleId": submodule_id, "area": "unstaged" });
    let comparison = f
        .call(REPOSITORY_GET_SUBMODULE_COMPARISON, compare)
        .await
        .expect("the comparison");
    assert_eq!(
        (&comparison["before"], &comparison["after"]),
        (&json!(theirs), &json!(ours))
    );
    assert_eq!((&comparison["ahead"], &comparison["behind"]), (&json!(1), &json!(1)));
    let unknown = json!({ "id": f.id, "submoduleId": format!("submodule-{}", "b".repeat(64)), "area": "staged" });
    let answer = f.call(REPOSITORY_GET_SUBMODULE_COMPARISON, unknown).await;
    refused(answer, ErrorCode::InvalidRequest, NOT_REGISTERED);

    // The commit both sides start from is damaged, so Git cannot tell what is between them.
    let objects = f.repository.git_dir().join("modules/module/objects");
    std::fs::remove_file(objects.join(&base[..2]).join(&base[2..])).expect("the object of the base");
    let compare = json!({ "id": f.id, "submoduleId": submodule_id, "area": "unstaged" });
    let error = f
        .call(REPOSITORY_GET_SUBMODULE_COMPARISON, compare)
        .await
        .expect_err("a comparison without its base");
    assert_eq!(error.code, ErrorCode::OperationFailed);
    assert!(
        error
            .message
            .starts_with("Git could not compare the two commits of that submodule."),
        "{}",
        error.message
    );
}

/// Runs the addition or update of a submodule and then ends it as a stopped command.
struct Stopping {
    inner: Arc<dyn GitRun>,
    next: Mutex<Option<GitError>>,
}

#[async_trait]
impl GitRun for Stopping {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let result = self.inner.run(args, options).await;
        if args.iter().any(|arg| arg == "submodule") && args.iter().any(|arg| arg == "add" || arg == "update") {
            if let Some(error) = self.next.lock().unwrap().take() {
                return Err(error.into());
            }
        }
        result
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn a_stopped_submodule_action_says_that_part_of_it_may_remain() {
    let source = TempRepo::with_commit().await;
    let parent = sibling_repository(&source, "parent", "parent.txt", "parent\n").await;
    let origin = source.path.to_string_lossy().into_owned();
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        "--",
        &origin,
        "demo",
    ];
    source.git_in(&parent, &add).await;
    let runner = Arc::new(Stopping {
        inner: consenting_runner(source.root.path()),
        next: Mutex::default(),
    });
    let app = TestBackend::builder().runner(runner.clone()).build();
    let id = app.open_path(1, &parent).await.id;
    app.trust(1, &id).await;
    let f = Fixture {
        app,
        repository: source,
        id,
    };
    for (error, reason, how) in [
        (GitError::Cancelled, FailureReason::Cancelled, "was cancelled"),
        (
            GitError::Timeout,
            FailureReason::Timeout,
            "took too long and was stopped",
        ),
    ] {
        let context = submodules(&f).await;
        *runner.next.lock().unwrap() = Some(error);
        let action = json!({
            "kind": "update", "submoduleId": context["submodules"][0]["id"], "recursive": true
        });
        let ended = f
            .operation(
                REPOSITORY_START_SUBMODULE_OPERATION,
                json!({ "id": f.id, "action": action, "snapshot": context["snapshot"] }),
            )
            .await;
        assert_eq!(ended.failure_reason, Some(reason));
        assert_eq!(
            ended.message,
            format!("Updating the submodule {how}. Part of the work may remain. Update it again to finish it.")
        );

        // There is nothing to clone, so nothing is at the path.
        *runner.next.lock().unwrap() = Some(match reason {
            FailureReason::Cancelled => GitError::Cancelled,
            _ => GitError::Timeout,
        });
        let absent = f.repository.sibling("absent").to_string_lossy().into_owned();
        let action = json!({ "kind": "add", "path": "other", "url": absent, "recursive": false });
        let ended = f
            .operation(
                REPOSITORY_START_SUBMODULE_OPERATION,
                json!({ "id": f.id, "action": action, "snapshot": submodules(&f).await["snapshot"] }),
            )
            .await;
        assert_eq!(ended.failure_reason, Some(reason));
        assert_eq!(ended.message, format!("Adding the submodule {how}. Nothing was added."));
    }
}
