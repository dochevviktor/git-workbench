use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::error::{GitCommandError, GitError};
use crate::git::{CommandResult, GitVersion};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

pub(super) fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

pub(super) fn request(repository: &TempRepo, commit_id: &str, path: &str) -> ReadFileHistoryInput {
    ReadFileHistoryInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
        scope: None,
    }
}

fn scoped(repository: &TempRepo, commit_id: &str, path: &str, scope: RepositoryHistoryScope) -> ReadFileHistoryInput {
    ReadFileHistoryInput {
        scope: Some(scope),
        ..request(repository, commit_id, path)
    }
}

fn lines(start: u32, end: u32) -> RepositoryHistoryScope {
    RepositoryHistoryScope::Lines { start, end }
}

const DIRECTORY: RepositoryHistoryScope = RepositoryHistoryScope::Directory {};

/// Stages everything and commits it. Returns the new commit ID.
pub(super) async fn commit_all(repository: &TempRepo, subject: &str) -> String {
    repository.git(&["add", "-A", "--"]).await;
    repository
        .git(&[
            "-c",
            "user.name=File History Author",
            "-c",
            "user.email=file-history@example.test",
            "commit",
            "--quiet",
            "-m",
            subject,
        ])
        .await;
    repository.head().await
}

/// Like [`commit_all`], at a given author and committer time in seconds since the epoch, for
/// histories whose order must not depend on how fast the fixture was built.
async fn commit_all_at(repository: &TempRepo, subject: &str, seconds: u64) -> String {
    repository.git(&["add", "-A", "--"]).await;
    let date = format!("@{seconds} +0000");
    repository
        .runner
        .run(
            &git_args!["commit", "--quiet", "-m", subject],
            RunOptions::new(&repository.path)
                .env("GIT_AUTHOR_DATE", &date)
                .env("GIT_COMMITTER_DATE", &date),
        )
        .await
        .unwrap();
    repository.head().await
}

async fn history(repository: &TempRepo, commit_id: &str, path: &str) -> RepositoryFileHistory {
    read_file_history(&*repository.runner, request(repository, commit_id, path))
        .await
        .unwrap()
}

async fn blame(repository: &TempRepo, commit_id: &str, path: &str) -> RepositoryBlame {
    read_blame(&*repository.runner, request(repository, commit_id, path))
        .await
        .unwrap()
}

fn ids(history: &RepositoryFileHistory) -> Vec<&str> {
    history
        .revisions
        .iter()
        .map(|revision| revision.commit.id.as_str())
        .collect()
}

fn paths(history: &RepositoryFileHistory) -> Vec<&str> {
    history
        .revisions
        .iter()
        .map(|revision| revision.path.as_str())
        .collect()
}

fn statuses(history: &RepositoryFileHistory) -> Vec<RepositoryCommitChangeStatus> {
    history.revisions.iter().map(|revision| revision.status).collect()
}

fn contents(blame: &RepositoryBlame) -> Vec<&str> {
    blame.lines.iter().map(|line| line.content.as_str()).collect()
}

/// For every line: the attributed commit, the original path and the original line number.
fn origins(blame: &RepositoryBlame) -> Vec<(&str, &str, u32)> {
    blame
        .lines
        .iter()
        .map(|line| (line.commit_id.as_str(), line.original_path.as_str(), line.original_line))
        .collect()
}

fn path_failure(error: &Error) -> &str {
    error
        .downcast_ref::<FileHistoryPathError>()
        .map(|failure| failure.0.as_str())
        .unwrap_or_else(|| panic!("expected a path failure, got {error:?}"))
}

/// Keeps spaces, Unicode and leading dashes while using a name the native file system accepts.
fn fixture_name(value: &str) -> String {
    if cfg!(windows) {
        value
            .chars()
            .map(|character| match character {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\u{1f}' => ' ',
                other => other,
            })
            .collect()
    } else {
        value.to_owned()
    }
}

/// Imports a linear history without a working tree: every entry is one commit that sets `path` to
/// the given content. Thousands of commits take well under a second this way.
async fn import_history(repository: &TempRepo, path: &str, versions: impl Iterator<Item = String>) -> String {
    let mut stream: Vec<u8> = Vec::new();
    for (index, content) in versions.enumerate() {
        let subject = format!("change {}", index + 1);
        stream.extend_from_slice(b"commit refs/heads/main\n");
        stream.extend_from_slice(format!("mark :{}\n", index + 1).as_bytes());
        stream.extend_from_slice(
            format!(
                "committer Importer <importer@example.test> {} +0000\n",
                1_700_000_000 + index
            )
            .as_bytes(),
        );
        stream.extend_from_slice(format!("data {}\n{subject}\n", subject.len()).as_bytes());
        if index > 0 {
            stream.extend_from_slice(format!("from :{index}\n").as_bytes());
        }
        stream.extend_from_slice(format!("M 100644 inline {path}\ndata {}\n", content.len()).as_bytes());
        stream.extend_from_slice(content.as_bytes());
        stream.push(b'\n');
    }
    repository
        .runner
        .run(
            &git_args!["fast-import", "--quiet"],
            RunOptions::new(&repository.path).stdin(stream).timeout_ms(120_000),
        )
        .await
        .unwrap();
    repository.head().await
}

type Reply = Box<dyn Fn(&[String]) -> Result<CommandResult> + Send + Sync>;

/// Answers each command from a script and records what it was asked to run.
struct Scripted {
    reply: Reply,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(reply: impl Fn(&[String]) -> Result<CommandResult> + Send + Sync + 'static) -> Self {
        Self {
            reply: Box::new(reply),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(args, _)| args.clone())
            .collect()
    }
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options));
        (self.reply)(args)
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

fn output(stdout: impl Into<Vec<u8>>) -> Result<CommandResult> {
    Ok(CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: 0,
    })
}

fn exit_failure(args: &[String]) -> Result<CommandResult> {
    Err(GitError::Command(Box::new(GitCommandError {
        args: args.to_vec(),
        exit_code: Some(128),
        signal: None,
        stdout: Vec::new(),
        stderr: String::from("fatal: scripted failure"),
    }))
    .into())
}

fn has(args: &[String], argument: &str) -> bool {
    args.iter().any(|candidate| candidate == argument)
}

fn object_id(number: usize) -> String {
    format!("{number:040x}")
}

/// One commit as the service's log format prints it.
fn log_header(id: &str, parents: &str, subject: &str) -> String {
    format!(
        "{id}\0{parents}\0Ada\0ada@example.test\01767319445 +0100\0Bob\0bob@example.test\01767323046 +0000\0{subject}\0\0"
    )
}

/// A blob of `size` bytes whose blame output is `blame`, with commit metadata for `commits`.
fn scripted_blame(size: u64, blame: String, commits: Vec<String>) -> Scripted {
    Scripted::new(move |args| {
        if has(args, "-e") {
            output("")
        } else if has(args, "-t") {
            output("blob\n")
        } else if has(args, "-s") {
            output(format!("{size}\n"))
        } else if has(args, "blame") {
            output(blame.clone())
        } else if has(args, "--no-walk=unsorted") {
            output(
                commits
                    .iter()
                    .map(|id| format!("{}\n", log_header(id, "", "scripted")))
                    .collect::<String>(),
            )
        } else {
            exit_failure(args)
        }
    })
}

fn scripted_input(path: &str) -> ReadFileHistoryInput {
    ReadFileHistoryInput {
        repository_id: repository_id(),
        cwd: std::env::temp_dir(),
        commit_id: object_id(0xabc),
        path: path.to_owned(),
        scope: None,
    }
}

// ---------------------------------------------------------------------------------------------
// The service's own cases.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn follows_a_committed_rename_and_attributes_historical_lines_without_changing_the_checkout() {
    let repository = TempRepo::init().await;
    repository.write("old.txt", "Alpha\nBeta\n");
    let first = commit_all(&repository, "Create original filename").await;
    repository.write("old.txt", "Alpha\nBeta revised\n");
    let second = commit_all(&repository, "Edit before rename").await;
    repository.git(&["mv", "--", "old.txt", "renamed café.txt"]).await;
    let rename = commit_all(&repository, "Rename synthetic notes").await;
    repository.write("renamed café.txt", "Alpha\nBeta revised\nGamma\n");
    let newest = commit_all(&repository, "Edit after rename").await;

    let history = history(&repository, &newest, "renamed café.txt").await;
    assert_eq!(ids(&history), [&newest, &rename, &second, &first]);
    assert_eq!(
        paths(&history),
        ["renamed café.txt", "renamed café.txt", "old.txt", "old.txt"]
    );
    let renamed = &history.revisions[1];
    assert_eq!(renamed.status, RepositoryCommitChangeStatus::Renamed);
    assert_eq!(renamed.previous_path.as_deref(), Some("old.txt"));
    assert_eq!(renamed.path, "renamed café.txt");
    assert_eq!(renamed.similarity, Some(100));
    assert_eq!(history.starting_commit_id, newest);
    assert!(!history.truncated);
    assert!(history.revisions.iter().all(|revision| revision.changes.is_none()));
    assert_eq!(history.revisions[0].commit.author.name, "File History Author");
    assert_eq!(history.revisions[0].commit.author.email, "file-history@example.test");
    assert_eq!(history.revisions[0].commit.subject, "Edit after rename");
    assert_eq!(history.revisions[0].commit.parents, std::slice::from_ref(&rename));
    assert!(history.revisions[3].commit.parents.is_empty());
    sample("repositoryFileHistorySchema", &history);
    sample("repositoryFileHistoryRevisionSchema", &history.revisions[1]);
    sample("repositoryHistoryCommitSchema", &history.revisions[0].commit);
    sample("repositoryHistoryPersonSchema", &history.revisions[0].commit.author);

    let blame = blame(&repository, &newest, "renamed café.txt").await;
    assert_eq!(blame.state, RepositoryBlameState::Text);
    assert_eq!(contents(&blame), ["Alpha", "Beta revised", "Gamma"]);
    assert_eq!(blame.lines.iter().map(|line| line.line).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(
        origins(&blame),
        [
            (first.as_str(), "old.txt", 1),
            (second.as_str(), "old.txt", 2),
            (newest.as_str(), "renamed café.txt", 3)
        ]
    );
    let blamed: Vec<&str> = blame.commits.iter().map(|commit| commit.id.as_str()).collect();
    assert_eq!(blamed, [&first, &second, &newest]);
    assert_eq!(blame.byte_length, Some(25));
    assert_eq!(blame.message, None);
    assert!(!blame.truncated);
    sample("repositoryBlameSchema", &blame);
    sample("repositoryBlameLineSchema", &blame.lines[0]);

    assert_eq!(repository.head().await, newest);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn tracks_selected_code_and_directory_descendants_across_successive_renames_omitting_unrelated_edits() {
    let repository = TempRepo::init().await;
    repository.write("old/code.txt", "alpha\nbeta\ngamma\ndelta\nepsilon\n");
    let first = commit_all(&repository, "Create code").await;
    repository.write("old/code.txt", "alpha\nbeta revised\ngamma\ndelta\nepsilon\n");
    let second = commit_all(&repository, "Edit chosen line").await;
    repository.git(&["mv", "old", "middle"]).await;
    let once = commit_all(&repository, "Rename directory once").await;
    repository.git(&["mv", "middle", "new"]).await;
    let renamed = commit_all(&repository, "Rename directory twice").await;
    repository.write("new/code.txt", "alpha\nbeta revised\ngamma\ndelta\nother edit\n");
    repository.write("new/second.txt", "another descendant\n");
    let head = commit_all(&repository, "Edit elsewhere").await;

    let directory = read_file_history(&*repository.runner, scoped(&repository, &head, "new", DIRECTORY))
        .await
        .unwrap();
    let listed: Vec<&str> = directory.revisions[0]
        .changes
        .as_ref()
        .unwrap()
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    assert_eq!(listed, ["new/code.txt", "new/second.txt"]);
    assert_eq!(ids(&directory), [&head, &renamed, &once, &second, &first]);
    assert_eq!(directory.revisions.last().unwrap().path, "old/code.txt");
    assert_eq!(
        paths(&directory),
        [
            "new/code.txt",
            "new/code.txt",
            "middle/code.txt",
            "old/code.txt",
            "old/code.txt"
        ]
    );
    assert_eq!(directory.revisions[1].previous_path.as_deref(), Some("middle/code.txt"));
    assert_eq!(directory.path, "new");
    sample("repositoryFileHistorySchema", &directory);
    sample("repositoryFileHistoryRevisionSchema", &directory.revisions[0]);
    sample(
        "repositoryHistoricalChangeSchema",
        &directory.revisions[1].changes.as_ref().unwrap()[0],
    );

    let selected = read_file_history(
        &*repository.runner,
        scoped(&repository, &head, "new/code.txt", lines(2, 2)),
    )
    .await
    .unwrap();
    assert_eq!(ids(&selected), [&second, &first]);
    assert_eq!(paths(&selected), ["old/code.txt", "old/code.txt"]);
    let outside = read_file_history(
        &*repository.runner,
        scoped(&repository, &head, "new/code.txt", lines(10, 12)),
    )
    .await
    .unwrap_err();
    assert_eq!(path_failure(&outside), "The selected lines are outside this revision.");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.head().await, head);
}

