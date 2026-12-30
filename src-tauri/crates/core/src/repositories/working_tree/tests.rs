use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::error::GitError;
use crate::git::{CommandResult, GitVersion};
use crate::ipc::validate::Invalid;
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, test_runner, TempRepo};

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

fn everything(repository: &TempRepo) -> ReadWorkingChangesInput {
    ReadWorkingChangesInput::new(repository_id(), &repository.path)
        .untracked(true)
        .ignored(true)
}

async fn read_everything(repository: &TempRepo) -> RepositoryWorkingChanges {
    let changes = read_working_changes(&*repository.runner, everything(repository))
        .await
        .unwrap();
    sample("repositoryWorkingChangesSchema", &changes);
    for change in [&changes.staged, &changes.unstaged, &changes.untracked, &changes.ignored]
        .into_iter()
        .flatten()
    {
        sample("repositoryWorkingChangeSchema", change);
        // A folder that is a repository of its own is only listed. No request can name it.
        if !change.path.ends_with('/') {
            sample("repositoryWorkingChangeTargetSchema", &change.target());
        }
    }
    sample("repositoryWorkingChangeCountsSchema", &changes.counts);
    changes
}

async fn commit_all(repository: &TempRepo, message: &str) {
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", message]).await;
}

fn named<'a>(changes: &'a [RepositoryWorkingChange], path: &str) -> &'a RepositoryWorkingChange {
    changes
        .iter()
        .find(|change| change.path == path)
        .unwrap_or_else(|| panic!("no change for {path:?} in {changes:#?}"))
}

fn paths(changes: &[RepositoryWorkingChange]) -> Vec<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

/// Answers every command with the same standard output and records what it was asked to run.
struct Scripted {
    stdout: Vec<u8>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            stdout: stdout.into(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options));
        Ok(CommandResult {
            stdout: self.stdout.clone(),
            stderr: String::new(),
            exit_code: 0,
        })
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

/// Fails every command the way a cancelled Git process does.
struct Cancelled;

#[async_trait]
impl GitRun for Cancelled {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, _args: &[String], _options: RunOptions) -> Result<CommandResult> {
        Err(GitError::Cancelled.into())
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(GitError::Cancelled.into())
    }
}

fn message(result: Result<Vec<RawWorkingChange>>) -> String {
    result.unwrap_err().to_string()
}

// ---------------------------------------------------------------------------------------------
// working-tree status parser
// ---------------------------------------------------------------------------------------------

#[test]
fn preserves_nul_delimited_paths_and_parses_tracked_rename_conflict_and_visibility_records() {
    let object_id = "a".repeat(40);
    let index_object_id = "b".repeat(40);
    let zero_object_id = "0".repeat(40);
    let output = [
        "# branch.oid abc".to_owned(),
        format!("1 AM N... 100644 100644 100644 {object_id} {index_object_id} folder/file name.txt"),
        format!("2 R. N... 100644 100644 100644 {object_id} {index_object_id} R87 renamed.txt"),
        "old name.txt".to_owned(),
        format!("u UU N... 100644 100644 100644 100644 {zero_object_id} {object_id} {index_object_id} conflict.txt"),
        "? untracked\nname.txt".to_owned(),
        "! ignored.txt".to_owned(),
    ]
    .join("\0");

    let changes = parse_working_tree_status(output.as_bytes()).unwrap();
    assert_eq!(changes.len(), 5);

    assert_eq!(changes[0].kind, RawWorkingChangeKind::Tracked);
    assert_eq!(changes[0].path, "folder/file name.txt");
    assert_eq!(changes[0].index_status, 'A');
    assert_eq!(changes[0].worktree_status, 'M');
    assert_eq!(changes[0].head_mode.as_deref(), Some("100644"));
    assert_eq!(changes[0].index_object_id.as_deref(), Some(index_object_id.as_str()));

    assert_eq!(changes[1].kind, RawWorkingChangeKind::Tracked);
    assert_eq!(changes[1].path, "renamed.txt");
    assert_eq!(changes[1].previous_path.as_deref(), Some("old name.txt"));
    assert_eq!(changes[1].similarity, Some(87));
    assert_eq!(changes[1].index_status, 'R');

    assert_eq!(changes[2].kind, RawWorkingChangeKind::Unmerged);
    assert_eq!(changes[2].path, "conflict.txt");

    assert_eq!(changes[3].kind, RawWorkingChangeKind::Untracked);
    assert_eq!(changes[3].path, "untracked\nname.txt");

    assert_eq!(changes[4].kind, RawWorkingChangeKind::Ignored);
    assert_eq!(changes[4].path, "ignored.txt");
}

#[test]
fn rejects_malformed_records_instead_of_guessing_their_paths() {
    assert!(message(parse_working_tree_status(b"1 AM N... 100644")).contains("incomplete"));
    assert!(message(parse_working_tree_status(b"? ")).contains("empty untracked"));
    assert!(message(parse_working_tree_status(
        b"2 R. N... 100644 100644 100644 a b R80 renamed\0"
    ))
    .contains("incomplete rename"));
}

#[test]
fn keeps_every_field_of_a_parsed_record() {
    let head = "a".repeat(40);
    let index = "b".repeat(40);
    let zero = "0".repeat(40);
    let output = [
        format!("1 .D N... 100644 100755 000000 {head} {index} gone.txt"),
        format!("2 RM N... 100644 100644 100755 {head} {index} R100 new.txt"),
        "old.txt".to_owned(),
        format!("u DU N... 100644 000000 100644 120000 {head} {zero} {index} link"),
        "? new file".to_owned(),
        "! build/".to_owned(),
    ]
    .join("\0");
    let changes = parse_working_tree_status(output.as_bytes()).unwrap();
    assert_eq!(
        changes,
        vec![
            RawWorkingChange {
                kind: RawWorkingChangeKind::Tracked,
                path: "gone.txt".into(),
                previous_path: None,
                index_status: '.',
                worktree_status: 'D',
                head_mode: Some("100644".into()),
                index_mode: Some("100755".into()),
                worktree_mode: None,
                head_object_id: Some(head.clone()),
                index_object_id: Some(index.clone()),
                similarity: None,
            },
            RawWorkingChange {
                kind: RawWorkingChangeKind::Tracked,
                path: "new.txt".into(),
                previous_path: Some("old.txt".into()),
                index_status: 'R',
                worktree_status: 'M',
                head_mode: Some("100644".into()),
                index_mode: Some("100644".into()),
                worktree_mode: Some("100755".into()),
                head_object_id: Some(head),
                index_object_id: Some(index),
                similarity: Some(100),
            },
            RawWorkingChange {
                kind: RawWorkingChangeKind::Unmerged,
                path: "link".into(),
                previous_path: None,
                index_status: 'D',
                worktree_status: 'U',
                head_mode: None,
                index_mode: None,
                worktree_mode: Some("120000".into()),
                head_object_id: None,
                index_object_id: None,
                similarity: None,
            },
            RawWorkingChange {
                kind: RawWorkingChangeKind::Untracked,
                path: "new file".into(),
                previous_path: None,
                index_status: '?',
                worktree_status: '?',
                head_mode: None,
                index_mode: None,
                worktree_mode: None,
                head_object_id: None,
                index_object_id: None,
                similarity: None,
            },
            RawWorkingChange {
                kind: RawWorkingChangeKind::Ignored,
                path: "build/".into(),
                previous_path: None,
                index_status: '!',
                worktree_status: '!',
                head_mode: None,
                index_mode: None,
                worktree_mode: None,
                head_object_id: None,
                index_object_id: None,
                similarity: None,
            },
        ]
    );
}

