use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::json;

use super::RepositoryConflictChoice as Choice;
use super::*;
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::repositories::stash_application::{begin_stash_application, StashCheckoutOrigin, STASH_APPLICATION_FILE};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const ID: &str = "repo-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Runs a hook before every Git command; the command itself runs only when the hook returns `None`.
struct Intercepted<F> {
    inner: Arc<GitRunner>,
    hook: F,
}

#[async_trait]
impl<F> GitRun for Intercepted<F>
where
    F: Fn(Vec<String>, RunOptions) -> BoxFuture<'static, Option<Result<CommandResult>>> + Send + Sync,
{
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        match (self.hook)(args.to_vec(), options.clone()).await {
            Some(result) => result,
            None => self.inner.run(args, options).await,
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// A conflicted repository and the two calls under test.
struct Fixture {
    repository: TempRepo,
    git_dir: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        let repository = TempRepo::init().await;
        repository.write("value.txt", "base\n");
        repository.write("unrelated.txt", "original\n");
        let fixture = Self {
            git_dir: repository.git_dir(),
            repository,
        };
        fixture.commit("Base").await;
        fixture
    }

    async fn commit(&self, message: &str) {
        self.git(&["add", "--all"]).await;
        self.git(&["commit", "--quiet", "-m", message]).await;
    }

    async fn git(&self, args: &[&str]) -> String {
        self.repository.git(args).await
    }

    /// Runs a step that must stop with conflicts.
    async fn stops(&self, args: &[&str]) {
        let error = self.repository.try_git(args).await.expect_err("the operation stops");
        assert!(error.is_git_command(), "{error}");
        assert_ne!(self.unmerged().await, "");
    }

    async fn unmerged(&self) -> String {
        self.git(&["ls-files", "--unmerged"]).await
    }

    fn path(&self, path: &str) -> PathBuf {
        self.repository.path.join(path)
    }

    fn bytes(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.path(path)).unwrap()
    }

    fn context(&self) -> ConflictContext<'_> {
        ConflictContext {
            repository_id: ID,
            cwd: &self.repository.path,
            git_dir: &self.git_dir,
        }
    }

    async fn try_read(&self, path: Option<&str>) -> Result<RepositoryConflictState> {
        let state = read_conflict_state(&*self.repository.runner, &self.context(), path).await?;
        sample("repositoryConflictStateSchema", &state);
        Ok(state)
    }

    async fn read(&self, path: Option<&str>) -> RepositoryConflictState {
        self.try_read(path).await.unwrap()
    }

    async fn resolve(
        &self,
        path: &str,
        snapshot: &str,
        resolution: RepositoryConflictResolution,
    ) -> Result<RepositoryConflictState> {
        self.resolve_with(&*self.repository.runner, path, snapshot, resolution, None)
            .await
    }

    async fn resolve_with(
        &self,
        runner: &dyn GitRun,
        path: &str,
        snapshot: &str,
        resolution: RepositoryConflictResolution,
        cancel: Option<CancellationToken>,
    ) -> Result<RepositoryConflictState> {
        let request = RepositoryResolveConflictRequest {
            id: ID.to_owned(),
            path: path.to_owned(),
            snapshot: snapshot.to_owned(),
            resolution,
        };
        let state = resolve_conflict(runner, &self.context(), &request, cancel).await?;
        sample("repositoryConflictStateSchema", &state);
        Ok(state)
    }

    /// Reads the path and resolves it from that state.
    async fn choose(&self, path: &str, choice: Choice) -> Result<RepositoryConflictState> {
        let state = self.try_read(Some(path)).await?;
        self.resolve(path, &state.snapshot, chosen(choice)).await
    }

    /// Resolves every conflict the way the resolver walks through them.
    async fn choose_all(&self, choice: Choice) {
        let mut state = self.read(None).await;
        while let Some(selected) = &state.selected {
            state = self
                .resolve(&selected.path, &state.snapshot, chosen(choice))
                .await
                .unwrap();
        }
        assert_eq!(state.conflicted_count, 0);
    }

    async fn stage_blobs(&self, path: &str, mode: &str, versions: &[&[u8]]) -> Vec<String> {
        let mut ids = Vec::new();
        let mut index = Vec::new();
        for (position, bytes) in versions.iter().enumerate() {
            let options = RunOptions::new(&self.repository.path).stdin(*bytes);
            let id = self
                .repository
                .runner
                .run(&git_args!["hash-object", "-w", "--stdin"], options)
                .await
                .unwrap()
                .line();
            index.extend_from_slice(format!("{mode} {id} {}\t{path}\0", position + 1).as_bytes());
            ids.push(id);
        }
        self.write_index(index).await;
        ids
    }

    async fn write_index(&self, records: Vec<u8>) {
        let options = RunOptions::new(&self.repository.path).stdin(records);
        self.repository
            .runner
            .run(&git_args!["update-index", "-z", "--index-info"], options)
            .await
            .unwrap();
    }

    /// No unfinished copy is left behind.
    fn assert_no_temporary_files(&self) {
        for entry in std::fs::read_dir(&self.repository.path).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.starts_with(".git-workbench-resolve-"), "{name}");
        }
    }
}

fn chosen(choice: Choice) -> RepositoryConflictResolution {
    RepositoryConflictResolution::Choice(choice)
}

fn edited(content: &str) -> RepositoryConflictResolution {
    RepositoryConflictResolution::Content(content.to_owned())
}

fn request_error(error: &Error) -> &str {
    &error
        .downcast_ref::<ConflictRequestError>()
        .unwrap_or_else(|| panic!("not a request error: {error:?}"))
        .message
}

fn assert_stale(error: &Error) {
    assert!(
        error.downcast_ref::<StaleConflictSnapshotError>().is_some(),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "The conflict changed after it was read. Refresh the resolver and try again."
    );
}

type Change<'a> = &'a dyn Fn(&TempRepo);

/// Commits `theirs` on `feature` and `ours` on `main`, which stays checked out. Returns the
/// commits of `feature` and `main`.
async fn diverge(fixture: &Fixture, theirs: Change<'_>, ours: Change<'_>) -> (String, String) {
    fixture.git(&["checkout", "--quiet", "-b", "feature"]).await;
    theirs(&fixture.repository);
    fixture.commit("Feature").await;
    let feature = fixture.repository.head().await;
    fixture.git(&["checkout", "--quiet", "main"]).await;
    ours(&fixture.repository);
    fixture.commit("Main").await;
    (feature, fixture.repository.head().await)
}

/// `path` with these versions in the common base, on `main` and on `feature`, merged.
async fn merged(path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Fixture {
    let fixture = Fixture::new().await;
    fixture.repository.write(path, base);
    if !fixture.git(&["status", "--porcelain"]).await.is_empty() {
        fixture.commit("Versions").await;
    }
    diverge(
        &fixture,
        &|repository| drop(repository.write(path, theirs)),
        &|repository| drop(repository.write(path, ours)),
    )
    .await;
    fixture.stops(&["merge", "--no-edit", "feature"]).await;
    fixture
}

async fn text_conflict() -> Fixture {
    merged("value.txt", b"base\n", b"main\n", b"feature\n").await
}

fn move_file(repository: &TempRepo, from: &str, to: &str) {
    let to = repository.path.join(to);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::rename(repository.path.join(from), to).unwrap();
}

const MARKED: &str = "<<<<<<< HEAD\nmain\n=======\nfeature\n>>>>>>> feature\n";

#[tokio::test]
async fn reads_operation_aware_merge_stages_and_writes_and_stages_a_manual_result() {
    let fixture = merged(
        "conflict.txt",
        b"header\nbase value\nfooter\n",
        b"header\nmain value\nfooter\n",
        b"header\nfeature value\nfooter\n",
    )
    .await;
    let state = fixture.read(Some("conflict.txt")).await;
    assert_eq!(state.operation, RepositoryConflictOperation::Merge);
    assert_eq!(state.operation_label, "Merging branch 'feature' into 'main'");
    assert_eq!(state.ours_label, "Current 'main'");
    assert_eq!(state.theirs_label, "Merged 'feature'");
    assert_eq!(state.conflicted_count, 1);
    let selected = state.selected.as_ref().unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Text);
    assert_eq!(selected.shape, RepositoryConflictShape::BothModified);
    assert_eq!(selected.unresolved_regions, Some(1));
    for (side, content) in [
        (&selected.base, "header\nbase value\nfooter\n"),
        (&selected.ours, "header\nmain value\nfooter\n"),
        (&selected.theirs, "header\nfeature value\nfooter\n"),
    ] {
        assert_eq!(side.state, RepositoryConflictContentState::Text);
        assert_eq!(side.content, content);
        assert_eq!(side.byte_length, Some(content.len() as u64));
        assert_eq!(side.message, None);
    }
    assert_eq!((selected.regions[0].start_line, selected.regions[0].end_line), (1, 6));
    assert_eq!(selected.stages.ours.mode.as_deref(), Some("100644"));

    let marked = selected.result.content.clone();
    let error = fixture
        .resolve("conflict.txt", &state.snapshot, edited(&marked))
        .await
        .unwrap_err();
    assert_eq!(
        request_error(&error),
        "Resolve every conflict marker before staging this file."
    );
    assert_eq!(fixture.bytes("conflict.txt"), marked.as_bytes());

    let content = "header\nfeature value\nfooter\n";
    let resolved = fixture
        .resolve("conflict.txt", &state.snapshot, edited(content))
        .await
        .unwrap();
    assert_eq!(resolved.conflicted_count, 0);
    assert_eq!(resolved.selected, None);
    assert!(resolved.files.is_empty());
    assert_eq!(fixture.git(&["diff", "--cached", "--name-only"]).await, "conflict.txt");
    assert_eq!(
        fixture
            .repository
            .try_git(&["show", ":conflict.txt"])
            .await
            .unwrap()
            .text(),
        content
    );
    fixture.assert_no_temporary_files();
}

#[tokio::test]
async fn counts_and_accepts_a_manually_edited_result_containing_multiple_conflict_regions() {
    let lines = |one: &str, ten: &str| {
        format!("zero\n{one}\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n{ten}\neleven\ntwelve\nthirteen\n")
    };
    let fixture = merged(
        "conflict.txt",
        lines("base-one", "base-ten").as_bytes(),
        lines("main-one", "main-ten").as_bytes(),
        lines("feature-one", "feature-ten").as_bytes(),
    )
    .await;
    let state = fixture.read(Some("conflict.txt")).await;
    assert_eq!(state.selected.as_ref().unwrap().regions.len(), 2);
    let content = lines("feature-one", "main-ten");
    let resolved = fixture
        .resolve("conflict.txt", &state.snapshot, edited(&content))
        .await
        .unwrap();
    assert_eq!(resolved.conflicted_count, 0);
    assert_eq!(fixture.bytes("conflict.txt"), content.as_bytes());
}