#[tokio::test]
async fn reads_exact_historical_binary_and_crlf_bytes_whatever_the_checkout_holds() {
    let repository = TempRepo::init().await;
    let bytes: [u8; 7] = [0xff, 0, 13, 10, 97, 13, 10];
    repository.write("bytes.dat", bytes);
    let commit_id = commit_all(&repository, "Bytes").await;
    repository.write("bytes.dat", "local work");

    let read = read_historical_file(&*repository.runner, request(&repository, &commit_id, "bytes.dat"))
        .await
        .unwrap();
    assert_eq!(read, bytes);
    assert_eq!(repository.read("bytes.dat"), "local work");
}

#[tokio::test]
async fn preserves_quoted_unicode_and_newline_filenames_in_blame_attribution() {
    let repository = TempRepo::init().await;
    let path = fixture_name("notes 𝄞\nwith\ttabs.txt");
    repository.write(&path, "attributed\n");
    let commit_id = commit_all(&repository, "Unicode pathname").await;

    let blame = blame(&repository, &commit_id, &path).await;
    assert_eq!(blame.lines[0].original_path, path);
    assert_eq!(blame.lines[0].original_line, 1);
    assert_eq!(blame.path, path);
    sample("repositoryBlameSchema", &blame);
}

#[tokio::test]
async fn reads_an_earlier_filename_at_the_selected_revision_and_rejects_unsafe_paths() {
    let repository = TempRepo::init().await;
    let first = repository.commit_file("notes.txt", "one\n", "first").await;
    let second = repository.commit_file("notes.txt", "one\ntwo\n", "second").await;

    let history = history(&repository, &second, "notes.txt").await;
    assert_eq!(history.starting_commit_id, second);
    assert_eq!(ids(&history), [&second, &first]);
    assert_eq!(paths(&history), ["notes.txt", "notes.txt"]);

    let unsafe_path = read_file_history(&*repository.runner, request(&repository, &second, "../notes.txt"))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&unsafe_path), "The historical file path is not valid.");

    let blame = blame(&repository, &second, "notes.txt").await;
    assert_eq!(blame.state, RepositoryBlameState::Text);
    assert_eq!(
        blame
            .lines
            .iter()
            .map(|line| (line.line, line.content.as_str()))
            .collect::<Vec<_>>(),
        [(1, "one"), (2, "two")]
    );
}

#[tokio::test]
async fn reports_an_unavailable_revision_instead_of_inventing_one() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("file.txt", "base", "base").await;
    let lost = repository.commit_file("file.txt", "lost", "lost").await;
    repository.git(&["reset", "--hard", &base]).await;
    repository
        .git(&["reflog", "expire", "--expire=now", "--expire-unreachable=now", "--all"])
        .await;
    repository.git(&["prune", "--expire=now"]).await;

    for commit_id in [lost.as_str(), "HEAD", "", &"g".repeat(40), &base[..39]] {
        let error = read_file_history(&*repository.runner, request(&repository, commit_id, "file.txt"))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<FileHistoryNotFoundError>().is_some());
        assert_eq!(error.to_string(), "The selected historical revision is not available.");
        let error = read_blame(&*repository.runner, request(&repository, commit_id, "file.txt"))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<FileHistoryNotFoundError>().is_some());
        let error = read_historical_file(&*repository.runner, request(&repository, commit_id, "file.txt"))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<FileHistoryNotFoundError>().is_some());
    }
    // A tree or a blob is not a revision either.
    let tree = repository.git(&["rev-parse", &format!("{base}^{{tree}}")]).await;
    let error = read_file_history(&*repository.runner, request(&repository, &tree, "file.txt"))
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<FileHistoryNotFoundError>().is_some());
    assert_eq!(repository.head().await, base);
}

// ---------------------------------------------------------------------------------------------
// File history.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn follows_a_file_across_several_renames() {
    let repository = TempRepo::init().await;
    repository.write("a.txt", "one\ntwo\nthree\n");
    let added = commit_all(&repository, "add").await;
    repository.git(&["mv", "a.txt", "b.txt"]).await;
    let first_rename = commit_all(&repository, "first rename").await;
    repository.write("b.txt", "one\ntwo\nthree\nfour\n");
    let appended = commit_all(&repository, "append").await;
    repository.write("nested dir/placeholder", "");
    repository.git(&["mv", "b.txt", "nested dir/c.txt"]).await;
    let second_rename = commit_all(&repository, "second rename").await;
    repository.write("nested dir/c.txt", "one\ntwo changed\nthree\nfour\n");
    let edited = commit_all(&repository, "edit").await;

    let followed = history(&repository, &edited, "nested dir/c.txt").await;
    assert_eq!(
        ids(&followed),
        [&edited, &second_rename, &appended, &first_rename, &added]
    );
    assert_eq!(
        paths(&followed),
        ["nested dir/c.txt", "nested dir/c.txt", "b.txt", "b.txt", "a.txt"]
    );
    use RepositoryCommitChangeStatus::{Added, Modified, Renamed};
    assert_eq!(statuses(&followed), [Modified, Renamed, Modified, Renamed, Added]);
    assert_eq!(
        followed
            .revisions
            .iter()
            .map(|revision| (revision.previous_path.as_deref(), revision.similarity))
            .collect::<Vec<_>>(),
        [
            (None, None),
            (Some("b.txt"), Some(100)),
            (None, None),
            (Some("a.txt"), Some(100)),
            (None, None)
        ]
    );

    // The history of an earlier revision starts there and uses the name the file had then.
    let earlier = history(&repository, &appended, "b.txt").await;
    assert_eq!(ids(&earlier), [&appended, &first_rename, &added]);
    assert_eq!(earlier.starting_commit_id, appended);
    assert_eq!(earlier.path, "b.txt");

    let blame = blame(&repository, &edited, "nested dir/c.txt").await;
    assert_eq!(
        origins(&blame),
        [
            (added.as_str(), "a.txt", 1),
            (edited.as_str(), "nested dir/c.txt", 2),
            (added.as_str(), "a.txt", 3),
            (appended.as_str(), "b.txt", 4)
        ]
    );
}

#[tokio::test]
async fn lists_the_deletion_and_the_earlier_life_of_a_file_that_was_added_again() {
    let repository = TempRepo::init().await;
    repository.write("keep.txt", "keeps the tree from becoming empty\n");
    repository.write("f.txt", "one\ntwo\n");
    let added = commit_all(&repository, "add").await;
    repository.write("f.txt", "one\ntwo\nthree\n");
    let modified = commit_all(&repository, "modify").await;
    repository.git(&["rm", "--quiet", "f.txt"]).await;
    let deleted = commit_all(&repository, "delete").await;
    repository.write("f.txt", "a fresh start\nwith nothing in common\n");
    let readded = commit_all(&repository, "add again").await;

    let history = history(&repository, &readded, "f.txt").await;
    assert_eq!(ids(&history), [&readded, &deleted, &modified, &added]);
    use RepositoryCommitChangeStatus::{Added, Deleted, Modified};
    assert_eq!(statuses(&history), [Added, Deleted, Modified, Added]);
    assert_eq!(paths(&history), ["f.txt"; 4]);
    assert!(history
        .revisions
        .iter()
        .all(|revision| revision.previous_path.is_none() && revision.similarity.is_none()));

    // At the revision that deleted it the file is not there to blame or to save.
    let error = read_blame(&*repository.runner, request(&repository, &deleted, "f.txt"))
        .await
        .unwrap_err();
    assert!(error.is_git_command());
    let error = read_historical_file(&*repository.runner, request(&repository, &deleted, "f.txt"))
        .await
        .unwrap_err();
    assert!(error.is_git_command());
    // Its history up to the parent is still readable.
    let before = self::history(&repository, &modified, "f.txt").await;
    assert_eq!(ids(&before), [&modified, &added]);
}

#[tokio::test]
async fn leaves_merge_commits_out_of_a_history_and_attributes_their_resolutions_in_blame() {
    let repository = TempRepo::init().await;
    repository.write("src/m.txt", "base\nshared\n");
    let base = commit_all_at(&repository, "base", 1_700_000_000).await;
    repository.git(&["checkout", "--quiet", "-b", "side"]).await;
    repository.write("src/m.txt", "side\nshared\n");
    let side = commit_all_at(&repository, "side", 1_700_000_100).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("src/m.txt", "main\nshared\n");
    let main = commit_all_at(&repository, "main edit", 1_700_000_200).await;
    assert!(repository.try_git(&["merge", "--quiet", "side"]).await.is_err());
    repository.write("src/m.txt", "resolved\nshared\n");
    let merge = commit_all_at(&repository, "merge", 1_700_000_300).await;
    assert_eq!(
        repository.git(&["rev-list", "--parents", "-1", &merge]).await,
        format!("{merge} {main} {side}")
    );

    // A followed file lists the newest commit first, whichever side of the merge it is on.
    let file = history(&repository, &merge, "src/m.txt").await;
    assert_eq!(ids(&file), [&main, &side, &base]);
    // A directory history keeps each line of development together, the merged one first.
    let directory = read_file_history(&*repository.runner, scoped(&repository, &merge, "src", DIRECTORY))
        .await
        .unwrap();
    assert_eq!(ids(&directory), [&side, &main, &base]);
    assert!(directory
        .revisions
        .iter()
        .all(|revision| revision.changes.as_ref().is_some_and(|changes| changes.len() == 1)));

    let blame = blame(&repository, &merge, "src/m.txt").await;
    assert_eq!(contents(&blame), ["resolved", "shared"]);
    assert_eq!(
        origins(&blame),
        [(merge.as_str(), "src/m.txt", 1), (base.as_str(), "src/m.txt", 2)]
    );
    let merged = blame.commits.iter().find(|commit| commit.id == merge).unwrap();
    assert_eq!(merged.parents, [main.clone(), side.clone()]);
    assert_eq!(merged.subject, "merge");
    sample("repositoryBlameSchema", &blame);
}

#[tokio::test]
async fn follows_files_renamed_out_of_a_directory_without_treating_the_directory_as_renamed() {
    let repository = TempRepo::init().await;
    repository.write("lib/a.txt", "the first file of the library\n");
    repository.write("lib/b.txt", "the second file of the library\n");
    repository.write("other/c.txt", "outside the library\n");
    let created = commit_all(&repository, "create").await;
    repository.write("other/c.txt", "outside the library, edited\n");
    let unrelated = commit_all(&repository, "unrelated").await;
    repository.git(&["mv", "other/c.txt", "lib/c.txt"]).await;
    let moved_in = commit_all(&repository, "move in").await;
    repository.git(&["rm", "--quiet", "lib/b.txt"]).await;
    let removed = commit_all(&repository, "remove").await;

    let directory = read_file_history(&*repository.runner, scoped(&repository, &removed, "lib", DIRECTORY))
        .await
        .unwrap();
    // The edit to `other/c.txt` belongs to the history, because that file later moved in.
    assert_eq!(ids(&directory), [&removed, &moved_in, &unrelated, &created]);
    assert_eq!(
        paths(&directory),
        ["lib/b.txt", "lib/c.txt", "other/c.txt", "lib/a.txt"]
    );
    let changes = |index: usize| -> Vec<(&str, Option<&str>)> {
        directory.revisions[index]
            .changes
            .as_ref()
            .unwrap()
            .iter()
            .map(|change| (change.path.as_str(), change.previous_path.as_deref()))
            .collect()
    };
    assert_eq!(changes(1), [("lib/c.txt", Some("other/c.txt"))]);
    assert_eq!(changes(2), [("other/c.txt", None)]);
    // The first commit lists what it added below the directory and the followed file, nothing else.
    assert_eq!(
        changes(3),
        [("lib/a.txt", None), ("lib/b.txt", None), ("other/c.txt", None)]
    );

    let not_a_directory = read_file_history(
        &*repository.runner,
        scoped(&repository, &removed, "lib/a.txt", DIRECTORY),
    )
    .await
    .unwrap_err();
    assert_eq!(path_failure(&not_a_directory), "Select a directory at this revision.");
    let missing = read_file_history(&*repository.runner, scoped(&repository, &removed, "absent", DIRECTORY))
        .await
        .unwrap_err();
    assert!(missing.is_git_command());
}

#[tokio::test]
async fn returns_an_empty_history_for_a_path_no_commit_touched() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    let history = history(&repository, &head, "never/was here.txt").await;
    assert!(history.revisions.is_empty());
    assert!(!history.truncated);
    assert_eq!(history.path, "never/was here.txt");
    sample("repositoryFileHistorySchema", &history);
}

