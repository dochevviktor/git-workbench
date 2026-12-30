use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};

use super::super::staging::fixtures::*;
use super::*;
use crate::error::{ErrorCode, GitCommandError};
use crate::git::CommandResult;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

async fn repository_with(files: &[(&str, &str)]) -> TempRepo {
    let repository = TempRepo::init().await;
    for (path, content) in files {
        repository.write(path, content);
    }
    commit_all(&repository).await;
    repository
}

async fn commit_all(repository: &TempRepo) {
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
}

async fn show(repository: &TempRepo, object: &str) -> String {
    String::from_utf8(blob(repository, object).await).unwrap()
}

async fn stash_count(repository: &TempRepo) -> usize {
    repository.git(&["stash", "list"]).await.lines().count()
}

async fn save(
    runner: &dyn GitRun,
    repository: &TempRepo,
    target: &Target,
    selection: &Selection,
    snapshot: &str,
    message: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    let input = PartialStashInput {
        repository_id: &repository_id(),
        cwd: &repository.path,
        git_dir: &repository.git_dir(),
        target,
        selection,
        snapshot,
        message,
        cancel,
    };
    save_partial_stash(runner, input).await
}

/// Reads the diff of a target and stashes a selection made in it.
async fn stash(repository: &TempRepo, target: &Target, selection: &Selection) -> Result<String> {
    let snapshot = diff_with(repository, target, selection.diff_options())
        .await
        .snapshot
        .unwrap();
    let cancel = CancellationToken::new();
    save(
        &*repository.runner,
        repository,
        target,
        selection,
        &snapshot,
        "message",
        &cancel,
    )
    .await
}

async fn stash_files(repository: &TempRepo, paths: &[&str], new: &[&str], include_untracked: bool) -> Result<String> {
    stash_files_with(
        &*repository.runner,
        repository,
        paths,
        new,
        include_untracked,
        &CancellationToken::new(),
    )
    .await
}

async fn stash_files_with(
    runner: &dyn GitRun,
    repository: &TempRepo,
    paths: &[&str],
    new: &[&str],
    include_untracked: bool,
    cancel: &CancellationToken,
) -> Result<String> {
    let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    let input = SelectedFileStashInput {
        cwd: &repository.path,
        paths: &owned(paths),
        new_paths: &owned(new),
        message: " selected work ",
        include_untracked,
        cancel,
    };
    save_selected_file_stash(runner, input).await
}

fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
    let error = result.expect_err("the stash is refused");
    error
        .downcast_ref::<WorkingChangeActionError>()
        .unwrap_or_else(|| panic!("an action error, not {error:?}"))
        .0
        .clone()
}

async fn stash_id(repository: &TempRepo) -> String {
    repository.git(&["rev-parse", "refs/stash"]).await[..7].to_owned()
}

fn saved_but_not_removed<T: std::fmt::Debug>(result: Result<T>) -> String {
    let error = result.expect_err("the changes are still there");
    let expected = error.as_expected().unwrap_or_else(|| panic!("{error:?}"));
    assert_eq!(expected.code, ErrorCode::OperationFailed);
    expected.message.clone()
}

// ---------------------------------------------------------------------------------------------
// A hunk or lines
// ---------------------------------------------------------------------------------------------

async fn stashes_one_hunk(area: RepositoryWorkingChangeArea) {
    let base = (0..30).map(|index| format!("line {index}\n")).collect::<String>();
    let repository = repository_with(&[("value.txt", &base), ("unrelated.txt", "original\n")]).await;
    let changed = base
        .replacen("line 2\n", "selected\n", 1)
        .replacen("line 22\n", "remaining\n", 1);
    repository.write("value.txt", &changed);
    if area == Staged {
        repository.git(&["add", "value.txt"]).await;
    }
    repository.write("unrelated.txt", "staged separately\n");
    repository.git(&["add", "unrelated.txt"]).await;
    let head = repository.head().await;
    let commit = stash(&repository, &target(area, "value.txt"), &hunk(0)).await.unwrap();
    let remaining = base.replacen("line 22\n", "remaining\n", 1);
    assert_eq!(repository.read("value.txt"), remaining);
    assert_eq!(
        show(&repository, ":value.txt").await,
        if area == Staged { remaining } else { base }
    );
    assert_eq!(show(&repository, ":unrelated.txt").await, "staged separately\n");
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, commit);
    assert_eq!(
        repository.git(&["stash", "list", "--format=%gs"]).await,
        "On main: message"
    );
    assert_eq!(
        repository.git(&["stash", "show", "--name-only", &commit]).await,
        "value.txt"
    );
    // Commit the unselected work, then restore the stash with its index.
    commit_all(&repository).await;
    repository.git(&["stash", "apply", "--quiet", "--index", &commit]).await;
    assert_eq!(repository.read("value.txt"), changed);
    let staged = repository.git(&["diff", "--cached", "--name-only"]).await;
    assert_eq!(staged, if area == Staged { "value.txt" } else { "" });
}