#[test]
fn skips_headers_and_empty_records() {
    assert_eq!(parse_working_tree_status(b"").unwrap(), Vec::new());
    assert_eq!(parse_working_tree_status(b"\0\0").unwrap(), Vec::new());
    let output = b"# branch.oid (initial)\0# branch.head main\0? a.txt\0";
    let changes = parse_working_tree_status(output).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "a.txt");
}

#[test]
fn normalizes_status_codes_to_the_contract_alphabet() {
    let id = "a".repeat(40);
    let record = |pair: &str| format!("1 {pair} N... 100644 100644 100644 {id} {id} file.txt");
    let statuses = |pair: &str| {
        let changes = parse_working_tree_status(record(pair).as_bytes()).unwrap();
        (changes[0].index_status, changes[0].worktree_status)
    };
    assert_eq!(statuses(".M"), ('.', 'M'));
    assert_eq!(statuses("T."), ('T', '.'));
    assert_eq!(statuses("AD"), ('A', 'D'));
    // A code this reader does not know is reported as X instead of being passed through.
    assert_eq!(statuses("Zm"), ('X', 'X'));
    assert_eq!(statuses("é."), ('X', '.'));
    // One character outside the basic plane is two UTF-16 code units, neither of them a code.
    assert_eq!(statuses("😀"), ('X', 'X'));
    assert!(message(parse_working_tree_status(record("M").as_bytes())).contains("invalid working-tree status"));
    assert!(message(parse_working_tree_status(record("MMM").as_bytes())).contains("invalid working-tree status"));
}

#[test]
fn validates_modes_and_object_ids() {
    let sha1 = "c".repeat(40);
    let sha256 = "d".repeat(64);
    let parse = |head_mode: &str, head: &str, index: &str| {
        parse_working_tree_status(format!("1 M. N... {head_mode} 100644 100644 {head} {index} file.txt").as_bytes())
    };

    let changes = parse("100644", &sha256, &sha1).unwrap();
    assert_eq!(changes[0].head_object_id.as_deref(), Some(sha256.as_str()));
    assert_eq!(changes[0].index_object_id.as_deref(), Some(sha1.as_str()));

    // Any run of zeros is the absent object, whatever the hash length.
    let changes = parse("000000", &"0".repeat(64), "0").unwrap();
    assert_eq!(changes[0].head_mode, None);
    assert_eq!(changes[0].head_object_id, None);
    assert_eq!(changes[0].index_object_id, None);

    assert!(message(parse("10064", &sha1, &sha1)).contains("invalid working-tree mode"));
    assert!(message(parse("1006444", &sha1, &sha1)).contains("invalid working-tree mode"));
    assert!(message(parse("10064x", &sha1, &sha1)).contains("invalid working-tree mode"));
    assert!(message(parse("100644", &"c".repeat(39), &sha1)).contains("invalid working-tree object ID"));
    assert!(message(parse("100644", &sha1, &"C".repeat(40))).contains("invalid working-tree object ID"));
    assert!(message(parse("100644", &sha1, "HEAD")).contains("invalid working-tree object ID"));

    let conflict =
        |modes: &str, ids: &str| parse_working_tree_status(format!("u UU N... {modes} {ids} file.txt").as_bytes());
    let ids = format!("{sha1} {sha1} {sha1}");
    assert_eq!(
        conflict("100644 100644 100644 100755", &ids).unwrap()[0]
            .worktree_mode
            .as_deref(),
        Some("100755")
    );
    assert!(message(conflict("100644 1 100644 100644", &ids)).contains("invalid working-tree mode"));
    assert!(
        message(conflict("100644 100644 100644 100644", &format!("{sha1} nope {sha1}")))
            .contains("invalid working-tree object ID")
    );
}

#[test]
fn reads_a_similarity_score_only_when_it_is_a_percentage() {
    let id = "a".repeat(40);
    let similarity = |token: &str| {
        let output = format!("2 R. N... 100644 100644 100644 {id} {id} {token} new.txt\0old.txt");
        parse_working_tree_status(output.as_bytes()).map(|changes| changes[0].similarity)
    };
    assert_eq!(similarity("R0").unwrap(), Some(0));
    assert_eq!(similarity("C75").unwrap(), Some(75));
    assert_eq!(similarity("R100").unwrap(), Some(100));
    assert_eq!(similarity("R101").unwrap(), None);
    assert_eq!(similarity("R999").unwrap(), None);
    assert_eq!(similarity("R1000").unwrap(), None);
    assert_eq!(similarity("R").unwrap(), None);
    assert_eq!(similarity("R5x").unwrap(), None);
    assert!(similarity("X50")
        .unwrap_err()
        .to_string()
        .contains("invalid rename/copy record"));
}

#[test]
fn rejects_records_of_an_unknown_shape() {
    let id = "a".repeat(40);
    assert!(message(parse_working_tree_status(b"x unknown")).contains("invalid working-tree record"));
    assert!(message(parse_working_tree_status(b"!")).contains("empty ignored path"));
    assert!(message(parse_working_tree_status(b"?x")).contains("empty untracked path"));
    // Two spaces in a row leave an empty field.
    assert!(message(parse_working_tree_status(
        format!("1 AM  N... 100644 100644 100644 {id} {id} file.txt").as_bytes()
    ))
    .contains("invalid working-tree field"));
    // All fields are present but the path is not.
    assert!(message(parse_working_tree_status(
        format!("1 AM N... 100644 100644 100644 {id} {id} ").as_bytes()
    ))
    .contains("empty working-tree path"));
    // A record whose first field merely starts with the record type is not that type.
    assert!(message(parse_working_tree_status(
        format!("12 AM N... 100644 100644 100644 {id} {id} file.txt").as_bytes()
    ))
    .contains("incomplete working-tree record"));
    assert!(message(parse_working_tree_status(
        format!("22 R. N... 100644 100644 100644 {id} {id} R90 new.txt\0old.txt").as_bytes()
    ))
    .contains("incomplete rename/copy record"));
    assert!(message(parse_working_tree_status(
        format!("unmerged UU N... 100644 100644 100644 100644 {id} {id} {id} file.txt").as_bytes()
    ))
    .contains("incomplete conflict record"));
    // A rename record at the very end of the output has no origin field.
    assert!(message(parse_working_tree_status(
        format!("2 R. N... 100644 100644 100644 {id} {id} R90 new.txt").as_bytes()
    ))
    .contains("incomplete rename/copy record"));
}

