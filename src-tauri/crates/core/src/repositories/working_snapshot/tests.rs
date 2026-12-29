use std::path::Path;

use sha2::{Digest, Sha256};

use super::*;
use crate::ipc::validate::is_snapshot;
use crate::repositories::working_tree::{read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChanges};
use crate::testing::{temporary_directory, TempRepo};

fn repository_id() -> String {
    format!("repo-{}", "f".repeat(64))
}

async fn read_everything(repository: &TempRepo) -> RepositoryWorkingChanges {
    read_working_changes(
        &*repository.runner,
        ReadWorkingChangesInput::new(repository_id(), &repository.path)
            .untracked(true)
            .ignored(true),
    )
    .await
    .unwrap()
}

fn sha256(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn octal_mode(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{:o}", std::fs::symlink_metadata(path).unwrap().mode())
}

fn change(area: RepositoryWorkingChangeArea, path: &str) -> RepositoryWorkingChange {
    RepositoryWorkingChange {
        area,
        status: RepositoryWorkingChangeStatus::Untracked,
        status_code: '?',
        index_status: '?',
        worktree_status: '?',
        path: path.to_owned(),
        previous_path: None,
        similarity: None,
        old_mode: None,
        new_mode: None,
        old_object_id: None,
        new_object_id: None,
        nested_repository: false,
    }
}

/// The token of an untracked regular file, written out independently of the implementation.
#[cfg(unix)]
fn expected_untracked_token(path: &str, mode: &str, content: &[u8]) -> String {
    let json_path = serde_json::to_string(path).unwrap();
    sha256(format!(
        concat!(
            r#"{{"target":{{"area":"untracked","path":{path},"previousPath":null}},"#,
            r#""change":{{"status":"untracked","statusCode":"?","indexStatus":"?","worktreeStatus":"?","#,
            r#""path":{path},"previousPath":null,"similarity":null,"oldMode":null,"newMode":null,"#,
            r#""oldObjectId":null,"newObjectId":null}},"#,
            r#""files":[{{"path":{path},"kind":"file","mode":"{mode}","size":{size},"content":"{content}"}}]}}"#
        ),
        path = json_path,
        mode = mode,
        size = content.len(),
        content = sha256(content),
    ))
}

#[tokio::test]
async fn issues_a_distinct_stable_token_for_each_area_of_a_renamed_untracked_and_ignored_tree() {
    let repository = TempRepo::init().await;
    repository.write("old name.txt", "base\n");
    repository.write(".gitignore", "*.cache\n");
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository.git(&["mv", "old name.txt", "new name.txt"]).await;
    repository.write("new name.txt", "changed\n");
    repository.write("untracked.txt", "new\n");
    repository.write("ignored.cache", "cached\n");
    let full = read_everything(&repository).await;

    let mut tokens = Vec::new();
    for area in [
        RepositoryWorkingChangeArea::Staged,
        RepositoryWorkingChangeArea::Unstaged,
        RepositoryWorkingChangeArea::Untracked,
        RepositoryWorkingChangeArea::Ignored,
    ] {
        let change = &full.area(area)[0];
        let target = change.target();
        let token = create_working_snapshot(&repository.path, &target, change)
            .await
            .unwrap();
        assert!(is_snapshot(&token), "{token}");
        assert_eq!(
            create_working_snapshot(&repository.path, &target, change)
                .await
                .unwrap(),
            token
        );
        if matches!(
            area,
            RepositoryWorkingChangeArea::Staged | RepositoryWorkingChangeArea::Unstaged
        ) {
            assert_eq!(change.previous_path.as_deref(), Some("old name.txt"));
        }
        tokens.push(token);
    }
    // The staged and unstaged sides of the same rename are different reviews.
    tokens.sort_unstable();
    tokens.dedup();
    assert_eq!(tokens.len(), 4);
    crate::testing::contract::sample("repositoryDiffSnapshotSchema", &tokens[0]);

    #[cfg(unix)]
    {
        set_mode(&repository.path.join("untracked.txt"), 0o644);
        let untracked = &full.untracked[0];
        assert_eq!(untracked.path, "untracked.txt");
        assert_eq!(
            create_working_snapshot(&repository.path, &untracked.target(), untracked)
                .await
                .unwrap(),
            expected_untracked_token("untracked.txt", "100644", b"new\n")
        );
    }
}

/// Tokens the original backend issued for this fixture: the review a user confirmed stays valid
/// across implementations, and any accidental change of the token's composition shows up here.
#[cfg(unix)]
#[tokio::test]
async fn matches_reference_tokens_for_a_fixed_tree() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::write(root.join("new name.txt"), "changed\n").unwrap();
    set_mode(&root.join("new name.txt"), 0o755);
    std::fs::write(root.join("binary.bin"), [0u8, 1, 2, 255, 254]).unwrap();
    set_mode(&root.join("binary.bin"), 0o644);
    std::os::unix::fs::symlink("new name.txt", root.join("link")).unwrap();

    let renamed = RepositoryWorkingChange {
        area: RepositoryWorkingChangeArea::Unstaged,
        status: RepositoryWorkingChangeStatus::Renamed,
        status_code: 'R',
        index_status: 'R',
        worktree_status: 'M',
        path: "new name.txt".into(),
        previous_path: Some("old \"quoted\"\n name.txt".into()),
        similarity: Some(87),
        old_mode: Some("100644".into()),
        new_mode: Some("100755".into()),
        old_object_id: Some("a".repeat(40)),
        new_object_id: None,
        nested_repository: false,
    };
    assert_eq!(
        create_working_snapshot(root, &renamed.target(), &renamed)
            .await
            .unwrap(),
        "4433b0593c4f4a3603ec55f8b18793194b3c61b198eb92fd8336e649fbf01af5"
    );

    let binary = change(RepositoryWorkingChangeArea::Untracked, "binary.bin");
    assert_eq!(
        create_working_snapshot(root, &binary.target(), &binary).await.unwrap(),
        "5ba9297c116f915e68ba3a4fe199a5878ea23accd41d18197b911004d4ee692e"
    );

    let deleted = RepositoryWorkingChange {
        area: RepositoryWorkingChangeArea::Staged,
        status: RepositoryWorkingChangeStatus::Deleted,
        status_code: 'D',
        index_status: 'D',
        worktree_status: '.',
        old_mode: Some("100644".into()),
        old_object_id: Some("c".repeat(40)),
        ..change(RepositoryWorkingChangeArea::Staged, "naïve/файл 日本語 😀.txt")
    };
    assert_eq!(
        create_working_snapshot(root, &deleted.target(), &deleted)
            .await
            .unwrap(),
        "04ff80afa486b47ceeda504e5f701860d72e76008b845ffc0f95e10b283b221f"
    );

    // The permission bits of a symbolic link differ between Linux and the BSD family.
    if cfg!(target_os = "linux") {
        let link = RepositoryWorkingChange {
            area: RepositoryWorkingChangeArea::Unstaged,
            status: RepositoryWorkingChangeStatus::TypeChanged,
            status_code: 'T',
            index_status: '.',
            worktree_status: 'T',
            old_mode: Some("100644".into()),
            new_mode: Some("120000".into()),
            old_object_id: Some("b".repeat(64)),
            ..change(RepositoryWorkingChangeArea::Unstaged, "link")
        };
        assert_eq!(
            create_working_snapshot(root, &link.target(), &link).await.unwrap(),
            "b60f4209a0394f8729c73a66f0c036e6fe8434415cd2ed37649480c9e7f3ed6c"
        );
    }
}

