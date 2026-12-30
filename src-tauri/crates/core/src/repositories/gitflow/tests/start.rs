//! Initializing and starting topics.

use super::*;

const KEYS: [&str; 6] = [
    "gitflow.branch.master",
    "gitflow.branch.develop",
    "gitflow.prefix.feature",
    "gitflow.prefix.release",
    "gitflow.prefix.hotfix",
    "gitflow.prefix.versiontag",
];

fn initialize(config: Value) -> Value {
    json!({ "kind": "initialize", "config": config })
}

#[tokio::test]
async fn initializes_and_completes_feature_release_and_hotfix_lifecycles() {
    let flow = Flow::plain().await;
    let unconfigured = flow.context().await;
    assert_eq!(unconfigured.status, RepositoryGitFlowStatus::Unconfigured);
    let capabilities = &unconfigured.capabilities;
    assert!(capabilities.can_initialize && !capabilities.can_start && !capabilities.can_finish);

    let result = flow.apply(initialize(configuration(None))).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Git-flow is initialized and created 'develop'.");
    assert_eq!(changes(&result), [Some("refs/heads/develop"), None, None]);
    let state = flow.state().await;
    assert_eq!(state.head, "refs/heads/main");
    assert_eq!(state.branches["develop"], state.branches["main"]);
    for (key, value) in KEYS
        .iter()
        .zip(["main", "develop", "feature/", "release/", "hotfix/", ""])
    {
        assert_eq!(flow.git(&["config", "--local", "--get", key]).await, value);
    }

    // The context of each result is what the next action is based on.
    let next = |result: &RepositoryGitFlowActionResult, action: Value| {
        let action = with(action, json!({ "snapshot": result.context().snapshot }));
        GitFlowActionInput::new(flow.input(), serde_json::from_value(action).unwrap())
    };
    let started = apply_git_flow_action(&*test_runner(), &next(&result, start(Feature, "settings")))
        .await
        .unwrap();
    assert_applied(&started);
    assert_eq!(started.message(), "Started feature 'settings'.");
    assert_eq!(changes(&started), [Some("refs/heads/feature/settings"), None, None]);
    assert_eq!(started.context().head.name.as_deref(), Some("feature/settings"));

    let mut production = flow.rev("main").await;
    for (topic, name, file, tag) in [
        (Feature, "settings", "settings.txt", None),
        (Release, "1.0.0", "VERSION", Some("refs/tags/1.0.0")),
        (Hotfix, "1.0.1", "fix.txt", Some("refs/tags/1.0.1")),
    ] {
        if topic != Feature {
            assert_applied(&flow.apply(start(topic, name)).await);
        }
        flow.commit(file, "content\n", name).await;
        let finished = flow
            .apply(with(finish(topic, name), json!({ "tagMessage": "Release" })))
            .await;
        assert_applied(&finished);
        assert_eq!(changes(&finished)[2], tag);
        let state = flow.state().await;
        assert_eq!(state.head, "refs/heads/develop");
        assert_eq!(state.branches.keys().collect::<Vec<_>>(), ["develop", "main"]);
        assert_eq!(flow.git(&["show", &format!("develop:{file}")]).await, "content");
        match tag {
            None => assert_eq!(state.branches["main"], production),
            Some(_) => assert_eq!(state.tags[name], ("tag".into(), state.branches["main"].clone())),
        }
        production = state.branches["main"].clone();
    }
}

#[tokio::test]
async fn initializes_with_an_existing_develop_branch_without_moving_it() {
    let flow = Flow::plain().await;
    flow.git(&["branch", "develop"]).await;
    let develop = flow.commit_on("develop", "develop.txt", "develop\n").await;
    let result = flow.apply(initialize(configuration(Some("v")))).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Git-flow is configured for 'main' and 'develop'.");
    assert_eq!(changes(&result), [None; 3]);
    assert_eq!(flow.rev("develop").await, develop);

    let result = flow.apply(initialize(configuration(None))).await;
    let message = "Git-flow is already initialized in this repository.";
    assert_blocked(&result, Reason::AlreadyConfigured, message);
}