#[test]
fn replaces_bytes_that_are_not_utf8_without_losing_the_record() {
    let mut output = b"? caf\xe9.txt\0".to_vec();
    output.extend_from_slice("? naïve.txt\0".as_bytes());
    let changes = parse_working_tree_status(&output).unwrap();
    assert_eq!(paths_of(&changes), ["caf\u{fffd}.txt", "naïve.txt"]);
}

fn paths_of(changes: &[RawWorkingChange]) -> Vec<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

// ---------------------------------------------------------------------------------------------
// working-tree status service
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn separates_staged_unstaged_untracked_ignored_rename_and_mode_metadata() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "core.filemode", "true"]).await;
    repository.write("partial.txt", "base\n");
    repository.write("old name.txt", "rename\n");
    repository.git(&["add", "--", "partial.txt", "old name.txt"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;

    repository.write("partial.txt", "staged\n");
    repository.git(&["add", "--", "partial.txt"]).await;
    repository.write("partial.txt", "staged and unstaged\n");
    repository.git(&["mv", "--", "old name.txt", "new name.txt"]).await;
    let untracked_name = if cfg!(windows) {
        "untracked file.txt"
    } else {
        "untracked\nfile.txt"
    };
    repository.write(untracked_name, "untracked\n");
    repository.write(".gitignore", "ignored.txt\n");
    repository.write("ignored.txt", "ignored\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            repository.path.join("new name.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    let visible = read_everything(&repository).await;
    assert_eq!(visible.repository_id, repository_id());
    let partial = named(&visible.staged, "partial.txt");
    assert_eq!(partial.area, RepositoryWorkingChangeArea::Staged);
    assert_eq!(partial.status, RepositoryWorkingChangeStatus::Modified);
    let renamed = named(&visible.staged, "new name.txt");
    assert_eq!(renamed.previous_path.as_deref(), Some("old name.txt"));
    assert_eq!(renamed.area, RepositoryWorkingChangeArea::Staged);
    assert_eq!(renamed.status, RepositoryWorkingChangeStatus::Renamed);
    assert_eq!(
        named(&visible.unstaged, "partial.txt").area,
        RepositoryWorkingChangeArea::Unstaged
    );
    if cfg!(unix) {
        let mode = named(&visible.unstaged, "new name.txt");
        assert_eq!(mode.old_mode.as_deref(), Some("100644"));
        assert_eq!(mode.new_mode.as_deref(), Some("100755"));
    }
    assert_eq!(
        named(&visible.untracked, untracked_name).status,
        RepositoryWorkingChangeStatus::Untracked
    );
    assert_eq!(
        named(&visible.untracked, ".gitignore").status,
        RepositoryWorkingChangeStatus::Untracked
    );
    assert_eq!(paths(&visible.ignored), ["ignored.txt"]);
    assert_eq!(visible.ignored[0].status, RepositoryWorkingChangeStatus::Ignored);
    assert_eq!(visible.counts.staged, 2);
    assert_eq!(visible.counts.unstaged, if cfg!(windows) { 1 } else { 2 });
    assert_eq!(visible.counts.untracked, 2);
    assert_eq!(visible.counts.ignored, 1);

    let tracked_only = read_working_changes(
        &*repository.runner,
        ReadWorkingChangesInput::new(repository_id(), &repository.path),
    )
    .await
    .unwrap();
    assert!(tracked_only.untracked.is_empty());
    assert!(tracked_only.ignored.is_empty());
    assert!(paths(&tracked_only.staged).contains(&"partial.txt"));
    assert!(paths(&tracked_only.staged).contains(&"new name.txt"));

    let ignored_only = read_working_changes(
        &*repository.runner,
        ReadWorkingChangesInput::new(repository_id(), &repository.path).ignored(true),
    )
    .await
    .unwrap();
    assert!(ignored_only.untracked.is_empty());
    assert_eq!(paths(&ignored_only.ignored), ["ignored.txt"]);
    assert_eq!(ignored_only.unstaged, tracked_only.unstaged);
}

#[tokio::test]
async fn assigns_each_area_the_modes_and_objects_of_its_two_sides() {
    let repository = TempRepo::with_commit().await;
    let head_blob = repository.git(&["rev-parse", "HEAD:file.txt"]).await;
    repository.write("file.txt", "two\n");
    repository.git(&["add", "--", "file.txt"]).await;
    let index_blob = repository.git(&["rev-parse", ":file.txt"]).await;
    repository.write("file.txt", "three\n");

    let changes = read_everything(&repository).await;
    assert_eq!(
        changes.staged,
        vec![RepositoryWorkingChange {
            area: RepositoryWorkingChangeArea::Staged,
            status: RepositoryWorkingChangeStatus::Modified,
            status_code: 'M',
            index_status: 'M',
            worktree_status: 'M',
            path: "file.txt".into(),
            previous_path: None,
            similarity: None,
            old_mode: Some("100644".into()),
            new_mode: Some("100644".into()),
            old_object_id: Some(head_blob),
            new_object_id: Some(index_blob.clone()),
            nested_repository: false,
        }]
    );
    assert_eq!(
        changes.unstaged,
        vec![RepositoryWorkingChange {
            area: RepositoryWorkingChangeArea::Unstaged,
            status: RepositoryWorkingChangeStatus::Modified,
            status_code: 'M',
            index_status: 'M',
            worktree_status: 'M',
            path: "file.txt".into(),
            previous_path: None,
            similarity: None,
            old_mode: Some("100644".into()),
            new_mode: Some("100644".into()),
            old_object_id: Some(index_blob),
            // The worktree side is never hashed by status.
            new_object_id: None,
            nested_repository: false,
        }]
    );
    assert_eq!(
        changes.counts,
        RepositoryWorkingChangeCounts {
            staged: 1,
            unstaged: 1,
            untracked: 0,
            ignored: 0,
            conflicted: 0,
        }
    );
    assert!(!changes.truncated);
    assert_eq!(changes.find(&changes.staged[0].target()), Some(&changes.staged[0]));
    assert_eq!(
        changes.area(RepositoryWorkingChangeArea::Unstaged),
        changes.unstaged.as_slice()
    );
}

#[tokio::test]
async fn reports_a_clean_tree_as_empty_lists() {
    let repository = TempRepo::with_commit().await;
    let changes = read_everything(&repository).await;
    assert_eq!(
        serde_json::to_value(&changes).unwrap(),
        serde_json::json!({
            "repositoryId": repository_id(),
            "staged": [],
            "unstaged": [],
            "untracked": [],
            "ignored": [],
            "counts": { "staged": 0, "unstaged": 0, "untracked": 0, "ignored": 0, "conflicted": 0 },
            "truncated": false,
        })
    );
}

#[tokio::test]
async fn reads_an_unborn_branch() {
    let repository = TempRepo::init().await;
    repository.write("staged.txt", "staged\n");
    repository.git(&["add", "--", "staged.txt"]).await;
    repository.write("staged.txt", "staged, then edited\n");
    repository.write("untracked.txt", "untracked\n");

    let changes = read_everything(&repository).await;
    let staged = named(&changes.staged, "staged.txt");
    assert_eq!(staged.status, RepositoryWorkingChangeStatus::Added);
    assert_eq!(staged.status_code, 'A');
    assert_eq!((staged.index_status, staged.worktree_status), ('A', 'M'));
    assert_eq!(staged.old_mode, None);
    assert_eq!(staged.old_object_id, None);
    assert_eq!(staged.new_mode.as_deref(), Some("100644"));
    assert_eq!(
        staged.new_object_id.as_deref(),
        Some(repository.git(&["rev-parse", ":staged.txt"]).await.as_str())
    );
    let unstaged = named(&changes.unstaged, "staged.txt");
    assert_eq!(unstaged.status, RepositoryWorkingChangeStatus::Modified);
    assert_eq!(unstaged.old_object_id, staged.new_object_id);
    assert_eq!(paths(&changes.untracked), ["untracked.txt"]);
    let untracked = &changes.untracked[0];
    assert_eq!(untracked.status_code, '?');
    assert_eq!((untracked.index_status, untracked.worktree_status), ('?', '?'));
    assert_eq!((untracked.old_mode.as_ref(), untracked.new_mode.as_ref()), (None, None));
    assert_eq!(
        (untracked.old_object_id.as_ref(), untracked.new_object_id.as_ref()),
        (None, None)
    );

    let empty = TempRepo::init().await;
    let changes = read_everything(&empty).await;
    assert_eq!(
        changes.counts.staged + changes.counts.unstaged + changes.counts.untracked,
        0
    );
}

#[tokio::test]
async fn reads_additions_deletions_renames_copies_and_type_changes() {
    let repository = TempRepo::init().await;
    repository.git(&["config", "status.renames", "copies"]).await;
    let body: String = (1..=40).map(|line| format!("line {line}\n")).collect();
    repository.write("staged-delete.txt", "delete\n");
    repository.write("worktree-delete.txt", "delete\n");
    repository.write("rename-source.txt", &body);
    repository.write("copy-source.txt", format!("copied\n{body}"));
    repository.write("type.txt", "target.txt");
    repository.write("worktree-type.txt", "target.txt");
    commit_all(&repository, "base").await;

    repository.git(&["rm", "--quiet", "--", "staged-delete.txt"]).await;
    std::fs::remove_file(repository.path.join("worktree-delete.txt")).unwrap();
    repository.write("rename-source.txt", format!("{body}one more line\n"));
    repository.git(&["add", "--", "rename-source.txt"]).await;
    repository
        .git(&["mv", "--", "rename-source.txt", "rename-target.txt"])
        .await;
    repository.write("copy-target.txt", format!("copied\n{body}"));
    repository.write("copy-source.txt", format!("copied\n{body}changed\n"));
    repository.write("added.txt", "added\n");
    repository
        .git(&["add", "--", "copy-target.txt", "copy-source.txt", "added.txt"])
        .await;
    #[cfg(unix)]
    {
        std::fs::remove_file(repository.path.join("type.txt")).unwrap();
        std::os::unix::fs::symlink("target.txt", repository.path.join("type.txt")).unwrap();
        repository.git(&["add", "--", "type.txt"]).await;
        std::fs::remove_file(repository.path.join("worktree-type.txt")).unwrap();
        std::os::unix::fs::symlink("target.txt", repository.path.join("worktree-type.txt")).unwrap();
    }

    let changes = read_everything(&repository).await;
    let deleted = named(&changes.staged, "staged-delete.txt");
    assert_eq!(deleted.status, RepositoryWorkingChangeStatus::Deleted);
    assert_eq!(deleted.new_mode, None);
    assert_eq!(deleted.new_object_id, None);
    assert_eq!(deleted.old_mode.as_deref(), Some("100644"));

    let missing = named(&changes.unstaged, "worktree-delete.txt");
    assert_eq!(missing.status, RepositoryWorkingChangeStatus::Deleted);
    assert_eq!((missing.index_status, missing.worktree_status), ('.', 'D'));
    assert_eq!(missing.new_mode, None);

    let renamed = named(&changes.staged, "rename-target.txt");
    assert_eq!(renamed.status, RepositoryWorkingChangeStatus::Renamed);
    assert_eq!(renamed.previous_path.as_deref(), Some("rename-source.txt"));
    assert!(renamed
        .similarity
        .is_some_and(|similarity| (50..100).contains(&similarity)));

    let copied = named(&changes.staged, "copy-target.txt");
    assert_eq!(copied.status, RepositoryWorkingChangeStatus::Copied);
    assert_eq!(copied.status_code, 'C');
    assert_eq!(copied.previous_path.as_deref(), Some("copy-source.txt"));
    assert_eq!(copied.similarity, Some(100));

    assert_eq!(
        named(&changes.staged, "added.txt").status,
        RepositoryWorkingChangeStatus::Added
    );
    if cfg!(unix) {
        let staged_type = named(&changes.staged, "type.txt");
        assert_eq!(staged_type.status, RepositoryWorkingChangeStatus::TypeChanged);
        assert_eq!(staged_type.old_mode.as_deref(), Some("100644"));
        assert_eq!(staged_type.new_mode.as_deref(), Some("120000"));
        let worktree_type = named(&changes.unstaged, "worktree-type.txt");
        assert_eq!(worktree_type.status, RepositoryWorkingChangeStatus::TypeChanged);
        assert_eq!(worktree_type.new_mode.as_deref(), Some("120000"));
    }
    assert_eq!(
        serde_json::to_value(RepositoryWorkingChangeStatus::TypeChanged).unwrap(),
        "type-changed"
    );
}

#[tokio::test]
async fn lists_renames_deletions_symlinks_binaries_and_mode_changes_of_the_worktree() {
    let repository = TempRepo::init().await;
    repository.write("old name.txt", "rename me\n");
    repository.write("delete.txt", "delete me\n");
    repository.write("mode.txt", "mode\n");
    repository.write("link-target.txt", "target\n");
    repository.write("link-target-two.txt", "target two\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("link-target.txt", repository.path.join("link.txt")).unwrap();
    repository.write("binary.bin", [0u8, 1, 2, 3]);
    commit_all(&repository, "file action base").await;

    std::fs::rename(
        repository.path.join("old name.txt"),
        repository.path.join("new name.txt"),
    )
    .unwrap();
    std::fs::remove_file(repository.path.join("delete.txt")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(repository.path.join("mode.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(repository.path.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("link-target-two.txt", repository.path.join("link.txt")).unwrap();
    }
    repository.write("binary.bin", [0u8, 1, 2, 9]);

    let changes = read_everything(&repository).await;
    let targets: Vec<RepositoryWorkingChangeTarget> = changes
        .unstaged
        .iter()
        .chain(&changes.untracked)
        .map(RepositoryWorkingChange::target)
        .collect();
    let target_paths: Vec<&str> = targets.iter().map(|target| target.path.as_str()).collect();
    for expected in ["new name.txt", "delete.txt", "binary.bin"] {
        assert!(target_paths.contains(&expected), "{expected} in {target_paths:?}");
    }
    if cfg!(unix) {
        assert!(target_paths.contains(&"mode.txt"));
        assert!(target_paths.contains(&"link.txt"));
        let link = named(&changes.unstaged, "link.txt");
        assert_eq!(link.status, RepositoryWorkingChangeStatus::Modified);
        assert_eq!(
            (link.old_mode.as_deref(), link.new_mode.as_deref()),
            (Some("120000"), Some("120000"))
        );
    }
    // An unstaged rename is a deletion and an untracked file until it is staged.
    assert_eq!(
        named(&changes.unstaged, "old name.txt").status,
        RepositoryWorkingChangeStatus::Deleted
    );
    assert_eq!(
        named(&changes.untracked, "new name.txt").area,
        RepositoryWorkingChangeArea::Untracked
    );
    for target in &targets {
        assert_eq!(target.validate(), Ok(()));
        assert_eq!(
            changes.find(target).map(RepositoryWorkingChange::target).as_ref(),
            Some(target)
        );
    }
}

#[tokio::test]
async fn lists_each_kind_of_conflict_once_as_unmerged() {
    let repository = TempRepo::init().await;
    let body: String = (1..=30).map(|line| format!("line {line}\n")).collect();
    repository.write("both modified.txt", "base\n");
    repository.write("deleted by us.txt", "base\n");
    repository.write("deleted by them.txt", "base\n");
    repository.write("renamed.txt", &body);
    commit_all(&repository, "base").await;

    repository.git(&["checkout", "--quiet", "-b", "theirs"]).await;
    repository.write("both modified.txt", "theirs\n");
    repository.write("deleted by us.txt", "theirs\n");
    std::fs::remove_file(repository.path.join("deleted by them.txt")).unwrap();
    repository.write("both added.txt", "theirs\n");
    repository.git(&["mv", "--", "renamed.txt", "their name.txt"]).await;
    commit_all(&repository, "theirs").await;

    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("both modified.txt", "ours\n");
    std::fs::remove_file(repository.path.join("deleted by us.txt")).unwrap();
    repository.write("deleted by them.txt", "ours\n");
    repository.write("both added.txt", "ours\n");
    repository.git(&["mv", "--", "renamed.txt", "our name.txt"]).await;
    commit_all(&repository, "ours").await;

    let merge = repository.try_git(&["merge", "theirs"]).await.unwrap_err();
    assert_eq!(merge.git_command().unwrap().exit_code, Some(1));

    let changes = read_everything(&repository).await;
    let mut conflicts: Vec<(&str, char, char)> = changes
        .unstaged
        .iter()
        .map(|change| (change.path.as_str(), change.index_status, change.worktree_status))
        .collect();
    conflicts.sort_unstable();
    assert_eq!(
        conflicts,
        [
            ("both added.txt", 'A', 'A'),
            ("both modified.txt", 'U', 'U'),
            ("deleted by them.txt", 'U', 'D'),
            ("deleted by us.txt", 'D', 'U'),
            ("our name.txt", 'A', 'U'),
            ("renamed.txt", 'D', 'D'),
            ("their name.txt", 'U', 'A'),
        ]
    );
    for change in &changes.unstaged {
        assert_eq!(change.area, RepositoryWorkingChangeArea::Unstaged);
        assert_eq!(change.status, RepositoryWorkingChangeStatus::Unmerged);
        assert_eq!(change.status_code, 'U');
        assert_eq!(change.previous_path, None);
        assert_eq!(change.old_mode, None);
        assert_eq!(change.old_object_id, None);
        assert_eq!(change.new_object_id, None);
    }
    // Only the worktree mode of a conflict is reported, and only while the file exists.
    assert_eq!(
        named(&changes.unstaged, "both modified.txt").new_mode.as_deref(),
        Some("100644")
    );
    assert_eq!(named(&changes.unstaged, "renamed.txt").new_mode, None);
    assert!(changes.staged.is_empty());
    assert_eq!(changes.counts.conflicted, 7);
    assert_eq!(changes.counts.unstaged, 7);
    assert_eq!(changes.counts.staged, 0);
}

async fn submodule_fixture() -> (TempRepo, TempRepo) {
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
    parent.git_in(&child, &["config", "user.name", "Test Author"]).await;
    parent
        .git_in(&child, &["config", "user.email", "author@example.test"])
        .await;
    (source, parent)
}

async fn submodule_changes(state: &str) -> (TempRepo, TempRepo, RepositoryWorkingChanges, &'static str) {
    let (source, parent) = submodule_fixture().await;
    let child = parent.path.join("module");
    if state == "staged" {
        std::fs::write(child.join("tracked.txt"), "advanced\n").unwrap();
        parent.git_in(&child, &["add", "tracked.txt"]).await;
        parent
            .git_in(&child, &["commit", "--quiet", "-m", "advance child"])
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
    let changes = read_everything(&parent).await;
    (source, parent, changes, path)
}

#[tokio::test]
async fn reports_unstaged_submodule_changes_with_gitlink_modes() {
    for state in ["untracked", "mixed", "renamed", "staged"] {
        let (_source, parent, changes, path) = submodule_changes(state).await;
        let change = named(&changes.unstaged, path);
        assert_eq!(change.old_mode.as_deref(), Some("160000"), "{state}");
        assert_eq!(change.new_mode.as_deref(), Some("160000"), "{state}");
        assert_eq!(change.status, RepositoryWorkingChangeStatus::Modified, "{state}");
        match state {
            "renamed" => {
                let staged = named(&changes.staged, path);
                assert_eq!(staged.status, RepositoryWorkingChangeStatus::Renamed);
                assert_eq!(staged.previous_path.as_deref(), Some("module"));
                assert_eq!(change.previous_path.as_deref(), Some("module"));
            }
            "staged" => {
                let staged = named(&changes.staged, path);
                assert_eq!(staged.status, RepositoryWorkingChangeStatus::Modified);
                assert_eq!(staged.old_mode.as_deref(), Some("160000"));
                assert_ne!(staged.old_object_id, staged.new_object_id);
                assert_eq!(
                    staged.new_object_id.as_deref(),
                    Some(
                        parent
                            .git_in(&parent.path.join(path), &["rev-parse", "HEAD"])
                            .await
                            .as_str()
                    )
                );
            }
            _ => assert!(changes.staged.iter().all(|staged| staged.path != path)),
        }
        // The child's own files are never listed by the parent.
        assert!(changes
            .untracked
            .iter()
            .all(|untracked| !untracked.path.starts_with(path)));
        assert_eq!(
            std::fs::read_to_string(parent.path.join(path).join("untracked.txt")).unwrap(),
            "new\n"
        );
    }
}

#[tokio::test]
async fn keeps_spaces_quotes_and_non_ascii_names_verbatim() {
    let repository = TempRepo::init().await;
    let mut names = vec![
        "with space.txt",
        "it's.txt",
        "naïve/файл 日本語.txt",
        "emoji 😀.txt",
        "-leading-dash.txt",
        "trailing space .txt",
        "glob[1].txt",
    ];
    if cfg!(unix) {
        names.extend([
            "glob[1]*.txt",
            "\"quoted\".txt",
            "tab\there.txt",
            "line\nbreak.txt",
            "back\\slash.txt",
        ]);
    }
    for name in &names {
        repository.write(name, "base\n");
    }
    commit_all(&repository, "base").await;
    for name in &names {
        repository.write(name, "changed\n");
        repository.write(&format!("{name}.new"), "new\n");
    }
    repository.git(&["add", "--", "with space.txt"]).await;
    let renamed = if cfg!(windows) {
        "it's renamed.txt"
    } else {
        "it's renamed \"twice\".txt"
    };
    repository.git(&["mv", "--", "it's.txt", renamed]).await;

    let changes = read_everything(&repository).await;
    let mut unstaged = paths(&changes.unstaged);
    unstaged.sort_unstable();
    let mut expected: Vec<String> = names
        .iter()
        .filter(|name| **name != "with space.txt" && **name != "it's.txt")
        .map(|name| (*name).to_owned())
        .collect();
    expected.push(renamed.to_owned());
    expected.sort_unstable();
    assert_eq!(unstaged, expected);
    assert_eq!(
        named(&changes.staged, renamed).previous_path.as_deref(),
        Some("it's.txt")
    );
    assert_eq!(
        named(&changes.unstaged, renamed).previous_path.as_deref(),
        Some("it's.txt")
    );
    assert_eq!(
        named(&changes.staged, "with space.txt").status,
        RepositoryWorkingChangeStatus::Modified
    );
    let mut untracked = paths(&changes.untracked);
    untracked.sort_unstable();
    let mut expected: Vec<String> = names.iter().map(|name| format!("{name}.new")).collect();
    expected.sort_unstable();
    assert_eq!(untracked, expected);
    let value = serde_json::to_value(named(&changes.untracked, "naïve/файл 日本語.txt.new")).unwrap();
    assert_eq!(value["path"], "naïve/файл 日本語.txt.new");
    assert_eq!(value["statusCode"], "?");
    assert_eq!(value["previousPath"], serde_json::Value::Null);
}

#[tokio::test]
async fn reads_a_sha256_repository() {
    let directory = temporary_directory("git-workbench-working-tree-");
    let runner = test_runner();
    let run = |args: Vec<String>| {
        let runner = runner.clone();
        let cwd = directory.path().to_owned();
        async move { runner.run(&args, RunOptions::new(cwd)).await.unwrap().line() }
    };
    run(git_args![
        "init",
        "--quiet",
        "--initial-branch=main",
        "--object-format=sha256"
    ])
    .await;
    std::fs::write(directory.path().join("file.txt"), "one\n").unwrap();
    run(git_args!["add", "--", "file.txt"]).await;
    let blob = run(git_args!["rev-parse", ":file.txt"]).await;
    assert_eq!(blob.len(), 64);

    let changes = read_working_changes(
        &*runner,
        ReadWorkingChangesInput::new(repository_id(), directory.path()).untracked(true),
    )
    .await
    .unwrap();
    sample("repositoryWorkingChangesSchema", &changes);
    assert_eq!(changes.staged[0].new_object_id.as_deref(), Some(blob.as_str()));
    assert_eq!(changes.staged[0].old_object_id, None);
}

#[tokio::test]
async fn asks_git_only_for_the_visibility_a_caller_needs() {
    let expected = |untracked: &str, ignored: bool| {
        let mut args = git_args![
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            untracked
        ];
        if ignored {
            args.push("--ignored=matching".to_owned());
        }
        args.extend(git_args!["-z", "--"]);
        args
    };
    for (include_untracked, include_ignored, untracked, ignored) in [
        (false, false, "--untracked-files=no", false),
        (true, false, "--untracked-files=all", false),
        (false, true, "--untracked-files=all", true),
        (true, true, "--untracked-files=all", true),
    ] {
        let runner = Scripted::new("? new.txt\0! ignored.txt\0");
        let token = CancellationToken::new();
        let changes = read_working_changes(
            &runner,
            ReadWorkingChangesInput::new(repository_id(), "/unused-disposable-target")
                .untracked(include_untracked)
                .ignored(include_ignored)
                .cancel(Some(token.clone())),
        )
        .await
        .unwrap();
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (args, options) = &calls[0];
        assert_eq!(*args, expected(untracked, ignored));
        assert_eq!(options.cwd, Path::new("/unused-disposable-target"));
        assert_eq!(options.timeout_ms, Some(10_000));
        assert_eq!(options.max_output_bytes, Some(4 * 1024 * 1024));
        assert!(options.env.is_empty() && options.stdin.is_none() && options.index_file.is_none());
        // The caller's token is the one Git is run with.
        token.cancel();
        assert!(options.cancel.as_ref().unwrap().is_cancelled());
        // Untracked records are scanned for an ignored-only read but stay hidden.
        assert_eq!(changes.untracked.len(), usize::from(include_untracked));
        assert_eq!(changes.counts.untracked, u32::from(include_untracked));
        // Whatever Git printed as ignored is reported.
        assert_eq!(changes.ignored.len(), 1);
    }

    let runner = Scripted::new("");
    read_working_changes(&runner, ReadWorkingChangesInput::new(repository_id(), "/unused"))
        .await
        .unwrap();
    assert!(runner.calls.lock().unwrap()[0].1.cancel.is_none());
}

#[tokio::test]
async fn caps_each_area_and_every_count() {
    let id = "a".repeat(40);
    let mut output = String::new();
    for index in 0..10_001 {
        output.push_str(&format!(
            "1 MM N... 100644 100644 100644 {id} {id} tracked-{index}.txt\0"
        ));
    }
    for index in 0..100_002 {
        output.push_str(&format!("? untracked-{index}.txt\0"));
    }
    for index in 0..3 {
        output.push_str(&format!("! ignored-{index}.txt\0"));
    }
    let runner = Scripted::new(output);
    let changes = read_working_changes(
        &runner,
        ReadWorkingChangesInput::new(repository_id(), "/unused")
            .untracked(true)
            .ignored(true),
    )
    .await
    .unwrap();
    assert_eq!(changes.staged.len(), 10_000);
    assert_eq!(changes.unstaged.len(), 10_000);
    assert_eq!(changes.untracked.len(), 10_000);
    assert_eq!(changes.ignored.len(), 3);
    assert_eq!(changes.staged[9_999].path, "tracked-9999.txt");
    assert_eq!(changes.untracked[9_999].path, "untracked-9999.txt");
    assert_eq!(
        changes.counts,
        RepositoryWorkingChangeCounts {
            staged: 10_001,
            unstaged: 10_001,
            untracked: 100_000,
            ignored: 3,
            conflicted: 0,
        }
    );
    assert!(changes.truncated);
    sample("repositoryWorkingChangesSchema", &changes);

    let exact: String = (0..10_000).map(|index| format!("? file-{index}\0")).collect();
    let changes = read_working_changes(
        &Scripted::new(exact),
        ReadWorkingChangesInput::new(repository_id(), "/unused").untracked(true),
    )
    .await
    .unwrap();
    assert_eq!(changes.untracked.len(), 10_000);
    assert!(!changes.truncated);
}

#[tokio::test]
async fn counts_a_conflicted_path_once() {
    let id = "a".repeat(40);
    let record = format!("u UU N... 100644 100644 100644 100644 {id} {id} {id} same.txt\0");
    let output = format!("{record}{record}u AA N... 000000 100644 100644 100644 {id} {id} {id} other.txt\0");
    let changes = read_working_changes(
        &Scripted::new(output),
        ReadWorkingChangesInput::new(repository_id(), "/unused"),
    )
    .await
    .unwrap();
    assert_eq!(changes.counts.conflicted, 2);
    assert_eq!(changes.counts.unstaged, 3);
    assert_eq!(changes.unstaged.len(), 3);
}

#[tokio::test]
async fn refuses_a_response_the_contract_would_reject() {
    let error = read_working_changes(
        &Scripted::new("? file.txt\0"),
        ReadWorkingChangesInput::new("repo-not-an-id", "/unused").untracked(true),
    )
    .await
    .unwrap_err();
    assert!(!error.is_expected());
    assert!(error.to_string().contains("invalid repository"));

    let long = "p".repeat(32_769);
    let error = read_working_changes(
        &Scripted::new(format!("? {long}\0")),
        ReadWorkingChangesInput::new(repository_id(), "/unused").untracked(true),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("too long"));
    let longest = "p".repeat(32_768);
    assert!(read_working_changes(
        &Scripted::new(format!("? {longest}\0")),
        ReadWorkingChangesInput::new(repository_id(), "/unused").untracked(true),
    )
    .await
    .is_ok());

    // Malformed status output is an internal failure, never a partial list.
    let error = read_working_changes(
        &Scripted::new("1 AM N... 100644"),
        ReadWorkingChangesInput::new(repository_id(), "/unused"),
    )
    .await
    .unwrap_err();
    assert!(!error.is_expected());
    assert!(error.to_string().contains("incomplete"));
}

#[tokio::test]
async fn passes_runner_failures_through_unchanged() {
    let error = read_working_changes(&Cancelled, ReadWorkingChangesInput::new(repository_id(), "/unused"))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());

    let directory = temporary_directory("git-workbench-working-tree-");
    let error = read_working_changes(
        &*test_runner(),
        ReadWorkingChangesInput::new(repository_id(), directory.path()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.git_command().unwrap().exit_code, Some(128));

    let token = CancellationToken::new();
    token.cancel();
    let repository = TempRepo::with_commit().await;
    let error = read_working_changes(
        &*repository.runner,
        ReadWorkingChangesInput::new(repository_id(), &repository.path).cancel(Some(token)),
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());
}

#[tokio::test]
async fn does_not_take_the_index_lock_or_refresh_the_index() {
    let repository = TempRepo::with_commit().await;
    // Make the cached stat data stale so that an ordinary status would rewrite the index.
    repository.write("file.txt", "one\n");
    let index = repository.git_dir().join("index");
    let before = std::fs::read(&index).unwrap();
    std::fs::write(repository.git_dir().join("index.lock"), "external lock").unwrap();
    let changes = read_working_changes(&*repository.runner, everything(&repository))
        .await
        .unwrap();
    assert!(changes.unstaged.is_empty());
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(repository.git_dir().join("index.lock")).unwrap(),
        "external lock"
    );
}

// ---------------------------------------------------------------------------------------------
// request payloads
// ---------------------------------------------------------------------------------------------

#[test]
fn validates_the_working_changes_request() {
    let request: RepositoryWorkingChangesRequest = serde_json::from_value(serde_json::json!({
        "id": repository_id(),
        "includeUntracked": true,
        "includeIgnored": false,
    }))
    .unwrap();
    assert_eq!(request.validate(), Ok(()));
    assert!(request.include_untracked && !request.include_ignored);
    sample("repositoryWorkingChangesRequestSchema", &request);

    let wrong = RepositoryWorkingChangesRequest {
        id: "repo-1".into(),
        ..request
    };
    assert_eq!(wrong.validate(), Err(Invalid("repository id")));
    assert!(
        serde_json::from_value::<RepositoryWorkingChangesRequest>(serde_json::json!({
            "id": repository_id(),
            "includeUntracked": true,
            "includeIgnored": false,
            "cwd": "/elsewhere",
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<RepositoryWorkingChangesRequest>(serde_json::json!({
            "id": repository_id(),
            "includeUntracked": true,
        }))
        .is_err()
    );
}

#[test]
fn validates_a_working_change_target() {
    let target = |path: &str, previous: Option<&str>| RepositoryWorkingChangeTarget {
        area: RepositoryWorkingChangeArea::Unstaged,
        path: path.to_owned(),
        previous_path: previous.map(str::to_owned),
    };
    assert_eq!(target("folder/file name.txt", None).validate(), Ok(()));
    assert_eq!(target("new.txt", Some("old/name.txt")).validate(), Ok(()));
    for path in [
        "",
        "/absolute",
        "trailing/",
        "double//slash",
        "./relative",
        "up/../level",
        "..",
        "nul\0byte",
    ] {
        assert_eq!(
            target(path, None).validate(),
            Err(Invalid("working change path")),
            "{path:?}"
        );
        assert_eq!(
            target("file.txt", Some(path)).validate(),
            Err(Invalid("working change previous path")),
            "{path:?}"
        );
    }
    assert_eq!(target(&"p".repeat(32_768), None).validate(), Ok(()));
    assert!(target(&"p".repeat(32_769), None).validate().is_err());
    // A dot inside a name is not a relative component.
    assert_eq!(target(".hidden/..file/a.b", None).validate(), Ok(()));

    let parsed: RepositoryWorkingChangeTarget = serde_json::from_value(serde_json::json!({
        "area": "staged",
        "path": "a.txt",
        "previousPath": null,
    }))
    .unwrap();
    assert_eq!(parsed.area, RepositoryWorkingChangeArea::Staged);
    assert!(
        serde_json::from_value::<RepositoryWorkingChangeTarget>(serde_json::json!({
            "area": "staged",
            "path": "a.txt",
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<RepositoryWorkingChangeTarget>(serde_json::json!({
            "area": "conflicted",
            "path": "a.txt",
            "previousPath": null,
        }))
        .is_err()
    );
}

#[test]
fn revision_paths_follow_the_contract() {
    assert!(is_revision_path(""));
    assert!(is_revision_path("a/b c/d.txt"));
    assert!(!is_revision_path("a/./b"));
    assert!(!is_revision_path("a\\..\\b/.."));
    assert!(is_revision_path("a\\..\\b"));
    // The bound is in code points: an emoji counts once.
    assert!(is_revision_path(&"😀".repeat(32_768)));
    assert!(!is_revision_path(&"😀".repeat(32_769)));
}

#[test]
fn a_change_round_trips_through_its_contract_form() {
    let change = RepositoryWorkingChange {
        area: RepositoryWorkingChangeArea::Staged,
        status: RepositoryWorkingChangeStatus::Renamed,
        status_code: 'R',
        index_status: 'R',
        worktree_status: '.',
        path: "new.txt".into(),
        previous_path: Some("old.txt".into()),
        similarity: Some(92),
        old_mode: Some("100644".into()),
        new_mode: Some("100755".into()),
        old_object_id: Some("a".repeat(40)),
        new_object_id: None,
        nested_repository: false,
    };
    let value = sample("repositoryWorkingChangeSchema", &change);
    assert_eq!(
        value,
        serde_json::json!({
            "area": "staged",
            "status": "renamed",
            "statusCode": "R",
            "indexStatus": "R",
            "worktreeStatus": ".",
            "path": "new.txt",
            "previousPath": "old.txt",
            "similarity": 92,
            "oldMode": "100644",
            "newMode": "100755",
            "oldObjectId": "a".repeat(40),
            "newObjectId": null,
        })
    );
    assert_eq!(
        serde_json::from_value::<RepositoryWorkingChange>(value).unwrap(),
        change
    );
    for (status, text) in [
        (RepositoryWorkingChangeStatus::Added, "added"),
        (RepositoryWorkingChangeStatus::Copied, "copied"),
        (RepositoryWorkingChangeStatus::Deleted, "deleted"),
        (RepositoryWorkingChangeStatus::Modified, "modified"),
        (RepositoryWorkingChangeStatus::Renamed, "renamed"),
        (RepositoryWorkingChangeStatus::TypeChanged, "type-changed"),
        (RepositoryWorkingChangeStatus::Unmerged, "unmerged"),
        (RepositoryWorkingChangeStatus::Untracked, "untracked"),
        (RepositoryWorkingChangeStatus::Ignored, "ignored"),
        (RepositoryWorkingChangeStatus::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(status).unwrap(), text);
    }
    for (area, text) in [
        (RepositoryWorkingChangeArea::Staged, "staged"),
        (RepositoryWorkingChangeArea::Unstaged, "unstaged"),
        (RepositoryWorkingChangeArea::Untracked, "untracked"),
        (RepositoryWorkingChangeArea::Ignored, "ignored"),
    ] {
        assert_eq!(serde_json::to_value(area).unwrap(), text);
    }
}

#[tokio::test]
async fn reports_an_unknown_code_as_an_unknown_status() {
    let id = "a".repeat(40);
    let output = format!("1 ZM N... 100644 100644 100644 {id} {id} odd.txt\0");
    let changes = read_working_changes(
        &Scripted::new(output),
        ReadWorkingChangesInput::new(repository_id(), "/unused"),
    )
    .await
    .unwrap();
    assert_eq!(changes.staged[0].status, RepositoryWorkingChangeStatus::Unknown);
    assert_eq!(changes.staged[0].status_code, 'X');
    assert_eq!(changes.unstaged[0].status, RepositoryWorkingChangeStatus::Modified);
    sample("repositoryWorkingChangesSchema", &changes);
}

/// Git does not look into a repository inside this one, so its files cannot be staged here.
#[tokio::test]
async fn marks_an_untracked_folder_that_is_a_repository_of_its_own() {
    let repository = TempRepo::with_commit().await;
    repository.write("folder/file", "a file\n");
    repository.write("deep/nested/file", "a file\n");
    repository.write("new/file", "a file\n");
    repository.write("ignored/file", "a file\n");
    repository.write(".git/info/exclude", "/ignored/\n");
    for (folder, commits) in [("deep/nested", true), ("new", false), ("ignored", true)] {
        let nested = repository.path.join(folder);
        repository.git_in(&nested, &["init", "--quiet"]).await;
        if commits {
            repository.git_in(&nested, &["add", "--all"]).await;
            let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.invalid"];
            let commit = [&identity[..], &["commit", "--quiet", "-m", "nested"]].concat();
            repository.git_in(&nested, &commit).await;
        }
    }
    repository
        .git(&["worktree", "add", "--quiet", "--detach", "linked"])
        .await;
    let changes = read_everything(&repository).await;
    let listed: Vec<(&str, bool)> = changes
        .untracked
        .iter()
        .map(|change| (change.path.as_str(), change.nested_repository))
        .collect();
    assert_eq!(
        listed,
        [
            ("deep/nested/", true),
            ("folder/file", false),
            ("linked/", true),
            ("new/", true),
        ]
    );
    assert!(changes.ignored.iter().all(|change| !change.nested_repository));
}
