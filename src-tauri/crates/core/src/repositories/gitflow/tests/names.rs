//! Names and prefixes from the request and from `.git/config` that Git must never see as an option
//! or as a malformed reference.

use super::*;

/// A topic name, or the last component of a prefix, that cannot be part of a reference.
const HOSTILE: [&str; 6] = ["-f", "a..b", "a b", "a\u{7}b", "a.lock", "a~1"];

/// Applies an action without the request validation, as a caller that forgot it would.
async fn apply_unvalidated(flow: &Flow, probe: &Probe, action: Value) -> RepositoryGitFlowActionResult {
    let action = with(action, json!({ "snapshot": flow.context().await.snapshot }));
    let input = GitFlowActionInput::new(flow.input(), serde_json::from_value(action).unwrap());
    apply_git_flow_action(probe, &input).await.unwrap()
}

async fn assert_nothing_ran(flow: &Flow, probe: &Probe, before: &State) {
    assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
    assert_eq!(flow.state().await, *before);
    assert!(!flow.journal_exists());
}

#[tokio::test]
async fn refuses_a_hostile_topic_name_before_changing_anything() {
    let flow = Flow::initialized("v").await;
    let before = flow.state().await;
    for topic in [Feature, Release, Hotfix] {
        for name in HOSTILE {
            let probe = Probe::new();
            let result = apply_unvalidated(&flow, &probe, start(topic, name)).await;
            let prefix = topic_branch(topic).trim_end_matches("one");
            let message = format!("Git does not accept '{prefix}{name}' as a branch name.");
            assert_blocked(&result, Reason::InvalidName, &message);
            assert_nothing_ran(&flow, &probe, &before).await;

            let probe = Probe::new();
            let result = apply_unvalidated(&flow, &probe, finish(topic, name)).await;
            assert_eq!(result.reason(), Some(Reason::BranchNotFound));
            assert_nothing_ran(&flow, &probe, &before).await;
        }
    }
}

#[tokio::test]
async fn refuses_a_hostile_configured_prefix() {
    for value in HOSTILE {
        let flow = Flow::initialized("v").await;
        flow.git(&["config", "gitflow.prefix.feature", &format!("{value}/")])
            .await;
        let before = flow.state().await;
        let probe = Probe::new();
        let result = apply_unvalidated(&flow, &probe, start(Feature, "one")).await;
        let (reason, message) = if value.starts_with('-') || value.contains('\u{7}') {
            // Outside the contract, so the whole configuration is reported as invalid.
            (
                Reason::InvalidConfig,
                "The gitflow.* configuration is invalid.".to_owned(),
            )
        } else {
            (
                Reason::InvalidName,
                format!("Git does not accept '{value}/one' as a branch name."),
            )
        };
        assert_blocked(&result, reason, &message);
        assert_nothing_ran(&flow, &probe, &before).await;
    }
}

#[tokio::test]
async fn refuses_a_hostile_configured_base_branch() {
    for value in HOSTILE {
        let flow = Flow::with_topic(Feature).await;
        flow.git(&["config", "gitflow.branch.develop", value]).await;
        let before = flow.state().await;
        for action in [start(Feature, "two"), finish(Feature, "one")] {
            let probe = Probe::new();
            let result = apply_unvalidated(&flow, &probe, action).await;
            assert!(
                matches!(result.reason(), Some(Reason::InvalidConfig | Reason::MissingBase)),
                "{value}: {result:?}"
            );
            assert_nothing_ran(&flow, &probe, &before).await;
        }
    }
}

#[tokio::test]
async fn refuses_a_tag_name_the_configured_prefix_makes_unusable() {
    for prefix in ["-", "--delete", "a..", "a b", "a\u{7}", "a.lock/"] {
        let flow = Flow::with_topic(Release).await;
        flow.git(&["config", "gitflow.prefix.versiontag", prefix]).await;
        let before = flow.state().await;
        let probe = Probe::new();
        let result = flow.apply_with(&probe, finish(Release, "one")).await;
        let message = format!("Git does not accept '{prefix}one' as a tag name.");
        assert_blocked(&result, Reason::InvalidName, &message);
        assert_nothing_ran(&flow, &probe, &before).await;
        // A feature has no tag, so the prefix does not concern it.
    }
}

#[tokio::test]
async fn refuses_to_initialize_with_hostile_names() {
    let flow = Flow::plain().await;
    let before = flow.state().await;
    let mut attempts = Vec::new();
    for value in HOSTILE {
        for key in ["productionBranch", "developBranch"] {
            let message = format!("Git does not accept '{value}' as a branch name.");
            attempts.push((json!({ key: value }), message));
        }
        for key in ["featurePrefix", "releasePrefix", "hotfixPrefix"] {
            let message = format!("Git does not accept the Git-flow prefix '{value}/'.");
            attempts.push((json!({ key: format!("{value}/") }), message));
        }
    }
    for value in ["-", "--unset", "a..", "a b", "a\u{7}", "a.lock/"] {
        let message = "Git does not accept that version tag prefix.".to_owned();
        attempts.push((json!({ "tagPrefix": value }), message));
    }
    for (change, message) in attempts {
        let probe = Probe::new();
        let config = with(configuration(None), change);
        let result = apply_unvalidated(&flow, &probe, json!({ "kind": "initialize", "config": config })).await;
        assert_blocked(&result, Reason::InvalidConfig, &message);
        assert_nothing_ran(&flow, &probe, &before).await;
    }
    assert_eq!(flow.context().await.status, RepositoryGitFlowStatus::Unconfigured);
}

