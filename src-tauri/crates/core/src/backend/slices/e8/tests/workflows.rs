//! The accepted requests of the bisect and Lean Branching channels.

use super::*;
use crate::dto::OperationKind;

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
