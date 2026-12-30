//! `.gitmodules` as an attacker would write it.

use super::*;

/// Every command that may change something, without the options this module chooses itself.
fn commands_name(runner: &Recorder, value: &str) -> bool {
    let calls = runner.calls.lock().unwrap();
    calls.iter().any(|call| call.args.iter().any(|arg| arg.contains(value)))
}

/// What lies beside the parent repository.
fn outside(f: &Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut entries = tree(f.root.path());
    entries.retain(|path, _| !path.starts_with(&f.parent));
    entries
}

#[tokio::test]
async fn a_transport_that_runs_a_program_is_never_started() {
    let f = Fixture::bare_parent().await;
    let marker = f.root.path().join("executed");
    let url = format!("ext::sh -c touch% {}", text(&marker));
    f.hostile("evil", "evil", &url, Some("evil")).await;
    let before = outside(&f);
    let evil = f.submodule("evil").await;
    assert_eq!(evil.url, url);
    for action in [init(&evil, true), update(&evil, false), sync(&evil, false)] {
        assert_eq!(
            f.refused(action, Reason::Other).await,
            "The URL of submodule 'evil' makes Git run a program instead of contacting a repository, so this application does not use it. Correct the URL in .gitmodules."
        );
        assert!(!marker.exists());
    }
    assert!(!f.read("parent/.git/config").contains("ext::"));
    // The URL Git goes by is the one the user registered.
    let registered = ["config", "submodule.evil.url", text(&f.source)];
    f.git(&f.parent, &registered).await;
    let result = f.apply(update(&evil, false)).await;
    assert_eq!(result.message(), "Updated the selected submodule.");
    f.git(&f.parent, &["submodule", "deinit", "--force", "--", "evil"])
        .await;
    std::fs::remove_dir_all(f.parent.join("evil")).unwrap();
    f.refused(add(&url, "direct", false), Reason::Other).await;
    assert!(!marker.exists() && !f.parent.join("direct").exists());
    assert!(!f.submodule("evil").await.initialized);
    assert!(outside(&f) == before);
    assert_eq!(f.index().await.matches("160000").count(), 1);
}

#[tokio::test]
async fn a_nested_program_transport_is_not_started_by_a_recursive_update() {
    let f = Fixture::bare_parent().await;
    let marker = f.root.path().join("executed");
    let url = format!("ext::sh -c touch% {}", text(&marker));
    for (key, value) in [("path", "evil"), ("url", url.as_str())] {
        let key = format!("submodule.evil.{key}");
        f.git(&f.source, &["config", "--file", ".gitmodules", &key, value])
            .await;
    }
    let entry = format!("160000,{},evil", f.baseline);
    f.git(&f.source, &["update-index", "--add", "--cacheinfo", &entry])
        .await;
    f.git(&f.source, &["add", ".gitmodules"]).await;
    f.git(&f.source, &["commit", "--quiet", "-m", "evil"]).await;
    let result = f.apply(add(text(&f.source), "tree", true)).await;
    let refused = "The URL of submodule 'tree/evil' makes Git run a program instead of contacting a repository, so this application does not use it. Correct the URL in .gitmodules.";
    assert_eq!(result.message(), format!("Added submodule 'tree'. {refused}"));
    assert!(!marker.exists());
    assert!(!find(result.context(), "tree/evil").initialized);
    let settings = || f.read("parent/.git/modules/tree/config");
    assert!(!settings().contains("evil"), "{}", settings());

    // The submodule is in place now, and only the nested one is left to do.
    let tree = f.submodule("tree").await;
    let updated = f.apply(update(&tree, true)).await;
    assert_eq!((updated.reason(), updated.message()), (Some(Reason::Other), refused));
    assert_eq!(f.refused(sync(&tree, true), Reason::Other).await, refused);
    assert!(!settings().contains("evil"), "{}", settings());
    // What was recorded before is the user's.
    f.git(&f.parent.join("tree"), &["config", "submodule.evil.url", &url])
        .await;
    assert_eq!(f.apply(update(&tree, true)).await.message(), refused);
    assert!(settings().contains("ext::"));
    assert!(!marker.exists());
}

#[tokio::test]
async fn a_url_that_begins_with_a_dash_is_refused_before_any_command() {
    let f = Fixture::bare_parent().await;
    let url = format!("--upload-pack=touch {}", text(&f.root.path().join("executed")));
    f.hostile("evil", "evil", &url, Some("evil")).await;
    let evil = f.submodule("evil").await;
    for action in [
        init(&evil, false),
        update(&evil, true),
        sync(&evil, false),
        add(&url, "direct", false),
    ] {
        assert_eq!(
            f.refused(action, Reason::Other).await,
            "A remote URL cannot begin with a dash."
        );
    }
}