#[tokio::test]
async fn keeps_binary_conflicts_unmerged_and_refuses_to_label_them_resolved() {
    let fixture = merged("conflict.bin", &[0, 1, 2, 3], &[0, 7, 8, 9], &[0, 4, 5, 6]).await;
    let state = fixture.read(Some("conflict.bin")).await;
    let selected = state.selected.as_ref().unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Binary);
    assert_eq!(selected.ours.content, "");
    assert_eq!(selected.ours.byte_length, Some(4));
    let error = fixture
        .resolve("conflict.bin", &state.snapshot, edited("not a binary resolution"))
        .await
        .unwrap_err();
    assert!(request_error(&error).contains("not a bounded text file"), "{error}");
    assert_eq!(fixture.read(None).await.conflicted_count, 1);
    assert_eq!(fixture.bytes("conflict.bin"), [0, 7, 8, 9]);
}

#[tokio::test]
async fn labels_rebase_sides_in_replay_order_instead_of_reversing_ours_and_theirs() {
    let fixture = Fixture::new().await;
    diverge(
        &fixture,
        &|repository| drop(repository.write("value.txt", "feature\n")),
        &|repository| drop(repository.write("value.txt", "main\n")),
    )
    .await;
    fixture.git(&["checkout", "--quiet", "feature"]).await;
    fixture.stops(&["rebase", "main"]).await;
    let state = fixture.read(Some("value.txt")).await;
    assert_eq!(state.operation, RepositoryConflictOperation::Rebase);
    assert_eq!(state.operation_label, "Rebase conflict while replaying 'feature'");
    assert!(state.ours_label.contains("Rebase base"), "{}", state.ours_label);
    assert_eq!(state.theirs_label, "Commit being replayed");
    let selected = state.selected.unwrap();
    assert_eq!(selected.ours.content, "main\n");
    assert_eq!(selected.theirs.content, "feature\n");
}

#[tokio::test]
async fn an_unconflicted_repository_has_an_empty_state() {
    let fixture = Fixture::new().await;
    let state = fixture.read(None).await;
    assert_eq!(state.operation, RepositoryConflictOperation::Unknown);
    assert_eq!(state.operation_label, "Unfinished conflict");
    assert_eq!((state.conflicted_count, state.files.len()), (0, 0));
    assert_eq!(state.selected, None);
    let error = fixture.try_read(Some("value.txt")).await.unwrap_err();
    assert_eq!(
        request_error(&error),
        "That file is no longer conflicted. Refresh Local Changes."
    );
    // An empty path selects nothing, with or without conflicts.
    assert_eq!(fixture.read(Some("")).await.selected, None);
    assert_eq!(text_conflict().await.read(Some("")).await.selected, None);
}

#[tokio::test]
async fn resolves_a_cherry_pick_conflict_and_labels_its_sides() {
    let fixture = Fixture::new().await;
    let (feature, _) = diverge(
        &fixture,
        &|repository| drop(repository.write("value.txt", "feature\n")),
        &|repository| drop(repository.write("value.txt", "main\n")),
    )
    .await;
    fixture.stops(&["cherry-pick", &feature]).await;
    let state = fixture.read(Some("value.txt")).await;
    assert_eq!(state.operation, RepositoryConflictOperation::CherryPick);
    assert_eq!(state.ours_label, "Current 'main'");
    assert!(state.theirs_label.contains("Cherry-picked"), "{}", state.theirs_label);
    let resolved = fixture
        .resolve("value.txt", &state.snapshot, edited("feature\n"))
        .await
        .unwrap();
    assert_eq!(resolved.conflicted_count, 0);
    assert_eq!(resolved.operation, RepositoryConflictOperation::CherryPick);
    assert_eq!(fixture.bytes("value.txt"), b"feature\n");
}

#[tokio::test]
async fn resolves_no_commit_cherry_pick_and_revert_conflicts() {
    let fixture = Fixture::new().await;
    let (feature, _) = diverge(
        &fixture,
        &|repository| drop(repository.write("value.txt", "feature\n")),
        &|repository| drop(repository.write("value.txt", "main\n")),
    )
    .await;
    fixture.stops(&["cherry-pick", "--no-commit", &feature]).await;
    fixture.choose("value.txt", Choice::Theirs).await.unwrap();
    assert_eq!(fixture.git(&["show", ":value.txt"]).await, "feature");

    let fixture = Fixture::new().await;
    fixture.repository.write("value.txt", "middle\n");
    fixture.commit("Middle").await;
    let middle = fixture.repository.head().await;
    fixture.repository.write("value.txt", "latest\n");
    fixture.commit("Latest").await;
    fixture.stops(&["revert", "--no-commit", &middle]).await;
    let state = fixture.read(Some("value.txt")).await;
    assert_eq!(state.operation, RepositoryConflictOperation::Revert);
    assert_eq!(state.ours_label, "Current 'main'");
    assert!(state.theirs_label.contains("Reverted"), "{}", state.theirs_label);
    fixture.choose("value.txt", Choice::Theirs).await.unwrap();
    assert_eq!(fixture.git(&["show", ":value.txt"]).await, "base");
}

#[tokio::test]
async fn resolves_nested_rename_rename_entries_after_the_old_directory_has_disappeared() {
    let fixture = Fixture::new().await;
    move_file(&fixture.repository, "value.txt", "old/value.txt");
    fixture.commit("Nested base").await;
    diverge(
        &fixture,
        &|repository| move_file(repository, "old/value.txt", "feature-dir/value.txt"),
        &|repository| move_file(repository, "old/value.txt", "main-dir/value.txt"),
    )
    .await;
    fixture.stops(&["merge", "--no-edit", "feature"]).await;
    let _ = std::fs::remove_dir_all(fixture.path("old"));
    let state = fixture.read(None).await;
    let paths: Vec<&str> = state.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["feature-dir/value.txt", "main-dir/value.txt", "old/value.txt"]);
    let selected = state.selected.unwrap();
    assert_eq!(selected.shape, RepositoryConflictShape::Rename);
    assert_eq!(selected.previous_path.as_deref(), Some("old/value.txt"));
    assert_eq!(state.files[0].previous_path.as_deref(), Some("old/value.txt"));
    assert_eq!(state.files[1].previous_path, None);
    let origin = fixture.read(Some("old/value.txt")).await.selected.unwrap();
    assert_eq!(origin.shape, RepositoryConflictShape::BothDeleted);
    assert_eq!(origin.kind, RepositoryConflictKind::Unsupported);

    fixture.choose_all(Choice::Theirs).await;
    assert_eq!(fixture.git(&["ls-files"]).await, "feature-dir/value.txt\nunrelated.txt");
    fixture.git(&["commit", "--quiet", "--no-edit"]).await;
    assert_eq!(fixture.git(&["status", "--porcelain"]).await, "");
}

/// The conflicts of the original's `binary`, `delete`, `add` and `rename` fixtures, with unrelated
/// changes in the working tree.
async fn kind_of_conflict(kind: &str) -> Fixture {
    let fixture = Fixture::new().await;
    if kind == "binary" {
        fixture.repository.write("value.txt", [0, 1]);
        fixture.commit("Binary base").await;
    }
    let change = |repository: &TempRepo, name: &str, text: &str, byte: u8| match kind {
        "binary" => drop(repository.write("value.txt", [0, byte])),
        "add" => drop(repository.write("added.txt", text)),
        "rename" => move_file(repository, "value.txt", name),
        "delete" if name == "feature-name.txt" => std::fs::remove_file(repository.path.join("value.txt")).unwrap(),
        _ => drop(repository.write("value.txt", text)),
    };
    diverge(
        &fixture,
        &|repository| change(repository, "feature-name.txt", "feature\n", 2),
        &|repository| change(repository, "main-name.txt", "main\n", 3),
    )
    .await;
    fixture.stops(&["merge", "--no-edit", "feature"]).await;
    fixture.repository.write("unrelated.txt", "keep unstaged\n");
    fixture.repository.write("note.txt", "keep untracked\n");
    fixture
}

#[tokio::test]
async fn resolves_binary_delete_add_and_rename_conflicts_without_touching_unrelated_changes() {
    for kind in ["binary", "delete", "add", "rename"] {
        let fixture = kind_of_conflict(kind).await;
        let shape = fixture.read(None).await.selected.unwrap().shape;
        assert_eq!(
            shape,
            match kind {
                "binary" => RepositoryConflictShape::BothModified,
                "delete" => RepositoryConflictShape::DeleteModify,
                "add" => RepositoryConflictShape::AddAdd,
                _ => RepositoryConflictShape::Rename,
            }
        );
        fixture.choose_all(Choice::Theirs).await;
        assert_eq!(fixture.unmerged().await, "", "{kind}");
        fixture.git(&["commit", "--quiet", "--no-edit"]).await;
        assert_eq!(fixture.repository.read("unrelated.txt"), "keep unstaged\n");
        assert_eq!(fixture.repository.read("note.txt"), "keep untracked\n");
        match kind {
            "binary" => assert_eq!(fixture.bytes("value.txt"), [0, 2]),
            "delete" => assert!(!fixture.path("value.txt").exists()),
            "add" => assert_eq!(fixture.bytes("added.txt"), b"feature\n"),
            _ => assert_eq!(
                fixture.git(&["ls-tree", "-r", "--name-only", "HEAD"]).await,
                "feature-name.txt\nunrelated.txt"
            ),
        }
    }
}

#[tokio::test]
async fn takes_ours_deletes_and_accepts_the_working_file() {
    let fixture = text_conflict().await;
    fixture.choose("value.txt", Choice::Ours).await.unwrap();
    assert_eq!(fixture.bytes("value.txt"), b"main\n");
    assert_eq!(fixture.git(&["show", ":value.txt"]).await, "main");

    let fixture = text_conflict().await;
    fixture.choose("value.txt", Choice::Delete).await.unwrap();
    assert!(!fixture.path("value.txt").exists());
    assert_eq!(fixture.git(&["ls-files"]).await, "unrelated.txt");

    let fixture = text_conflict().await;
    let error = fixture.choose("value.txt", Choice::Working).await.unwrap_err();
    assert_eq!(
        request_error(&error),
        "Resolve every conflict marker before staging this file."
    );
    fixture.repository.write("value.txt", "edited\r\nelsewhere");
    fixture.choose("value.txt", Choice::Working).await.unwrap();
    assert_eq!(fixture.bytes("value.txt"), b"edited\r\nelsewhere");
    assert_eq!(fixture.unmerged().await, "");

    // Binary content has no markers to look for.
    let fixture = kind_of_conflict("binary").await;
    fixture.choose("value.txt", Choice::Working).await.unwrap();
    assert_eq!(fixture.bytes("value.txt"), [0, 3]);

    let fixture = text_conflict().await;
    std::fs::remove_file(fixture.path("value.txt")).unwrap();
    let error = fixture.choose("value.txt", Choice::Working).await.unwrap_err();
    assert_eq!(
        request_error(&error),
        "Choose a source version or deletion for this unavailable worktree result."
    );
}

