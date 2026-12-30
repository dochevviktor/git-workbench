//! A finish that stops on a conflict: continued, abandoned, and guarded against outside changes.

use super::*;

const CONFLICT_MESSAGE: &str = "Git-flow stopped with conflicts. Resolve and continue or abort from Recovery.";

/// Every topic with each destination it can conflict in. The state is the one before the finish.
async fn each_conflict(check: impl AsyncFn(&Flow, RepositoryGitFlowType, &str, &State)) {
    for (topic, conflicting) in [
        (Feature, "develop"),
        (Release, "main"),
        (Release, "develop"),
        (Hotfix, "main"),
        (Hotfix, "develop"),
    ] {
        let (flow, before) = conflicted(topic, conflicting).await;
        check(&flow, topic, conflicting, &before).await;
    }
}

/// Starts a finish that stops while merging into `conflicting`, and asserts what it left.
async fn conflicted(topic: RepositoryGitFlowType, conflicting: &str) -> (Flow, State) {
    let flow = Flow::with_topic(topic).await;
    flow.commit("README.md", "topic\n", "topic readme").await;
    flow.commit_on(conflicting, "README.md", "destination\n").await;
    let before = flow.state().await;
    let result = flow.apply(finish(topic, "one")).await;
    assert_blocked(&result, Reason::Conflict, CONFLICT_MESSAGE);
    assert!(result.output().contains("CONFLICT"), "{}", result.output());

    let state = flow.state().await;
    let source = &before.branches[topic_branch(topic)];
    let journal = state.journal.expect("the finish is saved");
    assert_eq!(state.head, format!("refs/heads/{conflicting}"));
    assert_eq!(state.merge_head.as_ref(), Some(source));
    assert!(state.status.contains("UU README.md"), "{}", state.status);
    assert_eq!(state.branches[conflicting], before.branches[conflicting]);
    assert_eq!(state.branches[topic_branch(topic)], *source);

    let second = topic != Feature && conflicting == "develop";
    assert_eq!(journal.next, u8::from(second));
    assert_eq!(journal.tagged, second);
    assert_eq!(journal.targets.last().unwrap().result, None);
    if second {
        let main = &state.branches["main"];
        assert_eq!(journal.targets[0].result.as_ref(), Some(main));
        assert_eq!(
            flow.parents(main).await,
            [before.branches["main"].as_str(), source.as_str()]
        );
        assert_eq!(state.tags["vone"], ("tag".into(), main.clone()));
        assert_eq!(changes(&result), [None, None, Some("refs/tags/vone")]);
    } else {
        assert_eq!(state.branches, before.branches);
        assert!(state.tags.is_empty());
        assert_eq!(changes(&result), [None; 3]);
    }
    let pending = result.context().pending_finish.clone().expect("a pending finish");
    assert_eq!(pending.topic, topic);
    assert_eq!(
        (pending.name.as_str(), pending.source_full_name),
        ("one", format!("refs/heads/{}", topic_branch(topic)))
    );
    assert_eq!(pending.step, format!("Merge into {conflicting}"));
    (flow, before)
}

fn resume() -> Value {
    json!({ "kind": "continue" })
}

async fn resolve(flow: &Flow) {
    std::fs::write(flow.cwd.join("README.md"), "resolved\n").unwrap();
    flow.git(&["add", "README.md"]).await;
}

#[tokio::test]
async fn continues_after_the_conflict_was_resolved() {
    each_conflict(async |flow, topic, conflicting, before| {
        resolve(flow).await;
        let result = flow.apply(resume()).await;
        assert_applied(&result);
        assert_eq!(
            result.message(),
            format!("Finished {}'.", topic_branch(topic).replace('/', " '"))
        );
        flow.assert_finished(before, topic, &DEFAULTS).await;
        assert_eq!(
            flow.git(&["show", &format!("{conflicting}:README.md")]).await,
            "resolved"
        );
    })
    .await;
}

#[tokio::test]
async fn continues_after_the_conflict_was_resolved_and_committed() {
    each_conflict(async |flow, topic, conflicting, before| {
        resolve(flow).await;
        flow.git(&["commit", "--quiet", "--no-edit"]).await;
        let resolved = flow.rev("HEAD").await;
        assert_applied(&flow.apply(resume()).await);
        flow.assert_finished(before, topic, &DEFAULTS).await;
        assert_eq!(flow.rev(conflicting).await, resolved);
    })
    .await;
}

#[tokio::test]
async fn an_unresolved_conflict_cannot_be_continued() {
    each_conflict(async |flow, _, _, _| {
        let stopped = flow.state().await;
        let result = flow.apply(resume()).await;
        assert_blocked(
            &result,
            Reason::Other,
            "Resolve the pending merge before continuing Git-flow. Recovery can abort the current merge.",
        );
        assert_eq!(flow.state().await, stopped);
    })
    .await;
}