#[tokio::test]
async fn refuses_a_name_too_long_to_be_listed_afterwards() {
    let flow = Flow::initialized("v").await;
    let before = flow.state().await;
    // Valid for Git, one component at a time, and valid as a request.
    let name = format!("{}/{}", "a".repeat(120), "b".repeat(130));
    let probe = Probe::new();
    let result = flow.apply_with(&probe, start(Feature, &name)).await;
    assert_eq!(result.reason(), Some(Reason::InvalidName));
    assert_nothing_ran(&flow, &probe, &before).await;
}

const UNUSABLE_HEAD: &str =
    "The current branch's name cannot be used with Git-flow here. Check out another branch first.";

/// A name Git allows and the contract does not carry must not take Git-flow away from the rest.
/// Windows has no file for a reference with a name as long as the one here.
#[cfg(not(windows))]
#[tokio::test]
async fn leaves_out_branches_whose_names_cannot_be_used() {
    let flow = Flow::with_topic(Feature).await;
    let usable = flow.context().await;
    let long = format!("{}/{}", "a".repeat(150), "b".repeat(150));
    flow.git(&["update-ref", "refs/heads/-f", "main"]).await;
    let context = flow.context().await;
    assert_eq!(context.local_branches, usable.local_branches);
    assert_eq!(
        context.message,
        "Git-flow is ready. Not shown: 1 branch whose name cannot be used with Git-flow here."
    );
    flow.git(&["update-ref", &format!("refs/heads/{long}"), "main"]).await;
    let context = flow.context().await;
    assert_eq!(context.local_branches, usable.local_branches);
    assert_eq!(context.branches, usable.branches);
    assert_eq!(context.capabilities, usable.capabilities);
    assert_eq!(
        context.message,
        "Git-flow is ready. Not shown: 2 branches whose names cannot be used with Git-flow here."
    );
    assert_eq!(usable.omitted, None);
    assert_eq!(
        context.omitted.as_deref(),
        Some("Not shown: 2 branches whose names cannot be used with Git-flow here.")
    );

    // The topic can be finished beside them, and they are not touched.
    let before = flow.state().await;
    assert_applied(&flow.apply(finish(Feature, "one")).await);
    flow.assert_finished(&before, Feature, &DEFAULTS).await;

    for name in ["-f", &long] {
        flow.git(&["symbolic-ref", "HEAD", &format!("refs/heads/{name}")]).await;
        flow.git(&["reset", "--quiet", "--hard"]).await;
        let context = flow.context().await;
        assert_eq!(context.head.name.as_deref(), Some(name));
        let capabilities = &context.capabilities;
        assert!(!capabilities.can_start && !capabilities.can_finish);
        assert_eq!(capabilities.start_reason.as_deref(), Some(UNUSABLE_HEAD));
        assert_eq!(capabilities.finish_reason.as_deref(), Some(UNUSABLE_HEAD));
        let before = flow.state().await;
        let result = flow.apply(start(Feature, "two")).await;
        assert_blocked(&result, Reason::InvalidName, UNUSABLE_HEAD);
        assert_eq!(flow.state().await, before);
    }
}

#[tokio::test]
async fn leaves_out_topics_whose_own_name_cannot_be_used() {
    let flow = Flow::with_topic(Feature).await;
    flow.git(&["branch", "hotfix/-x"]).await;
    let context = flow.context().await;
    assert_eq!(context.branches.len(), 1);
    assert!(context.local_branches.iter().any(|branch| branch.name == "hotfix/-x"));
    assert!(context.capabilities.can_start && context.capabilities.can_finish);
    assert_eq!(
        context.message,
        "Git-flow is ready. Not shown: 1 branch whose name cannot be used with Git-flow here."
    );
    // It is still an active hotfix.
    let message = "Finish the existing hotfix before starting another hotfix.";
    assert_blocked(&flow.apply(start(Hotfix, "two")).await, Reason::ActiveHotfix, message);

    flow.git(&["checkout", "--quiet", "hotfix/-x"]).await;
    let context = flow.context().await;
    assert!(context.capabilities.can_start && !context.capabilities.can_finish);
    assert_eq!(
        context.capabilities.finish_reason.as_deref(),
        Some("The current topic's name cannot be used with Git-flow here. Rename its branch before finishing it.")
    );
}

#[tokio::test]
async fn lists_the_first_thousand_topics_and_always_the_current_one() {
    let flow = Flow::with_topic(Hotfix).await;
    let main = flow.rev("main").await;
    let commands: String = (0..1_004)
        .map(|index| format!("create refs/heads/feature/{index:04} {main}\n"))
        .collect();
    let options = RunOptions::new(&flow.cwd).stdin(commands);
    test_runner()
        .run(&crate::git_args!["update-ref", "--stdin"], options)
        .await
        .unwrap();
    let context = flow.context().await;
    assert_eq!(context.branches.len(), 1_000);
    assert_eq!(context.local_branches.len(), 1_007);
    assert_eq!(context.message, "Git-flow is ready. Not shown: 5 more topics.");
    assert_eq!(context.branches[998].name, "0998");
    assert!(context.branches[999].is_head && context.branches[999].kind == Hotfix);
    assert!(context.capabilities.can_finish);

    flow.git(&["checkout", "--quiet", "main"]).await;
    assert_eq!(flow.context().await.branches[999].name, "0999");
    let message = "Finish the existing hotfix before starting another hotfix.";
    assert_blocked(&flow.apply(start(Hotfix, "two")).await, Reason::ActiveHotfix, message);
    flow.git(&["checkout", "--quiet", "hotfix/one"]).await;
    let before = flow.state().await;
    assert_applied(&flow.apply(finish(Hotfix, "one")).await);
    flow.assert_finished(&before, Hotfix, &DEFAULTS).await;
}
