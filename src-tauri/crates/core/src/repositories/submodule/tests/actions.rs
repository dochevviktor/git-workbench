//! Actions that succeed, and the commands they run.

use super::*;

#[tokio::test]
async fn recursively_adds_inspects_synchronizes_and_removes_nested_gitlinks_in_their_owning_repository() {
    let f = Fixture::new().await;
    let child_path = "nested/space café (one)";
    f.nest(child_path).await;
    let deep = f.git(&f.root.path().join("deep"), &["rev-parse", "HEAD"]).await;
    let added = f.apply(add(text(&f.source), "modules/tree", true)).await;
    assert!(added.is_applied(), "{}", added.message());
    assert_eq!(added.message(), "Added submodule 'modules/tree'.");
    let nested = find(added.context(), &format!("modules/tree/{child_path}"));
    assert_eq!(
        (nested.owner_path.as_str(), nested.relative_path.as_str()),
        ("modules/tree", child_path)
    );
    assert_eq!((nested.nested, nested.state), (true, State::Detached));
    assert_eq!(
        nested.revisions,
        RepositorySubmoduleRevisions {
            head: Some(deep.clone()),
            index: Some(deep.clone()),
            working: Some(deep)
        }
    );
    let nested_path = f.parent.join(&nested.path);
    assert_eq!(std::fs::read_to_string(nested_path.join("deep.txt")).unwrap(), "deep\n");

    // Give the nested definition another URL; only synchronizing it changes the child's remote.
    let owner = f.parent.join("modules/tree");
    let key = format!("submodule.{child_path}.url");
    let moved = f.root.path().join("moved");
    f.git(&owner, &["config", "--file", ".gitmodules", &key, text(&moved)])
        .await;
    let parent_index = f.index().await;
    let nested = f.submodule(&nested.path).await;
    let synced = f.apply(sync(&nested, true)).await;
    assert_eq!(synced.message(), "Synchronized the selected submodule URL.");
    assert_eq!(
        f.git(&nested_path, &["remote", "get-url", "origin"]).await,
        text(&moved)
    );
    assert_eq!(f.git(&owner, &["config", "--get", &key]).await, text(&moved));

    f.git(&owner, &["checkout", "--quiet", "--", ".gitmodules"]).await;
    let removed = f.apply(remove(&f.submodule(&nested.path).await, false)).await;
    assert_eq!(removed.message(), "Removed the selected submodule.");
    assert!(!removed.context().submodules.iter().any(|item| item.id == nested.id));
    assert!(!nested_path.exists());
    assert_eq!(f.index().await, parent_index);
    assert!(!f.read("parent/modules/tree/.gitmodules").contains(child_path));
    assert!(!f.git(&owner, &["ls-files", "--stage"]).await.contains("160000"));
    assert_eq!(f.read("parent/parent.txt"), "parent\n");
}

#[tokio::test]
async fn fetches_a_missing_recorded_commit_and_compares_staged_and_unstaged_pointers_independently() {
    let f = Fixture::new().await;
    let middle = f.commit(&f.source, "module.txt", "middle\n", "Middle revision").await;
    f.point("modules/demo", &middle).await;
    let submodule = f.submodule("modules/demo").await;
    assert_eq!(submodule.state, State::MissingCommit);
    let index = f.index().await;
    assert!(f.apply(update(&submodule, false)).await.is_applied());
    assert_eq!(f.index().await, index);
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, middle);

    let latest = f.commit(&f.source, "module.txt", "latest\n", "Latest revision").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.git(&f.child(), &["checkout", "--quiet", &latest]).await;
    let submodule = f.submodule("modules/demo").await;
    let staged = super::reading::compare(&f, &submodule, RepositorySubmoduleComparisonArea::Staged).await;
    assert_eq!(
        (staged.before.as_ref(), staged.after.as_ref()),
        (Some(&f.baseline), Some(&middle))
    );
    assert_eq!((staged.ahead, staged.behind), (Some(1), Some(0)));
    let unstaged = super::reading::compare(&f, &submodule, RepositorySubmoduleComparisonArea::Unstaged).await;
    assert_eq!(
        (unstaged.before.as_ref(), unstaged.after.as_ref()),
        (Some(&middle), Some(&latest))
    );
    assert_eq!((unstaged.ahead, unstaged.behind), (Some(1), Some(0)));
    let subjects: Vec<&str> = unstaged.commits.iter().map(|commit| commit.subject.as_str()).collect();
    assert_eq!(subjects, ["Latest revision", "Middle revision"]);

    f.point("modules/demo", &"1".repeat(40)).await;
    let submodule = f.submodule("modules/demo").await;
    let failed = f.apply(update(&submodule, false)).await;
    assert_eq!(failed.reason(), Some(Reason::Other));
    assert!(failed.message().starts_with("The submodule action failed. "));
    assert_eq!(failed.context().submodules[0].state, State::MissingCommit);
    assert_eq!(f.read("parent/modules/demo/module.txt"), "latest\n");
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, latest);
}

