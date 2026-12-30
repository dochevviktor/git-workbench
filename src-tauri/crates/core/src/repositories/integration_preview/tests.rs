use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::error::GitError;
use crate::git::{CommandResult, GitVersion};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

async fn preview(
    repository: &TempRepo,
    kind: IntegrationKind,
    head: &str,
    target: &str,
    parent: Option<&str>,
) -> RepositoryIntegrationPreview {
    let input = IntegrationPreviewInput {
        kind,
        head,
        target,
        parent,
    };
    // Fifty commits take more than the usual eight seconds on a slow computer.
    let preview = preview_within(&*repository.runner, &repository.path, input, 300_000).await;
    sample("repositoryIntegrationPreviewSchema", &preview);
    preview
}

fn clean(name: &str) -> RepositoryIntegrationPreview {
    RepositoryIntegrationPreview {
        state: IntegrationPreviewState::Clean,
        message: format!("{name} can be done without conflicts."),
    }
}

fn conflicts(name: &str) -> RepositoryIntegrationPreview {
    RepositoryIntegrationPreview {
        state: IntegrationPreviewState::Conflicts,
        message: format!("{name} will cause conflicts."),
    }
}

fn unknown(name: &str) -> RepositoryIntegrationPreview {
    RepositoryIntegrationPreview {
        state: IntegrationPreviewState::Unknown,
        message: format!("{name} conflicts will be checked when the operation starts."),
    }
}

/// Everything a preview could disturb: references, `HEAD`, the index and the working tree.
async fn visible_state(repository: &TempRepo) -> String {
    [
        repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .await,
        repository.git(&["symbolic-ref", "HEAD"]).await,
        repository
            .git(&["status", "--porcelain=v2", "--untracked-files=all"])
            .await,
        repository.git(&["ls-files", "--stage"]).await,
        format!("{:?}", std::fs::read_dir(repository.git_dir()).unwrap().count()),
    ]
    .join("\n--\n")
}

/// `main` and `topic` diverge from a shared base. With `conflicting`, both change the same line.
async fn diverged(conflicting: bool) -> (TempRepo, String, String) {
    let repository = TempRepo::init().await;
    repository.commit_file("base.txt", "base\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let topic_file = if conflicting { "base.txt" } else { "topic.txt" };
    let topic = repository.commit_file(topic_file, "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let main = repository.commit_file("base.txt", "main\n", "main").await;
    (repository, main, topic)
}

#[tokio::test]
async fn predicts_a_clean_merge_without_touching_the_repository() {
    let (repository, main, topic) = diverged(false).await;
    repository.write("untracked.txt", "local work\n");
    let before = visible_state(&repository).await;
    assert_eq!(
        preview(&repository, IntegrationKind::Merge, &main, &topic, None).await,
        clean("Merge")
    );
    assert_eq!(visible_state(&repository).await, before);
    assert_eq!(repository.head().await, main);
    // A fast-forward and an already merged target are clean as well.
    let base = repository.git(&["rev-parse", "HEAD~1"]).await;
    assert_eq!(
        preview(&repository, IntegrationKind::Merge, &base, &main, None).await,
        clean("Merge")
    );
    assert_eq!(
        preview(&repository, IntegrationKind::Merge, &main, &base, None).await,
        clean("Merge")
    );
}

#[tokio::test]
async fn predicts_a_conflicting_merge_without_touching_the_repository() {
    let (repository, main, topic) = diverged(true).await;
    let before = visible_state(&repository).await;
    let predicted = preview(&repository, IntegrationKind::Merge, &main, &topic, None).await;
    assert_eq!(predicted, conflicts("Merge"));
    assert_eq!(
        serde_json::to_value(&predicted).unwrap(),
        serde_json::json!({ "state": "conflicts", "message": "Merge will cause conflicts." })
    );
    assert_eq!(visible_state(&repository).await, before);
    assert_eq!(repository.git(&["ls-files", "--unmerged"]).await, "");
}

#[tokio::test]
async fn replays_a_rebase_commit_by_commit_on_the_projected_result() {
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "line\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    // The second commit changes the line the first one wrote. It applies only on top of the
    // projected first commit, never directly on the target.
    repository.commit_file("file.txt", "first\n", "first").await;
    let topic = repository.commit_file("file.txt", "second\n", "second").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let main = repository.commit_file("other.txt", "main\n", "main").await;
    let before = visible_state(&repository).await;

    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &topic, &main, None).await,
        clean("Rebase")
    );
    assert_eq!(visible_state(&repository).await, before);
    // Nothing to replay is clean too.
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &main, &main, None).await,
        clean("Rebase")
    );
}