#[tokio::test]
async fn a_path_that_begins_with_a_dash_is_refused_and_can_still_be_removed() {
    let f = Fixture::bare_parent().await;
    f.hostile("evil", "--force", text(&f.source), Some("--force")).await;
    let evil = f.submodule("--force").await;
    for action in [
        init(&evil, false),
        update(&evil, true),
        sync(&evil, false),
        add(text(&f.source), "--dry-run", false),
        add(text(&f.source), "-x/y", false),
    ] {
        assert_eq!(
            f.refused(action, Reason::InvalidPath).await,
            "A submodule path cannot begin with a dash."
        );
    }

    // `git rm` takes the path after `--`: only this entry goes.
    std::fs::write(f.parent.join("parent.txt"), "edited\n").unwrap();
    let result = f.apply(remove(&evil, false)).await;
    assert_eq!(
        result.message(),
        "Removed the selected submodule. Its entry in .gitmodules remains."
    );
    assert!(!f.index().await.contains("160000"));
    assert_eq!(f.read("parent/parent.txt"), "edited\n");
}

#[tokio::test]
async fn a_branch_that_begins_with_a_dash_is_refused_before_any_command() {
    let f = Fixture::bare_parent().await;
    let action = RepositorySubmoduleAction::Add {
        path: "tree".to_owned(),
        url: text(&f.source).to_owned(),
        branch: Some("--force".to_owned()),
        recursive: false,
    };
    assert_eq!(
        f.refused(action, Reason::Other).await,
        "A branch name cannot begin with a dash."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_through_a_symbolic_link_out_of_the_repository_is_refused() {
    let f = Fixture::new().await;
    let elsewhere = f.root.path().join("elsewhere");
    std::fs::rename(f.parent.join("modules"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, f.parent.join("modules")).unwrap();
    let runner = Recorder::new(&f);
    let context = read_submodule_context(&runner, &f.input()).await.unwrap();
    let submodule = find(&context, "modules/demo");
    assert_eq!((submodule.state, submodule.initialized), (State::Missing, false));
    let entered = |call: &Call| !call.cwd.starts_with(&f.parent) || call.cwd.starts_with(f.parent.join("modules"));
    assert!(!runner.calls.lock().unwrap().iter().any(entered));
    for action in [
        remove(&submodule, true),
        remove(&submodule, false),
        init(&submodule, true),
        update(&submodule, true),
        sync(&submodule, true),
        add(text(&f.source), "modules/new", false),
    ] {
        f.refused(action, Reason::InvalidPath).await;
    }
    assert_eq!(f.read("elsewhere/demo/module.txt"), "baseline\n");
}

#[tokio::test]
async fn a_name_with_parent_components_places_nothing_outside_the_git_directory() {
    let f = Fixture::bare_parent().await;
    f.hostile("../../../evil", "evil", text(&f.source), Some("evil")).await;
    let before = outside(&f);
    let config = f.read("parent/.git/config");
    let evil = f.submodule("evil").await;
    let runner = Recorder::new(&f);
    let updated = f.apply_with(&runner, update(&evil, true)).await.unwrap();
    assert_eq!(updated.reason(), Some(Reason::Other));
    let synced = f.apply_with(&runner, sync(&evil, true)).await.unwrap();
    assert_eq!(
        synced.message(),
        "The selected submodule is not initialized, so its URL was not synchronized."
    );
    assert!(!commands_name(&runner, "../"));
    assert_eq!(f.read("parent/.git/config"), config);
    assert!(outside(&f) == before);
    assert!(!f.parent.join(".git/modules").exists());
}

#[tokio::test]
async fn paths_that_leave_the_working_tree_are_not_listed_or_read() {
    let f = Fixture::bare_parent().await;
    let absolute = f.source.to_str().unwrap().to_owned();
    for (number, path) in [
        "../module-source",
        "a/../../module-source",
        "a\n/../../module-source",
        &absolute,
        ".git/modules/x",
        "a/.GIT",
        "a//b",
        "./a",
        "a/",
        "c:/a",
        "a\\..\\b",
        "",
    ]
    .iter()
    .enumerate()
    {
        f.hostile(&format!("evil-{number}"), path, text(&f.source), None).await;
        assert!(!is_safe_submodule_path(path), "{path:?}");
        f.refused(add(text(&f.source), path, false), Reason::InvalidPath).await;
    }
    let runner = Recorder::new(&f);
    let context = read_submodule_context(&runner, &f.input()).await.unwrap();
    assert!(context.submodules.is_empty());
    assert!(runner.calls.lock().unwrap().iter().all(|call| call.cwd == f.parent));
    assert!(is_safe_submodule_path("nested/space café (one)") && is_safe_submodule_path("a..b/...c"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_symbolic_link_in_place_of_gitmodules_or_of_the_child_marker_is_not_followed() {
    let f = Fixture::new().await;
    let elsewhere = f.root.path().join("layout");
    std::fs::rename(f.parent.join(".gitmodules"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, f.parent.join(".gitmodules")).unwrap();
    assert_eq!(f.submodule("modules/demo").await.url, "");

    std::fs::remove_file(f.child().join(".git")).unwrap();
    std::os::unix::fs::symlink(f.source.join(".git"), f.child().join(".git")).unwrap();
    let child = f.submodule("modules/demo").await;
    assert_eq!((child.state, child.initialized), (State::Uninitialized, false));
}

#[tokio::test]
async fn a_file_where_the_submodule_was_is_refused() {
    let f = Fixture::new().await;
    std::fs::remove_dir_all(f.child()).unwrap();
    std::fs::write(f.child(), "mine\n").unwrap();
    let submodule = f.submodule("modules/demo").await;
    f.refused(remove(&submodule, true), Reason::InvalidPath).await;
}
