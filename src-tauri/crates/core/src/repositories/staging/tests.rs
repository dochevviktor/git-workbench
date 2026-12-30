use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::super::diff::RepositoryDiffOptions;
use super::super::recovery::{
    read_recovery, recover, RecoveryContext, RepositoryRecoveryAction, RepositoryRecoveryRequest,
    RepositoryRecoveryState,
};
use super::super::working_tree::{RepositoryWorkingChangeStatus, RepositoryWorkingChanges};
use super::fixtures::*;
use super::*;
use crate::git::{GitRunner, GitRunnerOptions};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::testing::contract::sample;
use crate::testing::{isolated_environment, temporary_directory, TempRepo};

const UNKNOWN_HEAD: RepositoryHead = RepositoryHead {
    state: HeadState::Unknown,
    name: None,
    commit: None,
};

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

/// A staged or committed blob as text, its final newline included.
async fn show(repository: &TempRepo, object: &str) -> String {
    String::from_utf8(blob(repository, object).await).unwrap()
}

fn message(result: Result<()>) -> String {
    let error = result.expect_err("the action is refused");
    error
        .downcast_ref::<WorkingChangeActionError>()
        .unwrap_or_else(|| panic!("an action error, not {error:?}"))
        .0
        .clone()
}

fn assert_stale(result: Result<()>) {
    let error = result.expect_err("the action is stale");
    assert!(error.downcast_ref::<StaleWorkingSnapshotError>().is_some(), "{error:?}");
}

/// Reads the diff of a target and applies a selection made in it.
async fn select(repository: &TempRepo, action: RepositoryWorkingChangeAction, target: &Target, selection: Selection) {
    try_select(repository, action, target, selection).await.unwrap();
}

async fn try_select(
    repository: &TempRepo,
    action: RepositoryWorkingChangeAction,
    target: &Target,
    selection: Selection,
) -> Result<()> {
    let snapshot = diff_with(repository, target, selection.diff_options()).await.snapshot;
    apply(repository, action, target, snapshot, selection).await
}

/// Selects lines by their text, marker included, in the first hunk.
async fn select_lines(
    repository: &TempRepo,
    action: RepositoryWorkingChangeAction,
    target: &Target,
    selected: &[&str],
) -> Result<()> {
    let content = diff(repository, target).await.content;
    let indexes: Vec<u32> = selected.iter().map(|line| line_index(&content, 0, line)).collect();
    try_select(repository, action, target, lines(0, &indexes)).await
}

async fn recovery(repository: &TempRepo) -> RepositoryRecoveryState {
    let id = repository_id();
    let git_dir = repository.git_dir();
    let context = RecoveryContext {
        id: &id,
        cwd: &repository.path,
        git_dir: &git_dir,
        head: &UNKNOWN_HEAD,
    };
    read_recovery(&*repository.runner, context).await.unwrap()
}

/// Cleans the working tree and applies the newest Recovery copy, as the user would.
async fn recover_newest(repository: &TempRepo) {
    repository.git(&["reset", "--quiet", "--hard"]).await;
    let state = recovery(repository).await;
    let request = RepositoryRecoveryRequest {
        id: repository_id(),
        snapshot: state.snapshot,
        action: RepositoryRecoveryAction::Apply,
        copy_id: Some(state.copies[0].id.clone()),
    };
    let git_dir = repository.git_dir();
    let context = RecoveryContext {
        id: &request.id,
        cwd: &repository.path,
        git_dir: &git_dir,
        head: &UNKNOWN_HEAD,
    };
    recover(&*repository.runner, context, &request, &CancellationToken::new())
        .await
        .unwrap();
}

fn targets(changes: &[RepositoryWorkingChange]) -> Vec<Target> {
    changes
        .iter()
        .map(|change| Target {
            area: change.area,
            path: change.path.clone(),
            previous_path: change.previous_path.clone(),
        })
        .collect()
}

fn paths(changes: &[RepositoryWorkingChange]) -> Vec<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

#[cfg(unix)]
fn hook(repository: &TempRepo, name: &str, script: &str) {
    let path = repository.write(&format!(".git/hooks/{name}"), script);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn executable(repository: &TempRepo, path: &str) -> bool {
    fs::metadata(repository.path.join(path)).unwrap().permissions().mode() & 0o111 == 0o111
}

#[cfg(unix)]
fn make_executable(repository: &TempRepo, path: &str) {
    fs::set_permissions(repository.path.join(path), fs::Permissions::from_mode(0o755)).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Hunks and lines
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn unstages_only_text_in_a_staged_rename_with_crlf_and_a_missing_final_newline() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "core.autocrlf", "false"]).await;
    let base = (0..30)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    repository.commit_file("old name.txt", &base, "base").await;
    repository.git(&["mv", "--", "old name.txt", "new name.txt"]).await;
    let changed = base.replacen("line 3\r\n", "changed 3\r\n", 1);
    repository.write("new name.txt", &changed);
    repository.git(&["add", "--", "new name.txt"]).await;
    select(
        &repository,
        Unstage,
        &renamed(Staged, "new name.txt", "old name.txt"),
        hunk(0),
    )
    .await;
    assert_eq!(show(&repository, ":new name.txt").await, base);
    let names = repository.git(&["diff", "--cached", "--name-status"]).await;
    assert!(names.contains("R100\told name.txt\tnew name.txt"), "{names}");
    assert_eq!(repository.read("new name.txt"), changed);
}

#[tokio::test]
async fn discards_only_selected_deleted_lines_by_restoring_that_subset_with_an_exact_preview() {
    let repository = repository_with(&[("file.txt", "one\ntwo\nthree\n")]).await;
    fs::remove_file(repository.path.join("file.txt")).unwrap();
    let target = target(Unstaged, "file.txt");
    let shown = preview(&repository, std::slice::from_ref(&target), Some(lines(0, &[1])))
        .await
        .unwrap();
    assert!(shown.files[0].content.contains("-two\n"));
    assert!(!shown.files[0].content.contains("-one\n"));
    apply(&repository, Discard, &target, Some(shown.snapshot), lines(0, &[1]))
        .await
        .unwrap();
    assert_eq!(repository.read("file.txt"), "two\n");
    assert_eq!(show(&repository, ":file.txt").await, "one\ntwo\nthree\n");
}

#[tokio::test]
async fn unstages_selected_lines_of_a_new_file_while_keeping_its_other_staged_lines() {
    let repository = repository_with(&[("base.txt", "base\n")]).await;
    repository.write("file.txt", "one\ntwo\nthree\n");
    repository.git(&["add", "--", "file.txt"]).await;
    select(&repository, Unstage, &target(Staged, "file.txt"), lines(0, &[1])).await;
    assert_eq!(show(&repository, ":file.txt").await, "one\nthree\n");
    assert_eq!(repository.read("file.txt"), "one\ntwo\nthree\n");
}

#[cfg(unix)]
#[tokio::test]
async fn partially_stages_text_without_staging_an_unrelated_executable_bit_change() {
    let repository = repository_with(&[("file.txt", "one\ntwo\nthree\n")]).await;
    repository.git(&["config", "core.filemode", "true"]).await;
    repository.write("file.txt", "one\nTWO\nthree\n");
    make_executable(&repository, "file.txt");
    select(&repository, Stage, &target(Unstaged, "file.txt"), hunk(0)).await;
    assert!(repository
        .git(&["ls-files", "--stage", "file.txt"])
        .await
        .starts_with("100644 "));
    assert_eq!(show(&repository, ":file.txt").await, "one\nTWO\nthree\n");
}

async fn acts_on_a_staged_rename_beside_a_recreated_old_path(action: RepositoryWorkingChangeAction) {
    let repository = repository_with(&[("old.txt", "rename baseline\n")]).await;
    repository.git(&["mv", "--", "old.txt", "new.txt"]).await;
    repository.write("new.txt", "rename baseline\nedit\n");
    // Reusing the source name must never stage or discard this unrelated untracked file.
    repository.write("old.txt", "unrelated new work\n");
    let target = renamed(Unstaged, "new.txt", "old.txt");
    let expected = if action == Discard {
        discard(&repository, &[target]).await.unwrap();
        "rename baseline\n"
    } else {
        apply(&repository, action, &target, None, FILE).await.unwrap();
        "rename baseline\nedit\n"
    };
    assert_eq!(repository.read("old.txt"), "unrelated new work\n");
    assert_eq!(repository.git(&["ls-files", "--", "old.txt"]).await, "");
    assert_eq!(show(&repository, ":new.txt").await, expected);
    assert_eq!(repository.read("new.txt"), expected);
}

#[tokio::test]
async fn stage_preserves_a_staged_rename_and_an_unrelated_file_recreated_at_its_old_path() {
    acts_on_a_staged_rename_beside_a_recreated_old_path(Stage).await;
}

#[tokio::test]
async fn discard_preserves_a_staged_rename_and_an_unrelated_file_recreated_at_its_old_path() {
    acts_on_a_staged_rename_beside_a_recreated_old_path(Discard).await;
}