#[tokio::test]
async fn predicts_a_rebase_conflict_in_a_later_commit() {
    let repository = TempRepo::init().await;
    repository.commit_file("file.txt", "line\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("unrelated.txt", "first\n", "first").await;
    let topic = repository.commit_file("file.txt", "topic\n", "second").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let main = repository.commit_file("file.txt", "main\n", "main").await;
    let before = visible_state(&repository).await;

    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &topic, &main, None).await,
        conflicts("Rebase")
    );
    assert_eq!(visible_state(&repository).await, before);
    assert_eq!(repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
}

#[tokio::test]
async fn does_not_guess_a_rebase_that_contains_a_merge_or_too_many_commits() {
    let (repository, main, topic) = diverged(false).await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "merge topic", "topic"])
        .await;
    let merged = repository.head().await;
    repository.git(&["checkout", "--quiet", "-b", "other", &main]).await;
    let other = repository.commit_file("other.txt", "other\n", "other").await;
    // `main..merged` holds the topic commit and the merge commit.
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &merged, &other, None).await,
        unknown("Rebase")
    );
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &topic, &other, None).await,
        clean("Rebase")
    );

    repository.git(&["checkout", "--quiet", "-b", "long", &main]).await;
    for index in 0..50 {
        repository
            .git(&["commit", "--quiet", "--allow-empty", "-m", &format!("empty {index}")])
            .await;
    }
    let fifty = repository.head().await;
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &fifty, &other, None).await,
        clean("Rebase")
    );
    repository
        .git(&["commit", "--quiet", "--allow-empty", "-m", "one more"])
        .await;
    let fifty_one = repository.head().await;
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &fifty_one, &other, None).await,
        unknown("Rebase")
    );
}

#[tokio::test]
async fn predicts_cherry_picks_and_reverts_from_the_selected_parent() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("file.txt", "base\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let independent = repository.commit_file("topic.txt", "topic\n", "independent").await;
    let overlapping = repository.commit_file("file.txt", "topic\n", "overlapping").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let main = repository.commit_file("file.txt", "main\n", "main").await;
    let before = visible_state(&repository).await;

    assert_eq!(
        preview(
            &repository,
            IntegrationKind::CherryPick,
            &main,
            &independent,
            Some(&base)
        )
        .await,
        clean("Cherry-pick")
    );
    assert_eq!(
        preview(
            &repository,
            IntegrationKind::CherryPick,
            &main,
            &overlapping,
            Some(&independent)
        )
        .await,
        conflicts("Cherry-pick")
    );
    // Reverting the commit at the tip undoes it cleanly; reverting an older change of a line
    // that has been rewritten since does not.
    assert_eq!(
        preview(&repository, IntegrationKind::Revert, &main, &main, Some(&base)).await,
        clean("Revert")
    );
    assert_eq!(
        preview(
            &repository,
            IntegrationKind::Revert,
            &main,
            &overlapping,
            Some(&independent)
        )
        .await,
        conflicts("Revert")
    );
    assert_eq!(
        preview(
            &repository,
            IntegrationKind::Revert,
            &overlapping,
            &independent,
            Some(&base)
        )
        .await,
        clean("Revert")
    );
    assert_eq!(visible_state(&repository).await, before);

    // Without the parent to take the change from, nothing is simulated.
    for kind in [IntegrationKind::CherryPick, IntegrationKind::Revert] {
        for parent in [None, Some("")] {
            let predicted = preview(&repository, kind, &main, &overlapping, parent).await;
            assert_eq!(predicted.state, IntegrationPreviewState::Unknown);
        }
    }
    assert_eq!(
        preview(&repository, IntegrationKind::CherryPick, &main, &overlapping, None).await,
        unknown("Cherry-pick")
    );
    assert_eq!(
        preview(&repository, IntegrationKind::Revert, &main, &overlapping, None).await,
        unknown("Revert")
    );
}

