use std::path::PathBuf;

use super::RepositoryCommitPendingOperation as Pending;
use super::*;
use crate::repositories::stash_application::{begin_stash_application, STASH_APPLICATION_FILE};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

/// `file.txt` differs on `main` and on `feature`, and `main` is checked out.
async fn diverged() -> TempRepo {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository
        .commit_file("file.txt", "feature\n", "feature conflicting commit")
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("file.txt", "main\n", "main").await;
    repository
}

/// `main` with the commits `first`, `middle` and `latest`, all changing `file.txt`. Reverting
/// `middle` conflicts.
async fn revertible() -> TempRepo {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("file.txt", "middle\n", "middle").await;
    repository.commit_file("file.txt", "latest\n", "latest").await;
    repository
}

/// Runs a step that must stop, as Git reports with a failure status.
async fn stops(repository: &TempRepo, args: &[&str]) {
    let error = repository.try_git(args).await.expect_err("the operation stops");
    assert!(error.is_git_command(), "{error}");
}

async fn pending(repository: &TempRepo) -> Option<Pending> {
    let pending = detect_pending_operation(&repository.git_dir()).await.unwrap();
    if let Some(pending) = pending {
        sample("repositoryCommitPendingOperationSchema", &pending);
    }
    pending
}

async fn info(repository: &TempRepo) -> OperationInfo {
    let info = read_operation_info(&*repository.runner, &repository.path, &repository.git_dir())
        .await
        .unwrap();
    sample("repositoryConflictOperationSchema", &info.operation);
    info
}

fn operation_info(operation: RepositoryConflictOperation, label: &str, ours: &str, theirs: &str) -> OperationInfo {
    OperationInfo {
        operation,
        operation_label: label.to_owned(),
        ours_label: ours.to_owned(),
        theirs_label: theirs.to_owned(),
    }
}

async fn single_no_commit(repository: &TempRepo) -> Option<Pending> {
    read_single_no_commit_operation(&repository.git_dir()).await
}

async fn edit_state(repository: &TempRepo) -> RebaseEditState {
    let head = repository.head().await;
    read_rebase_edit_state(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        Some(&head),
    )
    .await
    .unwrap()
}

fn git_file(repository: &TempRepo, name: &str) -> PathBuf {
    repository.git_dir().join(name)
}

fn write_git_file(repository: &TempRepo, name: &str, content: impl AsRef<[u8]>) {
    let path = git_file(repository, name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[tokio::test]
async fn a_worktree_at_rest_has_no_operation() {
    let repository = TempRepo::with_commit().await;
    assert_eq!(pending(&repository).await, None);
    assert_eq!(single_no_commit(&repository).await, None);
    assert_eq!(edit_state(&repository).await, RebaseEditState::None);
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Unknown,
            "Unfinished conflict",
            "Current worktree",
            "Incoming change",
        )
    );
}

#[tokio::test]
async fn a_conflicted_merge_is_labelled_with_both_branches() {
    let repository = diverged().await;
    stops(&repository, &["merge", "feature"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Merge));
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Merge,
            "Merging branch 'feature' into 'main'",
            "Current 'main'",
            "Merged 'feature'",
        )
    );
    assert_eq!(edit_state(&repository).await, RebaseEditState::None);
    repository.git(&["merge", "--abort"]).await;
    assert_eq!(pending(&repository).await, None);
}

#[tokio::test]
async fn a_merge_paused_before_its_commit_is_pending() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("topic.txt", "topic\n", "topic change").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("main.txt", "main\n", "main change").await;
    repository.git(&["merge", "--no-commit", "--no-ff", "topic"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Merge));
    let message = read_git_dir_text(&repository.git_dir(), "MERGE_MSG").await.unwrap();
    assert!(message.contains("topic"), "{message}");
    repository.git(&["commit", "--quiet", "--no-edit"]).await;
    assert_eq!(pending(&repository).await, None);
}

