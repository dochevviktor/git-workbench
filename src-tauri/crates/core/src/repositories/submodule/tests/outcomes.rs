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
async fn an_add_that_failed_after_the_clone_removes_the_clone() {
    let f = Fixture::bare_parent().await;
    std::fs::create_dir(f.parent.join("libraries")).unwrap();
    let before = tree(&f.parent);
    let folders = ["libraries/deep", ".git/modules/libraries"];
    let on_branch = |branch: Option<&str>| RepositorySubmoduleAction::Add {
        path: "libraries/deep/tree".to_owned(),
        url: text(&f.source).to_owned(),
        branch: branch.map(str::to_owned),
        recursive: false,
    };
    let result = f.apply(on_branch(Some("absent"))).await;
    assert_eq!(result.reason(), Some(Reason::Other));
    assert!(
        result
            .message()
            .starts_with("The submodule action failed. What was cloned to that path was removed again. "),
        "{}",
        result.message()
    );
    assert!(tree(&f.parent) == before);
    assert!(folders.iter().all(|folder| !f.parent.join(folder).exists()));
    // The folder of the user stays, although it is empty.
    assert!(f.parent.join("libraries").exists());

    // Git would refuse the path if anything of the first attempt were left.
    let again = f.apply(on_branch(None)).await;
    assert_eq!(again.message(), "Added submodule 'libraries/deep/tree'.");
}

fn blocking_git(cwd: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A stopped Git takes nothing back either.
#[tokio::test]
async fn a_stopped_add_removes_its_clone_but_no_other_file() {
    let f = Fixture::bare_parent().await;
    let stopping = |file: Option<&'static str>| {
        let (parent, source) = (f.parent.clone(), f.source.clone());
        Recorder::intercepting(&f, move |args| {
            if !changes_something(args) {
                return None;
            }
            // What `git submodule add` has made when it is stopped before it registers anything.
            let modules = parent.join(".git/modules/tree");
            std::fs::create_dir_all(modules.parent().unwrap()).unwrap();
            blocking_git(
                &parent,
                &[
                    "clone",
                    "--quiet",
                    "--separate-git-dir",
                    text(&modules),
                    text(&source),
                    "tree",
                ],
            );
            if let Some(file) = file {
                std::fs::write(parent.join("tree").join(file), "mine\n").unwrap();
            }
            Some(GitError::Cancelled)
        })
    };
    let before = tree(&f.parent);
    let action = add(text(&f.source), "tree", false);
    let error = f.apply_with(&stopping(None), action.clone()).await.unwrap_err();
    assert!(error.is_cancelled());
    assert!(tree(&f.parent) == before);
    assert!(!f.parent.join("tree").exists() && !f.parent.join(".git/modules/tree").exists());

    let error = f.apply_with(&stopping(Some("notes.txt")), action).await.unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(f.read("parent/tree/notes.txt"), "mine\n");
    assert!(f.parent.join(".git/modules/tree/HEAD").exists());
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