#[tokio::test]
async fn refuses_to_initialize_without_changing_anything() {
    let flow = Flow::plain().await;
    let before = flow.state().await;
    let refusals = [
        (
            json!({ "productionBranch": "trunk" }),
            Reason::MissingBase,
            "The production branch 'trunk' does not exist.",
        ),
        (
            json!({ "developBranch": "main" }),
            Reason::InvalidConfig,
            "Production and develop must be different branches.",
        ),
        (
            json!({ "hotfixPrefix": "feature/" }),
            Reason::InvalidConfig,
            "Feature, release, and hotfix prefixes must be different.",
        ),
    ];
    for (change, reason, message) in refusals {
        let probe = Probe::new();
        let action = initialize(with(configuration(None), change));
        assert_blocked(&flow.apply_with(&probe, action).await, reason, message);
        assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
    }
    assert_eq!(flow.state().await, before);
    assert_eq!(flow.context().await.status, RepositoryGitFlowStatus::Unconfigured);

    // Nothing initialize could add makes these usable.
    for (key, value) in [("gitflow.prefix.feature", "feature"), ("gitflow.prefix.feature", "")] {
        flow.git(&["config", "gitflow.branch.master", "main"]).await;
        flow.git(&["config", key, value]).await;
        let context = flow.context().await;
        assert!(!context.capabilities.can_initialize);
        assert_eq!(context.message, "The gitflow.* configuration is incomplete.");
        let result = flow.apply(initialize(configuration(None))).await;
        assert_blocked(&result, Reason::InvalidConfig, REPAIR);
    }
}

const REPAIR: &str = "Repair the existing gitflow.* configuration before initializing it again.";
const INCOMPLETE: &str = "The gitflow.* configuration is incomplete. Initialize Git-flow again to complete it.";

async fn stored(flow: &Flow) -> String {
    flow.git(&["config", "--local", "--get-regexp", "^gitflow\\."]).await
}

