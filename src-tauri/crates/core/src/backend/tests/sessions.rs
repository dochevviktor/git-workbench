//! Opening, discovering, listing and closing repositories.

use std::sync::Arc;

use serde_json::{json, Value};

use super::support::{directory, failure, text, Probe};
use crate::backend::testing::TestBackend;
use crate::backend::{GitInfo, GitStatus};
use crate::dto::{HeadState, RepositoryWorkingTree, WorkingTreeState};
use crate::error::ErrorCode;
use crate::git::{GitRunner, GitRunnerOptions};
use crate::ipc::channels;
use crate::process::canonicalize_blocking;
use crate::stores::recent::RecentPathStatus;
use crate::stores::tabs::RepositoryTabOrientation;
use crate::testing::{isolated_environment, test_runner, TempRepo};

#[tokio::test]
async fn initializes_discovers_deduplicates_closes_and_reopens_a_local_repository() {
    let name = if cfg!(windows) {
        "-leading space and unicode-✓ name"
    } else {
        "-leading space and unicode-✓\nname"
    };
    let (_root, unusual) = directory(name);
    let unusual_text = text(&unusual);
    let app = TestBackend::new();
    let backend = &app.backend;

    let initialized = backend.initialize(7, &unusual_text, false).await.unwrap();
    assert_eq!(initialized.path, unusual_text);
    assert_eq!(initialized.worktree_path.as_deref(), Some(unusual_text.as_str()));
    assert!(!initialized.bare);
    assert_eq!(initialized.head.state, HeadState::Unborn);
    assert!(initialized.head.name.is_some());
    assert_eq!(initialized.head.commit, None);
    assert!(unusual.join(".git").exists());

    let nested = unusual.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let opened_from_nested_path = backend.open(7, &text(&nested), None).await.unwrap();
    backend.set_trust(7, &opened_from_nested_path.id, true).await.unwrap();
    assert_eq!(opened_from_nested_path.id, initialized.id);
    assert_eq!(backend.list_open(7).await.unwrap().len(), 1);
    let recent = backend.list_recent(7).await.unwrap();
    assert_eq!(recent[0].id, initialized.id);
    assert_eq!(recent[0].path, unusual_text);
    assert_eq!(recent[0].status, RecentPathStatus::Available);
    assert!(recent[0].open);

    backend.close(7, &initialized.id).await.unwrap();
    assert_eq!(backend.list_open(7).await.unwrap(), Vec::new());
    let reopened_app = TestBackend::builder().profile(app.profile()).build();
    let recent = reopened_app.backend.list_recent(8).await.unwrap();
    assert_eq!(recent[0].id, initialized.id);
    assert_eq!(recent[0].path, unusual_text);
    assert!(!recent[0].open);
    let reopened = reopened_app.backend.open(8, &unusual_text, None).await.unwrap();
    reopened_app.backend.set_trust(8, &reopened.id, true).await.unwrap();
    assert_eq!(reopened.id, initialized.id);
}

#[tokio::test]
async fn reports_dirty_worktrees_and_restores_ordered_tabs_and_preferences() {
    let (root, first_path) = directory("first");
    let second_path = root.path().join("second");
    std::fs::create_dir(&second_path).unwrap();
    let app = TestBackend::new();
    let backend = &app.backend;
    let first = backend.initialize(1, &text(&first_path), false).await.unwrap();
    let second = backend.initialize(1, &text(&second_path), false).await.unwrap();

    let changed = if cfg!(windows) {
        "unusual filename.txt"
    } else {
        "unusual\nfilename.txt"
    };
    std::fs::write(first_path.join(changed), "uncommitted\n").unwrap();
    let dirty_tabs = backend.list_open(1).await.unwrap();
    let tab = |id: &str| dirty_tabs.iter().find(|repository| repository.id == id).unwrap();
    assert_eq!(
        tab(&first.id).working_tree,
        RepositoryWorkingTree {
            state: WorkingTreeState::Dirty,
            changed_file_count: Some(1)
        }
    );
    assert_eq!(
        tab(&second.id).working_tree,
        RepositoryWorkingTree {
            state: WorkingTreeState::Clean,
            changed_file_count: Some(0)
        }
    );
    assert!(tab(&first.id).reference_version.is_some());

    assert_eq!(
        backend.tab_preferences(1).await.unwrap().tab_orientation,
        RepositoryTabOrientation::Horizontal
    );
    backend
        .set_tab_orientation(0, RepositoryTabOrientation::Vertical)
        .await
        .unwrap();
    let preferences = backend.tab_preferences(1).await.unwrap();
    assert_eq!(preferences.tab_orientation, RepositoryTabOrientation::Vertical);
    assert_eq!(preferences.active_repository_id.as_deref(), Some(second.id.as_str()));

    let restarted = TestBackend::builder().profile(app.profile()).build();
    let restored = restarted.backend.list_open(2).await.unwrap();
    assert_eq!(restored.len(), 2);
    assert_eq!(
        (restored[0].id.as_str(), restored[0].path.as_str()),
        (first.id.as_str(), first.path.as_str())
    );
    assert_eq!(
        (restored[1].id.as_str(), restored[1].path.as_str()),
        (second.id.as_str(), second.path.as_str())
    );
    let preferences = restarted.backend.tab_preferences(2).await.unwrap();
    assert_eq!(preferences.tab_orientation, RepositoryTabOrientation::Vertical);
    assert_eq!(preferences.active_repository_id.as_deref(), Some(second.id.as_str()));
}