#[tokio::test]
async fn writes_the_chosen_bytes_with_their_line_endings_and_missing_final_newline() {
    for content in ["", "a\r\nb\nc", "no newline", "é😀\u{feff}\r", "\n\n"] {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        fixture
            .resolve("value.txt", &state.snapshot, edited(content))
            .await
            .unwrap();
        assert_eq!(fixture.bytes("value.txt"), content.as_bytes());
        assert_eq!(
            fixture
                .repository
                .try_git(&["show", ":value.txt"])
                .await
                .unwrap()
                .stdout,
            content.as_bytes()
        );
    }
    let fixture = merged("crlf.txt", b"base\r\n", b"main\r\nend", b"feature\r\nend").await;
    let selected = fixture.read(Some("crlf.txt")).await.selected.unwrap();
    assert_eq!(selected.theirs.content, "feature\r\nend");
    fixture.choose("crlf.txt", Choice::Theirs).await.unwrap();
    assert_eq!(fixture.bytes("crlf.txt"), b"feature\r\nend");
}

#[tokio::test]
async fn rejects_a_same_size_external_binary_edit_after_the_selected_source_was_reviewed() {
    let fixture = kind_of_conflict("binary").await;
    let state = fixture.read(Some("value.txt")).await;
    fixture.repository.write("value.txt", [0, 9]);
    let error = fixture
        .resolve("value.txt", &state.snapshot, chosen(Choice::Theirs))
        .await
        .unwrap_err();
    assert_stale(&error);
    assert_eq!(fixture.bytes("value.txt"), [0, 9]);
}

#[tokio::test]
async fn rejects_an_external_text_edit_for_every_resolution() {
    let fixture = text_conflict().await;
    let state = fixture.read(None).await;
    fixture.repository.write("value.txt", "external edit\n");
    for resolution in [
        edited("reviewed\r\n"),
        chosen(Choice::Ours),
        chosen(Choice::Theirs),
        chosen(Choice::Delete),
        chosen(Choice::Working),
    ] {
        let error = fixture
            .resolve("value.txt", &state.snapshot, resolution)
            .await
            .unwrap_err();
        assert_stale(&error);
    }
    assert_eq!(fixture.bytes("value.txt"), b"external edit\n");
    assert_ne!(fixture.unmerged().await, "");
}

#[tokio::test]
async fn rejects_a_changed_head_while_the_conflict_stages_and_content_still_match() {
    let fixture = text_conflict().await;
    let state = fixture.read(Some("value.txt")).await;
    let parent = fixture.git(&["rev-parse", "HEAD^"]).await;
    fixture.git(&["update-ref", "refs/heads/main", &parent]).await;
    let error = fixture
        .resolve("value.txt", &state.snapshot, chosen(Choice::Ours))
        .await
        .unwrap_err();
    assert_stale(&error);
    assert_ne!(fixture.unmerged().await, "");
}

#[tokio::test]
async fn refuses_a_file_that_was_resolved_elsewhere() {
    let fixture = text_conflict().await;
    let state = fixture.read(None).await;
    fixture.repository.write("value.txt", "resolved elsewhere\n");
    fixture.git(&["add", "value.txt"]).await;
    let error = fixture
        .resolve("value.txt", &state.snapshot, edited("late\n"))
        .await
        .unwrap_err();
    assert_eq!(
        request_error(&error),
        "That file is no longer conflicted. Refresh Local Changes."
    );
    assert_eq!(fixture.bytes("value.txt"), b"resolved elsewhere\n");
}

#[tokio::test]
async fn restores_the_unmerged_result_when_staging_is_cancelled() {
    let fixture = text_conflict().await;
    let (entered, started) = tokio::sync::oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let runner = Intercepted {
        inner: Arc::clone(&fixture.repository.runner),
        hook: move |args: Vec<String>, options: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
            let entered = Arc::clone(&entered);
            Box::pin(async move {
                let token = options.cancel.filter(|_| args[0] == "add")?;
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                token.cancelled().await;
                Some(Err(GitError::Cancelled.into()))
            })
        },
    };
    let state = fixture.read(Some("value.txt")).await;
    let token = CancellationToken::new();
    let resolution = fixture.resolve_with(
        &runner,
        "value.txt",
        &state.snapshot,
        edited("reviewed resolution\n"),
        Some(token.clone()),
    );
    let (result, ()) = tokio::join!(resolution, async {
        started.await.unwrap();
        assert_eq!(fixture.bytes("value.txt"), b"reviewed resolution\n");
        token.cancel();
    });
    assert!(result.unwrap_err().is_cancelled());
    assert_eq!(fixture.repository.read("value.txt"), MARKED);
    assert_ne!(fixture.unmerged().await, "");
    fixture.assert_no_temporary_files();
}

#[tokio::test]
async fn a_request_cancelled_before_the_write_changes_nothing() {
    let fixture = text_conflict().await;
    let state = fixture.read(None).await;
    let token = CancellationToken::new();
    token.cancel();
    for resolution in [edited("resolved\n"), chosen(Choice::Ours), chosen(Choice::Delete)] {
        let error = fixture
            .resolve_with(
                &*fixture.repository.runner,
                "value.txt",
                &state.snapshot,
                resolution,
                Some(token.clone()),
            )
            .await
            .unwrap_err();
        assert!(error.is_cancelled(), "{error:?}");
    }
    assert_eq!(fixture.repository.read("value.txt"), MARKED);
    assert_ne!(fixture.unmerged().await, "");
}

#[tokio::test]
async fn a_failed_staging_keeps_what_another_program_wrote_meanwhile() {
    let fixture = text_conflict().await;
    let state = fixture.read(None).await;
    let edited_path = fixture.path("value.txt");
    let runner = Intercepted {
        inner: Arc::clone(&fixture.repository.runner),
        hook: move |args: Vec<String>, _| -> BoxFuture<'static, Option<Result<CommandResult>>> {
            let edited_path = edited_path.clone();
            Box::pin(async move {
                if args[0] != "add" {
                    return None;
                }
                std::fs::write(edited_path, "edited while a filter ran\n").unwrap();
                Some(Err(GitError::Timeout.into()))
            })
        },
    };
    let error = fixture
        .resolve_with(&runner, "value.txt", &state.snapshot, edited("resolved\n"), None)
        .await
        .unwrap_err();
    assert!(error.is_timeout());
    assert_eq!(fixture.bytes("value.txt"), b"edited while a filter ran\n");
}

#[tokio::test]
async fn markers_do_not_return_when_the_stopped_process_had_already_staged_the_file() {
    for resolution in [edited("resolved\n"), chosen(Choice::Theirs)] {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        let inner = Arc::clone(&fixture.repository.runner);
        let runner = Intercepted {
            inner: Arc::clone(&inner),
            hook: move |args: Vec<String>, options: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
                let inner = Arc::clone(&inner);
                Box::pin(async move {
                    if args[0] != "add" && args[0] != "update-index" {
                        return None;
                    }
                    inner.run(&args, options).await.unwrap();
                    Some(Err(GitError::Cancelled.into()))
                })
            },
        };
        let error = fixture
            .resolve_with(&runner, "value.txt", &state.snapshot, resolution.clone(), None)
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
        assert_eq!(fixture.unmerged().await, "");
        let expected: &[u8] = match resolution {
            RepositoryConflictResolution::Content(_) => b"resolved\n",
            RepositoryConflictResolution::Choice(_) => b"feature\n",
        };
        assert_eq!(fixture.bytes("value.txt"), expected);
    }
}

#[tokio::test]
async fn a_locked_index_restores_the_working_file_after_every_resolution() {
    for resolution in [edited("resolved\n"), chosen(Choice::Theirs), chosen(Choice::Delete)] {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        std::fs::write(fixture.git_dir.join("index.lock"), "external lock").unwrap();
        let error = fixture
            .resolve("value.txt", &state.snapshot, resolution.clone())
            .await
            .unwrap_err();
        if matches!(resolution, RepositoryConflictResolution::Content(_)) {
            assert_eq!(
                request_error(&error),
                "Git could not stage the resolved conflict. Review the file and try again."
            );
        } else {
            assert!(error.is_git_command(), "{error:?}");
        }
        assert_eq!(fixture.repository.read("value.txt"), MARKED);
        assert_ne!(fixture.unmerged().await, "");
        fixture.assert_no_temporary_files();
    }
}

#[tokio::test]
async fn resolves_text_backed_symlinks_without_symbolic_link_support() {
    for locked in [false, true] {
        let fixture = Fixture::new().await;
        fixture.git(&["config", "core.symlinks", "false"]).await;
        let ids = fixture
            .stage_blobs("link", "120000", &[b"base", b"ours", b"target with spaces"])
            .await;
        fixture.repository.write("link", "ours");
        let state = fixture.read(Some("link")).await;
        assert_eq!(state.selected.unwrap().shape, RepositoryConflictShape::Symlink);
        let lock = fixture.git_dir.join("index.lock");
        if locked {
            std::fs::write(&lock, "external lock").unwrap();
        }
        let result = fixture.resolve("link", &state.snapshot, chosen(Choice::Theirs)).await;
        if locked {
            assert!(result.is_err());
            assert_eq!(fixture.bytes("link"), b"ours");
            assert_eq!(std::fs::read_to_string(&lock).unwrap(), "external lock");
            assert!(fixture.unmerged().await.contains(&format!("120000 {} 3", ids[2])));
        } else {
            assert_eq!(result.unwrap().conflicted_count, 0);
            assert!(std::fs::symlink_metadata(fixture.path("link")).unwrap().is_file());
            assert_eq!(fixture.bytes("link"), b"target with spaces");
            let staged = fixture.git(&["ls-files", "--stage"]).await;
            assert!(staged.contains(&format!("120000 {} 0", ids[2])), "{staged}");
            assert_eq!(fixture.git(&["diff", "--name-only"]).await, "");
        }
    }
}

