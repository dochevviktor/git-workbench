//! Saved tabs that cannot be restored, settings that were set aside, and aliases.

use serde_json::Value;

use super::support::{directory, failure, text};
use crate::backend::testing::TestBackend;
use crate::error::ErrorCode;
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::stores::manager::{RepositoryManagerAction, RepositoryManagerLocation};
use crate::testing::test_runner;

fn names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

async fn status(cwd: &std::path::Path) -> String {
    test_runner()
        .run(&git_args!["status", "--porcelain=v2"], RunOptions::new(cwd))
        .await
        .unwrap()
        .text()
}

#[tokio::test]
async fn persists_logical_folders_aliases_and_defaults_without_changing_repository_paths_or_git_state() {
    let (root, repository) = directory("project");
    let app = TestBackend::new();
    let service = &app.backend;
    let summary = service.initialize(1, &text(&repository), false).await.unwrap();
    let before = status(&repository).await;

    let add_group = |name: &str, parent_id: Option<String>| RepositoryManagerAction::AddGroup {
        name: name.to_owned(),
        parent_id,
    };
    service.edit_manager(1, add_group("Work", None)).await.unwrap();
    let group = service.list_manager(1).await.unwrap().groups[0].clone();
    service
        .edit_manager(1, add_group("Clients", Some(group.id.clone())))
        .await
        .unwrap();
    let child = service.list_manager(1).await.unwrap().groups[1].clone();
    service
        .edit_manager(
            1,
            RepositoryManagerAction::EditRepository {
                location: RepositoryManagerLocation::Recent { id: summary.id.clone() },
                name: "Workbench".to_owned(),
                group_id: Some(child.id.clone()),
            },
        )
        .await
        .unwrap();
    // The open tab is told that its name changed.
    let invalidations = app.events(1, crate::ipc::channels::EVENT_REPOSITORY_INVALIDATED);
    assert!(invalidations.iter().any(|event| event["kind"] == "repository"
        && event["id"] == summary.id.as_str()
        && event["watching"] == "active"));
    failure(
        service
            .edit_manager(
                1,
                RepositoryManagerAction::MoveGroup {
                    id: group.id.clone(),
                    parent_id: Some(child.id.clone()),
                },
            )
            .await,
        ErrorCode::InvalidRequest,
    );
    service
        .edit_manager(
            1,
            RepositoryManagerAction::RenameGroup {
                id: child.id.clone(),
                name: "Projects".to_owned(),
            },
        )
        .await
        .unwrap();
    service
        .edit_manager(
            1,
            RepositoryManagerAction::AddSource {
                path: text(root.path()),
            },
        )
        .await
        .unwrap();
    let manager = service.list_manager(1).await.unwrap();
    assert_eq!(
        manager.default_source_id.as_ref(),
        Some(&manager.source_directories[0].id)
    );
    let listed = manager
        .repositories
        .iter()
        .find(|entry| entry.path == summary.path)
        .unwrap();
    assert_eq!(listed.name, "Workbench");
    assert_eq!(listed.group_id, Some(Some(child.id.clone())));
    assert_eq!(service.list_open(1).await.unwrap()[0].name, "Workbench");

    let restored_app = app.restart().await;
    let restored = &restored_app.backend;
    assert_eq!(restored.list_open(2).await.unwrap()[0].name, "Workbench");
    assert_eq!(restored.list_manager(2).await.unwrap().groups[1].name, "Projects");
    restored
        .edit_manager(2, RepositoryManagerAction::RemoveGroup { id: child.id.clone() })
        .await
        .unwrap();
    let manager = restored.list_manager(2).await.unwrap();
    let listed = manager
        .repositories
        .iter()
        .find(|entry| entry.path == summary.path)
        .unwrap();
    assert_eq!(listed.group_id, Some(Some(group.id.clone())));
    assert_eq!(status(&repository).await, before);
    assert!(names(root.path()).contains(&"project".to_owned()));
}

