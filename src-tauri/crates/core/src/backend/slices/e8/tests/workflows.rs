//! The accepted requests of the bisect and Lean Branching channels, and what may be read while an
//! operation runs.

use super::*;
use crate::dto::{OperationKind, OperationSource};
use crate::error::{Error, GitCommandError};
use crate::operations::OperationDescriptor;

#[tokio::test]
async fn starts_and_stops_a_bisect_as_operations() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &repository).await.id;
    let context = || async {
        call(&app, REPOSITORY_GET_BISECT, json!({ "id": id }))
            .await
            .expect("the bisect state")
    };
    for (action, active, message) in [
        ("start", true, "Bisect state updated."),
        ("reset", false, "Bisect stopped; original checkout restored."),
    ] {
        let request = json!({ "id": id, "action": action, "snapshot": context().await["snapshot"] });
        let ended = operation(&app, REPOSITORY_START_BISECT_OPERATION, request).await;
        succeeded(&ended);
        assert_eq!(
            (ended.kind, ended.title, ended.command, ended.message.as_str()),
            (
                OperationKind::Bisect,
                format!("Bisect: {action}"),
                format!("git bisect {action}"),
                message
            )
        );
        assert_eq!(context().await["active"], active);
    }
}

#[tokio::test]
async fn says_why_a_bisect_step_failed() {
    let repository = TempRepo::with_commit().await;
    let git = FailingGit::new();
    let app = TestBackend::builder().runner(git.clone()).build();
    let id = app.open_trusted(1, &repository).await.id;
    let context = call(&app, REPOSITORY_GET_BISECT, json!({ "id": id })).await;
    let request = json!({ "id": id, "action": "start", "snapshot": context.expect("the state")["snapshot"] });
    // Not the step itself, whose explanation is Git's own, but what is read before it.
    git.fail("for-each-ref", || {
        GitError::Command(Box::new(GitCommandError {
            args: Vec::new(),
            exit_code: Some(128),
            signal: None,
            stdout: Vec::new(),
            stderr: "fatal: unable to read /secret/path: Permission denied\n".to_owned(),
        }))
    });
    let failed = operation(&app, REPOSITORY_START_BISECT_OPERATION, request).await;
    assert_eq!(
        (failed.status, failed.message.as_str()),
        (
            OperationStatus::Failed,
            "Git could not complete the bisect step. Git may not read or write a file it needs. \
             Check the permissions of the repository."
        )
    );
}

#[tokio::test]
async fn starts_a_lean_branch_as_an_operation_and_refuses_a_stale_one() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &repository).await.id;
    let context = call(&app, REPOSITORY_GET_LEAN, json!({ "id": id, "base": "main" }))
        .await
        .expect("the Lean Branching state");
    let request = json!({
        "id": id,
        "kind": "start",
        "base": "main",
        "name": "topic",
        "snapshot": context["snapshot"],
    });
    let started = operation(&app, REPOSITORY_START_LEAN, request.clone()).await;
    succeeded(&started);
    assert_eq!(
        (started.kind, started.title.as_str()),
        (OperationKind::LeanBranching, "Lean Branching: start")
    );
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "topic");
    let stale = operation(&app, REPOSITORY_START_LEAN, request).await;
    assert_eq!(
        (stale.status, stale.message.as_str()),
        (
            OperationStatus::Failed,
            "The repository references changed after they were read. Refresh and try again."
        )
    );
}

#[tokio::test]
async fn reads_statistics_settings_and_signatures_while_an_operation_runs() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &repository).await.id;
    let descriptor = OperationDescriptor {
        owner_id: 1,
        repository_id: id.clone(),
        kind: OperationKind::Fetch,
        source: OperationSource::User,
        title: "Fetch".to_owned(),
        command: "git fetch".to_owned(),
    };
    let running = app
        .backend
        .start_operation(descriptor, |handle| async move {
            handle.cancel.cancelled().await;
            Err(Error::from(GitError::Cancelled))
        })
        .expect("a running operation");

    let statistics = call(&app, REPOSITORY_GET_STATISTICS, statistics_request(&id)).await;
    assert_eq!(statistics.expect("the statistics")["commits"][0]["subject"], "first");
    let settings = call(&app, SETTINGS_GET_GIT, json!({ "id": id })).await;
    let settings = settings.expect("the settings");
    assert_eq!(settings["name"], "Test Author");
    let request = json!({ "id": id, "objectId": repository.head().await, "kind": "commit" });
    let signature = call(&app, REPOSITORY_VERIFY_SIGNATURE, request).await;
    assert_eq!(signature.expect("a verification")["status"], "unsigned");

    // Writing still waits for the user to finish the operation.
    let save = json!({
        "id": id,
        "snapshot": settings["snapshot"],
        "name": "Someone Else",
        "email": settings["email"],
        "issueRule": null,
    });
    refused(
        call(&app, SETTINGS_SAVE_GIT, save).await,
        ErrorCode::OperationFailed,
        "An operation is already running for this repository.",
    );
    app.backend.cancel_operation(1, &running.id);
    app.finished(1, &running.id).await;
}
