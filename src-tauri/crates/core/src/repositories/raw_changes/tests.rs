use super::*;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";
const ZERO: &str = "0000000000000000000000000000000000000000";

async fn read(repository: &TempRepo, args: &[&str]) -> Vec<RepositoryCommitChange> {
    let output = repository.try_git(args).await.unwrap();
    let changes = parse_raw_changes(&output.stdout).unwrap();
    for change in &changes {
        sample("repositoryCommitChangeSchema", change);
    }
    changes
}

/// The change list of one commit, with the arguments the revision service uses.
async fn committed(repository: &TempRepo, commit: &str) -> Vec<RepositoryCommitChange> {
    read(
        repository,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--no-ext-diff",
            "--no-textconv",
            "--raw",
            "-r",
            "-M",
            "-C",
            "--diff-merges=first-parent",
            "-z",
            commit,
            "--",
        ],
    )
    .await
}

/// What an amend would contain, with the arguments the commit service uses.
async fn amended(repository: &TempRepo, base: &AmendBase) -> Vec<RepositoryCommitChange> {
    read(
        repository,
        &[
            "diff-index",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--raw",
            "-M",
            "-C",
            "-z",
            &base.base,
            "--",
        ],
    )
    .await
}

fn change<'a>(changes: &'a [RepositoryCommitChange], path: &str) -> &'a RepositoryCommitChange {
    changes
        .iter()
        .find(|change| change.path == path)
        .unwrap_or_else(|| panic!("{path} is in {changes:?}"))
}

fn failure(output: impl AsRef<[u8]>) -> String {
    let error = parse_raw_changes(output.as_ref()).unwrap_err();
    assert!(!error.is_expected());
    error.to_string()
}

#[tokio::test]
async fn reads_changed_paths_from_committed_revisions() {
    let repository = TempRepo::init().await;
    // Windows does not allow a line feed in a file name.
    let odd = if cfg!(windows) { "odd-name.txt" } else { "odd\nname.txt" };
    repository.write("root.txt", "root\n");
    repository.write("removed.txt", "removed, and unlike any other file\n");
    repository.commit_file("src/file.txt", "first\n", "partial").await;
    repository.git(&["add", "-A", "--"]).await;
    repository.git(&["commit", "--quiet", "--amend", "-m", "first"]).await;
    let first = repository.head().await;

    repository.git(&["mv", "--", "root.txt", "renamed.txt"]).await;
    repository.git(&["rm", "--quiet", "--", "removed.txt"]).await;
    repository.write("src/file.txt", "second\n");
    repository.write(odd, "unusual path\n");
    repository.git(&["add", "-A", "--"]).await;
    repository.git(&["commit", "--quiet", "-m", "second"]).await;
    let second = repository.head().await;

    let changes = committed(&repository, &second).await;
    let renamed = change(&changes, "renamed.txt");
    assert_eq!(renamed.status, RepositoryCommitChangeStatus::Renamed);
    assert_eq!(renamed.previous_path.as_deref(), Some("root.txt"));
    assert_eq!(renamed.similarity, Some(100));
    assert_eq!(renamed.old_object_id, renamed.new_object_id);

    let modified = change(&changes, "src/file.txt");
    assert_eq!(modified.status, RepositoryCommitChangeStatus::Modified);
    assert_eq!(modified.previous_path, None);
    assert_eq!(modified.similarity, None);
    assert_eq!(modified.old_mode.as_deref(), Some("100644"));
    assert_eq!(
        modified.new_object_id.as_deref(),
        Some(repository.git(&["rev-parse", "HEAD:src/file.txt"]).await.as_str())
    );

    let added = change(&changes, odd);
    assert_eq!(added.status, RepositoryCommitChangeStatus::Added);
    assert_eq!((&added.old_mode, &added.old_object_id), (&None, &None));
    assert_eq!(added.new_mode.as_deref(), Some("100644"));

    let deleted = change(&changes, "removed.txt");
    assert_eq!(deleted.status, RepositoryCommitChangeStatus::Deleted);
    assert_eq!((&deleted.new_mode, &deleted.new_object_id), (&None, &None));
    assert_eq!(deleted.old_mode.as_deref(), Some("100644"));

    let names = repository
        .try_git(&[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-M",
            "-C",
            "-z",
            &second,
            "--",
        ])
        .await
        .unwrap()
        .text();
    let expected: Vec<&str> = names.split('\0').filter(|name| !name.is_empty()).collect();
    let paths: Vec<&str> = changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(paths, expected);

    let root = committed(&repository, &first).await;
    assert_eq!(root.len(), 3);
    assert!(root
        .iter()
        .all(|change| change.status == RepositoryCommitChangeStatus::Added));
}

#[tokio::test]
async fn compares_a_merge_against_its_first_parent() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["switch", "--quiet", "-c", "feature"]).await;
    repository.commit_file("feature.txt", "feature\n", "feature").await;
    repository.git(&["switch", "--quiet", "main"]).await;
    repository.commit_file("main.txt", "main\n", "main").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "merge", "feature"])
        .await;
    let changes = committed(&repository, "HEAD").await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "feature.txt");
}