#[tokio::test]
async fn retains_missing_tabs_through_restart_and_relocates_or_forgets_the_exact_saved_entry() {
    let (root, repository) = directory("project");
    let app = TestBackend::new();
    let summary = app.backend.initialize(1, &text(&repository), false).await.unwrap();
    let moved = root.path().join("moved");
    let guard = app.shutdown().await;
    std::fs::rename(&repository, &moved).unwrap();

    let restored_app = TestBackend::builder().profile(guard.path()).build();
    let restored = &restored_app.backend;
    assert_eq!(restored.list_open(2).await.unwrap(), Vec::new());
    let recovery = restored.workspace_recovery(2).await.unwrap();
    assert_eq!(recovery.tabs.len(), 1);
    assert_eq!(
        (recovery.tabs[0].id.as_str(), recovery.tabs[0].path.as_str()),
        (summary.id.as_str(), summary.path.as_str())
    );
    assert_eq!(recovery.tabs[0].name, "project");
    assert_eq!(
        recovery.tabs[0].reason,
        "The saved repository could not be opened. Retry, locate its new folder, or remove the saved tab."
    );
    let recovered = restored
        .recover_tab(2, &summary.id, Some(&text(&moved)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.path, text(&moved));
    assert_ne!(recovered.id, summary.id);
    assert_eq!(restored.workspace_recovery(2).await.unwrap().tabs, Vec::new());
    let recent: Vec<String> = restored
        .list_recent(2)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(recent, [text(&moved)]);
    let unknown = failure(
        restored.recover_tab(2, &format!("repo-{}", "0".repeat(64)), None).await,
        ErrorCode::InvalidRequest,
    );
    assert_eq!(unknown.message, "That saved tab is no longer listed.");

    drop(restored_app);
    std::fs::rename(&moved, &repository).unwrap();
    let last_app = TestBackend::builder().profile(guard.path()).build();
    let last = &last_app.backend;
    assert_eq!(last.recover_tab(3, &recovered.id, None).await.unwrap(), None);
    assert_eq!(last.workspace_recovery(3).await.unwrap().tabs, Vec::new());
    assert!(std::fs::read_to_string(repository.join(".git").join("HEAD"))
        .unwrap()
        .contains("refs/heads/"));
}

#[tokio::test]
async fn reports_quarantined_settings_with_recoverable_originals() {
    let (_root, profile) = directory("profile");
    for name in [
        "recent-repositories.json",
        "repository-manager.json",
        "repository-workspace.json",
        "recent-repositories.json.background-fetch",
    ] {
        std::fs::write(profile.join(name), "{broken").unwrap();
    }
    let app = TestBackend::builder().profile(&profile).build();
    let recovery = app.backend.workspace_recovery(1).await.unwrap();
    assert_eq!(recovery.settings.len(), 4, "{:?}", recovery.settings);
    for entry in &recovery.settings {
        assert_eq!(std::fs::read_to_string(&entry.path).unwrap(), "{broken");
    }
    let mut named: Vec<&str> = recovery.settings.iter().map(|entry| entry.name.as_str()).collect();
    named.sort_unstable();
    assert_eq!(
        named,
        [
            "recent-repositories.json",
            "recent-repositories.json.background-fetch",
            "repository-manager.json",
            "repository-workspace.json"
        ]
    );
    assert_eq!(app.backend.list_manager(1).await.unwrap().groups, Vec::new());
    let routed: Value = app
        .call(1, crate::ipc::channels::REPOSITORY_GET_WORKSPACE_RECOVERY, Value::Null)
        .await
        .unwrap();
    assert_eq!(routed["settings"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn replaces_a_missing_saved_tab_at_capacity_without_losing_its_position_or_display_name() {
    let (root, path) = directory("original");
    let first = TestBackend::builder().max_open_tabs(1).build();
    let repository = first.backend.initialize(1, &text(&path), false).await.unwrap();
    first
        .backend
        .edit_manager(
            1,
            RepositoryManagerAction::EditRepository {
                location: RepositoryManagerLocation::Recent {
                    id: repository.id.clone(),
                },
                name: "Display name".to_owned(),
                group_id: None,
            },
        )
        .await
        .unwrap();
    let guard = first.shutdown().await;
    let moved = root.path().join("moved");
    std::fs::rename(&path, &moved).unwrap();

    let second = TestBackend::builder().profile(guard.path()).max_open_tabs(1).build();
    let recovered = second
        .backend
        .recover_tab(2, &repository.id, Some(&text(&moved)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.name, "Display name");
    assert_eq!(recovered.path, text(&moved));
    let open = second.backend.list_open(2).await.unwrap();
    assert_eq!(
        open.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        [recovered.id.as_str()]
    );
    assert_eq!(second.backend.workspace_recovery(2).await.unwrap().tabs, Vec::new());
}
