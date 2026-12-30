use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::error::{GitCommandError, GitError, OutputStream};
use crate::git::{CommandResult, GitVersion};
use crate::ipc::validate::Invalid;
use crate::repositories::image_diff::fixtures::{gif_fixture, png_fixture, svg_fixture, tga_fixture};
use crate::repositories::image_diff::ImageMime;
use crate::repositories::raw_changes::RepositoryCommitChangeStatus;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

fn repository_id() -> String {
    format!("repo-{}", "d".repeat(64))
}

fn revision(repository: &TempRepo, commit_id: &str) -> ReadRevisionInput {
    ReadRevisionInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        commit_id: commit_id.to_owned(),
    }
}

fn tree_input(repository: &TempRepo, commit_id: &str, path: &str, offset: Option<u32>) -> ReadRevisionTreeInput {
    ReadRevisionTreeInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
        offset,
    }
}

fn blob_input(repository: &TempRepo, commit_id: &str, path: &str) -> ReadRevisionBlobInput {
    ReadRevisionBlobInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
    }
}

async fn changes(repository: &TempRepo, commit_id: &str) -> RepositoryCommitChanges {
    let changes = read_commit_changes(&*repository.runner, revision(repository, commit_id))
        .await
        .unwrap();
    sample("repositoryCommitChangesSchema", &changes);
    changes
}

async fn tree(repository: &TempRepo, commit_id: &str, path: &str, offset: Option<u32>) -> RepositoryRevisionTree {
    let tree = read_revision_tree(&*repository.runner, tree_input(repository, commit_id, path, offset))
        .await
        .unwrap();
    sample("repositoryRevisionTreeSchema", &tree);
    for entry in tree.entries.iter().take(8) {
        sample("repositoryRevisionTreeEntrySchema", entry);
    }
    tree
}

async fn blob(repository: &TempRepo, commit_id: &str, path: &str) -> RepositoryRevisionBlob {
    let blob = read_revision_blob(&*repository.runner, blob_input(repository, commit_id, path))
        .await
        .unwrap();
    sample("repositoryRevisionBlobSchema", &blob);
    blob
}

async fn commit_all(repository: &TempRepo, subject: &str) -> String {
    repository.git(&["add", "-A", "--"]).await;
    repository.git(&["commit", "--quiet", "-m", subject]).await;
    repository.head().await
}

/// The NUL-separated records of a Git listing, without the empty one at the end.
async fn listed(repository: &TempRepo, args: &[&str]) -> Vec<String> {
    let result = repository.try_git(args).await.unwrap();
    result
        .text()
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(str::to_owned)
        .collect()
}

fn paths(entries: &[RepositoryRevisionTreeEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.path.as_str()).collect()
}

fn named<'a>(entries: &'a [RepositoryRevisionTreeEntry], name: &str) -> &'a RepositoryRevisionTreeEntry {
    entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("no entry named {name:?}"))
}

fn changed<'a>(changes: &'a RepositoryCommitChanges, path: &str) -> &'a RepositoryCommitChange {
    changes
        .changes
        .iter()
        .find(|change| change.path == path)
        .unwrap_or_else(|| panic!("no change for {path:?}"))
}

/// Retain spaces, Unicode and leading dashes while using a legal native filename.
fn fixture_name(value: &str) -> String {
    if cfg!(windows) {
        value
            .chars()
            .map(|character| if character < ' ' { ' ' } else { character })
            .collect()
    } else {
        value.to_owned()
    }
}

fn path_error(error: &Error) -> Option<&str> {
    error.downcast_ref::<RevisionPathError>().map(|error| error.0.as_str())
}

fn succeeded(stdout: impl Into<Vec<u8>>) -> Result<CommandResult> {
    Ok(CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: 0,
    })
}

fn failed(exit_code: i32) -> Error {
    GitError::Command(Box::new(GitCommandError {
        args: Vec::new(),
        exit_code: Some(exit_code),
        signal: None,
        stdout: Vec::new(),
        stderr: String::from("fatal: scripted"),
    }))
    .into()
}

