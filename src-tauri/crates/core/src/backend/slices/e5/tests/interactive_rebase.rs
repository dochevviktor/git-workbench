//! `interactive-rebase.test.ts`, "F18 interactive rebase": all sixteen blocks.
//!
//! The amendments at an `edit` stop go through `repository:commit`, and a restart is a new
//! backend on the same profile.

use serde_json::{json, Value};

use super::{failed, succeeded, Fixture};
use crate::dto::{FailureReason, OperationStatus, RepositoryOperation};
use crate::error::ErrorCode;
use crate::ipc::channels::*;
use crate::testing::TempRepo;

/// `Base`, then one commit for each of six files. Returns the fixture and the base commit.
async fn fixture() -> (Fixture, String) {
    let repository = TempRepo::init().await;
    repository.git(&["config", "commit.gpgsign", "false"]).await;
    repository.write("base.txt", "base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Base"]).await;
    let base = repository.head().await;
    for name in ["Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta"] {
        repository.write(&format!("{}.txt", name.to_lowercase()), format!("{name}\n"));
        repository.git(&["add", "--all"]).await;
        repository
            .git(&["commit", "--quiet", "-m", &format!("Add {name}")])
            .await;
    }
    (Fixture::over(repository).await, base)
}

async fn read_plan(f: &Fixture, request: Value) -> Value {
    f.value(REPOSITORY_GET_INTERACTIVE_REBASE_PLAN, request).await
}

async fn plan_onto(f: &Fixture, onto: Option<&str>) -> Value {
    read_plan(f, json!({ "id": f.id, "ontoCommitId": onto })).await
}

/// A commit of a plan as a request names it.
fn row(commit: &Value) -> Value {
    let mut row = json!({
        "commitId": commit["commitId"],
        "action": commit["action"],
        "subject": commit["subject"],
        "body": commit["body"],
    });
    if let Some(message) = commit.get("combinedMessage") {
        row["combinedMessage"] = message.clone();
    }
    row
}

/// The rows of a plan in its order, each changed by `change`.
fn rows(plan: &Value, change: impl Fn(&mut Value)) -> Vec<Value> {
    let commits = plan["commits"].as_array().expect("the commits of a plan");
    commits
        .iter()
        .map(|commit| {
            let mut row = row(commit);
            change(&mut row);
            row
        })
        .collect()
}

fn unchanged(plan: &Value) -> Vec<Value> {
    rows(plan, |_| {})
}

/// The row of the commit with this subject, with `changes` over it.
fn row_of(plan: &Value, subject: &str, changes: Value) -> Value {
    let commits = plan["commits"].as_array().expect("the commits of a plan");
    let commit = commits
        .iter()
        .find(|commit| commit["subject"] == subject)
        .unwrap_or_else(|| panic!("no commit {subject}"));
    let mut row = row(commit);
    for (key, value) in changes.as_object().expect("changes") {
        row[key] = value.clone();
    }
    row
}

fn act(row: &mut Value, subject: &str, action: &str) {
    if row["subject"] == subject {
        row["action"] = json!(action);
    }
}

fn request(plan: &Value, actions: Vec<Value>, overrides: Value) -> Value {
    let mut request = json!({
        "id": plan["repositoryId"],
        "ontoCommitId": plan["ontoCommitId"],
        "snapshot": plan["snapshot"],
        "actions": actions,
        "autosquash": false,
        "autostash": false,
    });
    for (key, value) in overrides.as_object().expect("overrides") {
        request[key] = value.clone();
    }
    request
}

async fn start(f: &Fixture, request: Value) -> RepositoryOperation {
    f.operation(REPOSITORY_START_INTERACTIVE_REBASE, request).await
}

fn text(value: &Value) -> &str {
    value.as_str().expect("text")
}

// "protects a dependent branch that is %s while the rebase is paused"