#[tokio::test]
async fn stashes_one_staged_hunk_keeps_other_changes_and_restores_its_staging_distinction() {
    stashes_one_hunk(Staged).await;
}

#[tokio::test]
async fn stashes_one_unstaged_hunk_keeps_other_changes_and_restores_its_staging_distinction() {
    stashes_one_hunk(Unstaged).await;
}

#[tokio::test]
async fn stashes_only_selected_lines_and_rejects_a_stale_line_selection() {
    let repository = repository_with(&[("value.txt", "base\n")]).await;
    repository.write("value.txt", "selected\n");
    let target = target(Unstaged, "value.txt");
    let shown = diff(&repository, &target).await;
    let selection = lines(0, &[line_index(&shown.content, 0, "+selected")]);
    repository.write("value.txt", "different\n");
    let cancel = CancellationToken::new();
    let snapshot = shown.snapshot.unwrap();
    let error = save(
        &*repository.runner,
        &repository,
        &target,
        &selection,
        &snapshot,
        "",
        &cancel,
    )
    .await
    .unwrap_err();
    assert!(error.downcast_ref::<StaleWorkingSnapshotError>().is_some());
    assert_eq!(stash_count(&repository).await, 0);
    assert_eq!(repository.read("value.txt"), "different\n");

    repository.write("value.txt", "selected\n");
    stash(&repository, &target, &selection).await.unwrap();
    assert_eq!(show(&repository, "refs/stash:value.txt").await, "base\nselected\n");
    assert_eq!(repository.read("value.txt"), "");
    assert_eq!(show(&repository, ":value.txt").await, "base\n");
}

#[tokio::test]
async fn a_staged_hunk_is_removed_at_its_own_place_in_a_file_that_was_edited_again() {
    let block = "a\nb\nc\nNEW\nd\ne\nf\n";
    let before = "1\n2\n3\n4\n5\n6\n7\n";
    let after = "8\n9\n";
    let repository = repository_with(&[("file.txt", &format!("{before}{}{after}", block.replace("NEW\n", "")))]).await;
    repository.write("file.txt", format!("{before}{block}{after}"));
    repository.git(&["add", "file.txt"]).await;
    // The same lines are, unstaged, where the staged ones are in the index.
    let top = format!("t1\nt2\nt3\nt4\nt5\nt6\nt7\n{block}between\n");
    repository.write("file.txt", format!("{top}{before}{block}{after}"));
    stash(&repository, &target(Staged, "file.txt"), &hunk(0)).await.unwrap();
    let rest = block.replace("NEW\n", "");
    assert_eq!(repository.read("file.txt"), format!("{top}{before}{rest}{after}"));
    assert_eq!(show(&repository, ":file.txt").await, format!("{before}{rest}{after}"));
}

#[tokio::test]
async fn staged_lines_that_were_edited_again_are_not_stashed() {
    let base = numbered(12);
    let repository = repository_with(&[("file.txt", &base)]).await;
    repository.write("file.txt", base.replace("line-6\n", "staged\n"));
    repository.git(&["add", "file.txt"]).await;
    let edited = base.replace("line-6\n", "staged and edited\n");
    repository.write("file.txt", &edited);
    let index = repository.git(&["ls-files", "--stage"]).await;
    let refusal = message(stash(&repository, &target(Staged, "file.txt"), &hunk(0)).await);
    assert_eq!(
        refusal,
        "'file.txt' has unstaged changes in the selected lines. Stage or discard them before stashing the selection."
    );
    assert_eq!(repository.read("file.txt"), edited);
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);
    assert_eq!(stash_count(&repository).await, 0);
}

#[tokio::test]
async fn a_staged_selection_is_refused_while_the_file_has_an_edit_git_ignores() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let base = numbered(20);
        let repository = repository_with(&[("file.txt", &base), ("other", &base)]).await;
        let staged = base.replace("line-6\n", "staged\n");
        repository.write("file.txt", &staged);
        repository.git(&["add", "file.txt"]).await;
        repository.git(&["update-index", mark, "--", "file.txt", "other"]).await;
        let hidden = format!("hidden work\n{staged}");
        repository.write("file.txt", &hidden);
        let refusal = message(stash(&repository, &target(Staged, "file.txt"), &hunk(0)).await);
        assert!(
            refusal.starts_with("Git is set to ignore changes to 'file.txt', so"),
            "{refusal}"
        );
        assert_eq!(repository.read("file.txt"), hidden);
        assert_eq!(stash_count(&repository).await, 0);
        // A hidden edit of another file is no obstacle, and is left alone.
        repository.write("file.txt", &staged);
        repository.write("other", "hidden work\n");
        stash(&repository, &target(Staged, "file.txt"), &hunk(0)).await.unwrap();
        assert_eq!(repository.read("file.txt"), base);
        assert_eq!(repository.read("other"), "hidden work\n");
    }
}