#[tokio::test]
async fn a_merge_of_a_commit_no_reference_leads_to_has_a_generic_label() {
    let repository = diverged().await;
    repository.git(&["checkout", "--quiet", "--detach"]).await;
    stops(&repository, &["merge", "feature"]).await;
    repository.git(&["branch", "--quiet", "-D", "feature"]).await;
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Merge,
            "Merging branch 'incoming branch' into 'current branch'",
            "Current 'current branch'",
            "Merged 'incoming branch'",
        )
    );
}

#[tokio::test]
async fn a_squash_merge_is_pending_until_it_is_committed() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository
        .commit_file("feature.txt", "feature\n", "feature addition")
        .await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git(&["merge", "--squash", "feature"]).await;
    assert!(!path_exists(&git_file(&repository, "MERGE_HEAD")).await);
    assert_eq!(pending(&repository).await, Some(Pending::Squash));
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Merge,
            "Squashing commits into 'main'",
            "Current 'main'",
            "Squashed changes",
        )
    );
    repository.git(&["commit", "--quiet", "-m", "Squashed feature"]).await;
    assert_eq!(pending(&repository).await, None);
}

#[tokio::test]
async fn a_conflicted_rebase_is_labelled_in_replay_order() {
    let repository = diverged().await;
    repository.git(&["checkout", "--quiet", "feature"]).await;
    for backend in ["--merge", "--apply"] {
        stops(&repository, &["rebase", backend, "main"]).await;
        assert_eq!(pending(&repository).await, Some(Pending::Rebase), "{backend}");
        assert_eq!(
            info(&repository).await,
            operation_info(
                RepositoryConflictOperation::Rebase,
                "Rebase conflict while replaying 'feature'",
                "Rebase base 'main'",
                "Commit being replayed",
            ),
            "{backend}"
        );
        assert_eq!(edit_state(&repository).await, RebaseEditState::None, "{backend}");
        assert_eq!(single_no_commit(&repository).await, None);
        repository.git(&["rebase", "--abort"]).await;
        assert_eq!(pending(&repository).await, None, "{backend}");
    }
}

#[tokio::test]
async fn a_rebase_owns_the_conflict_even_beside_a_cherry_pick() {
    let repository = diverged().await;
    stops(&repository, &["cherry-pick", "feature"]).await;
    std::fs::create_dir(git_file(&repository, "rebase-merge")).unwrap();
    assert_eq!(pending(&repository).await, Some(Pending::Rebase));
    // Without its own files the rebase is still described.
    assert_eq!(info(&repository).await.ours_label, "Rebase base 'upstream'");
}

#[tokio::test]
async fn a_rebase_onto_an_unnamed_commit_shows_its_id() {
    let repository = diverged().await;
    repository.git(&["checkout", "--quiet", "feature"]).await;
    let onto = repository.git(&["rev-parse", "main"]).await;
    stops(&repository, &["rebase", "main"]).await;
    repository.git(&["branch", "--quiet", "-D", "main"]).await;
    // While stopped, HEAD is detached at the base; name-rev only considers references.
    assert_eq!(info(&repository).await.ours_label, format!("Rebase base '{onto}'"));
}

/// What happens to the commit before the one an interactive rebase stops at.
#[derive(Clone, Copy, PartialEq)]
enum Before {
    Kept,
    Rewritten,
    Dropped,
}

