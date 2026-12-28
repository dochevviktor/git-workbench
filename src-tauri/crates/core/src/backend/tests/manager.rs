//! The repository manager: source directories, scans and the locations it issues.

use std::sync::Arc;

use super::support::{directory, failure, text};
use crate::backend::testing::TestBackend;
use crate::backend::{OverviewReference, RepositoryLocation, ScanState, SourceDirectoryStatus};
use crate::error::ErrorCode;
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::stores::manager::{RepositoryManagerAction, RepositoryManagerLocation};
use crate::testing::{test_runner, TempRepo};
use crate::watch::source_scanner::{DiscoveredRepositoryKind, RepositoryManagerWarningCode, SourceScanOptions};

#[tokio::test]
async fn persists_source_directories_and_rebuilds_a_nested_repository_manager_tree() {
    let (root, source) = directory("source folder");
    let team_repository = source.join("team").join("alpha");
    let second_team_repository = source.join("team").join("beta");
    let bare_repository = source.join("infra").join("mirror.git");
    let outside_repository = root.path().join("outside");
    for path in [
        &team_repository,
        &second_team_repository,
        &bare_repository,
        &outside_repository,
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let app = TestBackend::new();
    let service = &app.backend;
    let alpha = service.initialize(1, &text(&team_repository), false).await.unwrap();
    let beta = service
        .initialize(1, &text(&second_team_repository), false)
        .await
        .unwrap();
    let bare = service.initialize(1, &text(&bare_repository), true).await.unwrap();
    service.initialize(1, &text(&outside_repository), false).await.unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_repository, source.join("linked-outside")).unwrap();

    let first_snapshot = service.add_source_directory(1, &text(&source)).await.unwrap();
    assert_eq!(first_snapshot.source_directories.len(), 1);
    let listed = &first_snapshot.source_directories[0];
    assert_eq!(listed.path, text(&source));
    assert_eq!(listed.name, "source folder");
    assert_eq!(listed.status, SourceDirectoryStatus::Available);
    assert_eq!(listed.repository_count, 3);
    assert!(!listed.truncated);
    assert!(listed.last_scanned_at.is_some());
    let find = |path: &std::path::Path| {
        first_snapshot
            .repositories
            .iter()
            .find(|repository| repository.path == text(path))
            .unwrap_or_else(|| panic!("{} is not listed", path.display()))
    };
    // A repository that was opened by hand stays listed on its own; the symbolic link must not
    // bring it into the source directory's tree.
    assert_eq!(find(&outside_repository).source_directory_id, None);
    assert_eq!(find(&team_repository).session_id.as_deref(), Some(alpha.id.as_str()));
    assert_eq!(find(&bare_repository).kind, DiscoveredRepositoryKind::Bare);
    assert_eq!(text(&bare_repository), bare.path);

    let team_folder = first_snapshot
        .folders
        .iter()
        .find(|folder| folder.relative_path == "team")
        .unwrap();
    assert_eq!((team_folder.name.as_str(), &team_folder.parent_id), ("team", &None));
    assert_eq!(find(&team_repository).folder_id.as_ref(), Some(&team_folder.id));
    assert_eq!(find(&second_team_repository).folder_id.as_ref(), Some(&team_folder.id));
    assert_eq!(
        find(&second_team_repository).session_id.as_deref(),
        Some(beta.id.as_str())
    );

    let reopened_app = TestBackend::builder().profile(app.profile()).build();
    let reopened = &reopened_app.backend;
    let reopened_snapshot = reopened.list_manager(2).await.unwrap();
    assert_eq!(reopened_snapshot.source_directories[0].path, text(&source));
    assert_eq!(reopened_snapshot.source_directories[0].repository_count, 3);
    let alpha_again = reopened_snapshot
        .repositories
        .iter()
        .find(|repository| repository.path == alpha.path)
        .unwrap();
    assert_eq!(alpha_again.session_id.as_deref(), Some(alpha.id.as_str()));

    let duplicate = reopened.add_source_directory(2, &text(&source)).await.unwrap();
    assert_eq!(duplicate.source_directories.len(), 1);
    let overlapping = reopened
        .add_source_directory(2, &text(&source.join("team")))
        .await
        .unwrap();
    let counts: Vec<usize> = overlapping
        .source_directories
        .iter()
        .map(|source_directory| source_directory.repository_count)
        .collect();
    assert_eq!(counts, [2, 1]);
    assert_eq!(overlapping.repositories.len(), 4);
    reopened
        .remove_source_directory(&overlapping.source_directories[0].id)
        .await
        .unwrap();
    let second_source = root.path().join("second source");
    std::fs::create_dir(&second_source).unwrap();
    let two_sources = reopened.add_source_directory(2, &text(&second_source)).await.unwrap();
    let paths: Vec<&str> = two_sources
        .source_directories
        .iter()
        .map(|source_directory| source_directory.path.as_str())
        .collect();
    assert_eq!(paths, [text(&second_source), text(&source)]);
    reopened
        .remove_source_directory(&two_sources.source_directories[0].id)
        .await
        .unwrap();
    reopened
        .remove_source_directory(&two_sources.source_directories[1].id)
        .await
        .unwrap();
    let gone = failure(
        reopened
            .remove_source_directory(&two_sources.source_directories[1].id)
            .await,
        ErrorCode::SourceDirectoryNotFound,
    );
    assert_eq!(gone.message, "That source directory is no longer configured.");
    failure(
        reopened
            .rescan_source_directory(2, &two_sources.source_directories[1].id)
            .await,
        ErrorCode::SourceDirectoryNotFound,
    );
    let empty = reopened.list_manager(2).await.unwrap();
    assert_eq!(empty.source_directories, Vec::new());
    assert_eq!(empty.folders, Vec::new());
    assert_eq!(empty.repositories.len(), 4);
    assert!(empty.repositories.iter().all(|repository| repository.status.is_some()));
    app.shutdown().await;
    reopened_app.shutdown().await;
}