#[tokio::test]
async fn limits_a_line_history_to_text_files_and_existing_lines() {
    let repository = TempRepo::init().await;
    repository.write("text.txt", "one\ntwo\nthree");
    repository.write("ends.txt", "one\ntwo\n");
    repository.write("empty.txt", "");
    repository.write("binary.dat", [b'a', 0, b'b', b'\n']);
    repository.write("dir/inner.txt", "inner\n");
    let head = commit_all(&repository, "files").await;
    let run = |path: &'static str, start: u32, end: u32| {
        let input = scoped(&repository, &head, path, lines(start, end));
        let runner = &*repository.runner;
        async move { read_file_history(runner, input).await }
    };

    // A last line without a line ending counts; a final line ending does not start another line.
    assert_eq!(ids(&run("text.txt", 3, 3).await.unwrap()), [&head]);
    assert_eq!(
        path_failure(&run("text.txt", 3, 4).await.unwrap_err()),
        "The selected lines are outside this revision."
    );
    assert_eq!(ids(&run("ends.txt", 1, 2).await.unwrap()), [&head]);
    assert_eq!(
        path_failure(&run("ends.txt", 3, 3).await.unwrap_err()),
        "The selected lines are outside this revision."
    );
    assert_eq!(
        path_failure(&run("empty.txt", 1, 1).await.unwrap_err()),
        "The selected lines are outside this revision."
    );
    assert_eq!(
        path_failure(&run("binary.dat", 1, 1).await.unwrap_err()),
        "Select lines in a text file."
    );
    assert_eq!(
        path_failure(&run("dir", 1, 1).await.unwrap_err()),
        "The selected path is not a file."
    );
    assert!(run("absent.txt", 1, 1).await.unwrap_err().is_git_command());
    // A scope the contract refuses never reaches Git as a line range.
    let reversed = run("text.txt", 3, 1).await.unwrap_err();
    assert!(!reversed.is_expected() && reversed.downcast_ref::<FileHistoryPathError>().is_none());
    assert!(reversed.to_string().contains("history scope"));
}

#[tokio::test]
async fn rejects_paths_the_contract_does_not_allow_before_running_git() {
    let runner = Scripted::new(exit_failure);
    for path in [
        "",
        "/absolute.txt",
        "trailing/",
        "double//slash.txt",
        "./here.txt",
        "a/../b.txt",
        "..",
        "nul\0byte.txt",
        &"x".repeat(32_769),
    ] {
        let error = read_file_history(&runner, scripted_input(path)).await.unwrap_err();
        assert_eq!(path_failure(&error), "The historical file path is not valid.");
        let error = read_blame(&runner, scripted_input(path)).await.unwrap_err();
        assert_eq!(path_failure(&error), "The historical file path is not valid.");
        let error = read_historical_file(&runner, scripted_input(path)).await.unwrap_err();
        assert_eq!(path_failure(&error), "The historical file path is not valid.");
    }
    assert!(runner.commands().is_empty());
    // The limit counts code points, as the contract does.
    assert!(is_revision_path(&"𝄞".repeat(32_768)));
    assert!(!is_revision_path(&"𝄞".repeat(32_769)));
    assert!(is_revision_path("") && !is_historical_file_path(""));
    assert!(is_historical_file_path(".git/config") && is_historical_file_path("a/.../b"));
    assert_eq!(
        FileHistoryPathError::default().to_string(),
        "The selected historical file path is not available."
    );
}

#[tokio::test]
async fn issues_bounded_read_only_commands_for_each_kind_of_history() {
    let commit = object_id(0xabc);
    let log = format!("{}\0\nM\0src/a b.txt\0", log_header(&commit, "", "subject"));
    let reply = move |args: &[String]| {
        if has(args, "-e") {
            output("")
        } else if has(args, "-t") {
            output(if args.last().is_some_and(|object| object.ends_with(":src")) {
                "tree\n"
            } else {
                "blob\n"
            })
        } else if has(args, "-s") {
            output("12\n")
        } else if has(args, "blob") {
            output("one\ntwo\nthree\n")
        } else if has(args, "--format=%H") {
            output(format!("{}\n", object_id(0xabc)))
        } else if has(args, "--name-status") {
            output(log.clone())
        } else {
            exit_failure(args)
        }
    };
    let format = "--format=%H%x00%P%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b%x00";

    let runner = Scripted::new(reply.clone());
    let history = read_file_history(&runner, scripted_input("src/a b.txt")).await.unwrap();
    assert_eq!(history.revisions.len(), 1);
    assert_eq!(
        runner.commands(),
        [
            git_args!["cat-file", "-e", format!("{commit}^{{commit}}")],
            git_args![
                "-c",
                "core.quotepath=false",
                "log",
                "--follow",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--max-count=2001",
                "--date=raw",
                format,
                "--name-status",
                "-z",
                &commit,
                "--",
                "src/a b.txt"
            ]
        ]
    );
    for (args, options) in runner.calls.lock().unwrap().iter() {
        assert_eq!(options.timeout_ms, Some(20_000));
        assert_eq!(
            options.max_output_bytes,
            Some(if has(args, "-e") { 1_024 } else { 16 * 1024 * 1024 })
        );
        assert!(options.stdin.is_none() && options.index_file.is_none() && options.env.is_empty());
    }

    let runner = Scripted::new(reply.clone());
    let mut input = scripted_input("src");
    input.scope = Some(DIRECTORY);
    read_file_history(&runner, input).await.unwrap();
    assert_eq!(
        runner.commands()[1..],
        [
            git_args!["cat-file", "-t", format!("{commit}:src")],
            git_args![
                "-c",
                "core.quotepath=false",
                "log",
                "--full-history",
                "--topo-order",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--max-count=2001",
                "--date=raw",
                format,
                "--name-status",
                "-z",
                &commit,
                "--"
            ]
        ]
    );
    assert_eq!(
        runner.calls.lock().unwrap()[1].1.max_output_bytes,
        Some(16 * 1024 * 1024)
    );

    let runner = Scripted::new(reply);
    let mut input = scripted_input("src/a b.txt");
    input.scope = Some(lines(2, 3));
    read_file_history(&runner, input).await.unwrap();
    let object = format!("{commit}:src/a b.txt");
    assert_eq!(
        runner.commands()[..6],
        [
            git_args!["cat-file", "-e", format!("{commit}^{{commit}}")],
            git_args!["cat-file", "-e", format!("{commit}^{{commit}}")],
            git_args!["cat-file", "-t", &object],
            git_args!["cat-file", "-s", &object],
            git_args!["cat-file", "blob", &object],
            git_args![
                "log",
                "--no-ext-diff",
                "--no-textconv",
                "--no-patch",
                "--format=%H",
                "--max-count=2001",
                "-L2,3:src/a b.txt",
                &commit
            ]
        ]
    );
    let limits: Vec<Option<usize>> = runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, options)| options.max_output_bytes)
        .collect();
    assert_eq!(
        limits[..6],
        [
            Some(1_024),
            Some(1_024),
            Some(1_024),
            Some(1_024),
            Some(8 * 1024 * 1024),
            Some(16 * 1024 * 1024)
        ]
    );
}

#[tokio::test]
async fn keeps_only_the_commits_a_line_history_names_and_refuses_anything_else_in_its_output() {
    let kept = object_id(1);
    let dropped = object_id(2);
    let log = format!(
        "{}\0\nM\0f.txt\0{}\0\nM\0f.txt\0",
        log_header(&kept, &dropped, "kept"),
        log_header(&dropped, "", "dropped")
    );
    let scripted = |line_output: String| {
        let log = log.clone();
        Scripted::new(move |args| {
            if has(args, "-e") {
                output("")
            } else if has(args, "-t") {
                output("blob\n")
            } else if has(args, "-s") {
                output("4\n")
            } else if has(args, "blob") {
                output("a\nb\n")
            } else if has(args, "--format=%H") {
                output(line_output.clone())
            } else {
                output(log.clone())
            }
        })
    };
    let mut input = scripted_input("f.txt");
    input.scope = Some(lines(1, 2));

    let history = read_file_history(&scripted(format!("\n{kept}\n\n{kept}\n")), input.clone())
        .await
        .unwrap();
    assert_eq!(ids(&history), [&kept]);
    let empty = read_file_history(&scripted(String::new()), input.clone())
        .await
        .unwrap();
    assert!(empty.revisions.is_empty());
    for invalid in [
        format!("{kept}\r\n{dropped}\n"),
        String::from("HEAD\n"),
        format!("{kept} extra\n"),
    ] {
        let error = read_file_history(&scripted(invalid), input.clone()).await.unwrap_err();
        assert_eq!(error.to_string(), "Invalid line-history output.");
        assert!(!error.is_expected());
    }
}

#[tokio::test]
async fn truncates_a_history_at_two_thousand_revisions() {
    let repository = TempRepo::init().await;
    let head = import_history(&repository, "counted.txt", (0..2_001).map(|index| format!("{index}\n"))).await;
    let full = history(&repository, &head, "counted.txt").await;
    assert_eq!(full.revisions.len(), 2_000);
    assert!(full.truncated);
    assert_eq!(full.revisions[0].commit.id, head);
    assert_eq!(full.revisions[0].commit.subject, "change 2001");
    assert_eq!(full.revisions[1_999].commit.subject, "change 2");
    sample("repositoryFileHistorySchema", &full);

    // Exactly the limit is complete.
    let parent = repository.git(&["rev-parse", &format!("{head}~1")]).await;
    let exact = history(&repository, &parent, "counted.txt").await;
    assert_eq!(exact.revisions.len(), 2_000);
    assert!(!exact.truncated);
    assert_eq!(exact.revisions[1_999].commit.subject, "change 1");

    // A line history is cut at the same number: every commit rewrote the only line.
    let selected = read_file_history(
        &*repository.runner,
        scoped(&repository, &head, "counted.txt", lines(1, 1)),
    )
    .await
    .unwrap();
    assert_eq!(selected.revisions.len(), 2_000);
    assert!(selected.truncated);
    assert_eq!(selected.revisions[0].commit.id, head);
}

#[tokio::test]
async fn reports_truncation_when_git_lists_more_commits_than_are_kept() {
    // 2,001 commits of which only the last touches the directory: one revision, yet truncated,
    // because older commits were never looked at.
    let mut log = String::new();
    for index in 0..2_000 {
        log.push_str(&log_header(&object_id(index + 10), "", "elsewhere"));
        log.push_str("\0\nM\0other/file.txt\0");
    }
    log.push_str(&log_header(&object_id(5), "", "inside"));
    log.push_str("\0\nA\0dir/file.txt\0");
    let runner = Scripted::new(move |args| {
        if has(args, "-e") {
            output("")
        } else if has(args, "-t") {
            output("tree\n")
        } else {
            output(log.clone())
        }
    });
    let mut input = scripted_input("dir");
    input.scope = Some(DIRECTORY);
    let history = read_file_history(&runner, input).await.unwrap();
    assert_eq!(ids(&history), [&object_id(5)]);
    assert!(history.truncated);
}

#[tokio::test]
async fn refuses_a_history_the_contract_cannot_carry() {
    let scripted = |log: String| {
        Scripted::new(move |args| {
            if has(args, "-e") {
                output("")
            } else if has(args, "-t") {
                output("tree\n")
            } else {
                output(log.clone())
            }
        })
    };
    let commit = object_id(7);
    let read = |log: String| async move { read_file_history(&scripted(log), scripted_input("f.txt")).await };

    // A path Git could not have in a tree, and a directory revision with more changes than fit.
    let unsafe_path = format!("{}\0\nM\0../f.txt\0", log_header(&commit, "", "s"));
    assert!(read(unsafe_path).await.unwrap_err().to_string().contains("change path"));
    let mut many = log_header(&commit, "", "s");
    many.push('\0');
    for index in 0..10_001 {
        many.push_str(&format!("{}A\0dir/{index}.txt\0", if index == 0 { "\n" } else { "" }));
    }
    let runner = scripted(many);
    let mut input = scripted_input("dir");
    input.scope = Some(DIRECTORY);
    let error = read_file_history(&runner, input).await.unwrap_err();
    assert!(error.to_string().contains("revision change count"), "{error}");

    let mut input = scripted_input("f.txt");
    input.repository_id = String::from("repo-short");
    let error = read_file_history(&scripted(String::new()), input).await.unwrap_err();
    assert!(error.to_string().contains("repository id"), "{error}");
}

/// Stores a commit object with exactly these bytes, however malformed.
async fn raw_commit(repository: &TempRepo, content: String) -> String {
    repository
        .runner
        .run(
            &git_args!["hash-object", "-t", "commit", "-w", "--stdin", "--literally"],
            RunOptions::new(&repository.path).stdin(content),
        )
        .await
        .unwrap()
        .line()
}

/// Every way to read `unusual`, which changed `dir/f.txt` below the commit `head`: the history of
/// the file, of its second line and of its directory, and blame.
async fn read_every_way(repository: &TempRepo, head: &str, unusual: &str) -> Vec<RepositoryHistoryCommit> {
    let mut commits = Vec::new();
    for scope in [RepositoryHistoryScope::File {}, lines(2, 2), DIRECTORY] {
        let path = if scope == DIRECTORY { "dir" } else { "dir/f.txt" };
        let history = read_file_history(&*repository.runner, scoped(repository, head, path, scope))
            .await
            .unwrap();
        sample("repositoryFileHistorySchema", &history);
        let expected = if scope == lines(2, 2) { 1 } else { 3 };
        assert_eq!(history.revisions.len(), expected, "{scope:?}");
        commits.extend(history.revisions.into_iter().map(|revision| revision.commit));
    }
    let blame = blame(repository, head, "dir/f.txt").await;
    sample("repositoryBlameSchema", &blame);
    assert_eq!(contents(&blame), ["one", "two", "three"]);
    assert_eq!(blame.lines[1].commit_id, unusual);
    commits.extend(blame.commits);
    commits.retain(|commit| commit.id == unusual);
    assert_eq!(commits.len(), 4);
    commits
}