async fn protects_a_dependent_branch_that_is(change: &str) {
    let (f, base) = fixture().await;
    f.git(&["branch", "dependent", "HEAD~3"]).await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| act(row, "Add Gamma", "edit"));
    start(&f, request(&plan, actions, json!({ "updateRefs": true }))).await;
    f.commit("Gamma changed", "", true).await;
    if change == "moved" {
        f.git(&["update-ref", "refs/heads/dependent", &base]).await;
    } else {
        let worktree = f.repository.sibling("dependent");
        f.git(&["worktree", "add", "--quiet", worktree.to_str().unwrap(), "dependent"])
            .await;
    }
    let dependent = f.git(&["rev-parse", "dependent"]).await;
    let result = f.recover("continue").await;
    assert_eq!(result.status, OperationStatus::Failed);
    assert!(result.message.contains("Dependent branch"), "{}", result.message);
    assert_eq!(f.git(&["rev-parse", "dependent"]).await, dependent);
    succeeded(&f.recover("abort").await);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, text(&plan["headCommit"]));
}

#[tokio::test]
async fn protects_a_dependent_branch_that_is_moved_while_the_rebase_is_paused() {
    protects_a_dependent_branch_that_is("moved").await;
}

#[tokio::test]
async fn protects_a_dependent_branch_that_is_checked_out_while_the_rebase_is_paused() {
    protects_a_dependent_branch_that_is("checked-out").await;
}

#[tokio::test]
async fn rewrites_a_root_and_an_empty_commit_without_changing_their_trees_or_author_metadata() {
    let (f, _) = fixture().await;
    let dated = [
        "commit",
        "--quiet",
        "--allow-empty",
        "--date=2001-01-01T00:00:00Z",
        "-m",
        "Empty marker",
    ];
    f.git(&dated).await;
    f.git(&["config", "sequence.editor", "false"]).await;
    f.git(&["config", "core.editor", "false"]).await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    let plan = plan_onto(&f, None).await;
    let actions = rows(&plan, |row| {
        if row["subject"] == "Empty marker" || row["subject"] == "Base" {
            row["action"] = json!("reword");
            row["subject"] = json!(format!("{} rewritten", text(&row["subject"])));
        }
    });
    succeeded(&start(&f, request(&plan, actions, json!({}))).await);
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]).await, "8");
    assert_eq!(f.git(&["show", "-s", "--format=%P", "HEAD~7"]).await, "");
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD~7"]).await, "Base rewritten");
    assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
    assert_eq!(f.git(&["diff", "HEAD^", "HEAD"]).await, "");
    assert_eq!(f.git(&["show", "-s", "--format=%at", "HEAD"]).await, "978307200");
    assert_ne!(f.git(&["show", "-s", "--format=%ct", "HEAD"]).await, "978307200");
}

#[tokio::test]
async fn keeps_the_amended_message_when_an_edit_target_is_subsequently_squashed() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| {
        act(row, "Add Alpha", "edit");
        act(row, "Add Beta", "fixup");
        act(row, "Add Gamma", "squash");
    });
    start(&f, request(&plan, actions, json!({}))).await;
    succeeded(&f.commit("User amendment", "Preserved at Edit", true).await);
    succeeded(&f.recover("continue").await);
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~3"]).await,
        "User amendment\n\nPreserved at Edit\n\nAdd Gamma"
    );
    let reviewed = format!("{}^{{tree}}", text(&plan["headCommit"]));
    assert_eq!(
        f.git(&["rev-parse", "HEAD^{tree}"]).await,
        f.git(&["rev-parse", &reviewed]).await
    );
}

#[tokio::test]
async fn preserves_external_todo_edits_rejects_stale_continue_and_accepts_a_message_identical_amendment() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| act(row, "Add Alpha", "edit"));
    start(&f, request(&plan, actions, json!({}))).await;
    succeeded(&f.commit("Add Alpha", "", true).await);
    let state = f.recovery().await;
    assert_eq!(state["rebaseEdit"], "ready-to-continue");
    let todo = ".git/rebase-merge/git-rebase-todo";
    let beta = row_of(&plan, "Add Beta", json!({}));
    let beta = text(&beta["commitId"]);
    let edited = f
        .repository
        .read(todo)
        .replace(&format!("pick {beta}"), &format!("drop {beta}"));
    f.repository.write(todo, edited);
    let stale = f.recover_from(&state, "continue").await;
    assert!(stale.message.contains("recovery state changed"), "{}", stale.message);
    succeeded(&f.recover("continue").await);
    assert!(!f
        .git(&["ls-tree", "-r", "--name-only", "HEAD"])
        .await
        .contains("beta.txt"));
}