/// Stops an interactive rebase at `edit` on the second of three commits. Unless the commit before
/// it is kept, the rebase stops at a replayed copy. Returns the original commit.
async fn stopped_at_edit(before: Before) -> (TempRepo, String) {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("alpha.txt", "alpha\n", "Add Alpha").await;
    let edited = repository.commit_file("gamma.txt", "gamma\n", "Add Gamma").await;
    repository.commit_file("zeta.txt", "zeta\n", "Add Zeta").await;
    let script = match before {
        Before::Kept | Before::Rewritten => "sed -i.bak -e 2s/^pick/edit/",
        Before::Dropped => "sed -i.bak -e 1d -e 2s/^pick/edit/",
    };
    let args = if before == Before::Rewritten {
        // The same changes by another committer: every commit gets a new ID.
        git_args![
            "-c",
            "user.name=New Committer",
            "rebase",
            "-i",
            "--force-rebase",
            "HEAD~3"
        ]
    } else {
        git_args!["rebase", "-i", "HEAD~3"]
    };
    repository
        .runner
        .run(
            &args,
            RunOptions::new(&repository.path)
                .env("GIT_SEQUENCE_EDITOR", script)
                .env("GIT_EDITOR", ":"),
        )
        .await
        .unwrap();
    assert_eq!(pending(&repository).await, Some(Pending::Rebase));
    (repository, edited)
}

/// Records an amend the way the commit service does after a successful one.
async fn record_amend(repository: &TempRepo) {
    let stopped = read_git_dir_text(&repository.git_dir(), "rebase-merge/stopped-sha")
        .await
        .unwrap();
    let commit = repository.head().await;
    write_git_file(
        repository,
        "rebase-merge/git-workbench-amended",
        format!("{stopped}\n{commit}\n"),
    );
}

#[tokio::test]
async fn an_edit_stop_needs_an_amend_and_is_then_ready_to_continue() {
    let (repository, edited) = stopped_at_edit(Before::Kept).await;
    assert_eq!(repository.head().await, edited);
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);

    repository.write("gamma.txt", "Gamma amended content\n");
    repository.git(&["add", "--", "gamma.txt"]).await;
    // Staging alone is not an amend.
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);
    repository
        .git(&["commit", "--quiet", "--amend", "-m", "Gamma amended"])
        .await;
    // An amend made outside the application is recognised by what it changed.
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);
    record_amend(&repository).await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);

    repository.git(&["-c", "core.editor=:", "rebase", "--continue"]).await;
    assert_eq!(pending(&repository).await, None);
    assert_eq!(edit_state(&repository).await, RebaseEditState::None);
}

#[tokio::test]
async fn an_amend_that_changes_only_the_committer_counts_through_its_record() {
    let (repository, _) = stopped_at_edit(Before::Kept).await;
    repository
        .git(&[
            "-c",
            "user.name=New Committer",
            "commit",
            "--quiet",
            "--amend",
            "--no-edit",
        ])
        .await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);
    record_amend(&repository).await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);
    // The record is about one result: another HEAD is judged by its content again.
    repository
        .git(&[
            "-c",
            "user.name=Third Committer",
            "commit",
            "--quiet",
            "--amend",
            "--no-edit",
        ])
        .await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);
}

#[tokio::test]
async fn each_part_of_the_edit_signature_counts() {
    let (repository, _) = stopped_at_edit(Before::Kept).await;
    repository
        .git(&["commit", "--quiet", "--amend", "-m", "Another message"])
        .await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);
    repository
        .git(&["commit", "--quiet", "--amend", "-m", "Add Gamma"])
        .await;
    assert_eq!(
        edit_state(&repository).await,
        RebaseEditState::NeedsAmend,
        "the original message is back"
    );
    repository
        .git(&[
            "commit",
            "--quiet",
            "--amend",
            "--no-edit",
            "--author=Other Author <other@example.test>",
        ])
        .await;
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);
}

#[tokio::test]
async fn a_commit_replayed_onto_a_new_parent_still_needs_an_amend() {
    let (repository, edited) = stopped_at_edit(Before::Rewritten).await;
    assert_ne!(repository.head().await, edited);
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);
}

#[tokio::test]
async fn a_commit_replayed_onto_a_new_parent_with_a_new_tree_reads_as_edited() {
    // Dropping an earlier commit changes the tree of the copy the rebase stops at, so the content
    // comparison takes it for an amend.
    let (repository, edited) = stopped_at_edit(Before::Dropped).await;
    assert_ne!(repository.head().await, edited);
    assert_eq!(edit_state(&repository).await, RebaseEditState::ReadyToContinue);
}