#[tokio::test]
async fn discovers_a_repository_whose_git_directory_is_stored_in_a_git_file() {
    let (root, worktree) = directory("worktree");
    let git_directory = root.path().join("separate-git");
    std::fs::create_dir(&git_directory).unwrap();
    let runner = test_runner();
    crate::git::GitRun::run(
        runner.as_ref(),
        &crate::git_args!["init", "--quiet", "--separate-git-dir", text(&git_directory)],
        crate::git::RunOptions::new(&worktree),
    )
    .await
    .unwrap();

    let app = TestBackend::builder().runner(runner).build();
    let repository = app.backend.open(1, &text(&worktree), None).await.unwrap();
    app.backend.set_trust(1, &repository.id, true).await.unwrap();
    assert!(std::fs::read_to_string(worktree.join(".git"))
        .unwrap()
        .contains("gitdir:"));
    let canonical = text(&canonicalize_blocking(&git_directory).unwrap());
    assert_eq!(repository.git_dir, canonical);
    assert_eq!(repository.common_dir, canonical);
}

#[cfg(unix)]
#[tokio::test]
async fn canonicalizes_a_symlinked_repository_path() {
    let (root, repository_path) = directory("repository");
    let alias_path = root.path().join("repository-alias");
    std::os::unix::fs::symlink(&repository_path, &alias_path).unwrap();
    let app = TestBackend::new();
    app.backend.initialize(1, &text(&repository_path), false).await.unwrap();

    let opened = app.backend.open(1, &text(&alias_path), None).await.unwrap();
    app.backend.set_trust(1, &opened.id, true).await.unwrap();
    assert_eq!(opened.path, text(&repository_path));
}

#[tokio::test]
async fn discovers_a_bare_repository_without_inventing_a_working_tree() {
    let (_root, bare) = directory("bare");
    let app = TestBackend::new();
    let repository = app.backend.initialize(1, &text(&bare), true).await.unwrap();
    assert!(repository.bare);
    assert_eq!(repository.worktree_path, None);
    assert_eq!(repository.path, repository.common_dir);
    assert_eq!(repository.head.state, HeadState::Unborn);
    assert_eq!(repository.working_tree, RepositoryWorkingTree::unavailable());
    let session = app.backend.session(1, &repository.id).await.unwrap();
    assert_eq!(session.cwd(), std::path::Path::new(&repository.common_dir));
    failure(
        app.backend.worktree_session(1, &repository.id).await,
        ErrorCode::Unavailable,
    );
}