#[tokio::test]
async fn reports_missing_roots_and_bounds_source_scans_without_following_links() {
    let (root, source) = directory("source");
    let outside = root.path().join("outside");
    let nested_repository = source.join("one").join("two").join("repository");
    std::fs::create_dir_all(&nested_repository).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let app = TestBackend::builder()
        .source_scan_options(SourceScanOptions {
            max_depth: 1,
            max_entries: 100,
            ..SourceScanOptions::default()
        })
        .build();
    let service = &app.backend;
    service.initialize(1, &text(&nested_repository), false).await.unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, source.join("outside-link")).unwrap();

    let limited = service.add_source_directory(1, &text(&source)).await.unwrap();
    assert!(limited.source_directories[0].truncated);
    assert_eq!(limited.source_directories[0].repository_count, 0);
    assert!(limited
        .warnings
        .iter()
        .any(|warning| warning.code == RepositoryManagerWarningCode::DepthLimit));

    service.dispose_window(1);
    service.settled().await;
    std::fs::remove_dir_all(&source).unwrap();
    let missing = service.list_manager(1).await.unwrap();
    assert_eq!(missing.source_directories[0].status, SourceDirectoryStatus::Missing);
    assert_eq!(missing.source_directories[0].repository_count, 0);
}

#[tokio::test]
async fn resolves_file_manager_locations_only_from_identifiers_issued_to_the_window() {
    let (root, source) = directory("source");
    let managed = source.join("managed");
    let closed = root.path().join("closed");
    std::fs::create_dir(&managed).unwrap();
    std::fs::create_dir(&closed).unwrap();
    // Without the slices: the worktree slice is what finds a linked worktree.
    let app = TestBackend::builder().session_core_only().build();
    let service = &app.backend;
    let open = service.initialize(1, &text(&managed), false).await.unwrap();
    let recent_only = service.initialize(1, &text(&closed), false).await.unwrap();
    service.close(1, &recent_only.id).await.unwrap();
    let snapshot = service.add_source_directory(1, &text(&source)).await.unwrap();
    let manager_repository = snapshot.repositories[0].clone();
    let source_directory = snapshot.source_directories[0].clone();

    let resolve = |owner: u32, location: RepositoryLocation| {
        let service = Arc::clone(service);
        async move { service.resolve_location(owner, &location).await }
    };
    let open_location = |id: &str| RepositoryLocation::Open { id: id.to_owned() };
    let recent = |id: &str| RepositoryLocation::Recent { id: id.to_owned() };
    let managed_location = || RepositoryLocation::ManagerRepository {
        id: manager_repository.id.clone(),
    };
    assert_eq!(resolve(1, open_location(&open.id)).await.unwrap(), text(&managed));
    assert_eq!(resolve(1, recent(&recent_only.id)).await.unwrap(), text(&closed));
    assert_eq!(resolve(1, managed_location()).await.unwrap(), text(&managed));
    assert_eq!(
        resolve(
            1,
            RepositoryLocation::SourceDirectory {
                id: source_directory.id.clone()
            }
        )
        .await
        .unwrap(),
        text(&source)
    );

    failure(
        resolve(1, open_location(&recent_only.id)).await,
        ErrorCode::RepositoryNotOpen,
    );
    failure(resolve(2, managed_location()).await, ErrorCode::PathNotFound);
    failure(
        resolve(1, recent(&format!("repo-{}", "0".repeat(64)))).await,
        ErrorCode::PathNotFound,
    );
    failure(
        resolve(
            1,
            RepositoryLocation::SourceDirectory {
                id: format!("source-{}", "0".repeat(64)),
            },
        )
        .await,
        ErrorCode::SourceDirectoryNotFound,
    );
    // A linked worktree is found by the worktree slice; without it the request is refused.
    let worktree = RepositoryLocation::Worktree {
        repository_id: open.id.clone(),
        worktree_id: format!("worktree-{}", "0".repeat(64)),
    };
    failure(resolve(1, worktree).await, ErrorCode::Unavailable);
    let closed_tab = failure(
        resolve(
            1,
            RepositoryLocation::Worktree {
                repository_id: recent_only.id.clone(),
                worktree_id: format!("worktree-{}", "0".repeat(64)),
            },
        )
        .await,
        ErrorCode::RepositoryNotOpen,
    );
    assert_eq!(
        closed_tab.message,
        "Open the repository tab before opening one of its worktrees."
    );

    std::fs::remove_dir_all(&closed).unwrap();
    let missing = failure(resolve(1, recent(&recent_only.id)).await, ErrorCode::PathNotFound);
    assert_eq!(missing.message, "That directory no longer exists.");
    std::fs::write(&closed, "now a file\n").unwrap();
    failure(resolve(1, recent(&recent_only.id)).await, ErrorCode::NotADirectory);
    service.dispose_window(1);
    failure(resolve(1, managed_location()).await, ErrorCode::PathNotFound);
}

