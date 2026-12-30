//! Finishing without interruptions: every combination of options, and what is refused beforehand.

use super::*;

/// Finishes a topic under every combination of options, with destinations that did and did not move
/// on since the topic was started.
async fn finishes_with_every_option(topic: RepositoryGitFlowType) {
    for diverged in [false, true] {
        for bits in 0..8 {
            let options = Options {
                no_fast_forward: bits & 1 != 0,
                keep_branch: bits & 2 != 0,
                merge_into_develop: bits & 4 != 0,
            };
            let label = format!("{topic:?} {options:?} diverged: {diverged}");
            let flow = Flow::with_topic(topic).await;
            if diverged {
                flow.commit_on("main", "main.txt", "main\n").await;
                flow.commit_on("develop", "develop.txt", "develop\n").await;
            }
            let before = flow.state().await;
            let probe = Probe::new();
            let result = flow
                .apply_with(
                    &probe,
                    with(
                        finish(topic, "one"),
                        json!({
                            "noFastForward": options.no_fast_forward,
                            "keepBranch": options.keep_branch,
                            "mergeIntoDevelop": options.merge_into_develop,
                            "tagMessage": " Version one\n\n# not a comment \n",
                        }),
                    ),
                )
                .await;
            assert!(result.is_applied(), "{label}: {result:?}");
            flow.assert_finished(&before, topic, &options).await;

            let branch = topic_branch(topic);
            let full_name = format!("refs/heads/{branch}");
            let name = branch.replace('/', " '") + "'";
            assert_eq!(result.message(), format!("Finished {name}."));
            assert_eq!(
                changes(&result),
                [
                    None,
                    (!options.keep_branch).then_some(full_name.as_str()),
                    (topic != Feature).then_some("refs/tags/vone")
                ],
                "{label}"
            );
            if topic != Feature {
                assert_eq!(
                    flow.git(&["tag", "--list", "--format=%(contents)", "vone"]).await,
                    "Version one\n\n# not a comment"
                );
            }
            if diverged || options.no_fast_forward {
                let last = if topic != Feature && !options.merge_into_develop {
                    "main"
                } else {
                    "develop"
                };
                assert_eq!(
                    flow.git(&["show", "-s", "--format=%B", last]).await,
                    format!("Merge branch '{branch}' into {last}")
                );
            }
            // Nothing an editor would have been needed for was left to one.
            for (args, run) in probe.calls.lock().unwrap().iter().filter(|(args, _)| is_write(args)) {
                for name in ["GIT_EDITOR", "GIT_SEQUENCE_EDITOR"] {
                    assert!(
                        run.env.iter().any(|(key, value)| key == name && value == ":"),
                        "{args:?}"
                    );
                }
                assert_eq!(run.timeout_ms, Some(120_000));
            }
        }
    }
}

#[tokio::test]
async fn finishes_a_feature_with_every_combination_of_options() {
    finishes_with_every_option(Feature).await;
}

#[tokio::test]
async fn finishes_a_release_with_every_combination_of_options() {
    finishes_with_every_option(Release).await;
}

#[tokio::test]
async fn finishes_a_hotfix_with_every_combination_of_options() {
    finishes_with_every_option(Hotfix).await;
}

#[tokio::test]
async fn runs_the_steps_of_a_release_in_order() {
    let flow = Flow::with_topic(Release).await;
    let source = flow.rev("release/one").await;
    let probe = Probe::new();
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let recorded = seen.clone();
    let mut input = flow.request(finish(Release, "one")).await;
    input.on_command = Some(Arc::new(move |args| recorded.lock().unwrap().push(args.to_vec())));
    assert_applied(&apply_git_flow_action(&probe, &input).await.unwrap());
    let main = flow.rev("main").await;
    let merge = |target: &str| {
        crate::git_args![
            "merge",
            "--no-edit",
            "--no-ff",
            "--commit",
            "--no-squash",
            "-m",
            format!("Merge branch 'release/one' into {target}"),
            source.as_str()
        ]
    };
    let checkout = |target: &str| crate::git_args!["checkout", "--no-overwrite-ignore", "--no-guess", target, "--"];
    let expected = [
        checkout("main"),
        merge("main"),
        crate::git_args![
            "tag",
            "--annotate",
            "--cleanup=whitespace",
            "--file=-",
            "vone",
            main.as_str()
        ],
        checkout("develop"),
        merge("develop"),
        checkout("develop"),
        crate::git_args!["update-ref", "--no-deref", "--stdin", "-z"],
    ];
    assert_eq!(probe.writes(), expected);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0], ["var", "GIT_COMMITTER_IDENT"]);
    assert_eq!(seen[1..], expected);
    // A blank message gets the default annotation.
    assert_eq!(
        flow.git(&["tag", "--list", "--format=%(contents)", "vone"]).await,
        "release one"
    );
}

