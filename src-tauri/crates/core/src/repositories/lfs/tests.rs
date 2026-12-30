use std::sync::Arc;

use serde_json::json;

use super::super::lfs_payload::resolve_storage;
use super::fixtures::{
    installed_lfs_runner, lfs_command, object_path, pointer_for, sample_operation, succeed, FakeLfs, Handle,
};
use super::*;
use crate::dto::OperationResult;
use crate::operations::OperationOutcome;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";

fn repository_id() -> String {
    format!("repo-{}", "4".repeat(64))
}

fn input(repository: &TempRepo, commit_id: &str, path: &str) -> ReadLfsFileInput {
    ReadLfsFileInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        worktree_path: Some(repository.path.clone()),
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
    }
}

fn save_input(repository: &TempRepo, commit_id: &str, path: &str) -> LfsSaveInput {
    LfsSaveInput {
        file: input(repository, commit_id, path),
        remote: None,
    }
}

/// Commits a pointer to `payload` at `sample.bin`; returns the commit and the object's hash.
async fn commit_pointer(repository: &TempRepo, payload: &[u8]) -> (String, String) {
    repository.write(".gitattributes", ATTRIBUTES);
    let (pointer, hash) = pointer_for(payload);
    repository.write("sample.bin", pointer);
    repository.git(&["add", "--", ".gitattributes", "sample.bin"]).await;
    repository.git(&["commit", "--quiet", "-m", "LFS file"]).await;
    (repository.head().await, hash)
}

fn store(repository: &TempRepo, hash: &str, content: &[u8]) -> PathBuf {
    let path = object_path(&repository.git_dir().join("lfs/objects"), hash);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

async fn save(repository: &TempRepo, commit: &str, destination: &Path) -> Result<RepositoryLfsSaveResult> {
    save_lfs_payload(
        &*repository.runner,
        &save_input(repository, commit, "sample.bin"),
        destination,
        &Handle::new(),
    )
    .await
}

fn payload_message(error: &Error) -> &str {
    &error
        .downcast_ref::<LfsPayloadError>()
        .unwrap_or_else(|| panic!("a payload error, not {error:?}"))
        .0
}

fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn identifies_a_committed_pointer_reads_the_local_payload_and_leaves_the_checkout_unchanged() {
    let repository = TempRepo::init().await;
    let payload = vec![0x5a_u8; 32_768];
    let (pointer, _) = pointer_for(&payload);
    let (commit, hash) = commit_pointer(&repository, &payload).await;
    store(&repository, &hash, &payload);

    let file = read_lfs_file(&*repository.runner, &input(&repository, &commit, "sample.bin"))
        .await
        .unwrap();
    assert!(file.tracked);
    assert_eq!(
        file.history,
        LfsHistory::Lfs {
            pointer: RepositoryLfsPointer {
                version: "https://git-lfs.github.com/spec/v1".to_owned(),
                oid: format!("sha256:{hash}"),
                size: 32_768,
            },
            pointer_byte_length: pointer.len() as u64,
            payload_state: LfsPayloadState::Available,
            payload_byte_length: Some(32_768),
        }
    );
    assert_eq!(
        file.worktree,
        LfsWorktree {
            state: LfsWorktreeState::Pointer,
            byte_length: Some(pointer.len() as u64)
        }
    );
    sample("repositoryLfsFileSchema", &file);

    let destination = repository.sibling("saved.bin");
    let handle = Handle::new();
    let saved = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, "sample.bin"),
        &destination,
        &handle,
    )
    .await
    .unwrap();
    assert_eq!(
        saved,
        RepositoryLfsSaveResult {
            path: destination.to_string_lossy().into_owned(),
            byte_length: 32_768,
            sha256: hash.clone(),
        }
    );
    sample("repositoryLfsSaveResultSchema", &saved);
    let result = OperationResult::new("lfs", &saved).unwrap();
    sample_operation(OperationOutcome::succeeded("Saved 32,768 bytes of LFS content.", "").result(result)).await;
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    let percents = handle.percents();
    assert_eq!(percents.first(), Some(&0));
    assert_eq!(percents.last(), Some(&100));
    assert_eq!(repository.read("sample.bin"), pointer);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    let cancelled_destination = repository.sibling("cancelled.bin");
    let handle = Handle::reacting(|progress, token| {
        if progress.percent == Some(0) {
            token.cancel();
        }
    });
    let error = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, "sample.bin"),
        &cancelled_destination,
        &handle,
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());
    assert!(error.to_string().contains("cancelled"));
    assert_eq!(entries(repository.root.path()), ["repository", "saved.bin"]);
}

