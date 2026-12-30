use super::*;
use crate::testing::TempRepo;

/// `main` ignores `settings` and `cache/`; `other` tracks a file `settings` and one named `cache`.
async fn ignoring() -> TempRepo {
    let repository = TempRepo::init().await;
    repository
        .commit_file(".gitignore", "settings\ncache\nfolder\n", "base")
        .await;
    repository.git(&["checkout", "--quiet", "-b", "other"]).await;
    for (name, content) in [
        ("settings", "theirs\n"),
        ("cache", "theirs\n"),
        ("folder/file", "theirs\n"),
    ] {
        repository.write(name, content);
    }
    repository
        .git(&["add", "--force", "settings", "cache", "folder/file"])
        .await;
    repository.git(&["commit", "--quiet", "-m", "track them"]).await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository
}

async fn in_the_way_of(repository: &TempRepo, incoming: Incoming<'_>) -> Vec<String> {
    let mut files = ignored_in_the_way(&*repository.runner, &repository.path, incoming)
        .await
        .unwrap();
    files.sort();
    files
}

#[tokio::test]
async fn finds_what_a_commit_would_replace_and_nothing_else() {
    let repository = ignoring().await;
    let other = repository.git(&["rev-parse", "other"]).await;
    let checkout = Incoming::Files(&other);
    assert!(in_the_way_of(&repository, checkout).await.is_empty());

    // A file, a folder where a file goes and a file where a folder goes.
    repository.write("settings", "mine\n");
    repository.write("cache/one", "mine\n");
    repository.write("cache/two", "mine\n");
    repository.write("folder", "mine\n");
    let all = ["cache/one", "cache/two", "folder", "settings"];
    let parent = format!("{other}^");
    for incoming in [
        checkout,
        Incoming::Merge(&other),
        Incoming::Rebase(&other),
        Incoming::Change {
            from: Some(&parent),
            to: Some(&other),
        },
    ] {
        assert_eq!(in_the_way_of(&repository, incoming).await, all, "{incoming:?}");
    }
    let refusal = refuse_overwriting_ignored(&*repository.runner, &repository.path, checkout, "the checkout")
        .await
        .unwrap();
    assert_eq!(
        refusal.as_deref(),
        Some(
            "Git ignores 'cache/one', 'cache/two', 'folder' and 1 more here, and the checkout would overwrite them, \
             so it was not started. Move or rename them first, then try again."
        )
    );

    // Git refuses to touch an untracked file by itself.
    repository.write(".gitignore", "cache\nfolder\n");
    assert_eq!(
        in_the_way_of(&repository, checkout).await,
        ["cache/one", "cache/two", "folder"]
    );
}

/// The usual reason for such a file: this branch stopped tracking it, and the other one did not.
#[tokio::test]
async fn a_file_only_this_branch_stopped_tracking_stops_no_merge() {
    let repository = TempRepo::init().await;
    repository.write("settings", "shared\n");
    repository.git(&["add", "settings"]).await;
    let base = repository.commit_file("base.txt", "base\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "other"]).await;
    let other = repository.commit_file("other.txt", "other\n", "other").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.git(&["rm", "--quiet", "--cached", "settings"]).await;
    repository
        .commit_file(".gitignore", "settings\n", "ignore settings")
        .await;
    repository.write("settings", "mine\n");
    assert!(in_the_way_of(&repository, Incoming::Merge(&other)).await.is_empty());
    // The files of the other branch and a rebase on it do bring it back.
    for incoming in [Incoming::Files(&other), Incoming::Rebase(&other)] {
        assert_eq!(in_the_way_of(&repository, incoming).await, ["settings"], "{incoming:?}");
    }
    // A rebase on the own base changes nothing; applying its commits again does.
    assert!(in_the_way_of(&repository, Incoming::Rebase(&base)).await.is_empty());
    assert_eq!(
        in_the_way_of(&repository, Incoming::Replay(Some(&base))).await,
        ["settings"]
    );

    // A change to it on the other branch is a conflict, and Git writes that file.
    repository.git(&["checkout", "--quiet", "--force", "other"]).await;
    let changed = repository.commit_file("settings", "theirs\n", "change settings").await;
    repository.git(&["checkout", "--quiet", "--force", "main"]).await;
    repository.write("settings", "mine\n");
    assert_eq!(
        in_the_way_of(&repository, Incoming::Merge(&changed)).await,
        ["settings"]
    );
}

#[tokio::test]
async fn finds_a_file_that_a_replayed_commit_had_and_a_later_one_deleted() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("base.txt", "base\n", "base").await;
    repository.commit_file("built", "tracked by mistake\n", "one").await;
    repository.git(&["rm", "--quiet", "built"]).await;
    repository.commit_file(".gitignore", "built\n", "two").await;
    repository.git(&["branch", "topic"]).await;
    repository.git(&["checkout", "--quiet", "-b", "upstream", &base]).await;
    let upstream = repository.commit_file("upstream.txt", "new\n", "upstream").await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    repository.write("built", "mine\n");
    for incoming in [
        Incoming::Rebase(&upstream),
        Incoming::Replay(Some(&base)),
        Incoming::Replay(None),
    ] {
        assert_eq!(in_the_way_of(&repository, incoming).await, ["built"], "{incoming:?}");
    }
}