#[tokio::test]
async fn keeps_opening_read_only_and_classifies_invalid_paths_and_missing_git() {
    let (root, _unused) = directory("unused");
    let app = TestBackend::new();
    let missing = root.path().join("not-a-repository");
    failure(
        app.backend.open(1, &text(&missing), None).await,
        ErrorCode::PathNotFound,
    );
    assert!(!missing.exists());
    failure(
        app.backend.open(1, "relative/path", None).await,
        ErrorCode::InvalidRequest,
    );
    let file = root.path().join("file");
    std::fs::write(&file, "not a directory").unwrap();
    failure(app.backend.open(1, &text(&file), None).await, ErrorCode::NotADirectory);
    failure(
        app.backend.open(1, &text(root.path()), None).await,
        ErrorCode::NotARepository,
    );
    // A failed open remembers nothing.
    assert_eq!(app.backend.list_recent(1).await.unwrap(), Vec::new());
    assert!(!app.paths().storage.exists());

    let missing_git = TestBackend::builder()
        .runner(Arc::new(GitRunner::new(GitRunnerOptions {
            executable: Some(text(&root.path().join("does-not-exist"))),
            environment: Some(isolated_environment()),
            ..GitRunnerOptions::default()
        })))
        .build();
    failure(
        missing_git.backend.open(1, &text(root.path()), None).await,
        ErrorCode::GitUnavailable,
    );
    assert_eq!(
        missing_git.backend.git_info().await,
        GitInfo {
            status: GitStatus::Missing,
            version: None,
            executable: None,
            minimum_version: None,
            capabilities: None,
        }
    );
    let info: Value = missing_git.call(1, channels::GIT_GET_INFO, Value::Null).await.unwrap();
    assert_eq!(
        info,
        json!({ "status": "missing", "version": null, "executable": null })
    );
}

#[tokio::test]
async fn quarantines_invalid_recent_data_instead_of_crashing_startup() {
    let (root, profile) = directory("profile");
    std::fs::write(profile.join("recent-repositories.json"), "{not-json").unwrap();
    let app = TestBackend::builder().profile(&profile).build();
    assert_eq!(app.backend.list_recent(1).await.unwrap(), Vec::new());
    let kept = std::fs::read_dir(&profile)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .any(|name| name.starts_with("recent-repositories.json.corrupt-"));
    assert!(kept);
    drop(root);
}

#[tokio::test]
async fn refuses_foreign_or_stale_reorder_requests_and_selects_the_preceding_tab_on_close() {
    let (root, _first) = directory("one");
    let app = TestBackend::new();
    let backend = &app.backend;
    let mut ids = Vec::new();
    for name in ["one", "two", "three"] {
        let path = root.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        ids.push(backend.initialize(1, &text(&path), false).await.unwrap().id);
    }
    let reordered = backend
        .reorder_tabs(1, &[ids[2].clone(), ids[0].clone(), ids[1].clone()])
        .await
        .unwrap();
    assert_eq!(
        reordered
            .iter()
            .map(|repository| repository.id.as_str())
            .collect::<Vec<_>>(),
        [ids[2].as_str(), ids[0].as_str(), ids[1].as_str()]
    );
    let refused = failure(
        backend.reorder_tabs(1, &[ids[0].clone(), ids[0].clone()]).await,
        ErrorCode::InvalidRequest,
    );
    assert!(refused.message.contains("tab order"));
    let foreign = format!("repo-{}", "f".repeat(64));
    failure(
        backend
            .reorder_tabs(1, &[ids[0].clone(), ids[1].clone(), foreign])
            .await,
        ErrorCode::InvalidRequest,
    );
    failure(
        backend.select_tab(1, &format!("repo-{}", "f".repeat(64))).await,
        ErrorCode::RepositoryNotOpen,
    );
    backend.select_tab(1, &ids[1]).await.unwrap();
    backend.close(1, &ids[1]).await.unwrap();
    assert_eq!(
        backend
            .tab_preferences(1)
            .await
            .unwrap()
            .active_repository_id
            .as_deref(),
        Some(ids[0].as_str())
    );
    // The saved order is the order a restart restores.
    let restarted = TestBackend::builder().profile(app.profile()).build();
    let restored = restarted.backend.list_open(2).await.unwrap();
    assert_eq!(
        restored
            .iter()
            .map(|repository| repository.id.as_str())
            .collect::<Vec<_>>(),
        [ids[2].as_str(), ids[0].as_str()]
    );
}