#[tokio::test]
async fn quarantines_invalid_repository_manager_settings() {
    let (_root, profile) = directory("profile");
    std::fs::write(profile.join("repository-manager.json"), "{not-json").unwrap();
    let app = TestBackend::builder().profile(&profile).build();
    let snapshot = app.backend.list_manager(1).await.unwrap();
    assert_eq!(snapshot.source_directories, Vec::new());
    assert_eq!(snapshot.folders, Vec::new());
    assert_eq!(snapshot.repositories, Vec::new());
    let kept = std::fs::read_dir(&profile)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .any(|name| name.starts_with("repository-manager.json.corrupt-"));
    assert!(kept);
}

#[tokio::test]
async fn returns_scan_jobs_immediately_cancels_without_replacing_the_last_snapshot_and_isolates_window_ownership() {
    let (root, repository) = directory("project");
    let app = TestBackend::new();
    let service = Arc::clone(&app.backend);
    service.initialize(1, &text(&repository), false).await.unwrap();
    service
        .edit_manager(
            1,
            RepositoryManagerAction::AddSource {
                path: text(root.path()),
            },
        )
        .await
        .unwrap();
    let accepted = service.start_manager_scan(1);
    assert_eq!(accepted.state, ScanState::Scanning);
    assert_eq!(accepted.generation, 1);
    crate::testing::contract::sample("repositoryManagerScanSchema", &accepted);
    assert_eq!(service.manager_scan(2).state, ScanState::Idle);
    service.cancel_manager_scan(1);
    assert_eq!(service.manager_scan(1).state, ScanState::Cancelled);
    service.start_manager_scan(1);
    let complete = app
        .eventually(|| Some(service.manager_scan(1)).filter(|scan| scan.state == ScanState::Complete))
        .await
        .expect("the scan completes");
    assert_eq!(complete.generation, 2);
    let snapshot = complete.snapshot.clone().expect("a complete scan has a snapshot");
    assert_eq!(snapshot.repositories.len(), 1);
    let scanning = service.start_manager_scan(1);
    assert_eq!(scanning.snapshot.as_ref(), Some(&snapshot));
    service.cancel_manager_scan(1);
    assert_eq!(service.manager_scan(1).snapshot.as_ref(), Some(&snapshot));
    service.start_manager_scan(1);
    service.dispose_window(1);
    assert_eq!(service.manager_scan(1).state, ScanState::Idle);
    failure(
        service
            .resolve_location(
                2,
                &RepositoryLocation::ManagerRepository {
                    id: snapshot.repositories[0].id.clone(),
                },
            )
            .await,
        ErrorCode::PathNotFound,
    );
}