#[tokio::test]
async fn an_aborted_merge_is_tried_again_without_repeating_what_was_done() {
    each_conflict(async |flow, topic, conflicting, before| {
        let stopped = flow.state().await;
        flow.git(&["merge", "--abort"]).await;
        assert_blocked(&flow.apply(resume()).await, Reason::Conflict, CONFLICT_MESSAGE);
        assert_eq!(flow.state().await, stopped);
        // Continuing works from any branch once the merge is out of the way.
        flow.git(&["merge", "--abort"]).await;
        flow.git(&["checkout", "--quiet", topic_branch(topic)]).await;
        flow.git(&["config", &format!("branch.{conflicting}.mergeOptions"), "-Xours"])
            .await;
        assert_applied(&flow.apply(resume()).await);
        flow.assert_finished(before, topic, &DEFAULTS).await;
    })
    .await;
}

#[tokio::test]
async fn stopping_keeps_every_branch_tag_and_the_pending_merge() {
    each_conflict(async |flow, topic, _, before| {
        let stopped = flow.state().await;
        // Nothing else may start while a finish is saved.
        for action in [start(Feature, "two"), finish(topic, "one")] {
            let message = "Continue or stop the saved Git-flow finish first.";
            assert_blocked(&flow.apply(action).await, Reason::PendingOperation, message);
        }
        assert_eq!(flow.state().await, stopped);

        let probe = Probe::new();
        let result = flow.apply_with(&probe, json!({ "kind": "stop" })).await;
        assert_applied(&result);
        assert_eq!(
            result.message(),
            "Stopped Git-flow finish. Existing branches, tags, and any pending Git merge are retained."
        );
        assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
        assert_eq!(result.context().pending_finish, None);
        let state = flow.state().await;
        assert_eq!(
            state,
            State {
                journal: None,
                ..stopped.clone()
            }
        );
        // Each branch is where the journal said it was.
        for target in stopped.journal.as_ref().unwrap().targets.iter() {
            let expected = target.result.as_ref().unwrap_or(&target.before);
            assert_eq!(state.branches[&target.branch], *expected);
        }

        let result = flow.apply(resume()).await;
        assert_blocked(&result, Reason::Other, "There is no saved Git-flow finish.");
        flow.git(&["merge", "--abort"]).await;
        assert_eq!(
            flow.rev(topic_branch(topic)).await,
            before.branches[topic_branch(topic)]
        );
    })
    .await;
}

#[tokio::test]
async fn no_editor_is_started_for_a_message() {
    let (flow, before) = conflicted(Release, "develop").await;
    let marker = flow.repository.sibling("editor-ran");
    let editor = format!("touch '{}'; false", marker.display());
    flow.git(&["config", "core.editor", &editor]).await;
    flow.git(&["config", "sequence.editor", &editor]).await;
    resolve(&flow).await;
    assert_applied(&flow.apply(resume()).await);
    flow.assert_finished(&before, Release, &DEFAULTS).await;
    assert!(!marker.exists());
}

/// Continuing must refuse with `message` and change nothing.
async fn assert_cannot_continue(flow: &Flow, message: &str) {
    let stopped = flow.state().await;
    let result = flow.apply(resume()).await;
    assert_blocked(&result, Reason::Other, message);
    assert_eq!(flow.state().await, stopped);
    assert!(result.context().pending_finish.is_some());
}

/// A release stopped at its second merge, with that merge aborted.
async fn between_merges() -> Flow {
    let (flow, _) = conflicted(Release, "develop").await;
    flow.git(&["merge", "--abort"]).await;
    flow
}

#[tokio::test]
async fn refuses_to_continue_when_the_repository_no_longer_matches_the_plan() {
    let flow = between_merges().await;
    flow.git(&["config", "gitflow.prefix.versiontag", "w"]).await;
    let message = "Git-flow configuration changed. Stop this finish and review the branches.";
    assert_cannot_continue(&flow, message).await;
    flow.git(&["config", "gitflow.prefix.versiontag", "v"]).await;

    std::fs::write(flow.cwd.join("stray.txt"), "stray\n").unwrap();
    assert_cannot_continue(&flow, "Save or commit local changes before continuing Git-flow.").await;
    std::fs::remove_file(flow.cwd.join("stray.txt")).unwrap();

    let topic = flow.rev("release/one").await;
    flow.commit_on("release/one", "late.txt", "late\n").await;
    let message = "The topic changed during this finish. Stop and review it before starting again.";
    assert_cannot_continue(&flow, message).await;
    flow.git(&["branch", "-D", "release/one"]).await;
    let message = "The topic branch is missing. Stop this finish and review the retained results.";
    assert_cannot_continue(&flow, message).await;
    flow.git(&["branch", "release/one", &topic]).await;

    let main = flow.rev("main").await;
    flow.commit_on("main", "late.txt", "late\n").await;
    let message = "The completed destination 'main' changed. Stop and review the finish.";
    assert_cannot_continue(&flow, message).await;
    flow.git(&["branch", "--force", "main", &main]).await;

    let develop = flow.rev("develop").await;
    flow.commit("late.txt", "late\n", "late").await;
    let message = "The destination 'develop' changed outside this finish.";
    assert_cannot_continue(&flow, message).await;
    flow.git(&["reset", "--quiet", "--hard", &develop]).await;

    flow.git(&["checkout", "--quiet", "--detach"]).await;
    flow.git(&["branch", "-D", "develop"]).await;
    let result = flow.apply(resume()).await;
    assert_blocked(&result, Reason::Other, "The destination 'develop' is missing.");
    flow.git(&["branch", "develop", &develop]).await;

    let other = flow.repository.sibling("other");
    flow.git(&["worktree", "add", "--quiet", other.to_str().unwrap(), "develop"])
        .await;
    let result = flow.apply(resume()).await;
    let message = "The destination 'develop' is checked out in another worktree.";
    assert_blocked(&result, Reason::Other, message);
    flow.git(&["worktree", "remove", other.to_str().unwrap()]).await;

    flow.git(&["checkout", "--quiet", "develop"]).await;
    flow.git(&["branch", "unrelated", "develop~0"]).await;
    flow.commit_on("unrelated", "unrelated.txt", "unrelated\n").await;
    flow.git(&["merge", "--no-commit", "--no-ff", "unrelated"]).await;
    assert_cannot_continue(&flow, "The pending merge belongs to another source.").await;
}