#[tokio::test]
async fn an_unstaged_selection_in_a_staged_rename_can_be_stashed_and_applied() {
    let base = numbered(20);
    let repository = repository_with(&[("old", &base)]).await;
    repository.git(&["mv", "old", "new"]).await;
    let edited = base.replace("line-4\n", "edited\n");
    repository.write("new", &edited);
    let commit = stash(&repository, &renamed(Unstaged, "new", "old"), &hunk(0))
        .await
        .unwrap();
    assert_eq!(repository.read("new"), base);
    assert_eq!(repository.git(&["ls-files"]).await, "new");
    repository.git(&["commit", "--quiet", "-m", "rename"]).await;
    repository.git(&["stash", "apply", "--quiet", &commit]).await;
    assert_eq!(repository.read("new"), edited);
}

#[tokio::test]
async fn a_path_that_looks_like_an_option_or_a_pattern_is_stashed_alone() {
    let base = numbered(20);
    // Windows has no file with one of the last two names.
    let names = ["-x", "[a]", "*", ":(top)a"];
    for path in &names[..if cfg!(windows) { 2 } else { 4 }] {
        let repository = repository_with(&[(path, &base), ("a", &base)]).await;
        let edited = base.replace("line-4\n", "edited\n");
        repository.write(path, &edited);
        repository.write("a", &edited);
        let commit = stash(&repository, &target(Unstaged, path), &hunk(0)).await.unwrap();
        assert_eq!(repository.read(path), base);
        assert_eq!(repository.read("a"), edited);
        assert_eq!(show(&repository, &format!("{commit}:{path}")).await, edited);
        assert_eq!(show(&repository, &format!("{commit}:a")).await, base);
        stash_files(&repository, &["a"], &[], false).await.unwrap();
        repository.write(path, &edited);
        repository.write("a", &edited);
        let commit = stash_files(&repository, &[path], &[], false).await.unwrap();
        assert_eq!(repository.read(path), base);
        assert_eq!(repository.read("a"), edited);
        assert_eq!(show(&repository, &format!("{commit}:{path}")).await, edited);
        assert_eq!(show(&repository, &format!("{commit}:a")).await, base);
    }
}