#[tokio::test]
async fn reads_a_copy_with_its_source() {
    let repository = TempRepo::init().await;
    let content: String = (0..50).map(|line| format!("line {line}\n")).collect();
    repository.commit_file("source.txt", &content, "source").await;
    repository.write("source.txt", format!("{content}more\n"));
    repository.write("copy.txt", &content);
    repository.git(&["add", "-A"]).await;
    repository.git(&["commit", "--quiet", "-m", "copy"]).await;
    let changes = committed(&repository, "HEAD").await;
    let copied = change(&changes, "copy.txt");
    assert_eq!(copied.status, RepositoryCommitChangeStatus::Copied);
    assert_eq!(copied.previous_path.as_deref(), Some("source.txt"));
    assert_eq!(copied.similarity, Some(100));
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_is_not_utf8_leaves_its_neighbours_intact() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repository = TempRepo::init().await;
    repository.write("a.txt", "a\n");
    let name = OsStr::from_bytes(b"b-\xff\xfe.txt");
    if std::fs::write(repository.path.join(name), "b\n").is_err() {
        return; // macOS file systems refuse the name.
    }
    repository.write("c-\u{e9}.txt", "c\n");
    repository.git(&["add", "-A"]).await;
    repository.git(&["commit", "--quiet", "-m", "names"]).await;
    let paths: Vec<String> = committed(&repository, "HEAD")
        .await
        .into_iter()
        .map(|change| change.path)
        .collect();
    assert_eq!(paths, ["a.txt", "b-\u{fffd}\u{fffd}.txt", "c-\u{e9}.txt"]);
}

/// The working tree's side of an unstaged change has no object ID yet, so it has no mode either.
#[cfg(unix)]
#[tokio::test]
async fn reads_unstaged_and_type_changes() {
    let repository = TempRepo::with_commit().await;
    repository.commit_file("link", "target\n", "link").await;
    repository.write("file.txt", "edited\n");
    std::fs::remove_file(repository.path.join("link")).unwrap();
    std::os::unix::fs::symlink("file.txt", repository.path.join("link")).unwrap();
    let changes = read(
        &repository,
        &[
            "diff",
            "--raw",
            "--no-abbrev",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
        ],
    )
    .await;
    let edited = change(&changes, "file.txt");
    assert_eq!(edited.status, RepositoryCommitChangeStatus::Modified);
    assert_eq!(edited.old_mode.as_deref(), Some("100644"));
    assert_eq!((&edited.new_mode, &edited.new_object_id), (&None, &None));
    assert_eq!(
        change(&changes, "link").status,
        RepositoryCommitChangeStatus::TypeChanged
    );
}

#[tokio::test]
async fn reads_unmerged_entries() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "feature"]).await;
    repository.commit_file("file.txt", "feature\n", "feature").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.commit_file("file.txt", "main\n", "main").await;
    assert!(repository.try_git(&["merge", "feature"]).await.is_err());
    let changes = read(&repository, &["diff", "--cached", "--raw", "--no-abbrev", "-z"]).await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].status, RepositoryCommitChangeStatus::Unmerged);
    assert_eq!(changes[0].path, "file.txt");
}

#[test]
fn accepts_the_record_forms_git_can_produce() {
    assert_eq!(parse_raw_changes(b"").unwrap(), []);
    assert_eq!(parse_raw_changes(b"\0\0").unwrap(), []);

    let statuses = [
        ("A", RepositoryCommitChangeStatus::Added, None),
        ("D", RepositoryCommitChangeStatus::Deleted, None),
        ("M", RepositoryCommitChangeStatus::Modified, None),
        ("M090", RepositoryCommitChangeStatus::Modified, None),
        ("T", RepositoryCommitChangeStatus::TypeChanged, None),
        ("U", RepositoryCommitChangeStatus::Unmerged, None),
        ("X", RepositoryCommitChangeStatus::Unknown, None),
        ("\u{1f600}", RepositoryCommitChangeStatus::Unknown, None),
        ("R007", RepositoryCommitChangeStatus::Renamed, Some(7)),
        ("C100", RepositoryCommitChangeStatus::Copied, Some(100)),
        ("R101", RepositoryCommitChangeStatus::Renamed, None),
        ("R1000", RepositoryCommitChangeStatus::Renamed, None),
        ("R", RepositoryCommitChangeStatus::Renamed, None),
        ("R+5", RepositoryCommitChangeStatus::Renamed, None),
    ];
    for (token, status, similarity) in statuses {
        let source = if token.starts_with(['R', 'C']) { "before\0" } else { "" };
        let output = format!(":100644 100755 {OLD} {NEW} {token}\0{source}after\0");
        let changes = parse_raw_changes(output.as_bytes()).unwrap();
        assert_eq!(changes.len(), 1, "{token}");
        assert_eq!(changes[0].status, status, "{token}");
        assert_eq!(changes[0].similarity, similarity, "{token}");
        assert_eq!(changes[0].path, "after");
        assert_eq!(changes[0].previous_path.is_some(), !source.is_empty());
        sample("repositoryCommitChangeSchema", &changes[0]);
    }

    // One line ending before a header is skipped, duplicates and order are kept, SHA-256 is read.
    let long = "a".repeat(64);
    let zero = "0".repeat(64);
    let output = format!(
        "\n:100644 100644 {OLD} {NEW} M\0b\0\r\n:100644 100644 {OLD} {NEW} M\0b\0:000000 100644 {zero} {long} A\0a\0"
    );
    let changes = parse_raw_changes(output.as_bytes()).unwrap();
    let paths: Vec<&str> = changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(paths, ["b", "b", "a"]);
    assert_eq!(changes[2].old_object_id, None);
    assert_eq!(changes[2].new_object_id.as_deref(), Some(long.as_str()));
}