#[tokio::test]
async fn selects_a_conflicted_submodule_gitlink_without_changing_its_dirty_checkout() {
    for choice in [Choice::Theirs, Choice::Working, Choice::Delete] {
        let child = TempRepo::init().await;
        let base = child.commit_file("file.txt", "base\n", "Base").await;
        child.git(&["checkout", "--quiet", "-b", "side"]).await;
        let theirs = child.commit_file("file.txt", "side\n", "Side").await;
        child.git(&["checkout", "--quiet", "main"]).await;
        let ours = child.commit_file("file.txt", "main\n", "Main").await;

        let fixture = Fixture::new().await;
        let url = child.path.to_str().unwrap();
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            url,
            "module",
        ];
        fixture.git(&add).await;
        let module = fixture.path("module");
        let checkout = |commit: String| {
            let (repository, module) = (&fixture.repository, &module);
            async move { repository.git_in(module, &["checkout", "--quiet", &commit]).await }
        };
        checkout(base).await;
        fixture.commit("Submodule base").await;
        fixture.git(&["checkout", "--quiet", "-b", "feature"]).await;
        checkout(theirs.clone()).await;
        fixture.commit("Submodule feature").await;
        fixture.git(&["checkout", "--quiet", "main"]).await;
        checkout(ours.clone()).await;
        fixture.commit("Submodule main").await;
        fixture.stops(&["merge", "--no-edit", "feature"]).await;
        fixture.repository.write("module/file.txt", "keep child work\n");

        let state = fixture.read(Some("module")).await;
        let selected = state.selected.as_ref().unwrap();
        assert_eq!(selected.kind, RepositoryConflictKind::Submodule);
        assert_eq!(selected.shape, RepositoryConflictShape::Submodule);
        assert_eq!(selected.working_commit_id.as_ref(), Some(&ours));
        fixture
            .resolve("module", &state.snapshot, chosen(choice))
            .await
            .unwrap();
        let staged = fixture.git(&["ls-files", "--stage", "module"]).await;
        match choice {
            Choice::Theirs => assert!(staged.contains(&format!("160000 {theirs} 0")), "{staged}"),
            Choice::Working => assert!(staged.contains(&format!("160000 {ours} 0")), "{staged}"),
            _ => assert_eq!(staged, ""),
        }
        assert_eq!(fixture.repository.git_in(&module, &["rev-parse", "HEAD"]).await, ours);
        assert_eq!(fixture.repository.read("module/file.txt"), "keep child work\n");
    }
}

#[tokio::test]
async fn an_uninitialized_submodule_has_no_working_commit() {
    let fixture = Fixture::new().await;
    let head = fixture.repository.head().await;
    fixture
        .write_index(format!("160000 {head} 2\tmodule\0").into_bytes())
        .await;
    std::fs::create_dir(fixture.path("module")).unwrap();
    let selected = fixture.read(Some("module")).await.selected.unwrap();
    assert_eq!(selected.working_commit_id, None);
    let error = fixture.choose("module", Choice::Working).await.unwrap_err();
    assert_eq!(
        request_error(&error),
        "Initialize this submodule before selecting its checked-out commit."
    );
}

#[tokio::test]
async fn resolving_a_stash_conflict_ends_the_application_unless_it_followed_a_checkout() {
    for from_checkout in [false, true] {
        let fixture = Fixture::new().await;
        fixture.repository.write("value.txt", "saved\n");
        fixture.git(&["stash", "push", "-m", "Saved value"]).await;
        fixture.repository.write("value.txt", "main\n");
        fixture.commit("Main value").await;
        let stash = fixture.git(&["rev-parse", "refs/stash"]).await;
        let origin = StashCheckoutOrigin {
            branch: String::from("other"),
            commit: fixture.repository.head().await,
        };
        begin_stash_application(
            &*fixture.repository.runner,
            &fixture.repository.path,
            &fixture.git_dir,
            &stash,
            from_checkout.then_some(origin),
        )
        .await
        .unwrap();
        fixture.stops(&["stash", "apply"]).await;
        let state = fixture.read(None).await;
        assert_eq!(state.operation, RepositoryConflictOperation::Stash);
        assert_eq!(state.theirs_label, "Stashed changes");
        let resolved = fixture.choose("value.txt", Choice::Theirs).await.unwrap();
        assert_eq!(resolved.operation, RepositoryConflictOperation::Stash);
        assert_eq!(resolved.conflicted_count, 0);
        assert_eq!(fixture.bytes("value.txt"), b"saved\n");
        assert_eq!(fixture.git_dir.join(STASH_APPLICATION_FILE).exists(), from_checkout);
    }
}

#[tokio::test]
async fn bounds_what_the_editor_shows_and_accepts() {
    let large = vec![b'x'; CONTENT_LIMIT + 1];
    let fixture = merged("large.txt", b"base\n", &large, b"feature\n").await;
    let state = fixture.read(Some("large.txt")).await;
    let selected = state.selected.unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
    for side in [&selected.ours, &selected.result] {
        assert_eq!(side.state, RepositoryConflictContentState::TooLarge);
        assert_eq!(side.content, "");
        assert!(side.byte_length.unwrap() > CONTENT_LIMIT as u64);
    }
    let refusals = selected.refusals.unwrap();
    assert_eq!((refusals.ours, refusals.theirs, refusals.delete), (None, None, None));
    // Git merged it like any text, and a merge tool can be given it.
    assert_eq!(refusals.tool, None);
    assert_eq!(refusals.working.as_deref(), Some(MARKERS_REMAIN));
    let error = fixture.choose("large.txt", Choice::Working).await.unwrap_err();
    assert_eq!(request_error(&error), MARKERS_REMAIN);
    fixture.choose("large.txt", Choice::Ours).await.unwrap();
    assert_eq!(fixture.bytes("large.txt"), large);
    let fixture = merged("large.txt", b"base\n", &large, b"feature\n").await;
    let merge = [large.as_slice(), b"\nfeature\n"].concat();
    std::fs::write(fixture.path("large.txt"), &merge).unwrap();
    assert_eq!(fixture.read(None).await.selected.unwrap().refusals, None);
    fixture.choose("large.txt", Choice::Working).await.unwrap();
    assert_eq!(fixture.bytes("large.txt"), merge);
    assert_eq!(fixture.unmerged().await, "");

    // At the limit in UTF-16 units and over it in bytes.
    let fixture = text_conflict().await;
    let state = fixture.read(None).await;
    let error = fixture
        .resolve("value.txt", &state.snapshot, edited(&"é".repeat(CONTENT_LIMIT / 2 + 1)))
        .await
        .unwrap_err();
    assert_eq!(
        request_error(&error),
        "The resolved file is too large for the built-in conflict helper."
    );
    let exact = "y".repeat(CONTENT_LIMIT);
    fixture
        .resolve("value.txt", &state.snapshot, edited(&exact))
        .await
        .unwrap();
    assert_eq!(fixture.repository.read("value.txt"), exact);

    let fixture = text_conflict().await;
    std::fs::File::create(fixture.path("value.txt"))
        .unwrap()
        .set_len(READ_OUTPUT_LIMIT as u64 + 1)
        .unwrap();
    let too_large = "Use an external tool for worktree conflict files larger than 8 MiB.";
    let refusals = fixture.read(None).await.selected.unwrap().refusals.unwrap();
    assert_eq!(refusals.theirs.as_deref(), Some(too_large));
    let error = fixture.choose("value.txt", Choice::Theirs).await.unwrap_err();
    assert_eq!(request_error(&error), too_large);

    // A side that is too large is refused; the other one is not.
    let fixture = merged("huge.bin", b"base\0", &vec![0; READ_OUTPUT_LIMIT + 1], b"feature\0").await;
    std::fs::write(fixture.path("huge.bin"), b"small\0").unwrap();
    let refusals = fixture.read(None).await.selected.unwrap().refusals.unwrap();
    assert_eq!(refusals.ours.as_deref(), Some(SOURCE_TOO_LARGE));
    assert_eq!((refusals.theirs, refusals.delete, refusals.working), (None, None, None));
    assert_eq!(refusals.tool.as_deref(), Some(TOOL_BINARY));
    let error = fixture.choose("huge.bin", Choice::Ours).await.unwrap_err();
    assert_eq!(request_error(&error), SOURCE_TOO_LARGE);
}

#[tokio::test]
async fn text_that_is_not_utf_8_is_not_edited_here_and_a_merge_tool_can_be_given_it() {
    let fixture = merged("latin1.txt", b"\xe9\n", b"\xe8\n", b"\xe7\n").await;
    let selected = fixture.read(Some("latin1.txt")).await.selected.unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Binary);
    assert_eq!(selected.ours.message.as_deref(), Some(NOT_UTF8_CONTENT));
    // Git merged it: its markers are in the file, and it cannot be taken before they are gone.
    let refusals = selected.refusals.unwrap();
    assert_eq!((refusals.tool, refusals.ours), (None, None));
    assert_eq!(refusals.working.as_deref(), Some(MARKERS_REMAIN));
    let error = fixture.choose("latin1.txt", Choice::Working).await.unwrap_err();
    assert_eq!(request_error(&error), MARKERS_REMAIN);
    std::fs::write(fixture.path("latin1.txt"), b"\xe8\xe7\n=======\n").unwrap();
    let selected = fixture.read(Some("latin1.txt")).await.selected.unwrap();
    assert_eq!(selected.refusals, None);
    fixture.choose("latin1.txt", Choice::Working).await.unwrap();
    assert_eq!(fixture.bytes("latin1.txt"), b"\xe8\xe7\n=======\n");

    let fixture = merged("latin1.txt", b"\xe9\n", b"\xe8\n", b"\xe7\n").await;
    fixture.choose("latin1.txt", Choice::Theirs).await.unwrap();
    assert_eq!(fixture.bytes("latin1.txt"), b"\xe7\n");
}

/// A merge tool gets files: only what is no file, or nothing a person can merge, is kept from it, and
/// each says why.
#[tokio::test]
async fn says_why_a_merge_tool_cannot_be_given_a_conflict() {
    let fixture = kind_of_conflict("binary").await;
    let tool = |selected: Option<RepositoryConflictFile>| selected.unwrap().refusals.and_then(|refusals| refusals.tool);
    assert_eq!(tool(fixture.read(None).await.selected).as_deref(), Some(TOOL_BINARY));

    let fixture = text_conflict().await;
    assert_eq!(tool(fixture.read(None).await.selected), None);
    std::fs::remove_file(fixture.path("value.txt")).unwrap();
    assert_eq!(
        tool(fixture.read(None).await.selected).as_deref(),
        Some(TOOL_NO_WORKING_FILE)
    );

    let fixture = text_conflict().await;
    let blob = fixture.git(&["rev-parse", "HEAD:value.txt"]).await;
    let head = fixture.repository.head().await;
    for (mode, id, refusal) in [("120000", &blob, TOOL_LINK), ("160000", &head, TOOL_SUBMODULE)] {
        fixture
            .write_index(format!("{mode} {id} 2\tother\0{mode} {id} 3\tother\0").into_bytes())
            .await;
        let state = fixture.read(Some("other")).await;
        sample("repositoryConflictStateSchema", &state);
        assert_eq!(tool(state.selected).as_deref(), Some(refusal), "{mode}");
    }

    // The size of a version is known without reading it.
    let fixture = text_conflict().await;
    std::fs::File::create(fixture.path("value.txt"))
        .unwrap()
        .set_len(TOOL_LIMIT + 1)
        .unwrap();
    assert_eq!(tool(fixture.read(None).await.selected).as_deref(), Some(TOOL_TOO_LARGE));
}

