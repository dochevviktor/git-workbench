//! What an action may fetch, touch and delete.

use super::*;

const SETTING: &str = "to be fetched from a local path. If you trust that source, set protocol.file.allow to always in your global Git configuration and update it again.";

#[tokio::test]
async fn a_nested_definition_cannot_make_git_clone_a_local_repository() {
    let f = Fixture::bare_parent().await;
    f.nest("nested").await;
    f.withdraw_consent();
    let mut before = tree(f.root.path());
    before.retain(|path, _| !path.starts_with(&f.parent));
    let result = f.apply(add(text(&f.source), "tree", true)).await;
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        format!("Added submodule 'tree', but Git does not allow submodule 'tree/nested' {SETTING}")
    );
    // The URL the user typed was cloned, the one it names was not.
    assert_eq!(f.read("parent/tree/module.txt"), "baseline\n");
    assert!(f.index().await.contains("\ttree"));
    let nested = find(result.context(), "tree/nested");
    assert_eq!((nested.initialized, nested.state), (false, State::Uninitialized));
    assert!(!f.parent.join("tree/nested/deep.txt").exists());
    assert!(!f.parent.join(".git/modules/tree/modules/nested").exists());
    let mut after = tree(f.root.path());
    after.retain(|path, _| !path.starts_with(&f.parent));
    assert!(after == before);
}

#[tokio::test]
async fn an_update_that_only_a_nested_local_source_stopped_is_reported_as_done() {
    let f = Fixture::new().await;
    let nested = f.nest("nested").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.point("modules/demo", &nested).await;
    f.withdraw_consent();
    let result = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        format!("Updated the selected submodule, but Git does not allow submodule 'modules/demo/nested' {SETTING}")
    );
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, nested);

    // The selected one was in place before this one, which completed nothing.
    let again = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert_eq!(again.reason(), Some(Reason::Other));
    assert!(again
        .message()
        .starts_with("Git does not allow submodule 'modules/demo/nested' "));
    assert!(!f.child().join("nested/deep.txt").exists());
}

#[tokio::test]
async fn a_recorded_local_source_follows_the_users_configuration() {
    let f = Fixture::new().await;
    let latest = f.commit(&f.source, "module.txt", "two\n", "Two").await;
    f.withdraw_consent();
    // Git ignores this for submodules, and so does the explanation.
    f.git(&f.parent, &["config", "protocol.file.allow", "always"]).await;
    let refused = format!("Git does not allow submodule 'modules/demo' {SETTING}");

    // A recorded commit the child lacks has to be fetched.
    f.point("modules/demo", &latest).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert_eq!(
        (result.reason(), result.message()),
        (Some(Reason::Other), refused.as_str())
    );
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, f.baseline);

    // A child that is not there has to be cloned.
    f.point("modules/demo", &f.baseline).await;
    std::fs::remove_dir_all(f.child()).unwrap();
    std::fs::remove_dir_all(f.parent.join(".git/modules")).unwrap();
    for action in [
        init(&f.submodule("modules/demo").await, false),
        update(&f.submodule("modules/demo").await, true),
    ] {
        let result = f.apply(action).await;
        assert_eq!(
            (result.reason(), result.message()),
            (Some(Reason::Other), refused.as_str())
        );
        assert!(!f.child().join("module.txt").exists());
    }

    // The setting the message names is the one that helps.
    std::fs::write(f.root.path().join("gitconfig"), CONFIGURATION).unwrap();
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, f.baseline);
}

#[tokio::test]
async fn a_failure_with_consent_is_not_blamed_on_the_setting() {
    let f = Fixture::new().await;
    f.point("modules/demo", &"1".repeat(40)).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(
        !result.message().contains("protocol.file.allow"),
        "{}",
        result.message()
    );
}

#[tokio::test]
async fn the_file_transport_is_allowed_only_for_a_local_url_the_user_typed() {
    let f = Fixture::bare_parent().await;
    f.withdraw_consent();
    let typed = f
        .apply(add(&format!("file://{}", text(&f.source)), "typed", false))
        .await;
    assert!(typed.is_applied(), "{}", typed.message());

    // No host is contacted: the commands are recorded and not run.
    for (url, allowed) in [
        ("https://example.test/a.git", false),
        ("git@example.test:a.git", false),
        ("ssh://example.test/a.git", false),
        ("../a.git", true),
        ("/srv/a.git", true),
        ("FILE:///srv/a.git", true),
    ] {
        let runner = Recorder::intercepting(&f, |args| changes_something(args).then_some(GitError::Spawn));
        f.apply_with(&runner, add(url, "a", true)).await.unwrap();
        let commands = runner.mutations();
        assert_eq!(commands.len(), 1);
        assert_eq!(
            commands[0].iter().any(|arg| arg.starts_with("protocol.")),
            allowed,
            "{url}"
        );
    }
}