async fn selects_either_side_of_a_replacement(action: RepositoryWorkingChangeAction) {
    let base = "start\none\ntwo\nend\n";
    let changed = "start\nONE\nTWO\nend\n";
    let repository = repository_with(&[("file.txt", base)]).await;
    repository.write("file.txt", changed);
    let area = if action == Unstage { Staged } else { Unstaged };
    if action == Unstage {
        repository.git(&["add", "--", "file.txt"]).await;
    }
    let head = repository.head().await;
    let target = target(area, "file.txt");
    let index = line_index(&diff(&repository, &target).await.content, 0, "+ONE");
    if action == Discard {
        let shown = preview(&repository, std::slice::from_ref(&target), Some(lines(0, &[index])))
            .await
            .unwrap();
        assert!(!shown.files[0].content.contains("-one\n"));
        assert_eq!(repository.read("file.txt"), changed);
    }
    let object = if action == Unstage { ":file.txt" } else { "" };
    let result = || async {
        if action == Unstage {
            show(&repository, object).await
        } else {
            repository.read("file.txt")
        }
    };
    select_lines(&repository, action, &target, &["+ONE"]).await.unwrap();
    assert_eq!(result().await, "start\nTWO\nend\n");
    select_lines(&repository, action, &target, &["-one"]).await.unwrap();
    assert_eq!(result().await, "start\none\nTWO\nend\n");
    assert_eq!(repository.head().await, head);
    if action == Unstage {
        assert_eq!(repository.read("file.txt"), changed);
    } else {
        assert_eq!(show(&repository, ":file.txt").await, base);
    }
}

#[tokio::test]
async fn unstage_selects_either_side_of_a_replacement_without_absorbing_its_unselected_partner() {
    selects_either_side_of_a_replacement(Unstage).await;
}

#[tokio::test]
async fn discard_selects_either_side_of_a_replacement_without_absorbing_its_unselected_partner() {
    selects_either_side_of_a_replacement(Discard).await;
}

#[tokio::test]
async fn uses_the_displayed_whole_file_context_coordinates_for_insertion_only_staging() {
    let base = (1..=80).map(|index| format!("line {index}\n")).collect::<String>();
    let repository = repository_with(&[("file.txt", &base)]).await;
    let changed = base.replacen("line 40\n", "changed 40\n", 1);
    repository.write("file.txt", &changed);
    let target = target(Unstaged, "file.txt");
    let options = RepositoryDiffOptions {
        entire_file: Some(true),
        ..RepositoryDiffOptions::default()
    };
    let shown = diff_with(&repository, &target, options).await;
    let insertion = line_index(&shown.content, 0, "+changed 40");
    assert!(insertion > 30);
    let selection = Selection::Lines {
        hunk: 0,
        line_indexes: vec![insertion],
        context_lines: Some(3),
        entire_file: Some(true),
    };
    apply(&repository, Stage, &target, shown.snapshot, selection)
        .await
        .unwrap();
    assert_eq!(
        show(&repository, ":file.txt").await,
        base.replacen("line 40\n", "line 40\nchanged 40\n", 1)
    );
    assert_eq!(repository.read("file.txt"), changed);
}

fn without_context(hunk: u32) -> Selection {
    Selection::Hunk {
        hunk,
        context_lines: Some(0),
        entire_file: None,
    }
}

#[tokio::test]
async fn stages_a_hunk_displayed_with_zero_context_without_absorbing_other_changes() {
    let base = "first\nsecond\nthird\nfourth\nfifth\n";
    let repository = repository_with(&[("file.txt", base)]).await;
    repository.write("file.txt", base.replace("second", "SECOND").replace("fifth", "FIFTH"));
    select(&repository, Stage, &target(Unstaged, "file.txt"), without_context(0)).await;
    assert_eq!(show(&repository, ":file.txt").await, base.replace("second", "SECOND"));
}

/// Two distant changes in sixteen numbered lines.
async fn two_hunks() -> (TempRepo, String, String) {
    let base = numbered(16);
    let repository = repository_with(&[("file.txt", &base)]).await;
    let changed = base
        .replacen("line-2\n", "changed-2\n", 1)
        .replacen("line-14\n", "changed-14\n", 1);
    repository.write("file.txt", &changed);
    (repository, base, changed)
}

#[tokio::test]
async fn stages_one_hunk_and_leaves_a_distant_hunk_unstaged() {
    let (repository, _, _) = two_hunks().await;
    let target = target(Unstaged, "file.txt");
    assert_eq!(diff(&repository, &target).await.content.matches("\n@@ -").count(), 2);
    select(&repository, Stage, &target, hunk(0)).await;
    let staged = repository.git(&["diff", "--cached", "--", "file.txt"]).await;
    let unstaged = repository.git(&["diff", "--", "file.txt"]).await;
    assert!(staged.contains("+changed-2") && !staged.contains("+changed-14"));
    assert!(unstaged.contains("+changed-14") && !unstaged.contains("+changed-2"));
}

#[tokio::test]
async fn reconstructs_repeated_line_selections_without_absorbing_the_other_change() {
    let (repository, base, changed) = two_hunks().await;
    let target = target(Unstaged, "file.txt");
    select_lines(&repository, Stage, &target, &["+changed-2"])
        .await
        .unwrap();
    // An insertion-only selection leaves the old line in the intermediate index blob.
    assert_eq!(
        show(&repository, ":file.txt").await,
        base.replacen("line-2\n", "line-2\nchanged-2\n", 1)
    );
    select_lines(&repository, Stage, &target, &["-line-2"]).await.unwrap();
    select_lines(&repository, Stage, &target, &["-line-14", "+changed-14"])
        .await
        .unwrap();
    assert_eq!(repository.read("file.txt"), changed);
    assert_eq!(show(&repository, ":file.txt").await, changed);
}

#[tokio::test]
async fn keeps_selected_replacement_lines_in_order_when_one_diff_group_contains_multiple_pairs() {
    let repository = repository_with(&[("file.txt", "one\ntwo\nthree\nfour\n")]).await;
    let changed = "ONE\nTWO\nthree\nfour\n";
    repository.write("file.txt", changed);
    select_lines(&repository, Stage, &target(Unstaged, "file.txt"), &["-one", "+ONE"])
        .await
        .unwrap();
    assert_eq!(show(&repository, ":file.txt").await, "ONE\ntwo\nthree\nfour\n");
    assert_eq!(repository.read("file.txt"), changed);
}

#[tokio::test]
async fn partially_stages_a_crlf_replacement_and_preserves_a_missing_final_newline() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "core.autocrlf", "false"]).await;
    repository
        .commit_file("file.txt", "one\r\ntwo\r\nthree\r\n", "base")
        .await;
    let changed = "one\r\nchanged\r\nthree";
    repository.write("file.txt", changed);
    select_lines(
        &repository,
        Stage,
        &target(Unstaged, "file.txt"),
        &["-two\r", "+changed\r"],
    )
    .await
    .unwrap();
    assert_eq!(show(&repository, ":file.txt").await, "one\r\nchanged\r\nthree\r\n");
    assert_eq!(repository.read("file.txt"), changed);
}

#[tokio::test]
async fn discards_a_selected_hunk_while_preserving_the_other_worktree_hunk() {
    let (repository, base, _) = two_hunks().await;
    select(&repository, Discard, &target(Unstaged, "file.txt"), hunk(0)).await;
    assert_eq!(
        repository.read("file.txt"),
        base.replacen("line-14\n", "changed-14\n", 1)
    );
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
}

#[tokio::test]
async fn a_hunk_is_staged_at_its_own_place_among_repeated_lines() {
    let block = "a\nb\nc\nX\nd\ne\nf\n";
    let repository = repository_with(&[("file.txt", &format!("top\n{}", block.repeat(6)))]).await;
    // The first hunk moves everything by one block, so that the new line number of the second hunk
    // is the old line number of an identical block.
    let added = (0..7).map(|line| format!("new {line}\n")).collect::<String>();
    let edited = format!("{}{}{}", block.repeat(3), block.replace('X', "Y"), block.repeat(2));
    repository.write("file.txt", format!("top\n{added}{edited}"));
    select(&repository, Stage, &target(Unstaged, "file.txt"), hunk(1)).await;
    assert_eq!(show(&repository, ":file.txt").await, format!("top\n{edited}"));
}

#[tokio::test]
async fn an_insertion_shown_without_context_is_staged_at_its_own_line() {
    let repository = repository_with(&[("file.txt", "1\n2\n3\n4\n5\n6\n7\n8\n")]).await;
    repository.write("file.txt", "new\nnew\nnew\n1\n2\n3\nINSERTED\n4\n5\n6\n7\n8\n");
    select(&repository, Stage, &target(Unstaged, "file.txt"), without_context(1)).await;
    assert_eq!(
        show(&repository, ":file.txt").await,
        "1\n2\n3\nINSERTED\n4\n5\n6\n7\n8\n"
    );
}

