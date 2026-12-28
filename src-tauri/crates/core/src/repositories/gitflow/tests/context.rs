//! Reading the context: configuration, topics, capabilities, the saved finish and the snapshot.

use super::*;

fn reasons(context: &RepositoryGitFlowContext) -> [Option<&str>; 3] {
    let capabilities = &context.capabilities;
    assert_eq!(capabilities.can_start, capabilities.start_reason.is_none());
    assert_eq!(capabilities.can_finish, capabilities.finish_reason.is_none());
    // An incomplete configuration can be initialized, and the reason says why it should be.
    if capabilities.initialize_reason.is_none() {
        assert!(capabilities.can_initialize);
    }
    [
        capabilities.initialize_reason.as_deref(),
        capabilities.start_reason.as_deref(),
        capabilities.finish_reason.as_deref(),
    ]
}

#[tokio::test]
async fn reports_what_each_state_allows() {
    let start_first = Some("Initialize Git-flow before starting a topic.");
    let finish_first = Some("Initialize Git-flow before finishing a topic.");
    let already = Some("Git-flow is already initialized.");

    let flow = Flow::plain().await;
    let context = flow.context().await;
    assert_eq!(context.message, "Git-flow is not initialized in this repository.");
    assert!(!context.configured && context.config.is_none() && context.clean);
    assert_eq!(reasons(&context), [None, start_first, finish_first]);

    std::fs::write(flow.cwd.join("new.txt"), "new\n").unwrap();
    let dirty = Some("Save, commit, or stash local changes before using Git-flow.");
    let context = flow.context().await;
    assert_eq!((context.clean, context.untracked_count), (false, 1));
    assert_eq!(reasons(&context), [dirty, start_first, finish_first]);

    let flow = Flow::initialized("v").await;
    let context = flow.context().await;
    assert_eq!(context.message, "Git-flow is ready.");
    assert!(context.configured);
    let no_topic = Some("Check out a feature, release, or hotfix branch to finish it.");
    assert_eq!(reasons(&context), [already, None, no_topic]);

    assert_applied(&flow.apply(start(Feature, "one")).await);
    assert_eq!(reasons(&flow.context().await), [already, None, None]);

    flow.git(&["branch", "-D", "develop"]).await;
    let missing = Some("Both Git-flow base branches must exist.");
    assert_eq!(reasons(&flow.context().await), [already, missing, missing]);

    flow.git(&["checkout", "--quiet", "--detach"]).await;
    let detached = Some("Check out a committed branch before using Git-flow.");
    let context = flow.context().await;
    assert_eq!(context.head.state, HeadState::Detached);
    assert_eq!(reasons(&context), [already, detached, detached]);
}

#[tokio::test]
async fn reads_an_unborn_repository() {
    let repository = TempRepo::init().await;
    let flow = Flow {
        cwd: repository.path.clone(),
        git_dir: repository.git_dir(),
        repository,
    };
    let context = flow.context().await;
    assert_eq!(context.head.state, HeadState::Unborn);
    assert!(context.local_branches.is_empty());
    let result = flow
        .apply(json!({ "kind": "initialize", "config": configuration(None) }))
        .await;
    let message = "Check out a committed branch before using Git-flow.";
    assert_blocked(&result, Reason::Detached, message);
}

#[tokio::test]
async fn tells_an_unusable_configuration_from_an_absent_one() {
    for (key, value, message) in [
        (
            "gitflow.prefix.hotfix",
            None,
            "The gitflow.* configuration is incomplete. Initialize Git-flow again to complete it.",
        ),
        (
            "gitflow.prefix.hotfix",
            Some("hotfix"),
            "The gitflow.* configuration is invalid.",
        ),
        (
            "gitflow.branch.develop",
            Some("main"),
            "Production and develop must be different branches.",
        ),
        (
            "gitflow.prefix.hotfix",
            Some("feature/"),
            "Feature, release, and hotfix prefixes must be different.",
        ),
    ] {
        let flow = Flow::initialized("v").await;
        match value {
            Some(value) => flow.git(&["config", key, value]).await,
            None => flow.git(&["config", "--unset", key]).await,
        };
        let context = flow.context().await;
        assert_eq!(context.status, RepositoryGitFlowStatus::Invalid);
        assert!(context.config.is_none() && context.branches.is_empty());
        assert_eq!(context.message, message);
        assert_eq!(context.capabilities.can_initialize, value.is_none());
        assert_eq!(reasons(&context), [Some(message); 3]);
    }
    // The tag prefix alone may be missing.
    let flow = Flow::initialized("v").await;
    flow.git(&["config", "--unset", "gitflow.prefix.versiontag"]).await;
    let config = flow.context().await.config.unwrap();
    assert_eq!(config.tag_prefix.as_deref(), Some(""));

    // A file Git cannot read is a failure, not an uninitialized repository.
    std::fs::write(flow.git_dir.join("config"), "[broken\n").unwrap();
    assert!(read_git_flow_context(&*test_runner(), &flow.input()).await.is_err());
}