/// Answers the commands it is asked to run one after the other and records them. A command beyond
/// the last answer fails the test.
struct Sequence {
    answers: Mutex<VecDeque<Result<CommandResult>>>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Sequence {
    fn new(answers: Vec<Result<CommandResult>>) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// A runner whose commands all succeed, with these standard outputs.
    fn of(outputs: &[&[u8]]) -> Self {
        Self::new(outputs.iter().map(|output| succeeded(*output)).collect())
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
impl GitRun for Sequence {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options));
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected command {args:?}"))
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

fn detached_revision(commit_id: &str) -> ReadRevisionInput {
    ReadRevisionInput {
        repository_id: repository_id(),
        cwd: "/unused".into(),
        commit_id: commit_id.to_owned(),
    }
}

fn detached_tree(path: &str, offset: Option<u32>) -> ReadRevisionTreeInput {
    ReadRevisionTreeInput {
        repository_id: repository_id(),
        cwd: "/unused".into(),
        commit_id: "c".repeat(40),
        path: path.to_owned(),
        offset,
    }
}

fn detached_blob(path: &str) -> ReadRevisionBlobInput {
    ReadRevisionBlobInput {
        repository_id: repository_id(),
        cwd: "/unused".into(),
        commit_id: "c".repeat(40),
        path: path.to_owned(),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn assert_bounds(options: &RunOptions, max_output_bytes: usize) {
    assert_eq!(options.cwd, std::path::PathBuf::from("/unused"));
    assert_eq!(options.timeout_ms, Some(15_000));
    assert_eq!(options.max_output_bytes, Some(max_output_bytes));
    assert!(options.cancel.is_none());
    assert!(options.stdin.is_none());
}

// ---------------------------------------------------------------------------------------------
// tests/unit/revision-service.test.ts
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn pages_large_immutable_directories_without_losing_files_and_validates_the_cursor() {
    let repository = TempRepo::init().await;
    let content = "<script>globalThis.p03Executed = true</script>\n";
    let files: Vec<String> = (0..5_101).map(|index| format!("file-{index:05}.txt")).collect();
    let mut source = format!(
        "blob\nmark :1\ndata {}\n{content}\ncommit refs/heads/main\ncommitter Tree <tree@test.invalid> 1700000000 +0000\ndata 5\nlarge\n",
        content.len()
    );
    for path in &files {
        source.push_str(&format!("M 100644 :1 {path}\n"));
    }
    source.push('\n');
    repository
        .runner
        .run(
            &strings(&["fast-import", "--quiet"]),
            RunOptions::new(&repository.path).stdin(source),
        )
        .await
        .unwrap();
    let commit_id = repository.git(&["rev-parse", "main"]).await;

    let first = tree(&repository, &commit_id, "", None).await;
    let second = tree(&repository, &commit_id, "", first.next_offset).await;
    assert_eq!(first.entries.len(), 5_000);
    assert!(first.truncated);
    assert_eq!(first.next_offset, Some(5_000));
    assert!(!second.truncated);
    assert_eq!(second.next_offset, None);
    let expected = listed(&repository, &["ls-tree", "--name-only", "-z", &commit_id]).await;
    let all: Vec<&str> = paths(&first.entries)
        .into_iter()
        .chain(paths(&second.entries))
        .collect();
    assert_eq!(all, expected);
    assert_eq!(
        blob(&repository, &commit_id, files.last().unwrap()).await.content,
        content
    );

    // An offset that is negative or not whole is not a request at all.
    for offset in [json!(-1), json!(0.5), json!(null), json!("0")] {
        let request = json!({ "id": repository_id(), "commitId": commit_id, "path": "", "offset": offset });
        assert!(
            serde_json::from_value::<RepositoryRevisionTreeRequest>(request).is_err(),
            "{offset}"
        );
    }
    let beyond = RepositoryRevisionTreeRequest {
        id: repository_id(),
        commit_id: commit_id.clone(),
        path: String::new(),
        offset: Some(1_000_001),
    };
    assert_eq!(beyond.validate(), Err(Invalid("revision tree offset")));
    let error = read_revision_tree(
        &*repository.runner,
        tree_input(&repository, &commit_id, "", Some(1_000_001)),
    )
    .await
    .unwrap_err();
    assert_eq!(path_error(&error), Some("The revision tree offset is not valid."));
    // The largest offset is accepted and lies beyond this directory.
    let last = tree(&repository, &commit_id, "", Some(1_000_000)).await;
    assert_eq!((last.entries.len(), last.truncated, last.next_offset), (0, false, None));
}

#[tokio::test]
async fn reads_changed_paths_directory_entries_and_bounded_text_blobs_from_committed_revisions() {
    let repository = TempRepo::init().await;
    let odd = fixture_name("odd\nname.txt");
    repository.write("root.txt", "root\n");
    repository.write("src/file.txt", "first\n");
    let first_commit = commit_all(&repository, "first").await;

    repository.git(&["mv", "--", "root.txt", "renamed.txt"]).await;
    repository.write("src/file.txt", "second\n");
    repository.write(&odd, "unusual path\n");
    let second_commit = commit_all(&repository, "second").await;

    let second = changes(&repository, &second_commit).await;
    assert_eq!(second.repository_id, repository_id());
    assert_eq!(second.commit_id, second_commit);
    assert!(!second.truncated);
    let renamed = changed(&second, "renamed.txt");
    assert_eq!(renamed.status, RepositoryCommitChangeStatus::Renamed);
    assert_eq!(renamed.previous_path.as_deref(), Some("root.txt"));
    assert_eq!(renamed.similarity, Some(100));
    assert_eq!(
        changed(&second, "src/file.txt").status,
        RepositoryCommitChangeStatus::Modified
    );
    assert_eq!(changed(&second, &odd).status, RepositoryCommitChangeStatus::Added);
    let mut expected_changed_paths = listed(
        &repository,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-M",
            "-C",
            "-z",
            &second_commit,
            "--",
        ],
    )
    .await;
    expected_changed_paths.sort();
    let mut changed_paths: Vec<&str> = second.changes.iter().map(|change| change.path.as_str()).collect();
    changed_paths.sort_unstable();
    assert_eq!(changed_paths, expected_changed_paths);

    let root_tree = tree(&repository, &second_commit, "", None).await;
    let expected_root_paths = listed(
        &repository,
        &["ls-tree", "-z", "--full-tree", "--name-only", &second_commit, "--"],
    )
    .await;
    assert_eq!(paths(&root_tree.entries), expected_root_paths);
    let renamed = named(&root_tree.entries, "renamed.txt");
    assert_eq!(
        (renamed.path.as_str(), renamed.kind, renamed.size),
        ("renamed.txt", RepositoryRevisionTreeEntryType::Blob, Some(5))
    );
    assert_eq!(renamed.mode, "100644");
    assert_eq!(
        renamed.object_id,
        repository.git(&["rev-parse", "HEAD:renamed.txt"]).await
    );
    let source = named(&root_tree.entries, "src");
    assert_eq!(
        (source.path.as_str(), source.kind, source.size),
        ("src", RepositoryRevisionTreeEntryType::Tree, None)
    );
    assert_eq!(source.mode, "040000");
    assert_eq!(
        named(&root_tree.entries, &odd).kind,
        RepositoryRevisionTreeEntryType::Blob
    );

    let source_tree = tree(&repository, &second_commit, "src", None).await;
    assert_eq!(source_tree.path, "src");
    assert_eq!(source_tree.entries.len(), 1);
    let file = &source_tree.entries[0];
    assert_eq!(
        (file.name.as_str(), file.path.as_str(), file.kind, file.size),
        (
            "file.txt",
            "src/file.txt",
            RepositoryRevisionTreeEntryType::Blob,
            Some(7)
        )
    );
    let earlier = tree(&repository, &first_commit, "src", None).await;
    assert_eq!(earlier.path, "src");
    assert_eq!(paths(&earlier.entries), ["src/file.txt"]);
    assert_eq!(earlier.entries[0].size, Some(6));

    let text = blob(&repository, &second_commit, "src/file.txt").await;
    assert_eq!(
        text,
        RepositoryRevisionBlob {
            repository_id: repository_id(),
            commit_id: second_commit.clone(),
            path: "src/file.txt".to_owned(),
            state: RepositoryRevisionBlobState::Text,
            content: "second\n".to_owned(),
            byte_length: 7,
            image: None,
        }
    );
    assert_eq!(blob(&repository, &second_commit, &odd).await.content, "unusual path\n");

    repository.write("binary.bin", [0_u8, 1, 2, 3]);
    let binary_commit = commit_all(&repository, "binary").await;
    let binary = blob(&repository, &binary_commit, "binary.bin").await;
    assert_eq!(
        (binary.state, binary.content.as_str(), binary.byte_length, binary.image),
        (RepositoryRevisionBlobState::Binary, "", 4, None)
    );

    repository.write("large.txt", vec![97_u8; 1_048_577]);
    let large_commit = commit_all(&repository, "large").await;
    let large = blob(&repository, &large_commit, "large.txt").await;
    assert_eq!(
        (large.state, large.content.as_str(), large.byte_length, large.image),
        (RepositoryRevisionBlobState::TooLarge, "", 1_048_577, None)
    );
    // Exactly the limit is still shown.
    repository.write("large.txt", vec![97_u8; 1_048_576]);
    let limit_commit = commit_all(&repository, "limit").await;
    let limit = blob(&repository, &limit_commit, "large.txt").await;
    assert_eq!(
        (limit.state, limit.content.len(), limit.byte_length),
        (RepositoryRevisionBlobState::Text, 1_048_576, 1_048_576)
    );
}

#[tokio::test]
async fn rejects_a_revision_path_that_is_not_a_committed_directory_or_blob() {
    let repository = TempRepo::init().await;
    repository.write("file.txt", "content\n");
    repository.write("folder/inner.txt", "inner\n");
    let commit_id = commit_all(&repository, "file").await;
    let runner = &*repository.runner;

    let failed_tree = |path: &'static str| {
        let input = tree_input(&repository, &commit_id, path, None);
        async move { read_revision_tree(runner, input).await.unwrap_err() }
    };
    for path in [
        "../",
        "/folder",
        "folder/",
        "folder//inner.txt",
        "./folder",
        "folder/..",
        "a\0b",
    ] {
        let error = failed_tree(path).await;
        assert_eq!(path_error(&error), Some("The revision path is not valid."), "{path:?}");
    }
    assert_eq!(
        path_error(&failed_tree("file.txt").await),
        Some("The selected revision path is not a folder.")
    );
    assert_eq!(
        path_error(&failed_tree("missing").await),
        Some("The selected revision path is not available.")
    );
    assert_eq!(
        path_error(&failed_tree("file.txt/below").await),
        Some("The selected revision path is not available.")
    );

    let failed_blob = |path: &'static str| {
        let input = blob_input(&repository, &commit_id, path);
        async move { read_revision_blob(runner, input).await.unwrap_err() }
    };
    for path in ["", "../file.txt", "/file.txt", "file.txt/", "./file.txt"] {
        let error = failed_blob(path).await;
        assert_eq!(path_error(&error), Some("The revision path is not valid."), "{path:?}");
    }
    assert_eq!(
        path_error(&failed_blob("folder").await),
        Some("The selected revision path is not a file.")
    );
    // A path the commit does not have: a missing file, a file in a folder that has no such file,
    // a missing parent folder, and a file used as a folder.
    for path in [
        "missing.txt",
        "folder/missing.txt",
        "missing/file.txt",
        "missing/deeper/file.txt",
        "file.txt/x",
        "folder/inner.txt/x",
        // Nothing in a path is a pattern.
        "*.txt",
        "file.tx?",
        "folder/*",
        ":(glob)file.txt",
        ":/file.txt",
        // A name that only begins like an entry, or continues one.
        "file",
        "file.txt2",
        "fold",
    ] {
        let error = failed_blob(path).await;
        assert_eq!(
            path_error(&error),
            Some("The selected revision path is not available."),
            "{path:?}"
        );
        assert!(!error.is_git_command(), "{path:?}");
    }
    // The file that is there is still read.
    assert_eq!(
        blob(&repository, &commit_id, "folder/inner.txt").await.content,
        "inner\n"
    );
}

#[tokio::test]
async fn decides_that_a_blob_path_is_missing_from_the_tree_of_the_commit() {
    let commit = "c".repeat(40);
    let object = format!("{commit}:src/file.txt");
    let entry = format!("100644 blob {}\tsrc/file.txt\0", "b".repeat(40));
    let lookup = strings(&["ls-tree", "-z", "--full-tree", &commit, "--", "src/file.txt"]);

    // Git cannot say what the object is, and the tree has no such entry.
    let runner = Sequence::new(vec![succeeded(""), Err(failed(128)), succeeded("")]);
    let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not available."));
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|(args, _)| args.clone()).collect::<Vec<_>>(),
            [
                strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")]),
                strings(&["cat-file", "-t", &object]),
                lookup.clone(),
            ]
        );
        assert_bounds(&calls[2].1, 8 * 1024 * 1024);
        assert!(calls[2].1.env.is_empty());
    }

    // The entry is there, so the failure is about something else and is passed on as it is:
    // an object that is absent, or the commit of a submodule.
    let runner = Sequence::new(vec![succeeded(""), Err(failed(128)), succeeded(entry)]);
    let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
        .await
        .unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    assert!(path_error(&error).is_none());
    assert_eq!(error.git_command().and_then(|failure| failure.exit_code), Some(128));

    // A lookup that fails proves nothing about the path: the first failure is kept.
    for lookup_failure in [failed(1), GitError::OutputLimit(OutputStream::Stdout).into()] {
        let runner = Sequence::new(vec![succeeded(""), Err(failed(128)), Err(lookup_failure)]);
        let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
            .await
            .unwrap_err();
        assert_eq!(error.git_command().and_then(|failure| failure.exit_code), Some(128));
    }
    // A lookup that was cancelled or ran out of time ends the read as such.
    for (failure, check) in [
        (GitError::Cancelled, Error::is_cancelled as fn(&Error) -> bool),
        (GitError::Timeout, Error::is_timeout),
    ] {
        let runner = Sequence::new(vec![succeeded(""), Err(failed(128)), Err(failure.into())]);
        let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
            .await
            .unwrap_err();
        assert!(check(&error), "{error:?}");
    }
    // Only a failure of the command itself starts the lookup, and an answer never does.
    for (failure, check) in [
        (GitError::Cancelled, Error::is_cancelled as fn(&Error) -> bool),
        (GitError::Timeout, Error::is_timeout),
        (GitError::OutputLimit(OutputStream::Stdout), Error::is_output_limit),
    ] {
        let runner = Sequence::new(vec![succeeded(""), Err(failure.into())]);
        let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
            .await
            .unwrap_err();
        assert!(check(&error), "{error:?}");
        assert_eq!(runner.commands().len(), 2);
    }
    let runner = Sequence::of(&[b"", b"tree\n"]);
    let error = read_revision_blob(&runner, detached_blob("src/file.txt"))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not a file."));
    assert_eq!(runner.commands().len(), 2);
}

