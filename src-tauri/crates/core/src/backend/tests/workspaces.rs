//! Workspace windows: their tabs, colours and preferences, and the productivity preferences.

use serde_json::{json, Value};

use super::support::{directory, failure, refused, text};
use crate::backend::testing::TestBackend;
use crate::backend::ProductivityPreferences;
use crate::dto::{OperationKind, OperationSource, OperationStatus};
use crate::error::ErrorCode;
use crate::ipc::channels;
use crate::operations::{OperationDescriptor, OperationOutcome};
use crate::stores::named_workspaces::{WorkspaceColor, WorkspaceEdit};
use crate::stores::tabs::RepositoryTabOrientation;
use crate::testing::TempRepo;

fn ids(repositories: &[crate::dto::RepositorySummary]) -> Vec<&str> {
    repositories.iter().map(|repository| repository.id.as_str()).collect()
}

#[tokio::test]
async fn isolates_tabs_active_selection_colors_and_list_visibility_between_workspace_windows_and_restores_them() {
    let (root, a_path) = directory("A");
    let b_path = root.path().join("B");
    std::fs::create_dir(&b_path).unwrap();
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let first = &app.backend;
    first.bind_workspace(1, "default").unwrap();
    let a = first.initialize(1, &text(&a_path), false).await.unwrap();
    let b = first.initialize(1, &text(&b_path), false).await.unwrap();
    let named = first
        .edit_workspace(
            1,
            WorkspaceEdit::Create {
                revision: 0,
                name: "Home".to_owned(),
            },
        )
        .await
        .unwrap();
    let home = named.entries[1].workspace.clone();
    first.bind_workspace(2, &home.id).unwrap();
    assert_eq!(first.list_open(2).await.unwrap(), Vec::new());
    first.open(2, &a.path, None).await.unwrap();
    first
        .set_tab_orientation(2, RepositoryTabOrientation::Vertical)
        .await
        .unwrap();
    first
        .edit_workspace(
            2,
            WorkspaceEdit::Color {
                revision: named.revision,
                repository_id: a.id.clone(),
                color: WorkspaceColor::Blue,
            },
        )
        .await
        .unwrap();
    first.select_tab(1, &b.id).await.unwrap();
    let default_preferences = first.tab_preferences(1).await.unwrap();
    assert!(!default_preferences.repository_list_visible);
    assert_eq!(default_preferences.active_repository_id.as_deref(), Some(b.id.as_str()));
    assert_eq!(
        first.tab_preferences(2).await.unwrap().active_repository_id.as_deref(),
        Some(a.id.as_str())
    );
    let workspaces = first.workspaces(1).await.unwrap();
    assert!(workspaces.entries[0].workspace.tab_colors.is_empty());
    assert_eq!(workspaces.active_id, "default");
    assert!(workspaces.entries.iter().all(|entry| entry.open));
    // Every main window is told about a workspace edit.
    assert_eq!(app.events(1, channels::EVENT_WORKSPACE_CHANGED).len(), 2);
    assert_eq!(
        app.events(2, channels::EVENT_WORKSPACE_CHANGED),
        [Value::Null, Value::Null]
    );

    first.close(2, &a.id).await.unwrap();
    assert_eq!(ids(&first.list_open(1).await.unwrap()), [a.id.as_str(), b.id.as_str()]);
    first.open(2, &a.path, None).await.unwrap();
    first.activate_workspace(&home.id).await.unwrap();
    first.dispose_window(2);
    let closed = failure(
        first.set_tab_orientation(2, RepositoryTabOrientation::Horizontal).await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(closed.message, "The workspace window closed.");
    failure(first.list_open(2).await, ErrorCode::RepositoryNotOpen);
    assert!(first.workspace_owner(&home.id).is_none());

    let restored_app = app.restart().await;
    let restored = &restored_app.backend;
    restored.bind_workspace(3, &home.id).unwrap();
    restored.bind_workspace(4, "default").unwrap();
    let known = restored.known_workspaces().await.unwrap();
    assert_eq!(known.last_active_id, home.id);
    assert_eq!(known.ids, ["default".to_owned(), home.id.clone()]);
    assert_eq!(ids(&restored.list_open(3).await.unwrap()), [a.id.as_str()]);
    assert_eq!(
        ids(&restored.list_open(4).await.unwrap()),
        [a.id.as_str(), b.id.as_str()]
    );
    assert!(restored.tab_preferences(3).await.unwrap().repository_list_visible);
    assert_eq!(
        restored.workspaces(3).await.unwrap().entries[1]
            .workspace
            .tab_colors
            .get(&a.id),
        Some(WorkspaceColor::Blue)
    );
}

#[tokio::test]
async fn migrates_the_original_workspace_unchanged_and_rejects_stale_edits_duplicate_names_and_open_removal() {
    let (_root, repo_path) = directory("repo");
    let app = TestBackend::new();
    app.backend.bind_workspace(1, "default").unwrap();
    let repo = app.backend.initialize(1, &text(&repo_path), false).await.unwrap();
    let guard = app.shutdown().await;
    std::fs::write(
        guard.path().join("repository-workspace.json"),
        json!({
            "version": 1,
            "tabOrientation": "vertical",
            "activeRepositoryId": repo.id,
            "tabs": [{ "id": repo.id, "path": repo.path }],
        })
        .to_string(),
    )
    .unwrap();
    let restored_app = TestBackend::builder().profile(guard.path()).build();
    let restored = &restored_app.backend;
    restored.bind_workspace(2, "default").unwrap();
    assert_eq!(restored.list_open(2).await.unwrap()[0].id, repo.id);
    assert!(restored.tab_preferences(2).await.unwrap().repository_list_visible);
    let create = |name: &str, revision: u64| WorkspaceEdit::Create {
        revision,
        name: name.to_owned(),
    };
    let named = restored.edit_workspace(2, create("Review", 0)).await.unwrap();
    let stale = failure(
        restored.edit_workspace(2, create("Stale", 0)).await,
        ErrorCode::OperationFailed,
    );
    assert!(stale.message.contains("changed"), "{}", stale.message);
    let duplicate = failure(
        restored.edit_workspace(2, create("review", named.revision)).await,
        ErrorCode::InvalidRequest,
    );
    assert!(duplicate.message.contains("name"), "{}", duplicate.message);
    let id = named.entries[1].workspace.id.clone();
    restored.bind_workspace(3, &id).unwrap();
    let remove = || WorkspaceEdit::Remove {
        revision: named.revision,
        id: id.clone(),
    };
    let open = failure(restored.edit_workspace(2, remove()).await, ErrorCode::OperationFailed);
    assert!(open.message.contains("Close"), "{}", open.message);
    restored.dispose_window(3);
    restored.edit_workspace(2, remove()).await.unwrap();
    assert!(repo_path.is_dir());
    assert_eq!(restored.list_open(2).await.unwrap()[0].id, repo.id);
}

#[tokio::test]
async fn a_window_keeps_one_workspace_and_a_tab_color_needs_an_open_idle_repository() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::new();
    let backend = &app.backend;
    backend.main_window_opened(1, "default").unwrap();
    let again = failure(backend.main_window_opened(1, "default"), ErrorCode::InvalidRequest);
    assert_eq!(again.message, "This window already owns a workspace.");
    let summary = app.open_trusted(1, &repository).await;
    let after_sessions = failure(backend.bind_workspace(1, "default"), ErrorCode::InvalidRequest);
    assert_eq!(after_sessions.message, "This window already owns a workspace.");

    let color = |repository_id: &str, revision: u64| WorkspaceEdit::Color {
        revision,
        repository_id: repository_id.to_owned(),
        color: WorkspaceColor::Blue,
    };
    let unknown = failure(
        backend
            .edit_workspace(1, color(&format!("repo-{}", "0".repeat(64)), 0))
            .await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(unknown.message, "That repository is not open in this window.");

    let (started, finish) = (
        std::sync::Arc::new(tokio::sync::Notify::new()),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    let (entered, release) = (started.clone(), finish.clone());
    let operation = backend
        .start_operation(
            OperationDescriptor {
                owner_id: 1,
                repository_id: summary.id.clone(),
                kind: OperationKind::Fetch,
                source: OperationSource::User,
                title: "Hold".to_owned(),
                command: String::new(),
            },
            move |_handle| async move {
                entered.notify_one();
                release.notified().await;
                Ok(OperationOutcome::succeeded("Done.", ""))
            },
        )
        .unwrap();
    started.notified().await;
    let busy = failure(
        backend.edit_workspace(1, color(&summary.id, 0)).await,
        ErrorCode::OperationFailed,
    );
    assert_eq!(busy.message, "An operation is already running for this repository.");
    assert!(backend.has_running_operation(1));
    finish.notify_one();
    assert_eq!(app.finished(1, &operation.id).await.status, OperationStatus::Succeeded);
    assert!(!backend.has_running_operation(1));
    let colored = backend.edit_workspace(1, color(&summary.id, 0)).await.unwrap();
    assert_eq!(
        colored.entries[0].workspace.tab_colors.get(&summary.id),
        Some(WorkspaceColor::Blue)
    );
}

#[tokio::test]
async fn saves_productivity_preferences_against_their_revision_and_keeps_them_across_a_restart() {
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    let settings: ProductivityPreferences = app
        .call(1, channels::SETTINGS_GET_PRODUCTIVITY, Value::Null)
        .await
        .unwrap();
    assert_eq!(settings, ProductivityPreferences::default());
    let request = json!({
        "version": 1,
        "revision": settings.revision,
        "fetchAllTags": false,
        "verboseGitOutput": true,
        "updateSubmodulesOnCheckout": true,
    });
    let next: ProductivityPreferences = app
        .call(1, channels::SETTINGS_SET_PRODUCTIVITY, request.clone())
        .await
        .unwrap();
    assert_eq!(
        next,
        ProductivityPreferences {
            version: 1,
            revision: 1,
            fetch_all_tags: false,
            verbose_git_output: true,
            update_submodules_on_checkout: true,
        }
    );
    // Every window is told, the one that saved included.
    assert_eq!(app.events(1, channels::EVENT_SETTINGS_CHANGED), [Value::Null]);
    assert_eq!(app.events(2, channels::EVENT_SETTINGS_CHANGED), [Value::Null]);
    let stale = refused(
        app.call::<Value>(1, channels::SETTINGS_SET_PRODUCTIVITY, request).await,
        ErrorCode::StaleSnapshot,
    );
    assert!(stale.message.contains("another window"));
    assert_eq!(app.events(1, channels::EVENT_SETTINGS_CHANGED).len(), 1);
    // The older shape, without the submodule preference, is still accepted.
    let older: ProductivityPreferences = app
        .call(
            1,
            channels::SETTINGS_SET_PRODUCTIVITY,
            json!({ "version": 1, "revision": 1, "fetchAllTags": true, "verboseGitOutput": true }),
        )
        .await
        .unwrap();
    assert!(!older.update_submodules_on_checkout);
    refused(
        app.call::<Value>(
            1,
            channels::SETTINGS_SET_PRODUCTIVITY,
            json!({ "version": 2, "revision": 2, "fetchAllTags": true, "verboseGitOutput": true }),
        )
        .await,
        ErrorCode::InvalidRequest,
    );

    let restarted = app.restart().await;
    assert_eq!(
        restarted.backend.productivity_preferences().read().await.unwrap(),
        older
    );
}