#[test]
fn refuses_malformed_records() {
    let record = "Git returned an invalid changed-file record.";
    let incomplete = "Git returned an incomplete changed-file record.";
    let metadata = "Git returned invalid changed-file metadata.";
    let path = "Git returned an incomplete changed-file path.";
    assert_eq!(failure("file.txt\0"), record);
    assert_eq!(failure(format!("\n\n:100644 100644 {OLD} {NEW} M\0a\0")), record);
    assert_eq!(failure(format!(":100644 100644 {OLD} {NEW}\0a\0")), incomplete);
    // A combined diff has one more mode and ID per parent.
    assert_eq!(
        failure(format!("::100644 100644 100644 {OLD} {OLD} {NEW} MM\0a\0")),
        incomplete
    );
    assert_eq!(failure(format!(": 100644 100644 {OLD} {NEW}\0a\0")), metadata);
    assert_eq!(failure(format!(":100644 100644 {OLD} {NEW} \0a\0")), metadata);
    assert_eq!(failure(format!(":10064 100644 {OLD} {NEW} M\0a\0")), metadata);
    assert_eq!(failure(format!(":100644 10064x {OLD} {NEW} M\0a\0")), metadata);
    assert_eq!(failure(format!(":100644 100644 1111111 {NEW} M\0a\0")), metadata);
    assert_eq!(failure(format!(":100644 000000 {OLD} 0000000 M\0a\0")), metadata);
    assert_eq!(failure(format!(":100644 100644 {OLD} {NEW} M")), path);
    assert_eq!(failure(format!(":100644 000000 {OLD} {ZERO} D\0\0")), path);
    assert_eq!(failure(format!(":100644 100644 {OLD} {NEW} R100\0only\0")), path);
    assert_eq!(failure(format!(":100644 100644 {OLD} {NEW} R100\0\0after\0")), path);
}

#[tokio::test]
async fn compares_an_amended_commit_with_the_parent_of_head() {
    let repository = TempRepo::init().await;
    let parent = repository.commit_file("kept.txt", "kept\n", "base").await;
    let commit = repository
        .commit_file("committed.txt", "from the commit\n", "commit to amend")
        .await;
    repository.write("staged-now.txt", "staged after the commit\n");
    repository.git(&["add", "--", "staged-now.txt"]).await;

    let base = resolve_amend_base(&*repository.runner, &repository.path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        base,
        AmendBase {
            commit_id: commit,
            parent_id: Some(parent.clone()),
            base: parent,
        }
    );
    // Both the commit's own file and the newly staged one, because both land in the amended commit.
    let changes = amended(&repository, &base).await;
    let paths: Vec<&str> = changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(paths, ["committed.txt", "staged-now.txt"]);
}

#[tokio::test]
async fn compares_an_amended_merge_with_its_first_parent() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("topic.txt", "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let main = repository.commit_file("main.txt", "main\n", "main").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "Merge topic", "topic"])
        .await;
    let base = resolve_amend_base(&*repository.runner, &repository.path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(base.parent_id.as_deref(), Some(main.as_str()));
    let changes = amended(&repository, &base).await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "topic.txt");
}

#[tokio::test]
async fn compares_an_amended_root_commit_with_the_empty_tree() {
    let repository = TempRepo::init().await;
    let commit = repository.commit_file("first.txt", "first\n", "root commit").await;
    let base = resolve_amend_base(&*repository.runner, &repository.path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(base.commit_id, commit);
    assert_eq!(base.parent_id, None);
    assert_eq!(base.base, "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    let changes = amended(&repository, &base).await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "first.txt");
    // Computing the ID does not write the tree.
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn an_unborn_branch_has_nothing_to_amend() {
    let repository = TempRepo::init().await;
    repository.write("file.txt", "one\n");
    repository.git(&["add", "--", "file.txt"]).await;
    assert_eq!(
        resolve_amend_base(&*repository.runner, &repository.path).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn a_git_that_cannot_run_is_not_an_unborn_branch() {
    let repository = TempRepo::init().await;
    let error = resolve_amend_base(&*repository.runner, &repository.sibling("missing"))
        .await
        .unwrap_err();
    assert!(!error.is_git_command());
}

#[test]
fn an_unavailable_revision_can_be_recognised() {
    let error = Error::from(RevisionNotFoundError);
    assert!(error.downcast_ref::<RevisionNotFoundError>().is_some());
    assert_eq!(
        error.to_string(),
        "The selected revision is not available in this repository."
    );
}