#[tokio::test]
async fn resumes_an_interrupted_recursive_initialization_using_native_partial_git_state() {
    let f = Fixture::new().await;
    f.nest("nested").await;
    let interrupted = Recorder::intercepting(&f, |args| {
        (args.iter().any(|arg| arg == "update") && args.iter().any(|arg| arg == "--recursive"))
            .then_some(GitError::Cancelled)
    });
    let error = f
        .apply_with(&interrupted, add(text(&f.source), "partial", true))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let partial = f.context().await;
    let nested = find(&partial, "partial/nested");
    assert_eq!((nested.initialized, nested.revisions.working), (false, None));

    let resumed = f.apply(update(&find(&partial, "partial"), true)).await;
    assert_eq!(resumed.message(), "Updated the selected submodule.");
    assert_eq!(f.read("parent/partial/nested/deep.txt"), "deep\n");
    assert_eq!(f.read("parent/parent.txt"), "parent\n");
}

#[tokio::test]
async fn reports_an_uninitialized_child_and_updates_it_from_its_configured_local_source() {
    let f = Fixture::new().await;
    f.git(&f.parent, &["submodule", "deinit", "--force", "--", "modules/demo"])
        .await;
    std::fs::remove_dir_all(f.child()).unwrap();
    let missing = f.submodule("modules/demo").await;
    assert_eq!((missing.state, missing.initialized), (State::Missing, false));
    assert_eq!(missing.revisions.index.as_ref(), Some(&f.baseline));

    // Nothing is configured, so Git synchronizes nothing and says nothing.
    let config = f.read("parent/.git/config");
    let synced = f.apply(sync(&missing, true)).await;
    assert_eq!(
        synced.message(),
        "The selected submodule is not initialized, so its URL was not synchronized."
    );
    assert_eq!(f.read("parent/.git/config"), config);

    let result = f.apply(init(&missing, false)).await;
    assert_eq!(result.message(), "Initialized the selected submodule.");
    assert_eq!(result.context().submodules[0].state, State::Detached);
    let status = f.git(&f.parent, &["submodule", "status"]).await;
    assert!(status.trim_start().starts_with(&f.baseline), "{status}");
    assert_eq!(
        f.git(&f.parent, &["config", "--get", "submodule.modules/demo.url"])
            .await,
        text(&f.source)
    );

    let again = f.apply(update(&missing, false)).await;
    assert_eq!(
        again.message(),
        "The selected submodule is already at its recorded commit."
    );
}