#[tokio::test]
async fn changes_with_the_bytes_type_mode_and_presence_of_the_file() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    let file = root.join("file.txt");
    let entry = change(RepositoryWorkingChangeArea::Untracked, "file.txt");
    let target = entry.target();
    let token = || async { create_working_snapshot(root, &target, &entry).await.unwrap() };

    let missing = token().await;
    std::fs::write(&file, "one\n").unwrap();
    let first = token().await;
    assert_ne!(first, missing);
    // Same size, different bytes: the status record and the file size alone would not notice.
    std::fs::write(&file, "two\n").unwrap();
    let second = token().await;
    assert_ne!(second, first);
    std::fs::write(&file, "one\n").unwrap();
    assert_eq!(token().await, first);

    #[cfg(unix)]
    {
        let before = octal_mode(&file);
        set_mode(&file, 0o755);
        assert_ne!(octal_mode(&file), before);
        let executable = token().await;
        assert_ne!(executable, first);

        std::fs::remove_file(&file).unwrap();
        std::fs::write(root.join("target-a"), "a").unwrap();
        std::fs::write(root.join("target-b"), "b").unwrap();
        std::os::unix::fs::symlink("target-a", &file).unwrap();
        let link = token().await;
        assert_ne!(link, executable);
        // Retargeting a link to a name of the same length changes only the hashed target.
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("target-b", &file).unwrap();
        assert_ne!(token().await, link);
        // The link itself is examined, never the file it points to.
        let relinked = token().await;
        std::fs::write(root.join("target-b"), "rewritten").unwrap();
        assert_eq!(token().await, relinked);
        std::fs::remove_file(&file).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::remove_file(&file).unwrap();

    std::fs::create_dir(&file).unwrap();
    assert_ne!(token().await, missing);
    std::fs::remove_dir(&file).unwrap();
    assert_eq!(token().await, missing);
}