#[tokio::test]
async fn a_url_with_a_password_or_a_command_is_refused_before_it_is_written() {
    let f = Fixture::bare_parent().await;
    for url in [
        "https://user:secret@example.test/a.git",
        "https://example.test/a.git?access_token=secret",
        "ext::sh -c id",
    ] {
        assert_eq!(
            f.refused(add(url, "a", true), Reason::Other).await,
            "Use a remote URL without embedded passwords or tokens, or local command transports. Credentials belong in a Git credential helper or SSH agent."
        );
    }
    assert!(!f.parent.join(".gitmodules").exists());
}

/// `*` and `?` are not allowed in Windows file names.
#[cfg(unix)]
#[tokio::test]
async fn only_the_selected_submodule_changes_when_its_path_looks_like_a_pattern() {
    let f = Fixture::bare_parent().await;
    let earlier = f.nest("nested").await;
    f.commit(&f.source, "module.txt", "later\n", "Later").await;
    let patterns = ["lib*", "lib?", "[l]ibrary"];
    let paths = ["lib*", "lib?", "[l]ibrary", "library", "libX"];
    // `add` itself: Git would find `lib?` occupied by `lib*`.
    for path in paths {
        let result = f.apply(add(text(&f.source), path, false)).await;
        assert!(result.is_applied(), "{path}: {}", result.message());
    }
    f.git(&f.parent, &["commit", "--quiet", "-m", "links"]).await;
    let states = |context: &RepositorySubmoduleContext, except: &str| -> Vec<_> {
        let others = context.submodules.iter().filter(|item| !item.path.starts_with(except));
        others
            .map(|item| (item.path.clone(), item.revisions.clone(), item.state))
            .collect()
    };
    let moved = f.root.path().join("moved");
    for pattern in patterns {
        for path in paths {
            f.git(&f.parent.join(path), &["checkout", "--quiet", &earlier]).await;
            let key = format!("submodule.{path}.url");
            f.git(&f.parent, &["config", "--file", ".gitmodules", &key, text(&moved)])
                .await;
            f.git(&f.parent, &["config", &key, text(&f.source)]).await;
        }
        let before = f.context().await;
        let result = f.apply(update(&find(&before, pattern), true)).await;
        assert!(result.is_applied(), "{}", result.message());
        assert!(!find(result.context(), pattern).working_changed);
        assert_eq!(states(result.context(), pattern), states(&before, pattern));

        f.apply(sync(&find(&before, pattern), true)).await;
        for path in paths {
            let url = f
                .git(&f.parent, &["config", "--get", &format!("submodule.{path}.url")])
                .await;
            assert_eq!(url == text(&moved), path == pattern, "sync of {pattern} at {path}");
        }
        f.git(&f.parent, &["checkout", "--quiet", "--", ".gitmodules"]).await;
    }
    for (removed, pattern) in patterns.into_iter().enumerate() {
        let before = f.context().await;
        let result = f.apply(remove(&find(&before, pattern), true)).await;
        assert!(result.is_applied(), "{}", result.message());
        assert_eq!(states(result.context(), pattern), states(&before, pattern));
        let index = f.index().await;
        assert_eq!(index.matches("160000").count(), paths.len() - removed - 1);
        assert!(f.parent.join("library/module.txt").exists());
    }
}

