//! Files in a submodule that Git ignores and that a checkout would replace.

use super::*;

const IGNORED: &str = "notes.txt\ncache\n";

/// The child ignores `notes.txt` and `cache`, and its source has a commit that tracks what
/// `files` names. Returns that commit; the child does not have it yet.
async fn tracking(f: &Fixture, files: &[&str]) -> String {
    std::fs::create_dir_all(f.parent.join(".git/modules/modules/demo/info")).unwrap();
    std::fs::write(f.parent.join(".git/modules/modules/demo/info/exclude"), IGNORED).unwrap();
    for file in files {
        let path = f.source.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "tracked\n").unwrap();
        f.git(&f.source, &["add", "--force", "--", file]).await;
    }
    f.git(&f.source, &["commit", "--quiet", "-m", "track"]).await;
    f.git(&f.source, &["rev-parse", "HEAD"]).await
}

/// A file `local.cfg` in the repository at `path` that only this clone ignores.
async fn ignored_configuration(f: &Fixture, path: &Path) {
    let exclude = path.join(f.git(path, &["rev-parse", "--git-path", "info/exclude"]).await);
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(exclude, "local.cfg\n").unwrap();
    std::fs::write(path.join("local.cfg"), "mine\n").unwrap();
}

fn message(path: &str, files: &str) -> String {
    format!(
        "Nothing was updated. The recorded commit of '{path}' contains files that Git ignores there now and would overwrite: {files}. Move or rename them first."
    )
}

#[tokio::test]
async fn an_ignored_file_the_new_commit_tracks_stops_the_update() {
    let f = Fixture::new().await;
    let commit = tracking(&f, &["notes.txt", "other.txt"]).await;
    std::fs::write(f.child().join("notes.txt"), "mine\n").unwrap();
    std::fs::write(f.child().join("cache"), "unrelated\n").unwrap();
    f.point("modules/demo", &commit).await;

    let submodule = f.submodule("modules/demo").await;
    assert_eq!(submodule.state, State::MissingCommit);
    let result = f.apply(update(&submodule, false)).await;
    assert_eq!(
        (result.reason(), result.message()),
        (Some(Reason::Dirty), message("modules/demo", "'notes.txt'").as_str())
    );
    let RepositorySubmoduleActionResult::Blocked { paths, .. } = &result else {
        panic!("{result:?}");
    };
    assert_eq!(paths, &["modules/demo/notes.txt"]);

    // The commit is there now, so the same refusal changes nothing at all.
    for action in [
        update(&f.submodule("modules/demo").await, true),
        init(&f.submodule("modules/demo").await, false),
    ] {
        let refused = f.refused(action, Reason::Dirty).await;
        assert_eq!(refused, message("modules/demo", "'notes.txt'"));
    }
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, f.baseline);
    assert_eq!(f.read("parent/modules/demo/notes.txt"), "mine\n");

    // An ignored file that is in nobody's way stays and stops nothing.
    std::fs::remove_file(f.child().join("notes.txt")).unwrap();
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.read("parent/modules/demo/notes.txt"), "tracked\n");
    assert_eq!(f.read("parent/modules/demo/cache"), "unrelated\n");
}

#[tokio::test]
async fn an_ignored_file_where_a_folder_goes_and_the_reverse_stop_the_update() {
    let f = Fixture::new().await;
    let folder = tracking(&f, &["cache/a", "cache/b"]).await;
    f.git(&f.source, &["rm", "--quiet", "-r", "cache"]).await;
    let file = tracking(&f, &["cache"]).await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;

    std::fs::write(f.child().join("cache"), "mine\n").unwrap();
    f.point("modules/demo", &folder).await;
    let refused = f
        .refused(update(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
    assert_eq!(refused, message("modules/demo", "'cache'"));

    std::fs::remove_file(f.child().join("cache")).unwrap();
    std::fs::create_dir(f.child().join("cache")).unwrap();
    for name in ["1", "2", "3", "4"] {
        std::fs::write(f.child().join("cache").join(name), "mine\n").unwrap();
    }
    f.point("modules/demo", &file).await;
    let refused = f
        .refused(update(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
    assert_eq!(
        refused,
        message("modules/demo", "'cache/1', 'cache/2', 'cache/3' and 1 more")
    );

    // A folder that has none of the names is shared.
    f.point("modules/demo", &folder).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.read("parent/modules/demo/cache/1"), "mine\n");
    assert_eq!(f.read("parent/modules/demo/cache/a"), "tracked\n");
}

#[tokio::test]
async fn tracked_files_that_change_their_place_stop_nothing() {
    let f = Fixture::new().await;
    f.git(&f.source, &["rm", "--quiet", "module.txt"]).await;
    let commit = tracking(&f, &["module.txt/inner.txt"]).await;
    f.point("modules/demo", &commit).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    f.point("modules/demo", &f.baseline).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.read("parent/modules/demo/module.txt"), "baseline\n");
}

/// The nested submodule moves to a commit that tracks an ignored file of it, recorded by a commit
/// that the outer one moves to.
#[tokio::test]
async fn a_recursive_update_examines_the_nested_submodules_of_the_new_commit() {
    let f = Fixture::new().await;
    let first = f.nest("nested").await;
    f.point("modules/demo", &first).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert!(result.is_applied(), "{}", result.message());

    let deep = f.root.path().join("deep");
    f.commit(&deep, "local.cfg", "tracked\n", "track").await;
    let inner = f.source.join("nested");
    f.git(&inner, &["pull", "--quiet"]).await;
    f.git(&f.source, &["commit", "--quiet", "-am", "newer nested"]).await;
    let second = f.git(&f.source, &["rev-parse", "HEAD"]).await;
    f.point("modules/demo", &second).await;

    let nested = f.child().join("nested");
    ignored_configuration(&f, &nested).await;

    let result = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert_eq!(
        (result.reason(), result.message()),
        (
            Some(Reason::Dirty),
            message("modules/demo/nested", "'local.cfg'").as_str()
        )
    );
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, first);
    assert_eq!(f.read("parent/modules/demo/nested/local.cfg"), "mine\n");

    // Without the nested ones nothing of that is touched.
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, second);
    assert_eq!(f.read("parent/modules/demo/nested/local.cfg"), "mine\n");
}