#[tokio::test]
async fn reports_unknown_when_git_cannot_simulate() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    let missing = "f".repeat(40);
    assert_eq!(
        preview(&repository, IntegrationKind::Rebase, &head, &missing, None).await,
        unknown("Rebase")
    );
    // `git merge-tree` reports a revision it cannot resolve with exit status 1, the status of a
    // conflict. Git 2.43 does that for the cherry-pick below as well.
    assert_eq!(
        preview(&repository, IntegrationKind::Merge, &head, &missing, None).await,
        unknown("Merge")
    );
    assert_eq!(
        preview(&repository, IntegrationKind::CherryPick, &head, &missing, Some(&head)).await,
        unknown("Cherry-pick")
    );
    // Not a repository at all.
    let directory = crate::testing::temporary_directory("git-workbench-preview-");
    let predicted = preview_integration(
        &*repository.runner,
        directory.path(),
        IntegrationPreviewInput {
            kind: IntegrationKind::Merge,
            head: &head,
            target: &head,
            parent: None,
        },
    )
    .await;
    assert_eq!(predicted, unknown("Merge"));
}

// ---------------------------------------------------------------------------------------------
// the exact commands, through a scripted runner
// ---------------------------------------------------------------------------------------------

enum Reply {
    Output(&'static str),
    Exit(i32),
    /// Exit status 1 with this output.
    Conflict(&'static str),
    Fail(fn() -> Error),
    /// Finishes only when the command is cancelled, like a Git process that hangs.
    Hang,
}

struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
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
        let cancel = options.cancel.clone();
        self.calls.lock().unwrap().push((args.to_vec(), options));
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("the preview ran more commands than the script expects");
        match reply {
            Reply::Output(stdout) => Ok(CommandResult {
                stdout: stdout.as_bytes().to_vec(),
                stderr: String::new(),
                exit_code: 0,
            }),
            Reply::Exit(code) => Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(code),
                signal: None,
                stdout: Vec::new(),
                stderr: String::new(),
            }))
            .into()),
            Reply::Conflict(stdout) => Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(1),
                signal: None,
                stdout: stdout.as_bytes().to_vec(),
                stderr: String::new(),
            }))
            .into()),
            Reply::Fail(error) => Err(error()),
            Reply::Hang => {
                cancel
                    .expect("a preview command carries the deadline")
                    .cancelled()
                    .await;
                Err(GitError::Cancelled.into())
            }
        }
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

const TREE: &str = "1111111111111111111111111111111111111111\n";
const TREE_ID: &str = "1111111111111111111111111111111111111111";

async fn scripted(runner: &Scripted, kind: IntegrationKind, parent: Option<&str>) -> RepositoryIntegrationPreview {
    preview_integration(
        runner,
        Path::new("/unused-disposable-target"),
        IntegrationPreviewInput {
            kind,
            head: "head-id",
            target: "target-id",
            parent,
        },
    )
    .await
}