#[tokio::test]
async fn blocks_dirty_removal_until_force_is_explicit_then_removes_only_the_selected_path() {
    let f = Fixture::new().await;
    std::fs::write(f.child().join("local.txt"), "keep me\n").unwrap();
    let submodule = f.submodule("modules/demo").await;
    let message = f.refused(remove(&submodule, false), Reason::Dirty).await;
    assert_eq!(message, "Save or resolve changes in 'modules/demo' before removing it.");
    let RepositorySubmoduleActionResult::Blocked { paths, .. } = f.apply(remove(&submodule, false)).await else {
        panic!("a dirty child is not removed");
    };
    assert_eq!(paths, ["modules/demo/local.txt"]);

    let forced = f.apply(remove(&submodule, true)).await;
    assert_eq!(forced.message(), "Removed the selected submodule.");
    assert!(forced.context().submodules.is_empty());
    assert!(!f.child().exists());
    assert!(!f.index().await.contains("160000"));
    assert_eq!(f.read("parent/parent.txt"), "parent\n");
    assert!(!f.read("parent/.gitmodules").contains("modules/demo"));
    // Commits only the child had stay reachable in the retained repository.
    assert!(f.parent.join(".git/modules/modules/demo/HEAD").exists());

    let added = f.apply(add(text(&f.source), "modules/other", false)).await;
    assert!(added.is_applied());
    assert_eq!(added.context().submodules[0].path, "modules/other");
    let entry = format!("160000 {} 0\tmodules/other", f.baseline);
    assert!(f.index().await.contains(&entry));
    assert!(f.read("parent/.gitmodules").contains("path = modules/other"));
}

#[tokio::test]
async fn keeps_ignored_child_files_visible_to_removal_review_and_rejects_changed_or_unrelated_child_content() {
    let f = Fixture::new().await;
    let child = f.child();
    std::fs::write(f.parent.join(".git/modules/modules/demo/info/exclude"), "cache/\n").unwrap();
    std::fs::create_dir(child.join("cache")).unwrap();
    std::fs::write(child.join("cache/local.txt"), "first\n").unwrap();
    let before = f.context().await;
    let submodule = &before.submodules[0];
    assert_eq!((submodule.state, submodule.dirty_file_count), (State::Clean, Some(0)));
    assert_eq!(submodule.ignored_paths, ["cache"]);
    f.refused(remove(submodule, false), Reason::Dirty).await;

    std::fs::write(child.join("cache/local.txt"), "newer\n").unwrap();
    let files = tree(f.root.path());
    let input = ApplySubmoduleActionInput::new(f.input(), remove(submodule, true), before.snapshot.clone());
    let error = apply_submodule_action(&*f.git, &input).await.unwrap_err();
    assert!(error.downcast_ref::<StaleSubmoduleSnapshotError>().is_some());
    assert_eq!(
        error.to_string(),
        "The submodule layout changed after it was read. Refresh and try again."
    );
    assert!(tree(f.root.path()) == files);

    f.init(&child.join("independent"), "precious.txt", "preserve\n").await;
    f.refused(remove(submodule, true), Reason::InvalidPath).await;
    assert_eq!(f.read("parent/modules/demo/independent/precious.txt"), "preserve\n");
}

#[tokio::test]
async fn updates_every_submodule_after_a_checkout_and_stops_at_a_dirty_one() {
    let f = Fixture::new().await;
    f.git(&f.parent, &["branch", "old"]).await;
    let latest = f.commit(&f.source, "module.txt", "two\n", "Two").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.git(&f.child(), &["checkout", "--quiet", &latest]).await;
    f.git(&f.parent, &["commit", "--quiet", "-am", "New pointer"]).await;
    f.git(&f.parent, &["checkout", "--quiet", "old"]).await;

    assert!(f
        .apply(update(&f.submodule("modules/demo").await, true))
        .await
        .is_applied());
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, f.baseline);
    assert_eq!(f.git(&f.parent, &["status", "--porcelain"]).await, "");

    std::fs::write(f.child().join("module.txt"), "local edit\n").unwrap();
    f.git(&f.parent, &["checkout", "--quiet", "main"]).await;
    let message = f
        .refused(update(&f.submodule("modules/demo").await, true), Reason::Dirty)
        .await;
    assert_eq!(message, "Save or resolve changes in 'modules/demo' before updating it.");
    assert_eq!(f.read("parent/modules/demo/module.txt"), "local edit\n");
}

