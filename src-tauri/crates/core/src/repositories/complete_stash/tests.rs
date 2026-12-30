use std::fs;

use super::super::staging::fixtures::Recorder;
use super::super::staging::WorkingChangeActionError;
use super::super::working_tree::{read_working_changes, ReadWorkingChangesInput};
use super::*;
use crate::testing::TempRepo;

async fn repository_with(files: &[&str]) -> TempRepo {
    let repository = TempRepo::init().await;
    repository.write(".gitignore", "*.ignored\n");
    for path in files {
        repository.write(path, format!("{path}\n"));
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository
}

async fn save_with(runner: &dyn GitRun, repository: &TempRepo, new_files: NewFiles) -> Result<String> {
    let id = format!("repo-{}", "c".repeat(64));
    let input = ReadWorkingChangesInput::new(id, repository.path.clone()).untracked(true);
    let changes = read_working_changes(&*repository.runner, input).await.unwrap();
    let input = CompleteStashInput {
        cwd: &repository.path,
        git_dir: &repository.git_dir(),
        changes: &changes,
        new_files,
        message: " everything ",
        cancel: &CancellationToken::new(),
    };
    save_complete_stash(runner, input).await
}

async fn save(repository: &TempRepo, new_files: NewFiles) -> Result<String> {
    save_with(&*repository.runner, repository, new_files).await
}

async fn status(repository: &TempRepo) -> String {
    repository.git(&["status", "--porcelain"]).await
}

async fn stashes(repository: &TempRepo) -> usize {
    repository.git(&["stash", "list"]).await.lines().count()
}

fn refusal(result: Result<String>) -> String {
    let error = result.expect_err("nothing is saved");
    error
        .downcast_ref::<WorkingChangeActionError>()
        .unwrap_or_else(|| panic!("an action error, not {error:?}"))
        .0
        .clone()
}

#[tokio::test]
async fn saves_what_was_renamed_deleted_and_copied_in_the_index() {
    for new_files in [NewFiles::Leave, NewFiles::Stage, NewFiles::Include] {
        let repository = repository_with(&["old", "gone", "dir/removed", "origin", "edited"]).await;
        repository.git(&["config", "status.renames", "copies"]).await;
        repository.git(&["mv", "old", "new"]).await;
        repository.git(&["rm", "--quiet", "dir/removed"]).await;
        fs::remove_file(repository.path.join("gone")).unwrap();
        repository.write("copy", "origin\n");
        repository.write("origin", "origin\nmore\n");
        repository.git(&["add", "copy", "origin"]).await;
        repository.write("edited", "edited again\n");
        repository.write("untracked", "untracked\n");
        let before = status(&repository).await;

        let stash = save(&repository, new_files).await.unwrap();
        assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, stash);
        assert_eq!(
            repository.git(&["stash", "list", "--format=%gs"]).await,
            "On main: everything"
        );
        let left = if new_files == NewFiles::Leave {
            "?? untracked"
        } else {
            ""
        };
        assert_eq!(status(&repository).await, left, "{new_files:?}");
        for path in ["old", "gone", "dir/removed", "origin", "edited"] {
            assert_eq!(repository.read(path), format!("{path}\n"));
        }

        repository.git(&["stash", "apply", "--quiet", "--index", &stash]).await;
        let restored = status(&repository).await;
        if new_files == NewFiles::Stage {
            assert_eq!(restored, before.replace("?? untracked", "A  untracked"));
        } else {
            assert_eq!(restored, before);
        }
        assert_eq!(repository.read("untracked"), "untracked\n");
    }
}

/// Together the names are longer than a command line may be.
#[tokio::test]
async fn saves_more_names_than_a_command_line_holds() {
    let repository = repository_with(&["tracked"]).await;
    // Git for Windows sees no path beyond 260 characters, and a command line there is shorter.
    let part = "n".repeat(if cfg!(windows) { 35 } else { 200 });
    let folder = format!("{part}/{part}/{part}/{part}");
    let count = 3_000;
    for index in 0..count {
        repository.write(&format!("{folder}/{index}"), "new\n");
    }
    repository.write("tracked", "changed\n");
    let stash = save(&repository, NewFiles::Stage).await.unwrap();
    assert_eq!(status(&repository).await, "");
    let saved = repository
        .git(&["diff-tree", "--shortstat", &format!("{stash}^1"), &stash])
        .await;
    assert!(
        saved.trim().starts_with(&format!("{} files changed", count + 1)),
        "{saved}"
    );
}