#[tokio::test]
async fn configured_diff_output_does_not_change_what_a_hunk_is_applied_to() {
    let base = numbered(9);
    let repository = repository_with(&[("f", &base), ("dir/f", &base), ("blank", "a\n\nb\n")]).await;
    for (name, value) in [
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("diff.srcPrefix", "x/y/"),
        ("diff.dstPrefix", "z/"),
        ("diff.suppressBlankEmpty", "true"),
    ] {
        repository.git(&["config", name, value]).await;
    }
    let changed = base.replace("line-5", "five");
    repository.write("dir/f", &changed);
    repository.write("blank", "a\n\nB\n");
    let target = target(Unstaged, "dir/f");
    // The renderer read this diff in the configured form; the token is about the files only.
    select(&repository, Stage, &target, hunk(0)).await;
    select(&repository, Stage, &super::fixtures::target(Unstaged, "blank"), hunk(0)).await;
    assert_eq!(show(&repository, ":dir/f").await, changed);
    assert_eq!(show(&repository, ":f").await, base);
    assert_eq!(show(&repository, ":blank").await, "a\n\nB\n");
}

#[tokio::test]
async fn selections_beside_a_last_line_without_a_newline_do_not_join_lines() {
    let repository = repository_with(&[("grown", "one\ntwo"), ("changed", "a\nb"), ("near", "a\nb\nc\nd")]).await;
    repository.write("grown", "one\ntwo\nthree\n");
    repository.write("changed", "a\nB");
    repository.write("near", "A\nb\nc\nd");
    select_lines(&repository, Stage, &target(Unstaged, "grown"), &["+three"])
        .await
        .unwrap();
    assert_eq!(show(&repository, ":grown").await, "one\ntwo\nthree\n");
    select_lines(&repository, Stage, &target(Unstaged, "changed"), &["+B"])
        .await
        .unwrap();
    assert_eq!(show(&repository, ":changed").await, "a\nb\nB");
    select_lines(&repository, Stage, &target(Unstaged, "near"), &["-a"])
        .await
        .unwrap();
    assert_eq!(show(&repository, ":near").await, "b\nc\nd");

    repository.git(&["reset", "--quiet"]).await;
    select_lines(&repository, Discard, &target(Unstaged, "changed"), &["-b"])
        .await
        .unwrap();
    assert_eq!(repository.read("changed"), "a\nb\nB");
}

#[tokio::test]
async fn a_hunk_keeps_bytes_that_are_not_utf8() {
    let repository = repository_with(&[("file.txt", "a\nb\nc\n")]).await;
    let content = b"a\ncaf\xe9\nc\n";
    repository.write("file.txt", content);
    select(&repository, Stage, &target(Unstaged, "file.txt"), hunk(0)).await;
    assert_eq!(blob(&repository, ":file.txt").await, content);
    repository.git(&["reset", "--quiet"]).await;
    let more = b"a\ncaf\xe9\nc\nd\n";
    repository.write("file.txt", more);
    select_lines(&repository, Discard, &target(Unstaged, "file.txt"), &["+d"])
        .await
        .unwrap();
    assert_eq!(bytes(&repository, "file.txt"), content);
}

#[cfg(unix)]
#[tokio::test]
async fn part_of_a_symbolic_link_cannot_be_selected() {
    let repository = TempRepo::init().await;
    let link = repository.path.join("link");
    symlink("old", &link).unwrap();
    commit_all(&repository).await;
    fs::remove_file(&link).unwrap();
    symlink("new", &link).unwrap();
    let target = target(Unstaged, "link");
    for action in [Stage, Discard] {
        let refusal = message(select_lines(&repository, action, &target, &["+new"]).await);
        assert_eq!(refusal, "Select the whole file for this metadata change.");
    }
    let refusal = preview(&repository, std::slice::from_ref(&target), Some(lines(0, &[2])))
        .await
        .map(|_| ());
    assert_eq!(message(refusal), "Select the whole file for this metadata change.");
    assert_eq!(show(&repository, ":link").await, "old");
    select(&repository, Stage, &target, hunk(0)).await;
    assert_eq!(show(&repository, ":link").await, "new");
}

#[tokio::test]
async fn a_selection_without_a_changed_line_is_refused() {
    let (repository, _, changed) = two_hunks().await;
    let target = target(Unstaged, "file.txt");
    for action in [Stage, Discard] {
        // The first line of the hunk is context; there is no hunk 7.
        for selection in [lines(0, &[0]), hunk(7), lines(0, &[90_000])] {
            message(try_select(&repository, action, &target, selection).await);
        }
    }
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
    assert_eq!(repository.read("file.txt"), changed);
    assert!(recovery(&repository).await.copies.is_empty());
}

#[tokio::test]
async fn a_stale_selection_changes_nothing() {
    let (repository, _, _) = two_hunks().await;
    let target = target(Unstaged, "file.txt");
    let snapshot = diff(&repository, &target).await.snapshot;
    repository.write("file.txt", "external edit\n");
    for action in [Stage, Discard] {
        assert_stale(apply(&repository, action, &target, snapshot.clone(), hunk(0)).await);
    }
    assert_eq!(repository.read("file.txt"), "external edit\n");
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
}

#[tokio::test]
async fn an_edit_during_the_recovery_copy_is_not_overwritten() {
    for selection in [FILE, hunk(0)] {
        let (repository, _, _) = two_hunks().await;
        let target = target(Unstaged, "file.txt");
        let snapshot = if selection.is_file() {
            Some(
                preview(&repository, std::slice::from_ref(&target), None)
                    .await
                    .unwrap()
                    .snapshot,
            )
        } else {
            diff(&repository, &target).await.snapshot
        };
        let file = repository.path.join("file.txt");
        let recorder = Recorder::before(&repository, move |command| {
            if command == "update-ref" {
                fs::write(&file, "external edit\n").unwrap();
            }
        });
        let input = request(&repository.path, Discard, &[target], snapshot, selection);
        assert_stale(apply_working_change(&recorder, &input).await);
        assert_eq!(repository.read("file.txt"), "external edit\n");
    }
}

// ---------------------------------------------------------------------------------------------
// Whole files: the index
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn rejects_a_stale_file_action_before_changing_the_index() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.write("file.txt", "first edit\n");
    let target = target(Unstaged, "file.txt");
    let snapshot = diff(&repository, &target).await.snapshot;
    repository.write("file.txt", "external edit\n");
    assert_stale(apply(&repository, Stage, &target, snapshot, FILE).await);
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
    assert_eq!(repository.read("file.txt"), "external edit\n");
}

#[tokio::test]
async fn stages_and_unstages_a_complete_crlf_file_without_changing_its_bytes() {
    let repository = repository_with(&[("file.txt", "one\ntwo\n")]).await;
    repository.git(&["config", "core.autocrlf", "false"]).await;
    let content = "one changed\r\ntwo\r\nthree";
    repository.write("file.txt", content);
    select(&repository, Stage, &target(Unstaged, "file.txt"), FILE).await;
    assert_eq!(repository.read("file.txt"), content);
    assert_eq!(show(&repository, ":file.txt").await, content);
    select(&repository, Unstage, &target(Staged, "file.txt"), FILE).await;
    assert_eq!(repository.read("file.txt"), content);
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
}

#[cfg(unix)]
#[tokio::test]
async fn handles_complete_file_actions_for_rename_deletion_symlink_binary_and_mode_changes() {
    let repository = TempRepo::init().await;
    let at = |path: &str| repository.path.join(path);
    repository.write("old name.txt", "rename me\n");
    repository.write("delete.txt", "delete me\n");
    repository.write("mode.txt", "mode\n");
    symlink("link-target.txt", at("link.txt")).unwrap();
    repository.write("binary.bin", [0, 1, 2, 3]);
    commit_all(&repository).await;
    fs::rename(at("old name.txt"), at("new name.txt")).unwrap();
    fs::remove_file(at("delete.txt")).unwrap();
    make_executable(&repository, "mode.txt");
    fs::remove_file(at("link.txt")).unwrap();
    symlink("link-target-two.txt", at("link.txt")).unwrap();
    repository.write("binary.bin", [0, 1, 2, 9]);

    let current = changes(&repository).await;
    let selected = targets(&[current.unstaged, current.untracked].concat());
    for path in ["new name.txt", "delete.txt", "binary.bin", "mode.txt", "link.txt"] {
        assert!(selected.iter().any(|target| target.path == path), "{path}");
    }
    for target in &selected {
        select(&repository, Stage, target, FILE).await;
    }
    let names = repository.git(&["diff", "--cached", "--name-status"]).await;
    for path in ["new name.txt", "delete.txt", "binary.bin", "mode.txt", "link.txt"] {
        assert!(names.contains(path), "{path}: {names}");
    }
    assert_eq!(repository.git(&["diff", "--name-only"]).await, "");
    repository.git(&["commit", "--quiet", "-m", "All kinds"]).await;
    // Create the staged set again without changing any bytes of the working tree.
    repository.git(&["reset", "--soft", "HEAD^"]).await;
    let staged = targets(&changes(&repository).await.staged);
    apply_all(&repository, Unstage, &staged).await.unwrap();
    assert_eq!(
        repository.git(&["write-tree"]).await,
        repository.git(&["rev-parse", "HEAD^{tree}"]).await
    );
    assert_eq!(repository.read("new name.txt"), "rename me\n");
    assert_eq!(fs::read_link(at("link.txt")).unwrap(), Path::new("link-target-two.txt"));
    assert_eq!(bytes(&repository, "binary.bin"), [0, 1, 2, 9]);
    assert!(!at("delete.txt").exists());
    assert!(executable(&repository, "mode.txt"));
}