#[tokio::test]
async fn refuses_what_cannot_be_stashed_in_part() {
    let repository = repository_with(&[("file.txt", &numbered(12))]).await;
    let token = "0".repeat(64);
    let cancel = CancellationToken::new();
    let ignored = target(Ignored, "file.txt");
    let result = save(
        &*repository.runner,
        &repository,
        &ignored,
        &hunk(0),
        &token,
        "",
        &cancel,
    )
    .await;
    assert_eq!(message(result), "Select changed text in the staged or unstaged diff.");

    repository.write("file.txt", numbered(12).replace("line-6", "edited"));
    let one = target(Unstaged, "file.txt");
    assert_eq!(
        message(stash(&repository, &one, &lines(0, &[0])).await),
        "Only added or removed lines can be selected."
    );

    repository.write("intended", "one\ntwo\n");
    repository.git(&["add", "--intent-to-add", "intended"]).await;
    let refusal = message(stash(&repository, &target(Unstaged, "intended"), &lines(0, &[0])).await);
    assert_eq!(
        refusal,
        "'intended' is only marked to be added. Stage or unmark it before stashing part of it."
    );
    assert_eq!(repository.read("intended"), "one\ntwo\n");

    repository.write(".git/MERGE_HEAD", format!("{}\n", repository.head().await));
    assert_eq!(
        message(stash(&repository, &one, &hunk(0)).await),
        "Finish the current Git operation before saving selected changes."
    );
    assert_eq!(stash_count(&repository).await, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn part_of_a_symbolic_link_is_not_stashed() {
    let repository = TempRepo::init().await;
    let link = repository.path.join("link");
    symlink("old", &link).unwrap();
    commit_all(&repository).await;
    fs::remove_file(&link).unwrap();
    symlink("new", &link).unwrap();
    let target = target(Unstaged, "link");
    let index = line_index(&diff(&repository, &target).await.content, 0, "+new");
    assert_eq!(
        message(stash(&repository, &target, &lines(0, &[index])).await),
        "Select the whole file for this metadata change."
    );
    assert_eq!(fs::read_link(&link).unwrap(), std::path::Path::new("new"));
}

#[tokio::test]
async fn cancelling_before_the_stash_is_stored_changes_nothing() {
    let base = numbered(12);
    let repository = repository_with(&[("file.txt", &base)]).await;
    let edited = base.replace("line-6", "edited");
    repository.write("file.txt", &edited);
    let one = target(Unstaged, "file.txt");
    let snapshot = diff(&repository, &one).await.snapshot.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = save(&*repository.runner, &repository, &one, &hunk(0), &snapshot, "", &cancel)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let error = stash_files_with(&*repository.runner, &repository, &["file.txt"], &[], false, &cancel)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(repository.read("file.txt"), edited);
    assert_eq!(stash_count(&repository).await, 0);
}

#[tokio::test]
async fn an_edit_after_the_stash_is_stored_leaves_both_and_says_so() {
    let base = numbered(12);
    let repository = repository_with(&[("file.txt", &base)]).await;
    repository.write("file.txt", base.replace("line-6", "edited"));
    let one = target(Unstaged, "file.txt");
    let snapshot = diff(&repository, &one).await.snapshot.unwrap();
    let file = repository.path.join("file.txt");
    let stored = std::sync::atomic::AtomicBool::new(false);
    let recorder = Recorder::before(&repository, move |command| {
        // The command after `stash store` removes the selection.
        if stored.swap(command == "stash", std::sync::atomic::Ordering::SeqCst) {
            fs::write(&file, "external edit\n").unwrap();
        }
    });
    let result = save(
        &recorder,
        &repository,
        &one,
        &hunk(0),
        &snapshot,
        "",
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(
        saved_but_not_removed(result),
        format!("The selection was saved as stash {}, but Git could not remove all of the saved changes from the working tree. Review the retained stash and remaining changes before applying it.", stash_id(&repository).await)
    );
    assert_eq!(repository.read("file.txt"), "external edit\n");
    assert_eq!(
        show(&repository, "refs/stash:file.txt").await,
        base.replace("line-6", "edited")
    );
}

/// `git stash` saves without an identity, and so do the stashes Git cannot make itself.
#[tokio::test]
async fn saves_without_a_configured_identity() {
    let repository = repository_with(&[("a.txt", "one\ntwo\n"), ("gone.txt", "gone\n")]).await;
    repository.git(&["config", "--unset", "user.email"]).await;
    repository.git(&["config", "user.useConfigOnly", "true"]).await;
    assert!(repository
        .try_git(&["commit-tree", "HEAD^{tree}", "-m", "refused"])
        .await
        .is_err());
    let author = async || repository.git(&["log", "-1", "--format=%an <%ae>", "refs/stash"]).await;

    repository.write("a.txt", "one\nTWO\n");
    stash(&repository, &target(Unstaged, "a.txt"), &hunk(0)).await.unwrap();
    assert_eq!(repository.read("a.txt"), "one\ntwo\n");
    assert_eq!(author().await, "Test Author <git@stash>");

    repository.git(&["config", "--unset", "user.name"]).await;
    repository.git(&["rm", "--quiet", "gone.txt"]).await;
    stash_files(&repository, &["gone.txt"], &[], false).await.unwrap();
    assert_eq!(author().await, "git <git@stash>");
    assert_eq!(stash_count(&repository).await, 2);
}

#[test]
fn a_default_message_fits_the_contract() {
    assert_eq!(default_message("dir/file"), "Selected changes in dir/file");
    let fits = "p".repeat(492);
    assert_eq!(default_message(&fits), format!("Selected changes in {fits}"));
    // A character of two code units is not cut in half.
    let long = default_message(&"\u{1f600}".repeat(300));
    assert!(long.ends_with("\u{1f600}\u{2026}"));
    assert!((511..=512).contains(&utf16_len(&long)));
}

// ---------------------------------------------------------------------------------------------
// Whole files
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn uses_literal_file_selections_and_keeps_unrelated_staged_changes_outside_a_selected_stash() {
    let repository = repository_with(&[
        ("a[1].txt", "literal base\n"),
        ("a1.txt", "other base\n"),
        ("unrelated.txt", "original\n"),
    ])
    .await;
    repository.write("a[1].txt", "selected\n");
    repository.write("a1.txt", "keep this staged too\n");
    repository.write("unrelated.txt", "keep staged\n");
    repository.git(&["add", "--all"]).await;
    repository.write("a1.txt", "keep unstaged\n");
    let commit = stash_files(&repository, &["a[1].txt"], &[], false).await.unwrap();
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, commit);
    assert_eq!(repository.git(&["stash", "show", "--name-only"]).await, "a[1].txt");
    assert_eq!(show(&repository, "refs/stash^2:unrelated.txt").await, "original\n");
    assert_eq!(show(&repository, ":unrelated.txt").await, "keep staged\n");
    assert_eq!(show(&repository, ":a1.txt").await, "keep this staged too\n");
    assert_eq!(repository.read("a1.txt"), "keep unstaged\n");
    assert_eq!(repository.read("a[1].txt"), "literal base\n");
}

#[tokio::test]
async fn saves_only_selected_files_and_restores_staged_state_with_apply_index() {
    let repository = repository_with(&[("a.txt", "a base\n"), ("b.txt", "b base\n")]).await;
    repository.write("a.txt", "a staged\n");
    repository.git(&["add", "--", "a.txt"]).await;
    repository.write("a.txt", "a staged and unstaged\n");
    repository.write("b.txt", "b remains\n");
    repository.write("untracked.txt", "untracked remains\n");
    let commit = stash_files(&repository, &["a.txt"], &[], false).await.unwrap();
    assert_eq!(
        repository.git(&["stash", "list", "--format=%gs"]).await,
        "On main: selected work"
    );
    assert_eq!(
        repository
            .git(&["show", "-s", "--format=%P", &commit])
            .await
            .split(' ')
            .count(),
        2
    );
    assert_eq!(
        repository.git(&["status", "--porcelain"]).await,
        " M b.txt\n?? untracked.txt"
    );
    assert_eq!(repository.read("a.txt"), "a base\n");
    assert_eq!(repository.read("b.txt"), "b remains\n");
    assert_eq!(repository.read("untracked.txt"), "untracked remains\n");

    let rest = stash_files(&repository, &["b.txt", "untracked.txt"], &[], true)
        .await
        .unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(
        show(&repository, &format!("{rest}^3:untracked.txt")).await,
        "untracked remains\n"
    );
    repository.git(&["stash", "apply", "--quiet", "--index", &commit]).await;
    assert_eq!(show(&repository, ":a.txt").await, "a staged\n");
    assert_eq!(repository.read("a.txt"), "a staged and unstaged\n");
}

#[tokio::test]
async fn stages_new_files_into_a_two_parent_stash_and_preserves_the_existing_staged_distinction() {
    let repository = repository_with(&[("a.txt", "a base\n"), (".gitignore", "ignored.txt\n")]).await;
    let head = repository.head().await;
    repository.write("a.txt", "staged\n");
    repository.git(&["add", "a.txt"]).await;
    repository.write("a.txt", "unstaged\n");
    repository.write("new.txt", "new file\n");
    repository.write("ignored.txt", "ignored\n");
    let commit = stash_files(&repository, &["a.txt", "new.txt"], &["new.txt"], false)
        .await
        .unwrap();
    assert_eq!(
        repository
            .git(&["show", "-s", "--format=%P", &commit])
            .await
            .split(' ')
            .count(),
        2
    );
    assert_eq!(show(&repository, &format!("{commit}^2:new.txt")).await, "new file\n");
    assert_eq!(show(&repository, &format!("{commit}^2:a.txt")).await, "staged\n");
    assert_eq!(show(&repository, &format!("{commit}:a.txt")).await, "unstaged\n");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.read("ignored.txt"), "ignored\n");
    repository.git(&["stash", "apply", "--quiet", "--index", &commit]).await;
    assert_eq!(show(&repository, ":a.txt").await, "staged\n");
    assert_eq!(show(&repository, ":new.txt").await, "new file\n");
}

#[tokio::test]
async fn saves_staged_renames_and_deletions() {
    let repository = repository_with(&[
        ("old", &numbered(5)),
        ("gone", "gone\n"),
        ("dir/staged", "staged\n"),
        ("kept", "kept\n"),
        ("other", "other\n"),
    ])
    .await;
    repository.git(&["mv", "old", "new"]).await;
    repository.git(&["rm", "--quiet", "dir/staged"]).await;
    fs::remove_file(repository.path.join("gone")).unwrap();
    repository.write("kept", "staged separately\n");
    repository.git(&["add", "kept"]).await;
    repository.write("other", "unstaged\n");
    let commit = stash_files(&repository, &["old", "new", "gone", "dir/staged"], &[], false)
        .await
        .unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "M  kept\n M other");
    assert_eq!(repository.read("old"), numbered(5));
    assert_eq!(repository.read("gone"), "gone\n");
    assert_eq!(repository.read("dir/staged"), "staged\n");
    repository.git(&["reset", "--quiet", "--hard"]).await;
    repository.git(&["stash", "apply", "--quiet", "--index", &commit]).await;
    assert_eq!(
        repository.git(&["status", "--porcelain"]).await,
        "D  dir/staged\n D gone\nR  old -> new"
    );
}