#[tokio::test]
async fn an_interrupted_initialize_is_completed_by_initializing_again() {
    let expected = {
        let flow = Flow::initialized("v").await;
        let mut lines: Vec<String> = stored(&flow).await.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    // Position 0 creates the develop branch, 1 to 6 write the keys.
    for position in 0..=6 {
        for fault in [Fault::CancelBefore, Fault::CancelAfter] {
            let label = format!("{position} {fault:?}");
            let flow = Flow::plain().await;
            let action = initialize(configuration(Some("v")));
            let input = flow.request(action.clone()).await;
            let error = apply_git_flow_action(&Probe::failing(position, fault), &input)
                .await
                .unwrap_err();
            assert!(error.is_cancelled(), "{label}");
            let written = position - usize::from(fault == Fault::CancelBefore && position > 0);
            let context = flow.context().await;
            let capabilities = &context.capabilities;
            let result = flow.apply(action).await;
            if written == 6 {
                assert_eq!(context.config.unwrap().tag_prefix.as_deref(), Some("v"));
                assert_eq!(result.reason(), Some(Reason::AlreadyConfigured), "{label}");
            } else {
                assert!(capabilities.can_initialize && !capabilities.can_start, "{label}");
                if written == 0 {
                    assert_eq!(context.status, RepositoryGitFlowStatus::Unconfigured, "{label}");
                    assert_eq!(capabilities.initialize_reason, None);
                } else {
                    assert_eq!(context.status, RepositoryGitFlowStatus::Invalid, "{label}");
                    assert_eq!(context.message, INCOMPLETE);
                    assert_eq!(capabilities.initialize_reason.as_deref(), Some(INCOMPLETE));
                    assert_eq!(capabilities.start_reason.as_deref(), Some(INCOMPLETE));
                }
                assert_applied(&result);
            }
            let mut lines: Vec<String> = stored(&flow).await.lines().map(str::to_owned).collect();
            lines.sort();
            assert_eq!(lines, expected, "{label}");
            let state = flow.state().await;
            assert_eq!(state.branches["develop"], state.branches["main"]);
            assert_eq!(state.head, "refs/heads/main");
            assert!(flow.context().await.capabilities.can_start);
        }
    }
}

#[tokio::test]
async fn completing_a_configuration_never_changes_a_key_that_is_set() {
    for (key, value, shown) in [
        ("gitflow.branch.develop", "dev", "'dev'"),
        ("gitflow.prefix.feature", "feat/", "'feat/'"),
        ("gitflow.prefix.versiontag", "release-", "'release-'"),
        ("gitflow.prefix.versiontag", "", "an empty value"),
    ] {
        let flow = Flow::plain().await;
        flow.git(&["config", key, value]).await;
        flow.git(&["config", "gitflow.branch.master", "main"]).await;
        let field = match key {
            "gitflow.branch.develop" => "developBranch",
            "gitflow.prefix.feature" => "featurePrefix",
            _ => "tagPrefix",
        };
        let context = flow.context().await;
        assert!(context.capabilities.can_initialize);
        // The dialog starts from what is there.
        assert_eq!(
            serde_json::to_value(&context.stored).unwrap(),
            json!({ "productionBranch": "main", field: value })
        );
        let before = (flow.state().await, stored(&flow).await);
        let probe = Probe::new();
        let result = flow.apply_with(&probe, initialize(configuration(Some("v")))).await;
        let message = format!("{REPAIR} The key '{key}' is already set to {shown}.");
        assert_blocked(&result, Reason::InvalidConfig, &message);
        assert_eq!(probe.writes(), Vec::<Vec<String>>::new());
        assert_eq!((flow.state().await, stored(&flow).await), before);

        // With the stored value the rest is added.
        let config = with(configuration(Some("v")), json!({ field: value }));
        assert_applied(&flow.apply(initialize(config)).await);
        assert_eq!(flow.git(&["config", "--local", "--get", key]).await, value);
        assert_eq!(flow.context().await.stored, None);
    }

    // Local changes stand in the way of completing it like of everything else.
    let flow = Flow::plain().await;
    flow.git(&["config", "gitflow.branch.master", "main"]).await;
    std::fs::write(flow.cwd.join("new.txt"), "new\n").unwrap();
    let context = flow.context().await;
    let message = "Save, commit, or stash local changes before using Git-flow.";
    assert!(!context.capabilities.can_initialize);
    assert_eq!(context.capabilities.initialize_reason.as_deref(), Some(message));
    let result = flow.apply(initialize(configuration(None))).await;
    assert_blocked(&result, Reason::Dirty, message);
}

#[tokio::test]
async fn starts_each_topic_from_its_base() {
    for (topic, base) in [(Feature, "develop"), (Release, "develop"), (Hotfix, "main")] {
        let flow = Flow::initialized("v").await;
        flow.commit_on("main", "main.txt", "main\n").await;
        flow.commit_on("develop", "develop.txt", "develop\n").await;
        let before = flow.state().await;
        assert_applied(&flow.apply(start(topic, "one")).await);
        let after = flow.state().await;
        let mut branches = before.branches.clone();
        branches.insert(topic_branch(topic).into(), before.branches[base].clone());
        assert_eq!(after.branches, branches);
        assert_eq!(after.head, format!("refs/heads/{}", topic_branch(topic)));
        assert_eq!((after.status.as_str(), after.journal), ("", None));
        let topics = flow.context().await.branches;
        assert_eq!(topics.len(), 1);
        assert_eq!(
            (topics[0].kind, topics[0].name.as_str(), topics[0].base_branch.as_str()),
            (topic, "one", base)
        );
    }
}

#[tokio::test]
async fn refuses_to_start_a_topic_without_changing_anything() {
    let flow = Flow::plain().await;
    let message = "Initialize Git-flow before starting a topic.";
    assert_blocked(&flow.apply(start(Feature, "one")).await, Reason::Unconfigured, message);

    let flow = Flow::with_topic(Hotfix).await;
    let before = flow.state().await;
    let message = "Finish the existing hotfix before starting another hotfix.";
    assert_blocked(&flow.apply(start(Hotfix, "two")).await, Reason::ActiveHotfix, message);
    assert_eq!(flow.state().await, before);

    flow.git(&["branch", "feature/one"]).await;
    let message = "The branch 'feature/one' already exists.";
    assert_blocked(&flow.apply(start(Feature, "one")).await, Reason::BranchExists, message);

    flow.git(&["branch", "-D", "develop"]).await;
    let message = "The feature base branch 'develop' does not exist.";
    assert_blocked(&flow.apply(start(Feature, "two")).await, Reason::MissingBase, message);

    flow.git(&["checkout", "--quiet", "--detach"]).await;
    let message = "Check out a committed branch before using Git-flow.";
    assert_blocked(&flow.apply(start(Feature, "two")).await, Reason::Detached, message);

    flow.git(&["config", "gitflow.prefix.feature", "feature"]).await;
    let message = "The gitflow.* configuration is invalid.";
    assert_blocked(&flow.apply(start(Feature, "two")).await, Reason::InvalidConfig, message);
}

#[tokio::test]
async fn refuses_stale_and_dirty_mutations_without_changing_refs() {
    let flow = Flow::initialized("v").await;
    let initialized = flow.context().await;
    let before = flow.state().await;
    std::fs::write(flow.cwd.join("local.txt"), "unsaved\n").unwrap();
    assert!(!flow.context().await.capabilities.can_start);
    let message = "Save, commit, or stash local changes before using Git-flow.";
    assert_blocked(&flow.apply(start(Feature, "blocked")).await, Reason::Dirty, message);
    std::fs::remove_file(flow.cwd.join("local.txt")).unwrap();
    assert_eq!(flow.state().await, before);

    flow.git(&["branch", "external"]).await;
    let action = with(start(Feature, "stale"), json!({ "snapshot": initialized.snapshot }));
    let input = GitFlowActionInput::new(flow.input(), serde_json::from_value(action).unwrap());
    let error = apply_git_flow_action(&*test_runner(), &input).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<GitFlowSnapshotError>(),
        Some(&GitFlowSnapshotError)
    );
    assert_eq!(
        error.to_string(),
        "The Git-flow configuration or branches changed after they were read. Refresh and try again."
    );
    assert!(!flow.state().await.branches.contains_key("feature/stale"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_failing_checkout_hook_does_not_hide_that_the_topic_was_started() {
    let flow = Flow::initialized("v").await;
    flow.hook("post-checkout", "echo hook says no >&2; exit 1");
    let result = flow.apply(start(Feature, "one")).await;
    assert_applied(&result);
    assert_eq!(
        result.message(),
        "Started feature 'one'. The checkout completed, but a hook reported a failure."
    );
    assert!(result.output().contains("hook says no"));
    assert_eq!(changes(&result), [Some("refs/heads/feature/one"), None, None]);
    assert_eq!(flow.state().await.head, "refs/heads/feature/one");
}

#[tokio::test]
async fn a_failed_start_reports_what_git_said() {
    let flow = Flow::initialized("v").await;
    // `feature` as a branch leaves no room for `feature/one`.
    flow.git(&["branch", "feature"]).await;
    let before = flow.state().await;
    let result = flow.apply(start(Feature, "one")).await;
    assert_blocked(
        &result,
        Reason::Other,
        "Git could not complete the Git-flow action. Its output is shown below.",
    );
    assert!(result.output().contains("feature"));
    assert_eq!(changes(&result), [None; 3]);
    assert_eq!(flow.state().await, before);
}