#[tokio::test]
async fn reports_a_missing_local_object_without_treating_a_pointer_as_a_regular_binary() {
    let repository = TempRepo::init().await;
    let (commit, _) = commit_pointer(&repository, b"payload that is not in the local cache").await;
    let file = read_lfs_file(&*repository.runner, &input(&repository, &commit, "sample.bin"))
        .await
        .unwrap();
    assert!(matches!(
        file.history,
        LfsHistory::Lfs {
            payload_state: LfsPayloadState::Missing,
            payload_byte_length: None,
            ..
        }
    ));
    assert_eq!(file.worktree.state, LfsWorktreeState::Pointer);
    sample("repositoryLfsFileSchema", &file);
}

#[tokio::test]
async fn describes_ordinary_absent_and_unreadable_files() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    store(&repository, &hash, b"wrong size");
    let read = |commit: &str, path: &str| {
        let input = input(&repository, commit, path);
        let runner = Arc::clone(&repository.runner);
        async move { read_lfs_file(&*runner, &input).await }
    };

    let file = read(&commit, "sample.bin").await.unwrap();
    assert!(matches!(
        file.history,
        LfsHistory::Lfs {
            payload_state: LfsPayloadState::Invalid,
            payload_byte_length: Some(10),
            ..
        }
    ));
    sample("repositoryLfsFileSchema", &file);

    let file = read(&commit, ".gitattributes").await.unwrap();
    assert!(!file.tracked);
    let byte_length = ATTRIBUTES.len() as u64;
    assert_eq!(file.history, LfsHistory::Regular { byte_length });
    assert_eq!(file.worktree.state, LfsWorktreeState::Materialized);
    sample("repositoryLfsFileSchema", &file);

    let file = read(&commit, "absent/file.bin").await.unwrap();
    assert!(file.tracked, "the attributes apply to paths that do not exist too");
    assert_eq!(file.history, LfsHistory::Missing);
    assert_eq!(file.worktree.state, LfsWorktreeState::Missing);
    sample("repositoryLfsFileSchema", &file);

    repository.write("sample.bin", vec![1_u8; 5_000]);
    let large = repository
        .commit_file("folder/large.txt", vec![b'a'; 2_000], "large")
        .await;
    let file = read(&commit, "sample.bin").await.unwrap();
    assert_eq!(
        file.worktree,
        LfsWorktree {
            state: LfsWorktreeState::Materialized,
            byte_length: Some(5_000)
        }
    );
    assert_eq!(
        read(&large, "folder/large.txt").await.unwrap().history,
        LfsHistory::Regular { byte_length: 2_000 }
    );

    let error = read(&large, "folder").await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<LfsPathError>().unwrap().0,
        "The selected historical path is not a file."
    );
    for path in ["", "/sample.bin", "folder/", "a//b", "a/../b", "./a", "a\0b"] {
        let error = read(&commit, path).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "The LFS path is not a normalized repository-relative file.",
            "{path:?}"
        );
        assert!(error.downcast_ref::<LfsPathError>().is_some());
    }
    let error = read(&"0".repeat(40), "sample.bin").await.unwrap_err();
    assert!(error.downcast_ref::<LfsRevisionNotFoundError>().is_some());

    let mut bare = input(&repository, &commit, "sample.bin");
    bare.cwd = repository.git_dir();
    bare.worktree_path = None;
    let file = read_lfs_file(&*repository.runner, &bare).await.unwrap();
    assert_eq!(
        file.worktree,
        LfsWorktree {
            state: LfsWorktreeState::Unavailable,
            byte_length: None
        }
    );
    sample("repositoryLfsFileSchema", &file);
}