#[tokio::test]
async fn saves_a_staged_deletion_alone_without_the_other_changes() {
    for message in ["selected work", ""] {
        let repository = repository_with(&[("gone", "gone\n"), ("kept", "kept\n"), ("other", "other\n")]).await;
        repository.git(&["rm", "--quiet", "gone"]).await;
        repository.write("kept", "staged separately\n");
        repository.git(&["add", "kept"]).await;
        repository.write("other", "unstaged\n");
        let head = repository.head().await;
        let input = SelectedFileStashInput {
            cwd: &repository.path,
            paths: &[String::from("gone")],
            new_paths: &[],
            message,
            include_untracked: true,
            cancel: &CancellationToken::new(),
        };
        let commit = save_selected_file_stash(&*repository.runner, input).await.unwrap();
        assert_eq!(repository.git(&["status", "--porcelain"]).await, "M  kept\n M other");
        assert_eq!(repository.head().await, head);
        let subject = repository.git(&["log", "-1", "--format=%h %s"]).await;
        let expected = if message.is_empty() {
            format!("WIP on main: {subject}")
        } else {
            format!("On main: {message}")
        };
        assert_eq!(repository.git(&["stash", "list", "--format=%gs"]).await, expected);
        repository.git(&["reset", "--quiet", "--hard"]).await;
        repository.git(&["stash", "apply", "--quiet", "--index", &commit]).await;
        assert_eq!(repository.git(&["status", "--porcelain"]).await, "D  gone");
    }
}