#[tokio::test]
async fn finds_what_undoing_a_commit_and_applying_a_stash_would_replace() {
    let repository = TempRepo::init().await;
    let first = repository.commit_file("settings", "theirs\n", "track settings").await;
    repository.git(&["rm", "--quiet", "settings"]).await;
    let deletion = repository.commit_file(".gitignore", "settings\n", "ignore it").await;
    repository.write("settings", "new\n");
    repository.git(&["add", "--force", "settings"]).await;
    repository.git(&["stash", "push", "--quiet"]).await;
    let stash = repository.git(&["rev-parse", "stash@{0}"]).await;
    let undone = Incoming::Change {
        from: Some(&deletion),
        to: Some(&first),
    };
    for incoming in [undone, Incoming::Stash(&stash)] {
        assert!(in_the_way_of(&repository, incoming).await.is_empty(), "{incoming:?}");
    }
    repository.write("settings", "mine\n");
    for incoming in [undone, Incoming::Stash(&stash)] {
        assert_eq!(in_the_way_of(&repository, incoming).await, ["settings"], "{incoming:?}");
    }
    // Taking back the first commit deletes a file at most, and applying it again adds it.
    let removed = Incoming::Change {
        from: Some(&first),
        to: None,
    };
    assert!(in_the_way_of(&repository, removed).await.is_empty());
    let added = Incoming::Change {
        from: None,
        to: Some(&first),
    };
    assert_eq!(in_the_way_of(&repository, added).await, ["settings"]);
}

/// A branch without commits has no files, so every file of what it takes over is a new one.
#[tokio::test]
async fn finds_what_a_branch_without_commits_would_replace() {
    let repository = ignoring().await;
    repository.write("tracked.txt", "stashed\n");
    repository.git(&["add", "tracked.txt"]).await;
    repository.git(&["stash", "push", "--quiet"]).await;
    repository.git(&["switch", "--quiet", "--orphan", "empty"]).await;
    repository.ignore("settings\ncache\ntracked.txt");
    for incoming in [Incoming::Files("other"), Incoming::Merge("other")] {
        assert!(in_the_way_of(&repository, incoming).await.is_empty());
    }
    repository.write("settings", "mine\n");
    repository.write("cache/deep", "mine\n");
    repository.write("tracked.txt", "mine\n");
    for incoming in [Incoming::Files("other"), Incoming::Merge("other")] {
        assert_eq!(in_the_way_of(&repository, incoming).await, ["cache/deep", "settings"]);
    }
    assert_eq!(
        in_the_way_of(&repository, Incoming::Stash("stash@{0}")).await,
        ["tracked.txt"]
    );
}

/// Git compares names with their ASCII letters folded; Windows and macOS fold the others as well.
#[tokio::test]
async fn finds_an_ignored_file_whose_name_differs_in_the_case_of_any_letter() {
    let repository = TempRepo::with_commit().await;
    repository.ignore("*.TXT\nÄRGER");
    for name in ["Änderung.TXT", "ÄRGER/Datei", "Änderung.TXT.TXT", "PLAIN.TXT"] {
        repository.write(name, "mine\n");
    }
    for (paths, found) in [
        (&["änderung.txt"][..], &["Änderung.TXT"][..]),
        (&["ärger"], &["ÄRGER/Datei"]),
        (&["plain.txt"], &["PLAIN.TXT"]),
        (&["plain.txt", "änderung.txt"], &["PLAIN.TXT", "Änderung.TXT"]),
        (&["ärge"], &[]),
    ] {
        let paths: Vec<String> = paths.iter().map(|&path| path.to_owned()).collect();
        let below = |ignores_case| {
            list_below(
                &*repository.runner,
                &repository.path,
                &paths,
                Unlisted::Ignored,
                ignores_case,
            )
        };
        let mut files = below(true).await.unwrap();
        files.sort();
        assert_eq!(files, found, "{paths:?}");
        assert!(below(false).await.unwrap().is_empty());
    }
}
