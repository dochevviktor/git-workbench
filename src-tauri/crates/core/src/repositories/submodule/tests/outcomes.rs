//! What a result says when Git's exit status and the repository disagree.

use super::*;

const FAILED_AFTERWARDS: &str = " The change is complete, but Git or a hook reported a failure.";

#[cfg(unix)]
#[tokio::test]
async fn a_failing_checkout_hook_does_not_hide_that_the_update_completed() {
    let f = Fixture::new().await;
    let latest = f.commit(&f.source, "module.txt", "two\n", "Two").await;
    f.point("modules/demo", &latest).await;
    let path = f.parent.join(".git/modules/modules/demo/hooks/post-checkout");
    hook(&path, "echo 'CONFLICT dirty already exists' >&2; exit 1");
    let result = f.apply(update(&f.submodule("modules/demo").await, false)).await;
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        format!("Updated the selected submodule.{FAILED_AFTERWARDS}")
    );
    assert!(result.output().contains("CONFLICT dirty already exists"));
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, latest);
}

#[cfg(unix)]
#[tokio::test]
async fn a_checkout_that_did_not_happen_is_not_classified_by_what_a_hook_prints() {
    let f = Fixture::new().await;
    let latest = f.commit(&f.source, "module.txt", "two\n", "Two").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.point("modules/demo", &latest).await;
    let refuse = Recorder::intercepting(&f, |args| {
        changes_something(args).then(|| git_failure(args, "conflict, dirty, already exists"))
    });
    let submodule = f.submodule("modules/demo").await;
    for action in [update(&submodule, false), add(text(&f.source), "new", false)] {
        let result = f.apply_with(&refuse, action).await.unwrap();
        assert_eq!(result.reason(), Some(Reason::Other));
        assert_eq!(
            result.message(),
            "The submodule action failed. conflict, dirty, already exists"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_recursive_update_that_stops_below_the_selected_submodule_says_how_far_it_came() {
    let f = Fixture::new().await;
    let nested = f.nest("nested").await;
    f.point("modules/demo", &nested).await;
    std::fs::rename(f.root.path().join("deep"), f.root.path().join("gone")).unwrap();
    let result = f.apply(update(&f.submodule("modules/demo").await, true)).await;
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        "Updated the selected submodule, but not everything in it could be updated. Update it to try again."
    );
    assert!(!result.output().is_empty());
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, nested);
    assert!(!find(result.context(), "modules/demo/nested").initialized);
}

#[tokio::test]
async fn a_submodule_added_without_its_nested_ones_is_reported_as_added() {
    let f = Fixture::bare_parent().await;
    let commit = f.nest("nested").await;
    std::fs::rename(f.root.path().join("deep"), f.root.path().join("gone")).unwrap();
    let result = f.apply(add(text(&f.source), "tree", true)).await;
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        "Added submodule 'tree', but not everything in it could be initialized. Update it to try again."
    );
    assert!(!result.output().is_empty());
    assert!(f.index().await.contains(&format!("160000 {commit} 0\ttree")));
    assert!(f.read("parent/.gitmodules").contains("path = tree"));
}

#[tokio::test]
async fn an_add_that_failed_after_the_clone_says_that_the_clone_is_there() {
    let f = Fixture::bare_parent().await;
    let index = f.index().await;
    let action = RepositorySubmoduleAction::Add {
        path: "tree".to_owned(),
        url: text(&f.source).to_owned(),
        branch: Some("absent".to_owned()),
        recursive: false,
    };
    let result = f.apply(action).await;
    assert_eq!(result.reason(), Some(Reason::Other));
    assert!(result.message().starts_with(
        "The submodule action failed. The repository was cloned to that path, but it is not registered as a submodule. "
    ));
    assert!(f.parent.join("tree/.git").exists());
    assert!(!f.parent.join(".gitmodules").exists());
    assert_eq!(f.index().await, index);
}

#[tokio::test]
async fn an_occupied_path_is_recognised_from_the_repository() {
    let f = Fixture::bare_parent().await;
    std::fs::create_dir(f.parent.join("directory")).unwrap();
    std::fs::write(f.parent.join("directory/file"), "mine\n").unwrap();
    f.commit(&f.parent, "tracked", "mine\n", "tracked").await;
    std::fs::remove_file(f.parent.join("tracked")).unwrap();
    for path in ["directory", "tracked"] {
        let index = f.index().await;
        let result = f.apply(add(text(&f.source), path, false)).await;
        assert_eq!(result.reason(), Some(Reason::Exists), "{}", result.message());
        assert_eq!(f.index().await, index);
    }
    assert_eq!(f.read("parent/directory/file"), "mine\n");
    assert!(!f.parent.join(".gitmodules").exists());
}

#[tokio::test]
async fn an_action_stays_applied_when_the_layout_cannot_be_read_again() {
    let f = Fixture::new().await;
    let submodule = f.submodule("modules/demo").await;
    let done = Arc::new(Mutex::new(false));
    let runner = Recorder::intercepting(&f, move |args| {
        let mut done = done.lock().unwrap();
        if changes_something(args) {
            *done = true;
            return None;
        }
        done.then_some(GitError::Timeout)
    });
    let result = f.apply_with(&runner, remove(&submodule, false)).await.unwrap();
    assert!(result.is_applied());
    assert_eq!(
        result.message(),
        "Removed the selected submodule. The submodule list could not be read again. Refresh it."
    );
    assert!(!f.child().exists());
    assert_ne!(f.context().await.snapshot, result.context().snapshot);
}

#[tokio::test]
async fn a_failed_removal_leaves_the_repository_as_it_was() {
    let f = Fixture::new().await;
    std::fs::write(f.parent.join(".git/index.lock"), "").unwrap();
    let files = tree(f.root.path());
    let result = f.apply(remove(&f.submodule("modules/demo").await, true)).await;
    assert!(result.message().starts_with("The submodule could not be removed. "));
    assert_eq!(result.reason(), Some(Reason::Other));
    assert!(tree(f.root.path()) == files);
}