#[cfg(unix)]
#[tokio::test]
async fn never_reads_the_working_file_through_a_link() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let (commit, _) = commit_pointer(&repository, b"payload").await;
    let working = repository.path.join("sample.bin");
    let state = || async {
        read_lfs_file(&*repository.runner, &input(&repository, &commit, "sample.bin"))
            .await
            .unwrap()
            .worktree
            .state
    };
    std::fs::rename(&working, repository.path.join("moved")).unwrap();
    // A link or a folder is there, so nothing is missing: it is only not the LFS file.
    symlink("moved", &working).unwrap();
    assert_eq!(state().await, LfsWorktreeState::NotLfs);
    std::fs::remove_file(&working).unwrap();
    std::fs::create_dir(&working).unwrap();
    assert_eq!(state().await, LfsWorktreeState::NotLfs);
    std::fs::remove_dir(&working).unwrap();
    assert_eq!(state().await, LfsWorktreeState::Missing);
    std::fs::rename(repository.path.join("moved"), repository.sibling("outside")).unwrap();
    symlink(repository.sibling("outside"), &working).unwrap();
    assert_eq!(state().await, LfsWorktreeState::Unavailable);
}

#[tokio::test]
async fn tells_a_deleted_working_file_from_one_that_cannot_be_read_safely() {
    let repository = TempRepo::init().await;
    let (pointer, _) = pointer_for(b"payload");
    repository.write(".gitattributes", ATTRIBUTES);
    repository.write("folder/sample.bin", &pointer);
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "LFS file"]).await;
    let commit = repository.head().await;
    let worktree = || async {
        let file = read_lfs_file(&*repository.runner, &input(&repository, &commit, "folder/sample.bin"))
            .await
            .unwrap();
        sample("repositoryLfsFileSchema", &file);
        assert_eq!(
            file.worktree.byte_length.is_some(),
            file.worktree.state == LfsWorktreeState::Pointer
        );
        file.worktree.state
    };
    let folder = repository.path.join("folder");
    let working = folder.join("sample.bin");
    assert_eq!(worktree().await, LfsWorktreeState::Pointer);
    std::fs::remove_file(&working).unwrap();
    assert_eq!(worktree().await, LfsWorktreeState::Missing);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // The link itself exists but leads nowhere, so there is no file to resolve.
        symlink("absent", &working).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Unavailable);
        std::fs::remove_file(&working).unwrap();
        symlink("sample.bin", &working).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Unavailable, "a link loop");
        std::fs::remove_dir_all(&folder).unwrap();

        // Through a directory link: dangling, leaving the tree, and staying inside it.
        symlink("absent", &folder).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Unavailable);
        std::fs::remove_file(&folder).unwrap();
        let outside = repository.sibling("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, &folder).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Unavailable);
        std::fs::write(outside.join("sample.bin"), &pointer).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Unavailable);
        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(repository.path.join("real")).unwrap();
        symlink("real", &folder).unwrap();
        assert_eq!(worktree().await, LfsWorktreeState::Missing);
        std::fs::remove_file(&folder).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::remove_dir_all(&folder).unwrap();

    assert_eq!(worktree().await, LfsWorktreeState::Missing);
    repository.write("folder", "a file in place of the directory");
    assert_eq!(worktree().await, LfsWorktreeState::Missing);
}

#[tokio::test]
async fn a_linked_worktree_reads_the_payloads_its_repository_cached() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", &linked.to_string_lossy()])
        .await;
    let mut input = input(&repository, &commit, "sample.bin");
    input.cwd = linked.clone();
    input.worktree_path = Some(linked.clone());
    let read = || async {
        match read_lfs_file(&*repository.runner, &input).await.unwrap().history {
            LfsHistory::Lfs {
                pointer, payload_state, ..
            } => (pointer, payload_state),
            other => panic!("a pointer, not {other:?}"),
        }
    };
    // Git LFS keeps nothing in the worktree's own Git directory.
    let private = object_path(&repository.git_dir().join("worktrees/linked/lfs/objects"), &hash);
    std::fs::create_dir_all(private.parent().unwrap()).unwrap();
    std::fs::write(&private, "payload").unwrap();
    assert_eq!(read().await.1, LfsPayloadState::Missing);

    let cached = store(&repository, &hash, b"payload");
    let (pointer, state) = read().await;
    assert_eq!(state, LfsPayloadState::Available);
    assert_eq!(
        locate_payload(&*repository.runner, &linked, &pointer).await.unwrap(),
        Some(LfsPayload {
            path: cached,
            byte_length: 7
        })
    );
}