#[tokio::test]
async fn looks_a_blob_path_up_from_the_root_of_the_tree_wherever_the_request_starts() {
    let repository = TempRepo::init().await;
    repository.write("folder/inner.txt", "inner\n");
    let commit_id = commit_all(&repository, "file").await;
    let below = |path: &str| ReadRevisionBlobInput {
        cwd: repository.path.join("folder"),
        ..blob_input(&repository, &commit_id, path)
    };
    let read = read_revision_blob(&*repository.runner, below("folder/inner.txt"))
        .await
        .unwrap();
    assert_eq!(read.content, "inner\n");
    // The name of the file as seen from that folder is not a path of the commit.
    let error = read_revision_blob(&*repository.runner, below("inner.txt"))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not available."));
}

#[tokio::test]
async fn compares_a_merge_against_its_first_parent_and_preserves_the_selected_revision_tree() {
    let repository = TempRepo::init().await;
    repository.write("base.txt", "base\n");
    commit_all(&repository, "root").await;
    repository.git(&["switch", "--quiet", "-c", "feature"]).await;
    repository.write("feature.txt", "feature\n");
    let feature = commit_all(&repository, "feature").await;
    repository.git(&["switch", "--quiet", "main"]).await;
    repository.write("main.txt", "main\n");
    let main = commit_all(&repository, "main").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "merge", "feature"])
        .await;
    let merge = repository.head().await;

    let merged = changes(&repository, &merge).await;
    let changed_paths: Vec<&str> = merged.changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(changed_paths, ["feature.txt"]);
    assert_eq!(
        paths(&tree(&repository, &merge, "", None).await.entries),
        ["base.txt", "feature.txt", "main.txt"]
    );
    assert_eq!(
        paths(&tree(&repository, &main, "", None).await.entries),
        ["base.txt", "main.txt"]
    );
    assert_eq!(
        paths(&tree(&repository, &feature, "", None).await.entries),
        ["base.txt", "feature.txt"]
    );
    assert_eq!(
        repository.git(&["rev-list", "--parents", "-n", "1", "HEAD"]).await,
        format!("{merge} {main} {feature}")
    );
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

// ---------------------------------------------------------------------------------------------
// Changed files
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn lists_a_root_commit_against_the_empty_tree_and_refuses_what_is_not_a_commit() {
    let repository = TempRepo::init().await;
    repository.write("a.txt", "a\n");
    repository.write("nested/b.txt", "b\n");
    let root = commit_all(&repository, "root").await;
    let listed = changes(&repository, &root).await;
    let summary: Vec<(&str, RepositoryCommitChangeStatus, Option<&str>)> = listed
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.status, change.old_object_id.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            ("a.txt", RepositoryCommitChangeStatus::Added, None),
            ("nested/b.txt", RepositoryCommitChangeStatus::Added, None),
        ]
    );
    for change in &listed.changes {
        sample("repositoryCommitChangeSchema", change);
    }

    let tree_id = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    let blob_id = repository.git(&["rev-parse", "HEAD:a.txt"]).await;
    for commit_id in ["0".repeat(40), "1".repeat(40), tree_id, blob_id, "main~5".to_owned()] {
        let error = read_commit_changes(&*repository.runner, revision(&repository, &commit_id))
            .await
            .unwrap_err();
        assert!(
            error.downcast_ref::<RevisionNotFoundError>().is_some(),
            "{commit_id}: {error:?}"
        );
        let error = read_revision_tree(&*repository.runner, tree_input(&repository, &commit_id, "", None))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<RevisionNotFoundError>().is_some());
        let error = read_revision_blob(&*repository.runner, blob_input(&repository, &commit_id, "a.txt"))
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<RevisionNotFoundError>().is_some());
    }
    // The check asks Git, which also resolves names. A name is not an answer the contract
    // carries, so such a read ends as an internal error; requests are validated before.
    let error = read_commit_changes(&*repository.runner, revision(&repository, "HEAD"))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "The revision response names an invalid commit.");
}

fn raw_record(status: &str, paths: &[&str]) -> String {
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    let mut record = format!(":100644 100644 {old} {new} {status}\0");
    for path in paths {
        record.push_str(path);
        record.push('\0');
    }
    record
}

#[tokio::test]
async fn asks_git_for_the_first_parent_comparison_within_its_bounds() {
    let commit = "c".repeat(40);
    let output = [
        raw_record("M", &["one.txt"]),
        raw_record("R090", &["old.txt", "new.txt"]),
    ]
    .concat();
    let runner = Sequence::of(&[b"", output.as_bytes()]);
    let listed = read_commit_changes(&runner, detached_revision(&commit)).await.unwrap();
    sample("repositoryCommitChangesSchema", &listed);
    assert_eq!(listed.changes.len(), 2);
    assert_eq!(listed.changes[1].previous_path.as_deref(), Some("old.txt"));
    assert_eq!(listed.changes[1].similarity, Some(90));
    let calls = runner.calls.lock().unwrap();
    assert_eq!(
        calls[0].0,
        strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")])
    );
    assert_bounds(&calls[0].1, 1_024);
    assert_eq!(
        calls[1].0,
        strings(&[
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
            &commit,
            "--",
        ])
    );
    assert_bounds(&calls[1].1, 8 * 1024 * 1024);
    assert!(calls[1].1.env.is_empty());
}