#[tokio::test]
async fn runs_one_bounded_merge_tree_for_a_merge() {
    let runner = Scripted::new([Reply::Output(TREE)]);
    assert_eq!(scripted(&runner, IntegrationKind::Merge, None).await, clean("Merge"));
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (args, options) = &calls[0];
    assert_eq!(
        *args,
        git_args!["merge-tree", "--write-tree", "--no-messages", "head-id", "target-id"]
    );
    assert_eq!(options.cwd, Path::new("/unused-disposable-target"));
    assert_eq!(options.timeout_ms, Some(8_000));
    assert_eq!(options.max_output_bytes, Some(2 * 1024 * 1024));
    assert!(options.cancel.is_some());
    assert!(options.stdin.is_none() && options.env.is_empty());
}

#[tokio::test]
async fn swaps_base_and_side_between_a_cherry_pick_and_a_revert() {
    let runner = Scripted::new([Reply::Output(TREE)]);
    assert_eq!(
        scripted(&runner, IntegrationKind::CherryPick, Some("parent-id")).await,
        clean("Cherry-pick")
    );
    assert_eq!(
        runner.commands(),
        [git_args![
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "--merge-base=parent-id",
            "head-id",
            "target-id"
        ]]
    );

    let runner = Scripted::new([Reply::Output(TREE)]);
    assert_eq!(
        scripted(&runner, IntegrationKind::Revert, Some("parent-id")).await,
        clean("Revert")
    );
    assert_eq!(
        runner.commands(),
        [git_args![
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "--merge-base=target-id",
            "head-id",
            "parent-id"
        ]]
    );

    // No command runs when the parent is not known.
    let runner = Scripted::new([]);
    assert_eq!(
        scripted(&runner, IntegrationKind::Revert, None).await,
        unknown("Revert")
    );
    assert!(runner.commands().is_empty());
}

#[tokio::test]
async fn replays_each_rebased_commit_onto_an_unreferenced_projection() {
    let runner = Scripted::new([
        Reply::Output("commit-a\ncommit-b\n"),
        Reply::Output("parent-a\n"),
        Reply::Output(TREE),
        Reply::Output("projected-a\n"),
        Reply::Output("parent-b\n"),
        Reply::Output("2222222222222222222222222222222222222222\nextra line\n"),
        Reply::Output("projected-b\n"),
    ]);
    assert_eq!(scripted(&runner, IntegrationKind::Rebase, None).await, clean("Rebase"));
    let commit_tree = |tree: &str, onto: &str| {
        git_args![
            "-c",
            "user.name=Git Workbench",
            "-c",
            "user.email=preview@git-workbench.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            tree,
            "-p",
            onto
        ]
    };
    assert_eq!(
        runner.commands(),
        [
            git_args![
                "rev-list",
                "--reverse",
                "--topo-order",
                "--max-count=51",
                "target-id..head-id"
            ],
            git_args!["show", "-s", "--format=%P", "commit-a"],
            git_args![
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "--merge-base=parent-a",
                "target-id",
                "commit-a"
            ],
            commit_tree(TREE_ID, "target-id"),
            git_args!["show", "-s", "--format=%P", "commit-b"],
            git_args![
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "--merge-base=parent-b",
                "projected-a",
                "commit-b"
            ],
            commit_tree("2222222222222222222222222222222222222222", "projected-a"),
        ]
    );
    let calls = runner.calls.lock().unwrap();
    for (index, (_, options)) in calls.iter().enumerate() {
        let stdin = options.stdin.as_deref();
        if index == 3 || index == 6 {
            assert_eq!(stdin, Some(b"Conflict preview\n".as_slice()));
        } else {
            assert_eq!(stdin, None);
        }
        assert_eq!(options.timeout_ms, Some(8_000));
        assert_eq!(options.max_output_bytes, Some(2 * 1024 * 1024));
    }
}

#[tokio::test]
async fn stops_replaying_at_a_root_or_merge_commit() {
    for parents in ["\n", "parent-a parent-b\n"] {
        let runner = Scripted::new([Reply::Output("commit-a\n"), Reply::Output(parents)]);
        assert_eq!(
            scripted(&runner, IntegrationKind::Rebase, None).await,
            unknown("Rebase")
        );
        assert_eq!(runner.commands().len(), 2);
    }
}