#[tokio::test]
async fn reconstructs_an_interactive_conflict_after_restart_and_continues_the_staged_resolution() {
    let (f, base) = fixture().await;
    f.git(&["checkout", "--quiet", "-b", "topic", &base]).await;
    f.commit_all("collision.txt", "one\n", "A").await;
    f.repository.write("collision.txt", "two\n");
    f.git(&["commit", "--quiet", "-am", "B"]).await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| act(row, "A", "drop"));
    failed(
        &start(&f, request(&plan, actions, json!({}))).await,
        FailureReason::Conflict,
    );
    let f = f.restarted().await;
    assert_eq!(f.recovery().await["conflictedCount"], 1);
    f.repository.write("collision.txt", "resolved\n");
    f.git(&["add", "collision.txt"]).await;
    succeeded(&f.recover("continue").await);
    assert_eq!(f.git(&["show", "HEAD:collision.txt"]).await, "resolved");
    assert_eq!(f.git(&["rev-list", "--count", &format!("{base}..HEAD")]).await, "1");
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn matches_independently_prepared_history_and_updates_only_reviewed_eligible_branches() {
    let (f, base) = fixture().await;
    let original_head = f.git(&["rev-parse", "HEAD"]).await;
    f.git(&["branch", "beta-tip", "HEAD~4"]).await;
    f.git(&["branch", "gamma-tip", "HEAD~3"]).await;
    f.git(&["branch", "held", "HEAD~2"]).await;
    let held = f.git(&["rev-parse", "held"]).await;
    let held_worktree = f.repository.sibling("held");
    f.git(&["worktree", "add", "--quiet", held_worktree.to_str().unwrap(), "held"])
        .await;
    // The expected result is made independently, with ordinary commits in another repository.
    let expected = f.repository.sibling("expected");
    let root = f.repository.root.path();
    let clone = [
        "clone",
        "--quiet",
        f.repository.path.to_str().unwrap(),
        expected.to_str().unwrap(),
    ];
    f.repository.git_in(root, &clone).await;
    let expected_git = |args: &'static [&'static str]| f.repository.git_in(&expected, args);
    expected_git(&["config", "user.name", "Test Author"]).await;
    expected_git(&["config", "user.email", "author@example.test"]).await;
    expected_git(&["config", "commit.gpgsign", "false"]).await;
    f.repository
        .git_in(&expected, &["checkout", "--quiet", "--detach", &base])
        .await;
    for name in ["Alpha", "Beta", "Gamma"] {
        std::fs::write(
            expected.join(format!("{}.txt", name.to_lowercase())),
            format!("{name}\n"),
        )
        .unwrap();
    }
    expected_git(&["add", "--all"]).await;
    let combined = "Reviewed Alpha\n\nOnly the reviewed combined body";
    f.repository
        .git_in(&expected, &["commit", "--quiet", "-m", combined])
        .await;
    for name in ["Zeta", "Delta"] {
        std::fs::write(
            expected.join(format!("{}.txt", name.to_lowercase())),
            format!("{name}\n"),
        )
        .unwrap();
        expected_git(&["add", "--all"]).await;
        f.repository
            .git_in(&expected, &["commit", "--quiet", "-m", &format!("Add {name}")])
            .await;
    }

    let plan = plan_onto(&f, Some(&base)).await;
    let dependent = plan["dependentBranches"].as_array().unwrap();
    let held_branch = dependent.iter().find(|branch| branch["name"] == "held").unwrap();
    assert_eq!(held_branch["checkedOut"], true);
    let actions = vec![
        row_of(&plan, "Add Delta", json!({})),
        row_of(&plan, "Add Epsilon", json!({ "action": "drop" })),
        row_of(&plan, "Add Zeta", json!({})),
        row_of(&plan, "Add Gamma", json!({ "action": "squash" })),
        row_of(&plan, "Add Beta", json!({ "action": "fixup" })),
        row_of(
            &plan,
            "Add Alpha",
            json!({ "action": "reword", "combinedMessage": combined }),
        ),
    ];
    let options = json!({ "updateRefs": true, "backupBranch": true });
    succeeded(&start(&f, request(&plan, actions, options)).await);
    let range = format!("{base}..HEAD");
    let signature = ["log", "--reverse", "--format=%T%n%s%n%b%n%an%n%ae", range.as_str()];
    assert_eq!(
        f.git(&signature).await,
        f.repository.git_in(&expected, &signature).await
    );
    assert_eq!(f.git(&["rev-parse", "HEAD~3"]).await, base);
    assert_eq!(f.git(&["rev-list", "--min-parents=2", &range]).await, "");
    let second = f.git(&["rev-parse", "HEAD~2"]).await;
    assert_eq!(f.git(&["rev-parse", "beta-tip"]).await, second);
    assert_eq!(f.git(&["rev-parse", "gamma-tip"]).await, second);
    assert_eq!(f.git(&["rev-parse", "held"]).await, held);

    let recovery = f.recovery().await;
    let backup = &recovery["rebaseBackups"][0];
    let backup_ref = format!("refs/git-workbench/rebase-backup/{}", text(&backup["id"]));
    let backup_branch = text(&backup["backupBranch"]);
    assert_eq!(f.git(&["rev-parse", &backup_ref]).await, original_head);
    assert_eq!(f.git(&["rev-parse", backup_branch]).await, original_head);
    let dismiss = json!({
        "id": f.id,
        "snapshot": recovery["snapshot"],
        "action": "dismiss-rebase-backup",
        "copyId": backup["id"],
    });
    succeeded(&f.operation(REPOSITORY_RECOVER, dismiss).await);
    assert_eq!(f.recovery().await["rebaseBackups"], json!([]));
    assert_eq!(f.git(&["rev-parse", backup_branch]).await, original_head);
}