#[tokio::test]
async fn never_resurrects_a_closed_repository_when_a_delayed_topology_or_head_read_completes() {
    let (_root, cwd) = directory("repository");
    let probe = Probe::new();
    let app = TestBackend::builder().runner(probe.clone()).build();
    let backend = Arc::clone(&app.backend);
    let repository = backend.initialize(1, &text(&cwd), false).await.unwrap();

    probe.hold_next("symbolic-ref");
    let (reader, id) = (Arc::clone(&backend), repository.id.clone());
    let pending = tokio::spawn(async move { reader.session(1, &id).await });
    probe.entered.notified().await;
    backend.close(1, &repository.id).await.unwrap();
    let reopened = backend.open(1, &text(&cwd), None).await.unwrap();
    probe.release.notify_one();
    let refused = failure(pending.await.unwrap(), ErrorCode::RepositoryNotOpen);
    assert_eq!(
        refused.message,
        "That repository tab was closed while it was being read."
    );
    let open = backend.list_open(1).await.unwrap();
    assert_eq!(
        open.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
        [reopened.id.as_str()]
    );
}

#[tokio::test]
async fn avoids_topology_rediscovery_for_routine_session_lookups() {
    let repository = TempRepo::with_commit().await;
    let probe = Probe::new();
    let app = TestBackend::builder().runner(probe.clone()).build();
    let summary = app.open_trusted(1, &repository).await;

    probe.clear();
    let session = app.backend.session_without_head(1, &summary.id).await.unwrap();
    assert_eq!(session.summary.head, summary.head);
    assert_eq!(probe.calls(), Vec::<Vec<String>>::new());

    let session = app.backend.session(1, &summary.id).await.unwrap();
    assert_eq!(session.summary.head.name.as_deref(), Some("main"));
    let calls = probe.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls
        .iter()
        .all(|args| !args.iter().any(|argument| argument == "status")));
    assert!(calls
        .iter()
        .all(|args| !args.iter().any(|argument| argument.starts_with("--git-"))));

    // A repository that was replaced at the same path is discovered again, and refused when it
    // is no longer the repository that was opened.
    std::fs::rename(repository.path.join(".git"), repository.sibling("previous-git")).unwrap();
    repository.git(&["init", "--quiet", "--initial-branch=main"]).await;
    probe.clear();
    let refreshed = app.backend.session(1, &summary.id).await.unwrap();
    assert_eq!(refreshed.summary.head.state, HeadState::Unborn);
    assert!(probe
        .calls()
        .iter()
        .any(|args| args.iter().any(|argument| argument == "--git-common-dir")));
}

#[tokio::test]
async fn a_session_lookup_fails_with_the_original_errors() {
    let repository = TempRepo::with_commit().await;
    let app = TestBackend::builder().main_windows(&[1, 2]).build();
    app.backend.bind_workspace(1, "default").unwrap();
    let summary = app.open(1, &repository).await;
    let unknown = format!("repo-{}", "0".repeat(64));
    let named = app
        .backend
        .edit_workspace(
            1,
            crate::stores::named_workspaces::WorkspaceEdit::Create {
                revision: 0,
                name: "Other".to_owned(),
            },
        )
        .await
        .unwrap();
    app.backend.bind_workspace(2, &named.entries[1].workspace.id).unwrap();

    let not_open = failure(app.backend.session(1, &unknown).await, ErrorCode::RepositoryNotOpen);
    assert_eq!(not_open.message, "That repository tab is not open in this window.");
    let other_window = failure(app.backend.session(2, &summary.id).await, ErrorCode::RepositoryNotOpen);
    assert_eq!(other_window.message, "That repository tab is not open in this window.");
    let cached = failure(app.backend.cached_session(1, &unknown), ErrorCode::RepositoryNotOpen);
    assert_eq!(cached.message, "That repository is not open in this window.");

    let session = app.backend.session(1, &summary.id).await.unwrap();
    assert_eq!(session.owner_id, 1);
    assert_eq!(session.id(), summary.id);
    assert_eq!(session.worktree_path(), Some(repository.path.as_path()));
    assert_eq!(session.git_dir(), repository.git_dir());
    assert_eq!(session.common_dir(), repository.git_dir());
    assert_eq!(session.mutation_key(), summary.common_dir);
    assert_eq!(session.cwd(), repository.path);
    assert!(!session.trusted());

    std::fs::remove_dir_all(&repository.path).unwrap();
    let gone = failure(app.backend.session(1, &summary.id).await, ErrorCode::OperationFailed);
    assert_eq!(
        gone.message,
        "Git could not refresh the selected repository. A file or folder this needs does not exist any more."
    );
}