#[tokio::test]
async fn refuses_a_tag_that_changed_during_the_finish() {
    for lightweight in [false, true] {
        let (flow, before) = conflicted(Release, "develop").await;
        resolve(&flow).await;
        flow.git(&["tag", "-d", "vone"]).await;
        if lightweight {
            flow.git(&["tag", "vone", "main"]).await;
        } else {
            flow.git(&["tag", "-a", "-m", "other", "vone", "main~1"]).await;
        }
        let result = flow.apply(resume()).await;
        let message = "The version tag changed during the finish. Review it before continuing.";
        assert_blocked(&result, Reason::Other, message);
        let state = flow.state().await;
        // The merge the user resolved is recorded, the topic is still there.
        assert_eq!(state.journal.as_ref().unwrap().next, 2);
        assert_eq!(state.branches["release/one"], before.branches["release/one"]);
        // Deleting it as well leaves the finish without a tag.
        flow.git(&["tag", "-d", "vone"]).await;
        assert_applied(&flow.apply(resume()).await);
        assert!(flow.state().await.tags.is_empty());
    }
}

#[tokio::test]
async fn does_not_create_a_tag_again_that_was_deleted_while_the_finish_was_stopped() {
    let (flow, before) = conflicted(Release, "develop").await;
    let main = flow.rev("main").await;
    resolve(&flow).await;
    flow.git(&["tag", "-d", "vone"]).await;
    let result = flow.apply(resume()).await;
    assert_applied(&result);
    assert_eq!(
        result.message(),
        "Finished release 'one'. The tag 'vone' was deleted before the finish ended and was not created again."
    );
    let state = flow.state().await;
    assert!(state.tags.is_empty() && state.journal.is_none());
    assert_eq!(state.branches["main"], main);
    assert!(!state.branches.contains_key("release/one"));
    assert_eq!(changes(&result)[2], None);
    assert!(before.branches.contains_key("release/one"));
}

#[tokio::test]
async fn a_tag_named_like_a_destination_does_not_prevent_continuing() {
    let (flow, _) = conflicted(Feature, "develop").await;
    flow.git(&["tag", "develop", "main"]).await;
    let context = flow.context().await;
    assert_eq!(context.head.name.as_deref(), Some("develop"));
    resolve(&flow).await;
    assert_applied(&flow.apply(resume()).await);
    let state = flow.state().await;
    assert_eq!((state.journal, state.merge_head), (None, None));
    assert!(!state.branches.contains_key("feature/one"));
}

/// Another program creates a file of the topic just before the merge, which Git then refuses.
struct Obstructed {
    inner: Arc<dyn GitRun>,
    path: PathBuf,
}

#[async_trait]
impl GitRun for Obstructed {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.first().is_some_and(|command| command == "merge") {
            std::fs::write(&self.path, "theirs\n").unwrap();
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn a_refused_merge_leaves_an_edit_in_an_assume_unchanged_file_alone() {
    let flow = Flow::with_topic(Feature).await;
    flow.commit("new.txt", "topic\n", "topic file").await;
    flow.commit_on("develop", "develop.txt", "develop\n").await;
    flow.git(&["update-index", "--assume-unchanged", "README.md"]).await;
    std::fs::write(flow.cwd.join("README.md"), "mine\n").unwrap();
    let runner = Obstructed {
        inner: test_runner(),
        path: flow.cwd.join("new.txt"),
    };
    let result = flow.apply_with(&runner, finish(Feature, "one")).await;
    assert!(!result.is_applied());
    assert!(
        result
            .output()
            .ends_with("Git is set to ignore changes to 'README.md'. The edits there were put back."),
        "{}",
        result.output()
    );
    assert_eq!(std::fs::read_to_string(flow.cwd.join("README.md")).unwrap(), "mine\n");
}