#[tokio::test]
async fn finishes_a_topic_without_commits_of_its_own() {
    let flow = Flow::initialized("v").await;
    assert_applied(&flow.apply(start(Feature, "one")).await);
    let develop = flow.commit_on("develop", "develop.txt", "develop\n").await;
    assert_applied(&flow.apply(finish(Feature, "one")).await);
    let state = flow.state().await;
    assert_eq!(state.branches["develop"], develop, "there was nothing to merge");
    assert!(!state.branches.contains_key("feature/one"));
    assert_eq!((state.head.as_str(), state.journal), ("refs/heads/develop", None));
}

#[tokio::test]
async fn finishes_a_topic_from_its_linked_worktree_and_honors_its_options() {
    let mut flow = Flow::initialized("v").await;
    let production = flow.rev("main").await;
    let main_worktree = flow.cwd.clone();
    let linked = flow.repository.sibling("topic-worktree");
    flow.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "feature/linked",
        linked.to_str().unwrap(),
        "develop",
    ])
    .await;
    flow.cwd = linked;
    flow.git_dir = PathBuf::from(flow.git(&["rev-parse", "--absolute-git-dir"]).await);
    let source = flow.commit("linked.txt", "feature\n", "linked feature").await;
    let result = flow
        .apply(with(
            finish(Feature, "linked"),
            json!({ "noFastForward": false, "keepBranch": true }),
        ))
        .await;
    assert_applied(&result);
    let state = flow.state().await;
    assert_eq!(state.branches["main"], production);
    assert_eq!(state.branches["develop"], source);
    assert_eq!(state.branches["feature/linked"], source);

    assert_applied(&flow.apply(start(Release, "4.0")).await);
    flow.commit("VERSION", "4.0\n", "release").await;
    let context = flow.context().await;
    assert!(!context.capabilities.can_finish);
    assert_eq!(
        context.capabilities.finish_reason.as_deref(),
        Some("The destination 'main' is checked out in another worktree.")
    );
    flow.repository
        .git_in(&main_worktree, &["checkout", "--quiet", "-b", "parking"])
        .await;
    let result = flow
        .apply(with(
            finish(Release, "4.0"),
            json!({ "noFastForward": false, "mergeIntoDevelop": false, "tagMessage": "Version four" }),
        ))
        .await;
    assert_applied(&result);
    assert_eq!(changes(&result)[2], Some("refs/tags/v4.0"));
    assert_eq!(result.context().head.name.as_deref(), Some("main"));
    let state = flow.state().await;
    assert_eq!(state.branches["develop"], source);
    assert_eq!(state.tags["v4.0"], ("tag".into(), state.branches["main"].clone()));
    assert!(!state.branches.contains_key("release/4.0"));
}

#[tokio::test]
async fn preflights_both_destinations_before_writing_any_history() {
    let flow = Flow::with_topic(Release).await;
    let development = flow.repository.sibling("development");
    flow.git(&["worktree", "add", "--quiet", development.to_str().unwrap(), "develop"])
        .await;
    let before = flow.state().await;
    let probe = Probe::new();
    let result = flow.apply_with(&probe, finish(Release, "one")).await;
    assert_eq!(result.reason(), Some(Reason::Other));
    assert_eq!(
        result.message(),
        format!(
            "The destination 'develop' is checked out at {}. Finish from a worktree where the destination is available.",
            development.display()
        )
    );
    assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
    assert_eq!(flow.state().await, before);
    // Without the occupied destination the same topic can be finished.
    let result = flow
        .apply(with(finish(Release, "one"), json!({ "mergeIntoDevelop": false })))
        .await;
    assert_applied(&result);
    flow.assert_finished(
        &before,
        Release,
        &Options {
            merge_into_develop: false,
            ..DEFAULTS
        },
    )
    .await;
}

/// Asserts that a finish is refused without running a command that changes anything.
async fn assert_refused(flow: &Flow, action: Value, reason: Reason, message: &str) {
    let before = flow.state().await;
    let probe = Probe::new();
    let result = flow.apply_with(&probe, action).await;
    assert_blocked(&result, reason, message);
    assert_eq!(changes(&result), [None; 3]);
    assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
    assert_eq!(flow.state().await, before);
}

