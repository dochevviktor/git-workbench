//! Cancellation, restarts, and commands that fail after their work was done.

use tokio_util::sync::CancellationToken;

use super::*;

/// The commands of a finish of `topic` with the default options.
fn steps(topic: RepositoryGitFlowType) -> usize {
    match topic {
        Feature => 4,
        Release | Hotfix => 7,
    }
}

#[tokio::test]
async fn a_finish_interrupted_at_any_command_continues_with_exactly_the_remaining_steps() {
    for topic in [Feature, Release, Hotfix] {
        for no_fast_forward in [true, false] {
            for position in 0..steps(topic) {
                for fault in [Fault::CancelBefore, Fault::CancelAfter] {
                    let label = format!("{topic:?} {no_fast_forward} {position} {fault:?}");
                    let flow = Flow::with_topic(topic).await;
                    let before = flow.state().await;
                    let probe = Probe::failing(position, fault);
                    let input = flow
                        .request(with(finish(topic, "one"), json!({ "noFastForward": no_fast_forward })))
                        .await;
                    let error = apply_git_flow_action(&probe, &input).await.unwrap_err();
                    assert!(error.is_cancelled(), "{label}: {error:?}");
                    assert_eq!(probe.writes().len(), position + 1, "{label}");
                    assert!(flow.journal_exists(), "{label}");
                    let interrupted = flow.state().await;

                    let resumed = Probe::new();
                    let result = flow.apply_with(&resumed, json!({ "kind": "continue" })).await;
                    assert!(result.is_applied(), "{label}: {result:?}");
                    let options = Options {
                        no_fast_forward,
                        ..DEFAULTS
                    };
                    flow.assert_finished(&before, topic, &options).await;

                    // A branch or tag the first attempt changed was not touched again.
                    let after = flow.state().await;
                    for branch in ["main", "develop"] {
                        if interrupted.branches[branch] != before.branches[branch] {
                            assert_eq!(after.branches[branch], interrupted.branches[branch], "{label}");
                        }
                    }
                    let ran = |command: &str| {
                        let count = |probe: &Probe| probe.writes().iter().filter(|args| args[0] == command).count();
                        count(&probe) + count(&resumed)
                    };
                    let repeated = usize::from(fault == Fault::CancelBefore);
                    let stopped_at = probe.writes().last().unwrap()[0].clone();
                    for (command, times) in [
                        ("merge", if topic == Feature { 1 } else { 2 }),
                        ("tag", usize::from(topic != Feature)),
                        ("update-ref", 1),
                    ] {
                        let again = if stopped_at == command { repeated } else { 0 };
                        assert_eq!(ran(command), times + again, "{label} {command}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_step_that_completed_although_git_failed_is_not_repeated_or_lost() {
    for topic in [Feature, Release, Hotfix] {
        for position in 0..steps(topic) {
            let flow = Flow::with_topic(topic).await;
            let before = flow.state().await;
            let probe = Probe::failing(position, Fault::FailAfter);
            let result = flow.apply_with(&probe, finish(topic, "one")).await;
            assert!(result.is_applied(), "{topic:?} {position}: {result:?}");
            assert_eq!(probe.writes().len(), steps(topic));
            assert!(result.output().contains("reported failure"));
            flow.assert_finished(&before, topic, &DEFAULTS).await;
        }
    }
}

#[tokio::test]
async fn recognizes_a_completed_merge_interrupted_before_journaling_its_result() {
    let flow = Flow::initialized("").await;
    assert_applied(&flow.apply(start(Hotfix, "3.0")).await);
    flow.commit("hotfix.txt", "fix\n", "fix").await;
    // The second command is the merge into production.
    let input = flow
        .request(with(finish(Hotfix, "3.0"), json!({ "keepBranch": true })))
        .await;
    let error = apply_git_flow_action(&Probe::failing(1, Fault::CancelAfter), &input)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let production = flow.rev("main").await;
    assert_eq!(flow.state().await.journal.unwrap().next, 0);

    let result = flow.apply(json!({ "kind": "continue" })).await;
    assert_applied(&result);
    assert_eq!(result.context().pending_finish, None);
    assert_eq!(flow.rev("main").await, production);
    assert!(flow.state().await.branches.contains_key("hotfix/3.0"));
    assert_eq!(flow.git(&["show", "develop:hotfix.txt"]).await, "fix");
}

#[tokio::test]
async fn a_cancelled_token_stops_before_the_next_command() {
    let flow = Flow::with_topic(Release).await;
    let before = flow.state().await;
    let token = CancellationToken::new();
    let mut input = flow.request(finish(Release, "one")).await;
    input.cancel = Some(token.clone());
    input.on_command = Some(Arc::new(move |args| {
        if args[0] == "tag" {
            token.cancel();
        }
    }));
    let error = apply_git_flow_action(&*test_runner(), &input).await.unwrap_err();
    assert!(error.is_cancelled());
    let state = flow.state().await;
    let journal = state.journal.unwrap();
    assert_eq!((journal.next, journal.tagged), (1, false));
    assert_eq!(journal.targets[0].result.as_ref(), Some(&state.branches["main"]));
    assert_eq!(state.branches["develop"], before.branches["develop"]);
    assert!(state.tags.is_empty());

    // Abandoned here, the completed merge stays and everything else is untouched.
    assert_applied(&flow.apply(json!({ "kind": "stop" })).await);
    let stopped = flow.state().await;
    assert_eq!((stopped.branches, stopped.journal), (state.branches, None));
}

#[cfg(unix)]
#[tokio::test]
async fn a_merge_stopped_while_it_runs_can_be_continued() {
    let flow = Flow::with_topic(Feature).await;
    let before = flow.state().await;
    let marker = flow.repository.sibling("hook-started");
    flow.hook(
        "pre-merge-commit",
        &format!("touch '{}'; exec sleep 60", marker.display()),
    );
    let token = CancellationToken::new();
    let mut input = flow.request(finish(Feature, "one")).await;
    input.cancel = Some(token.clone());
    let runner = test_runner();
    let (result, ()) = tokio::join!(apply_git_flow_action(&*runner, &input), async {
        while !marker.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        token.cancel();
    });
    assert!(result.unwrap_err().is_cancelled());
    let state = flow.state().await;
    assert_eq!(state.branches, before.branches);
    assert_eq!(state.journal.unwrap().next, 0);

    flow.remove_hook("pre-merge-commit");
    let result = flow.apply(json!({ "kind": "continue" })).await;
    if !result.is_applied() {
        // Git was stopped before it recorded the merge: the half-written merge is discarded first.
        flow.git(&["reset", "--quiet", "--hard"]).await;
        assert_applied(&flow.apply(json!({ "kind": "continue" })).await);
    }
    flow.assert_finished(&before, Feature, &DEFAULTS).await;
}

#[cfg(unix)]
#[tokio::test]
async fn hooks_that_fail_after_a_step_do_not_stop_the_finish() {
    for topic in [Feature, Release, Hotfix] {
        let flow = Flow::with_topic(topic).await;
        let log = flow.repository.sibling("hooks.log");
        for hook in ["post-checkout", "post-merge", "post-commit"] {
            flow.hook(
                hook,
                &format!("echo {hook} >> '{}'; echo {hook} >&2; exit 3", log.display()),
            );
        }
        let before = flow.state().await;
        let result = flow.apply(finish(topic, "one")).await;
        assert_applied(&result);
        assert_eq!(
            result.message(),
            format!(
                "Finished {}'. The checkout completed, but a hook reported a failure.",
                topic_branch(topic).replace('/', " '")
            )
        );
        assert!(result.output().contains("post-checkout"));
        flow.assert_finished(&before, topic, &DEFAULTS).await;
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("post-checkout") && log.contains("post-merge"), "{log}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_that_refuses_the_merge_commit_leaves_a_finish_that_can_be_continued() {
    let flow = Flow::with_topic(Release).await;
    let before = flow.state().await;
    flow.hook("pre-merge-commit", "echo refused >&2; exit 1");
    let result = flow.apply(finish(Release, "one")).await;
    assert_blocked(
        &result,
        Reason::Other,
        "Git could not complete the Git-flow action. Its output is shown below.",
    );
    assert!(result.output().contains("refused"));
    let state = flow.state().await;
    assert_eq!(state.branches, before.branches);
    assert_eq!(state.merge_head.as_ref(), Some(&before.branches["release/one"]));
    assert_eq!(state.journal.unwrap().next, 0);
    flow.remove_hook("pre-merge-commit");
    assert_applied(&flow.apply(json!({ "kind": "continue" })).await);
    flow.assert_finished(&before, Release, &DEFAULTS).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_checkout_that_did_not_happen_stays_a_failed_step() {
    let flow = Flow::with_topic(Feature).await;
    let before = flow.state().await;
    let lock = flow.git_dir.join("index.lock");
    std::fs::write(&lock, "").unwrap();
    let result = flow.apply(finish(Feature, "one")).await;
    assert_eq!(result.reason(), Some(Reason::Other), "{result:?}");
    assert!(result.output().contains("index.lock"));
    let state = flow.state().await;
    assert_eq!((&state.branches, &state.head), (&before.branches, &before.head));
    assert_eq!(state.journal.unwrap().next, 0);
    std::fs::remove_file(&lock).unwrap();
    assert_applied(&flow.apply(json!({ "kind": "continue" })).await);
    flow.assert_finished(&before, Feature, &DEFAULTS).await;
}