#[tokio::test]
async fn preserves_merge_topology_and_merge_and_ordinary_messages_with_native_rebase_merges() {
    let (f, base) = fixture().await;
    f.git(&["checkout", "--quiet", "-b", "side", "HEAD~3"]).await;
    f.commit_all("side.txt", "side\n", "Side change").await;
    f.git(&["checkout", "--quiet", "main"]).await;
    f.git(&["merge", "--no-ff", "--quiet", "-m", "Merge side", "side"])
        .await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    let plan = plan_onto(&f, Some(&base)).await;
    assert_eq!(plan["mergeCommitCount"], 1);
    let actions = rows(&plan, |row| {
        row["action"] = json!("reword");
        row["subject"] = json!(format!("Reviewed {}", text(&row["subject"])));
    });
    let options = json!({ "updateRefs": true, "backupBranch": true });
    succeeded(&start(&f, request(&plan, actions, options)).await);
    assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
    assert_eq!(
        f.git(&["show", "-s", "--format=%s", "HEAD"]).await,
        "Reviewed Merge side"
    );
    let parents = f.git(&["show", "-s", "--format=%P", "HEAD"]).await;
    assert_eq!(parents.split(' ').count(), 2);
    assert_eq!(
        f.git(&["show", "-s", "--format=%s", "HEAD^2"]).await,
        "Reviewed Side change"
    );
    assert_eq!(
        f.git(&["rev-parse", "side"]).await,
        f.git(&["rev-parse", "HEAD^2"]).await
    );
    assert_eq!(
        f.git(&["rev-parse", "HEAD^1~3"]).await,
        f.git(&["rev-parse", "HEAD^2~1"]).await
    );
    let recovery = f.recovery().await;
    let backup_branch = text(&recovery["rebaseBackups"][0]["backupBranch"]);
    assert_eq!(f.git(&["rev-parse", backup_branch]).await, text(&plan["headCommit"]));
}

#[tokio::test]
async fn requires_published_history_acknowledgement_and_rejects_moving_upstreams_or_dependent_references() {
    let (f, base) = fixture().await;
    f.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]).await;
    f.git(&["branch", "dependent", "HEAD~2"]).await;
    let plan = plan_onto(&f, Some(&base)).await;
    assert_eq!(plan["publishedCommitCount"], 6);
    let unacknowledged = start(&f, request(&plan, unchanged(&plan), json!({}))).await;
    assert!(
        unacknowledged.message.contains("published commits"),
        "{}",
        unacknowledged.message
    );
    f.git(&["update-ref", "refs/remotes/origin/main", &base]).await;
    let acknowledged = json!({ "acknowledgePublished": true });
    let moved_upstream = start(&f, request(&plan, unchanged(&plan), acknowledged)).await;
    assert!(
        moved_upstream.message.contains("repository changed"),
        "{}",
        moved_upstream.message
    );
    let reread = plan_onto(&f, Some(&base)).await;
    f.git(&["branch", "--force", "dependent", "HEAD~1"]).await;
    let update_refs = json!({ "updateRefs": true });
    let moved_branch = start(&f, request(&reread, unchanged(&reread), update_refs)).await;
    assert!(
        moved_branch.message.contains("repository changed"),
        "{}",
        moved_branch.message
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, text(&plan["headCommit"]));
    assert_eq!(f.recovery().await["rebaseBackups"], json!([]));
}