#[tokio::test]
async fn resolves_default_and_configured_storage_like_git_lfs() {
    let Some(runner) = installed_lfs_runner("the storage directory comparison").await else {
        return;
    };
    let repository = TempRepo::with_commit().await;
    let library = TempRepo::with_commit().await;
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            &library.path.to_string_lossy(),
            "module",
        ])
        .await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", &linked.to_string_lossy()])
        .await;
    let bare = TempRepo::init_bare().await;
    let mut layouts = vec![
        repository.path.clone(),
        linked,
        repository.path.join("module"),
        bare.path.clone(),
    ];
    #[cfg(unix)]
    {
        // Git LFS resolves links in the Git directory before it applies `..`.
        let alias = library.sibling("nested/alias");
        std::fs::create_dir(library.sibling("nested")).unwrap();
        std::os::unix::fs::symlink(&library.path, &alias).unwrap();
        layouts.push(alias);
        let moved = TempRepo::with_commit().await;
        let target = moved.sibling("elsewhere/deep/git");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::rename(moved.git_dir(), &target).unwrap();
        std::os::unix::fs::symlink(&target, moved.git_dir()).unwrap();
        layouts.push(moved.path.clone());
        compare_storage(&runner, &layouts, &repository.sibling("cache")).await;
    }
    #[cfg(not(unix))]
    compare_storage(&runner, &layouts, &repository.sibling("cache")).await;
}

async fn compare_storage(runner: &dyn GitRun, layouts: &[PathBuf], absolute: &Path) {
    let absolute = absolute.to_string_lossy();
    let detour = format!("{absolute}/../other");
    for value in [
        // Without a configured value.
        None,
        Some("cache"),
        Some("cache/"),
        Some("a/./b/../c"),
        Some("."),
        Some(".."),
        Some("../cache"),
        Some("../../cache"),
        Some("~/cache"),
        Some(" spaced "),
        Some(&absolute),
        Some(&detour),
    ] {
        for cwd in layouts {
            let run = |args: Vec<String>| async move { runner.run(&args, RunOptions::new(cwd)).await };
            if let Some(value) = value {
                run(git_args!["config", "lfs.storage", value]).await.unwrap();
            }
            let output = run(git_args!["lfs", "env"]).await.unwrap().text();
            let media = output
                .lines()
                .find_map(|line| line.strip_prefix("LocalMediaDir="))
                .unwrap();
            let resolved = resolve_storage(runner, cwd).await.unwrap();
            assert_eq!(
                resolved.as_deref(),
                Some(Path::new(media)),
                "{value:?} in {}",
                cwd.display()
            );
        }
    }
}

#[tokio::test]
async fn saving_a_file_named_push_is_a_download() {
    let repository = TempRepo::init().await;
    repository
        .git(&["remote", "add", "origin", "https://example.test/one.git"])
        .await;
    let (pointer, hash) = pointer_for(b"payload");
    let commit = repository.commit_file("push", pointer, "LFS file").await;
    let object = object_path(&repository.git_dir().join("lfs/objects"), &hash);
    let runner = FakeLfs::new(&repository, move |args, _| {
        if args[0] == "smudge" {
            assert_eq!(args.last().unwrap(), "push");
            std::fs::create_dir_all(object.parent().unwrap()).unwrap();
            std::fs::write(&object, "payload").unwrap();
        }
        succeed("git-lfs/3.8.0 (test)\n")
    });
    let handle = Handle::new();
    save_lfs_payload(
        &runner,
        &save_input(&repository, &commit, "push"),
        &repository.sibling("saved"),
        &handle,
    )
    .await
    .unwrap();
    assert_eq!(handle.reported()[0].phase, "Downloading LFS objects");
    assert!(handle
        .reported()
        .iter()
        .all(|progress| progress.phase != "Uploading LFS objects"));
}