/// A file that grew by one line in each of three commits, the second one an object with the given
/// headers and message. Returns the second and the third commit.
async fn unusual_in_the_middle(repository: &TempRepo, rest: &str) -> (String, String) {
    repository.write("dir/f.txt", "one\n");
    let first = commit_all_at(repository, "first", 1_700_000_000).await;
    repository.write("dir/f.txt", "one\ntwo\n");
    repository.git(&["add", "-A", "--"]).await;
    let tree = repository.git(&["write-tree"]).await;
    let unusual = raw_commit(repository, format!("tree {tree}\nparent {first}\n{rest}")).await;
    repository.git(&["update-ref", "refs/heads/main", &unusual]).await;
    repository.write("dir/f.txt", "one\ntwo\nthree\n");
    let head = commit_all_at(repository, "third", 1_700_000_200).await;
    (unusual, head)
}

#[tokio::test]
async fn reads_commits_with_unusual_dates() {
    const EPOCH: &str = "1970-01-01T00:00:00Z";
    for (author, date) in [
        // Before the epoch in local time, where Git's own ISO format ends the whole command.
        ("author A <a@x> 0 -1200", "1969-12-31T12:00:00-12:00"),
        // No date Git can interpret.
        ("author A <a@x>", EPOCH),
        ("author A <a@x> -5 +0000", EPOCH),
        ("author A <a@x> 99999999999999999999 +0000", EPOCH),
        // A year above 9999.
        ("author A <a@x> 300000000000 +0000", EPOCH),
        // An offset that is no time of day.
        ("author A <a@x> 1700000000 +051800", "2023-11-14T22:13:20Z"),
    ] {
        let repository = TempRepo::init().await;
        let committer = author.replace("author A <a@x>", "committer C <c@x>");
        for committer in ["committer C <c@x> 1700000100 +0100", &committer] {
            let rest = format!("{author}\n{committer}\n\nunusual\n");
            let (unusual, head) = unusual_in_the_middle(&repository, &rest).await;
            for commit in read_every_way(&repository, &head, &unusual).await {
                assert_eq!(commit.author.date, date, "{author}");
                assert_eq!((commit.author.name.as_str(), commit.subject.as_str()), ("A", "unusual"));
                let usual = committer.ends_with("+0100");
                let expected = if usual { "2023-11-14T23:15:00+01:00" } else { date };
                assert_eq!(commit.committer.date, expected, "{committer}");
            }
            repository.git(&["update-ref", "-d", "refs/heads/main"]).await;
        }
    }
}

#[tokio::test]
async fn cuts_commit_text_to_the_contract() {
    let repository = TempRepo::init().await;
    // The cut counts UTF-16 units and never splits a character.
    let name = format!("n{}", "\u{1d11e}".repeat(2_048));
    let rest = format!(
        "author {name} <{0}> 1700000100 +0000\ncommitter {0} <c@x> 1700000100 +0000\n\n{1}\n\n{2}",
        "e".repeat(4_097),
        "s".repeat(16_385),
        "b".repeat(262_145),
    );
    let (unusual, head) = unusual_in_the_middle(&repository, &rest).await;
    for commit in read_every_way(&repository, &head, &unusual).await {
        assert_eq!(commit.author.name, format!("n{}", "\u{1d11e}".repeat(2_047)));
        assert_eq!(commit.author.email, "e".repeat(4_096));
        assert_eq!(commit.committer.name, "e".repeat(4_096));
        assert_eq!(commit.subject, "s".repeat(16_384));
        assert_eq!(commit.body, "b".repeat(262_144));
    }

    // Text exactly at the bounds stays whole.
    let repository = TempRepo::init().await;
    let (name, subject, body) = ("\u{1d11e}".repeat(2_048), "s".repeat(16_384), "b".repeat(262_144));
    let rest = format!("author {name} <a@x> 1 +0000\ncommitter C <c@x> 1 +0000\n\n{subject}\n\n{body}");
    let (unusual, head) = unusual_in_the_middle(&repository, &rest).await;
    for commit in read_every_way(&repository, &head, &unusual).await {
        assert_eq!(
            (&commit.author.name, &commit.subject, &commit.body),
            (&name, &subject, &body)
        );
    }
}

#[tokio::test]
async fn keeps_the_first_128_parents_of_a_commit() {
    let repository = TempRepo::init().await;
    repository.write("f.txt", "one\n");
    let first = commit_all_at(&repository, "first", 1_700_000_000).await;
    let tree = repository.git(&["write-tree"]).await;
    let people = "author A <a@x> 1700000100 +0000\ncommitter C <c@x> 1700000100 +0000";
    let mut parents = vec![first.clone()];
    for index in 1..129 {
        let content = format!("tree {tree}\nparent {first}\n{people}\n\nside {index}\n");
        parents.push(raw_commit(&repository, content).await);
    }
    repository.write("f.txt", "one\nmerged\n");
    repository.git(&["add", "-A", "--"]).await;
    let tree = repository.git(&["write-tree"]).await;
    let list: String = parents.iter().map(|parent| format!("parent {parent}\n")).collect();
    let merge = raw_commit(&repository, format!("tree {tree}\n{list}{people}\n\nmerge\n")).await;
    let blame = blame(&repository, &merge, "f.txt").await;
    sample("repositoryBlameSchema", &blame);
    assert_eq!(blame.lines[1].commit_id, merge);
    let commit = blame.commits.iter().find(|commit| commit.id == merge).unwrap();
    assert_eq!(commit.parents, parents[..128]);

    // Git leaves merges out of a file's history, so there the log is scripted.
    let output = format!("{}\0\nM\0f.txt\0", log_header(&merge, &parents.join(" "), "merge"));
    let records = parse_file_history_log(&output).unwrap();
    assert_eq!(records[0].commit.parents, parents[..128]);
    assert_eq!(records[0].changes.len(), 1);
}

#[tokio::test]
async fn shows_ordinary_dates_exactly_as_git_does() {
    let repository = TempRepo::init().await;
    let offsets = [
        "+0000", "+0100", "-0800", "+0530", "-0330", "+0545", "-0030", "+1400", "-1200", "+2359",
    ];
    let seconds = [
        86_400_u64,
        951_782_400,
        1_709_251_199,
        1_700_000_000,
        4_102_444_800,
        253_402_214_400,
    ];
    // Git for Windows prints no date after the year 3000.
    let seconds = &seconds[..if cfg!(windows) { 5 } else { 6 }];
    let mut expected = Vec::new();
    let mut parent = String::new();
    let mut head = String::new();
    for (index, (offset, seconds)) in offsets
        .iter()
        .flat_map(|offset| seconds.iter().map(move |seconds| (offset, seconds)))
        .enumerate()
    {
        let content: String = (0..=index).map(|line| format!("{line}\n")).collect();
        repository.write("f.txt", &content);
        repository.git(&["add", "-A", "--"]).await;
        let tree = repository.git(&["write-tree"]).await;
        let other = offsets[(index + 3) % offsets.len()];
        let content = format!(
            "tree {tree}\n{parent}author A <a@x> {seconds} {offset}\ncommitter C <c@x> {seconds} {other}\n\nx\n"
        );
        head = raw_commit(&repository, content).await;
        parent = format!("parent {head}\n");
        expected.push(head.clone());
    }
    expected.reverse();
    let printed = repository.git(&["log", "--format=%aI %cI", &head]).await;
    // Git before 2.45 prints `+00:00` where newer versions print `Z`.
    let printed = printed.replace("+00:00", "Z");
    let history = history(&repository, &head, "f.txt").await;
    assert_eq!(ids(&history), expected);
    let dates = |commit: &RepositoryHistoryCommit| format!("{} {}", commit.author.date, commit.committer.date);
    let shown: Vec<String> = history
        .revisions
        .iter()
        .map(|revision| dates(&revision.commit))
        .collect();
    assert_eq!(shown, printed.lines().collect::<Vec<_>>());
    let blame = blame(&repository, &head, "f.txt").await;
    assert_eq!(blame.commits.len(), expected.len());
    for commit in &blame.commits {
        let revision = history
            .revisions
            .iter()
            .find(|revision| revision.commit.id == commit.id);
        assert_eq!(*commit, revision.unwrap().commit);
    }
}

// ---------------------------------------------------------------------------------------------
// Blame.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn attributes_moved_and_copied_lines_to_where_they_came_from() {
    let repository = TempRepo::init().await;
    let block_one = "the quick brown fox jumps over the lazy dog one\nsphinx of black quartz judge my vow number two\npack my box with five dozen liquor jugs three\n";
    let block_two = "how vexingly quick daft zebras jump over four\nthe five boxing wizards jump quickly today five\njackdaws love my big sphinx of quartz stone six\n";
    repository.write("source.txt", format!("{block_one}{block_two}"));
    let created = commit_all(&repository, "create source").await;
    repository.write("source.txt", format!("{block_two}{block_one}"));
    let moved = commit_all(&repository, "move a block").await;
    repository.write("copy.txt", format!("{block_two}an entirely new closing line\n"));
    let copied = commit_all(&repository, "copy a block").await;

    // Both blocks still belong to the commit that wrote them, at their original positions.
    let source = blame(&repository, &moved, "source.txt").await;
    assert_eq!(
        origins(&source),
        [
            (created.as_str(), "source.txt", 4),
            (created.as_str(), "source.txt", 5),
            (created.as_str(), "source.txt", 6),
            (created.as_str(), "source.txt", 1),
            (created.as_str(), "source.txt", 2),
            (created.as_str(), "source.txt", 3)
        ]
    );
    assert_eq!(
        source
            .commits
            .iter()
            .map(|commit| commit.id.as_str())
            .collect::<Vec<_>>(),
        [&created]
    );

    // Lines copied from another file, in the commit that created this one, keep their origin.
    let copy = blame(&repository, &copied, "copy.txt").await;
    assert_eq!(
        origins(&copy),
        [
            (created.as_str(), "source.txt", 4),
            (created.as_str(), "source.txt", 5),
            (created.as_str(), "source.txt", 6),
            (copied.as_str(), "copy.txt", 4)
        ]
    );
    assert_eq!(
        copy.lines.iter().map(|line| line.line).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    sample("repositoryBlameSchema", &copy);
}

#[tokio::test]
async fn attributes_root_commit_lines_and_never_reads_uncommitted_changes() {
    let repository = TempRepo::init().await;
    let root = repository.commit_file("story.txt", "first\nsecond\n", "root").await;
    let next = repository
        .commit_file("story.txt", "first\nsecond\nthird\n", "next")
        .await;
    // Uncommitted edits, staged and not, are no part of a revision.
    repository.write("story.txt", "FIRST\nsecond\nthird\nfourth\n");
    repository.git(&["add", "--", "story.txt"]).await;
    repository.write("story.txt", "FIRST\nsecond\nthird\nfourth\nfifth\n");

    let at_root = blame(&repository, &root, "story.txt").await;
    assert_eq!(
        origins(&at_root),
        [(root.as_str(), "story.txt", 1), (root.as_str(), "story.txt", 2)]
    );
    assert!(at_root.commits[0].parents.is_empty());

    let at_next = blame(&repository, &next, "story.txt").await;
    assert_eq!(contents(&at_next), ["first", "second", "third"]);
    assert_eq!(
        origins(&at_next),
        [
            (root.as_str(), "story.txt", 1),
            (root.as_str(), "story.txt", 2),
            (next.as_str(), "story.txt", 3)
        ]
    );
    assert!(at_next.lines.iter().all(|line| line.commit_id != "0".repeat(40)));
    assert_eq!(at_next.byte_length, Some(19));
    assert_eq!(repository.read("story.txt"), "FIRST\nsecond\nthird\nfourth\nfifth\n");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "MM story.txt");
}

#[tokio::test]
async fn attributes_boundary_lines_of_a_shallow_history() {
    let repository = TempRepo::init().await;
    let first = repository.commit_file("story.txt", "first\n", "one").await;
    let second = repository.commit_file("story.txt", "first\nsecond\n", "two").await;
    let third = repository
        .commit_file("story.txt", "first\nsecond\nthird\n", "three")
        .await;
    assert_eq!(blame(&repository, &third, "story.txt").await.lines[0].commit_id, first);
    // The history now ends at the second commit, as in a clone of depth two.
    std::fs::write(repository.git_dir().join("shallow"), format!("{second}\n")).unwrap();

    let blame = blame(&repository, &third, "story.txt").await;
    // The first line predates the boundary and is charged to it.
    assert_eq!(
        origins(&blame),
        [
            (second.as_str(), "story.txt", 1),
            (second.as_str(), "story.txt", 2),
            (third.as_str(), "story.txt", 3)
        ]
    );
    assert_eq!(
        blame
            .commits
            .iter()
            .map(|commit| commit.id.as_str())
            .collect::<Vec<_>>(),
        [&second, &third]
    );
    assert_eq!(ids(&history(&repository, &third, "story.txt").await), [&third, &second]);
}