#[tokio::test]
async fn lists_a_path_once_and_at_most_10000_changed_files() {
    // A path Git lists again is reported as it was listed first; a rename and a change of the
    // same path are different entries.
    let output = [
        raw_record("M", &["same.txt"]),
        raw_record("A", &["same.txt"]),
        raw_record("R100", &["old.txt", "same.txt"]),
        raw_record("R050", &["old.txt", "same.txt"]),
        raw_record("C075", &["other.txt", "same.txt"]),
    ]
    .concat();
    let runner = Sequence::of(&[b"", output.as_bytes()]);
    let listed = read_commit_changes(&runner, detached_revision(&"c".repeat(40)))
        .await
        .unwrap();
    let summary: Vec<(RepositoryCommitChangeStatus, Option<&str>, Option<u8>)> = listed
        .changes
        .iter()
        .map(|change| (change.status, change.previous_path.as_deref(), change.similarity))
        .collect();
    assert_eq!(
        summary,
        [
            (RepositoryCommitChangeStatus::Modified, None, None),
            (RepositoryCommitChangeStatus::Renamed, Some("old.txt"), Some(100)),
            (RepositoryCommitChangeStatus::Copied, Some("other.txt"), Some(75)),
        ]
    );
    assert!(!listed.truncated);

    let many = |count: usize| -> String {
        (0..count)
            .map(|index| raw_record("A", &[&format!("file-{index}.txt")]))
            .collect()
    };
    let runner = Sequence::of(&[b"", many(10_000).as_bytes()]);
    let exact = read_commit_changes(&runner, detached_revision(&"c".repeat(40)))
        .await
        .unwrap();
    assert_eq!((exact.changes.len(), exact.truncated), (10_000, false));
    let runner = Sequence::of(&[b"", many(10_001).as_bytes()]);
    let over = read_commit_changes(&runner, detached_revision(&"c".repeat(40)))
        .await
        .unwrap();
    sample("repositoryCommitChangesSchema", &over);
    assert_eq!((over.changes.len(), over.truncated), (10_000, true));
    assert_eq!(over.changes[9_999].path, "file-9999.txt");

    // A file that did not fit into the list is found by its path.
    let find = |path: &'static str| {
        let runner = Sequence::of(&[b"", many(10_001).as_bytes()]);
        async move {
            read_commit_change(&runner, Path::new("/"), &"c".repeat(40), path)
                .await
                .unwrap()
        }
    };
    let last = find("file-10000.txt").await.unwrap();
    assert_eq!(
        (last.path.as_str(), last.status),
        ("file-10000.txt", RepositoryCommitChangeStatus::Added)
    );
    assert_eq!(find("file-10001.txt").await, None);

    let runner = Sequence::of(&[b"", b""]);
    let empty = read_commit_changes(&runner, detached_revision(&"c".repeat(40)))
        .await
        .unwrap();
    assert_eq!((empty.changes.len(), empty.truncated), (0, false));
}

#[tokio::test]
async fn passes_on_failures_of_git_and_refuses_what_the_contract_could_not_carry() {
    let commit = "c".repeat(40);
    // Only a failing check means that the commit is absent.
    for (error, check) in [
        (GitError::Cancelled, Error::is_cancelled as fn(&Error) -> bool),
        (GitError::Timeout, Error::is_timeout),
        (GitError::OutputLimit(OutputStream::Stdout), Error::is_output_limit),
    ] {
        let runner = Sequence::new(vec![Err(error.clone().into())]);
        let failure = read_commit_changes(&runner, detached_revision(&commit))
            .await
            .unwrap_err();
        assert!(check(&failure), "{failure:?}");
        let runner = Sequence::new(vec![succeeded(""), Err(error.into())]);
        let failure = read_commit_changes(&runner, detached_revision(&commit))
            .await
            .unwrap_err();
        assert!(check(&failure), "{failure:?}");
    }
    let runner = Sequence::new(vec![succeeded(""), Err(failed(128))]);
    let failure = read_commit_changes(&runner, detached_revision(&commit))
        .await
        .unwrap_err();
    assert!(failure.is_git_command());
    assert!(failure.downcast_ref::<RevisionNotFoundError>().is_none());

    let runner = Sequence::of(&[b"", b"not a record\0"]);
    let failure = read_commit_changes(&runner, detached_revision(&commit))
        .await
        .unwrap_err();
    assert!(matches!(failure, Error::Internal(_)), "{failure:?}");

    let long = raw_record("A", &[&"a".repeat(32_769)]);
    let runner = Sequence::of(&[b"", long.as_bytes()]);
    let failure = read_commit_changes(&runner, detached_revision(&commit))
        .await
        .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "Git returned a changed-file path that is too long."
    );
    let longest = raw_record("A", &[&"a".repeat(32_768)]);
    let runner = Sequence::of(&[b"", longest.as_bytes()]);
    assert!(read_commit_changes(&runner, detached_revision(&commit)).await.is_ok());

    let record = raw_record("A", &["a.txt"]);
    let runner = Sequence::of(&[b"", record.as_bytes()]);
    let mut input = detached_revision(&commit);
    input.repository_id = "repo-1".to_owned();
    let failure = read_commit_changes(&runner, input).await.unwrap_err();
    assert_eq!(
        failure.to_string(),
        "The revision response names an invalid repository."
    );
    let runner = Sequence::of(&[b"", record.as_bytes()]);
    let failure = read_commit_changes(&runner, detached_revision("HEAD"))
        .await
        .unwrap_err();
    assert_eq!(failure.to_string(), "The revision response names an invalid commit.");
}

// ---------------------------------------------------------------------------------------------
// Directories
// ---------------------------------------------------------------------------------------------

fn tree_record(mode: &str, kind: &str, size: &str, path: &str) -> String {
    format!("{mode} {kind} {} {size:>7}\t{path}\0", "e".repeat(40))
}

#[test]
fn parses_the_long_listing_of_a_tree() {
    let id = "e".repeat(40);
    let long_id = "f".repeat(64);
    let output = [
        tree_record("100644", "blob", "12", "src/file name.txt"),
        tree_record("040000", "tree", "-", "src/nested"),
        tree_record("160000", "commit", "-", "vendor/module"),
        tree_record("120000", "blob", "7", "link"),
        tree_record("100755", "blob", "0", "tab\there"),
        format!("100644 blob {long_id} 1000000000000\tline\nbreak.txt\0"),
        tree_record("100644", "tag", "3", "odd"),
    ]
    .concat();
    let entries = parse_tree_entries(output.as_bytes()).unwrap();
    let entry = |name: &str, path: &str, kind, mode: &str, object_id: &str, size| RepositoryRevisionTreeEntry {
        name: name.to_owned(),
        path: path.to_owned(),
        kind,
        mode: mode.to_owned(),
        object_id: object_id.to_owned(),
        size,
    };
    use RepositoryRevisionTreeEntryType::{Blob, Commit, Tree, Unknown};
    assert_eq!(
        entries,
        [
            entry("file name.txt", "src/file name.txt", Blob, "100644", &id, Some(12)),
            entry("nested", "src/nested", Tree, "040000", &id, None),
            entry("module", "vendor/module", Commit, "160000", &id, None),
            entry("link", "link", Blob, "120000", &id, Some(7)),
            entry("tab\there", "tab\there", Blob, "100755", &id, Some(0)),
            entry(
                "line\nbreak.txt",
                "line\nbreak.txt",
                Blob,
                "100644",
                &long_id,
                Some(1_000_000_000_000)
            ),
            entry("odd", "odd", Unknown, "100644", &id, Some(3)),
        ]
    );
    for entry in &entries {
        sample("repositoryRevisionTreeEntrySchema", entry);
    }
    assert_eq!(
        serde_json::to_value(&entries[1]).unwrap(),
        json!({ "name": "nested", "path": "src/nested", "type": "tree", "mode": "040000", "objectId": id, "size": null })
    );
    assert_eq!(parse_tree_entries(b"").unwrap(), []);
    assert_eq!(parse_tree_entries(b"\0\0").unwrap(), []);
    // The last record need not be terminated, and fields after the size are ignored.
    let unterminated = format!("100644 blob {id} 1 extra\tfile");
    assert_eq!(parse_tree_entries(unterminated.as_bytes()).unwrap().len(), 1);
    // Bytes that are not UTF-8 are replaced, record by record.
    let mut bytes = format!("100644 blob {id} 1\tcaf").into_bytes();
    bytes.extend_from_slice(b"\xe9.txt\0");
    assert_eq!(parse_tree_entries(&bytes).unwrap()[0].path, "caf\u{fffd}.txt");
}