#[tokio::test]
async fn stages_several_selected_files_in_one_action_and_leaves_the_rest_alone() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    for name in ["first.txt", "second.txt", "third.txt"] {
        repository.write(name, name);
    }
    repository.write("file.txt", "changed\n");
    let recorder = Recorder::new(&repository);
    let selected = [target(Untracked, "first.txt"), target(Untracked, "third.txt")];
    let input = request(&repository.path, Stage, &selected, None, FILE);
    apply_working_change(&recorder, &input).await.unwrap();
    assert_eq!(
        repository.git(&["diff", "--cached", "--name-only"]).await,
        "first.txt\nthird.txt"
    );
    // One write for the whole selection, not one Git process per file.
    assert_eq!(recorder.names(), ["status", "update-index"]);
}

#[tokio::test]
async fn unstages_several_files_in_one_action() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.write("first.txt", "first.txt\n");
    repository.write("second.txt", "second.txt\n");
    repository.git(&["add", "--all"]).await;
    let recorder = Recorder::new(&repository);
    let selected = [target(Staged, "first.txt"), target(Staged, "second.txt")];
    let input = request(&repository.path, Unstage, &selected, None, FILE);
    apply_working_change(&recorder, &input).await.unwrap();
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
    assert_eq!(repository.read("first.txt"), "first.txt\n");
    assert_eq!(recorder.names(), ["status", "reset"]);
}

#[tokio::test]
async fn unstages_only_the_file_whose_name_reads_like_a_pattern() {
    let repository = repository_with(&[("a[1].txt", "base\n"), ("a1.txt", "base\n")]).await;
    repository.write("a[1].txt", "chosen\n");
    repository.write("a1.txt", "staged\n");
    repository.git(&["add", "--all"]).await;
    // The staged text is nowhere else.
    repository.write("a1.txt", "edited again\n");
    apply(&repository, Unstage, &target(Staged, "a[1].txt"), None, FILE)
        .await
        .unwrap();
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "a1.txt");
    assert_eq!(show(&repository, ":a1.txt").await, "staged\n");
}

#[tokio::test]
async fn refuses_a_selection_that_no_longer_matches_the_working_tree() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.write("present.txt", "present\n");
    let present = target(Untracked, "present.txt");
    let gone = [present.clone(), target(Untracked, "vanished.txt")];
    assert_eq!(
        message(apply_all(&repository, Stage, &gone).await),
        "vanished.txt is no longer among the untracked changes. Refresh and try again."
    );
    let more = [present, target(Untracked, "vanished.txt"), target(Unstaged, "file.txt")];
    assert_eq!(
        message(apply_all(&repository, Stage, &more).await),
        "2 selected files are no longer in the expected changes. Refresh and try again."
    );
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "");
}

#[tokio::test]
async fn refuses_an_action_on_the_wrong_kind_of_change() {
    let (repository, _, _) = two_hunks().await;
    let cases = [
        (
            Stage,
            Ignored,
            FILE,
            "Ignored files cannot be staged or discarded from this view.",
        ),
        (Stage, Staged, FILE, "Only unstaged files can be staged."),
        (Unstage, Unstaged, FILE, "Only staged files can be unstaged."),
        (Unstage, Untracked, FILE, "Only staged files can be unstaged."),
        (
            Discard,
            Staged,
            FILE,
            "Only unstaged tracked files can be discarded by hunk or line.",
        ),
        (
            Discard,
            Untracked,
            FILE,
            "Only unstaged tracked files can be discarded by hunk or line.",
        ),
        (
            Stage,
            Untracked,
            hunk(0),
            "Untracked files can only be staged as a complete file.",
        ),
    ];
    for (action, area, selection, expected) in cases {
        let result = apply(&repository, action, &target(area, "file.txt"), None, selection).await;
        assert_eq!(message(result), expected);
    }
    assert_eq!(
        message(apply_all(&repository, Stage, &[]).await),
        "Select at least one changed file."
    );
}

#[tokio::test]
async fn unstages_a_file_in_an_unborn_repository_without_deleting_the_worktree_file() {
    let repository = TempRepo::init().await;
    repository.write("new.txt", "still here\n");
    repository.git(&["add", "--", "new.txt"]).await;
    select(&repository, Unstage, &target(Staged, "new.txt"), FILE).await;
    assert_eq!(repository.read("new.txt"), "still here\n");
    assert_eq!(repository.git(&["ls-files"]).await, "");
}

#[tokio::test]
async fn unstages_a_file_edited_after_staging_in_an_unborn_repository() {
    let repository = TempRepo::init().await;
    repository.write("edited", "staged\n");
    repository.write("other", "staged\n");
    repository.git(&["add", "--all"]).await;
    repository.write("edited", "edited\n");
    apply_all(
        &repository,
        Unstage,
        &[target(Staged, "edited"), target(Staged, "other")],
    )
    .await
    .unwrap();
    assert_eq!(repository.git(&["ls-files"]).await, "");
    assert_eq!(repository.read("edited"), "edited\n");
}

#[tokio::test]
async fn unstaging_a_copy_keeps_the_staged_change_of_its_origin() {
    let repository = repository_with(&[("origin", &numbered(30))]).await;
    repository.git(&["config", "status.renames", "copies"]).await;
    repository.write("origin", format!("{}staged\n", numbered(30)));
    repository.write("copy", format!("{}copied\n", numbered(30)));
    repository.git(&["add", "--all"]).await;
    let staged = changes(&repository).await.staged;
    let copy = staged.iter().find(|change| change.path == "copy").unwrap();
    assert_eq!(copy.status, RepositoryWorkingChangeStatus::Copied);
    apply_all(&repository, Unstage, &targets(std::slice::from_ref(copy)))
        .await
        .unwrap();
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "origin");
}

#[tokio::test]
async fn unstaging_a_rename_restores_the_old_name() {
    let repository = repository_with(&[("old", "content\n")]).await;
    repository.git(&["mv", "old", "new"]).await;
    apply_all(&repository, Unstage, &[renamed(Staged, "new", "old")])
        .await
        .unwrap();
    assert_eq!(repository.git(&["ls-files"]).await, "old");
    assert_eq!(repository.read("new"), "content\n");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_name_that_is_not_utf8_does_not_stop_the_other_files() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let repository = repository_with(&[("kept", "base\n")]).await;
    repository.write("plain", "new\n");
    let odd = repository.path.join(OsStr::from_bytes(b"odd\xff"));
    fs::write(&odd, "new\n").unwrap();
    let all = targets(&changes(&repository).await.untracked);
    assert_eq!(all.len(), 2);
    apply_all(&repository, Stage, &all).await.unwrap();
    assert_eq!(repository.git(&["ls-files"]).await, "kept\n\"odd\\377\"\nplain");
    apply_all(&repository, Unstage, &targets(&changes(&repository).await.staged))
        .await
        .unwrap();
    assert_eq!(repository.git(&["ls-files"]).await, "kept");

    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "names"]).await;
    fs::write(&odd, "edited\n").unwrap();
    let refusal = message(discard(&repository, &targets(&changes(&repository).await.unstaged)).await);
    assert!(refusal.contains("is not valid Unicode"), "{refusal}");
    assert_eq!(fs::read(&odd).unwrap(), b"edited\n");
}

/// On Windows the name is the short one of `.git`, and nothing can be written there.
#[cfg(not(windows))]
#[tokio::test]
async fn files_git_refuses_to_track_are_reported_unless_others_were_staged() {
    let repository = repository_with(&[("kept", "base\n")]).await;
    repository.git(&["config", "core.protectNTFS", "true"]).await;
    repository.write("git~1", "refused\n");
    let refused = target(Untracked, "git~1");
    assert_eq!(
        message(apply_all(&repository, Stage, std::slice::from_ref(&refused)).await),
        "Git staged none of the selected files: 'git~1'."
    );
    repository.write("fine", "new\n");
    apply_all(&repository, Stage, &[refused, target(Untracked, "fine")])
        .await
        .unwrap();
    assert_eq!(repository.git(&["diff", "--cached", "--name-only"]).await, "fine");
}

#[tokio::test]
async fn a_warning_does_not_make_staging_fail() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.git(&["config", "core.autocrlf", "input"]).await;
    repository.write("file.txt", "edited\r\n");
    // Git warns that the line endings will change.
    apply_all(&repository, Stage, &[target(Unstaged, "file.txt")])
        .await
        .unwrap();
    assert_eq!(show(&repository, ":file.txt").await, "edited\n");
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_file_leaves_the_index_as_it_was() {
    let repository = repository_with(&[("kept", "base\n")]).await;
    repository.write("a", "new\n");
    let secret = repository.write("secret", "new\n");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&secret).is_ok() {
        return; // Root reads everything.
    }
    let error = apply_all(
        &repository,
        Stage,
        &[target(Untracked, "a"), target(Untracked, "secret")],
    )
    .await
    .unwrap_err();
    assert!(error.is_git_command());
    assert_eq!(repository.git(&["ls-files"]).await, "kept");
}