#[tokio::test]
async fn strips_line_endings_from_crlf_content_and_counts_exact_bytes() {
    let repository = TempRepo::init().await;
    let content = "x\r\ny\r\n\r\ninner\rcarriage\r\nlast-no-newline";
    let head = repository.commit_file("crlf.txt", content, "crlf").await;

    let blame = blame(&repository, &head, "crlf.txt").await;
    assert_eq!(contents(&blame), ["x", "y", "", "inner\rcarriage", "last-no-newline"]);
    assert_eq!(
        blame.lines.iter().map(|line| line.line).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(blame.byte_length, Some(content.len() as u64));
    assert_eq!(blame.state, RepositoryBlameState::Text);

    let bytes = read_historical_file(&*repository.runner, request(&repository, &head, "crlf.txt"))
        .await
        .unwrap();
    assert_eq!(bytes, content.as_bytes());
    let last = read_file_history(&*repository.runner, scoped(&repository, &head, "crlf.txt", lines(5, 5)))
        .await
        .unwrap();
    assert_eq!(ids(&last), [&head]);
    let beyond = read_file_history(&*repository.runner, scoped(&repository, &head, "crlf.txt", lines(5, 6)))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&beyond), "The selected lines are outside this revision.");
}

#[tokio::test]
async fn reports_an_empty_file_as_text_without_lines_or_commits() {
    let repository = TempRepo::init().await;
    let head = repository.commit_file("empty.txt", "", "empty").await;
    let recording = Recording::new(&repository);

    let blame = read_blame(&recording, request(&repository, &head, "empty.txt"))
        .await
        .unwrap();
    assert_eq!(
        blame,
        RepositoryBlame {
            repository_id: repository_id(),
            commit_id: head.clone(),
            path: String::from("empty.txt"),
            state: RepositoryBlameState::Text,
            byte_length: Some(0),
            commits: Vec::new(),
            lines: Vec::new(),
            truncated: false,
            message: None,
        }
    );
    // No commit needs describing, so no log is read.
    assert!(recording.commands().iter().all(|args| !has(args, "log")));
    sample("repositoryBlameSchema", &blame);

    let history = history(&repository, &head, "empty.txt").await;
    assert_eq!(statuses(&history), [RepositoryCommitChangeStatus::Added]);
    assert!(
        read_historical_file(&*repository.runner, request(&repository, &head, "empty.txt"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn reports_a_file_with_a_nul_byte_as_binary_and_other_encodings_as_replaced_text() {
    let repository = TempRepo::init().await;
    repository.write("image.bin", [0x89, b'P', b'N', b'G', b'\n', 0, 1, 2, b'\n']);
    repository.write("latin1.txt", b"caf\xe9\nna\xefve \xff\xfe\n");
    let head = commit_all(&repository, "binary and latin-1").await;

    let binary = blame(&repository, &head, "image.bin").await;
    assert_eq!(binary.state, RepositoryBlameState::Binary);
    assert_eq!(binary.byte_length, Some(9));
    assert_eq!(
        binary.message.as_deref(),
        Some("Binary files do not have inline blame.")
    );
    assert!(binary.lines.is_empty() && binary.commits.is_empty() && !binary.truncated);
    sample("repositoryBlameSchema", &binary);
    // Its history and its bytes are still available.
    assert_eq!(ids(&history(&repository, &head, "image.bin").await), [&head]);
    assert_eq!(
        read_historical_file(&*repository.runner, request(&repository, &head, "image.bin"))
            .await
            .unwrap(),
        [0x89, b'P', b'N', b'G', b'\n', 0, 1, 2, b'\n']
    );

    let latin1 = blame(&repository, &head, "latin1.txt").await;
    assert_eq!(latin1.state, RepositoryBlameState::Text);
    assert_eq!(contents(&latin1), ["caf\u{fffd}", "na\u{fffd}ve \u{fffd}\u{fffd}"]);
    assert_eq!(latin1.byte_length, Some(14));
}

#[tokio::test]
async fn refuses_to_blame_or_save_what_is_not_a_file() {
    let repository = TempRepo::init().await;
    repository.write("dir/file.txt", "content\n");
    let head = commit_all(&repository, "tree").await;

    let error = read_blame(&*repository.runner, request(&repository, &head, "dir"))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&error), "The selected revision path is not a file.");
    let error = read_historical_file(&*repository.runner, request(&repository, &head, "dir"))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&error), "The selected path is not a file.");
    for path in ["absent.txt", "dir/file.txt/below"] {
        assert!(read_blame(&*repository.runner, request(&repository, &head, path))
            .await
            .unwrap_err()
            .is_git_command());
        assert!(
            read_historical_file(&*repository.runner, request(&repository, &head, path))
                .await
                .unwrap_err()
                .is_git_command()
        );
    }
}

#[tokio::test]
async fn reads_paths_with_spaces_dashes_and_non_ascii_names() {
    let repository = TempRepo::init().await;
    let path = "docs dir/-naïve résumé 日本語 𝄞.txt";
    repository.write(path, "première\n");
    let first = commit_all(&repository, "Ajouté: résumé 日本語").await;
    repository.write(path, "première\ndeuxième ligne\n");
    let second = commit_all(&repository, "second").await;

    let history = history(&repository, &second, path).await;
    assert_eq!(ids(&history), [&second, &first]);
    assert_eq!(paths(&history), [path, path]);
    assert_eq!(history.revisions[1].commit.subject, "Ajouté: résumé 日本語");
    let blame = blame(&repository, &second, path).await;
    assert_eq!(contents(&blame), ["première", "deuxième ligne"]);
    assert_eq!(origins(&blame), [(first.as_str(), path, 1), (second.as_str(), path, 2)]);
    assert_eq!(blame.byte_length, Some(26));
    assert_eq!(
        read_historical_file(&*repository.runner, request(&repository, &first, path))
            .await
            .unwrap(),
        "première\n".as_bytes()
    );
    let selected = read_file_history(&*repository.runner, scoped(&repository, &second, path, lines(2, 2)))
        .await
        .unwrap();
    assert_eq!(ids(&selected), [&second]);
    let directory = read_file_history(&*repository.runner, scoped(&repository, &second, "docs dir", DIRECTORY))
        .await
        .unwrap();
    assert_eq!(paths(&directory), [path, path]);
    sample("repositoryFileHistorySchema", &directory);
    sample("repositoryBlameSchema", &blame);
}

#[tokio::test]
async fn replaces_bytes_that_are_not_utf8_in_paths_names_and_messages() {
    let repository = TempRepo::init().await;
    // Objects are imported as bytes: `git commit` would rewrite Latin-1 names and messages as
    // UTF-8, and not every file system stores such a file name. "café" and "Jörg" are Latin-1.
    let message = b"R\xe9sum\xe9 renamed\n\nBody with \xff bytes\n";
    let mut stream: Vec<u8> = Vec::new();
    stream.extend_from_slice(b"commit refs/heads/main\nmark :1\n");
    stream.extend_from_slice(b"author J\xf6rg <joerg@example.test> 1700000000 +0100\n");
    stream.extend_from_slice(b"committer Committ\xe9r <committer@example.test> 1700000000 +0000\n");
    stream.extend_from_slice(b"data 6\nfirst\n");
    stream.extend_from_slice(b"M 100644 inline dir/caf\xe9.txt\ndata 8\none\ntwo\n\n");
    // A name with a control character is written quoted, with the Latin-1 byte as an octal escape.
    stream.extend_from_slice(b"M 100644 inline \"dir/tab\\tcaf\\351.txt\"\ndata 7\ntabbed\n\n");
    stream.extend_from_slice(b"commit refs/heads/main\nmark :2\n");
    stream.extend_from_slice(b"committer Importer <importer@example.test> 1700000100 +0000\n");
    stream.extend_from_slice(format!("data {}\n", message.len()).as_bytes());
    stream.extend_from_slice(message);
    stream.extend_from_slice(b"from :1\n");
    stream.extend_from_slice(b"R dir/caf\xe9.txt dir/caf\xc3\xa9.txt\n");
    stream.extend_from_slice(b"R \"dir/tab\\tcaf\\351.txt\" dir/tab.txt\n\n");
    stream.extend_from_slice(b"commit refs/heads/main\nmark :3\n");
    stream.extend_from_slice(b"committer Importer <importer@example.test> 1700000200 +0000\n");
    stream.extend_from_slice(b"data 5\nedit\nfrom :2\n");
    stream.extend_from_slice(b"M 100644 inline dir/caf\xc3\xa9.txt\ndata 14\none\ntwo\nthree\n\n");
    repository
        .runner
        .run(
            // Git for Windows refuses a tab in a name, but another system can have made the commit.
            &git_args!["-c", "core.protectNTFS=false", "fast-import", "--quiet"],
            RunOptions::new(&repository.path).stdin(stream),
        )
        .await
        .unwrap();
    let first = repository.git(&["rev-parse", "main~2"]).await;
    let renamed = repository.git(&["rev-parse", "main~1"]).await;
    let edited = repository.head().await;

    let replaced = "dir/caf\u{fffd}.txt";
    let followed = history(&repository, &edited, "dir/café.txt").await;
    assert_eq!(ids(&followed), [&edited, &renamed, &first]);
    assert_eq!(paths(&followed), ["dir/café.txt", "dir/café.txt", replaced]);
    assert_eq!(followed.revisions[1].previous_path.as_deref(), Some(replaced));
    assert_eq!(followed.revisions[1].status, RepositoryCommitChangeStatus::Renamed);
    assert_eq!(followed.revisions[1].commit.subject, "R\u{fffd}sum\u{fffd} renamed");
    assert_eq!(followed.revisions[1].commit.body, "Body with \u{fffd} bytes\n");
    let imported = &followed.revisions[2].commit;
    assert_eq!(imported.author.name, "J\u{fffd}rg");
    assert_eq!(imported.author.email, "joerg@example.test");
    assert_eq!(imported.author.date, "2023-11-14T23:13:20+01:00");
    assert_eq!(imported.committer.name, "Committ\u{fffd}r");
    assert!(imported.committer.date.starts_with("2023-11-14T22:13:20"));
    sample("repositoryFileHistorySchema", &followed);

    let directory = read_file_history(&*repository.runner, scoped(&repository, &edited, "dir", DIRECTORY))
        .await
        .unwrap();
    assert_eq!(paths(&directory), ["dir/café.txt", "dir/café.txt", replaced]);
    let renames: Vec<(&str, Option<&str>)> = directory.revisions[1]
        .changes
        .as_ref()
        .unwrap()
        .iter()
        .map(|change| (change.path.as_str(), change.previous_path.as_deref()))
        .collect();
    assert_eq!(
        renames,
        [
            ("dir/café.txt", Some(replaced)),
            ("dir/tab.txt", Some("dir/tab\tcaf\u{fffd}.txt"))
        ]
    );
    sample("repositoryFileHistorySchema", &directory);

    let blame = blame(&repository, &edited, "dir/café.txt").await;
    assert_eq!(
        origins(&blame),
        [
            (first.as_str(), replaced, 1),
            (first.as_str(), replaced, 2),
            (edited.as_str(), "dir/café.txt", 3)
        ]
    );
    assert_eq!(blame.commits[0].author.name, "J\u{fffd}rg");
    sample("repositoryBlameSchema", &blame);
    // Blame quotes the name with the control character and leaves the Latin-1 byte as it is.
    let quoted = self::blame(&repository, &edited, "dir/tab.txt").await;
    assert_eq!(origins(&quoted), [(first.as_str(), "dir/tab\tcaf\u{fffd}.txt", 1)]);

    // The replaced name is not the file's name, so at the first revision it names nothing.
    let unreachable = read_blame(&*repository.runner, request(&repository, &first, replaced))
        .await
        .unwrap_err();
    assert!(unreachable.is_git_command());
    assert!(history(&repository, &first, replaced).await.revisions.is_empty());
}

#[tokio::test]
async fn reports_a_file_over_four_mebibytes_as_too_large_without_running_blame() {
    let repository = TempRepo::init().await;
    let limit = 4 * 1024 * 1024;
    repository.write("large.txt", "a".repeat(limit + 1));
    // Sixteen lines of the longest content the contract carries are exactly the limit.
    let longest = format!("{}\n", "b".repeat(262_143));
    repository.write("fits.txt", longest.repeat(16));
    let head = commit_all(&repository, "large").await;
    let recording = Recording::new(&repository);

    let blame = read_blame(&recording, request(&repository, &head, "large.txt"))
        .await
        .unwrap();
    assert_eq!(blame.state, RepositoryBlameState::TooLarge);
    assert_eq!(blame.byte_length, Some(limit as u64 + 1));
    assert_eq!(
        blame.message.as_deref(),
        Some("This file is too large for inline blame.")
    );
    assert!(blame.lines.is_empty() && blame.commits.is_empty() && !blame.truncated);
    assert!(recording.commands().iter().all(|args| !has(args, "blame")));
    sample("repositoryBlameSchema", &blame);

    // Exactly the limit is still attributed.
    let fits = read_blame(&*repository.runner, request(&repository, &head, "fits.txt"))
        .await
        .unwrap();
    assert_eq!(fits.state, RepositoryBlameState::Text);
    assert_eq!(fits.lines.len(), 16);
    assert!(fits.lines.iter().all(|line| line.content.len() == 262_143));
    assert_eq!(fits.byte_length, Some(limit as u64));
}

