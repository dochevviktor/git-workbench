//! Children that are too large or damaged do not hide the others, and reads stay bounded.

use super::*;

/// The submodules `modules/demo` and `sibling`, both checked out.
async fn two_children() -> Fixture {
    let f = Fixture::new().await;
    f.submodule_add(&f.parent, "sibling").await;
    f.git(&f.parent, &["commit", "--quiet", "-m", "add sibling"]).await;
    f
}

fn write_files(directory: &Path, count: usize) {
    std::fs::create_dir(directory).unwrap();
    for number in 0..count {
        std::fs::write(directory.join(number.to_string()), "").unwrap();
    }
}

#[tokio::test]
async fn a_child_with_too_many_changes_to_list_is_dirty_and_needs_force() {
    let f = two_children().await;
    write_files(&f.child().join("new"), 10_001);
    let context = f.context().await;
    let large = find(&context, "modules/demo");
    assert_eq!((large.state, large.dirty_file_count), (State::Dirty, Some(10_001)));
    assert_eq!(large.dirty_paths.len(), 10_000);
    assert_eq!(find(&context, "sibling").state, State::Clean);
    f.refused(remove(&large, false), Reason::Dirty).await;
    f.refused(update(&large, false), Reason::Dirty).await;
    assert!(f.apply(remove(&large, true)).await.is_applied());
    assert!(!f.child().exists());
}

#[tokio::test]
async fn a_child_with_a_large_ignored_directory_is_listed_and_needs_force() {
    let f = two_children().await;
    std::fs::write(f.parent.join(".git/modules/modules/demo/info/exclude"), "cache/\n").unwrap();
    write_files(&f.child().join("cache"), 10_001);
    let context = f.context().await;
    let large = find(&context, "modules/demo");
    // Nothing is uncommitted, so it is not dirty; the review names the directory.
    assert_eq!((large.state, large.dirty_file_count), (State::Clean, Some(0)));
    assert_eq!(large.ignored_paths, ["cache"]);
    f.refused(remove(&large, false), Reason::Dirty).await;

    // Changes beside the large directory still expire the review.
    std::fs::write(f.child().join("module.txt"), "one\n").unwrap();
    let first = f.context().await.snapshot;
    std::fs::write(f.child().join("module.txt"), "two\n").unwrap();
    assert_ne!(f.context().await.snapshot, first);
    assert!(f.apply(remove(&large, true)).await.is_applied());
}

#[tokio::test]
async fn a_status_over_the_output_limit_is_read_again_by_directory() {
    let f = two_children().await;
    write_files(&f.child().join("new"), 3);
    let runner = Recorder::intercepting(&f, |args| {
        let detailed = ["--untracked-files=all", "--ignored=matching"];
        detailed
            .iter()
            .all(|option| args.iter().any(|arg| arg == option))
            .then_some(GitError::OutputLimit(crate::error::OutputStream::Stdout))
    });
    let context = read_submodule_context(&runner, &f.input()).await.unwrap();
    let child = find(&context, "modules/demo");
    assert_eq!(
        (child.state, child.dirty_paths.as_slice()),
        (State::Dirty, &["new".to_owned()][..])
    );

    let never = Recorder::intercepting(&f, |args| {
        args.iter()
            .any(|arg| arg.starts_with("--ignored="))
            .then_some(GitError::OutputLimit(crate::error::OutputStream::Stdout))
    });
    let context = read_submodule_context(&never, &f.input()).await.unwrap();
    sample("repositorySubmoduleContextSchema", &context);
    assert_eq!(find(&context, "modules/demo").state, State::Unknown);
}