#[tokio::test]
async fn previews_autosquash_without_losing_edited_messages_and_ignores_repository_rebase_defaults() {
    let (f, base) = fixture().await;
    let alpha = f.git(&["rev-parse", "HEAD~5"]).await;
    let fixup = format!("fixup! {}", &alpha[..10]);
    f.git(&["commit", "--quiet", "--allow-empty", "-m", &fixup]).await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "squash! Add Alpha"])
        .await;
    f.git(&["branch", "untouched", "HEAD~4"]).await;
    let untouched = f.git(&["rev-parse", "untouched"]).await;
    f.git(&["config", "rebase.updateRefs", "true"]).await;
    f.git(&["config", "rebase.autoSquash", "true"]).await;
    f.git(&["config", "rebase.rebaseMerges", "true"]).await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| {
        if row["subject"] == "Add Zeta" {
            row["action"] = json!("reword");
            row["subject"] = json!("Manual Zeta");
        }
    });
    let preview = read_plan(
        &f,
        json!({
            "id": f.id,
            "ontoCommitId": base,
            "autosquash": true,
            "snapshot": plan["snapshot"],
            "actions": actions,
        }),
    )
    .await;
    let previewed = preview["commits"].as_array().unwrap();
    let combined = previewed
        .iter()
        .filter(|row| row["action"] == "squash" || row["action"] == "fixup");
    assert_eq!(combined.count(), 2);
    assert!(previewed.iter().any(|row| row["subject"] == "Manual Zeta"));
    succeeded(&start(&f, request(&plan, unchanged(&preview), json!({}))).await);
    assert_eq!(f.git(&["rev-list", "--count", &format!("{base}..HEAD")]).await, "6");
    assert_eq!(
        f.git(&["show", "-s", "--format=%B", "HEAD~5"]).await,
        "Add Alpha\n\nsquash! Add Alpha"
    );
    assert_eq!(f.git(&["rev-parse", "untouched"]).await, untouched);
}

#[tokio::test]
async fn a_preview_of_a_plan_that_changed_asks_for_another_review() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "another"]).await;
    let request = json!({
        "id": f.id,
        "ontoCommitId": base,
        "autosquash": true,
        "snapshot": plan["snapshot"],
        "actions": unchanged(&plan),
    });
    super::refused(
        f.call(REPOSITORY_GET_INTERACTIVE_REBASE_PLAN, request).await,
        ErrorCode::StaleSnapshot,
        "The repository changed after the rebase plan was read. Review the plan again.",
    );
}