#[test]
fn refuses_a_malformed_tree_listing_as_a_whole() {
    let id = "e".repeat(40);
    let good = tree_record("100644", "blob", "1", "good.txt");
    let message = |record: String| {
        let output = format!("{good}{record}\0");
        parse_tree_entries(output.as_bytes()).unwrap_err().to_string()
    };
    assert_eq!(
        message(format!("100644 blob {id} 1 file")),
        "Git returned an invalid revision-tree record."
    );
    for record in [
        format!("100644 blob {id}\tfile"),
        "100644 blob\tfile".to_owned(),
        "\tfile".to_owned(),
        format!(" 100644 blob {id} 1\tfile"),
        format!("10064 blob {id} 1\tfile"),
        format!("1006444 blob {id} 1\tfile"),
        format!("10064a blob {id} 1\tfile"),
        format!("100644 blob {} 1\tfile", "e".repeat(39)),
        format!("100644 blob {} 1\tfile", "E".repeat(40)),
        format!("100644 blob {id} 1\t"),
        format!("100644 blob {id} 1\t/file"),
        format!("100644 blob {id} 1\tfolder/"),
        format!("100644 blob {id} 1\ta//b"),
        format!("100644 blob {id} 1\t../file"),
        format!("100644 blob {id} 1\ta/./b"),
        format!("100644 blob {id} 1\t{}", "a".repeat(32_769)),
    ] {
        assert_eq!(
            message(record.clone()),
            "Git returned invalid revision-tree metadata.",
            "{record:?}"
        );
    }
    for size in ["1a", "+1", "-1", "1.0", "0x10", "\u{661}"] {
        assert_eq!(
            message(format!("100644 blob {id} {size}\tfile")),
            "Git returned an invalid blob size.",
            "{size}"
        );
    }
    for size in ["1000000000001", "18446744073709551616", "99999999999999999999999999"] {
        assert_eq!(
            message(format!("100644 blob {id} {size}\tfile")),
            "Git returned an unsupported blob size.",
            "{size}"
        );
    }
}

#[tokio::test]
async fn lists_the_root_and_a_directory_with_the_commands_and_bounds_of_the_original() {
    let commit = "c".repeat(40);
    let listing = tree_record("100644", "blob", "1", "src/dir/file.txt");
    let runner = Sequence::of(&[b"", listing.as_bytes()]);
    let root = read_revision_tree(&runner, detached_tree("", None)).await.unwrap();
    assert_eq!(root.path, "");
    assert_eq!(
        runner.commands(),
        [
            strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")]),
            strings(&["ls-tree", "-z", "--long", "--full-tree", &commit, "--"]),
        ]
    );

    let runner = Sequence::of(&[b"", b"tree\n", listing.as_bytes()]);
    let nested = read_revision_tree(&runner, detached_tree("src/dir", Some(0)))
        .await
        .unwrap();
    sample("repositoryRevisionTreeSchema", &nested);
    assert_eq!(nested.path, "src/dir");
    assert_eq!(nested.next_offset, None);
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|(args, _)| args.clone()).collect::<Vec<_>>(),
            [
                strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")]),
                strings(&["cat-file", "-t", &format!("{commit}:src/dir")]),
                strings(&["ls-tree", "-z", "--long", &commit, "--", "src/dir/"]),
            ]
        );
        assert_bounds(&calls[0].1, 1_024);
        assert_bounds(&calls[1].1, 1_024);
        assert_bounds(&calls[2].1, 128 * 1024 * 1024);
    }

    // What the path names is decided by Git's answer, with the white space around it removed.
    for (kind, expected) in [
        ("blob\n", Some("The selected revision path is not a folder.")),
        ("commit\n", Some("The selected revision path is not a folder.")),
        ("", Some("The selected revision path is not a folder.")),
        (" tree \r\n", None),
    ] {
        let runner = Sequence::of(&[b"", kind.as_bytes(), b""]);
        let result = read_revision_tree(&runner, detached_tree("src", None)).await;
        assert_eq!(result.as_ref().err().and_then(path_error), expected, "{kind:?}");
    }
    let runner = Sequence::new(vec![succeeded(""), Err(failed(128))]);
    let error = read_revision_tree(&runner, detached_tree("src", None))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not available."));
    assert_eq!(
        RevisionPathError::default().to_string(),
        "The selected revision path is not available."
    );
    let runner = Sequence::new(vec![succeeded(""), Err(GitError::Timeout.into())]);
    assert!(read_revision_tree(&runner, detached_tree("src", None))
        .await
        .unwrap_err()
        .is_timeout());
    // The path is checked before Git is asked about it.
    let runner = Sequence::of(&[b""]);
    let error = read_revision_tree(&runner, detached_tree("../src", None))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The revision path is not valid."));
    assert_eq!(runner.commands().len(), 1);
}

#[tokio::test]
async fn lists_a_folder_with_more_than_a_hundred_thousand_entries_to_its_end() {
    let repository = TempRepo::with_commit().await;
    let blob = repository.git(&["rev-parse", "HEAD:file.txt"]).await;
    // Git looks up the size of every file. An object with a file of its own is opened each time.
    repository.git(&["repack", "-adq"]).await;
    let records: String = (0..150_000)
        .map(|index| format!("100644 blob {blob}\tgenerated-{index:06}\n"))
        .collect();
    let options = RunOptions::new(&repository.path).stdin(records);
    let made = repository.runner.run(&git_args!["mktree"], options).await.unwrap();
    let commit = repository
        .git(&["commit-tree", "-m", "generated", made.text().trim()])
        .await;
    let page = tree(&repository, &commit, "", Some(100_000)).await;
    assert_eq!(page.entries[0].name, "generated-100000");
    assert_eq!((page.truncated, page.next_offset), (true, Some(105_000)));
    let last = tree(&repository, &commit, "", Some(145_000)).await;
    assert_eq!(last.entries[4_999].name, "generated-149999");
    assert_eq!((last.truncated, last.next_offset), (false, None));
}

#[tokio::test]
async fn refuses_an_offset_out_of_range_before_any_git_command() {
    // The runner fails the test on a command it has no answer for, and counts what it was asked.
    for offset in [1_000_001, 1_000_002, u32::MAX - 1, u32::MAX] {
        for path in ["", "src", "../src"] {
            let runner = Sequence::new(Vec::new());
            let error = read_revision_tree(&runner, detached_tree(path, Some(offset)))
                .await
                .unwrap_err();
            assert_eq!(
                path_error(&error),
                Some("The revision tree offset is not valid."),
                "{offset} in {path:?}"
            );
            assert_eq!(runner.commands().len(), 0, "{offset} in {path:?}");
        }
    }
    // Not even the commit is looked up, so a commit that is absent does not change the answer.
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "content\n", "file").await;
    let absent = tree_input(&repository, &"d".repeat(40), "", Some(1_000_001));
    let error = read_revision_tree(&*repository.runner, absent).await.unwrap_err();
    assert_eq!(path_error(&error), Some("The revision tree offset is not valid."));

    // The largest offset is read as before.
    let listing = tree_record("100644", "blob", "1", "file.txt");
    let runner = Sequence::of(&[b"", listing.as_bytes()]);
    let last = read_revision_tree(&runner, detached_tree("", Some(1_000_000)))
        .await
        .unwrap();
    assert_eq!((last.entries.len(), last.truncated, last.next_offset), (0, false, None));
    assert_eq!(runner.commands().len(), 2);
}