#[tokio::test]
async fn refuses_destinations_that_are_unsafe_to_write() {
    const REPOSITORY: &str = "Save the historical payload outside the working tree and Git directory.";
    const REGULAR: &str = "Choose a regular destination without symbolic or hard links.";
    const INVALID: &str = "Choose a valid absolute destination for the LFS payload.";
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    store(&repository, &hash, b"payload");
    std::fs::create_dir(repository.sibling("directory")).unwrap();
    let existing = repository.sibling("existing");
    std::fs::write(&existing, "kept").unwrap();
    std::fs::hard_link(&existing, repository.sibling("second-name")).unwrap();
    let mut refused = vec![
        (PathBuf::from("relative.bin"), INVALID),
        (repository.sibling("nul\0.bin"), INVALID),
        (repository.root.path().join("a".repeat(32_768)), INVALID),
        (repository.path.join("sample.bin"), REPOSITORY),
        (repository.path.join("new.bin"), REPOSITORY),
        (repository.git_dir().join("config"), REPOSITORY),
        (repository.sibling("directory/../repository/new.bin"), REPOSITORY),
        (repository.sibling("directory"), REGULAR),
        (repository.sibling("directory/.."), REGULAR),
        (existing.clone(), REGULAR),
    ];
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("absent", repository.sibling("link")).unwrap();
        symlink(&repository.path, repository.sibling("alias")).unwrap();
        refused.push((repository.sibling("link"), REGULAR));
        refused.push((repository.sibling("alias/new.bin"), REPOSITORY));
    }
    let before = entries(repository.root.path());
    for (destination, message) in refused {
        let error = save(&repository, &commit, &destination).await.unwrap_err();
        assert_eq!(payload_message(&error), message, "{}", destination.display());
    }
    assert!(save(&repository, &commit, &repository.sibling("absent/file"))
        .await
        .unwrap_err()
        .is_not_found());
    assert_eq!(std::fs::read(&existing).unwrap(), b"kept");
    assert_eq!(entries(repository.root.path()), before);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn replaces_an_existing_file_and_saves_an_empty_payload() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"").await;
    store(&repository, &hash, b"");
    let destination = repository.sibling("saved.bin");
    std::fs::write(&destination, "previous content").unwrap();
    let handle = Handle::new();
    let saved = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, "sample.bin"),
        &destination,
        &handle,
    )
    .await
    .unwrap();
    assert_eq!(saved.byte_length, 0);
    assert_eq!(handle.percents(), [0, 100]);
    assert_eq!(std::fs::read(&destination).unwrap(), b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&destination).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_payload_that_fails_a_check_never_reaches_the_destination() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    let destination = repository.sibling("saved.bin");
    store(&repository, &hash, b"corrupt");
    let error = save(&repository, &commit, &destination).await.unwrap_err();
    assert_eq!(
        payload_message(&error),
        "The local LFS object failed its SHA-256 check."
    );
    store(&repository, &hash, b"too long for it");
    let error = save(&repository, &commit, &destination).await.unwrap_err();
    assert_eq!(
        payload_message(&error),
        "The local LFS object is missing or does not match the pointer size."
    );
    let error = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, ".gitattributes"),
        &destination,
        &Handle::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        payload_message(&error),
        "The selected historical file is not a Git LFS pointer."
    );
    assert_eq!(entries(repository.root.path()), ["repository"]);
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_a_destination_directory_that_is_replaced_during_the_copy() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    store(&repository, &hash, b"payload");
    let (chosen, moved, other) = (
        repository.sibling("chosen"),
        repository.sibling("moved"),
        repository.sibling("other"),
    );
    std::fs::create_dir(&chosen).unwrap();
    std::fs::create_dir(&other).unwrap();
    let handle = {
        let (chosen, moved, other) = (chosen.clone(), moved.clone(), other.clone());
        Handle::reacting(move |progress, _| {
            if progress.percent == Some(100) {
                std::fs::rename(&chosen, &moved).unwrap();
                std::os::unix::fs::symlink(&other, &chosen).unwrap();
            }
        })
    };
    let error = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, "sample.bin"),
        &chosen.join("saved.bin"),
        &handle,
    )
    .await
    .unwrap_err();
    assert_eq!(
        payload_message(&error),
        "The destination directory changed during retrieval."
    );
    assert!(entries(&other).is_empty());
    assert!(!moved.join("saved.bin").exists());
}