/// Git keeps the repository of such a submodule and fills its folder by force.
#[tokio::test]
async fn files_in_a_submodule_that_is_not_checked_out_stop_its_initialization() {
    let f = Fixture::new().await;
    f.git(&f.parent, &["submodule", "deinit", "--force", "--", "modules/demo"])
        .await;
    std::fs::write(f.child().join("module.txt"), "mine\n").unwrap();
    let submodule = f.submodule("modules/demo").await;
    for action in [init(&submodule, false), update(&submodule, true)] {
        assert_eq!(
            f.refused(action, Reason::Dirty).await,
            "The submodule 'modules/demo' is not checked out, but its folder is not empty. Move the files in it elsewhere first; checking it out could overwrite them."
        );
    }
    std::fs::remove_file(f.child().join("module.txt")).unwrap();
    assert!(f.apply(init(&submodule, false)).await.is_applied());
    assert_eq!(f.read("parent/modules/demo/module.txt"), "baseline\n");
}

#[tokio::test]
async fn a_nested_submodule_that_becomes_a_file_keeps_its_ignored_files() {
    let f = Fixture::new().await;
    let first = f.nest("nested").await;
    f.point("modules/demo", &first).await;
    let result = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert!(result.is_applied(), "{}", result.message());
    f.git(&f.source, &["rm", "--quiet", "nested"]).await;
    let file = tracking(&f, &["nested"]).await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.point("modules/demo", &file).await;

    let nested = f.child().join("nested");
    ignored_configuration(&f, &nested).await;
    let refused = f
        .refused(update(&f.submodule("modules/demo").await, false), Reason::Dirty)
        .await;
    assert_eq!(refused, message("modules/demo", "'nested/local.cfg'"));

    std::fs::remove_file(nested.join("local.cfg")).unwrap();
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(f.read("parent/modules/demo/nested"), "tracked\n");
}

/// Without the commit nobody knows what the update would overwrite, so it does not run.
#[tokio::test]
async fn an_update_does_not_run_when_its_commit_cannot_be_fetched() {
    let f = Fixture::new().await;
    let commit = tracking(&f, &["notes.txt"]).await;
    f.point("modules/demo", &commit).await;
    let runner = Recorder::intercepting(&f, |args| {
        (args[0] == "fetch").then(|| git_failure(args, "fatal: the network is down"))
    });
    let result = f
        .apply_with(&runner, update(&f.submodule("modules/demo").await, false))
        .await
        .unwrap();
    assert_eq!(
        (result.reason(), result.message()),
        (
            Some(Reason::Other),
            "The submodule action failed. fatal: the network is down"
        )
    );
    assert_eq!(runner.mutations(), Vec::<Vec<String>>::new());
    let calls = runner.calls.lock().unwrap();
    let fetches: Vec<_> = calls.iter().filter(|call| call.args[0] == "fetch").collect();
    let fetch = ["fetch", "--progress", "--no-recurse-submodules"];
    assert_eq!(fetches[0].args, fetch);
    assert_eq!(
        fetches[1].args,
        [&fetch[..], &["--", "origin", commit.as_str()]].concat()
    );
    assert!(fetches.iter().all(|call| call.authentication == AuthPolicy::Prompt));
}

#[tokio::test]
async fn adding_an_existing_repository_keeps_ignored_files_of_its_submodules() {
    let f = Fixture::bare_parent().await;
    f.nest("nested").await;
    let existing = f.parent.join("existing");
    let (source, target) = (text(&f.source), text(&existing));
    f.git(&f.parent, &["clone", "--quiet", "--recurse-submodules", source, target])
        .await;
    // The nested one stands on an older commit than the recorded one.
    let deep = f.root.path().join("deep");
    f.commit(&deep, "local.cfg", "tracked\n", "track").await;
    f.git(&existing.join("nested"), &["pull", "--quiet", "origin", "main"])
        .await;
    f.git(&existing, &["config", "user.name", "Submodule Author"]).await;
    f.git(&existing, &["config", "user.email", "submodule@example.test"])
        .await;
    f.git(&existing, &["commit", "--quiet", "-am", "newer"]).await;
    f.git(&existing.join("nested"), &["checkout", "--quiet", "HEAD^"]).await;
    let nested = existing.join("nested");
    ignored_configuration(&f, &nested).await;

    let result = f.apply(add(source, "existing", true)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert_eq!(
        result.message(),
        "Added submodule 'existing', but not everything in it could be initialized. Update it to try again."
    );
    assert_eq!(f.read("parent/existing/nested/local.cfg"), "mine\n");
}