#[tokio::test]
async fn refreshes_externally_changed_head_and_references() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "topic"]).await;
    let app = TestBackend::new();
    app.open_trusted(1, &repository).await;
    let before = app.backend.list_open(1).await.unwrap().remove(0);
    assert_eq!(before.head.name.as_deref(), Some("main"));

    repository.git(&["checkout", "--quiet", "topic"]).await;
    let after = app.backend.list_open(1).await.unwrap().remove(0);
    assert_eq!(after.head.name.as_deref(), Some("topic"));
    assert_ne!(after.reference_version, before.reference_version);

    repository.git(&["branch", "external"]).await;
    let last = app.backend.list_open(1).await.unwrap().remove(0);
    assert_ne!(last.reference_version, after.reference_version);
}

/// The Git the application runs when it is built as the shell builds it. A shell script stands
/// in for a second installation, so these cases run where such a script can.
#[cfg(unix)]
mod selected_git {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use serde_json::json;

    use super::super::support::{directory, text};
    use crate::backend::{Backend, BackendOptions, GitSource, GitStatus, ProfilePaths};
    use crate::git::{GitRun, GitRunnerOptions};
    use crate::hosting::secrets::MemoryKeyProvider;
    use crate::testing::{isolated_environment, test_runner, FakeHttp, FakeShell, TempRepo};

    /// A backend on the installed Git: the executable is the one saved in the profile, when one is
    /// saved.
    fn on_selected_git(profile: &std::path::Path) -> Arc<Backend> {
        let git = GitSource::Selected(GitRunnerOptions {
            environment: Some(isolated_environment()),
            ..GitRunnerOptions::default()
        });
        let mut options = BackendOptions::new(
            Arc::new(FakeShell::with_main_windows(&[1])),
            Arc::new(FakeHttp::new()),
            ProfilePaths::from_directory(profile),
            git,
            Arc::new(MemoryKeyProvider::new()),
        );
        options.git_instance_environment = Some(isolated_environment());
        Backend::new(options)
    }

    #[tokio::test]
    async fn runs_the_git_selected_in_the_profile_and_the_default_one_when_the_selection_cannot_be_read() {
        // A program of its own that runs the installed Git. A link to it would not do: the
        // runner reports the file a link leads to.
        let installed = test_runner();
        installed.version().await.unwrap();
        let (_root, folder) = directory("selected git");
        let selected = folder.join("git");
        let script = format!("#!/bin/sh\nexec '{}' \"$@\"\n", installed.executable());
        std::fs::write(&selected, script).unwrap();
        std::fs::set_permissions(&selected, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_first, profile) = directory("profile with a selection");
        let document = json!({ "version": 1, "executable": text(&selected), "revision": "r1" });
        std::fs::write(profile.join("git-instance.json"), document.to_string()).unwrap();
        let backend = on_selected_git(&profile);
        let info = backend.git_info().await;
        assert_eq!(info.status, GitStatus::Available);
        assert_eq!(info.executable.as_deref(), Some(text(&selected).as_str()));
        let repository = TempRepo::with_commit().await;
        let summary = backend.open(1, &text(&repository.path), None).await.unwrap();
        assert_eq!(summary.head.name.as_deref(), Some("main"));
        backend.dispose();
        backend.settled().await;

        // A damaged selection must not keep the application from starting.
        let (_second, profile) = directory("profile with a damaged selection");
        std::fs::write(profile.join("git-instance.json"), "{").unwrap();
        let backend = on_selected_git(&profile);
        let info = backend.git_info().await;
        assert_eq!(info.status, GitStatus::Available);
        assert_ne!(info.executable.as_deref(), Some(text(&selected).as_str()));
        // The file is set aside, and the window says where it is.
        let recovery = backend.workspace_recovery(1).await.unwrap();
        let [kept] = recovery.settings.as_slice() else {
            panic!("one damaged file: {recovery:?}");
        };
        assert_eq!(kept.name, "git-instance.json");
        assert_eq!(std::fs::read_to_string(&kept.path).unwrap(), "{");
        let instance = backend.git_instances().read().await.unwrap();
        assert_eq!(instance.executable, None);
        assert_eq!(backend.git_instances().save(instance).await.unwrap().executable, None);
        backend.dispose();
        backend.settled().await;
    }
}