#[tokio::test]
async fn changes_with_the_status_record_and_with_the_selected_target() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::write(root.join("file.txt"), "one\n").unwrap();
    std::fs::write(root.join("other.txt"), "one\n").unwrap();
    let entry = RepositoryWorkingChange {
        status: RepositoryWorkingChangeStatus::Modified,
        status_code: 'M',
        index_status: '.',
        worktree_status: 'M',
        old_mode: Some("100644".into()),
        new_mode: Some("100644".into()),
        old_object_id: Some("a".repeat(40)),
        ..change(RepositoryWorkingChangeArea::Unstaged, "file.txt")
    };
    let base = create_working_snapshot(root, &entry.target(), &entry).await.unwrap();

    let variants = [
        RepositoryWorkingChange {
            status: RepositoryWorkingChangeStatus::TypeChanged,
            ..entry.clone()
        },
        RepositoryWorkingChange {
            status_code: 'T',
            ..entry.clone()
        },
        RepositoryWorkingChange {
            index_status: 'M',
            ..entry.clone()
        },
        RepositoryWorkingChange {
            worktree_status: 'T',
            ..entry.clone()
        },
        RepositoryWorkingChange {
            similarity: Some(100),
            ..entry.clone()
        },
        RepositoryWorkingChange {
            old_mode: Some("100755".into()),
            ..entry.clone()
        },
        RepositoryWorkingChange {
            new_mode: None,
            ..entry.clone()
        },
        RepositoryWorkingChange {
            old_object_id: Some("b".repeat(40)),
            ..entry.clone()
        },
        RepositoryWorkingChange {
            new_object_id: Some("a".repeat(40)),
            ..entry.clone()
        },
        RepositoryWorkingChange {
            previous_path: Some("other.txt".into()),
            ..entry.clone()
        },
        RepositoryWorkingChange {
            path: "other.txt".into(),
            ..entry.clone()
        },
    ];
    for variant in &variants {
        assert_ne!(
            create_working_snapshot(root, &entry.target(), variant).await.unwrap(),
            base,
            "{variant:?}"
        );
    }
    // The area of the status entry itself is not part of the token; the target's is.
    let other_area = RepositoryWorkingChange {
        area: RepositoryWorkingChangeArea::Staged,
        ..entry.clone()
    };
    assert_eq!(
        create_working_snapshot(root, &entry.target(), &other_area)
            .await
            .unwrap(),
        base
    );
    for target in [
        RepositoryWorkingChangeTarget {
            area: RepositoryWorkingChangeArea::Staged,
            ..entry.target()
        },
        RepositoryWorkingChangeTarget {
            path: "other.txt".into(),
            ..entry.target()
        },
        RepositoryWorkingChangeTarget {
            previous_path: Some("other.txt".into()),
            ..entry.target()
        },
    ] {
        assert_ne!(
            create_working_snapshot(root, &target, &entry).await.unwrap(),
            base,
            "{target:?}"
        );
    }
}

#[tokio::test]
async fn covers_both_paths_of_a_rename() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::write(root.join("new.txt"), "new\n").unwrap();
    let entry = RepositoryWorkingChange {
        previous_path: Some("old.txt".into()),
        ..change(RepositoryWorkingChangeArea::Unstaged, "new.txt")
    };
    let target = entry.target();
    let before = create_working_snapshot(root, &target, &entry).await.unwrap();
    // A file recreated at the old path is a different state of the rename.
    std::fs::write(root.join("old.txt"), "back\n").unwrap();
    let recreated = create_working_snapshot(root, &target, &entry).await.unwrap();
    assert_ne!(recreated, before);
    std::fs::write(root.join("new.txt"), "edited\n").unwrap();
    assert_ne!(create_working_snapshot(root, &target, &entry).await.unwrap(), recreated);
}