#[tokio::test]
async fn a_blob_that_cannot_be_read_makes_its_side_unavailable() {
    let fixture = Fixture::new().await;
    fixture
        .write_index(format!("100644 {} 2\tlost.txt\0", "1".repeat(40)).into_bytes())
        .await;
    fixture.repository.write("lost.txt", "work\n");
    let selected = fixture.read(Some("lost.txt")).await.selected.unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
    assert_eq!(selected.ours.state, RepositoryConflictContentState::Unavailable);
    assert_eq!(
        selected.ours.message.as_deref(),
        Some("The staged conflict blob could not be read.")
    );
    assert!(fixture
        .choose("lost.txt", Choice::Ours)
        .await
        .unwrap_err()
        .is_git_command());
    assert_eq!(fixture.bytes("lost.txt"), b"work\n");
}

#[tokio::test]
async fn a_directory_at_the_path_is_never_replaced() {
    let fixture = text_conflict().await;
    std::fs::remove_file(fixture.path("value.txt")).unwrap();
    fixture.repository.write("value.txt/keep", "work\n");
    let state = fixture.read(None).await;
    sample("repositoryConflictStateSchema", &state);
    let selected = state.selected.unwrap();
    assert_eq!(
        selected.result.message.as_deref(),
        Some("The conflicted worktree file is missing.")
    );
    // The refusal is known before anything is tried.
    let occupied = Some("A directory occupies this path. Move its contents before resolving this entry.");
    let refusals = selected.refusals.unwrap();
    assert_eq!(refusals.ours.as_deref(), occupied);
    assert_eq!(refusals.theirs.as_deref(), occupied);
    assert_eq!(refusals.delete.as_deref(), occupied);
    assert!(refusals.working.unwrap().starts_with("Choose a source version"));
    for choice in [Choice::Theirs, Choice::Delete] {
        let error = fixture.choose("value.txt", choice).await.unwrap_err();
        assert_eq!(
            request_error(&error),
            "A directory occupies this path. Move its contents before resolving this entry."
        );
    }
    assert_eq!(fixture.repository.read("value.txt/keep"), "work\n");
}

#[tokio::test]
async fn a_region_past_the_line_limit_of_the_response_only_makes_its_own_file_too_large_to_edit() {
    let lines = "x\n".repeat(LINE_LIMIT as usize);
    let version = |last: &str| format!("{lines}{last}\n").into_bytes();
    let fixture = Fixture::new().await;
    fixture.repository.write("long.txt", version("base"));
    fixture.commit("Versions").await;
    let change = |repository: &TempRepo, text: &str| {
        repository.write("long.txt", version(text));
        repository.write("value.txt", format!("{text}\n"));
    };
    diverge(&fixture, &|repository| change(repository, "feature"), &|repository| {
        change(repository, "main")
    })
    .await;
    fixture.stops(&["merge", "--no-edit", "feature"]).await;

    let state = fixture.read(None).await;
    assert_eq!(state.files.len(), 2);
    let selected = state.selected.as_ref().unwrap();
    assert_eq!(selected.path, "long.txt");
    assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
    assert_eq!(selected.unresolved_regions, Some(0));
    assert!(selected.regions.is_empty());
    assert_eq!(selected.result.state, RepositoryConflictContentState::TooLarge);
    assert_eq!(selected.result.content, "");
    assert_eq!(
        selected.result.byte_length,
        Some(fixture.bytes("long.txt").len() as u64)
    );
    // The sides themselves can still be shown.
    assert_eq!(selected.ours.content.as_bytes(), version("main"));
    let error = fixture
        .resolve("long.txt", &state.snapshot, edited("resolved\n"))
        .await
        .unwrap_err();
    assert!(request_error(&error).contains("not a bounded text file"));
    let other = fixture.read(Some("value.txt")).await.selected.unwrap();
    assert_eq!(other.kind, RepositoryConflictKind::Text);

    let next = fixture
        .resolve("long.txt", &state.snapshot, chosen(Choice::Theirs))
        .await
        .unwrap();
    assert_eq!(next.selected.unwrap().path, "value.txt");
    assert_eq!(fixture.bytes("long.txt"), version("feature"));

    // The last region that fits: its closing marker is line 100,000.
    let lines = "x\n".repeat(LINE_LIMIT as usize - 5);
    let version = |last: &str| format!("{lines}{last}\n").into_bytes();
    let fixture = merged("long.txt", &version("base"), &version("main"), &version("feature")).await;
    let selected = fixture.read(None).await.selected.unwrap();
    assert_eq!(selected.kind, RepositoryConflictKind::Text);
    assert_eq!(selected.regions[0].end_line, LINE_LIMIT);
}

/// Runs the hook's action when the resolution stages, and then fails that step.
fn failing_to_stage<A>(fixture: &Fixture, action: A) -> impl GitRun
where
    A: Fn() + Clone + Send + Sync + 'static,
{
    Intercepted {
        inner: Arc::clone(&fixture.repository.runner),
        hook: move |args: Vec<String>, _: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
            let action = action.clone();
            Box::pin(async move {
                if args[0] != "update-index" {
                    return None;
                }
                action();
                Some(Err(GitError::Timeout.into()))
            })
        },
    }
}

#[tokio::test]
async fn a_staged_resolution_succeeds_when_the_state_after_it_cannot_be_read() {
    for resolution in [edited("resolved\n"), chosen(Choice::Theirs), chosen(Choice::Delete)] {
        let fixture = text_conflict().await;
        fixture
            .stage_blobs("other.txt", "100644", &[b"base\n", b"ours\n", b"theirs\n"])
            .await;
        let state = fixture.read(Some("value.txt")).await;
        // Git stops answering as soon as the resolution is in the index.
        let inner = Arc::clone(&fixture.repository.runner);
        let staged = Arc::new(Mutex::new(false));
        let runner = Intercepted {
            inner: Arc::clone(&inner),
            hook: move |args: Vec<String>, options: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
                let (inner, staged) = (Arc::clone(&inner), Arc::clone(&staged));
                Box::pin(async move {
                    if *staged.lock().unwrap() {
                        return Some(Err(GitError::Timeout.into()));
                    }
                    if args[0] != "add" && args[0] != "update-index" {
                        return None;
                    }
                    let result = inner.run(&args, options).await;
                    *staged.lock().unwrap() = true;
                    Some(result)
                })
            },
        };
        let after = fixture
            .resolve_with(&runner, "value.txt", &state.snapshot, resolution, None)
            .await
            .unwrap();
        assert_eq!(after.conflicted_count, 1);
        assert_eq!(after.selected, None);
        assert_eq!(after.files.len(), 1);
        assert_eq!(after.files[0].path, "other.txt");
        assert!(!fixture.unmerged().await.contains("value.txt"));
        let error = fixture
            .resolve("other.txt", &after.snapshot, chosen(Choice::Ours))
            .await
            .unwrap_err();
        assert_stale(&error);
    }
}

#[tokio::test]
async fn a_side_that_git_does_not_deliver_in_time_is_unavailable() {
    let fixture = text_conflict().await;
    let runner = Intercepted {
        inner: Arc::clone(&fixture.repository.runner),
        hook: |args: Vec<String>, _: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
            Box::pin(async move { (args[0] == "cat-file").then(|| Err(GitError::Timeout.into())) })
        },
    };
    let state = read_conflict_state(&runner, &fixture.context(), None).await.unwrap();
    let selected = state.selected.unwrap();
    assert_eq!(selected.ours.state, RepositoryConflictContentState::Unavailable);
    assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
    assert_eq!(selected.result.content, MARKED);
}

#[tokio::test]
async fn a_failed_choice_keeps_what_another_program_wrote_meanwhile() {
    for choice in [Choice::Ours, Choice::Theirs, Choice::Delete] {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        let path = fixture.path("value.txt");
        let runner = failing_to_stage(&fixture, move || std::fs::write(&path, "edited meanwhile\n").unwrap());
        let error = fixture
            .resolve_with(&runner, "value.txt", &state.snapshot, chosen(choice), None)
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        assert_eq!(fixture.bytes("value.txt"), b"edited meanwhile\n");
        assert_ne!(fixture.unmerged().await, "");

        // Removing the file is an edit too, unless the resolution removed it itself.
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        let path = fixture.path("value.txt");
        let runner = failing_to_stage(&fixture, move || drop(std::fs::remove_file(&path)));
        let failed = fixture
            .resolve_with(&runner, "value.txt", &state.snapshot, chosen(choice), None)
            .await;
        assert!(failed.is_err());
        assert_eq!(fixture.path("value.txt").exists(), choice == Choice::Delete);
    }
}

#[tokio::test]
async fn a_name_too_long_for_the_response_is_listed_but_not_resolved() {
    // The cut never leaves an invalid path behind.
    for end in ["/more", "/../more", "//more"] {
        for cut in 0..4 {
            let name = format!("{}{end}", "n".repeat(PATH_LIMIT - cut));
            let group = ConflictGroup::new(name.as_bytes());
            assert!(group.unaddressable.is_some());
            assert!(!group.path.is_empty() && is_revision_path(&group.path), "{cut} {end}");
        }
    }
    let id = "a".repeat(40);
    let name = "n".repeat(PATH_LIMIT);
    let output = format!("100644 {id} 2\t{name}\0100644 {id} 2\t{name}/more\0100644 {id} 3\t{name}/more\0");
    let groups = parse_unmerged_groups(output.as_bytes()).unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups
        .iter()
        .all(|group| group.path == name && is_revision_path(&group.path)));
    assert_eq!(groups[0].unaddressable, None);
    assert_eq!(groups[1].unaddressable, Some(Unaddressable::TooLong));
    assert_eq!(find_addressable(&groups, &name).unwrap().stages.len(), 1);
}

const NOT_NORMALIZED: &str =
    "This file's path is not valid, so it cannot be resolved here. Resolve it with Git itself.";