#[tokio::test]
async fn reports_more_than_two_thousand_attributing_commits_as_too_large() {
    let repository = TempRepo::init().await;
    let mut content = String::new();
    let head = import_history(
        &repository,
        "grown.txt",
        (0..2_001).map(|index| {
            content.push_str(&format!("{index}\n"));
            content.clone()
        }),
    )
    .await;

    let blame = blame(&repository, &head, "grown.txt").await;
    assert_eq!(blame.state, RepositoryBlameState::TooLarge);
    assert!(blame.truncated);
    assert_eq!(
        blame.message.as_deref(),
        Some("This file has too many attribution groups for inline blame.")
    );
    assert!(blame.lines.is_empty() && blame.commits.is_empty());
    sample("repositoryBlameSchema", &blame);

    // Exactly two thousand commits are all described, in the order their lines appear.
    let parent = repository.git(&["rev-parse", &format!("{head}~1")]).await;
    let exact = self::blame(&repository, &parent, "grown.txt").await;
    assert_eq!(exact.state, RepositoryBlameState::Text);
    assert_eq!(exact.lines.len(), 2_000);
    assert_eq!(exact.commits.len(), 2_000);
    assert!(!exact.truncated);
    assert_eq!(exact.commits[0].subject, "change 1");
    assert_eq!(exact.commits[1_999].subject, "change 2000");
    assert_eq!(exact.commits[1_999].id, parent);
    assert_eq!(exact.lines[1_999].commit_id, parent);
}

#[tokio::test]
async fn keeps_the_first_hundred_thousand_lines_of_a_blame() {
    let commit = object_id(0xabc);
    let blame_output = |count: usize| {
        let mut text = String::with_capacity(count * 64);
        for line in 1..=count {
            text.push_str(&format!("{commit} {line} {line}\nfilename big.txt\n\tx\n"));
        }
        text
    };

    let runner = scripted_blame(10, blame_output(100_001), vec![commit.clone()]);
    let blame = read_blame(&runner, scripted_input("big.txt")).await.unwrap();
    assert_eq!(blame.state, RepositoryBlameState::Text);
    assert_eq!(blame.lines.len(), 100_000);
    assert!(blame.truncated);
    assert_eq!(blame.lines[99_999].line, 100_000);
    assert_eq!(blame.commits.len(), 1);
    assert_eq!(blame.message, None);

    let runner = scripted_blame(10, blame_output(100_000), vec![commit.clone()]);
    let blame = read_blame(&runner, scripted_input("big.txt")).await.unwrap();
    assert_eq!(blame.lines.len(), 100_000);
    assert!(!blame.truncated);
}

#[tokio::test]
async fn counts_attributing_commits_over_every_line_and_validates_only_the_lines_kept() {
    // 2,001 commits and 2,001 lines: too large, and Git is not asked to describe any commit.
    let mut text = String::new();
    for line in 1..=2_001 {
        text.push_str(&format!("{} {line} {line}\nfilename f.txt\n\tx\n", object_id(line)));
    }
    let runner = scripted_blame(10, text, Vec::new());
    let blame = read_blame(&runner, scripted_input("f.txt")).await.unwrap();
    assert_eq!(blame.state, RepositoryBlameState::TooLarge);
    assert!(blame.truncated);
    assert!(runner.commands().iter().all(|args| !has(args, "log")));

    // An original line number the contract refuses fails the read when its line is kept.
    let commit = object_id(1);
    for original in ["0", "1000001", "99999999999999999999999999"] {
        let text = format!("{commit} {original} 1\nfilename f.txt\n\tx\n");
        let runner = scripted_blame(10, text, vec![commit.clone()]);
        let error = read_blame(&runner, scripted_input("f.txt")).await.unwrap_err();
        assert!(error.to_string().contains("blame original line"), "{error}");
        assert!(!error.is_expected());
    }
    // Beyond the hundred-thousandth line the same value is cut off unseen.
    let mut text = String::new();
    for line in 1..=100_000 {
        text.push_str(&format!("{commit} {line} {line}\nfilename f.txt\n\tx\n"));
    }
    text.push_str(&format!("{commit} 0 100001\nfilename f.txt\n\tx\n"));
    let runner = scripted_blame(10, text, vec![commit.clone()]);
    let blame = read_blame(&runner, scripted_input("f.txt")).await.unwrap();
    assert!(blame.truncated);

    // Content and original paths are held to the contract as well.
    let long = format!("{commit} 1 1\nfilename f.txt\n\t{}\n", "c".repeat(262_145));
    let error = read_blame(&scripted_blame(10, long, vec![commit.clone()]), scripted_input("f.txt"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("blame line content"), "{error}");
    let fits = format!("{commit} 1 1\nfilename f.txt\n\t{}\n", "c".repeat(262_144));
    assert!(
        read_blame(&scripted_blame(10, fits, vec![commit.clone()]), scripted_input("f.txt"))
            .await
            .is_ok()
    );
    let outside = format!("{commit} 1 1\nfilename ../f.txt\n\tx\n");
    let error = read_blame(
        &scripted_blame(10, outside, vec![commit.clone()]),
        scripted_input("f.txt"),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("blame original path"), "{error}");
}

#[tokio::test]
async fn blames_the_first_hundred_thousand_lines_of_a_longer_file() {
    let repository = TempRepo::init().await;
    let head = repository
        .commit_file("many.txt", "a line of text\n".repeat(250_000), "many lines")
        .await;
    let blame = blame(&repository, &head, "many.txt").await;
    assert_eq!(blame.lines.len(), 100_000);
    assert!(blame.truncated);
    assert_eq!(blame.lines[99_999].original_line, 100_000);
    let head = repository.commit_file("many.txt", "", "empty").await;
    let empty = self::blame(&repository, &head, "many.txt").await;
    assert!(empty.lines.is_empty() && !empty.truncated);
}

/// Git names the file of a commit once, and again only for a commit with lines from several files.
#[tokio::test]
async fn names_the_original_file_of_every_line() {
    let repository = TempRepo::init().await;
    let text = |name: &str| -> String {
        (0..12)
            .map(|line| format!("line {line} of the file {name}\n"))
            .collect()
    };
    repository.write("one.txt", text("one"));
    repository.write("two.txt", text("two"));
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "both"]).await;
    let head = repository
        .commit_file(
            "new.txt",
            format!("{}between\n{}{}", text("one"), text("two"), text("one")),
            "copied",
        )
        .await;
    let blame = blame(&repository, &head, "new.txt").await;
    let every = ["blame", "--line-porcelain", "-M", "-C", "-C", &head, "--", "new.txt"];
    assert_eq!(
        blame.lines,
        parse_blame_porcelain(&repository.git(&every).await).unwrap()
    );
    let from: HashSet<&str> = blame.lines.iter().map(|line| line.original_path.as_str()).collect();
    assert_eq!(from, HashSet::from(["new.txt", "one.txt", "two.txt"]));
}

#[tokio::test]
async fn refuses_blob_sizes_git_could_not_have_printed() {
    for (size, message) in [
        ("", "Git returned an invalid historical file size."),
        ("12 34", "Git returned an invalid historical file size."),
        ("-1", "Git returned an invalid historical file size."),
        ("+1", "Git returned an invalid historical file size."),
        ("1e3", "Git returned an invalid historical file size."),
        ("١٢", "Git returned an invalid historical file size."),
        ("1000000000001", "Git returned an unsupported historical file size."),
        (
            "99999999999999999999999999",
            "Git returned an unsupported historical file size.",
        ),
    ] {
        let error = parse_blob_size(size).unwrap_err();
        assert_eq!(error.to_string(), message);
        assert!(!error.is_expected());
    }
    assert_eq!(parse_blob_size("0").unwrap(), 0);
    assert_eq!(parse_blob_size("007").unwrap(), 7);
    assert_eq!(parse_blob_size("1000000000000").unwrap(), 1_000_000_000_000);

    // The size is read with surrounding white space removed, as Git prints a line.
    let runner = Scripted::new(|args| {
        if has(args, "-e") {
            output("")
        } else if has(args, "-t") {
            output(" blob\r\n")
        } else if has(args, "-s") {
            output("\u{feff}5000000000\n")
        } else {
            exit_failure(args)
        }
    });
    let blame = read_blame(&runner, scripted_input("huge.bin")).await.unwrap();
    assert_eq!(blame.state, RepositoryBlameState::TooLarge);
    assert_eq!(blame.byte_length, Some(5_000_000_000));
    let error = read_historical_file(&runner, scripted_input("huge.bin"))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&error), "Historical Save As supports files up to 8 MiB.");
}

#[tokio::test]
async fn reads_a_historical_file_of_exactly_eight_mebibytes_and_refuses_a_larger_one() {
    let repository = TempRepo::init().await;
    let limit = 8 * 1024 * 1024;
    let mut exact = vec![b'e'; limit];
    exact[0] = 0;
    exact[limit - 1] = 0xff;
    repository.write("exact.bin", &exact);
    repository.write("over.bin", vec![b'o'; limit + 1]);
    let head = commit_all(&repository, "large files").await;

    let read = read_historical_file(&*repository.runner, request(&repository, &head, "exact.bin"))
        .await
        .unwrap();
    assert!(read == exact);
    let error = read_historical_file(&*repository.runner, request(&repository, &head, "over.bin"))
        .await
        .unwrap_err();
    assert_eq!(path_failure(&error), "Historical Save As supports files up to 8 MiB.");
    // A line history reads the file through the same door, and names itself.
    let error = read_file_history(&*repository.runner, scoped(&repository, &head, "over.bin", lines(1, 1)))
        .await
        .unwrap_err();
    assert_eq!(
        path_failure(&error),
        "The history of selected lines is available for files up to 8 MiB. Open the history of the whole file."
    );
}

#[tokio::test]
async fn passes_on_failures_that_are_not_a_missing_revision() {
    let cancelled = Scripted::new(|_| Err(GitError::Cancelled.into()));
    let error = read_file_history(&cancelled, scripted_input("f.txt"))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let error = read_blame(&cancelled, scripted_input("f.txt")).await.unwrap_err();
    assert!(error.is_cancelled());
    let timed_out = Scripted::new(|args| {
        if has(args, "-e") {
            output("")
        } else {
            Err(GitError::Timeout.into())
        }
    });
    let error = read_historical_file(&timed_out, scripted_input("f.txt"))
        .await
        .unwrap_err();
    assert!(error.is_timeout());
    assert!(error.downcast_ref::<FileHistoryNotFoundError>().is_none());
}

// ---------------------------------------------------------------------------------------------
// Parsers.
// ---------------------------------------------------------------------------------------------

/// Forwards to the fixture's runner and records the commands.
struct Recording {
    inner: std::sync::Arc<crate::git::GitRunner>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Recording {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: std::sync::Arc::clone(&repository.runner),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn change(
    status: RepositoryCommitChangeStatus,
    path: &str,
    previous_path: Option<&str>,
    similarity: Option<u8>,
) -> RepositoryHistoricalChange {
    RepositoryHistoricalChange {
        status,
        path: path.to_owned(),
        previous_path: previous_path.map(str::to_owned),
        similarity,
    }
}

fn log_failure(output: &str) -> String {
    let error = parse_file_history_log(output).unwrap_err();
    assert!(!error.is_expected());
    error.to_string()
}

#[test]
fn parses_commits_with_their_changes_from_a_nul_separated_log() {
    use RepositoryCommitChangeStatus::{Added, Copied, Deleted, Modified, Renamed, TypeChanged, Unknown, Unmerged};
    let first = object_id(1);
    let second = object_id(2);
    let third = "c".repeat(64);
    let output = format!(
        "{}\0\nM\0a.txt\0R087\0old name.txt\0new name.txt\0C100\0a.txt\0copy.txt\0{}\0\0\n{}\0\nA\0b.txt\0D\0c.txt\0T\0d.txt\0U\0e.txt\0X\0f.txt\0?\0g.txt\0R\0h.txt\0i.txt\0",
        log_header(&first, &format!("{second} {third}"), "merge of two"),
        log_header(&second, "", "no changes listed"),
        log_header(&third, "", "sha-256"),
    );
    let records = parse_file_history_log(&output).unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[0].commit,
        RepositoryHistoryCommit {
            id: first.clone(),
            parents: vec![second.clone(), third.clone()],
            author: RepositoryHistoryPerson {
                name: String::from("Ada"),
                email: String::from("ada@example.test"),
                date: String::from("2026-01-02T03:04:05+01:00"),
            },
            committer: RepositoryHistoryPerson {
                name: String::from("Bob"),
                email: String::from("bob@example.test"),
                date: String::from("2026-01-02T03:04:06Z"),
            },
            subject: String::from("merge of two"),
            body: String::new(),
            decorations: Vec::new(),
        }
    );
    assert_eq!(
        records[0].changes,
        [
            change(Modified, "a.txt", None, None),
            change(Renamed, "new name.txt", Some("old name.txt"), Some(87)),
            change(Copied, "copy.txt", Some("a.txt"), Some(100)),
        ]
    );
    assert!(records[1].changes.is_empty());
    assert!(records[1].commit.parents.is_empty());
    assert_eq!(records[2].commit.id, third);
    assert_eq!(
        records[2].changes,
        [
            change(Added, "b.txt", None, None),
            change(Deleted, "c.txt", None, None),
            change(TypeChanged, "d.txt", None, None),
            change(Unmerged, "e.txt", None, None),
            change(Unknown, "f.txt", None, None),
            change(Unknown, "g.txt", None, None),
            change(Renamed, "i.txt", Some("h.txt"), None),
        ]
    );
}

#[test]
fn tolerates_the_separators_git_places_between_log_records() {
    let first = object_id(1);
    let second = object_id(2);
    assert!(parse_file_history_log("").unwrap().is_empty());
    assert!(parse_file_history_log("\0\n\0\r\n\0").unwrap().is_empty());

    // Line endings before a commit, before a status and repeated; a body that keeps its own.
    let output = format!(
        "\n\0\r\n{first}\0\0A\0a@x\01767323045 +0000\0C\0c@x\01767323045 +0000\0subject\0body line\n\nmore\n\0\0\r\n\n\nM\0x.txt\0\0\n{}\0\0",
        log_header(&second, &first, "next")
    );
    let records = parse_file_history_log(&output).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].commit.body, "body line\n\nmore\n");
    assert_eq!(
        records[0].changes,
        [change(RepositoryCommitChangeStatus::Modified, "x.txt", None, None)]
    );
    assert_eq!(records[1].commit.parents, std::slice::from_ref(&first));
    assert!(records[1].changes.is_empty());

    // A path keeps everything Git printed, including leading line endings and odd characters.
    let output = format!("{}\0\nM\0\nodd\tname \u{fffd}.txt\0", log_header(&first, "", "s"));
    assert_eq!(
        parse_file_history_log(&output).unwrap()[0].changes[0].path,
        "\nodd\tname \u{fffd}.txt"
    );
    // A similarity above one hundred is not a similarity.
    let output = format!("{}\0\nR101\0a\0b\0C999\0c\0d\0", log_header(&first, "", "s"));
    let changes = &parse_file_history_log(&output).unwrap()[0].changes;
    assert_eq!(changes[0].similarity, None);
    assert_eq!(changes[1].similarity, None);
    // A status-like field that is a whole object ID begins the next commit, even after a line ending.
    let output = format!("{}\0\n{}", log_header(&first, "", "s"), log_header(&second, "", "t"));
    assert_eq!(parse_file_history_log(&output).unwrap().len(), 2);
}