#[tokio::test]
async fn describes_a_listed_repository_before_it_is_opened() {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("second.txt", "two\n", "second").await;
    repository.git(&["tag", "v1"]).await;
    repository
        .git(&["remote", "add", "origin", "https://example.test/project.git"])
        .await;
    let app = TestBackend::new();
    let summary = app.open(1, &repository).await;
    let location = RepositoryManagerLocation::Recent { id: summary.id.clone() };
    let overview = app.backend.manager_overview(1, &location).await.unwrap();
    assert_eq!(overview.name, summary.name);
    assert_eq!(overview.path, summary.path);
    assert_eq!(overview.commit_count, Some(2));
    assert!(overview.first_commit_at.is_some());
    assert!(overview.last_commit_at.is_some());
    assert!(overview.first_commit_at <= overview.last_commit_at);
    assert_eq!(overview.branches.len(), 1);
    assert_eq!(overview.branches[0].name, "main");
    assert_eq!(overview.branches[0].subject, "second");
    assert_eq!(overview.branches[0].author, "Test Author");
    assert_eq!(overview.tags.len(), 1);
    assert_eq!(overview.tags[0].name, "v1");
    assert_eq!(overview.remotes.len(), 1);
    assert_eq!(overview.remotes[0].name, "origin");
    assert_eq!(overview.remotes[0].url, "https://example.test/project.git");

    let unlisted = RepositoryManagerLocation::Recent {
        id: format!("repo-{}", "0".repeat(64)),
    };
    let refused = failure(
        app.backend.manager_overview(1, &unlisted).await,
        ErrorCode::PathNotFound,
    );
    assert_eq!(refused.message, "That repository is no longer listed.");
}

/// Writes a commit object exactly as given: the only way to give a commit a date that Git itself
/// refuses to record.
async fn literal_commit(repository: &TempRepo, text: String) -> String {
    let arguments = git_args!["hash-object", "-t", "commit", "-w", "--stdin", "--literally"];
    test_runner()
        .run(&arguments, RunOptions::new(&repository.path).stdin(text))
        .await
        .unwrap()
        .line()
}

/// Git ends a command that has to print a local time before 1970 in its own ISO form, and prints
/// no date at all for a commit that has none. Neither may cost the user the overview.
#[tokio::test]
async fn describes_a_repository_whose_commits_have_dates_git_cannot_print() {
    const BEFORE_THE_EPOCH: &str = "1969-12-31T12:00:00-12:00";
    let repository = TempRepo::init().await;
    let tree = repository.git(&["write-tree"]).await;
    let ancient = literal_commit(
        &repository,
        format!("tree {tree}\nauthor A <a@x> 0 -1200\ncommitter C <c@x> 0 -1200\n\nBefore the epoch\n"),
    )
    .await;
    let ordinary = literal_commit(
        &repository,
        format!(
            "tree {tree}\nparent {ancient}\nauthor A <a@x> 1700000000 +0100\n\
             committer C <c@x> 1700000000 +0100\n\nOrdinary\n"
        ),
    )
    .await;
    let undated = literal_commit(
        &repository,
        format!("tree {tree}\nauthor A <a@x>\ncommitter C <c@x>\n\nNo date\n"),
    )
    .await;
    repository.git(&["update-ref", "refs/heads/main", &ordinary]).await;
    repository.git(&["update-ref", "refs/heads/ancient", &ancient]).await;
    repository.git(&["update-ref", "refs/heads/undated", &undated]).await;
    repository.git(&["tag", "old", &ancient]).await;
    repository.git(&["tag", "-a", "-m", "Release", "v1", &ordinary]).await;

    let app = TestBackend::new();
    let summary = app.open(1, &repository).await;
    let location = RepositoryManagerLocation::Recent { id: summary.id.clone() };
    let overview = app.backend.manager_overview(1, &location).await.unwrap();
    crate::testing::contract::sample("repositoryManagerOverviewSchema", &overview);

    assert_eq!(overview.commit_count, Some(3));
    // The roots are the commit before the epoch and the one without a date, which Git shows as
    // the epoch itself.
    assert_eq!(overview.first_commit_at.as_deref(), Some(BEFORE_THE_EPOCH));
    assert_eq!(overview.last_commit_at.as_deref(), Some("2023-11-14T23:13:20+01:00"));
    let listed = |references: &[OverviewReference]| -> Vec<(String, String, String)> {
        references
            .iter()
            .map(|reference| {
                (
                    reference.name.clone(),
                    reference.subject.clone(),
                    reference.date.clone(),
                )
            })
            .collect()
    };
    let line = |name: &str, subject: &str, date: &str| (name.to_owned(), subject.to_owned(), date.to_owned());
    let branches = listed(&overview.branches);
    assert_eq!(branches[0], line("main", "Ordinary", "2023-11-14T23:13:20+01:00"));
    assert!(branches.contains(&line("ancient", "Before the epoch", BEFORE_THE_EPOCH)));
    assert!(branches.contains(&line("undated", "No date", "")));
    assert_eq!(branches.len(), 3);
    let tags = listed(&overview.tags);
    assert!(tags.contains(&line("old", "Before the epoch", BEFORE_THE_EPOCH)));
    // An annotated tag is no commit and has no committer date.
    assert!(tags.contains(&line("v1", "Release", "")));
    assert_eq!(tags.len(), 2);
}