#[tokio::test]
async fn new_work_in_the_place_of_a_staged_deletion_stays() {
    for include_untracked in [false, true] {
        let repository = repository_with(&[("old", &numbered(5)), ("gone", "gone\n")]).await;
        repository.git(&["mv", "old", "new"]).await;
        repository.git(&["rm", "--quiet", "gone"]).await;
        repository.write("old", "new work\n");
        repository.write("gone", "new work\n");
        for paths in [&["old", "new"][..], &["gone"]] {
            stash_files(&repository, paths, &[], include_untracked).await.unwrap();
        }
        assert_eq!(repository.read("old"), "new work\n");
        assert_eq!(repository.read("gone"), "new work\n");
        assert_eq!(repository.git(&["status", "--porcelain"]).await, " M gone\n M old");
    }
    // Selected as a new file, it is saved.
    let repository = repository_with(&[("gone", "gone\n")]).await;
    repository.git(&["rm", "--quiet", "gone"]).await;
    repository.write("gone", "new work\n");
    let commit = stash_files(&repository, &["gone"], &["gone"], false).await.unwrap();
    assert_eq!(show(&repository, &format!("{commit}:gone")).await, "new work\n");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.read("gone"), "gone\n");
}

#[tokio::test]
async fn a_directory_in_the_place_of_a_stashed_deletion_is_kept_and_reported() {
    let repository = repository_with(&[("gone", "gone\n")]).await;
    repository.git(&["rm", "--quiet", "gone"]).await;
    repository.write("gone/inside", "new work\n");
    let result = stash_files(&repository, &["gone"], &[], false).await;
    assert!(saved_but_not_removed(result).starts_with("The selected files were saved as stash "));
    assert_eq!(repository.read("gone/inside"), "new work\n");
    assert_eq!(stash_count(&repository).await, 1);
}

/// Selected deletions are put back in the files, where something else may be by now. That is still
/// there afterwards, or it is in the stash.
#[tokio::test]
async fn what_is_in_the_place_of_a_selected_deletion_is_never_lost() {
    let files = [("file", "file\n"), ("folder/a", "a\n"), (".gitignore", "*.ignored\n")];
    for (deleted, inside) in [
        ("file", "file/deep/mine"),
        ("file", "file/deep/mine.ignored"),
        ("folder/a", "folder"),
    ] {
        for (staged, selected, untracked) in [
            (false, false, false),
            (false, false, true),
            (false, true, false),
            (false, true, true),
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ] {
            let repository = repository_with(&files).await;
            repository.git(&["rm", "--quiet", "--", deleted]).await;
            if !staged {
                repository.git(&["reset", "--quiet"]).await;
            }
            repository.write(inside, "mine\n");
            let new: &[&str] = if selected { &[inside] } else { &[] };
            let result = stash_files(&repository, &[&[deleted], new].concat(), new, untracked).await;

            let mut found = fs::read(repository.path.join(inside)).is_ok_and(|content| content == b"mine\n");
            for parent in ["", "^3"] {
                let object = format!("stash@{{0}}{parent}:{inside}");
                let options = RunOptions::new(&repository.path);
                let args = git_args!["cat-file", "blob", object];
                let saved = repository.runner.run(&args, options).await;
                found |= saved.is_ok_and(|saved| saved.stdout == b"mine\n");
            }
            assert!(
                found,
                "{inside}: staged={staged} selected={selected} untracked={untracked}: {result:?}"
            );
        }
    }
}

#[tokio::test]
async fn nothing_to_stash_is_not_a_success_and_keeps_the_index() {
    let repository = repository_with(&[("a", "base\n"), ("b", "base\n")]).await;
    repository.write("b", "staged\n");
    repository.git(&["add", "b"]).await;
    for earlier in [0, 1] {
        let result = stash_files(&repository, &["a"], &[], false).await;
        assert_eq!(message(result), "There are no local changes to stash.");
        assert_eq!(repository.git(&["status", "--porcelain"]).await, "M  b");
        assert_eq!(stash_count(&repository).await, earlier);
        // The same with a stash that is there already.
        repository.write("a", "work\n");
        if earlier == 0 {
            stash_files(&repository, &["a"], &[], false).await.unwrap();
        }
    }
}

/// Leaves everything as Windows does when `git stash push` cannot start the commands that take the
/// saved changes out: the stash is there, and so are the files. `edit` happens afterwards.
struct Unfinished<'a> {
    repository: &'a TempRepo,
    paths: Vec<&'a str>,
    edit: Option<(&'a str, &'a str)>,
}

#[async_trait::async_trait]
impl GitRun for Unfinished<'_> {
    fn executable(&self) -> String {
        self.repository.runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args[0] != "stash" || args[1] != "push" {
            return self.repository.runner.run(args, options).await;
        }
        let index = options.index_file.clone().unwrap();
        let index_before = fs::read(&index).unwrap();
        let path = |name: &str| self.repository.path.join(name);
        let files: Vec<_> = self
            .paths
            .iter()
            .map(|name| (path(name), fs::read(path(name)).ok()))
            .collect();
        self.repository.runner.run(args, options).await?;
        fs::write(&index, index_before).unwrap();
        for (file, content) in files {
            match content {
                Some(content) => {
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::write(file, content).unwrap();
                }
                None => fs::remove_file(file).unwrap(),
            }
        }
        if let Some((name, content)) = self.edit {
            fs::write(path(name), content).unwrap();
        }
        Err(Error::Git(GitError::Command(Box::new(GitCommandError {
            args: args.to_vec(),
            exit_code: Some(1),
            signal: None,
            stdout: Vec::new(),
            stderr: "error: cannot spawn git: Filename too long".to_owned(),
        }))))
    }

    async fn version(&self) -> Result<crate::git::GitVersion> {
        self.repository.runner.version().await
    }
}