#[tokio::test]
async fn reads_exit_status_one_with_a_tree_as_conflicts_and_every_other_failure_as_unknown() {
    let conflicted =
        "1111111111111111111111111111111111111111\n100644 2222222222222222222222222222222222222222 1\tfile.txt\n";
    let runner = Scripted::new([Reply::Conflict(conflicted)]);
    assert_eq!(
        scripted(&runner, IntegrationKind::Merge, None).await,
        conflicts("Merge")
    );

    for reply in [
        // A revision Git cannot resolve.
        Reply::Exit(1),
        Reply::Conflict("not a tree\n"),
        Reply::Exit(128),
        Reply::Exit(2),
        Reply::Fail(|| GitError::Timeout.into()),
        Reply::Fail(|| GitError::Cancelled.into()),
        Reply::Fail(|| GitError::OutputLimit(crate::error::OutputStream::Stdout).into()),
        Reply::Fail(|| {
            GitError::Executable {
                executable: "git".into(),
            }
            .into()
        }),
        Reply::Fail(|| Error::operation_failed("The repository is not trusted.")),
        // Output that is not a tree ID is not trusted as a clean result.
        Reply::Output(""),
        Reply::Output("warning: something\n"),
        Reply::Output("1111111111111111111111111111111111111111 trailing\n"),
    ] {
        let runner = Scripted::new([reply]);
        assert_eq!(scripted(&runner, IntegrationKind::Merge, None).await, unknown("Merge"));
    }

    // Any step of a rebase can stop, but only its merges can conflict.
    let runner = Scripted::new([
        Reply::Output("commit-a\n"),
        Reply::Output("parent-a\n"),
        Reply::Conflict(conflicted),
    ]);
    assert_eq!(
        scripted(&runner, IntegrationKind::Rebase, None).await,
        conflicts("Rebase")
    );
    let runner = Scripted::new([Reply::Exit(1)]);
    assert_eq!(
        scripted(&runner, IntegrationKind::Rebase, None).await,
        unknown("Rebase")
    );
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_eight_seconds_and_stops_the_running_command() {
    let runner = Scripted::new([Reply::Output("commit-a\n"), Reply::Hang]);
    let started = tokio::time::Instant::now();
    let predicted = scripted(&runner, IntegrationKind::Rebase, None).await;
    assert_eq!(predicted, unknown("Rebase"));
    assert_eq!(started.elapsed(), Duration::from_millis(8_000));
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    // Every command of one preview shares the deadline.
    assert!(calls
        .iter()
        .all(|(_, options)| options.cancel.as_ref().is_some_and(CancellationToken::is_cancelled)));
}

#[test]
fn states_serialize_as_the_contract_spells_them() {
    for (state, text) in [
        (IntegrationPreviewState::Clean, "clean"),
        (IntegrationPreviewState::Conflicts, "conflicts"),
        (IntegrationPreviewState::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), text);
    }
    for kind in [
        IntegrationKind::Merge,
        IntegrationKind::Rebase,
        IntegrationKind::CherryPick,
        IntegrationKind::Revert,
    ] {
        for preview in [clean(kind.name()), conflicts(kind.name()), unknown(kind.name())] {
            sample("repositoryIntegrationPreviewSchema", &preview);
        }
    }
    assert_eq!(
        serde_json::from_value::<RepositoryIntegrationPreview>(serde_json::json!({
            "state": "clean",
            "message": "Merge can be done without conflicts.",
        }))
        .unwrap(),
        clean("Merge")
    );
    assert!(
        serde_json::from_value::<RepositoryIntegrationPreview>(serde_json::json!({
            "state": "clean",
            "message": "",
            "sourceCommitId": "a",
        }))
        .is_err()
    );
}