#[tokio::test]
async fn edits_git_status_hides_are_changes_of_the_child() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::new().await;
        f.git(&f.child(), &["update-index", mark, "module.txt"]).await;
        assert_eq!(f.submodule("modules/demo").await.state, State::Clean, "{mark}");
        let reviewed = f.context().await;

        std::fs::write(f.child().join("module.txt"), "hidden work\n").unwrap();
        assert_eq!(f.git(&f.child(), &["status", "--porcelain"]).await, "");
        // The review did not name the edit, so it does not cover its loss.
        let action = remove(&reviewed.submodules[0], true);
        let input = ApplySubmoduleActionInput::new(f.input(), action, reviewed.snapshot);
        let error = apply_submodule_action(&*f.git, &input).await.unwrap_err();
        assert!(error.downcast_ref::<StaleSubmoduleSnapshotError>().is_some());

        let dirty = f.submodule("modules/demo").await;
        assert_eq!((dirty.state, dirty.dirty_file_count), (State::Dirty, Some(1)));
        assert_eq!(dirty.dirty_paths, ["module.txt"]);
        f.refused(remove(&dirty, false), Reason::Dirty).await;
        let RepositorySubmoduleActionResult::Blocked { paths, .. } = f.apply(remove(&dirty, false)).await else {
            panic!("a hidden edit is a change");
        };
        assert_eq!(paths, ["modules/demo/module.txt"]);
        assert_eq!(f.read("parent/modules/demo/module.txt"), "hidden work\n");
        assert!(f.apply(remove(&dirty, true)).await.is_applied(), "{mark}");
        assert!(!f.child().exists());
    }
}

#[tokio::test]
async fn a_hidden_edit_in_a_nested_child_blocks_the_removal_of_its_parent() {
    let f = Fixture::bare_parent().await;
    f.nest("nested").await;
    f.apply(add(text(&f.source), "tree", true)).await;
    f.git(&f.parent, &["commit", "--quiet", "-m", "tree"]).await;
    let nested = f.parent.join("tree/nested");
    f.git(&nested, &["update-index", "--skip-worktree", "deep.txt"]).await;
    std::fs::write(nested.join("deep.txt"), "hidden work\n").unwrap();
    let message = f
        .refused(remove(&f.submodule("tree").await, false), Reason::Dirty)
        .await;
    assert_eq!(message, "Save or resolve changes in 'tree/nested' before removing it.");
    // A sparse checkout marks files that are not there; they are no edits.
    std::fs::remove_file(nested.join("deep.txt")).unwrap();
    assert!(f.apply(remove(&f.submodule("tree").await, false)).await.is_applied());
}

#[tokio::test]
async fn hidden_edits_that_cannot_be_read_leave_the_child_uninspected() {
    let f = Fixture::new().await;
    let runner = Recorder::intercepting(&f, |args| {
        (args.starts_with(&git_args!["ls-files", "-v"])).then(|| git_failure(args, ""))
    });
    let context = read_submodule_context(&runner, &f.input()).await.unwrap();
    assert_eq!(context.submodules[0].state, State::Unknown);
}

#[tokio::test]
async fn a_submodule_that_is_not_checked_out_is_removed_without_force() {
    for with_directory in [true, false] {
        let f = Fixture::new().await;
        f.git(
            &f.parent,
            &["submodule", "deinit", "--quiet", "--force", "--", "modules/demo"],
        )
        .await;
        if !with_directory {
            std::fs::remove_dir_all(f.child()).unwrap();
        }
        let result = f.apply(remove(&f.submodule("modules/demo").await, false)).await;
        assert_eq!(result.message(), "Removed the selected submodule.");
        assert!(!f.index().await.contains("160000"));
        assert!(!f.read("parent/.gitmodules").contains("modules/demo"));
        assert!(!f.child().exists());
    }
}

#[tokio::test]
async fn files_in_a_submodule_that_is_not_checked_out_and_a_staged_commit_still_need_force() {
    let f = Fixture::new().await;
    f.git(
        &f.parent,
        &["submodule", "deinit", "--quiet", "--force", "--", "modules/demo"],
    )
    .await;
    std::fs::write(f.child().join("mine"), "mine\n").unwrap();
    f.refused(remove(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
    std::fs::remove_file(f.child().join("mine")).unwrap();
    f.point("modules/demo", &"2".repeat(40)).await;
    f.refused(remove(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
}

/// Windows has no folder with such a name.
#[cfg(not(windows))]
#[tokio::test]
async fn a_renamed_file_cannot_falsify_the_status_of_a_submodule() {
    let f = Fixture::new().await;
    std::fs::create_dir(f.parent.join("? modules")).unwrap();
    f.commit(&f.parent, "? modules/demo", "a file\nwith enough\nlines\n", "odd name")
        .await;
    f.git(&f.parent, &["mv", "? modules/demo", "plain"]).await;
    let status = f.git(&f.parent, &["status", "--porcelain=v2", "-z"]).await;
    assert!(status.contains("\0? modules/demo\0"), "{status:?}");
    let submodule = f.submodule("modules/demo").await;
    assert_eq!(submodule.parent_status, RepositorySubmoduleParentStatus::Clean);
    assert_eq!(submodule.state, State::Clean);
}