#[tokio::test]
async fn a_cancelled_save_starts_no_retrieval() {
    let repository = TempRepo::init().await;
    let (commit, _) = commit_pointer(&repository, b"payload").await;
    let handle = Handle::new();
    handle.token.cancel();
    let error = save_lfs_payload(
        &*repository.runner,
        &save_input(&repository, &commit, "sample.bin"),
        &repository.sibling("saved.bin"),
        &handle,
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());
    assert!(handle.reported().is_empty());
}

#[tokio::test]
async fn retrieves_a_missing_object_through_the_selected_remote_only() {
    let repository = TempRepo::init().await;
    let (commit, hash) = commit_pointer(&repository, b"payload").await;
    let destination = repository.sibling("saved.bin");
    let input = save_input(&repository, &commit, "sample.bin");

    let unavailable = FakeLfs::new(&repository, |_, _| Err(GitError::Spawn.into()));
    let error = save_lfs_payload(&unavailable, &input, &destination, &Handle::new())
        .await
        .unwrap_err();
    assert_eq!(payload_message(&error), "Install Git LFS to retrieve this payload.");

    let object = object_path(&repository.git_dir().join("lfs/objects"), &hash);
    let runner = FakeLfs::new(&repository, move |args, _| {
        if args[0] == "smudge" {
            std::fs::create_dir_all(object.parent().unwrap()).unwrap();
            std::fs::write(&object, "payload").unwrap();
        }
        succeed("git-lfs/3.8.0 (test)\n")
    });
    let error = save_lfs_payload(&runner, &input, &destination, &Handle::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.as_expected().unwrap().message,
        "Configure a remote to retrieve the missing LFS payload."
    );
    repository
        .git(&["remote", "add", "origin", "https://example.test/one.git"])
        .await;
    repository
        .git(&["remote", "add", "mirror", "https://example.test/two.git"])
        .await;
    let selected = LfsSaveInput {
        remote: Some("unknown".to_owned()),
        ..input.clone()
    };
    assert!(save_lfs_payload(&runner, &selected, &destination, &Handle::new())
        .await
        .unwrap_err()
        .is_expected());

    let selected = LfsSaveInput {
        remote: Some("mirror".to_owned()),
        ..input
    };
    let handle = Handle::new();
    save_lfs_payload(&runner, &selected, &destination, &handle)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
    let phases: Vec<String> = handle.reported().into_iter().map(|progress| progress.phase).collect();
    assert_eq!(phases.first().unwrap(), "Downloading LFS objects");
    assert_eq!(phases.last().unwrap(), "Retrieving LFS payload");

    let calls = runner.calls();
    let (args, options) = calls
        .iter()
        .find(|(args, _)| lfs_command(args).is_some_and(|command| command[0] == "smudge"))
        .unwrap();
    assert_eq!(args[0], "-c");
    let hooks = args[1].strip_prefix("core.hooksPath=").unwrap();
    assert!(
        !Path::new(hooks).exists(),
        "the private directory is removed afterwards"
    );
    assert_eq!(
        args[2..],
        git_args![
            "-c",
            "remote.lfsdefault=mirror",
            "-c",
            "lfs.remote.autodetect=false",
            "-c",
            "lfs.remote.searchall=false",
            "-c",
            "lfs.fetchinclude=",
            "-c",
            "lfs.fetchexclude=",
            "-c",
            "lfs.skipdownloaderrors=false",
            "lfs",
            "smudge",
            "--",
            "sample.bin"
        ]
    );
    assert!(options.discard_stdout);
    assert_eq!(options.authentication, crate::git::AuthPolicy::Prompt);
    assert_eq!(options.timeout_ms, Some(1_800_000));
    assert_eq!(options.stdin.as_deref(), Some(pointer_for(b"payload").0.as_bytes()));
    let names: Vec<&str> = options.env.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["GIT_LFS_SKIP_SMUDGE", "GIT_LFS_PROGRESS", "GIT_LFS_FORCE_PROGRESS"]
    );
    assert_eq!(options.env[0].1, "0");
}