#[tokio::test]
async fn takes_the_saved_changes_out_when_git_cannot() {
    // Windows has no file with the last name.
    let names = |names: &[&'static str]| -> Vec<&'static str> {
        let known = |name: &&str| cfg!(not(windows)) || *name != "*";
        names.iter().copied().filter(known).collect()
    };
    for (new, include_untracked) in [(&["dir/new"][..], false), (&[], true)] {
        for edit in [None, Some(("edited", "newer\n")), Some(("dir/new", "newer\n"))] {
            let base = names(&[
                "edited",
                "staged",
                "both",
                "gone",
                "removed",
                "other",
                "other-staged",
                "*",
            ]);
            let base: Vec<_> = base.into_iter().map(|name| (name, "base\n")).collect();
            let repository = repository_with(&base).await;
            for name in ["staged", "both", "other-staged"] {
                repository.write(name, "in the index\n");
            }
            repository.git(&["add", "--update"]).await;
            for name in names(&["edited", "both", "other", "dir/new", "*"]) {
                repository.write(name, "work\n");
            }
            fs::remove_file(repository.path.join("gone")).unwrap();
            repository.git(&["rm", "--quiet", "removed"]).await;
            let status = async || {
                repository
                    .git(&["status", "--porcelain", "--untracked-files=all"])
                    .await
            };
            let before = status().await;

            let selected = names(&["edited", "staged", "both", "gone", "dir/new", "removed", "*"]);
            let runner = Unfinished {
                repository: &repository,
                paths: selected.iter().copied().filter(|name| *name != "removed").collect(),
                edit,
            };
            let cancel = CancellationToken::new();
            let result = stash_files_with(&runner, &repository, &selected, new, include_untracked, &cancel).await;
            assert_eq!(repository.read("other"), "work\n");
            if let Some((name, content)) = edit {
                assert!(saved_but_not_removed(result).contains("could not remove all of the saved changes"));
                for file in ["edited", "dir/new"] {
                    let expected = if file == name { content } else { "work\n" };
                    assert_eq!(repository.read(file), expected);
                }
                assert_eq!(status().await, before);
                continue;
            }
            let stash = result.unwrap();
            assert_eq!(status().await, " M other\nM  other-staged");
            assert!(!repository.path.join("dir").exists());
            for name in names(&["edited", "staged", "both", "gone", "removed", "*"]) {
                assert_eq!(repository.read(name), "base\n", "{name}");
            }
            // Nothing is missing from the stash.
            commit_all(&repository).await;
            repository.git(&["stash", "apply", "--quiet", "--index", &stash]).await;
            for name in names(&["edited", "both", "dir/new", "*"]) {
                assert_eq!(repository.read(name), "work\n", "{name}");
            }
            assert_eq!(repository.read("staged"), "in the index\n");
            assert!(!repository.path.join("gone").exists() && !repository.path.join("removed").exists());
        }
    }
}

#[tokio::test]
async fn takes_only_the_selected_new_files_out_when_git_cannot() {
    let repository = repository_with(&[("other", "base\n")]).await;
    for name in ["dir/ä new", "newer", "other", "not selected"] {
        repository.write(name, "work\n");
    }
    let selected = ["dir/ä new", "newer"];
    let runner = Unfinished {
        repository: &repository,
        paths: selected.to_vec(),
        edit: None,
    };
    let cancel = CancellationToken::new();
    let stash = stash_files_with(&runner, &repository, &selected, &[], true, &cancel)
        .await
        .unwrap();
    let status = repository
        .git(&["status", "--porcelain", "--untracked-files=all"])
        .await;
    assert_eq!(status, " M other\n?? \"not selected\"");
    assert_eq!(repository.read("other"), "work\n");
    assert_eq!(repository.git(&["show", &format!("{stash}^3:newer")]).await, "work");
}

#[tokio::test]
async fn a_lock_after_the_files_are_saved_is_reported_with_the_retained_stash() {
    let repository = repository_with(&[("a", "base\n")]).await;
    repository.write("a", "work\n");
    repository.git(&["add", "a"]).await;
    let lock = repository.git_dir().join("index.lock");
    let recorder = Recorder::before(&repository, {
        let lock = lock.clone();
        move |command| {
            if command == "reset" {
                fs::write(&lock, "").unwrap();
            }
        }
    });
    let result = stash_files_with(&recorder, &repository, &["a"], &[], false, &CancellationToken::new()).await;
    assert_eq!(
        saved_but_not_removed(result),
        format!("The selected files were saved as stash {}, but Git could not remove all of the saved changes from the working tree. Review the retained stash and remaining changes before applying it.", stash_id(&repository).await)
    );
    fs::remove_file(lock).unwrap();
    assert_eq!(show(&repository, "refs/stash:a").await, "work\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_that_cannot_be_removed_is_reported_with_the_retained_stash() {
    let repository = repository_with(&[("locked/a", "base\n")]).await;
    repository.write("locked/a", "work\n");
    let directory = repository.path.join("locked");
    let mode = |mode| fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    if fs::write(directory.join("probe"), "").is_ok() {
        return; // Root writes everywhere.
    }
    let result = stash_files(&repository, &["locked/a"], &[], false).await;
    mode(0o755);
    assert!(saved_but_not_removed(result).starts_with("The selected files were saved as stash "));
    assert_eq!(repository.read("locked/a"), "work\n");
    assert_eq!(show(&repository, "refs/stash:locked/a").await, "work\n");
}

#[tokio::test]
async fn stashing_files_leaves_an_edit_git_is_set_to_ignore() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let repository = repository_with(&[("a", "base\n"), ("hidden", "base\n")]).await;
        repository.git(&["update-index", mark, "--", "hidden"]).await;
        repository.write("hidden", "hidden work\n");
        repository.write("a", "work\n");
        stash_files(&repository, &["a"], &[], false).await.unwrap();
        assert_eq!(repository.read("hidden"), "hidden work\n", "{mark}");
        assert_eq!(repository.read("a"), "base\n");
    }
}