#[tokio::test]
async fn a_lock_held_by_another_git_process_is_left_alone_and_nothing_is_staged() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.write("new.txt", "new\n");
    repository.write(".git/index.lock", "owned by another Git process");
    let error = apply_all(&repository, Stage, &[target(Untracked, "new.txt")])
        .await
        .unwrap_err();
    assert!(error.is_git_command());
    assert_eq!(repository.read(".git/index.lock"), "owned by another Git process");
    fs::remove_file(repository.git_dir().join("index.lock")).unwrap();
    assert_eq!(repository.git(&["ls-files", "--", "new.txt"]).await, "");
}

#[tokio::test]
async fn staging_a_deleted_file_leaves_the_directory_in_its_place_alone() {
    let repository = repository_with(&[("place", "base\n")]).await;
    fs::remove_file(repository.path.join("place")).unwrap();
    repository.write("place/inside", "untracked\n");
    apply_all(&repository, Stage, &[target(Unstaged, "place")])
        .await
        .unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "D  place\n?? place/");
}

#[tokio::test]
async fn staging_marks_a_conflict_as_resolved() {
    let repository = conflicted(&[]).await;
    repository.write("file.txt", "resolved\n");
    apply_all(&repository, Stage, &[target(Unstaged, "file.txt")])
        .await
        .unwrap();
    assert_eq!(repository.git(&["ls-files", "--unmerged"]).await, "");
    assert_eq!(show(&repository, ":file.txt").await, "resolved\n");
}

/// A merge that stopped with a conflict in `file.txt`. The other files are committed before it.
async fn conflicted(others: &[(&str, &str)]) -> TempRepo {
    let repository = repository_with(&[&[("file.txt", "base\n")], others].concat()).await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("file.txt", "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("file.txt", "main\n", "main").await;
    assert!(repository.try_git(&["merge", "topic"]).await.is_err());
    repository
}

// ---------------------------------------------------------------------------------------------
// Names that look like options or patterns
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn stages_and_diffs_literal_wildcard_bracket_and_colon_filenames_without_including_other_paths() {
    let literal = ["note*.txt", "[ab].txt", ":(glob)*.txt", "-x", ":x", ":(top)x", "*"];
    let neighbours = ["notes.txt", "a.txt", "x"];
    let all: Vec<&str> = literal.iter().chain(&neighbours).copied().collect();
    let mut repository = TempRepo::init().await;
    let mut environment = isolated_environment();
    environment.set("GIT_GLOB_PATHSPECS", "1");
    repository.runner = Arc::new(GitRunner::new(GitRunnerOptions {
        environment: Some(environment),
        ..GitRunnerOptions::default()
    }));
    for path in &all {
        repository.write(path, "original\n");
    }
    commit_all(&repository).await;
    let edit = || {
        for path in &all {
            repository.write(path, format!("edited {path}\n"));
        }
    };
    edit();
    let staged = |repository: &TempRepo| {
        let runner = repository.runner.clone();
        let cwd = repository.path.clone();
        async move {
            let output = runner
                .run(
                    &git_args!["diff", "--cached", "--name-only", "-z"],
                    RunOptions::new(cwd),
                )
                .await
                .unwrap();
            output
                .text()
                .split_terminator('\0')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        }
    };
    for path in literal {
        let one = target(Unstaged, path);
        assert_eq!(diff(&repository, &one).await.content.matches("diff --git ").count(), 1);
        apply(&repository, Stage, &one, None, FILE).await.unwrap();
        assert_eq!(staged(&repository).await, [path]);
        apply(&repository, Unstage, &target(Staged, path), None, FILE)
            .await
            .unwrap();
        assert!(staged(&repository).await.is_empty());
        select(&repository, Stage, &one, hunk(0)).await;
        assert_eq!(staged(&repository).await, [path]);
        select(&repository, Unstage, &target(Staged, path), hunk(0)).await;
        assert!(staged(&repository).await.is_empty());

        for whole in [true, false] {
            edit();
            if whole {
                discard(&repository, std::slice::from_ref(&one)).await.unwrap();
            } else {
                select(&repository, Discard, &one, hunk(0)).await;
            }
            for other in &all {
                let expected = if *other == path {
                    "original\n".to_owned()
                } else {
                    format!("edited {other}\n")
                };
                assert_eq!(repository.read(other), expected, "{other} after discarding {path}");
            }
        }
        edit();
    }
    // All of them in one discard.
    let together: Vec<Target> = literal.iter().map(|path| target(Unstaged, path)).collect();
    discard(&repository, &together).await.unwrap();
    for path in &all {
        assert_eq!(repository.read(path) == "original\n", literal.contains(path), "{path}");
    }
}

// ---------------------------------------------------------------------------------------------
// Discarding files
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn previews_multi_file_discard_without_mutation_rejects_stale_bytes_and_retains_a_recoverable_copy() {
    let repository = repository_with(&[
        ("file.txt", "base\n"),
        ("other.txt", "other base\n"),
        ("untouched.txt", "untouched base\n"),
    ])
    .await;
    repository.write("file.txt", "staged\n");
    repository.git(&["add", "--", "file.txt"]).await;
    repository.write("file.txt", "discard one\n");
    repository.write("other.txt", "discard two\n");
    repository.write("untouched.txt", "keep this work\n");
    repository.write("untracked.txt", "keep untracked\n");
    let selected = [target(Unstaged, "file.txt"), target(Unstaged, "other.txt")];
    let before = repository.git(&["diff", "--binary"]).await;
    let index = repository.git(&["ls-files", "--stage"]).await;
    let head = repository.head().await;
    let shown = preview(&repository, &selected, None).await.unwrap();
    assert_eq!(shown.files.len(), 2);
    assert_eq!(repository.git(&["diff", "--binary"]).await, before);
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);
    let document = repository.git_dir().join("git-workbench-recovery.json");
    assert!(!document.exists());

    repository.write("other.txt", "new external edit\n");
    let input = request(&repository.path, Discard, &selected, Some(shown.snapshot), FILE);
    assert_stale(apply_working_change(&*repository.runner, &input).await);
    assert_eq!(repository.read("file.txt"), "discard one\n");

    discard(&repository, &selected).await.unwrap();
    assert_eq!(repository.read("file.txt"), "staged\n");
    assert_eq!(repository.read("other.txt"), "other base\n");
    assert_eq!(repository.read("untouched.txt"), "keep this work\n");
    assert_eq!(repository.read("untracked.txt"), "keep untracked\n");
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);
    assert_eq!(repository.head().await, head);
    let copy = recovery(&repository).await.copies.remove(0);
    let commit = repository
        .git(&["rev-parse", &format!("refs/git-workbench/recovery/{}", copy.id)])
        .await;
    assert_eq!(show(&repository, &format!("{commit}:file.txt")).await, "discard one\n");
    assert_eq!(show(&repository, &format!("{commit}^2:file.txt")).await, "staged\n");
}

/// The preview of several files, read in one go, is what each file's own diff says.
#[cfg(unix)]
#[tokio::test]
async fn a_preview_of_many_files_equals_their_single_diffs() {
    let repository = TempRepo::init().await;
    let names = [
        "a",
        "a b",
        "a-b",
        "a/b",
        "caf\u{e9}",
        "tab\there",
        "quote\"d",
        "back\\slash",
        "new\nline",
        "gone",
        "binary",
        "image.png",
        "mode",
        "both",
        "type",
        "empty",
        "z",
    ];
    for name in names {
        repository.write(
            &if name == "a/b" {
                "dir/b".into()
            } else {
                name.to_string()
            },
            numbered(5),
        );
    }
    commit_all(&repository).await;
    for name in names {
        if name != "a/b" {
            repository.write(name, format!("diff --git a/x b/x\n{name}\n{}", numbered(4)));
        }
    }
    repository.write("dir/b", "Binary files a and b differ\n");
    fs::remove_file(repository.path.join("gone")).unwrap();
    repository.write("binary", [0, 1, 2]);
    repository.write("image.png", [0, 1, 2]);
    repository.write("mode", numbered(5));
    make_executable(&repository, "mode");
    make_executable(&repository, "both");
    fs::remove_file(repository.path.join("type")).unwrap();
    symlink("a", repository.path.join("type")).unwrap();
    repository.write("empty", "");
    for quote in ["true", "false"] {
        repository.git(&["config", "core.quotePath", quote]).await;
        let selected = targets(&changes(&repository).await.unstaged);
        assert_eq!(selected.len(), names.len());
        let many = preview(&repository, &selected, None).await.unwrap();
        for (one, shown) in selected.iter().zip(&many.files) {
            let alone = preview(&repository, std::slice::from_ref(one), None).await.unwrap();
            assert_eq!(*shown, alone.files[0], "{}", one.path);
            assert_eq!(shown.snapshot, diff(&repository, one).await.snapshot);
        }
        sample("repositoryDiscardPreviewSchema", &many);
    }
    // Ordinary files share one diff: there are fewer processes than files.
    let recorder = Recorder::new(&repository);
    let ordinary = [target(Unstaged, "a"), target(Unstaged, "z"), target(Unstaged, "gone")];
    let input = PreviewDiscardInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        targets: ordinary.to_vec(),
        selection: None,
    };
    let shown = preview_discard(&recorder, &input).await.unwrap();
    assert_eq!(recorder.names(), ["status", "diff"]);
    let request = request(&repository.path, Discard, &ordinary, Some(shown.snapshot), FILE);
    let recorder = Recorder::new(&repository);
    apply_working_change(&recorder, &request).await.unwrap();
    assert!(recorder.calls().len() <= 9, "{:?}", recorder.names());
}