/// Git would delete them to put the committed file back, and the stash would not have them.
#[tokio::test]
async fn refuses_while_an_unsaved_file_is_in_the_place_of_a_deleted_one() {
    let refused = |name: &str| {
        format!(
            "{name} is in the place of a deleted file, and a stash could not give it back. Nothing was saved. \
             Move it elsewhere first."
        )
    };
    for staged in [false, true] {
        for (inside, new_files) in [
            ("file/deep/mine", NewFiles::Leave),
            ("file/deep/mine", NewFiles::Include),
            ("file/deep/mine.ignored", NewFiles::Leave),
            ("file/deep/mine.ignored", NewFiles::Include),
            ("file/deep/mine.ignored", NewFiles::Stage),
        ] {
            // Git gives an untracked file back when the deletion is staged.
            if staged && (inside, new_files) == ("file/deep/mine", NewFiles::Include) {
                continue;
            }
            let repository = repository_with(&["file", "other"]).await;
            repository.git(&["rm", "--quiet", "file"]).await;
            if !staged {
                repository.git(&["reset", "--quiet"]).await;
            }
            repository.write(inside, "mine\n");
            repository.write("other", "changed\n");
            let before = status(&repository).await;
            let message = refusal(save(&repository, new_files).await);
            assert_eq!(message, refused(&format!("'{inside}'")));
            assert_eq!(status(&repository).await, before);
            assert_eq!(repository.read(inside), "mine\n");
            assert_eq!(stashes(&repository).await, 0);
        }

        let repository = repository_with(&["folder/a", "folder/b"]).await;
        repository.git(&["rm", "--quiet", "-r", "folder"]).await;
        if !staged {
            repository.git(&["reset", "--quiet"]).await;
        }
        repository.write("folder", "mine\n");
        assert_eq!(refusal(save(&repository, NewFiles::Leave).await), refused("'folder'"));
        assert_eq!(repository.read("folder"), "mine\n");
        // Saved with the others, it is not in the way.
        let stash = save(&repository, NewFiles::Include).await.unwrap();
        assert_eq!(repository.git(&["show", &format!("{stash}^3:folder")]).await, "mine");
        assert_eq!(status(&repository).await, "");
    }
}

/// An empty folder, and new text under the name of the deleted file, are no reason to refuse.
#[tokio::test]
async fn saves_what_is_in_a_file_that_was_removed_from_the_index() {
    let repository = repository_with(&["file", "other"]).await;
    repository.git(&["rm", "--quiet", "--cached", "file"]).await;
    repository.write("file", "mine\n");
    fs::remove_file(repository.path.join("other")).unwrap();
    fs::create_dir(repository.path.join("other")).unwrap();
    let stash = save(&repository, NewFiles::Leave).await.unwrap();
    assert_eq!(repository.git(&["show", &format!("{stash}:file")]).await, "mine");
    assert_eq!(status(&repository).await, "");
}

#[tokio::test]
async fn leaves_an_edit_git_was_told_to_ignore_where_it_is() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let repository = repository_with(&["file", "hidden"]).await;
        repository.git(&["update-index", mark, "hidden"]).await;
        repository.write("hidden", "mine\n");
        repository.write("file", "changed\n");
        save(&repository, NewFiles::Leave).await.unwrap();
        assert_eq!(repository.read("hidden"), "mine\n", "{mark}");
        assert_eq!(repository.read("file"), "file\n");
        assert_eq!(status(&repository).await, "");
    }
}

#[tokio::test]
async fn a_save_that_fails_leaves_new_files_unstaged() {
    let repository = repository_with(&["file"]).await;
    repository.write("file", "changed\n");
    repository.write("new[1]", "new\n");
    let before = status(&repository).await;
    let broken = repository.git_dir().join("refs/stash.lock");
    fs::create_dir_all(broken.parent().unwrap()).unwrap();
    fs::write(&broken, "").unwrap();
    let error = save(&repository, NewFiles::Stage).await.unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    fs::remove_file(broken).unwrap();
    assert_eq!(status(&repository).await, before);
    assert_eq!(repository.read("file"), "changed\n");
}

/// Something else took the changes back after they were read.
#[tokio::test]
async fn nothing_to_save_is_not_reported_as_an_older_stash() {
    let repository = repository_with(&["file"]).await;
    repository.write("file", "older\n");
    save(&repository, NewFiles::Leave).await.unwrap();
    repository.write("file", "changed\n");
    let path = repository.path.join("file");
    let recorder = Recorder::before(&repository, move |command| {
        if command == "stash" {
            fs::write(&path, "file\n").unwrap();
        }
    });
    let message = refusal(save_with(&recorder, &repository, NewFiles::Leave).await);
    assert_eq!(message, "There are no local changes to stash.");
    assert_eq!(stashes(&repository).await, 1);
}