#[tokio::test]
async fn restarts_through_edit_a_content_amendment_and_continue_preserving_author_dates_and_local_work() {
    let (f, _) = fixture().await;
    let gamma = f.git(&["rev-parse", "HEAD~3"]).await;
    let author = f.git(&["show", "-s", "--format=%an%n%ae%n%aI", &gamma]).await;
    f.git(&["config", "user.name", "New Committer"]).await;
    f.repository.write("base.txt", "staged local work\n");
    f.git(&["add", "base.txt"]).await;
    f.repository.write("base.txt", "unstaged local work\n");
    f.repository.write("local.txt", "untracked local work\n");
    let plan = read_plan(
        &f,
        json!({
            "id": f.id,
            "ontoCommitId": gamma,
            "quickAction": { "commitId": gamma, "action": "edit" },
        }),
    )
    .await;
    assert_eq!(plan["commits"].as_array().unwrap().last().unwrap()["action"], "edit");
    let options = json!({ "autostash": true, "changesSnapshot": plan["workingChanges"]["snapshot"] });
    start(&f, request(&plan, unchanged(&plan), options)).await;

    let f = f.restarted().await;
    let paused = f.recovery().await;
    assert_eq!(paused["rebaseEdit"], "needs-amend");
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
    assert_eq!(
        f.recover_from(&paused, "continue").await.status,
        OperationStatus::Failed
    );
    f.repository.write("gamma.txt", "Gamma amended content\n");
    f.git(&["add", "gamma.txt"]).await;
    succeeded(&f.commit("Gamma amended", "", true).await);

    let f = f.restarted().await;
    assert_eq!(f.recovery().await["rebaseEdit"], "ready-to-continue");
    succeeded(&f.recover("continue").await);
    assert_eq!(f.git(&["show", "-s", "--format=%an%n%ae%n%aI", "HEAD~3"]).await, author);
    assert_eq!(f.git(&["show", "-s", "--format=%cn", "HEAD~3"]).await, "New Committer");
    assert_eq!(f.git(&["show", "HEAD:gamma.txt"]).await, "Gamma amended content");
    assert_eq!(f.git(&["show", ":base.txt"]).await, "staged local work");
    assert_eq!(f.repository.read("base.txt"), "unstaged local work\n");
    assert_eq!(f.repository.read("local.txt"), "untracked local work\n");
    assert_eq!(f.recovery().await["rebaseBackups"].as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_a_running_rebase_reconstructs_recovery_and_retains_the_original_backup_after_abort() {
    let (f, base) = fixture().await;
    let marker = f.repository.sibling("entered");
    let script = format!("printf entered > '{}'\nexec sleep 60", marker.display());
    super::hook(&f.repository, "pre-rebase", &script);
    let plan = plan_onto(&f, Some(&base)).await;
    let accepted: RepositoryOperation = f
        .app
        .call(
            1,
            REPOSITORY_START_INTERACTIVE_REBASE,
            request(&plan, unchanged(&plan), json!({})),
        )
        .await
        .expect("an accepted operation");
    let entered = || {
        std::fs::read_to_string(&marker)
            .ok()
            .filter(|content| content == "entered")
    };
    assert!(f.app.eventually(entered).await.is_some(), "the hook never ran");
    let cancel = json!({ "operationId": accepted.id });
    f.value(REPOSITORY_CANCEL_OPERATION, cancel).await;
    let ended = f.app.finished(1, &accepted.id).await;
    assert_eq!(
        ended.failure_reason,
        Some(FailureReason::Cancelled),
        "{}",
        ended.message
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, text(&plan["headCommit"]));
    assert_eq!(f.recovery().await["rebaseBackups"].as_array().unwrap().len(), 1);

    std::fs::remove_file(f.repository.git_dir().join("hooks/pre-rebase")).unwrap();
    let edit = plan_onto(&f, Some(&base)).await;
    let actions = rows(&edit, |row| act(row, "Add Alpha", "edit"));
    start(&f, request(&edit, actions, json!({}))).await;
    succeeded(&f.recover("abort").await);
    assert_eq!(f.recovery().await["rebaseBackups"].as_array().unwrap().len(), 2);
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, text(&plan["headCommit"]));
}

#[tokio::test]
async fn executes_newest_first_reorder_reword_squash_fixup_and_drop_actions() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    let subjects: Vec<&str> = plan["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| text(&commit["subject"]))
        .collect();
    assert_eq!(
        subjects,
        [
            "Add Zeta",
            "Add Epsilon",
            "Add Delta",
            "Add Gamma",
            "Add Beta",
            "Add Alpha"
        ]
    );
    let actions = vec![
        row_of(&plan, "Add Zeta", json!({})),
        row_of(&plan, "Add Epsilon", json!({ "action": "drop" })),
        row_of(
            &plan,
            "Add Delta",
            json!({ "action": "reword", "subject": "Delta revised", "body": "Changed body" }),
        ),
        row_of(&plan, "Add Gamma", json!({ "action": "squash" })),
        row_of(&plan, "Add Beta", json!({ "action": "fixup" })),
        row_of(&plan, "Add Alpha", json!({})),
    ];
    succeeded(&start(&f, request(&plan, actions, json!({}))).await);
    assert_eq!(f.git(&["status", "--porcelain"]).await, "");
    let range = format!("{base}..HEAD");
    assert_eq!(
        f.git(&["log", "--format=%s", "--reverse", &range]).await,
        "Add Alpha\nDelta revised\nAdd Zeta"
    );
    assert!(f
        .git(&["show", "-s", "--format=%B", "HEAD~1"])
        .await
        .contains("Changed body"));
    let files = f.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await;
    assert!(files.contains("alpha.txt"));
    assert!(!files.contains("epsilon.txt"));
}

#[tokio::test]
async fn pauses_edit_detached_exposes_amend_and_resumes_through_continue() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    let actions = rows(&plan, |row| act(row, "Add Gamma", "edit"));
    let paused = start(&f, request(&plan, actions, json!({}))).await;
    assert_eq!(paused.status, OperationStatus::Failed);
    assert_eq!(f.recovery().await["rebaseEdit"], "needs-amend");
    let context = f.commit_context().await;
    assert_eq!(context["pendingOperation"], "rebase");
    assert_eq!(context["rebaseEdit"], "needs-amend");
    assert_eq!(context["amend"]["subject"], "Add Gamma");
    succeeded(&f.commit("Gamma amended", "Amended during rebase", true).await);
    assert_eq!(f.recovery().await["rebaseEdit"], "ready-to-continue");
    succeeded(&f.recover("continue").await);
    assert_eq!(f.git(&["branch", "--show-current"]).await, "main");
    let range = format!("{base}..HEAD");
    assert!(f
        .git(&["log", "--format=%s", "--reverse", &range])
        .await
        .contains("Gamma amended"));
    assert_eq!(f.recovery().await["pendingOperation"], Value::Null);
}