#[tokio::test]
async fn a_damaged_child_is_unknown_and_cannot_be_removed_while_its_sibling_can() {
    for damage in ["index", "layout"] {
        let f = two_children().await;
        if damage == "index" {
            std::fs::write(f.parent.join(".git/modules/modules/demo/index"), "broken").unwrap();
        } else {
            std::fs::write(f.child().join(".gitmodules"), "[submodule \"x\n").unwrap();
        }
        let context = f.context().await;
        assert_eq!(context.submodules.len(), 2, "{damage}");
        let damaged = find(&context, "modules/demo");
        assert_eq!(
            (damaged.state, damaged.dirty_file_count),
            (State::Unknown, None),
            "{damage}"
        );
        for action in [remove(&damaged, true), remove(&damaged, false), update(&damaged, false)] {
            assert_eq!(
                f.refused(action, Reason::Other).await,
                "The selected worktree could not be fully inspected. Refresh before continuing."
            );
        }
        let sibling = find(&context, "sibling");
        assert_eq!(
            (sibling.state, sibling.parent_status),
            (State::Clean, RepositorySubmoduleParentStatus::Clean)
        );
        let removed = f.apply(remove(&sibling, false)).await;
        assert!(removed.is_applied(), "{}", removed.message());
        assert!(f.child().join("module.txt").exists());
    }
}

#[tokio::test]
async fn a_nested_child_that_cannot_be_inspected_also_protects_its_parent() {
    let f = Fixture::bare_parent().await;
    f.nest("nested").await;
    assert!(f.apply(add(text(&f.source), "tree", true)).await.is_applied());
    f.git(&f.parent, &["commit", "--quiet", "-m", "tree"]).await;
    std::fs::write(f.parent.join(".git/modules/tree/modules/nested/index"), "broken").unwrap();
    let context = f.context().await;
    assert_eq!(find(&context, "tree/nested").state, State::Unknown);
    f.refused(remove(&find(&context, "tree"), true), Reason::Other).await;
}

#[tokio::test]
async fn an_opened_repository_that_cannot_be_read_is_still_an_error() {
    let f = Fixture::new().await;
    std::fs::write(f.parent.join(".git/index"), "broken").unwrap();
    assert!(read_submodule_context(&*f.git, &f.input())
        .await
        .unwrap_err()
        .is_git_command());
}