#[cfg(unix)]
#[tokio::test]
async fn lists_the_previous_path_first_and_a_repeated_path_once() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::write(root.join("same.txt"), "same\n").unwrap();
    set_mode(&root.join("same.txt"), 0o644);
    let entry = change(RepositoryWorkingChangeArea::Untracked, "same.txt");
    let repeated = RepositoryWorkingChangeTarget {
        previous_path: Some("same.txt".into()),
        ..entry.target()
    };
    let file = format!(
        r#"{{"path":"same.txt","kind":"file","mode":"100644","size":5,"content":"{}"}}"#,
        sha256("same\n")
    );
    let change_state = concat!(
        r#""change":{"status":"untracked","statusCode":"?","indexStatus":"?","worktreeStatus":"?","#,
        r#""path":"same.txt","previousPath":null,"similarity":null,"oldMode":null,"newMode":null,"#,
        r#""oldObjectId":null,"newObjectId":null}"#
    );
    assert_eq!(
        create_working_snapshot(root, &repeated, &entry).await.unwrap(),
        sha256(format!(
            r#"{{"target":{{"area":"untracked","path":"same.txt","previousPath":"same.txt"}},{change_state},"files":[{file}]}}"#
        ))
    );

    let renamed = RepositoryWorkingChangeTarget {
        previous_path: Some("gone.txt".into()),
        ..entry.target()
    };
    let missing = r#"{"path":"gone.txt","kind":"missing","mode":null,"size":null,"content":null}"#;
    assert_eq!(
        create_working_snapshot(root, &renamed, &entry).await.unwrap(),
        sha256(format!(
            r#"{{"target":{{"area":"untracked","path":"same.txt","previousPath":"gone.txt"}},{change_state},"files":[{missing},{file}]}}"#
        ))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fingerprints_a_submodule_directory_without_descending_into_it() {
    for state in ["untracked", "mixed", "renamed", "staged"] {
        let source = TempRepo::init().await;
        source.commit_file("tracked.txt", "base\n", "child").await;
        let parent = TempRepo::init().await;
        parent
            .git(&[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                "--",
                source.path.to_str().unwrap(),
                "module",
            ])
            .await;
        parent.git(&["commit", "--quiet", "-m", "parent"]).await;
        let child = parent.path.join("module");
        if state == "staged" {
            std::fs::write(child.join("tracked.txt"), "advanced\n").unwrap();
            parent.git_in(&child, &["add", "tracked.txt"]).await;
            parent
                .git_in(
                    &child,
                    &[
                        "-c",
                        "user.name=Test Author",
                        "-c",
                        "user.email=author@example.test",
                        "commit",
                        "--quiet",
                        "-m",
                        "advance child",
                    ],
                )
                .await;
            parent.git(&["add", "module"]).await;
        }
        std::fs::write(child.join("untracked.txt"), "new\n").unwrap();
        if state == "mixed" {
            std::fs::write(child.join("tracked.txt"), "changed\n").unwrap();
        }
        if state == "renamed" {
            parent.git(&["mv", "module", "renamed-module"]).await;
        }
        let path = if state == "renamed" { "renamed-module" } else { "module" };
        let full = read_everything(&parent).await;
        let change = full.unstaged.iter().find(|candidate| candidate.path == path).unwrap();
        assert_eq!(change.old_mode.as_deref(), Some("160000"));
        assert_eq!(change.new_mode.as_deref(), Some("160000"));

        let target = change.target();
        let token = create_working_snapshot(&parent.path, &target, change).await.unwrap();
        assert!(is_snapshot(&token));
        assert_eq!(
            create_working_snapshot(&parent.path, &target, change).await.unwrap(),
            token
        );

        // The directory entry itself is the only thing read: its type, mode and size.
        use std::os::unix::fs::MetadataExt;
        let details = std::fs::symlink_metadata(parent.path.join(path)).unwrap();
        let directory = format!(
            r#"{{"path":"{path}","kind":"directory","mode":"{:o}","size":{},"content":null}}"#,
            details.mode(),
            details.len()
        );
        let previous = match &change.previous_path {
            Some(previous) => {
                format!(r#"{{"path":"{previous}","kind":"missing","mode":null,"size":null,"content":null}},"#)
            }
            None => String::new(),
        };
        let state_json = format!(
            r#"{{"target":{},"change":{},"files":[{previous}{directory}]}}"#,
            serde_json::to_string(&target).unwrap(),
            serde_json::to_string(change)
                .unwrap()
                .replacen(r#""area":"unstaged","#, "", 1),
        );
        assert_eq!(token, sha256(state_json), "{state}");

        if state == "renamed" || state == "staged" {
            let staged = full.staged.iter().find(|candidate| candidate.path == path).unwrap();
            let staged_target = RepositoryWorkingChangeTarget {
                area: RepositoryWorkingChangeArea::Staged,
                ..target.clone()
            };
            let staged_token = create_working_snapshot(&parent.path, &staged_target, staged)
                .await
                .unwrap();
            assert!(is_snapshot(&staged_token));
            assert_ne!(staged_token, token);
        }
        assert_eq!(std::fs::read_to_string(child_path(&parent, path)).unwrap(), "new\n");
    }
}

#[cfg(unix)]
fn child_path(parent: &TempRepo, path: &str) -> std::path::PathBuf {
    parent.path.join(path).join("untracked.txt")
}

#[cfg(unix)]
#[tokio::test]
async fn examines_a_link_to_a_directory_itself_even_with_a_trailing_separator() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::create_dir(root.join("real")).unwrap();
    std::os::unix::fs::symlink("real", root.join("link")).unwrap();
    let details = std::fs::symlink_metadata(root.join("link")).unwrap();
    let entry = change(RepositoryWorkingChangeArea::Ignored, "link/");
    let token = create_working_snapshot(root, &entry.target(), &entry).await.unwrap();
    let expected_file = format!(
        r#"{{"path":"link/","kind":"symlink","mode":"{}","size":{},"content":"{}"}}"#,
        octal_mode(&root.join("link")),
        details.len(),
        sha256("real")
    );
    let expected = sha256(format!(
        concat!(
            r#"{{"target":{{"area":"ignored","path":"link/","previousPath":null}},"#,
            r#""change":{{"status":"untracked","statusCode":"?","indexStatus":"?","worktreeStatus":"?","#,
            r#""path":"link/","previousPath":null,"similarity":null,"oldMode":null,"newMode":null,"#,
            r#""oldObjectId":null,"newObjectId":null}},"files":[{file}]}}"#
        ),
        file = expected_file
    ));
    assert_eq!(token, expected);
}

#[tokio::test]
async fn a_path_below_a_file_or_below_a_missing_folder_is_a_missing_entry() {
    let directory = temporary_directory("git-workbench-working-snapshot-");
    let root = directory.path();
    std::fs::write(root.join("file.txt"), "one\n").unwrap();
    // The folder of a deleted file was replaced by a file. The original (and the first port) failed
    // here with "not a directory", which failed the whole diff of the deleted file.
    let entry = change(RepositoryWorkingChangeArea::Untracked, "file.txt/child.txt");
    let below_a_file = create_working_snapshot(root, &entry.target(), &entry).await.unwrap();
    assert!(is_snapshot(&below_a_file));

    // A missing parent directory is an ordinary missing entry.
    let absent = change(RepositoryWorkingChangeArea::Untracked, "no/such/file.txt");
    assert!(is_snapshot(
        &create_working_snapshot(root, &absent.target(), &absent).await.unwrap()
    ));

    // The token still tells the two states of the path apart: once the file is a folder again and
    // holds the child, the snapshot differs.
    std::fs::remove_file(root.join("file.txt")).unwrap();
    std::fs::create_dir(root.join("file.txt")).unwrap();
    std::fs::write(root.join("file.txt/child.txt"), "child\n").unwrap();
    let present = create_working_snapshot(root, &entry.target(), &entry).await.unwrap();
    assert_ne!(present, below_a_file);
}

#[test]
fn resolves_paths_lexically() {
    let cwd = Path::new("/work/tree");
    assert_eq!(resolve(cwd, "a/b.txt"), Path::new("/work/tree/a/b.txt"));
    assert_eq!(resolve(cwd, "dir/"), Path::new("/work/tree/dir"));
    assert_eq!(resolve(cwd, "./a//b/../c"), Path::new("/work/tree/a/c"));
    assert_eq!(resolve(cwd, "../../../../up"), Path::new("/up"));
    assert_eq!(resolve(cwd, ""), Path::new("/work/tree"));
    if cfg!(unix) {
        assert_eq!(resolve(cwd, "/absolute/file"), Path::new("/absolute/file"));
    }
}