#[tokio::test]
async fn refuses_a_finish_that_cannot_complete_before_changing_anything() {
    let flow = Flow::plain().await;
    let message = "Initialize Git-flow before finishing a topic.";
    assert_refused(&flow, finish(Feature, "one"), Reason::Unconfigured, message).await;

    let flow = Flow::with_topic(Hotfix).await;
    let message = "The hotfix branch 'hotfix/two' no longer exists.";
    assert_refused(&flow, finish(Hotfix, "two"), Reason::BranchNotFound, message).await;

    std::fs::write(flow.cwd.join("README.md"), "edited\n").unwrap();
    let message = "Save, commit, or stash local changes before using Git-flow.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::Dirty, message).await;
    flow.git(&["checkout", "--", "README.md"]).await;

    flow.git(&["tag", "vone", "main"]).await;
    let message = "The tag 'vone' already exists.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::TagExists, message).await;
    flow.git(&["tag", "-d", "vone"]).await;

    flow.git(&["checkout", "--quiet", "main"]).await;
    let message = "Check out 'hotfix/one' before finishing it.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::NotCurrent, message).await;

    flow.git(&["checkout", "--quiet", "hotfix/one"]).await;
    flow.git(&["branch", "-D", "develop"]).await;
    let message = "Both the production and develop branches must exist before finishing a Git-flow topic.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::MissingBase, message).await;
    flow.git(&["branch", "develop", "main"]).await;

    // Another operation in progress.
    flow.commit_on("main", "topic.txt", "conflicting\n").await;
    assert!(flow.repository.try_git(&["merge", "main"]).await.is_err());
    let message = "Finish or abort the merge in progress before using Git-flow.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::PendingOperation, message).await;
    flow.git(&["merge", "--abort"]).await;

    flow.git(&["config", "user.useConfigOnly", "true"]).await;
    flow.git(&["config", "--unset", "user.name"]).await;
    flow.git(&["config", "--unset", "user.email"]).await;
    let message = "Configure your Git identity before finishing this topic.";
    assert_refused(&flow, finish(Hotfix, "one"), Reason::Identity, message).await;
}

#[tokio::test]
async fn branch_options_in_the_configuration_do_not_turn_a_merge_into_something_else() {
    // `--squash` with a fast-forward and `--no-commit` with a merge commit both make Git exit with
    // success while the destination stays where it was.
    for (options, no_fast_forward) in [("--squash", false), ("--no-commit", true), ("--squash", true)] {
        for topic in [Feature, Release] {
            let flow = Flow::with_topic(topic).await;
            for branch in ["main", "develop"] {
                flow.git(&["config", &format!("branch.{branch}.mergeOptions"), options])
                    .await;
            }
            let before = flow.state().await;
            let result = flow
                .apply(with(finish(topic, "one"), json!({ "noFastForward": no_fast_forward })))
                .await;
            assert_applied(&result);
            flow.assert_finished(
                &before,
                topic,
                &Options {
                    no_fast_forward,
                    ..DEFAULTS
                },
            )
            .await;
        }
    }
}

/// A finished topic whose upstream has only its first commit. `git branch --delete` compares with
/// the upstream when there is one, not with HEAD.
#[tokio::test]
async fn deletes_a_topic_whose_upstream_lacks_its_last_commits() {
    let flow = Flow::with_topic(Feature).await;
    let pushed = flow.rev("HEAD~1").await;
    flow.git(&["update-ref", "refs/remotes/origin/feature/one", &pushed])
        .await;
    flow.git(&["config", "remote.origin.url", "https://example.test/repository.git"])
        .await;
    flow.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"])
        .await;
    flow.git(&["branch", "--set-upstream-to=origin/feature/one"]).await;
    let before = flow.state().await;
    let probe = Probe::new();
    let result = flow.apply_with(&probe, finish(Feature, "one")).await;
    assert_applied(&result);
    assert_eq!(changes(&result), [None, Some("refs/heads/feature/one"), None]);
    flow.assert_finished(&before, Feature, &DEFAULTS).await;
    assert_eq!(flow.rev("refs/remotes/origin/feature/one").await, pushed);
    let config = flow.git(&["config", "--local", "--list"]).await;
    assert!(!config.contains("branch.feature/one."), "{config}");
    assert!(probe.calls.lock().unwrap().iter().all(|(args, _)| args[0] != "push"));
}

const NEW_COMMITS: &str = "The branch 'release/one' has new commits that this finish did not merge. \
    It has been retained. Stop this finish to keep working on it.";