// ---------------------------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------------------------

#[test]
fn requests_match_the_contract() {
    let id = "a".repeat(40);
    let snapshot = Some("b".repeat(64));
    let mut actions = vec![
        RepositoryStashAction::Drop { stash_id: id.clone() },
        RepositoryStashAction::Rename {
            stash_id: id.clone(),
            message: String::from("caf\u{e9}"),
        },
    ];
    for selection in [hunk(0), lines(2, &[1, 5])] {
        actions.push(RepositoryStashAction::SaveSelection {
            message: String::new(),
            target: renamed(Unstaged, "new", "old"),
            selection,
            snapshot: "b".repeat(64),
        });
    }
    for (changes_snapshot, stage_new_files) in [(None, None), (snapshot, Some(true))] {
        actions.push(RepositoryStashAction::Save {
            message: "m".repeat(512),
            include_untracked: true,
            stage_new_files,
            paths: vec![String::from("dir/file")],
            changes_snapshot: changes_snapshot.clone(),
        });
        actions.push(RepositoryStashAction::Apply {
            stash_id: id.clone(),
            changes_snapshot: changes_snapshot.clone(),
        });
        actions.push(RepositoryStashAction::Pop {
            stash_id: id.clone(),
            changes_snapshot,
        });
    }
    for action in actions {
        action.validate().unwrap();
        sample("repositoryStashActionSchema", &action);
        let request = RepositoryStashActionRequest {
            id: repository_id(),
            request: action,
        };
        request.validate().unwrap();
        sample("repositoryStashActionRequestSchema", &request);
    }
}

#[test]
fn requests_are_validated_like_the_contract() {
    let parse = |request: serde_json::Value| -> bool {
        let value = serde_json::json!({ "id": repository_id(), "request": request });
        serde_json::from_value::<RepositoryStashActionRequest>(value).is_ok_and(|request| request.validate().is_ok())
    };
    let selection = |selection: serde_json::Value| {
        serde_json::json!({
            "kind": "save-selection", "message": "", "snapshot": "c".repeat(64), "selection": selection,
            "target": { "area": "unstaged", "path": "file", "previousPath": null },
        })
    };
    assert!(parse(selection(
        serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [1] })
    )));
    assert!(!parse(selection(
        serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [-1] })
    )));
    assert!(!parse(selection(serde_json::json!({ "kind": "file" }))));
    let save = |message: String, paths: Vec<&str>| serde_json::json!({ "kind": "save", "message": message, "includeUntracked": false, "paths": paths });
    assert!(parse(save("m".repeat(512), vec!["a/b"])));
    assert!(!parse(save("m".repeat(513), vec![])));
    assert!(!parse(save(String::new(), vec!["../a"])));
    assert!(!parse(save(String::new(), vec![""])));
    assert!(parse(save(String::new(), vec!["a"; 10_000])));
    assert!(!parse(save(String::new(), vec!["a"; 10_001])));
    let rename = |message: &str| serde_json::json!({ "kind": "rename", "stashId": "a".repeat(40), "message": message });
    assert!(parse(rename(&format!("  {}  ", "m".repeat(512)))));
    assert!(!parse(rename("   ")));
    assert!(!parse(serde_json::json!({ "kind": "drop", "stashId": "--all" })));
    assert!(!parse(
        serde_json::json!({ "kind": "apply", "stashId": "a".repeat(40), "changesSnapshot": null })
    ));
}