#[tokio::test]
async fn an_edit_stop_needs_every_piece_of_its_evidence() {
    let (repository, edited) = stopped_at_edit(Before::Kept).await;
    let git_dir = repository.git_dir();
    let state = |head: Option<String>| {
        let (runner, path, git_dir) = (repository.runner.clone(), repository.path.clone(), git_dir.clone());
        async move { read_rebase_edit_state(&*runner, &path, &git_dir, head.as_deref()).await }
    };
    assert_eq!(state(None).await.unwrap(), RebaseEditState::None);
    assert_eq!(state(Some(String::new())).await.unwrap(), RebaseEditState::None);
    // A commit Git cannot show is not taken for an amended one.
    assert_eq!(state(Some("f".repeat(40))).await.unwrap(), RebaseEditState::NeedsAmend);

    let done = std::fs::read_to_string(git_file(&repository, "rebase-merge/done")).unwrap();
    // Comments and blank lines after the step do not hide it; a later step does.
    write_git_file(
        &repository,
        "rebase-merge/done",
        format!("{}\r\n# comment\r\n\r\n", done.trim_end()),
    );
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend);
    write_git_file(
        &repository,
        "rebase-merge/done",
        format!("{done}pick {edited} # next\n"),
    );
    assert_eq!(edit_state(&repository).await, RebaseEditState::None);
    write_git_file(&repository, "rebase-merge/done", &done);

    write_git_file(&repository, "rebase-merge/stopped-sha", &edited[..7]);
    assert_eq!(edit_state(&repository).await, RebaseEditState::None, "abbreviated");
    std::fs::remove_file(git_file(&repository, "rebase-merge/stopped-sha")).unwrap();
    assert_eq!(edit_state(&repository).await, RebaseEditState::None, "missing");
    write_git_file(&repository, "rebase-apply/stopped-sha", format!("{edited}\n"));
    assert_eq!(edit_state(&repository).await, RebaseEditState::NeedsAmend, "fallback");
}

#[tokio::test]
async fn a_conflicted_cherry_pick_is_labelled_with_its_commit() {
    let repository = diverged().await;
    stops(&repository, &["cherry-pick", "feature"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick));
    assert_eq!(single_no_commit(&repository).await, None);
    let labels = operation_info(
        RepositoryConflictOperation::CherryPick,
        "Cherry-pick conflict on 'main'",
        "Current 'main'",
        "Cherry-picked 'feature'",
    );
    assert_eq!(info(&repository).await, labels);

    let commit = repository.git(&["rev-parse", "feature"]).await;
    repository.git(&["branch", "--quiet", "-D", "feature"]).await;
    assert_eq!(
        info(&repository).await.theirs_label,
        format!("Cherry-picked '{}'", &commit[..7])
    );
}

/// The form the history service uses: a revision set makes Git keep the sequencer's options.
#[tokio::test]
async fn a_no_commit_cherry_pick_conflict_is_one_operation_until_it_is_quit() {
    let repository = diverged().await;
    stops(&repository, &["cherry-pick", "--no-commit", "feature^!"]).await;
    assert!(!path_exists(&git_file(&repository, "CHERRY_PICK_HEAD")).await);
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick));
    assert_eq!(single_no_commit(&repository).await, Some(Pending::CherryPick));
    // Only the sequencer's list names the commit in this state.
    assert_eq!(info(&repository).await.theirs_label, "Cherry-picked 'feature'");
    let commit = repository.git(&["rev-parse", "feature"]).await;
    repository.git(&["branch", "--quiet", "-m", "feature", "topic"]).await;
    assert_eq!(info(&repository).await.theirs_label, "Cherry-picked 'topic'");
    repository.git(&["branch", "--quiet", "-D", "topic"]).await;
    let label = format!("Cherry-picked '{}'", &commit[..7]);
    assert_eq!(info(&repository).await.theirs_label, label);

    repository.write("file.txt", "resolved\n");
    repository.git(&["add", "--", "file.txt"]).await;
    repository.git(&["commit", "--quiet", "-m", "Reviewed pick"]).await;
    assert_eq!(single_no_commit(&repository).await, Some(Pending::CherryPick));
    repository.git(&[Pending::CherryPick.as_str(), "--quit"]).await;
    assert_eq!(pending(&repository).await, None);
    assert_eq!(single_no_commit(&repository).await, None);
}