/// Interrupts a release finish right before the topic is deleted, when all merges are done.
async fn before_deletion() -> (Flow, State) {
    let flow = Flow::with_topic(Release).await;
    let input = flow.request(finish(Release, "one")).await;
    let error = apply_git_flow_action(&Probe::failing(6, Fault::CancelBefore), &input)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let state = flow.state().await;
    assert_eq!(state.journal.as_ref().unwrap().next, 2);
    (flow, state)
}

async fn assert_retained(flow: &Flow, message: &str) {
    let before = flow.state().await;
    let probe = Probe::new();
    let result = flow.apply_with(&probe, json!({ "kind": "continue" })).await;
    assert_blocked(&result, Reason::Other, message);
    assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
    assert_eq!(flow.state().await, before);
    assert!(before.branches.contains_key("release/one"));
}

#[tokio::test]
async fn keeps_a_topic_that_moved_after_it_was_merged() {
    let (flow, _) = before_deletion().await;
    let late = flow.commit_on("release/one", "late.txt", "late\n").await;
    assert_retained(&flow, NEW_COMMITS).await;
    assert_eq!(flow.rev("release/one").await, late);
    // A topic that only went back has nothing new, and is kept as well.
    flow.git(&["branch", "--force", "release/one", "release/one~2"]).await;
    let message = "The topic changed before branch cleanup. Its branch has been retained.";
    assert_retained(&flow, message).await;
    // Stopping leaves it for further work.
    assert_applied(&flow.apply(json!({ "kind": "stop" })).await);
    assert!(flow.state().await.branches.contains_key("release/one"));
}

#[tokio::test]
async fn keeps_a_topic_a_destination_lost_while_the_finish_was_stopped() {
    let (flow, state) = before_deletion().await;
    flow.git(&["branch", "--force", "main", "main~1"]).await;
    assert_ne!(flow.rev("main").await, state.branches["main"]);
    let message = "The completed destination 'main' changed. Stop and review the finish.";
    assert_retained(&flow, message).await;
}

/// Changes made by the last checkout's own hook come after every earlier check, so only the
/// comparison at the deletion itself can see them.
#[cfg(unix)]
#[tokio::test]
async fn compares_again_at_the_deletion_itself() {
    let lost = "The destination 'main' no longer contains the topic. Its branch has been retained.";
    for (command, message) in [
        ("git update-ref refs/heads/main main~1", lost),
        (
            "git update-ref refs/heads/release/one $(git commit-tree -p release/one -m late release/one^{tree})",
            NEW_COMMITS,
        ),
    ] {
        let flow = Flow::with_topic(Release).await;
        let topic = flow.rev("release/one").await;
        flow.hook(
            "post-checkout",
            &format!("if git merge-base --is-ancestor {topic} develop; then {command}; fi"),
        );
        let result = flow.apply(finish(Release, "one")).await;
        assert_blocked(&result, Reason::Other, message);
        assert_eq!(changes(&result), [None, None, Some("refs/tags/vone")]);
        let state = flow.state().await;
        assert!(state.branches.contains_key("release/one"));
        assert_eq!(state.journal.unwrap().next, 2);
    }
}

/// Does something of another program's just before a command.
struct Beforehand<F> {
    command: &'static str,
    act: F,
}

#[async_trait]
impl<F: Fn() + Send + Sync> GitRun for Beforehand<F> {
    fn executable(&self) -> String {
        test_runner().executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args[0] == self.command {
            (self.act)();
        }
        test_runner().run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        test_runner().version().await
    }
}

/// Nothing passes between the comparison and the deletion: Git does both in one step.
#[tokio::test]
async fn keeps_a_commit_that_another_program_adds_to_the_topic_at_the_last_moment() {
    let flow = Flow::with_topic(Feature).await;
    flow.git(&["config", "branch.feature/one.description", "kept"]).await;
    let late = flow
        .git(&["commit-tree", "-p", "feature/one", "-m", "late", "feature/one^{tree}"])
        .await;
    // Git's own reference file, as the late commit of another program leaves it.
    let (path, content) = (flow.git_dir.join("refs/heads/feature/one"), format!("{late}\n"));
    let runner = Beforehand {
        command: "update-ref",
        act: move || std::fs::write(&path, &content).unwrap(),
    };
    let result = flow.apply_with(&runner, finish(Feature, "one")).await;
    assert_blocked(
        &result,
        Reason::Other,
        "The branch 'feature/one' has new commits that this finish did not merge. It has been retained. Stop this finish to keep working on it.",
    );
    assert_eq!(flow.rev("feature/one").await, late);
    assert_eq!(flow.git(&["config", "branch.feature/one.description"]).await, "kept");
}

