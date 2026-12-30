//! `settings:get-git`, `settings:save-git` and `settings:open-issue`.

use std::sync::Arc;

use super::*;
use crate::backend::slices::e8::settings::GlobalConfiguration;
use crate::git::{GitRunner, GitRunnerOptions};
use crate::testing::{isolated_environment, temporary_directory};

async fn read(app: &TestBackend, id: Value) -> Value {
    call(app, SETTINGS_GET_GIT, json!({ "id": id }))
        .await
        .expect("the settings")
}

/// Configures the issue links of a repository through the channel, keeping its other settings.
pub(super) async fn save_issue_rule(app: &TestBackend, id: &str, rule: &Value) -> Value {
    let current = read(app, json!(id)).await;
    let request = json!({
        "id": id,
        "snapshot": current["snapshot"],
        "name": current["name"],
        "email": current["email"],
        "issueRule": rule,
    });
    call(app, SETTINGS_SAVE_GIT, request).await.expect("saved settings")
}

#[tokio::test]
async fn saves_the_settings_of_a_repository_and_opens_its_issues_in_the_browser() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let id = app.open_trusted(1, &repository).await.id;
    let open = json!({ "id": id, "number": "42" });
    refused(
        call(&app, SETTINGS_OPEN_ISSUE, open.clone()).await,
        ErrorCode::OperationFailed,
        "Configure repository issue links first.",
    );

    let rule = json!({ "prefix": "BUG-", "url": "https://example.test/issues/{id}" });
    let saved = save_issue_rule(&app, &id, &rule).await;
    assert_eq!((&saved["id"], &saved["issueRule"]), (&json!(id), &rule));
    assert_eq!(saved["name"], "Test Author");
    assert_eq!(read(&app, json!(id)).await["issueRule"], rule);
    assert_eq!(app.events(1, EVENT_SETTINGS_CHANGED), [Value::Null]);

    assert_eq!(
        call(&app, SETTINGS_OPEN_ISSUE, open).await.expect("an answer"),
        Value::Null
    );
    assert_eq!(app.shell.opened_urls(), ["https://example.test/issues/42"]);
}

#[tokio::test]
async fn saves_the_users_own_settings_without_a_repository() {
    let directory = temporary_directory("git-workbench-global-");
    let configuration = directory.path().join("gitconfig");
    std::fs::write(&configuration, "[user]\n\tname = Before\n").expect("a writable configuration");
    let mut environment = isolated_environment();
    environment.set("GIT_CONFIG_GLOBAL", configuration.clone().into_os_string());
    let runner = Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment.clone()),
        ..GitRunnerOptions::default()
    }));
    let app = TestBackend::builder().runner(runner).build();
    app.backend
        .extension::<GlobalConfiguration>()
        .replace_environment(environment);

    let current = read(&app, Value::Null).await;
    assert_eq!((&current["id"], &current["name"]), (&Value::Null, &json!("Before")));
    let request = json!({
        "id": null,
        "snapshot": current["snapshot"],
        "name": "After",
        "email": "after@example.test",
        "issueRule": null,
    });
    let saved = call(&app, SETTINGS_SAVE_GIT, request.clone())
        .await
        .expect("saved settings");
    assert_eq!(saved["name"], "After");
    let content = std::fs::read_to_string(&configuration).expect("the configuration");
    assert!(content.contains("after@example.test"), "{content}");
    // The dialog's token names the settings it was opened with.
    refused(
        call(&app, SETTINGS_SAVE_GIT, request).await,
        ErrorCode::StaleSnapshot,
        "Settings changed outside this dialog. Reload settings before saving.",
    );
    assert_eq!(app.events(1, EVENT_SETTINGS_CHANGED).len(), 1);
}

#[tokio::test]
async fn says_why_settings_could_not_be_read_or_saved() {
    let repository = TempRepo::with_commit().await;
    let git = FailingGit::new();
    let app = TestBackend::builder().runner(git.clone()).build();
    let id = app.open_trusted(1, &repository).await.id;
    let settings = read(&app, json!(id)).await;
    let signing = call(&app, REPOSITORY_GET_SIGNING_SETTINGS, json!({ "id": id })).await;
    let signing = signing.expect("the signing settings");
    let save = json!({
        "id": id,
        "snapshot": settings["snapshot"],
        "name": "Someone Else",
        "email": settings["email"],
        "issueRule": null,
    });
    let key = json!({ "id": id, "snapshot": signing["snapshot"], "key": "A".repeat(40) });

    let lock = repository.git_dir().join("config.lock");
    std::fs::write(&lock, "").expect("a lock");
    for (channel, request) in [
        (SETTINGS_SAVE_GIT, save.clone()),
        (REPOSITORY_SET_SIGNING_KEY, key.clone()),
    ] {
        refused(
            call(&app, channel, request).await,
            ErrorCode::OperationFailed,
            "Cannot lock configuration. Check permissions or another Git settings writer.",
        );
    }
    std::fs::remove_file(&lock).expect("the lock");

    for (error, code, message) in [
        (
            (|| GitError::Timeout) as fn() -> GitError,
            ErrorCode::OperationFailed,
            "Git took too long to respond.",
        ),
        (
            || GitError::Spawn,
            ErrorCode::GitUnavailable,
            "Git could not be started.",
        ),
    ] {
        git.fail("config", error);
        for (channel, request) in [
            (SETTINGS_GET_GIT, json!({ "id": id })),
            (SETTINGS_SAVE_GIT, save.clone()),
            (REPOSITORY_GET_SIGNING_SETTINGS, json!({ "id": id })),
            (REPOSITORY_SET_SIGNING_KEY, key.clone()),
        ] {
            refused(call(&app, channel, request).await, code, message);
        }
        git.fail("cat-file", error);
        let request = json!({ "id": id, "objectId": repository.head().await, "kind": "commit" });
        refused(call(&app, REPOSITORY_VERIFY_SIGNATURE, request).await, code, message);
    }
}