#[tokio::test]
async fn a_clean_no_commit_cherry_pick_leaves_nothing_pending() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("feature.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git(&["cherry-pick", "--no-commit", "feature"]).await;
    assert_eq!(
        repository.git(&["diff", "--cached", "--name-only"]).await,
        "feature.txt"
    );
    assert_eq!(pending(&repository).await, None);
    assert_eq!(single_no_commit(&repository).await, None);
}

#[tokio::test]
async fn a_series_of_picks_stays_pending_between_its_commits() {
    let repository = diverged().await;
    repository.git(&["checkout", "--quiet", "feature"]).await;
    repository.commit_file("file.txt", "feature two\n", "second pick").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    stops(&repository, &["cherry-pick", "feature~1", "feature"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick));

    repository.write("file.txt", "resolved\n");
    repository.git(&["add", "--", "file.txt"]).await;
    repository.git(&["commit", "--quiet", "-m", "first pick"]).await;
    // Committing removed CHERRY_PICK_HEAD; the list of remaining picks still says what is running.
    assert!(!path_exists(&git_file(&repository, "CHERRY_PICK_HEAD")).await);
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick));
    assert_eq!(single_no_commit(&repository).await, None);
    repository.git(&["cherry-pick", "--quit"]).await;
    assert_eq!(pending(&repository).await, None);

    // The same series without commits is still not a single operation.
    stops(&repository, &["cherry-pick", "--no-commit", "feature~1", "feature"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick));
    assert_eq!(single_no_commit(&repository).await, None);
}

#[tokio::test]
async fn a_conflicted_revert_is_labelled_with_its_commit() {
    let repository = revertible().await;
    stops(&repository, &["revert", "--no-edit", "HEAD~1"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Revert));
    assert_eq!(single_no_commit(&repository).await, None);
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Revert,
            "Revert conflict on 'main'",
            "Current 'main'",
            "Reverted 'main~1'",
        )
    );
    repository.git(&["revert", "--abort"]).await;
    assert_eq!(pending(&repository).await, None);
}

#[tokio::test]
async fn a_no_commit_revert_conflict_is_one_operation() {
    let repository = revertible().await;
    stops(&repository, &["revert", "--no-commit", "HEAD~1^!"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Revert));
    assert_eq!(single_no_commit(&repository).await, Some(Pending::Revert));
    assert_eq!(info(&repository).await.theirs_label, "Reverted 'main~1'");
}

#[tokio::test]
async fn a_clean_no_commit_revert_stays_pending() {
    let repository = revertible().await;
    repository.git(&["revert", "--no-commit", "HEAD"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Revert));
    assert_eq!(single_no_commit(&repository).await, None);
}

#[tokio::test]
async fn a_series_of_reverts_stays_pending_between_its_commits() {
    let repository = revertible().await;
    stops(&repository, &["revert", "--no-edit", "HEAD~1", "HEAD~2"]).await;
    std::fs::remove_file(git_file(&repository, "REVERT_HEAD")).unwrap();
    assert_eq!(pending(&repository).await, Some(Pending::Revert));
    assert_eq!(info(&repository).await.theirs_label, "Reverted 'main~1'");
    write_git_file(&repository, "sequencer/todo", "revert --help\n");
    assert_eq!(info(&repository).await.theirs_label, "Reverted 'selected commit'");
}