#[test]
fn refuses_log_output_that_is_not_the_requested_format() {
    let id = object_id(1);
    let header = log_header(&id, "", "s");
    assert_eq!(
        log_failure("not a commit\0"),
        "Git returned an invalid file-history commit."
    );
    assert_eq!(
        log_failure(&format!("{}\0", "A".repeat(40))),
        "Git returned an invalid file-history commit."
    );
    assert_eq!(
        log_failure(&format!("\n\n{id}\0")),
        "Git returned an invalid file-history commit."
    );
    // An object ID has to end where the field ends.
    assert_eq!(
        log_failure(&format!("\n{id}0\0")),
        "Git returned an invalid file-history commit."
    );
    assert_eq!(
        log_failure(&format!("{id}\0\0A\0a@x\0date")),
        "Git returned an incomplete file-history commit."
    );
    let nine_fields = format!("{id}\0\0A\0a@x\01767323045 +0000\0C\0c@x\01767323045 +0000\0subject");
    assert_eq!(
        log_failure(&nine_fields),
        "Git returned an incomplete file-history commit."
    );
    assert!(parse_file_history_log(&format!("{nine_fields}\0body")).is_ok());
    let doubled = format!("{id}  {id}");
    let trailing = format!("{id} ");
    for parents in ["HEAD", doubled.as_str(), trailing.as_str()] {
        let output = format!("{id}\0{parents}\0A\0a@x\01767323045 +0000\0C\0c@x\01767323045 +0000\0s\0\0");
        assert_eq!(
            log_failure(&output),
            "Git returned invalid file-history metadata.",
            "{parents:?}"
        );
    }
    for status in ["Z", "m", "MM", "R1000", "M100", "A ", "\n", " M", "R10x"] {
        assert_eq!(
            log_failure(&format!("{header}\0{status}\0path\0")),
            "Git returned an invalid file-history change.",
            "{status:?}"
        );
    }
    assert_eq!(
        log_failure(&format!("{header}\0\nM")),
        "Git returned an incomplete file-history path."
    );
    assert_eq!(
        log_failure(&format!("{header}\0\nM\0\0")),
        "Git returned an incomplete file-history path."
    );
    for tail in ["R100", "R100\0old", "R100\0\0new\0", "C50\0old\0\0"] {
        assert_eq!(
            log_failure(&format!("{header}\0\n{tail}")),
            "Git returned an incomplete file-history rename.",
            "{tail:?}"
        );
    }
}

#[test]
fn normalizes_only_what_git_itself_prefixes() {
    let id = object_id(3);
    let long = "d".repeat(64);
    assert_eq!(normalize_commit_id_field(&format!("\n{id}")), id);
    assert_eq!(normalize_commit_id_field(&format!("\r\n{long}")), long);
    assert_eq!(
        normalize_commit_id_field(&format!("\n{id} trailing")),
        format!("{id} trailing")
    );
    assert_eq!(normalize_commit_id_field(&format!("\n{id}é")), format!("{id}é"));
    // Unchanged: no object ID follows, the ID runs on, or more than one line ending leads.
    for unchanged in [
        format!("\n{id}a"),
        format!("\n{id}_"),
        format!("\n{id}Z"),
        format!("\n{long}0"),
        format!("\n\n{id}"),
        format!("\r{id}"),
        format!("\n{}", &id[..39]),
        format!(" \n{id}"),
        id.clone(),
        String::from("\n"),
    ] {
        assert_eq!(normalize_commit_id_field(&unchanged), unchanged);
    }
    // Sixty-four digits are an ID; anything between forty and sixty-four is not.
    assert_eq!(
        normalize_commit_id_field(&format!("\n{}", "e".repeat(50))),
        format!("\n{}", "e".repeat(50))
    );

    assert_eq!(normalize_status("\nM"), "M");
    assert_eq!(normalize_status("\r\n\n\r\nR100"), "R100");
    assert_eq!(normalize_status("?"), "?");
    for unchanged in ["\nZ", "\n", "", "\rM", "\nM\n", "\nR1000", " M"] {
        assert_eq!(normalize_status(unchanged), unchanged);
    }
    assert!(is_status("C7") && is_status("R") && is_status("C") && !is_status("R٣"));

    let fields = ["", "\n", "\r\n", "\n\n", "x"];
    assert_eq!(skip_empty_fields(&fields, 0), 3);
    assert_eq!(skip_empty_fields(&fields, 4), 4);
    assert_eq!(skip_empty_fields(&fields, 9), 9);
    assert_eq!(skip_empty_fields(&["", "\n"], 0), 2);
}

#[test]
fn chooses_the_change_that_belongs_to_the_followed_file() {
    use RepositoryCommitChangeStatus::{Added, Modified, Renamed};
    let changes = vec![
        change(Modified, "first.txt", None, None),
        change(Renamed, "renamed.txt", Some("wanted.txt"), Some(90)),
        change(Added, "wanted.txt", None, None),
    ];
    assert_eq!(
        choose_file_history_change(changes.clone(), "wanted.txt")
            .unwrap()
            .status,
        Added
    );
    assert_eq!(
        choose_file_history_change(changes[..2].to_vec(), "wanted.txt")
            .unwrap()
            .path,
        "renamed.txt"
    );
    assert_eq!(
        choose_file_history_change(changes, "elsewhere.txt").unwrap().path,
        "first.txt"
    );
    assert!(choose_file_history_change(Vec::new(), "wanted.txt").is_none());
}

fn blame_failure(output: &str) -> String {
    let error = parse_blame_porcelain(output).unwrap_err();
    assert!(!error.is_expected());
    error.to_string()
}

#[test]
fn parses_line_porcelain_blame_with_boundaries_groups_and_uncommitted_lines() {
    let first = object_id(0xa);
    let long = "b".repeat(64);
    let zero = "0".repeat(40);
    let output = format!(
        concat!(
            "{first} 3 1 2\n",
            "author Ada\n",
            "author-mail <ada@example.test>\n",
            "author-time 1798392821\n",
            "author-tz +0100\n",
            "committer Bob\n",
            "committer-mail <bob@example.test>\n",
            "committer-time 1798392821\n",
            "committer-tz +0100\n",
            "summary filename is a word in this summary\n",
            "boundary\n",
            "filename old name.txt\n",
            "\tfirst line\n",
            "{first} 4 2\n",
            "author Ada\n",
            "summary second of the group\n",
            "previous {long} elsewhere.txt\n",
            "filename old name.txt\n",
            "\t\tindented with a tab\r\n",
            "\n",
            "{long} 1 3 1\r\n",
            "filename sha256.txt\n",
            "\t\n",
            "{zero} 4 4 1\n",
            "author Not Committed Yet\n",
            "summary Version of new.txt from new.txt\n",
            "filename new.txt\n",
            "\tuncommitted \u{fffd} line"
        ),
        first = first,
        long = long,
        zero = zero
    );
    let line =
        |line: u32, commit_id: &str, content: &str, original_path: &str, original_line: u32| RepositoryBlameLine {
            line,
            commit_id: commit_id.to_owned(),
            content: content.to_owned(),
            original_path: original_path.to_owned(),
            original_line,
        };
    assert_eq!(
        parse_blame_porcelain(&output).unwrap(),
        [
            line(1, &first, "first line", "old name.txt", 3),
            line(2, &first, "\tindented with a tab", "old name.txt", 4),
            line(3, &long, "", "sha256.txt", 1),
            line(4, &zero, "uncommitted \u{fffd} line", "new.txt", 4),
        ]
    );
    assert!(parse_blame_porcelain("").unwrap().is_empty());
    assert!(parse_blame_porcelain("\n\r\n\n").unwrap().is_empty());
    // The last file name before the content wins, and a carriage return stays part of it.
    let output = format!("{first} 1 1\nfilename a.txt\nfilename b.txt\r\n\tx\n");
    assert_eq!(parse_blame_porcelain(&output).unwrap()[0].original_path, "b.txt\r");
    // Only one carriage return belongs to the line ending.
    let output = format!("{first} 1 1\nfilename a.txt\n\tx\r\r\n");
    assert_eq!(parse_blame_porcelain(&output).unwrap()[0].content, "x\r");
    // An original line number is kept as printed until the response is checked.
    let output = format!("{first} 0 1\nfilename a.txt\n\tx\n{first} 4294967296 2\nfilename a.txt\n\ty\n");
    let parsed = parse_blame_porcelain(&output).unwrap();
    assert_eq!((parsed[0].original_line, parsed[1].original_line), (0, u32::MAX));
}

#[test]
fn refuses_blame_output_that_is_not_line_porcelain() {
    let id = object_id(0xa);
    for header in [
        "author Ada".to_owned(),
        format!("{} 1 1", id.to_uppercase()),
        format!("{} 1 1", &id[..39]),
        format!("{id}0 1 1"),
        format!("{id} 1"),
        format!("{id} 1 1 1 1"),
        format!("{id}  1 1"),
        format!("{id} 1 1 "),
        format!("{id} -1 1"),
        format!("{id} 1 +1"),
        format!("{id} 1 ١"),
        format!("^{id} 1 1"),
        format!(" {id} 1 1"),
        format!("{id} 1 1\r\r"),
        "\tcontent before any header".to_owned(),
    ] {
        assert_eq!(
            blame_failure(&format!("{header}\nfilename a.txt\n\tx\n")),
            "Git returned an invalid blame line header.",
            "{header:?}"
        );
    }
    for number in ["0", "1000001", "18446744073709551616", "000000000000000000000"] {
        assert_eq!(
            blame_failure(&format!("{id} 1 {number}\nfilename a.txt\n\tx\n")),
            "Git returned an invalid blame line number.",
            "{number}"
        );
    }
    assert_eq!(
        parse_blame_porcelain(&format!("{id} 1 0001000000\nfilename a\n\tx\n")).unwrap()[0].line,
        1_000_000
    );
    for body in [
        "",
        "filename a.txt\n",
        "\tcontent without a file name\n",
        "filename \n\tx\n",
        "filename \"\"\n\tx\n",
        "filename\ta.txt\n\tx\n",
        " filename a.txt\n\tx\n",
    ] {
        assert_eq!(
            blame_failure(&format!("{id} 1 1\n{body}")),
            "Git returned an incomplete blame line.",
            "{body:?}"
        );
    }
    // A header is only looked for where a line's metadata has ended.
    let swallowed = format!("{id} 1 1\n{id} 2 2\nfilename a.txt\n\tx\n");
    assert_eq!(parse_blame_porcelain(&swallowed).unwrap().len(), 1);
}

#[test]
fn decodes_quoted_blame_paths_as_git_writes_them() {
    let decode = |value: &str| decode_git_path(value).unwrap();
    assert_eq!(decode("plain name.txt"), "plain name.txt");
    assert_eq!(decode("unquoted \\303\\251 stays"), "unquoted \\303\\251 stays");
    assert_eq!(decode("\"notes 𝄞\\nwith\\ttabs.txt\""), "notes 𝄞\nwith\ttabs.txt");
    assert_eq!(decode("\"\\303\\251\""), "é");
    assert_eq!(decode("\"\\a\\b\\f\\v\\r\\q\\\\\\\"\""), "\u{7}\u{8}\u{c}\u{b}\rq\\\"");
    // Octal escapes take up to three digits and keep their low eight bits.
    assert_eq!(decode("\"\\777\\1x\\18\""), "\u{fffd}\u{1}x\u{1}8");
    assert_eq!(decode("\"\\0010\""), "\u{1}0");
    // Bytes that are not UTF-8 were replaced before decoding and do not join later escapes.
    assert_eq!(decode("\"\u{fffd}\\251\""), "\u{fffd}\u{fffd}");
    assert_eq!(decode("\"\\303(\""), "\u{fffd}(");
    // An escaped character is itself, also outside the Basic Multilingual Plane.
    assert_eq!(decode("\"a\\𝄞b\""), "a𝄞b");
    assert_eq!(decode("\"\\360\\235\\204\\236\""), "𝄞");
    // Without its closing quote the name is not whole.
    for cut in ["\"", "\"abc", "\"é𝄞", "\"\\𝄞"] {
        assert!(decode_git_path(cut).is_err(), "{cut}");
    }
    // A backslash with nothing after it cannot be decoded.
    let error = decode_git_path("\"abc\\\"").unwrap_err();
    assert!(!error.is_expected());
}