/// Git shows a file that became a link as one that is deleted and one that is new.
#[cfg(unix)]
#[tokio::test]
async fn a_changed_type_is_staged_or_discarded_as_a_whole() {
    for base in ["base\n", ""] {
        let repository = repository_with(&[("file", base), ("other", "other\n")]).await;
        fs::remove_file(repository.path.join("file")).unwrap();
        symlink("other", repository.path.join("file")).unwrap();
        let one = target(Unstaged, "file");
        for action in [Stage, Discard] {
            for selection in [hunk(0), lines(0, &[0])] {
                assert_eq!(
                    message(try_select(&repository, action, &one, selection).await),
                    "This file changed its type, into a symbolic link for example. Select the whole file."
                );
            }
        }
        assert_no_copy_is_left(&repository).await;
        apply(&repository, Stage, &one, None, FILE).await.unwrap();
        assert_eq!(show(&repository, ":file").await, "other");
        repository.git(&["reset", "--quiet"]).await;
        discard(&repository, &[one]).await.unwrap();
        assert_eq!(repository.read("file"), base);
    }
}

/// Whole files and single lines.
#[tokio::test]
async fn recovery_gives_back_discarded_line_endings() {
    let repository = repository_with(&[("file.txt", "one\ntwo\n"), ("other.txt", "one\n")]).await;
    repository.git(&["config", "core.autocrlf", "input"]).await;
    let edited = "one\r\nTWO\r\nthree\n";
    let one = target(Unstaged, "file.txt");
    for selection in [FILE, hunk(0)] {
        repository.write("file.txt", edited);
        repository.write("other.txt", "one\r\nmore\r\n");
        if selection.is_file() {
            discard(&repository, std::slice::from_ref(&one)).await.unwrap();
        } else {
            try_select(&repository, Discard, &one, selection).await.unwrap();
        }
        assert_ne!(repository.read("file.txt"), edited);
        recover_newest(&repository).await;
        assert_eq!(repository.read("file.txt"), edited);
        repository.git(&["reset", "--quiet", "--hard"]).await;
        let copies = recovery(&repository).await.copies;
        assert!(copies.iter().all(|copy| !copy.pending));
        fs::remove_file(repository.git_dir().join("git-workbench-recovery.json")).unwrap();
    }
}

#[tokio::test]
async fn discarding_names_between_one_and_ten_thousand_files() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    let many: Vec<Target> = (0..10_001).map(|index| target(Unstaged, &index.to_string())).collect();
    for selected in [&[][..], &many] {
        let refusal = preview(&repository, selected, None).await.map(|_| ());
        assert_eq!(message(refusal), "Select between 1 and 10,000 tracked files.");
    }
}

/// The preview shows some of them; the review, the Recovery copy and the discard cover all.
#[tokio::test]
async fn discards_more_files_than_the_preview_shows() {
    let repository = TempRepo::init().await;
    let names: Vec<String> = (0..1_500).map(|index| format!("folder/file {index:04}")).collect();
    for name in &names {
        repository.write(name, "base\n");
    }
    commit_all(&repository).await;
    for name in &names {
        repository.write(name, format!("changed {name}\n"));
    }
    let selected = targets(&changes(&repository).await.unstaged);
    assert_eq!(selected.len(), 1_500);
    let shown = preview(&repository, &selected, None).await.unwrap();
    sample("repositoryDiscardPreviewSchema", &shown);
    assert_eq!(shown.files.len(), 100);

    // An edit of a file that was not shown is as much a change as any.
    repository.write(&names[1_400], "edited after the preview\n");
    let input = request(&repository.path, Discard, &selected, Some(shown.snapshot), FILE);
    assert_stale(apply_working_change(&*repository.runner, &input).await);
    assert_eq!(repository.read(&names[0]), format!("changed {}\n", names[0]));
    assert!(recovery(&repository).await.copies.is_empty());

    discard(&repository, &selected).await.unwrap();
    assert!(changes(&repository).await.unstaged.is_empty());
    let copy = recovery(&repository).await.copies.remove(0);
    assert_eq!(copy.title, "Discard 1500 selected files");
    let commit = copy.commit_id.unwrap();
    let saved = repository.git(&["diff", "--name-only", "HEAD", &commit]).await;
    assert_eq!(saved.lines().count(), 1_500);
    assert_eq!(
        show(&repository, &format!("{commit}:{}", names[1_400])).await,
        "edited after the preview\n"
    );
    // Staging takes as many.
    for name in &names {
        repository.write(name, "again\n");
    }
    let selected = targets(&changes(&repository).await.unstaged);
    apply_all(&repository, Stage, &selected).await.unwrap();
    assert_eq!(changes(&repository).await.staged.len(), 1_500);
}

#[tokio::test]
async fn a_file_that_is_too_long_to_show_is_discarded_with_the_others() {
    let repository = repository_with(&[("large", "base\n"), ("small", "base\n")]).await;
    repository.write("large", "a long line of text\n".repeat(MAXIMUM_PATCH_BYTES / 19));
    repository.write("small", "changed\n");
    let selected = [target(Unstaged, "large"), target(Unstaged, "small")];
    let shown = preview(&repository, &selected, None).await.unwrap();
    let paths: Vec<_> = shown.files.iter().map(|file| file.target.path().to_owned()).collect();
    assert_eq!(paths, ["small"]);
    // Alone it could not be shown at all.
    message(preview(&repository, &selected[..1], None).await.map(|_| ()));
    discard(&repository, &selected).await.unwrap();
    assert_eq!(repository.read("large"), "base\n");
}

/// Whether or not the preview shows it.
#[tokio::test]
async fn a_conflicted_file_among_many_stops_the_discard() {
    let repository = TempRepo::init().await;
    let names: Vec<String> = (0..120).map(|index| format!("{index:03}")).collect();
    for name in &names {
        repository.write(name, "base\n");
    }
    commit_all(&repository).await;
    repository.git(&["checkout", "--quiet", "-b", "other"]).await;
    repository.commit_file("119", "other\n", "other").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("119", "main\n", "main").await;
    repository.try_git(&["merge", "other"]).await.unwrap_err();
    for name in &names[..119] {
        repository.write(name, "changed\n");
    }
    let selected = targets(&changes(&repository).await.unstaged);
    assert_eq!(selected.len(), 120);
    let refusal = message(preview(&repository, &selected, None).await.map(|_| ()));
    assert!(refusal.starts_with("This file has conflicts."), "{refusal}");
}

#[tokio::test]
async fn a_directory_in_the_place_of_a_deleted_file_is_not_removed() {
    let repository = repository_with(&[("place", "base\n"), ("other", "base\n")]).await;
    fs::remove_file(repository.path.join("place")).unwrap();
    repository.write("place/deep/inside", "untracked work\n");
    let one = target(Unstaged, "place");
    let refusal = message(discard(&repository, std::slice::from_ref(&one)).await);
    assert_eq!(
        refusal,
        "'place' is in the place of the deleted file, so discarding could overwrite it without a Recovery copy. Move or delete it first."
    );
    message(apply(&repository, Discard, &one, Some("0".repeat(64)), hunk(0)).await);
    assert_eq!(repository.read("place/deep/inside"), "untracked work\n");
    assert!(recovery(&repository).await.copies.is_empty());
    // Empty directories hold no work.
    fs::remove_file(repository.path.join("place/deep/inside")).unwrap();
    discard(&repository, &[one]).await.unwrap();
    assert_eq!(repository.read("place"), "base\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_or_link_in_the_place_of_a_deleted_directory_is_not_removed() {
    for link in [false, true] {
        let repository = repository_with(&[("dir/file", "base\n")]).await;
        let outside = temporary_directory("git-workbench-outside-");
        fs::write(outside.path().join("file"), "outside\n").unwrap();
        let place = repository.path.join("dir");
        fs::remove_dir_all(&place).unwrap();
        if link {
            symlink(outside.path(), &place).unwrap();
        } else {
            fs::write(&place, "untracked work\n").unwrap();
        }
        let refusal = message(discard(&repository, &[target(Unstaged, "dir/file")]).await);
        assert!(
            refusal.starts_with("'dir' is in the place of 'dir/file', so"),
            "{refusal}"
        );
        assert_eq!(fs::symlink_metadata(&place).unwrap().is_symlink(), link);
        assert_eq!(fs::read(outside.path().join("file")).unwrap(), b"outside\n");
        assert!(recovery(&repository).await.copies.is_empty());
    }
}

async fn with_submodule() -> TempRepo {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    let source = repository.sibling("source");
    fs::create_dir(&source).unwrap();
    for args in [
        &["init", "--quiet", "--initial-branch=main"][..],
        &["config", "user.name", "Test"],
        &["config", "user.email", "test@example.test"],
    ] {
        repository.git_in(&source, args).await;
    }
    fs::write(source.join("inner"), "inner base\n").unwrap();
    repository.git_in(&source, &["add", "inner"]).await;
    repository.git_in(&source, &["commit", "--quiet", "-m", "inner"]).await;
    let url = source.to_str().unwrap();
    repository
        .git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            url,
            "sub",
        ])
        .await;
    repository.git(&["commit", "--quiet", "-m", "submodule"]).await;
    repository
}