#[tokio::test]
async fn pages_a_directory_up_to_the_largest_offset() {
    let listing = |count: usize| -> String {
        (0..count)
            .map(|index| tree_record("100644", "blob", "1", &format!("f{index}")))
            .collect()
    };
    let page = |listing: String, offset: Option<u32>| async move {
        let runner = Sequence::of(&[b"", listing.as_bytes()]);
        read_revision_tree(&runner, detached_tree("", offset)).await.unwrap()
    };
    let summary = |tree: &RepositoryRevisionTree| {
        (
            tree.entries.first().map(|entry| entry.path.clone()),
            tree.entries.len(),
            tree.truncated,
            tree.next_offset,
        )
    };
    let exact = page(listing(5_000), None).await;
    assert_eq!(summary(&exact), (Some("f0".to_owned()), 5_000, false, None));
    let over = page(listing(5_001), None).await;
    assert_eq!(summary(&over), (Some("f0".to_owned()), 5_000, true, Some(5_000)));
    let rest = page(listing(5_001), Some(5_000)).await;
    assert_eq!(summary(&rest), (Some("f5000".to_owned()), 1, false, None));
    let middle = page(listing(12_000), Some(3)).await;
    assert_eq!(summary(&middle), (Some("f3".to_owned()), 5_000, true, Some(5_003)));
    let beyond = page(listing(10), Some(10)).await;
    assert_eq!(summary(&beyond), (None, 0, false, None));

    let huge = listing(105_001);
    let near = page(huge.clone(), Some(95_000)).await;
    assert_eq!(summary(&near), (Some("f95000".to_owned()), 5_000, true, Some(100_000)));
    let last = page(huge, Some(100_000)).await;
    sample("repositoryRevisionTreeSchema", &last);
    assert_eq!(summary(&last), (Some("f100000".to_owned()), 5_000, true, Some(105_000)));

    // The page that starts at 995,000 is the last whose successor can still be asked for.
    assert_eq!(following_page(995_000, 2_000_000), (true, Some(1_000_000)));
    assert_eq!(following_page(995_001, 2_000_000), (true, None));
    assert_eq!(following_page(1_000_000, 1_005_000), (false, None));
}

#[tokio::test]
async fn refuses_a_tree_response_the_contract_could_not_carry() {
    let long_name = tree_record("100644", "blob", "1", &format!("dir/{}", "n".repeat(4_097)));
    let runner = Sequence::of(&[b"", long_name.as_bytes()]);
    let error = read_revision_tree(&runner, detached_tree("", None)).await.unwrap_err();
    assert_eq!(error.to_string(), "Git returned a revision-tree name that is too long.");
    let longest = tree_record("100644", "blob", "1", &format!("dir/{}", "n".repeat(4_096)));
    let runner = Sequence::of(&[b"", longest.as_bytes()]);
    assert!(read_revision_tree(&runner, detached_tree("", None)).await.is_ok());
    // An entry on another page is not part of the response.
    let listing: String = (0..5_000)
        .map(|index| tree_record("100644", "blob", "1", &format!("f{index}")))
        .chain([long_name])
        .collect();
    let runner = Sequence::of(&[b"", listing.as_bytes()]);
    assert!(read_revision_tree(&runner, detached_tree("", None)).await.is_ok());

    let runner = Sequence::of(&[b"", b""]);
    let mut input = detached_tree("", None);
    input.repository_id = String::new();
    let error = read_revision_tree(&runner, input).await.unwrap_err();
    assert_eq!(error.to_string(), "The revision response names an invalid repository.");
}

#[tokio::test]
async fn lists_submodules_links_and_nested_directories_of_a_real_tree() {
    let repository = TempRepo::init().await;
    repository.write("docs/guide/intro.md", "intro\n");
    repository.write("docs/readme.md", "readme\n");
    repository.write("run.sh", "#!/bin/sh\n");
    repository.git(&["add", "-A"]).await;
    repository.git(&["update-index", "--chmod=+x", "run.sh"]).await;
    let module = "1".repeat(40);
    repository
        .git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{module},vendor/module"),
        ])
        .await;
    let target = repository
        .try_git(&["hash-object", "-w", "--stdin"])
        .await
        .unwrap()
        .text()
        .trim()
        .to_owned();
    repository
        .git(&["update-index", "--add", "--cacheinfo", &format!("120000,{target},link")])
        .await;
    repository.git(&["commit", "--quiet", "-m", "layout"]).await;
    let head = repository.head().await;

    let root = tree(&repository, &head, "", None).await;
    assert_eq!(paths(&root.entries), ["docs", "link", "run.sh", "vendor"]);
    assert_eq!(named(&root.entries, "run.sh").mode, "100755");
    let link = named(&root.entries, "link");
    assert_eq!(
        (link.mode.as_str(), link.kind, link.size),
        ("120000", RepositoryRevisionTreeEntryType::Blob, Some(0))
    );
    let vendor = tree(&repository, &head, "vendor", None).await;
    let gitlink = &vendor.entries[0];
    assert_eq!(
        (gitlink.path.as_str(), gitlink.kind, gitlink.mode.as_str(), gitlink.size),
        ("vendor/module", RepositoryRevisionTreeEntryType::Commit, "160000", None)
    );
    assert_eq!(gitlink.object_id, module);
    let docs = tree(&repository, &head, "docs", None).await;
    assert_eq!(paths(&docs.entries), ["docs/guide", "docs/readme.md"]);
    let guide = tree(&repository, &head, "docs/guide", None).await;
    assert_eq!(paths(&guide.entries), ["docs/guide/intro.md"]);
    assert_eq!(guide.entries[0].name, "intro.md");

    // The commit of a submodule is not an object of this repository: Git cannot say what it is.
    let error = read_revision_tree(
        &*repository.runner,
        tree_input(&repository, &head, "vendor/module", None),
    )
    .await
    .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not available."));
    // As a file it is an entry the commit has, so it is not reported as a missing path: it is a
    // submodule, and a submodule is not a file. (The first port passed Git's own failure on.)
    let error = read_revision_blob(&*repository.runner, blob_input(&repository, &head, "vendor/module"))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not a file."));
    let error = read_revision_blob(
        &*repository.runner,
        blob_input(&repository, &head, "vendor/module/file.txt"),
    )
    .await
    .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not available."));
    // A file is not a folder, and a folder is not a file.
    let error = read_revision_tree(&*repository.runner, tree_input(&repository, &head, "run.sh", None))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not a folder."));
    let error = read_revision_blob(&*repository.runner, blob_input(&repository, &head, "docs/guide"))
        .await
        .unwrap_err();
    assert_eq!(path_error(&error), Some("The selected revision path is not a file."));
    // A link is shown as the text it holds.
    let shown = blob(&repository, &head, "link").await;
    assert_eq!(
        (shown.state, shown.content.as_str(), shown.byte_length),
        (RepositoryRevisionBlobState::Text, "", 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn previews_a_text_file_with_the_commands_and_bounds_of_the_original() {
    let commit = "c".repeat(40);
    let object = format!("{commit}:src/caf\u{e9}.txt");
    let runner = Sequence::of(&[b"", b"blob\n", b"12\n", b"hello\nworld\n"]);
    let blob = read_revision_blob(&runner, detached_blob("src/caf\u{e9}.txt"))
        .await
        .unwrap();
    sample("repositoryRevisionBlobSchema", &blob);
    assert_eq!(
        serde_json::to_value(&blob).unwrap(),
        json!({
            "repositoryId": repository_id(),
            "commitId": commit,
            "path": "src/caf\u{e9}.txt",
            "state": "text",
            "content": "hello\nworld\n",
            "byteLength": 12,
        })
    );
    let calls = runner.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(args, _)| args.clone()).collect::<Vec<_>>(),
        [
            strings(&["cat-file", "-e", &format!("{commit}^{{commit}}")]),
            strings(&["cat-file", "-t", &object]),
            strings(&["cat-file", "-s", &object]),
            strings(&["cat-file", "blob", &object]),
        ]
    );
    for (_, options) in &calls[..3] {
        assert_bounds(options, 1_024);
        assert!(options.env.is_empty());
    }
    assert_bounds(&calls[3].1, 1_048_576);
    assert!(calls[3].1.env.is_empty());
}