#[tokio::test]
async fn paths_that_leave_the_working_tree_are_listed_but_refused() {
    let fixture = Fixture::new().await;
    let outside = fixture.repository.sibling("outside.txt");
    std::fs::write(&outside, "outside\n").unwrap();
    let object = fixture.git(&["rev-parse", "HEAD:value.txt"]).await;
    std::fs::remove_file(fixture.path("unrelated.txt")).unwrap();
    let config = std::fs::read(fixture.git_dir.join("config")).unwrap();
    // Git does not create such an index, but a hostile repository can contain one.
    for (path, shown, message) in [
        ("../outside.txt", "\u{fffd}/outside.txt", NOT_NORMALIZED),
        ("a/../../outside.txt", "a/\u{fffd}/\u{fffd}/outside.txt", NOT_NORMALIZED),
        ("/etc/passwd", "\u{fffd}/etc/passwd", NOT_NORMALIZED),
        ("./value.txt", "\u{fffd}/value.txt", NOT_NORMALIZED),
        ("a//b", "a/\u{fffd}/b", NOT_NORMALIZED),
        ("a/", "a/\u{fffd}", NOT_NORMALIZED),
        ("..", "\u{fffd}", NOT_NORMALIZED),
        (".git/config", ".git/config", "The conflict path is not valid."),
        (
            "sub/.GIT/hooks/pre-commit",
            "sub/.GIT/hooks/pre-commit",
            "The conflict path is not valid.",
        ),
    ] {
        let error = checked_worktree_path(&fixture.repository.path, path, true)
            .await
            .unwrap_err();
        assert_eq!(request_error(&error), "The conflict path is not valid.", "{path}");

        let output = format!("100644 {object} 2\t{path}\0100644 {object} 3\tvalue.txt\0").into_bytes();
        let runner = Intercepted {
            inner: Arc::clone(&fixture.repository.runner),
            hook: move |args: Vec<String>, _| -> BoxFuture<'static, Option<Result<CommandResult>>> {
                let stdout = output.clone();
                Box::pin(async move {
                    assert!(!["add", "update-index"].contains(&args[0].as_str()), "{args:?}");
                    (args[0] == "ls-files").then(|| {
                        Ok(CommandResult {
                            stdout,
                            ..CommandResult::default()
                        })
                    })
                })
            },
        };
        // The other file is still there to work on.
        let state = read_conflict_state(&runner, &fixture.context(), None).await.unwrap();
        sample("repositoryConflictStateSchema", &state);
        assert_eq!(state.selected.unwrap().path, "value.txt", "{path}");
        assert!(state.files.iter().any(|file| file.path == shown), "{path}");
        let state = read_conflict_state(&runner, &fixture.context(), Some(shown))
            .await
            .unwrap();
        sample("repositoryConflictStateSchema", &state);
        let selected = state.selected.as_ref().unwrap();
        let result = &selected.result;
        assert_eq!(result.state, RepositoryConflictContentState::Unavailable);
        assert_eq!(result.message.as_deref(), Some(message));
        let refusals = selected.refusals.as_ref().unwrap();
        for refusal in [
            &refusals.ours,
            &refusals.theirs,
            &refusals.delete,
            &refusals.working,
            &refusals.tool,
        ] {
            assert_eq!(refusal.as_deref(), Some(message));
        }
        for resolution in [
            edited("x\n"),
            chosen(Choice::Ours),
            chosen(Choice::Delete),
            chosen(Choice::Working),
        ] {
            let error = fixture
                .resolve_with(&runner, shown, &state.snapshot, resolution, None)
                .await
                .unwrap_err();
            assert_eq!(request_error(&error), message, "{path}");
        }
    }
    assert_eq!(std::fs::read(fixture.git_dir.join("config")).unwrap(), config);
    assert!(!fixture.path("a").exists());
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "outside\n");
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    fn permissions(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set_permissions(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[tokio::test]
    async fn preserves_raw_symbolic_link_target_bytes_when_selecting_a_conflict_source() {
        for (choice, target) in [(Choice::Theirs, b"b\xfe"), (Choice::Ours, b"a\xff")] {
            let fixture = Fixture::new().await;
            let ids = fixture
                .stage_blobs("link", "120000", &[b"base", b"a\xff", b"b\xfe"])
                .await;
            symlink(OsStr::from_bytes(b"a\xff"), fixture.path("link")).unwrap();
            let state = fixture.read(Some("link")).await;
            let selected = state.selected.as_ref().unwrap();
            assert_eq!(selected.shape, RepositoryConflictShape::Symlink);
            assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
            fixture.resolve("link", &state.snapshot, chosen(choice)).await.unwrap();
            let link = std::fs::read_link(fixture.path("link")).unwrap();
            assert_eq!(link.as_os_str().as_bytes(), target);
            let id = if choice == Choice::Theirs { &ids[2] } else { &ids[1] };
            let staged = fixture.git(&["ls-files", "--stage", "link"]).await;
            assert!(staged.contains(&format!("120000 {id} 0")), "{staged}");
        }
    }

    #[tokio::test]
    async fn a_failed_staging_restores_the_symbolic_link() {
        for choice in [Choice::Theirs, Choice::Delete] {
            let fixture = Fixture::new().await;
            fixture
                .stage_blobs("link", "120000", &[b"base", b"a\xff", b"b\xfe"])
                .await;
            symlink(OsStr::from_bytes(b"a\xff"), fixture.path("link")).unwrap();
            let state = fixture.read(Some("link")).await;
            std::fs::write(fixture.git_dir.join("index.lock"), "").unwrap();
            assert!(fixture.resolve("link", &state.snapshot, chosen(choice)).await.is_err());
            let link = std::fs::read_link(fixture.path("link")).unwrap();
            assert_eq!(link.as_os_str().as_bytes(), b"a\xff");
        }
    }

    #[tokio::test]
    async fn a_link_planted_at_the_conflicted_path_is_never_followed() {
        let fixture = text_conflict().await;
        let outside = fixture.repository.sibling("outside.txt");
        // The same content as the conflicted file: only the kind of the entry gives it away.
        std::fs::write(&outside, MARKED).unwrap();
        let before = fixture.read(None).await;
        std::fs::remove_file(fixture.path("value.txt")).unwrap();
        symlink(&outside, fixture.path("value.txt")).unwrap();
        for resolution in [edited("resolved\n"), chosen(Choice::Theirs), chosen(Choice::Working)] {
            let error = fixture
                .resolve("value.txt", &before.snapshot, resolution)
                .await
                .unwrap_err();
            assert_stale(&error);
        }

        // Seen by the user, it can be replaced or removed, but not edited or read through.
        let state = fixture.read(None).await;
        assert_eq!(state.selected.as_ref().unwrap().result.content, "");
        let error = fixture
            .resolve("value.txt", &state.snapshot, edited("resolved\n"))
            .await
            .unwrap_err();
        assert!(request_error(&error).contains("not a bounded text file"));
        fixture
            .resolve("value.txt", &state.snapshot, chosen(Choice::Theirs))
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(fixture.path("value.txt")).unwrap().is_file());
        assert_eq!(fixture.bytes("value.txt"), b"feature\n");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), MARKED);
    }

    #[tokio::test]
    async fn a_changed_link_target_is_a_changed_conflict() {
        let fixture = Fixture::new().await;
        fixture
            .stage_blobs("link", "120000", &[b"base", b"ours", b"them"])
            .await;
        symlink("ours", fixture.path("link")).unwrap();
        let state = fixture.read(Some("link")).await;
        std::fs::remove_file(fixture.path("link")).unwrap();
        symlink("mine", fixture.path("link")).unwrap();
        let error = fixture
            .resolve("link", &state.snapshot, chosen(Choice::Theirs))
            .await
            .unwrap_err();
        assert_stale(&error);
        assert_eq!(std::fs::read_link(fixture.path("link")).unwrap(), Path::new("mine"));
    }

    #[tokio::test]
    async fn a_name_with_line_breaks_is_resolved_like_any_other() {
        const NAME: &str = "a\nb\r\u{2028}c.txt";
        for (resolution, expected) in [
            (edited("resolved\r\n"), Some("resolved\r\n")),
            (chosen(Choice::Ours), Some("main\n")),
            (chosen(Choice::Theirs), Some("feature\n")),
            (chosen(Choice::Delete), None),
            (chosen(Choice::Working), Some("by hand\n")),
        ] {
            let fixture = merged(NAME, b"base\n", b"main\n", b"feature\n").await;
            // The parts of the name are files too, and stay as they are.
            fixture.repository.write("a", "a\n");
            fixture.repository.write("b", "b\n");
            if resolution == chosen(Choice::Working) {
                fixture.repository.write(NAME, "by hand\n");
            }
            let state = fixture.read(None).await;
            assert_eq!(state.files[0].path, NAME);
            assert_eq!(fixture.read(Some(NAME)).await, state);
            let selected = state.selected.as_ref().unwrap();
            assert_eq!(selected.kind, RepositoryConflictKind::Text);
            assert_eq!(selected.ours.content, "main\n");
            let resolved = fixture.resolve(NAME, &state.snapshot, resolution).await.unwrap();
            assert_eq!(resolved.conflicted_count, 0);
            let staged = fixture.repository.try_git(&["ls-files", "-z"]).await.unwrap().text();
            assert_eq!(staged.contains(&format!("{NAME}\0")), expected.is_some());
            assert_eq!(fixture.path(NAME).exists(), expected.is_some());
            if let Some(expected) = expected {
                assert_eq!(fixture.repository.read(NAME), expected);
                let object = fixture
                    .repository
                    .try_git(&["show", &format!(":{NAME}")])
                    .await
                    .unwrap();
                assert_eq!(object.text(), expected);
            }
            assert_eq!(
                (fixture.repository.read("a"), fixture.repository.read("b")),
                ("a\n".into(), "b\n".into())
            );
        }
    }

    #[tokio::test]
    async fn a_file_in_an_unsafe_place_is_listed_and_the_next_one_selected() {
        const LINKED: &str = "A parent of the conflict path is no longer a regular directory.";
        for (kind, message) in [
            ("link", LINKED),
            ("file", LINKED),
            ("unreadable", "The conflicted worktree file could not be read."),
        ] {
            let fixture = Fixture::new().await;
            let change = |repository: &TempRepo, text: &str| {
                for path in ["sub/first.txt", "value.txt", "zebra.txt"] {
                    repository.write(path, text);
                }
            };
            change(&fixture.repository, "base\n");
            fixture.commit("Files").await;
            diverge(&fixture, &|repository| change(repository, "feature\n"), &|repository| {
                change(repository, "main\n")
            })
            .await;
            fixture.stops(&["merge", "--no-edit", "feature"]).await;
            let state = fixture.read(Some("value.txt")).await;
            assert_eq!(state.files[0].path, "sub/first.txt");

            let outside = fixture.repository.sibling("outside");
            std::fs::create_dir(&outside).unwrap();
            std::fs::write(outside.join("first.txt"), MARKED).unwrap();
            if kind == "unreadable" {
                set_permissions(&fixture.path("sub/first.txt"), 0);
                if std::fs::read(fixture.path("sub/first.txt")).is_ok() {
                    continue; // The superuser reads everything.
                }
            } else {
                std::fs::remove_dir_all(fixture.path("sub")).unwrap();
                if kind == "link" {
                    symlink(&outside, fixture.path("sub")).unwrap();
                } else {
                    fixture.repository.write("sub", "a file\n");
                }
            }

            // The staged resolution is reported as done, with the next file that can be resolved.
            let next = fixture
                .resolve("value.txt", &state.snapshot, chosen(Choice::Theirs))
                .await
                .unwrap();
            assert_eq!(next.conflicted_count, 2);
            assert_eq!(next.selected.as_ref().unwrap().path, "zebra.txt");
            assert_eq!(fixture.read(None).await, next);

            // The file itself is described by its stages, and every resolution is refused.
            let state = fixture.read(Some("sub/first.txt")).await;
            let selected = state.selected.as_ref().unwrap();
            assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
            assert_eq!(selected.ours.content, "main\n");
            assert_eq!(selected.result.state, RepositoryConflictContentState::Unavailable);
            assert_eq!(selected.result.message.as_deref(), Some(message));
            for resolution in [
                edited("resolved\n"),
                chosen(Choice::Ours),
                chosen(Choice::Theirs),
                chosen(Choice::Delete),
                chosen(Choice::Working),
            ] {
                let error = fixture
                    .resolve("sub/first.txt", &state.snapshot, resolution)
                    .await
                    .unwrap_err();
                assert_eq!(request_error(&error), message);
            }
            assert!(fixture.unmerged().await.contains("sub/first.txt"));
            assert_eq!(std::fs::read_to_string(outside.join("first.txt")).unwrap(), MARKED);

            // Alone, it is selected after all.
            let next = fixture.choose("zebra.txt", Choice::Ours).await.unwrap();
            assert_eq!(next.selected.unwrap().path, "sub/first.txt");
        }
    }

    #[tokio::test]
    async fn unsafe_operation_metadata_does_not_undo_a_staged_resolution() {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        // Appears while the resolution is staged: the state after it cannot be read.
        let link = fixture.git_dir.join("REBASE_HEAD");
        let inner = Arc::clone(&fixture.repository.runner);
        let runner = Intercepted {
            inner: Arc::clone(&inner),
            hook: move |args: Vec<String>, _: RunOptions| -> BoxFuture<'static, Option<Result<CommandResult>>> {
                let link = link.clone();
                Box::pin(async move {
                    if args[0] == "add" {
                        symlink("HEAD", link).unwrap();
                    }
                    None
                })
            },
        };
        let after = fixture
            .resolve_with(&runner, "value.txt", &state.snapshot, edited("resolved\n"), None)
            .await
            .unwrap();
        assert_eq!((after.conflicted_count, after.files.len()), (0, 0));
        assert_eq!(fixture.unmerged().await, "");
    }

    #[tokio::test]
    async fn a_link_planted_as_a_parent_directory_is_refused() {
        let fixture = merged("sub/value.txt", b"base\n", b"main\n", b"feature\n").await;
        let state = fixture.read(None).await;
        let outside = fixture.repository.sibling("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("value.txt"), MARKED).unwrap();
        std::fs::remove_dir_all(fixture.path("sub")).unwrap();
        symlink(&outside, fixture.path("sub")).unwrap();
        for resolution in [edited("resolved\n"), chosen(Choice::Theirs), chosen(Choice::Delete)] {
            let error = fixture
                .resolve("sub/value.txt", &state.snapshot, resolution)
                .await
                .unwrap_err();
            assert_eq!(
                request_error(&error),
                "A parent of the conflict path is no longer a regular directory."
            );
        }
        assert_eq!(std::fs::read_to_string(outside.join("value.txt")).unwrap(), MARKED);
        // Creating missing parents stops at the link as well.
        let error = checked_worktree_path(&fixture.repository.path, "sub/new/value.txt", true)
            .await
            .unwrap_err();
        assert!(request_error(&error).starts_with("A parent"));
        assert!(!outside.join("new").exists());
    }

    #[tokio::test]
    async fn replacing_a_file_swaps_a_link_for_the_file_and_leaves_its_target() {
        let fixture = Fixture::new().await;
        let outside = fixture.repository.sibling("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        // Planted after every check has passed.
        symlink(&outside, fixture.path("planted")).unwrap();
        replace_working_file(&fixture.path("planted"), b"resolved", 0o644)
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(fixture.path("planted")).unwrap().is_file());
        assert_eq!(fixture.bytes("planted"), b"resolved");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");

        // A failed replacement leaves the entry and no unfinished copy.
        std::fs::create_dir(fixture.path("directory")).unwrap();
        assert!(replace_working_file(&fixture.path("directory"), b"resolved", 0o644)
            .await
            .is_err());
        assert!(fixture.path("directory").is_dir());
        fixture.assert_no_temporary_files();
    }

    #[tokio::test]
    async fn keeps_the_mode_of_an_edited_file_and_takes_the_mode_of_a_chosen_side() {
        for mode in [0o600, 0o700, 0o755] {
            let fixture = text_conflict().await;
            set_permissions(&fixture.path("value.txt"), mode);
            let state = fixture.read(None).await;
            fixture
                .resolve("value.txt", &state.snapshot, edited("resolved\n"))
                .await
                .unwrap();
            assert_eq!(permissions(&fixture.path("value.txt")), mode);
        }

        let fixture = Fixture::new().await;
        diverge(
            &fixture,
            &|repository| set_permissions(&repository.write("value.txt", "feature\n"), 0o755),
            &|repository| drop(repository.write("value.txt", "main\n")),
        )
        .await;
        fixture.stops(&["merge", "--no-edit", "feature"]).await;
        fixture.choose("value.txt", Choice::Theirs).await.unwrap();
        assert_eq!(permissions(&fixture.path("value.txt")), 0o755);
        assert!(fixture
            .git(&["ls-files", "--stage", "value.txt"])
            .await
            .starts_with("100755 "));
    }

    #[tokio::test]
    async fn a_failed_choice_keeps_a_link_another_program_planted_meanwhile() {
        for choice in [Choice::Theirs, Choice::Delete] {
            let fixture = Fixture::new().await;
            fixture
                .stage_blobs("link", "120000", &[b"base", b"ours", b"them"])
                .await;
            symlink("ours", fixture.path("link")).unwrap();
            let state = fixture.read(Some("link")).await;
            let path = fixture.path("link");
            let runner = failing_to_stage(&fixture, move || {
                let _ = std::fs::remove_file(&path);
                symlink("elsewhere", &path).unwrap();
            });
            let failed = fixture
                .resolve_with(&runner, "link", &state.snapshot, chosen(choice), None)
                .await;
            assert!(failed.unwrap_err().is_timeout());
            assert_eq!(
                std::fs::read_link(fixture.path("link")).unwrap(),
                Path::new("elsewhere")
            );
        }
    }

    /// Everything a resolution could change: the index and every file of the working tree.
    async fn contents(fixture: &Fixture) -> (Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>) {
        let index = fixture
            .repository
            .try_git(&["ls-files", "--stage", "-z"])
            .await
            .unwrap();
        let mut files: Vec<_> = std::fs::read_dir(&fixture.repository.path)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| {
                let content = std::fs::read(entry.path()).unwrap();
                (entry.file_name().as_bytes().to_vec(), content)
            })
            .collect();
        files.sort();
        (index.stdout, files)
    }

    #[tokio::test]
    async fn a_name_that_is_not_utf_8_is_listed_but_nothing_is_done_under_its_replaced_form() {
        if cfg!(target_os = "macos") {
            return; // Its file system refuses such a name.
        }
        const RAW: &[u8] = b"a\xff.txt";
        const SHOWN: &str = "a\u{fffd}.txt";
        let every_resolution = || {
            [
                edited("resolved\n"),
                chosen(Choice::Ours),
                chosen(Choice::Theirs),
                chosen(Choice::Delete),
                chosen(Choice::Working),
            ]
        };
        let refused = "This file's name is not valid UTF-8, so it cannot be resolved here. Resolve it with Git itself.";

        let fixture = Fixture::new().await;
        // A file that really has the replaced name, committed and without a conflict.
        fixture.repository.write(SHOWN, "namesake\n");
        fixture.commit("Namesake").await;
        let raw_path = |repository: &TempRepo| repository.path.join(OsStr::from_bytes(RAW));
        std::fs::write(raw_path(&fixture.repository), "base\n").unwrap();
        fixture.commit("Raw name").await;
        diverge(
            &fixture,
            &|repository| std::fs::write(raw_path(repository), "feature\n").unwrap(),
            &|repository| std::fs::write(raw_path(repository), "main\n").unwrap(),
        )
        .await;
        fixture.stops(&["merge", "--no-edit", "feature"]).await;
        let before = contents(&fixture).await;

        for path in [None, Some(SHOWN)] {
            let state = fixture.read(path).await;
            assert_eq!(state.conflicted_count, 1);
            assert_eq!(state.files[0].path, SHOWN);
            let selected = state.selected.as_ref().unwrap();
            assert_eq!(selected.kind, RepositoryConflictKind::Unsupported);
            assert_eq!(selected.ours.content, "main\n");
            assert_eq!(selected.theirs.content, "feature\n");
            // Not the content of the namesake.
            assert_eq!(selected.result.state, RepositoryConflictContentState::Unavailable);
            assert_eq!(selected.result.message.as_deref(), Some(refused));
            for resolution in every_resolution() {
                let error = fixture.resolve(SHOWN, &state.snapshot, resolution).await.unwrap_err();
                assert_eq!(request_error(&error), refused);
            }
        }
        assert_eq!(contents(&fixture).await, before);

        // The namesake conflicts as well: its name means itself, and only it is resolved.
        fixture.git(&["update-index", "--force-remove", "--", SHOWN]).await;
        fixture
            .stage_blobs(SHOWN, "100644", &[b"base\n", b"ours\n", b"theirs\n"])
            .await;
        let state = fixture.read(Some(SHOWN)).await;
        assert_eq!(state.conflicted_count, 2);
        assert!(state.files.iter().all(|file| file.path == SHOWN));
        assert_eq!(state.selected.as_ref().unwrap().result.content, "namesake\n");
        let next = fixture
            .resolve(SHOWN, &state.snapshot, chosen(Choice::Theirs))
            .await
            .unwrap();
        assert_eq!(fixture.repository.read(SHOWN), "theirs\n");
        assert_eq!(next.conflicted_count, 1);
        // What is left is the raw name. The old state does not address it, nor does a new one.
        let after = contents(&fixture).await;
        let error = fixture
            .resolve(SHOWN, &state.snapshot, chosen(Choice::Ours))
            .await
            .unwrap_err();
        assert_stale(&error);
        let error = fixture
            .resolve(SHOWN, &next.snapshot, chosen(Choice::Ours))
            .await
            .unwrap_err();
        assert_eq!(request_error(&error), refused);
        assert_eq!(contents(&fixture).await, after);
        assert_eq!(std::fs::read(raw_path(&fixture.repository)).unwrap(), MARKED.as_bytes());
    }

    #[tokio::test]
    async fn a_file_that_can_be_resolved_is_selected_before_one_that_cannot() {
        let fixture = text_conflict().await;
        let id = fixture.git(&["rev-parse", "HEAD:value.txt"]).await;
        let record = [format!("100644 {id} 2\t").as_bytes(), b"a\xff\0"].concat();
        fixture.write_index(record).await;
        let state = fixture.read(None).await;
        assert_eq!(state.files[0].path, "a\u{fffd}");
        assert_eq!(state.selected.unwrap().path, "value.txt");
    }

    /// The umask belongs to the whole process, so the test runs itself again in a shell that sets
    /// it, once for each value.
    #[tokio::test]
    async fn a_replaced_file_has_its_exact_mode_under_any_umask() {
        const CHILD: &str = "GW_TEST_UMASK";
        const NAME: &str = "repositories::conflict::tests::unix::a_replaced_file_has_its_exact_mode_under_any_umask";
        let Some(umask) = std::env::var_os(CHILD) else {
            for umask in ["022", "077"] {
                let output = tokio::process::Command::new("sh")
                    .args(["-c", "umask \"$1\" && exec \"$2\" --exact \"$3\"", "sh", umask])
                    .arg(std::env::current_exe().unwrap())
                    .arg(NAME)
                    .env(CHILD, umask)
                    .output()
                    .await
                    .unwrap();
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && text.contains("1 passed"),
                    "umask {umask}: {text}{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let umask = u32::from_str_radix(umask.to_str().unwrap(), 8).unwrap();
        let probe = Fixture::new().await;
        assert_eq!(permissions(&probe.repository.write("probe", "")), 0o666 & !umask);

        for mode in [0o664, 0o755] {
            for (resolution, locked, expected) in [
                (edited("resolved\n"), false, mode),
                // A failed resolution puts the mode back with the content.
                (edited("resolved\n"), true, mode),
                (chosen(Choice::Theirs), true, mode),
                (chosen(Choice::Theirs), false, 0o644),
            ] {
                let fixture = text_conflict().await;
                let path = fixture.path("value.txt");
                set_permissions(&path, mode);
                let state = fixture.read(None).await;
                if locked {
                    std::fs::write(fixture.git_dir.join("index.lock"), "").unwrap();
                }
                let result = fixture.resolve("value.txt", &state.snapshot, resolution).await;
                assert_eq!(result.is_err(), locked);
                assert_eq!(fixture.repository.read("value.txt") == MARKED, locked);
                assert_eq!(permissions(&path), expected, "{mode:o} {locked}");
            }
        }
        let path = probe.path("executable");
        replace_working_file(&path, b"", 0o755).await.unwrap();
        assert_eq!(permissions(&path), 0o755);
    }

    #[tokio::test]
    async fn a_mode_change_is_a_changed_conflict() {
        let fixture = text_conflict().await;
        let state = fixture.read(None).await;
        set_permissions(&fixture.path("value.txt"), 0o755);
        let error = fixture
            .resolve("value.txt", &state.snapshot, chosen(Choice::Ours))
            .await
            .unwrap_err();
        assert_stale(&error);
    }

    #[tokio::test]
    async fn operation_metadata_that_cannot_be_read_does_not_hide_the_conflicts() {
        let fixture = text_conflict().await;
        let merge_head = fixture.git_dir.join("MERGE_HEAD");
        std::fs::rename(&merge_head, fixture.git_dir.join("elsewhere")).unwrap();
        symlink("elsewhere", &merge_head).unwrap();
        let state = fixture.read(None).await;
        assert_eq!(state.operation, RepositoryConflictOperation::Merge);
        assert_eq!(state.theirs_label, "Merged 'incoming branch'");
        assert_eq!(state.conflicted_count, 1);

        // It is still part of what was reviewed.
        std::fs::remove_file(&merge_head).unwrap();
        symlink("HEAD", &merge_head).unwrap();
        let error = fixture
            .resolve("value.txt", &state.snapshot, chosen(Choice::Ours))
            .await
            .unwrap_err();
        assert_stale(&error);
        fixture.choose("value.txt", Choice::Theirs).await.unwrap();
        assert_eq!(fixture.unmerged().await, "");
    }
}

#[tokio::test]
async fn a_stash_application_record_that_cannot_be_trusted_does_not_hide_the_conflicts() {
    let fixture = text_conflict().await;
    std::fs::remove_file(fixture.git_dir.join("MERGE_HEAD")).unwrap();
    std::fs::write(fixture.git_dir.join(STASH_APPLICATION_FILE), "not a record").unwrap();
    let state = fixture.read(None).await;
    assert_eq!(state.operation, RepositoryConflictOperation::Unknown);
    fixture.choose("value.txt", Choice::Theirs).await.unwrap();
    assert!(fixture.git_dir.join(STASH_APPLICATION_FILE).exists());
}

#[tokio::test]
async fn lists_the_first_thousand_conflicts_and_counts_the_others() {
    let fixture = Fixture::new().await;
    let object = fixture.git(&["rev-parse", "HEAD:value.txt"]).await;
    let records = (0..1_200).map(|index| format!("100644 {object} 2\tmany/{index:04}\0"));
    fixture.write_index(records.collect::<String>().into_bytes()).await;
    let state = fixture.read(None).await;
    sample("repositoryConflictStateSchema", &state);
    assert_eq!(state.files.len(), 1_000);
    assert_eq!(state.conflicted_count, 1_200);
    assert_eq!(state.selected.unwrap().path, "many/0000");

    // One that is not listed is resolved like the others.
    let last = fixture.read(Some("many/1199")).await;
    assert_eq!(last.selected.unwrap().path, "many/1199");
    let state = fixture.choose("many/1199", Choice::Delete).await.unwrap();
    assert_eq!(state.conflicted_count, 1_199);
}

#[test]
fn parses_unmerged_records_and_refuses_malformed_ones() {
    let id = "a".repeat(40);
    let output = format!("100644 {id} 1\tb file\0100755 {id} 3\tb file\0100644 {id} 2\ta\0100644 {id} 2\tB\0");
    let groups = parse_unmerged_groups(output.as_bytes()).unwrap();
    let paths: Vec<&str> = groups.iter().map(|group| group.path.as_str()).collect();
    assert_eq!(paths, ["a", "B", "b file"]);
    assert_eq!(groups[2].stage(3).unwrap().mode, "100755");
    assert!(!groups[2].has(2));
    assert!(parse_unmerged_groups(b"").unwrap().is_empty());

    for (record, message) in [
        (
            format!("100644 {id} 1"),
            "Git returned an invalid unmerged-file record.",
        ),
        (
            format!("10064 {id} 1\ta"),
            "Git returned invalid unmerged-file metadata.",
        ),
        (
            format!("100644 {id} 0\ta"),
            "Git returned invalid unmerged-file metadata.",
        ),
        (
            format!("100644 {id}\ta"),
            "Git returned invalid unmerged-file metadata.",
        ),
        (
            format!("100644 {id} 1\t"),
            "Git returned invalid unmerged-file metadata.",
        ),
        (
            String::from("100644 abc 1\ta"),
            "Git returned invalid unmerged-file metadata.",
        ),
        (
            format!("100644 {id} 1\ta\0100644 {id} 1\ta"),
            "Git returned duplicate unmerged-file stages.",
        ),
    ] {
        let error = parse_unmerged_groups(record.as_bytes()).err().unwrap();
        assert!(matches!(error, Error::Internal(_)));
        assert_eq!(error.to_string(), message);
    }

    let many = |count: usize| -> Vec<u8> {
        (0..count)
            .flat_map(|index| format!("100644 {id} 2\tf{index}\0").into_bytes())
            .collect()
    };
    assert_eq!(parse_unmerged_groups(&many(1_000)).unwrap().len(), 1_000);
    assert_eq!(parse_unmerged_groups(&many(120_000)).unwrap().len(), 120_000);
}

#[test]
fn reads_only_whole_blob_sizes() {
    assert_eq!(parse_byte_length("12\n"), Some(12));
    assert_eq!(parse_byte_length(""), Some(0));
    assert_eq!(parse_byte_length("9007199254740991"), Some(9_007_199_254_740_991));
    for value in ["-1", "1.5", "nan", "inf", "12 34", "9007199254740992", "size"] {
        assert_eq!(parse_byte_length(value), None, "{value}");
    }
}

#[test]
fn at_most_a_thousand_regions_cross_ipc() {
    let regions = parse_conflict_regions(&"<<<<<<<\na\n=======\n>>>>>>>\n".repeat(1_001));
    assert_eq!(regions.len(), 1_000);
    assert_eq!(
        (regions[999].id, regions[999].start_line, regions[999].end_line),
        (999, 3_996, 4_000)
    );
}

#[test]
fn requests_accept_exactly_what_the_contract_accepts() {
    let snapshot = "b".repeat(64);
    let read = |value: serde_json::Value| {
        serde_json::from_value::<RepositoryConflictRequest>(value).is_ok_and(|request| request.validate().is_ok())
    };
    assert!(read(json!({ "id": ID })));
    assert!(read(json!({ "id": ID, "path": "a/b" })));
    assert!(read(json!({ "id": ID, "path": "" })));
    assert!(!read(json!({ "id": ID, "path": null })));
    assert!(!read(json!({ "id": ID, "path": "../a" })));
    assert!(!read(json!({ "id": "x" })));
    assert!(!read(json!({ "id": ID, "other": 1 })));

    let parse = |fields: serde_json::Value| {
        let mut value = json!({ "id": ID, "path": "a", "snapshot": snapshot });
        for (key, field) in fields.as_object().unwrap() {
            value[key] = field.clone();
        }
        serde_json::from_value::<RepositoryResolveConflictRequest>(value)
            .ok()
            .filter(|request| request.validate().is_ok())
            .map(|request| request.resolution)
    };
    assert_eq!(parse(json!({ "content": "" })), Some(edited("")));
    for (name, choice) in [
        ("ours", Choice::Ours),
        ("theirs", Choice::Theirs),
        ("delete", Choice::Delete),
        ("working", Choice::Working),
    ] {
        assert_eq!(parse(json!({ "choice": name })), Some(chosen(choice)));
    }
    assert!(parse(json!({ "content": "é".repeat(CONTENT_LIMIT) })).is_some());
    for refused in [
        json!({}),
        json!({ "content": "a", "choice": "ours" }),
        json!({ "content": null }),
        json!({ "content": null, "choice": "ours" }),
        json!({ "choice": "both" }),
        json!({ "content": "a\0b" }),
        json!({ "content": "x".repeat(CONTENT_LIMIT + 1) }),
        json!({ "content": "a", "path": "" }),
        json!({ "content": "a", "path": "a/../b" }),
        json!({ "content": "a", "snapshot": "short" }),
        json!({ "content": "a", "extra": true }),
    ] {
        let shown: String = refused.to_string().chars().take(80).collect();
        assert_eq!(parse(refused), None, "{shown}");
    }
}