/// Adds `count` ordinary files to the parent's index: about 150 bytes each in a listing.
async fn add_files(f: &Fixture, count: usize) {
    let blob = f.git(&f.parent, &["rev-parse", "HEAD:parent.txt"]).await;
    let directory = "d".repeat(100);
    let entries: String = (0..count)
        .map(|number| format!("100644 {blob}\t{directory}/{number}\n"))
        .collect();
    f.git
        .run(
            &git_args!["update-index", "--add", "--index-info"],
            RunOptions::new(&f.parent).stdin(entries),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_repository_with_many_files_is_listed_without_reading_their_names() {
    let f = Fixture::new().await;
    add_files(&f, 28_000).await;
    // Staged, the files exceed the limit for staged changes; the whole index is listed then.
    let staged = Recorder::new(&f);
    let context = read_submodule_context(&staged, &f.input()).await.unwrap();
    assert_eq!(context.submodules[0].state, State::Clean);
    assert!(lists_whole_index(&staged));

    f.git(&f.parent, &["commit", "--quiet", "-m", "files"]).await;
    let committed = Recorder::new(&f);
    let context = read_submodule_context(&committed, &f.input()).await.unwrap();
    assert_eq!(context.submodules[0].state, State::Clean);
    assert!(!lists_whole_index(&committed));
    let output = f.git(&f.parent, &["ls-tree", "-r", "-d", "-z", "HEAD", "--"]).await;
    assert!(output.len() < 1_000);
}

fn lists_whole_index(runner: &Recorder) -> bool {
    let calls = runner.calls.lock().unwrap();
    calls
        .iter()
        .any(|call| call.args.starts_with(&git_args!["ls-files", "--stage"]))
}

#[tokio::test]
async fn gitlinks_from_the_staged_changes_equal_those_of_the_whole_index() {
    let f = Fixture::bare_parent().await;
    for path in ["kept", "moved", "dropped", "to-file", "merged", "renamed"] {
        f.point(path, &f.baseline).await;
    }
    f.git(&f.parent, &["commit", "--quiet", "-m", "links"]).await;
    let other = "2".repeat(40);
    f.point("moved", &other).await;
    f.point("space café", &other).await;
    f.point("new", &f.baseline).await;
    for path in ["dropped", "to-file", "merged", "renamed", "parent.txt"] {
        f.git(&f.parent, &["update-index", "--force-remove", "--", path]).await;
    }
    f.point("elsewhere", &f.baseline).await;
    f.point("parent.txt", &f.baseline).await;
    let blob = f.git(&f.parent, &["rev-parse", "HEAD:parent.txt"]).await;
    let entry = format!("100644,{blob},to-file");
    f.git(&f.parent, &["update-index", "--add", "--cacheinfo", &entry])
        .await;
    let stages = format!("160000 {} 2\tmerged\n160000 {other} 3\tmerged\n", f.baseline);
    f.git
        .run(
            &git_args!["update-index", "--index-info"],
            RunOptions::new(&f.parent).stdin(stages),
        )
        .await
        .unwrap();

    let context = f.context().await;
    let whole = Recorder::intercepting(&f, |args| {
        (args[0] == "diff-index").then_some(GitError::OutputLimit(crate::error::OutputStream::Stdout))
    });
    assert_eq!(read_submodule_context(&whole, &f.input()).await.unwrap(), context);
    let paths: Vec<&str> = context.submodules.iter().map(|item| item.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "elsewhere",
            "kept",
            "merged",
            "moved",
            "new",
            "parent.txt",
            "space café"
        ]
    );
    assert_eq!(find(&context, "merged").state, State::Conflicted);
    assert_eq!(find(&context, "moved").revisions.index, Some(other));
}

/// A child with 30,000 files in an ignored directory `cache`.
async fn child_with_large_cache() -> Fixture {
    let f = two_children().await;
    std::fs::write(f.parent.join(".git/modules/modules/demo/info/exclude"), "cache/\n").unwrap();
    write_files(&f.child().join("cache"), 30_000);
    f
}

#[tokio::test]
async fn a_child_with_more_files_than_a_review_can_hold_is_removed_with_force() {
    let f = child_with_large_cache().await;
    let large = f.submodule("modules/demo").await;
    f.refused(remove(&large, false), Reason::Dirty).await;
    let result = f.apply(remove(&large, true)).await;
    assert!(result.is_applied(), "{}", result.message());
    assert!(!f.child().exists());
    assert!(!f.index().await.contains("modules/demo"));
}

#[tokio::test]
async fn a_repository_hidden_deep_in_a_large_child_is_named_and_kept() {
    let f = child_with_large_cache().await;
    let hidden = f.child().join("cache/deep/er/other");
    f.init(&hidden, "work.txt", "work\n").await;
    let message = f
        .refused(remove(&f.submodule("modules/demo").await, true), Reason::InvalidPath)
        .await;
    assert_eq!(
        message,
        "The child contains an unrelated repository at 'modules/demo/cache/deep/er/other'. Remove that repository separately."
    );
    assert!(hidden.join("work.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_read_keeps_the_child() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new().await;
    std::fs::write(f.parent.join(".git/modules/modules/demo/info/exclude"), "locked/\n").unwrap();
    let locked = f.child().join("locked");
    f.init(&locked.join("other"), "work.txt", "work\n").await;
    let mode = |mode| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    if std::fs::read_dir(&locked).is_ok() {
        // The superuser reads everything.
        return;
    }
    let runner = Recorder::new(&f);
    let action = remove(&f.submodule("modules/demo").await, true);
    let result = f.apply_with(&runner, action).await;
    mode(0o755);
    let result = result.unwrap();
    assert_eq!(result.reason(), Some(Reason::Other));
    assert_eq!(
        result.message(),
        "The submodule was not removed. The folder 'modules/demo/locked' could not be read, so it could not be checked for other repositories."
    );
    assert!(runner.mutations().is_empty());
    assert!(locked.join("other/work.txt").exists() && f.child().join("module.txt").exists());
}

#[tokio::test]
async fn a_check_that_ran_out_of_time_says_so_and_how_long_it_took() {
    use super::super::actions::refuse_unrelated_repository;

    let f = Fixture::new().await;
    let refuse = |timeout| refuse_unrelated_repository(&f.parent, "modules/demo", &[], timeout);
    let refusal = refuse(std::time::Duration::ZERO).await.unwrap().unwrap();
    assert_eq!(refusal.reason, Reason::Other);
    assert_eq!(
        refusal.message,
        "The submodule was not removed. Its folder is too large to check for other repositories inside it: the check was not finished after 0 seconds."
    );
    assert_eq!(refusal.paths, ["modules/demo"]);
    assert!(refuse(std::time::Duration::from_secs(60)).await.unwrap().is_none());
}

#[tokio::test]
async fn a_child_with_a_value_too_long_for_the_contract_is_unknown_and_its_sibling_is_not() {
    let uninspected = "The selected worktree could not be fully inspected. Refresh before continuing.";
    for (key, limit) in [("url", 32_768), ("branch", 4_096)] {
        for (length, fits) in [(limit, true), (limit + 1, false)] {
            let f = two_children().await;
            let value = "\u{e9}".repeat(length);
            // Written by hand: Windows has no command line for a value like that.
            let configure = |value: &str| {
                let file = f.parent.join(".gitmodules");
                let text = std::fs::read_to_string(&file).unwrap();
                let header = "[submodule \"modules/demo\"]\n";
                let (before, section) = text.split_once(header).unwrap();
                let own = section.find('[').unwrap_or(section.len());
                let others = section[..own]
                    .lines()
                    .filter(|line| !line.trim().starts_with(&format!("{key} =")));
                let others: String = others.map(|line| format!("{line}\n")).collect();
                let section = format!("\t{key} = {value}\n{others}{}", &section[own..]);
                std::fs::write(&file, format!("{before}{header}{section}")).unwrap();
            };
            configure(&value);
            let context = f.context().await;
            let child = find(&context, "modules/demo");
            let shown = if key == "url" {
                child.url.clone()
            } else {
                child.branch.clone().unwrap()
            };
            assert_eq!(shown, "\u{e9}".repeat(limit), "{key}");
            assert_eq!(child.state == State::Unknown, !fits, "{key} {length}");
            assert_eq!(find(&context, "sibling").state, State::Clean);
            if fits {
                continue;
            }
            assert_eq!(child.dirty_file_count, None);
            for action in [remove(&child, true), update(&child, false), sync(&child, true)] {
                assert_eq!(f.refused(action, Reason::Other).await, uninspected);
            }
            // The part that is not shown belongs to the review as well.
            configure(&format!("{value}x"));
            assert_ne!(f.context().await.snapshot, context.snapshot);
            // Git removes no submodule while `.gitmodules` has unstaged changes.
            f.git(&f.parent, &["add", ".gitmodules"]).await;
            let result = f.apply(remove(&find(&context, "sibling"), true)).await;
            assert!(result.is_applied(), "{}", result.message());
        }
    }
}

#[tokio::test]
async fn a_submodule_with_a_name_too_long_for_the_file_system_is_unknown() {
    let f = two_children().await;
    let name = "n".repeat(5_000);
    f.point(&name, &f.baseline).await;
    let context = f.context().await;
    let child = find(&context, &name);
    assert_eq!((child.state, child.name.len()), (State::Unknown, 4_096));
    assert_eq!(find(&context, "sibling").state, State::Clean);
    for action in [remove(&child, true), init(&child, false)] {
        assert_eq!(
            f.refused(action, Reason::Other).await,
            "The selected worktree could not be fully inspected. Refresh before continuing."
        );
    }
}

#[tokio::test]
async fn paths_too_long_for_the_contract_are_left_out_and_never_cut() {
    let f = Fixture::new().await;
    let long = vec!["p".repeat(200); 200].join("/");
    let mut child = f.submodule("modules/demo").await;
    child.dirty_paths = vec!["kept".to_owned(), long.clone()];
    child.dirty_file_count = Some(2);
    let listed = fit_contract(child.clone()).unwrap();
    assert_eq!((listed.state, listed.dirty_file_count), (State::Unknown, None));
    assert_eq!(listed.dirty_paths, ["kept"]);
    child.path = long.clone();
    assert!(fit_contract(child).is_none());

    // The list says that it is incomplete, so nothing is removed on the strength of it.
    f.point(&long, &f.baseline).await;
    let context = f.context().await;
    assert!(context.truncated);
    assert_eq!(context.submodules.len(), 1);
    assert_eq!(context.submodules[0].state, State::Clean);
    f.refused(remove(&context.submodules[0], true), Reason::Other).await;
}