#[tokio::test]
async fn reads_the_version_of_the_installed_tool() {
    let repository = TempRepo::init().await;
    for (output, version) in [
        ("git-lfs/3.7.1 (GitHub; linux amd64)\n", Some("3.7.1")),
        ("a custom build\n", Some("a custom build")),
        ("\n", None),
    ] {
        let runner = FakeLfs::new(&repository, move |_, _| succeed(output));
        assert_eq!(
            probe_git_lfs(&runner, &repository.path).await,
            GitLfsTool {
                available: true,
                version: version.map(str::to_owned)
            }
        );
    }
    let long = format!("git-lfs/{}", "9".repeat(300));
    let runner = FakeLfs::new(&repository, move |_, _| succeed(&long));
    let tool = probe_git_lfs(&runner, &repository.path).await;
    assert_eq!(tool.version.unwrap().len(), 256);
}

/// Runs until its token is cancelled.
struct Endless;

#[async_trait]
impl GitRun for Endless {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, _args: &[String], options: RunOptions) -> Result<CommandResult> {
        options
            .cancel
            .expect("a signalled command has a token")
            .cancelled()
            .await;
        Err(GitError::Cancelled.into())
    }

    async fn version(&self) -> Result<GitVersion> {
        unreachable!("not asked for")
    }
}

#[tokio::test(start_paused = true)]
async fn a_signalled_runner_stops_on_either_signal() {
    let run = |runner: SignalledRunner<'static>, own: Option<CancellationToken>| async move {
        runner
            .run(&git_args!["status"], RunOptions::new("/fixture").cancel(own))
            .await
            .unwrap_err()
    };
    let later = |token: &CancellationToken| {
        let token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            token.cancel();
        });
    };
    let (outer, own) = (CancellationToken::new(), CancellationToken::new());
    later(&outer);
    assert!(run(SignalledRunner::until(&Endless, &outer), Some(own.clone()))
        .await
        .is_cancelled());
    assert!(!own.is_cancelled(), "the caller's other work goes on");
    // Already signalled.
    assert!(run(SignalledRunner::until(&Endless, &outer), None).await.is_cancelled());

    let outer = CancellationToken::new();
    later(&own);
    assert!(run(SignalledRunner::until(&Endless, &outer), Some(own))
        .await
        .is_cancelled());
    assert!(!outer.is_cancelled());

    // One deadline covers every command of the runner.
    let started = Instant::now();
    let runner = SignalledRunner::within(&Endless, Duration::from_secs(10));
    let options = || RunOptions::new("/fixture");
    assert!(runner.run(&[], options()).await.unwrap_err().is_cancelled());
    assert!(runner.run(&[], options()).await.unwrap_err().is_cancelled());
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(11));
}

#[test]
fn requests_follow_the_contract() {
    let id = repository_id();
    let commit = "a".repeat(40);
    let accepted = json!({ "id": id, "commitId": commit, "path": "a/b.bin" });
    let request: RepositoryLfsFileRequest = serde_json::from_value(accepted.clone()).unwrap();
    assert!(request.validate().is_ok());
    sample("repositoryLfsFileRequestSchema", &request);
    let initialization: RepositoryLfsInitializationRequest = serde_json::from_value(json!({ "id": id })).unwrap();
    assert!(initialization.validate().is_ok());
    sample("repositoryLfsInitializationRequestSchema", &initialization);
    let mut request: RepositoryLfsSaveRequest = serde_json::from_value(accepted).unwrap();
    assert!(request.validate().is_ok());
    sample("repositoryLfsSaveRequestSchema", &request);
    request.remote = Some("origin".to_owned());
    assert!(request.validate().is_ok());
    sample("repositoryLfsSaveRequestSchema", &request);

    let valid = |change: fn(&mut RepositoryLfsSaveRequest)| {
        let mut changed = request.clone();
        change(&mut changed);
        changed.validate().is_ok()
    };
    assert!(!valid(|request| request.id.push('0')));
    assert!(!valid(|request| request.commit_id = "HEAD".to_owned()));
    assert!(!valid(|request| request.path = String::new()));
    assert!(!valid(|request| request.path = "../outside".to_owned()));
    assert!(!valid(|request| request.remote = Some(String::new())));
    assert!(!valid(|request| request.remote = Some("r".repeat(257))));
    let null = json!({ "id": id, "commitId": commit, "path": "a", "remote": null });
    assert!(serde_json::from_value::<RepositoryLfsSaveRequest>(null).is_err());
}