#[tokio::test]
async fn removal_without_force_keeps_commits_the_parent_does_not_record() {
    let f = Fixture::new().await;
    f.git(&f.child(), &["config", "user.name", "Child"]).await;
    f.git(&f.child(), &["config", "user.email", "child@example.test"]).await;
    let own = f.commit(&f.child(), "own.txt", "own\n", "Own work").await;
    let submodule = f.submodule("modules/demo").await;
    f.refused(remove(&submodule, false), Reason::Dirty).await;
    f.point("modules/demo", &own).await;
    f.refused(remove(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
    assert!(f
        .apply(remove(&f.submodule("modules/demo").await, true))
        .await
        .is_applied());
    let retained = f.parent.join(".git/modules/modules/demo");
    let git_dir = format!("--git-dir={}", text(&retained));
    // Its configured working tree is gone.
    let worktree = format!("--work-tree={}", text(&f.parent));
    assert_eq!(
        f.git(&f.parent, &[&git_dir, &worktree, "cat-file", "-t", &own]).await,
        "commit"
    );
}

#[tokio::test]
async fn every_action_runs_one_exact_command_with_prompting_left_to_configured_helpers() {
    let f = Fixture::new().await;
    f.nest("nested").await;
    let runner = Recorder::new(&f);
    let source = text(&f.source);
    let with_branch = RepositorySubmoduleAction::Add {
        path: "tree".to_owned(),
        url: source.to_owned(),
        branch: Some("main".to_owned()),
        recursive: true,
    };
    f.apply_with(&runner, with_branch).await.unwrap();
    let tree = f.submodule("tree").await;
    let nested = f.submodule("tree/nested").await;
    for action in [
        init(&tree, false),
        update(&tree, true),
        sync(&nested, true),
        sync(&tree, false),
        remove(&nested, false),
        remove(&f.submodule("modules/demo").await, true),
    ] {
        f.apply_with(&runner, action).await.unwrap();
    }
    let submodule = ["--literal-pathspecs", "submodule"];
    let typed = ["--literal-pathspecs", "-c", "protocol.file.allow=always", "submodule"];
    let checkout = ["update", "--init", "--checkout", "--progress"];
    let expected: Vec<Vec<&str>> = vec![
        [
            &typed[..],
            &["add", "--progress", "--branch", "main", "--", source, "tree"],
        ]
        .concat(),
        [&submodule[..], &checkout, &["--recursive", "--", "tree"]].concat(),
        [&submodule[..], &checkout, &["--", "tree"]].concat(),
        [&submodule[..], &checkout, &["--recursive", "--", "tree"]].concat(),
        vec![
            "--literal-pathspecs",
            "submodule",
            "sync",
            "--recursive",
            "--",
            "nested",
        ],
        vec!["--literal-pathspecs", "submodule", "sync", "--", "tree"],
        vec!["rm", "--", "nested"],
        vec!["rm", "--force", "--", "modules/demo"],
    ];
    assert_eq!(runner.mutations(), expected);
    for call in runner.calls.lock().unwrap().iter() {
        if changes_something(&call.args) {
            assert_eq!(call.authentication, AuthPolicy::Prompt);
            assert_eq!((call.timeout_ms, call.max_output_bytes), (Some(600_000), Some(8 << 20)));
            let nested = call.args.last().is_some_and(|path| path == "nested");
            assert_eq!(
                call.cwd,
                if nested {
                    f.parent.join("tree")
                } else {
                    f.parent.clone()
                }
            );
        } else {
            assert_eq!(call.authentication, AuthPolicy::Silent, "{:?}", call.args);
            assert_eq!(call.timeout_ms, Some(15_000), "{:?}", call.args);
        }
    }
}

#[tokio::test]
async fn observers_see_redacted_commands_progress_and_output() {
    let f = Fixture::bare_parent().await;
    let seen = Arc::new(Mutex::new((Vec::new(), Vec::new(), String::new())));
    let (commands, progress, output) = (Arc::clone(&seen), Arc::clone(&seen), Arc::clone(&seen));
    let account = "https://user@example.test/a.git";
    let mut input = ApplySubmoduleActionInput::new(f.input(), add(account, "a", false), f.context().await.snapshot);
    input.on_command = Some(Arc::new(move |args: &[String]| {
        commands.lock().unwrap().0.push(args.to_vec());
    }));
    input.on_progress = Some(Arc::new(move |value| progress.lock().unwrap().1.push(value)));
    input.on_output = Some(Arc::new(move |line: &str| output.lock().unwrap().2.push_str(line)));
    // The URL is never contacted.
    let offline = Recorder::intercepting(&f, |args| changes_something(args).then_some(GitError::Spawn));
    let failed = apply_submodule_action(&offline, &input).await.unwrap();
    assert_eq!(failed.message(), "The submodule action failed.");
    assert!(format!("{:?}", seen.lock().unwrap().0).contains("https://<redacted>@example.test/a.git"));

    input.action = add(&format!("file://{}", text(&f.source)), "b", false);
    let added = apply_submodule_action(&*f.git, &input).await.unwrap();
    assert!(added.is_applied(), "{}", added.message());
    let seen = seen.lock().unwrap();
    assert!(seen.2.contains("Cloning into") && seen.2.ends_with('\n'));
    assert!(seen.1.iter().any(|value| value.percent == Some(100)));
    assert!(added.output().contains("Cloning into"));
}

#[tokio::test]
async fn a_cancelled_action_is_an_error_and_starts_nothing() {
    let f = Fixture::bare_parent().await;
    let files = tree(f.root.path());
    let token = CancellationToken::new();
    token.cancel();
    let mut input =
        ApplySubmoduleActionInput::new(f.input(), add(text(&f.source), "a", true), f.context().await.snapshot);
    input.cancel = Some(token);
    assert!(apply_submodule_action(&*f.git, &input)
        .await
        .unwrap_err()
        .is_cancelled());
    assert!(tree(f.root.path()) == files);
}

#[tokio::test]
async fn refuses_an_unknown_submodule_and_a_path_inside_a_registered_one() {
    let f = Fixture::new().await;
    let mut gone = f.submodule("modules/demo").await;
    gone.id = format!("submodule-{}", "0".repeat(64));
    f.refused(update(&gone, false), Reason::NotFound).await;
    for path in ["modules/demo", "modules/demo/below"] {
        let message = f.refused(add(text(&f.source), path, false), Reason::Exists).await;
        assert_eq!(message, "A submodule is already registered at that path.");
    }
}

#[tokio::test]
async fn a_child_whose_status_cannot_be_read_is_not_touched() {
    let f = Fixture::new().await;
    let unreadable = Recorder::intercepting(&f, |args| {
        args.iter()
            .any(|arg| arg == "--ignored=matching")
            .then(|| git_failure(args, ""))
    });
    let context = read_submodule_context(&unreadable, &f.input()).await.unwrap();
    sample("repositorySubmoduleContextSchema", &context);
    let submodule = &context.submodules[0];
    assert!(submodule.initialized && submodule.dirty_file_count.is_none());
    let files = tree(f.root.path());
    for action in [
        remove(submodule, true),
        update(submodule, false),
        sync(submodule, false),
    ] {
        let input = ApplySubmoduleActionInput::new(f.input(), action, context.snapshot.clone());
        let result = apply_submodule_action(&unreadable, &input).await.unwrap();
        assert_eq!(result.reason(), Some(Reason::Other));
        assert_eq!(
            result.message(),
            "The selected worktree could not be fully inspected. Refresh before continuing."
        );
    }
    assert!(unreadable.mutations().is_empty() && tree(f.root.path()) == files);
}