#[tokio::test]
async fn changes_inside_a_submodule_are_neither_staged_nor_discarded() {
    let repository = with_submodule().await;
    repository.write("sub/inner", "uncommitted work\n");
    repository.write("file.txt", "edited\n");
    let sub = target(Unstaged, "sub");
    assert_eq!(
        message(apply_all(&repository, Stage, std::slice::from_ref(&sub)).await),
        "Nothing was staged: only files inside the submodule changed. Commit them in the submodule first."
    );
    repository.git(&["config", "submodule.recurse", "true"]).await;
    let refusal = message(discard(&repository, &[target(Unstaged, "file.txt"), sub.clone()]).await);
    assert!(
        refusal.starts_with("Changes in the submodule 'sub' cannot be discarded"),
        "{refusal}"
    );
    assert_eq!(repository.read("file.txt"), "edited\n");
    // Another file is discarded without touching the submodule.
    discard(&repository, &[target(Unstaged, "file.txt")]).await.unwrap();
    assert_eq!(repository.read("sub/inner"), "uncommitted work\n");

    // A changed commit is recorded, whatever else is changed inside.
    let inside = repository.path.join("sub");
    for args in [
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.test"],
        &["commit", "--quiet", "-am", "inside"],
    ] {
        repository.git_in(&inside, args).await;
    }
    apply_all(&repository, Stage, &[sub]).await.unwrap();
    let commit = repository.git_in(&inside, &["rev-parse", "HEAD"]).await;
    assert_eq!(repository.git(&["rev-parse", ":sub"]).await, commit);
}

#[tokio::test]
async fn nothing_is_discarded_while_git_cannot_save_a_copy() {
    // A conflict elsewhere.
    let repository = conflicted(&[("other", "base\n")]).await;
    repository.write("other", "work\n");
    let refusal = message(discard(&repository, &[target(Unstaged, "other")]).await);
    assert_eq!(
        refusal,
        "Git cannot save a Recovery copy while files have conflicts. Resolve and stage 'file.txt' before discarding changes."
    );
    assert_eq!(repository.read("other"), "work\n");
    // The conflicted file itself.
    let theirs = repository.read("file.txt");
    message(discard(&repository, &[target(Unstaged, "file.txt")]).await);
    assert_eq!(repository.read("file.txt"), theirs);

    // A file that is only marked to be added.
    let repository = repository_with(&[("other", "base\n")]).await;
    repository.write("other", "work\n");
    repository.write("intended", "new work\n");
    repository.git(&["add", "--intent-to-add", "intended"]).await;
    for path in ["other", "intended"] {
        let refusal = message(discard(&repository, &[target(Unstaged, path)]).await);
        assert_eq!(
            refusal,
            "Git cannot save a Recovery copy while a file is only marked to be added. Stage or unmark 'intended' before discarding changes."
        );
    }
    assert_eq!(repository.read("other"), "work\n");
    assert_eq!(repository.read("intended"), "new work\n");

    // Git fails for another reason.
    let repository = repository_with(&[("other", "base\n")]).await;
    repository.write("other", "work\n");
    let shown = preview(&repository, &[target(Unstaged, "other")], None).await.unwrap();
    let recorder = Recorder::before(&repository, {
        let lock = repository.git_dir().join("index.lock");
        move |command| {
            if command == "stash" {
                fs::write(&lock, "").unwrap();
            }
        }
    });
    let input = request(
        &repository.path,
        Discard,
        &[target(Unstaged, "other")],
        Some(shown.snapshot),
        FILE,
    );
    assert_eq!(
        message(apply_working_change(&recorder, &input).await),
        "Git could not save a recovery copy; no changes were discarded."
    );
    assert_eq!(repository.read("other"), "work\n");
    assert!(!recorder.names().contains(&String::from("restore")));
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_fails_after_the_files_are_restored_does_not_fail_the_discard() {
    let repository = repository_with(&[("file.txt", "base\n")]).await;
    repository.write("file.txt", "edited\n");
    hook(&repository, "post-checkout", "#!/bin/sh\nexit 1\n");
    discard(&repository, &[target(Unstaged, "file.txt")]).await.unwrap();
    assert_eq!(repository.read("file.txt"), "base\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_discard_that_stops_half_way_says_so() {
    let repository = repository_with(&[("a", "base\n"), ("locked/b", "base\n")]).await;
    repository.write("a", "edited\n");
    repository.write("locked/b", "edited\n");
    let directory = repository.path.join("locked");
    let mode = |mode| fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    if fs::write(directory.join("probe"), "").is_ok() {
        return; // Root writes everywhere.
    }
    let result = discard(&repository, &[target(Unstaged, "a"), target(Unstaged, "locked/b")]).await;
    let alone = discard(&repository, &[target(Unstaged, "locked/b")]).await;
    mode(0o755);
    // Only the one that did something is kept.
    assert_eq!(recovery(&repository).await.copies.len(), 1);
    assert_eq!(
        message(result),
        "Git could not discard all selected files: 1 of 2 are still changed. The files as they were are kept in Recovery."
    );
    // Git's own diagnostics, when nothing at all was discarded.
    assert!(alone.unwrap_err().is_git_command());
    assert_eq!(repository.read("a"), "base\n");
    assert_eq!(repository.read("locked/b"), "edited\n");
    recover_newest(&repository).await;
    assert_eq!(repository.read("locked/b"), "edited\n");
}

#[tokio::test]
async fn a_discard_that_changes_nothing_is_not_a_success() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "core.autocrlf", "false"]).await;
    repository.commit_file("file.txt", "one\r\n", "base").await;
    repository
        .commit_file(".gitattributes", "file.txt text eol=crlf\n", "attributes")
        .await;
    repository.write("file.txt", "one\r\n");
    // The file is shown as changed because staging it would normalize it; restoring writes the same
    // bytes.
    let unstaged = changes(&repository).await.unstaged;
    assert_eq!(paths(&unstaged), ["file.txt"]);
    let refusal = message(discard(&repository, &targets(&unstaged)).await);
    assert!(refusal.starts_with("Discarding changed nothing:"), "{refusal}");
    assert_no_copy_is_left(&repository).await;
}

/// The files are all still there, so nobody needs a copy of them in Recovery.
async fn assert_no_copy_is_left(repository: &TempRepo) {
    assert!(recovery(repository).await.copies.is_empty());
    assert_eq!(repository.git(&["for-each-ref", "refs/git-workbench"]).await, "");
}

#[tokio::test]
async fn an_edit_while_the_copy_is_saved_stops_the_discard_and_leaves_no_copy() {
    for selection in [FILE, hunk(0)] {
        let repository = repository_with(&[("file.txt", "base\n")]).await;
        repository.git(&["config", "core.autocrlf", "input"]).await;
        repository.write("file.txt", "edited\r\n");
        let one = target(Unstaged, "file.txt");
        let shown = preview(&repository, std::slice::from_ref(&one), Some(selection.clone())).await;
        let path = repository.path.join("file.txt");
        let runner = InterferingRunner::after(repository.runner.clone(), move |args| {
            if args[0] == "stash" {
                fs::write(&path, "written by an editor\n").unwrap();
            }
        });
        let input = request(
            &repository.path,
            Discard,
            &[one],
            Some(shown.unwrap().snapshot),
            selection,
        );
        assert_stale(apply_working_change(&runner, &input).await);
        assert_eq!(repository.read("file.txt"), "written by an editor\n");
        assert_no_copy_is_left(&repository).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Edits Git is set to ignore
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn no_action_touches_an_edit_git_is_set_to_ignore() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let base = numbered(20);
        let repository = repository_with(&[("n[e]ar", &base), ("near", &base), ("staged", &base)]).await;
        repository.git(&["update-index", mark, "--", "near"]).await;
        repository.write("near", "hidden work\n");
        repository.write("n[e]ar", base.replace("line-3\n", "x\n").replace("line-17\n", "y\n"));
        let one = target(Unstaged, "n[e]ar");
        select(&repository, Stage, &one, hunk(0)).await;
        select(&repository, Unstage, &target(Staged, "n[e]ar"), hunk(0)).await;
        select(&repository, Discard, &one, hunk(0)).await;
        apply(&repository, Stage, &one, None, FILE).await.unwrap();
        apply(&repository, Unstage, &target(Staged, "n[e]ar"), None, FILE)
            .await
            .unwrap();
        discard(&repository, &[one]).await.unwrap();
        assert_eq!(repository.read("n[e]ar"), base);
        assert_eq!(repository.read("near"), "hidden work\n", "{mark}");

        // The marked file is not a change, so it cannot be named.
        let named = preview(&repository, &[target(Unstaged, "near")], None).await;
        assert!(named.is_err());

        // Staged, then marked and edited: unstaging changes the index only.
        repository.write("staged", "staged\n");
        repository.git(&["add", "staged"]).await;
        repository.git(&["update-index", mark, "--", "staged"]).await;
        repository.write("staged", "hidden work\n");
        apply(&repository, Unstage, &target(Staged, "staged"), None, FILE)
            .await
            .unwrap();
        assert_eq!(repository.read("staged"), "hidden work\n", "{mark}");
    }
}