#[tokio::test]
async fn decides_between_text_binary_and_too_large_from_the_size_and_the_content() {
    let read = |answers: Vec<&'static [u8]>, path: &'static str| async move {
        let runner = Sequence::of(&answers);
        let result = read_revision_blob(&runner, detached_blob(path)).await;
        (result, runner.commands().len())
    };
    // The stated size decides before anything is read.
    let (large, commands) = read(vec![b"", b"blob", b"1048577"], "notes.txt").await;
    let large = large.unwrap();
    sample("repositoryRevisionBlobSchema", &large);
    assert_eq!(
        (large.state, large.content.as_str(), large.byte_length, commands),
        (RepositoryRevisionBlobState::TooLarge, "", 1_048_577, 3)
    );
    let (huge, _) = read(vec![b"", b"blob", b"1000000000000"], "notes.txt").await;
    assert_eq!(huge.unwrap().byte_length, 1_000_000_000_000);
    // A NUL byte anywhere makes the file binary.
    let (binary, commands) = read(vec![b"", b"blob", b"5", b"ab\0cd"], "notes.txt").await;
    let binary = binary.unwrap();
    assert_eq!(
        (binary.state, binary.content.as_str(), binary.byte_length, commands),
        (RepositoryRevisionBlobState::Binary, "", 5, 4)
    );
    // Other bytes that are not UTF-8 are replaced; the size stays that of the file.
    let (latin, _) = read(vec![b"", b"blob", b"5", b"caf\xe9\n"], "notes.txt").await;
    let latin = latin.unwrap();
    assert_eq!(
        (latin.state, latin.content.as_str(), latin.byte_length),
        (RepositoryRevisionBlobState::Text, "caf\u{fffd}\n", 5)
    );
    let (empty, _) = read(vec![b"", b"blob", b"0", b""], "notes.txt").await;
    let empty = empty.unwrap();
    assert_eq!(
        (empty.state, empty.content.as_str(), empty.byte_length),
        (RepositoryRevisionBlobState::Text, "", 0)
    );

    // Anything but a blob is not a file, and a size Git would not print is refused.
    for kind in [&b"tree\n"[..], b"commit", b"tag", b"", b"blob extra"] {
        let (result, commands) = read(vec![b"", kind], "notes.txt").await;
        assert_eq!(
            path_error(&result.unwrap_err()),
            Some("The selected revision path is not a file.")
        );
        assert_eq!(commands, 2);
    }
    for (size, expected) in [
        (&b""[..], "Git returned an invalid blob size."),
        (b"12 13", "Git returned an invalid blob size."),
        (b"-1", "Git returned an invalid blob size."),
        (b"1e3", "Git returned an invalid blob size."),
        (b"1000000000001", "Git returned an unsupported blob size."),
    ] {
        let (result, _) = read(vec![b"", b"blob", size], "notes.txt").await;
        assert_eq!(result.unwrap_err().to_string(), expected);
    }
    let (padded, _) = read(vec![b"", b" blob\r\n", b"\t7 \n", b"content"], "notes.txt").await;
    assert_eq!(padded.unwrap().byte_length, 7);
}

#[tokio::test]
async fn inspects_a_file_with_an_image_extension_before_previewing_it() {
    let commit = "c".repeat(40);
    let png = png_fixture();
    let size = png.len().to_string();
    let runner = Sequence::of(&[b"", b"blob", size.as_bytes(), &png]);
    let image = read_revision_blob(&runner, detached_blob("art/Logo.PNG"))
        .await
        .unwrap();
    sample("repositoryRevisionBlobSchema", &image);
    assert_eq!(
        (image.state, image.content.as_str(), image.byte_length),
        (RepositoryRevisionBlobState::Binary, "", png.len() as u64)
    );
    assert!(matches!(
        image.image,
        Some(RepositoryImageSide::Ready {
            mime: ImageMime::Png,
            width: 160,
            height: 120,
            byte_length: None,
            ..
        })
    ));
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[3].0,
            strings(&["cat-file", "blob", &format!("{commit}:art/Logo.PNG")])
        );
        assert_bounds(&calls[3].1, IMAGE_BYTE_LIMIT);
        assert_eq!(calls[3].1.env, vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]);
    }

    let read = |answers: Vec<Vec<u8>>, path: &'static str| async move {
        let answers: Vec<&[u8]> = answers.iter().map(Vec::as_slice).collect();
        let runner = Sequence::of(&answers);
        let blob = read_revision_blob(&runner, detached_blob(path)).await.unwrap();
        sample("repositoryRevisionBlobSchema", &blob);
        (blob, runner.commands().len())
    };
    let sized = |bytes: &[u8]| {
        vec![
            Vec::new(),
            b"blob".to_vec(),
            bytes.len().to_string().into_bytes(),
            bytes.to_vec(),
        ]
    };
    // The reader for a format without a signature is chosen by the path.
    let (tga, _) = read(sized(&tga_fixture(true)), "texture.tga").await;
    assert!(matches!(
        tga.image,
        Some(RepositoryImageSide::Ready {
            mime: ImageMime::Png,
            width: 4,
            height: 2,
            ..
        })
    ));
    let (gif, _) = read(sized(&gif_fixture()), "anim.gif").await;
    assert!(gif.image.is_some_and(|image| image.is_ready()));
    // An image that is refused is still a binary file, with the reason.
    let truncated = &png[..40];
    let (cut, commands) = read(sized(truncated), "cut.png").await;
    assert_eq!(
        (cut.state, cut.image, commands),
        (
            RepositoryRevisionBlobState::Binary,
            Some(RepositoryImageSide::Unavailable),
            4
        )
    );
    let (garbage, commands) = read(sized(&[0, 1, 2, 3]), "noise.png").await;
    assert_eq!(
        (garbage.state, garbage.image, commands),
        (
            RepositoryRevisionBlobState::Binary,
            Some(RepositoryImageSide::Unsupported),
            4
        )
    );
    // Text under an image extension is read again as text.
    let mut answers = sized(b"just notes\n");
    answers.push(b"just notes\n".to_vec());
    let (notes, commands) = read(answers, "notes.svg").await;
    assert_eq!(
        (notes.state, notes.content.as_str(), notes.image, commands),
        (RepositoryRevisionBlobState::Text, "just notes\n", None, 5)
    );
    // An SVG that carries script is not an image; it stays readable as text.
    let script = br#"<svg width="1" height="1"><script>alert(1)</script></svg>"#;
    let mut answers = sized(script);
    answers.push(script.to_vec());
    let (active, _) = read(answers, "active.svg").await;
    assert_eq!((active.state, active.image), (RepositoryRevisionBlobState::Text, None));
    let (svg, _) = read(sized(&svg_fixture()), "shape.svg").await;
    assert_eq!(svg.state, RepositoryRevisionBlobState::Binary);
    assert!(svg.image.is_some_and(|image| image.is_ready()));

    // A file over the image limit is not read as an image at all.
    let (big, commands) = read(vec![Vec::new(), b"blob".to_vec(), b"4194305".to_vec()], "big.png").await;
    assert_eq!(
        (big.state, big.image, commands),
        (RepositoryRevisionBlobState::TooLarge, None, 3)
    );
    // Between the preview limit and the image limit, text under an image extension is too large.
    let padded = vec![b' '; 1_048_577];
    let (wide, commands) = read(sized(&padded), "wide.svg").await;
    assert_eq!(
        (wide.state, wide.image, commands),
        (RepositoryRevisionBlobState::TooLarge, None, 4)
    );
}