#[test]
fn replaces_invalid_utf8_as_the_node_backend_did() {
    let decode = |bytes: &[u8]| -> Vec<u32> { String::from_utf8_lossy(bytes).chars().map(u32::from).collect() };
    assert_eq!(decode(&[0xff]), [0xfffd]);
    assert_eq!(decode(&[0xc3]), [0xfffd]);
    assert_eq!(decode(&[0xc3, 0x28]), [0xfffd, 0x28]);
    assert_eq!(decode(&[0xe0, 0x80]), [0xfffd, 0xfffd]);
    assert_eq!(decode(&[0xe2, 0x82]), [0xfffd]);
    assert_eq!(decode(&[0xf0, 0x90, 0x80]), [0xfffd]);
    assert_eq!(decode(&[0xed, 0xa0, 0x80]), [0xfffd, 0xfffd, 0xfffd]);
    assert_eq!(decode(&[0xf4, 0x90, 0x80, 0x80]), [0xfffd, 0xfffd, 0xfffd, 0xfffd]);
    assert_eq!(decode(&[0xc0, 0xaf]), [0xfffd, 0xfffd]);
    assert_eq!(decode(&[0xe2, 0x82, 0x00]), [0xfffd, 0]);
    assert_eq!(decode(&[0xf0, 0x9f, 0x98]), [0xfffd]);
    assert_eq!(decode(&[0x80, 0x80]), [0xfffd, 0xfffd]);
    assert_eq!(
        decode(&[0xf8, 0x88, 0x80, 0x80, 0x80]),
        [0xfffd, 0xfffd, 0xfffd, 0xfffd, 0xfffd]
    );
    assert_eq!(decode(&[0xe9, 0x0a, 0xc3, 0xa9]), [0xfffd, 0x0a, 0xe9]);
    // A byte order mark is kept as a character.
    assert_eq!(decode(&[0xef, 0xbb, 0xbf, 0x41]), [0xfeff, 0x41]);
    assert_eq!(js_trim("\u{feff} \t\r\n x \u{a0}\u{2028}"), "x");
    assert_eq!(js_trim("\u{85}x\u{85}"), "\u{85}x\u{85}");
}

// ---------------------------------------------------------------------------------------------
// Requests and the contract.
// ---------------------------------------------------------------------------------------------

#[test]
fn validates_history_and_blame_requests_like_the_contract() {
    let id = repository_id();
    let commit_id = "b".repeat(40);
    let read_id = "00000000-0000-4000-8000-000000000001";
    let request = |value: serde_json::Value| serde_json::from_value::<RepositoryFileHistoryRequest>(value);
    let base = json!({ "id": id, "commitId": commit_id, "path": "source/code.txt" });
    let with = |extra: serde_json::Value| {
        let mut value = base.clone();
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value
    };

    let plain = request(base.clone()).unwrap();
    assert!(plain.validate().is_ok());
    assert_eq!(plain.scope, None);
    assert_eq!(plain.read_id, None);
    assert_eq!(sample("repositoryFileHistoryRequestSchema", &plain), base);
    let full = request(with(json!({
        "scope": { "kind": "lines", "start": 2, "end": 4 },
        "readId": read_id
    })))
    .unwrap();
    assert!(full.validate().is_ok());
    assert_eq!(full.scope, Some(lines(2, 4)));
    sample("repositoryFileHistoryRequestSchema", &full);
    for scope in [json!({ "kind": "file" }), json!({ "kind": "directory" })] {
        let parsed = request(with(json!({ "scope": scope }))).unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(serde_json::to_value(parsed.scope.unwrap()).unwrap(), scope);
        sample("repositoryHistoryScopeSchema", &parsed.scope.unwrap());
    }
    sample("repositoryHistoryScopeSchema", &lines(1, 100_000));

    // Shapes serde refuses.
    for invalid in [
        with(json!({ "extra": true })),
        with(json!({ "scope": { "kind": "lines", "start": 4 } })),
        with(json!({ "scope": { "kind": "lines", "start": 1, "end": 2, "extra": 1 } })),
        with(json!({ "scope": { "kind": "file", "start": 1 } })),
        with(json!({ "scope": { "kind": "directory", "extra": 1 } })),
        with(json!({ "scope": { "kind": "commit" } })),
        with(json!({ "scope": { "kind": "lines", "start": -1, "end": 2 } })),
        with(json!({ "scope": { "kind": "lines", "start": 1.5, "end": 2 } })),
        with(json!({ "scope": "file" })),
        // An optional value is left out, never null.
        with(json!({ "scope": null })),
        with(json!({ "readId": null })),
        json!({ "id": id, "commitId": commit_id }),
        json!({ "id": id, "commit_id": commit_id, "path": "x" }),
        with(json!({ "path": 7 })),
    ] {
        assert!(request(invalid.clone()).is_err(), "{invalid}");
    }
    // Bounds only validation refuses.
    for invalid in [
        with(json!({ "scope": { "kind": "lines", "start": 4, "end": 2 } })),
        with(json!({ "scope": { "kind": "lines", "start": 0, "end": 2 } })),
        with(json!({ "scope": { "kind": "lines", "start": 1, "end": 100_001 } })),
        with(json!({ "scope": { "kind": "lines", "start": 1_000_000, "end": 1_000_001 } })),
        with(json!({ "id": "repo" })),
        with(json!({ "id": format!("repo-{}", "A".repeat(64)) })),
        with(json!({ "commitId": "HEAD" })),
        with(json!({ "commitId": "b".repeat(41) })),
        with(json!({ "path": "" })),
        with(json!({ "path": "../outside" })),
        with(json!({ "path": "/absolute" })),
        with(json!({ "path": "a//b" })),
        with(json!({ "path": "a/" })),
        with(json!({ "path": "a\u{0}b" })),
        with(json!({ "readId": "not-a-uuid" })),
        with(json!({ "readId": "00000000-0000-0000-8000-000000000001" })),
        with(json!({ "readId": "00000000-0000-4000-c000-000000000001" })),
    ] {
        assert!(request(invalid.clone()).unwrap().validate().is_err(), "{invalid}");
    }
    for valid in [
        with(json!({ "scope": { "kind": "lines", "start": 1, "end": 100_000 } })),
        with(json!({ "scope": { "kind": "lines", "start": 1_000_000, "end": 1_000_000 } })),
        with(json!({ "commitId": "c".repeat(64) })),
        with(json!({ "readId": "FFFFFFFF-FFFF-8FFF-BFFF-FFFFFFFFFFFF" })),
        with(json!({ "readId": "00000000-0000-0000-0000-000000000000" })),
        with(json!({ "readId": "ffffffff-ffff-ffff-ffff-ffffffffffff" })),
    ] {
        assert!(request(valid.clone()).unwrap().validate().is_ok(), "{valid}");
    }

    let historical: RepositoryHistoricalFileRequest = serde_json::from_value(base.clone()).unwrap();
    assert!(historical.validate().is_ok());
    sample("repositoryHistoricalFileRequestSchema", &historical);
    assert!(
        serde_json::from_value::<RepositoryHistoricalFileRequest>(with(json!({ "destination": "/tmp/x" }))).is_err()
    );
    let outside: RepositoryHistoricalFileRequest =
        serde_json::from_value(with(json!({ "path": "../outside" }))).unwrap();
    assert!(outside.validate().is_err());

    let blame: RepositoryBlameRequest = serde_json::from_value(with(json!({ "readId": read_id }))).unwrap();
    assert!(blame.validate().is_ok());
    sample("repositoryBlameRequestSchema", &blame);
    assert!(serde_json::from_value::<RepositoryBlameRequest>(with(json!({ "scope": { "kind": "file" } }))).is_err());
    let invalid: RepositoryBlameRequest = serde_json::from_value(with(json!({ "readId": "x" }))).unwrap();
    assert!(invalid.validate().is_err());

    let open: RepositoryFileHistoryOpenRequest = serde_json::from_value(with(json!({
        "scope": { "kind": "directory" },
        "theme": "dark"
    })))
    .unwrap();
    assert!(open.validate().is_ok());
    assert_eq!(open.theme, InspectorTheme::Dark);
    sample("repositoryFileHistoryOpenRequestSchema", &open);
    assert!(serde_json::from_value::<RepositoryFileHistoryOpenRequest>(base.clone()).is_err());
    assert!(serde_json::from_value::<RepositoryFileHistoryOpenRequest>(with(json!({ "theme": "sepia" }))).is_err());
    let open: RepositoryFileHistoryOpenRequest = serde_json::from_value(with(json!({
        "scope": { "kind": "lines", "start": 9, "end": 3 },
        "theme": "system"
    })))
    .unwrap();
    assert!(open.validate().is_err());
    let open: RepositoryBlameOpenRequest = serde_json::from_value(with(json!({ "theme": "light" }))).unwrap();
    assert!(open.validate().is_ok());
    sample("repositoryBlameOpenRequestSchema", &open);
    let open: RepositoryBlameOpenRequest =
        serde_json::from_value(with(json!({ "theme": "light", "path": "a/../b" }))).unwrap();
    assert!(open.validate().is_err());
}

#[test]
fn serializes_inspector_contexts_as_the_contract_spells_them() {
    // No service of this module produces a context; the windows that hold one do.
    let history = RepositoryFileHistoryContext {
        repository_id: repository_id(),
        commit_id: "b".repeat(40),
        path: String::from("src/lib.rs"),
        theme: InspectorTheme::System,
        scope: None,
    };
    assert_eq!(
        sample("repositoryFileHistoryContextSchema", &history),
        json!({
            "repositoryId": repository_id(),
            "commitId": "b".repeat(40),
            "path": "src/lib.rs",
            "theme": "system"
        })
    );
    for (scope, theme) in [
        (lines(3, 9), InspectorTheme::Light),
        (DIRECTORY, InspectorTheme::Dark),
        (RepositoryHistoryScope::File {}, InspectorTheme::System),
    ] {
        sample(
            "repositoryFileHistoryContextSchema",
            &RepositoryFileHistoryContext {
                scope: Some(scope),
                theme,
                ..history.clone()
            },
        );
    }
    let blame = RepositoryBlameContext {
        repository_id: repository_id(),
        commit_id: "c".repeat(64),
        path: String::from("docs/read me.md"),
        theme: InspectorTheme::Dark,
    };
    assert_eq!(sample("repositoryBlameContextSchema", &blame)["theme"], json!("dark"));
    // A value the contract calls nullable is null, never left out; an optional one is the reverse.
    let listed = json!({ "path": "a.txt", "previousPath": null, "status": "modified", "similarity": null });
    assert_eq!(
        serde_json::from_value::<RepositoryHistoricalChange>(listed).unwrap(),
        change(RepositoryCommitChangeStatus::Modified, "a.txt", None, None)
    );
    assert!(
        serde_json::from_value::<RepositoryHistoricalChange>(json!({ "path": "a.txt", "status": "modified" })).is_err()
    );
    let mut context = serde_json::to_value(&history).unwrap();
    context["scope"] = json!(null);
    assert!(serde_json::from_value::<RepositoryFileHistoryContext>(context).is_err());
    assert_eq!(
        serde_json::to_value(RepositoryBlameState::TooLarge).unwrap(),
        json!("too-large")
    );
    assert_eq!(
        serde_json::to_value(RepositoryCommitChangeStatus::TypeChanged).unwrap(),
        json!("type-changed")
    );
    let decoration = RepositoryHistoryDecoration {
        name: String::from("main"),
        full_name: String::from("refs/heads/main"),
        kind: RepositoryHistoryReferenceKind::Branch,
        target: "b".repeat(40),
        is_head: true,
    };
    sample("repositoryHistoryDecorationSchema", &decoration);
    for status in [
        RepositoryCommitChangeStatus::Added,
        RepositoryCommitChangeStatus::Copied,
        RepositoryCommitChangeStatus::Deleted,
        RepositoryCommitChangeStatus::Modified,
        RepositoryCommitChangeStatus::Renamed,
        RepositoryCommitChangeStatus::TypeChanged,
        RepositoryCommitChangeStatus::Unmerged,
        RepositoryCommitChangeStatus::Unknown,
    ] {
        sample("repositoryCommitChangeStatusSchema", &status);
    }
    for kind in [
        RepositoryHistoryReferenceKind::Head,
        RepositoryHistoryReferenceKind::Branch,
        RepositoryHistoryReferenceKind::Remote,
        RepositoryHistoryReferenceKind::Tag,
        RepositoryHistoryReferenceKind::Stash,
        RepositoryHistoryReferenceKind::Other,
    ] {
        sample("repositoryHistoryReferenceKindSchema", &kind);
    }
}