/// What `git branch --delete` refuses is refused here too.
#[tokio::test]
async fn keeps_a_topic_that_another_worktree_uses() {
    let (flow, _) = before_deletion().await;
    let linked = flow.repository.sibling("linked");
    let path = linked.to_str().unwrap();
    flow.git(&["worktree", "add", "--quiet", path, "release/one"]).await;
    let message = format!(
        "'release/one' is checked out in the worktree at {}. The topic branch has been retained.",
        // As Git writes it.
        if cfg!(windows) {
            path.replace('\\', "/")
        } else {
            path.to_owned()
        }
    );
    let assert_kept = async |message: &str| {
        let result = flow.apply(json!({ "kind": "continue" })).await;
        assert_blocked(&result, Reason::Other, message);
        assert!(flow.state().await.branches.contains_key("release/one"));
    };
    assert_kept(&message).await;

    // Git detaches HEAD while it rebases, and returns to the branch afterwards.
    let git_in = async |args: &[&str]| flow.repository.git_in(&linked, args).await;
    git_in(&["checkout", "--quiet", "--detach"]).await;
    let state = PathBuf::from(git_in(&["rev-parse", "--absolute-git-dir"]).await);
    let unfinished = "'release/one' belongs to a rebase or bisect that is not finished in this repository. Finish or abort it first. The topic branch has been retained.";
    for (file, content) in [
        ("rebase-merge/head-name", "refs/heads/release/one\n"),
        ("rebase-apply/head-name", "refs/heads/release/one\n"),
        ("rebase-merge/update-refs", "refs/heads/release/one\n0\n0\n"),
        ("BISECT_START", "release/one\n"),
    ] {
        let file = state.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        assert_kept(unfinished).await;
        std::fs::remove_file(&file).unwrap();
    }
    assert_applied(&flow.apply(json!({ "kind": "continue" })).await);
    assert!(!flow.state().await.branches.contains_key("release/one"));
}

/// Control characters take six bytes each in the journal, so a message the contract accepts can
/// make a journal its reader refuses.
#[tokio::test]
async fn refuses_a_tag_message_whose_journal_could_not_be_read_back() {
    let message = "The tag message is too long to be saved with this finish. Shorten it and try again.";
    let with_message = |text: String| with(finish(Release, "one"), json!({ "tagMessage": text }));
    let flow = Flow::with_topic(Release).await;
    let before = flow.state().await;
    let action = with_message("\u{1}".repeat(65_536));
    assert_refused(&flow, action, Reason::Other, message).await;
    let leftovers = std::fs::read_dir(&flow.git_dir)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("git-workbench-gitflow")
        })
        .count();
    assert_eq!(leftovers, 0);

    // A journal that fits only until the results are added to it is refused as well.
    let input = flow.request(with_message("x".into())).await;
    let interrupted = apply_git_flow_action(&Probe::failing(0, Fault::CancelBefore), &input).await;
    assert!(interrupted.unwrap_err().is_cancelled());
    let size = std::fs::metadata(flow.git_dir.join(GIT_FLOW_JOURNAL_FILE))
        .unwrap()
        .len();
    assert_applied(&flow.apply(json!({ "kind": "stop" })).await);
    flow.git(&["checkout", "--quiet", "release/one"]).await;
    let room = 256 * 1024 - (usize::try_from(size).unwrap() - 1);
    let text = "\u{1}".repeat(room / 6) + &"x".repeat(room % 6);
    assert_refused(&flow, with_message(text), Reason::Other, message).await;

    // The longest message without that expansion is saved and used.
    let text = "語".repeat(65_536);
    assert_applied(&flow.apply(with_message(text.clone())).await);
    flow.assert_finished(&before, Release, &DEFAULTS).await;
    let stored = flow.git(&["tag", "--list", "--format=%(contents)", "vone"]).await;
    assert!(stored == text, "the whole message is in the tag");
}

/// Git replaces an ignored file without a word where a branch has a file of that name.
#[tokio::test]
async fn an_ignored_file_that_a_destination_tracks_stops_the_finish_and_can_be_moved_away() {
    let flow = Flow::with_topic(Feature).await;
    flow.commit_on("develop", "built", "tracked\n").await;
    flow.repository.ignore("built");
    flow.repository.write("built", "mine\n");
    let refused = flow.apply(finish(Feature, "one")).await;
    assert_blocked(
        &refused,
        Reason::Other,
        "Git ignores 'built' here, and the checkout would overwrite it, so it was not started. Move or rename it \
         first, then try again.",
    );
    assert_eq!(flow.read("built"), "mine\n");
}