#[tokio::test]
async fn a_stash_application_is_pending_while_its_record_exists() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "saved\n");
    repository.git(&["stash", "push", "--quiet", "-m", "Saved value"]).await;
    repository.commit_file("file.txt", "main\n", "Main value").await;
    let source = repository.git(&["rev-parse", "stash@{0}"]).await;
    let git_dir = repository.git_dir();
    begin_stash_application(&*repository.runner, &repository.path, &git_dir, &source, None)
        .await
        .unwrap();
    stops(&repository, &["stash", "apply"]).await;
    assert_eq!(pending(&repository).await, Some(Pending::Stash));
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Stash,
            &format!("Applying stash {} to 'main'", &source[..7]),
            "Current 'main'",
            "Stashed changes",
        )
    );

    // A record that cannot be trusted is a failure, not "nothing in progress"...
    write_git_file(&repository, STASH_APPLICATION_FILE, "{}");
    let error = detect_pending_operation(&git_dir).await.unwrap_err();
    assert_eq!(
        error.as_expected().unwrap().message,
        "The saved stash-application state could not be read. Its Git stash has been retained."
    );
    // The conflicts are shown all the same.
    let unknown = info(&repository).await;
    assert_eq!(unknown.operation, RepositoryConflictOperation::Unknown);
    // ...but Git's own operations are found first.
    write_git_file(&repository, "SQUASH_MSG", "squash");
    assert_eq!(pending(&repository).await, Some(Pending::Squash));
}

#[tokio::test]
async fn a_linked_worktree_has_its_own_state() {
    let repository = diverged().await;
    let linked = repository.sibling("linked");
    repository
        .git(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            linked.to_str().unwrap(),
            "main",
        ])
        .await;
    let args = git_args!["merge", "feature"];
    assert!(repository.runner.run(&args, RunOptions::new(&linked)).await.is_err());
    let git_dir = PathBuf::from(repository.git_in(&linked, &["rev-parse", "--absolute-git-dir"]).await);
    assert_eq!(detect_pending_operation(&git_dir).await.unwrap(), Some(Pending::Merge));
    assert_eq!(pending(&repository).await, None);
    let info = read_operation_info(&*repository.runner, &linked, &git_dir)
        .await
        .unwrap();
    assert_eq!(info.operation_label, "Merging branch 'feature' into 'linked'");
}

#[tokio::test]
async fn the_sequencer_files_are_read_strictly() {
    let repository = TempRepo::with_commit().await;
    let todo = |content: &str| write_git_file(&repository, "sequencer/todo", content);
    let opts = |content: &str| write_git_file(&repository, "sequencer/opts", content);

    // Options without a list, and a list without the option.
    opts("[options]\n\tno-commit = true\n");
    assert_eq!(single_no_commit(&repository).await, None);
    todo("# comment\npick 1111111 one\n");
    assert_eq!(single_no_commit(&repository).await, Some(Pending::CherryPick));
    for value in ["no-commit=true", "no-commit\t =\n true", "x\r\nno-commit = true\r\n"] {
        opts(value);
        assert_eq!(
            single_no_commit(&repository).await,
            Some(Pending::CherryPick),
            "{value:?}"
        );
    }
    for value in ["no-commit = false", "no-commit true", "commit = true", "no-commit"] {
        opts(value);
        assert_eq!(single_no_commit(&repository).await, None, "{value:?}");
    }

    opts("no-commit = true");
    todo("revert 1111111 one\r\n");
    assert_eq!(single_no_commit(&repository).await, Some(Pending::Revert));
    assert_eq!(pending(&repository).await, Some(Pending::Revert));
    todo("revert 1111111 one\npick 2222222 two\n");
    assert_eq!(single_no_commit(&repository).await, None);
    assert_eq!(pending(&repository).await, Some(Pending::CherryPick), "picks win");
    todo("# pick 1111111\n picked\npick\n");
    assert_eq!(pending(&repository).await, None);
}

