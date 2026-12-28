//! Listing, comparison and request validation.

use super::*;

#[cfg(unix)]
#[tokio::test]
async fn does_not_discover_the_parent_head_through_an_empty_child_or_a_symbolic_link() {
    let f = Fixture::new().await;
    f.git(&f.parent, &["submodule", "deinit", "--force", "--", "modules/demo"])
        .await;
    let empty = f.submodule("modules/demo").await;
    assert_eq!((empty.initialized, empty.state), (false, State::Uninitialized));
    assert_eq!(empty.revisions.working, None);

    std::fs::remove_dir_all(f.child()).unwrap();
    std::os::unix::fs::symlink(&f.source, f.child()).unwrap();
    let linked = f.submodule("modules/demo").await;
    assert_eq!((linked.initialized, linked.state), (false, State::Missing));
    for action in [
        remove(&linked, true),
        remove(&linked, false),
        update(&linked, true),
        init(&linked, false),
        sync(&linked, false),
    ] {
        assert_eq!(
            f.refused(action, Reason::InvalidPath).await,
            "The submodule path contains a symbolic link or is not a directory."
        );
    }
    assert_eq!(f.read("module-source/module.txt"), "baseline\n");
}

#[tokio::test]
async fn reads_clean_dirty_and_changed_child_revision_states_without_changing_git() {
    let f = Fixture::new().await;
    let files = tree(f.root.path());
    let clean = f.submodule("modules/demo").await;
    assert!(tree(f.root.path()) == files);
    let recorded = Some(f.baseline.clone());
    assert_eq!(clean.state, State::Clean);
    assert!(clean.initialized && !clean.nested && !clean.detached);
    assert_eq!(clean.parent_status, RepositorySubmoduleParentStatus::Clean);
    assert_eq!(clean.status_code, RepositorySubmoduleStatusCode::Current);
    assert_eq!(
        clean.revisions,
        RepositorySubmoduleRevisions {
            head: recorded.clone(),
            index: recorded.clone(),
            working: recorded.clone()
        }
    );
    assert_eq!(
        (clean.url.as_str(), clean.name.as_str(), clean.owner_path.as_str()),
        (text(&f.source), "demo", "")
    );
    assert_eq!(clean.relative_path, "modules/demo");

    std::fs::write(f.child().join("module.txt"), "dirty\n").unwrap();
    let dirty = f.submodule("modules/demo").await;
    assert_eq!(
        (dirty.state, dirty.dirty_file_count, dirty.parent_status),
        (State::Dirty, Some(1), RepositorySubmoduleParentStatus::Modified)
    );
    assert_eq!(dirty.dirty_paths, ["module.txt"]);

    f.git(&f.child(), &["checkout", "--quiet", "--", "module.txt"]).await;
    f.commit(&f.source, "module.txt", "advanced\n", "advance module").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.git(&f.child(), &["checkout", "--quiet", "origin/main"]).await;
    let changed = f.submodule("modules/demo").await;
    assert_eq!(changed.state, State::Changed);
    assert_eq!(changed.status_code, RepositorySubmoduleStatusCode::Changed);
    assert!(changed.working_changed && !changed.index_changed);
    assert_eq!(changed.revisions.head, recorded);

    let result = f.apply(update(&changed, false)).await;
    assert_eq!(result.message(), "Updated the selected submodule.");
    assert_eq!(result.context().submodules[0].state, State::Detached);
    assert_eq!(f.git(&f.child(), &["rev-parse", "HEAD"]).await, f.baseline);
    assert_eq!(f.git(&f.parent, &["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn an_unmerged_gitlink_reads_as_conflicted_and_its_checkout_is_left_alone() {
    let f = Fixture::new().await;
    f.git(&f.source, &["checkout", "--quiet", "-b", "side"]).await;
    let theirs = f.commit(&f.source, "module.txt", "side\n", "Side").await;
    f.git(&f.source, &["checkout", "--quiet", "main"]).await;
    let ours = f.commit(&f.source, "module.txt", "main\n", "Main").await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.git(&f.parent, &["checkout", "--quiet", "-b", "feature"]).await;
    f.git(&f.child(), &["checkout", "--quiet", &theirs]).await;
    f.git(&f.parent, &["commit", "--quiet", "-am", "feature"]).await;
    f.git(&f.parent, &["checkout", "--quiet", "main"]).await;
    f.git(&f.child(), &["checkout", "--quiet", &ours]).await;
    f.git(&f.parent, &["commit", "--quiet", "-am", "main"]).await;
    assert!(f.try_git(&f.parent, &["merge", "--no-edit", "feature"]).await.is_err());
    std::fs::write(f.child().join("module.txt"), "keep child work\n").unwrap();

    let conflicted = f.submodule("modules/demo").await;
    assert_eq!(conflicted.state, State::Conflicted);
    assert_eq!(conflicted.status_code, RepositorySubmoduleStatusCode::Unmerged);
    assert_eq!(conflicted.revisions.index, None);
    for action in [remove(&conflicted, false), update(&conflicted, false)] {
        f.refused(action, Reason::Conflict).await;
    }

    f.point("modules/demo", &theirs).await;
    let resolved = f.submodule("modules/demo").await;
    assert_eq!((resolved.state, resolved.working_changed), (State::Dirty, true));
    assert_eq!(
        (resolved.revisions.index, resolved.revisions.working),
        (Some(theirs), Some(ours))
    );
}

#[tokio::test]
async fn an_empty_repository_and_an_unborn_branch_have_no_submodules() {
    let f = Fixture::bare_parent().await;
    let context = f.context().await;
    assert!(context.submodules.is_empty() && !context.truncated);

    f.git(&f.parent, &["checkout", "--quiet", "--orphan", "unborn"]).await;
    f.submodule_add(&f.parent, "first").await;
    let first = f.submodule("first").await;
    assert_eq!(first.revisions.head, None);
    assert_eq!(first.parent_status, RepositorySubmoduleParentStatus::Staged);
    assert_eq!((first.state, first.index_changed), (State::Changed, true));
}

#[tokio::test]
async fn the_snapshot_changes_with_the_layout_and_with_reviewed_files_only() {
    let f = Fixture::new().await;
    let first = f.context().await.snapshot;
    assert_eq!(f.context().await.snapshot, first);
    std::fs::write(f.parent.join("parent.txt"), "unrelated\n").unwrap();
    assert_eq!(f.context().await.snapshot, first);
    f.git(
        &f.parent,
        &[
            "config",
            "--file",
            ".gitmodules",
            "submodule.modules/demo.branch",
            "main",
        ],
    )
    .await;
    let second = f.context().await;
    assert_ne!(second.snapshot, first);
    assert_eq!(second.submodules[0].branch.as_deref(), Some("main"));
}

#[tokio::test]
async fn credentials_in_a_recorded_url_are_not_shown() {
    let f = Fixture::bare_parent().await;
    f.hostile("a", "a", "https://user:secret@example.test/a.git", Some("a"))
        .await;
    let context = f.context().await;
    assert_eq!(context.submodules[0].url, "https://<redacted>@example.test/a.git");
    assert!(!serde_json::to_string(&context).unwrap().contains("secret"));
}

#[tokio::test]
async fn a_layout_of_more_than_a_thousand_submodules_is_truncated_and_cannot_be_changed() {
    let f = Fixture::bare_parent().await;
    let entries: String = (0..1_001)
        .map(|number| format!("160000 {}\tmodule-{number:04}\n", f.baseline))
        .collect();
    f.git
        .run(
            &git_args!["update-index", "--add", "--index-info"],
            RunOptions::new(&f.parent).stdin(entries),
        )
        .await
        .unwrap();
    let context = f.context().await;
    assert_eq!((context.submodules.len(), context.truncated), (1_000, true));
    let message = f.refused(add(text(&f.source), "another", false), Reason::Other).await;
    assert!(message.starts_with("The submodule list is incomplete."));
}

#[tokio::test]
async fn compares_commits_on_both_sides_and_caps_a_long_history() {
    let f = Fixture::new().await;
    // 150 commits on the source, while the child has one of its own.
    let mut import = String::from("");
    for number in 0..150 {
        let subject = format!("Commit {number}");
        import.push_str(&format!(
            "commit refs/heads/main\ncommitter A <a@example.test> {} +0000\ndata {}\n{subject}\n",
            1_700_000_000 + number,
            subject.len()
        ));
        if number == 0 {
            import.push_str(&format!("from {}\n", f.baseline));
        }
    }
    f.git
        .run(
            &git_args!["fast-import", "--quiet", "--force"],
            RunOptions::new(&f.source).stdin(import),
        )
        .await
        .unwrap();
    let latest = f.git(&f.source, &["rev-parse", "main"]).await;
    f.git(&f.child(), &["fetch", "--quiet"]).await;
    f.git(&f.child(), &["config", "user.name", "Child"]).await;
    f.git(&f.child(), &["config", "user.email", "child@example.test"]).await;
    let own = f.commit(&f.child(), "own.txt", "own\n", "Own work").await;
    f.point("modules/demo", &latest).await;
    let submodule = f.submodule("modules/demo").await;

    let unstaged = compare(&f, &submodule, RepositorySubmoduleComparisonArea::Unstaged).await;
    assert_eq!((unstaged.ahead, unstaged.behind), (Some(1), Some(150)));
    assert!(unstaged.truncated);
    assert!((100..=102).contains(&unstaged.commits.len()));
    for id in [&own, &latest] {
        assert_eq!(unstaged.commits.iter().filter(|commit| &commit.id == id).count(), 1);
    }
    let staged = compare(&f, &submodule, RepositorySubmoduleComparisonArea::Staged).await;
    assert_eq!((staged.ahead, staged.behind), (Some(150), Some(0)));

    f.point("modules/demo", &own).await;
    let same = compare(
        &f,
        &f.submodule("modules/demo").await,
        RepositorySubmoduleComparisonArea::Unstaged,
    )
    .await;
    assert_eq!((same.ahead, same.behind, same.commits.len()), (Some(0), Some(0), 1));
    assert_eq!(same.commits[0].author, "Child");
}

#[tokio::test]
async fn a_comparison_names_commits_the_child_does_not_have_and_reads_nothing_uninitialized() {
    let f = Fixture::new().await;
    let missing = "1".repeat(40);
    f.point("modules/demo", &missing).await;
    let submodule = f.submodule("modules/demo").await;
    let staged = compare(&f, &submodule, RepositorySubmoduleComparisonArea::Staged).await;
    assert_eq!(staged.after.as_deref(), Some(missing.as_str()));
    assert_eq!((staged.ahead, staged.behind, staged.commits.len()), (None, None, 1));

    std::fs::remove_dir_all(f.child()).unwrap();
    let submodule = f.submodule("modules/demo").await;
    let runner = Recorder::new(&f);
    let empty = read_submodule_comparison(
        &runner,
        &f.parent,
        &submodule,
        RepositorySubmoduleComparisonArea::Staged,
    )
    .await
    .unwrap();
    sample("repositorySubmoduleComparisonSchema", &empty);
    assert!(empty.commits.is_empty() && runner.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_comparison_shows_commits_with_dates_git_cannot_print() {
    const EPOCH: &str = "1970-01-01T00:00:00Z";
    for (date, shown) in [
        // A local time before the epoch, for which `%aI` ends the whole `git log`.
        ("0 -1200", "1969-12-31T12:00:00-12:00"),
        ("-86400 +0000", EPOCH),
        ("99999999999999999999 +0000", EPOCH),
        ("", EPOCH),
        ("1700000000 +0230", "2023-11-15T00:43:20+02:30"),
    ] {
        let f = Fixture::new().await;
        let tree = f.git(&f.child(), &["rev-parse", "HEAD^{tree}"]).await;
        let commit = format!(
            "tree {tree}\nparent {}\nauthor A <a@x> {date}\ncommitter C <c@x> 1700000000 +0000\n\nOdd date\n",
            f.baseline
        );
        let options = RunOptions::new(f.child()).stdin(commit);
        let arguments = git_args!["hash-object", "-t", "commit", "-w", "--stdin", "--literally"];
        let id = f.git.run(&arguments, options).await.unwrap().line();
        // The commit is in the range first, then the only one compared.
        f.point("modules/demo", &id).await;
        let submodule = f.submodule("modules/demo").await;
        let staged = compare(&f, &submodule, RepositorySubmoduleComparisonArea::Staged).await;
        assert_eq!((staged.ahead, staged.behind), (Some(1), Some(0)), "{date}");
        let commit = staged.commits.iter().find(|commit| commit.id == id).unwrap();
        assert_eq!((commit.date.as_str(), commit.author.as_str()), (shown, "A"), "{date}");
        assert_eq!(commit.subject, "Odd date");
        assert!(staged.commits.iter().any(|commit| commit.id == f.baseline));
    }
}

pub async fn compare(
    f: &Fixture,
    submodule: &RepositorySubmodule,
    area: RepositorySubmoduleComparisonArea,
) -> RepositorySubmoduleComparison {
    let comparison = read_submodule_comparison(&*f.git, &f.parent, submodule, area)
        .await
        .unwrap();
    sample("repositorySubmoduleComparisonSchema", &comparison);
    comparison
}

#[test]
fn requests_are_refused_outside_the_contract() {
    fn accepts<T: serde::de::DeserializeOwned + Validate>(value: serde_json::Value) -> bool {
        serde_json::from_value::<T>(value).is_ok_and(|request| request.validate().is_ok())
    }
    let id = repository_id();
    let submodule = format!("submodule-{}", "b".repeat(64));
    let snapshot = "c".repeat(64);

    let comparison = json!({ "id": id, "submoduleId": submodule, "area": "staged" });
    sample("repositorySubmoduleComparisonRequestSchema", &comparison);
    assert!(accepts::<RepositorySubmoduleComparisonRequest>(comparison.clone()));
    let mut extra = comparison.clone();
    extra["path"] = json!("/unowned");
    assert!(!accepts::<RepositorySubmoduleComparisonRequest>(extra));
    let mut area = comparison;
    area["area"] = json!("both");
    assert!(!accepts::<RepositorySubmoduleComparisonRequest>(area));
    assert!(accepts::<RepositoryOpenSubmoduleRequest>(
        json!({ "id": id, "submoduleId": submodule })
    ));
    assert!(!accepts::<RepositoryOpenSubmoduleRequest>(
        json!({ "id": id, "submoduleId": "submodule-1" })
    ));

    let action = |action: serde_json::Value| json!({ "id": id, "snapshot": snapshot, "action": action });
    for valid in [
        json!({ "kind": "add", "path": "a/b", "url": "../a.git", "recursive": true }),
        json!({ "kind": "add", "path": "a", "url": "../a.git", "branch": "main", "recursive": false }),
        json!({ "kind": "init", "submoduleId": submodule, "recursive": true }),
        json!({ "kind": "update", "submoduleId": submodule, "recursive": true }),
        json!({ "kind": "sync", "submoduleId": submodule, "recursive": false }),
        json!({ "kind": "remove", "submoduleId": submodule, "force": false }),
    ] {
        sample("repositorySubmoduleActionRequestSchema", &action(valid.clone()));
        assert!(accepts::<RepositorySubmoduleActionRequest>(action(valid)));
    }
    for invalid in [
        json!({ "kind": "add", "path": "", "url": "a", "recursive": true }),
        json!({ "kind": "add", "path": "/a", "url": "a", "recursive": true }),
        json!({ "kind": "add", "path": "a/../b", "url": "a", "recursive": true }),
        json!({ "kind": "add", "path": "a", "url": "--upload-pack=x", "recursive": true }),
        json!({ "kind": "add", "path": "a", "url": "a\nb", "recursive": true }),
        json!({ "kind": "add", "path": "a", "url": "a", "branch": "", "recursive": true }),
        json!({ "kind": "add", "path": "a", "url": "a", "branch": null, "recursive": true }),
        json!({ "kind": "remove", "submoduleId": submodule, "recursive": true }),
        json!({ "kind": "deinit", "submoduleId": submodule }),
    ] {
        assert!(
            !accepts::<RepositorySubmoduleActionRequest>(action(invalid.clone())),
            "{invalid}"
        );
    }
}