#[tokio::test]
async fn reads_images_of_a_real_commit_without_touching_the_working_tree() {
    let repository = TempRepo::init().await;
    repository.write("art/logo.png", png_fixture());
    repository.write("art/shape.svg", svg_fixture());
    repository.write("art/broken.png", &png_fixture()[..40]);
    let head = commit_all(&repository, "art").await;
    std::fs::remove_dir_all(repository.path.join("art")).unwrap();

    let logo = blob(&repository, &head, "art/logo.png").await;
    assert_eq!(logo.state, RepositoryRevisionBlobState::Binary);
    assert_eq!(logo.byte_length, png_fixture().len() as u64);
    assert_eq!(logo.image, Some(image_from_bytes(&png_fixture(), "art/logo.png")));
    let shape = blob(&repository, &head, "art/shape.svg").await;
    assert!(matches!(
        shape.image,
        Some(RepositoryImageSide::Ready {
            mime: ImageMime::Svg,
            width: 160,
            height: 120,
            ..
        })
    ));
    let broken = blob(&repository, &head, "art/broken.png").await;
    assert_eq!(broken.image, Some(RepositoryImageSide::Unavailable));
    assert!(!repository.path.join("art").exists());
}

// ---------------------------------------------------------------------------------------------
// The contract types
// ---------------------------------------------------------------------------------------------

#[test]
fn writes_and_checks_the_requests_as_the_contract_describes_them() {
    let commit = "c".repeat(40);
    let changes = RepositoryCommitChangesRequest {
        id: repository_id(),
        commit_id: commit.clone(),
    };
    assert_eq!(
        sample("repositoryCommitChangesRequestSchema", &changes),
        json!({ "id": repository_id(), "commitId": commit })
    );
    assert_eq!(changes.validate(), Ok(()));
    let short = RepositoryCommitChangesRequest {
        commit_id: "abc1234".to_owned(),
        ..changes.clone()
    };
    assert_eq!(short.validate(), Err(Invalid("commit id")));
    let elsewhere = RepositoryCommitChangesRequest {
        id: "repo".to_owned(),
        ..changes
    };
    assert_eq!(elsewhere.validate(), Err(Invalid("repository id")));

    let tree = RepositoryRevisionTreeRequest {
        id: repository_id(),
        commit_id: commit.clone(),
        path: String::new(),
        offset: Some(5_000),
    };
    assert_eq!(
        sample("repositoryRevisionTreeRequestSchema", &tree),
        json!({ "id": repository_id(), "commitId": commit, "path": "", "offset": 5_000 })
    );
    assert_eq!(tree.validate(), Ok(()));
    let without_offset = RepositoryRevisionTreeRequest {
        offset: None,
        path: "src/dir".to_owned(),
        ..tree.clone()
    };
    let document = sample("repositoryRevisionTreeRequestSchema", &without_offset);
    assert!(document.get("offset").is_none());
    assert_eq!(
        serde_json::from_value::<RepositoryRevisionTreeRequest>(document).unwrap(),
        without_offset
    );
    assert_eq!(without_offset.validate(), Ok(()));
    let largest = RepositoryRevisionTreeRequest {
        offset: Some(100_000),
        ..tree.clone()
    };
    assert_eq!(largest.validate(), Ok(()));
    for path in ["../", "/src", "src/", "a//b", "a/./b", "a\0b"] {
        let request = RepositoryRevisionTreeRequest {
            path: path.to_owned(),
            ..tree.clone()
        };
        assert_eq!(request.validate(), Err(Invalid("revision path")), "{path:?}");
    }

    let blob = RepositoryRevisionBlobRequest {
        id: repository_id(),
        commit_id: commit.clone(),
        path: "README.md".to_owned(),
    };
    assert_eq!(
        sample("repositoryRevisionBlobRequestSchema", &blob),
        json!({ "id": repository_id(), "commitId": commit, "path": "README.md" })
    );
    assert_eq!(blob.validate(), Ok(()));
    for path in ["", "../secret", "a/"] {
        let request = RepositoryRevisionBlobRequest {
            path: path.to_owned(),
            ..blob.clone()
        };
        assert_eq!(request.validate(), Err(Invalid("blob path")), "{path:?}");
    }
    for document in [
        json!({ "id": repository_id(), "commitId": commit }),
        json!({ "id": repository_id(), "commitId": commit, "path": "a", "offset": 0 }),
        json!({ "id": repository_id(), "commitId": commit, "path": null }),
    ] {
        assert!(
            serde_json::from_value::<RepositoryRevisionBlobRequest>(document.clone()).is_err(),
            "{document}"
        );
    }
    assert!(serde_json::from_value::<RepositoryCommitChangesRequest>(
        json!({ "id": repository_id(), "commitId": commit, "path": "a" })
    )
    .is_err());
}

#[test]
fn writes_and_reads_the_responses_as_the_contract_describes_them() {
    let commit = "c".repeat(40);
    let empty_tree = RepositoryRevisionTree {
        repository_id: repository_id(),
        commit_id: commit.clone(),
        path: String::new(),
        entries: Vec::new(),
        truncated: false,
        next_offset: None,
    };
    let document = sample("repositoryRevisionTreeSchema", &empty_tree);
    assert_eq!(
        document,
        json!({
            "repositoryId": repository_id(),
            "commitId": commit,
            "path": "",
            "entries": [],
            "truncated": false,
            "nextOffset": null,
        })
    );
    assert_eq!(
        serde_json::from_value::<RepositoryRevisionTree>(document.clone()).unwrap(),
        empty_tree
    );
    // The key may be absent, as the renderer's schema allows.
    let mut absent = document.clone();
    absent.as_object_mut().unwrap().remove("nextOffset");
    assert_eq!(
        serde_json::from_value::<RepositoryRevisionTree>(absent).unwrap(),
        empty_tree
    );
    let mut negative = document;
    negative["nextOffset"] = json!(-5);
    assert!(serde_json::from_value::<RepositoryRevisionTree>(negative).is_err());

    for (kind, name) in [
        (RepositoryRevisionTreeEntryType::Blob, "blob"),
        (RepositoryRevisionTreeEntryType::Tree, "tree"),
        (RepositoryRevisionTreeEntryType::Commit, "commit"),
        (RepositoryRevisionTreeEntryType::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
    }
    for (state, name) in [
        (RepositoryRevisionBlobState::Text, "text"),
        (RepositoryRevisionBlobState::Binary, "binary"),
        (RepositoryRevisionBlobState::TooLarge, "too-large"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
    }

    let image = RepositoryRevisionBlob {
        repository_id: repository_id(),
        commit_id: commit.clone(),
        path: "a.png".to_owned(),
        state: RepositoryRevisionBlobState::Binary,
        content: String::new(),
        byte_length: 9,
        image: Some(RepositoryImageSide::TooLarge),
    };
    let document = sample("repositoryRevisionBlobSchema", &image);
    assert_eq!(document["image"], json!({ "state": "too-large" }));
    assert_eq!(
        serde_json::from_value::<RepositoryRevisionBlob>(document.clone()).unwrap(),
        image
    );
    for (key, value) in [
        ("image", json!(null)),
        ("state", json!("unavailable")),
        ("byteLength", json!(-1)),
        ("extra", json!(1)),
    ] {
        let mut altered = document.clone();
        altered[key] = value;
        assert!(
            serde_json::from_value::<RepositoryRevisionBlob>(altered).is_err(),
            "{key}"
        );
    }

    let changes = RepositoryCommitChanges {
        repository_id: repository_id(),
        commit_id: commit.clone(),
        changes: Vec::new(),
        truncated: false,
    };
    assert_eq!(
        sample("repositoryCommitChangesSchema", &changes),
        json!({ "repositoryId": repository_id(), "commitId": commit, "changes": [], "truncated": false })
    );
}