#[tokio::test]
async fn the_commit_reader_treats_what_it_cannot_use_as_absent() {
    let repository = TempRepo::init().await;
    let git_dir = repository.git_dir();
    let read = |content: &[u8]| {
        write_git_file(&repository, "sample", content);
        let git_dir = git_dir.clone();
        async move { read_git_dir_text(&git_dir, "sample").await }
    };
    assert_eq!(
        read(b"  one\r\ntwo\rthree \n\n").await.as_deref(),
        Some("  one\ntwo\nthree ")
    );
    assert_eq!(read(b"text \xff\n").await.as_deref(), Some("text \u{fffd}"));
    assert_eq!(read(b"").await, None);
    assert_eq!(read(b" \r\n\t\n").await, None);
    assert_eq!(read("\u{feff}\n".as_bytes()).await, None);
    assert_eq!(read(&vec![b'x'; 65_536]).await.map(|text| text.len()), Some(65_536));
    assert_eq!(read(&vec![b'x'; 65_537]).await, None);
    assert_eq!(read_git_dir_text(&git_dir, "missing").await, None);
    assert_eq!(read_git_dir_text(&git_dir, "refs").await, None, "a directory");
    assert_eq!(read_git_dir_text(&git_dir, "HEAD/below").await, None);
}

#[tokio::test]
async fn the_conflict_reader_refuses_what_it_cannot_read_safely() {
    let repository = TempRepo::init().await;
    let git_dir = repository.git_dir();
    let read = |content: &[u8]| {
        write_git_file(&repository, "sample", content);
        let git_dir = git_dir.clone();
        async move { git_dir_text(&git_dir, "sample").await }
    };
    assert_eq!(
        read(b"  one\r\ntwo \n\n").await.unwrap().as_deref(),
        Some("one\r\ntwo"),
        "trimmed at both ends, line endings kept"
    );
    assert_eq!(read(b" \n").await.unwrap(), None);
    assert_eq!(
        read(&vec![b'x'; 65_536]).await.unwrap().map(|text| text.len()),
        Some(65_536)
    );
    assert_eq!(git_dir_text(&git_dir, "missing").await.unwrap(), None);

    let refused = |error: Error| {
        assert_eq!(
            error.downcast_ref::<ConflictRequestError>(),
            Some(&ConflictRequestError::new(
                "Git operation metadata could not be read safely."
            ))
        );
    };
    refused(read(&vec![b'x'; 65_537]).await.unwrap_err());
    refused(git_dir_text(&git_dir, "refs").await.unwrap_err());
    #[cfg(unix)]
    {
        let error = git_dir_text(&git_dir, "HEAD/below").await.unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_commit_reader_follows_symbolic_links() {
    let repository = diverged().await;
    let git_dir = repository.git_dir();
    stops(&repository, &["merge", "feature"]).await;
    std::fs::rename(git_dir.join("MERGE_HEAD"), git_dir.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("elsewhere", git_dir.join("MERGE_HEAD")).unwrap();
    assert!(read_git_dir_text(&git_dir, "MERGE_HEAD").await.is_some());
    assert_eq!(pending(&repository).await, Some(Pending::Merge));
    assert!(git_dir_text(&git_dir, "MERGE_HEAD").await.is_err());
    // The conflicts can be shown without the name of the other side.
    assert_eq!(
        info(&repository).await,
        operation_info(
            RepositoryConflictOperation::Merge,
            "Merging branch 'incoming branch' into 'main'",
            "Current 'main'",
            "Merged 'incoming branch'",
        )
    );

    std::fs::remove_file(git_dir.join("elsewhere")).unwrap();
    assert_eq!(pending(&repository).await, None, "a dangling link leads nowhere");
}

#[tokio::test]
async fn optional_reads_tell_a_refusal_from_a_failure() {
    let repository = TempRepo::init().await;
    let (runner, path) = (&*repository.runner, repository.path.as_path());
    let missing = git_args!["config", "--get", "workbench.missing"];
    assert_eq!(optional_output(runner, path, &missing).await.unwrap(), None);
    assert_eq!(optional_trimmed_output(runner, path, &missing).await.unwrap(), None);

    repository.git(&["config", "workbench.value", "  kept  "]).await;
    let value = git_args!["config", "--get", "workbench.value"];
    assert_eq!(
        optional_output(runner, path, &value).await.unwrap().as_deref(),
        Some("  kept  ")
    );
    assert_eq!(
        optional_trimmed_output(runner, path, &value).await.unwrap().as_deref(),
        Some("kept")
    );
    repository.git(&["config", "workbench.empty", ""]).await;
    let empty = git_args!["config", "--get", "workbench.empty"];
    assert_eq!(optional_output(runner, path, &empty).await.unwrap(), None);

    // The label reader is bounded far below the commit reader.
    repository
        .git(&["config", "workbench.long", &"x".repeat(9 * 1024)])
        .await;
    let long = git_args!["config", "--get", "workbench.long"];
    assert!(optional_output(runner, path, &long).await.unwrap().is_some());
    assert!(optional_trimmed_output(runner, path, &long)
        .await
        .unwrap_err()
        .is_output_limit());

    let elsewhere = repository.sibling("missing");
    assert!(optional_output(runner, &elsewhere, &value).await.is_err());
    assert!(optional_trimmed_output(runner, &elsewhere, &value).await.is_err());
}

#[test]
fn shortens_references_for_labels() {
    assert_eq!(short_reference("refs/heads/feature/one"), "feature/one");
    assert_eq!(short_reference("refs/remotes/origin/main"), "origin/main");
    assert_eq!(short_reference("refs/tags/v1"), "v1");
    assert_eq!(short_reference("refs/notes/x"), "refs/notes/x");
    assert_eq!(short_reference("main~3^2"), "main~3^2");
    assert_eq!(short_reference("refs/heads/refs/heads/x"), "refs/heads/x");
    assert_eq!(short_reference("undefined  main"), "main");
    assert_eq!(short_reference("undefined"), "undefined");
    assert_eq!(short_reference("undefined-behaviour"), "undefined-behaviour");
    assert_eq!(short_reference(&"x".repeat(300)).len(), 200);
}

#[test]
fn operations_are_spelled_and_named_as_the_renderer_expects() {
    for (operation, spelling, label) in [
        (Pending::Stash, "stash", "A stash application"),
        (Pending::Merge, "merge", "A merge"),
        (Pending::Squash, "squash", "A squash merge"),
        (Pending::CherryPick, "cherry-pick", "A cherry-pick"),
        (Pending::Revert, "revert", "A revert"),
        (Pending::Rebase, "rebase", "A rebase"),
    ] {
        assert_eq!(sample("repositoryCommitPendingOperationSchema", &operation), spelling);
        assert_eq!(operation.as_str(), spelling);
        assert_eq!(pending_operation_label(operation), label);
    }
    for operation in [
        RepositoryConflictOperation::Merge,
        RepositoryConflictOperation::Rebase,
        RepositoryConflictOperation::CherryPick,
        RepositoryConflictOperation::Revert,
        RepositoryConflictOperation::Stash,
        RepositoryConflictOperation::Unknown,
    ] {
        assert_eq!(
            sample("repositoryConflictOperationSchema", &operation),
            operation.as_str()
        );
    }
    for (state, spelling) in [
        (RebaseEditState::None, "none"),
        (RebaseEditState::NeedsAmend, "needs-amend"),
        (RebaseEditState::ReadyToContinue, "ready-to-continue"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), spelling);
    }
}