#[tokio::test]
async fn the_longest_matching_prefix_decides_the_topic() {
    let flow = Flow::initialized("v").await;
    flow.git(&["config", "gitflow.prefix.feature", "topic/"]).await;
    flow.git(&["config", "gitflow.prefix.hotfix", "topic/hot/"]).await;
    for branch in ["topic/one", "topic/hot/two", "other"] {
        flow.git(&["branch", branch]).await;
    }
    let topics: Vec<_> = flow
        .context()
        .await
        .branches
        .into_iter()
        .map(|branch| (branch.kind, branch.name, branch.base_branch, branch.is_head))
        .collect();
    assert_eq!(
        topics,
        [
            (Hotfix, "two".to_owned(), "main".to_owned(), false),
            (Feature, "one".to_owned(), "develop".to_owned(), false)
        ]
    );
}

#[tokio::test]
async fn the_snapshot_follows_everything_an_action_depends_on() {
    let flow = Flow::with_topic(Release).await;
    let mut seen = vec![flow.context().await.snapshot];
    assert_eq!(
        flow.context().await.snapshot,
        seen[0],
        "reading twice gives the same token"
    );
    let mut expect_change = async |what: &str| {
        let snapshot = flow.context().await.snapshot;
        assert!(!seen.contains(&snapshot), "{what}");
        seen.push(snapshot);
    };
    flow.git(&["branch", "extra"]).await;
    expect_change("a new branch").await;
    flow.git(&["config", "gitflow.prefix.versiontag", "w"]).await;
    expect_change("the configuration").await;
    std::fs::write(flow.cwd.join("new.txt"), "new\n").unwrap();
    expect_change("the working tree").await;
    std::fs::remove_file(flow.cwd.join("new.txt")).unwrap();
    flow.commit("topic.txt", "more\n", "more").await;
    expect_change("the topic").await;
    // The merge into production stops the finish: from here only the journal changes.
    let input = flow.request(finish(Release, "one")).await;
    let probe = Probe::failing(0, Fault::CancelBefore);
    assert!(apply_git_flow_action(&probe, &input).await.unwrap_err().is_cancelled());
    expect_change("the saved finish").await;
}

#[tokio::test]
async fn an_unreadable_journal_is_never_taken_for_no_finish() {
    let flow = Flow::with_topic(Feature).await;
    let input = flow.request(finish(Feature, "one")).await;
    let path = flow.git_dir.join(GIT_FLOW_JOURNAL_FILE);
    std::fs::write(&path, "{").unwrap();
    for error in [
        read_git_flow_context(&*test_runner(), &flow.input()).await.unwrap_err(),
        apply_git_flow_action(&*test_runner(), &input).await.unwrap_err(),
    ] {
        assert_eq!(
            error.to_string(),
            "The saved Git-flow finish could not be read. Its branches and tags have been retained."
        );
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "{");
}

#[tokio::test]
async fn uses_a_repository_with_sha256_object_ids() {
    let repository = TempRepo::init().await;
    let cwd = repository.sibling("sha256");
    std::fs::create_dir(&cwd).unwrap();
    let flow = Flow {
        git_dir: cwd.join(".git"),
        cwd,
        repository,
    };
    flow.git(&["init", "--quiet", "--object-format=sha256", "--initial-branch=main"])
        .await;
    flow.git(&["config", "user.name", "Test Author"]).await;
    flow.git(&["config", "user.email", "author@example.test"]).await;
    flow.commit("README.md", "baseline\n", "baseline").await;
    let config = configuration(Some("v"));
    assert_applied(&flow.apply(json!({ "kind": "initialize", "config": config })).await);
    assert_applied(&flow.apply(start(Release, "one")).await);
    let source = flow.commit("topic.txt", "topic\n", "topic").await;
    assert_eq!(source.len(), 64);
    let result = flow
        .apply(with(finish(Release, "one"), json!({ "noFastForward": false })))
        .await;
    assert_applied(&result);
    let state = flow.state().await;
    assert_eq!(
        (&state.branches["main"], &state.branches["develop"]),
        (&source, &source)
    );
    assert_eq!(state.tags["vone"], ("tag".into(), source.clone()));
}