// ---------------------------------------------------------------------------------------------
// Recovery brings back what a discard took
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn recovery_restores_the_exact_bytes_and_mode_of_every_kind_of_discarded_file() {
    let repository = TempRepo::init().await;
    let at = |path: &str| repository.path.join(path);
    repository.write(".gitignore", "ignored/\n");
    for path in ["modified", "deleted", "mode", "both", "old", "ignored/tracked", "type"] {
        repository.write(path, numbered(8));
    }
    repository.write("binary", [0, 1, 2, 3]);
    symlink("modified", at("link")).unwrap();
    repository.git(&["add", "--all"]).await;
    repository.git(&["add", "--force", "ignored/tracked"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;

    let modified = b"caf\xe9\r\nno newline";
    repository.git(&["mv", "old", "renamed"]).await;
    repository.write("added", "staged\n");
    repository.git(&["add", "added"]).await;
    repository.write("added", "staged and edited\n");
    repository.write("renamed", format!("{}edited\n", numbered(8)));
    repository.write("modified", modified);
    fs::remove_file(at("deleted")).unwrap();
    make_executable(&repository, "mode");
    repository.write("both", "content and mode\n");
    make_executable(&repository, "both");
    repository.write("binary", [0, 255, 254, 0, 13, 10]);
    fs::remove_file(at("link")).unwrap();
    symlink("elsewhere", at("link")).unwrap();
    fs::remove_file(at("type")).unwrap();
    symlink("target", at("type")).unwrap();
    repository.write("ignored/tracked", "edited in an ignored directory\n");
    let index = repository.git(&["ls-files", "--stage"]).await;

    let before = changes(&repository).await;
    let selected = targets(&before.unstaged);
    assert_eq!(selected.len(), 10, "{selected:?}");
    discard(&repository, &selected).await.unwrap();
    assert!(changes(&repository).await.unstaged.is_empty());
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);

    recover_newest(&repository).await;
    assert_eq!(bytes(&repository, "modified"), modified);
    assert!(!at("deleted").exists());
    assert_eq!(repository.read("mode"), numbered(8));
    assert!(executable(&repository, "mode") && executable(&repository, "both"));
    assert!(!executable(&repository, "modified"));
    assert_eq!(repository.read("both"), "content and mode\n");
    assert_eq!(bytes(&repository, "binary"), [0, 255, 254, 0, 13, 10]);
    assert_eq!(fs::read_link(at("link")).unwrap(), Path::new("elsewhere"));
    assert_eq!(fs::read_link(at("type")).unwrap(), Path::new("target"));
    assert_eq!(repository.read("ignored/tracked"), "edited in an ignored directory\n");
    assert_eq!(repository.read("added"), "staged and edited\n");
    assert_eq!(repository.read("renamed"), format!("{}edited\n", numbered(8)));
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);
    let after = changes(&repository).await;
    assert_eq!(paths(&after.unstaged), paths(&before.unstaged));
    assert_eq!(paths(&after.staged), paths(&before.staged));
}

#[tokio::test]
async fn recovery_restores_a_discarded_hunk_and_discarded_lines() {
    for by_line in [false, true] {
        let (repository, _, changed) = two_hunks().await;
        let target = target(Unstaged, "file.txt");
        if by_line {
            select_lines(&repository, Discard, &target, &["+changed-2"])
                .await
                .unwrap();
        } else {
            select(&repository, Discard, &target, hunk(1)).await;
        }
        assert_ne!(repository.read("file.txt"), changed);
        recover_newest(&repository).await;
        assert_eq!(repository.read("file.txt"), changed);
    }
}

#[tokio::test]
async fn an_action_starts_a_fixed_number_of_git_processes() {
    let (repository, _, _) = two_hunks().await;
    let target = target(Unstaged, "file.txt");
    let snapshot = diff(&repository, &target).await.snapshot;
    for (action, expected) in [(Stage, 3), (Discard, 9)] {
        let recorder = Recorder::new(&repository);
        let input = request(
            &repository.path,
            action,
            std::slice::from_ref(&target),
            snapshot.clone(),
            hunk(0),
        );
        apply_working_change(&recorder, &input).await.unwrap();
        assert_eq!(recorder.calls().len(), expected, "{:?}", recorder.names());
        repository.git(&["reset", "--quiet"]).await;
    }
}

// ---------------------------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn results_and_requests_match_the_contract() {
    let (repository, _, _) = two_hunks().await;
    let one = target(Unstaged, "file.txt");
    let result = |action, targets: &[Target], selection, changes: RepositoryWorkingChanges| {
        RepositoryWorkingChangeActionResult {
            repository_id: repository_id(),
            action,
            targets: targets.to_vec(),
            selection,
            changes: Some(changes),
        }
    };
    let whole = Selection::Lines {
        hunk: 0,
        line_indexes: vec![1, 2],
        context_lines: Some(5),
        entire_file: Some(false),
    };
    for selection in [FILE, hunk(0), whole.clone(), lines(3, &[100_000])] {
        sample("repositoryWorkingChangeSelectionSchema", &selection);
        let shown = preview(&repository, std::slice::from_ref(&one), Some(selection.clone())).await;
        if let Ok(shown) = shown {
            sample("repositoryDiscardPreviewSchema", &shown);
        }
        sample(
            "repositoryDiscardPreviewRequestSchema",
            &RepositoryDiscardPreviewRequest {
                id: repository_id(),
                targets: vec![one.clone()],
                selection: Some(selection.clone()),
            },
        );
        for action in [Stage, Unstage, Discard] {
            sample(
                "repositoryWorkingChangeActionRequestSchema",
                &RepositoryWorkingChangeActionRequest {
                    id: repository_id(),
                    action,
                    targets: vec![one.clone()],
                    snapshot: Some("a".repeat(64)),
                    selection: selection.clone(),
                },
            );
        }
    }
    select(&repository, Stage, &one, hunk(0)).await;
    sample(
        "repositoryWorkingChangeActionResultSchema",
        &result(Stage, std::slice::from_ref(&one), hunk(0), changes(&repository).await),
    );
    discard(&repository, std::slice::from_ref(&one)).await.unwrap();
    sample(
        "repositoryWorkingChangeActionResultSchema",
        &RepositoryWorkingChangeActionResult {
            changes: None,
            ..result(Discard, &[one], FILE, changes(&repository).await)
        },
    );
}

#[test]
fn requests_are_validated_like_the_contract() {
    let parse = |value: serde_json::Value| -> bool {
        serde_json::from_value::<RepositoryWorkingChangeActionRequest>(value)
            .is_ok_and(|request| request.validate().is_ok())
    };
    let target = serde_json::json!({ "area": "unstaged", "path": "f", "previousPath": null });
    let build = |targets: Vec<serde_json::Value>, snapshot: serde_json::Value, selection: serde_json::Value| {
        serde_json::json!({
            "id": repository_id(), "action": "stage", "targets": targets, "snapshot": snapshot, "selection": selection,
        })
    };
    let token = serde_json::json!("a".repeat(64));
    let null = serde_json::Value::Null;
    let file = serde_json::json!({ "kind": "file" });
    let one = || vec![target.clone()];
    assert!(parse(build(one(), null.clone(), file.clone())));
    assert!(parse(build(vec![target.clone(); 10_000], null.clone(), file.clone())));
    assert!(!parse(build(vec![target.clone(); 10_001], null.clone(), file.clone())));
    assert!(!parse(build(vec![], null.clone(), file.clone())));
    assert!(!parse(build(one(), serde_json::json!("short"), file)));
    for (selection, valid) in [
        (serde_json::json!({ "kind": "hunk", "hunk": 1_000 }), true),
        (serde_json::json!({ "kind": "hunk", "hunk": 1_001 }), false),
        (
            serde_json::json!({ "kind": "hunk", "hunk": 0, "contextLines": 101 }),
            false,
        ),
        (
            serde_json::json!({ "kind": "hunk", "hunk": 0, "contextLines": null }),
            false,
        ),
        (serde_json::json!({ "kind": "hunk", "hunk": 0, "extra": 1 }), false),
        (
            serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [0, 100_000] }),
            true,
        ),
        (
            serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [100_001] }),
            false,
        ),
        (
            serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [-1] }),
            false,
        ),
        (
            serde_json::json!({ "kind": "lines", "hunk": 0, "lineIndexes": [] }),
            false,
        ),
    ] {
        assert_eq!(
            parse(build(one(), token.clone(), selection.clone())),
            valid,
            "{selection}"
        );
        assert!(!parse(build(one(), null.clone(), selection.clone())));
        assert!(!parse(build(vec![target.clone(); 2], token.clone(), selection)));
    }
    let discard = |count: usize, selection: Option<Selection>| {
        RepositoryDiscardPreviewRequest {
            id: repository_id(),
            targets: vec![super::fixtures::target(Unstaged, "f"); count],
            selection,
        }
        .validate()
        .is_ok()
    };
    assert!(discard(10_000, None) && discard(10_000, Some(FILE)) && discard(1, Some(hunk(0))));
    assert!(!discard(10_001, None) && !discard(0, None) && !discard(2, Some(hunk(0))));
}