#[tokio::test]
async fn supports_a_root_plan_and_preserves_local_work_with_an_explicit_recovery_stash() {
    let (f, _) = fixture().await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "Empty marker"])
        .await;
    let plan = plan_onto(&f, None).await;
    assert_eq!(plan["root"], true);
    let commits = plan["commits"].as_array().unwrap();
    assert!(commits.iter().any(|commit| commit["subject"] == "Empty marker"));
    f.repository.write("later.txt", "keep me\n");
    let preview = f.local_changes().await;
    let options = json!({ "autostash": true, "changesSnapshot": preview["snapshot"] });
    succeeded(&start(&f, request(&plan, unchanged(&plan), options)).await);
    assert_eq!(f.repository.read("later.txt"), "keep me\n");
    assert_eq!(f.git(&["status", "--porcelain"]).await, "?? later.txt");
    assert!(f.git(&["log", "--format=%s", "--all"]).await.contains("Empty marker"));
}

#[tokio::test]
async fn can_abort_an_interactive_conflict_and_returns_the_original_branch_tree() {
    let (f, base) = fixture().await;
    f.git(&["checkout", "--quiet", "-b", "topic", &base]).await;
    f.commit_all("collision.txt", "one\n", "Conflict A").await;
    let topic_head = f.commit_all("collision.txt", "two\n", "Conflict B").await;
    let plan = plan_onto(&f, Some(&base)).await;
    let mut newest_first = unchanged(&plan);
    newest_first.reverse();
    failed(
        &start(&f, request(&plan, newest_first, json!({}))).await,
        FailureReason::Conflict,
    );
    assert_eq!(f.recovery().await["pendingOperation"], "rebase");
    succeeded(&f.recover("abort").await);
    assert_eq!(f.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(f.git(&["rev-parse", "HEAD"]).await, topic_head);
    assert_eq!(f.git(&["show", "HEAD:collision.txt"]).await, "two");
}

#[tokio::test]
async fn refuses_a_plan_after_the_branch_tip_changes_outside_the_reviewed_snapshot() {
    let (f, base) = fixture().await;
    let plan = plan_onto(&f, Some(&base)).await;
    f.git(&["commit", "--quiet", "--allow-empty", "-m", "Changed upstream"])
        .await;
    let result = start(&f, request(&plan, unchanged(&plan), json!({}))).await;
    assert_eq!(result.status, OperationStatus::Failed);
    assert!(result.message.contains("repository changed"), "{}", result.message);
    assert_eq!(f.git(&["show", "-s", "--format=%s", "HEAD"]).await, "Changed upstream");
}
