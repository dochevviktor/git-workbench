use std::path::Path;

use sha2::{Digest, Sha256};

use super::*;
use crate::testing::{temporary_directory, TempRepo};

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

async fn fingerprint_of(root: &Path, paths: &[&str]) -> String {
    topology_path_fingerprint(root, paths).await.unwrap()
}

async fn failure(root: &Path, paths: &[&str]) -> Error {
    topology_path_fingerprint(root, paths).await.unwrap_err()
}

fn is_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

// ---------------------------------------------------------------------------------------------
// topology_path_fingerprint
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn hashes_each_listed_entry_and_everything_below_listed_directories() {
    use std::os::unix::fs::MetadataExt;

    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    write(root, "a.txt", "a\n");
    write(root, "d/b.txt", "b\n");
    write(root, "d/sub/c.txt", "c\n");
    write(root, "d/.git/config", "[core]\n");
    write(root, "unlisted.txt", "not part of the scope\n");
    std::os::unix::fs::symlink("a.txt", root.join("d/link")).unwrap();

    let line = |path: &str| {
        let info = std::fs::symlink_metadata(root.join(path)).unwrap();
        format!(
            "{path}\0{}:{}:{}:{}:{}:{}\0",
            info.dev(),
            info.ino(),
            info.mode(),
            info.size(),
            i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec()),
            i128::from(info.ctime()) * 1_000_000_000 + i128::from(info.ctime_nsec()),
        )
    };
    // Listed paths in sorted order, then the children of each directory as it is reached.
    let expected = [
        line("a.txt"),
        line("d"),
        "missing.txt\0missing\0".to_owned(),
        line("d/b.txt"),
        line("d/link"),
        line("d/sub"),
        line("d/sub/c.txt"),
    ]
    .concat();
    let fingerprint = fingerprint_of(root, &["missing.txt", "d", "a.txt"]).await;
    assert_eq!(fingerprint, hex::encode(Sha256::digest(expected)));
    // The mode is hashed as a decimal number, file type included.
    assert!(line("a.txt").contains(&format!(
        ":{}:2:",
        std::fs::metadata(root.join("a.txt")).unwrap().mode()
    )));
}

#[tokio::test]
async fn is_independent_of_the_order_and_repetition_of_the_listed_paths() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    write(root, "a.txt", "a\n");
    write(root, "d/b.txt", "b\n");
    write(root, "d/sub/c.txt", "c\n");

    let fingerprint = fingerprint_of(root, &["a.txt", "d", "gone.txt"]).await;
    assert!(is_digest(&fingerprint));
    assert_eq!(
        fingerprint_of(root, &["gone.txt", "d", "a.txt", "d", "a.txt"]).await,
        fingerprint
    );
    // A child that is also listed explicitly is visited once, but the listing itself is hashed in
    // a different order, so the two scopes are different reviews.
    assert_ne!(
        fingerprint_of(root, &["a.txt", "d", "d/b.txt", "gone.txt"]).await,
        fingerprint
    );
    assert_ne!(fingerprint_of(root, &["a.txt", "d"]).await, fingerprint);
    // Owned strings are accepted as well.
    let owned = vec!["a.txt".to_owned(), "d".to_owned(), "gone.txt".to_owned()];
    assert_eq!(topology_path_fingerprint(root, &owned).await.unwrap(), fingerprint);
    // Nothing listed is the hash of nothing.
    assert_eq!(
        fingerprint_of(root, &[]).await,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

/// Git's output is read as text, in which such a name has lost its bytes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn expires_when_a_file_changes_whose_name_is_not_utf_8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    let folder = root.join(OsStr::from_bytes(b"caf\xe9"));
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("plain.txt"), "plain\n").unwrap();
    std::fs::write(folder.join(OsStr::from_bytes(b"na\xefve.txt")), "reviewed\n").unwrap();
    // Another name that reads the same.
    std::fs::write(folder.join(OsStr::from_bytes(b"na\xeeve.txt")), "other\n").unwrap();

    let listed = "caf\u{fffd}/na\u{fffd}ve.txt";
    for paths in [
        &["caf\u{fffd}/plain.txt", listed][..],
        &["caf\u{fffd}"],
        &["caf\u{fffd}/"],
    ] {
        for name in [&b"na\xefve.txt"[..], b"na\xeeve.txt", b"plain.txt"] {
            let reviewed = fingerprint_of(root, paths).await;
            assert_eq!(fingerprint_of(root, paths).await, reviewed);
            let path = folder.join(OsStr::from_bytes(name));
            let content = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{content}edited\n")).unwrap();
            assert_ne!(fingerprint_of(root, paths).await, reviewed, "{paths:?} {name:?}");
        }
    }
    // What is not there stays a missing entry of that name.
    assert_eq!(
        fingerprint_of(root, &["gone\u{fffd}"]).await,
        hex::encode(Sha256::digest("gone\u{fffd}\0missing\0"))
    );
}

#[tokio::test]
async fn expires_when_a_file_changes_without_changing_the_path_count() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    write(root, "dirty.txt", "reviewed\n");
    write(root, "tree/deep/nested.txt", "reviewed\n");
    write(root, "tree/.git/HEAD", "ref: refs/heads/main\n");
    let paths = ["dirty.txt", "tree"];
    let reviewed = fingerprint_of(root, &paths).await;
    assert_eq!(fingerprint_of(root, &paths).await, reviewed);

    // A different size.
    write(root, "dirty.txt", "edited after the review\n");
    let edited = fingerprint_of(root, &paths).await;
    assert_ne!(edited, reviewed);

    // The same size and bytes, written at another time.
    let file = std::fs::File::options()
        .write(true)
        .open(root.join("tree/deep/nested.txt"))
        .unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .unwrap();
    drop(file);
    let touched = fingerprint_of(root, &paths).await;
    assert_ne!(touched, edited);

    // A new entry anywhere below a listed directory.
    write(root, "tree/deep/new.txt", "new\n");
    let added = fingerprint_of(root, &paths).await;
    assert_ne!(added, touched);

    // A listed file that disappears.
    std::fs::remove_file(root.join("dirty.txt")).unwrap();
    let removed = fingerprint_of(root, &paths).await;
    assert_ne!(removed, added);

    // Git's own bookkeeping inside a listed directory is not part of the review.
    write(root, "tree/.git/HEAD", "ref: refs/heads/other\n");
    write(root, "tree/.git/index", "changed by a status refresh\n");
    assert_eq!(fingerprint_of(root, &paths).await, removed);
}

#[cfg(unix)]
#[tokio::test]
async fn records_a_symbolic_link_without_following_it() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    let outside = temporary_directory("git-workbench-topology-outside-");
    write(outside.path(), "secret.txt", "one\n");
    std::fs::create_dir(root.join("scope")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("scope/link")).unwrap();

    let before = fingerprint_of(root, &["scope"]).await;
    write(outside.path(), "secret.txt", "something much longer\n");
    write(outside.path(), "another.txt", "new\n");
    assert_eq!(fingerprint_of(root, &["scope"]).await, before);

    std::fs::remove_file(root.join("scope/link")).unwrap();
    std::os::unix::fs::symlink(root.join("scope"), root.join("scope/link")).unwrap();
    assert_ne!(fingerprint_of(root, &["scope"]).await, before);
}

#[tokio::test]
async fn refuses_paths_that_are_not_strictly_inside_the_worktree() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path().join("tree");
    write(&root, "a/b.txt", "b\n");
    write(directory.path(), "outside.txt", "outside\n");

    for path in [
        "",
        ".",
        "..",
        "../outside.txt",
        "a/../..",
        "a/../../outside.txt",
        "/",
        "./",
    ] {
        let error = failure(&root, &[path]).await;
        assert_eq!(error.to_string(), "Invalid worktree path.", "{path:?}");
        assert!(!error.is_expected());
    }
    // One invalid path refuses the whole scope.
    assert_eq!(
        failure(&root, &["a", "../outside.txt"]).await.to_string(),
        "Invalid worktree path."
    );
    // Components that resolve inside the worktree are accepted, and so is a name that merely
    // begins with two dots.
    assert!(is_digest(
        &fingerprint_of(&root, &["a/../a/b.txt", "..hidden", "a/./b.txt"]).await
    ));
    // A path that leaves the worktree and re-enters it by name ends inside it.
    assert!(is_digest(&fingerprint_of(&root, &["../tree/a"]).await));
    if cfg!(unix) {
        // A leading separator does not make the path absolute: it is still joined to the worktree.
        assert_eq!(
            fingerprint_of(&root, &["/etc"]).await,
            hex::encode(Sha256::digest("/etc\0missing\0"))
        );
    }
}

#[tokio::test]
async fn names_children_of_a_directory_listed_with_a_trailing_separator() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    write(root, "build/output.o", "object\n");
    let with_separator = fingerprint_of(root, &["build/"]).await;
    let without = fingerprint_of(root, &["build"]).await;
    // The listed name is hashed as given, so the two spellings are different scopes...
    assert_ne!(with_separator, without);
    // ...and both cover the directory's content.
    write(root, "build/output.o", "a different object\n");
    assert_ne!(fingerprint_of(root, &["build/"]).await, with_separator);
    assert_ne!(fingerprint_of(root, &["build"]).await, without);

    assert_eq!(
        join_relative("build/", "output.o"),
        format!("build{MAIN_SEPARATOR}output.o")
    );
    assert_eq!(
        join_relative("a//b/./c", "d"),
        ["a", "b", "c", "d"].join(MAIN_SEPARATOR_STR)
    );
    assert_eq!(join_relative("a/..", "b"), "b");
    assert_eq!(join_relative("../a", "b"), ["..", "a", "b"].join(MAIN_SEPARATOR_STR));
    assert_eq!(join_relative("a", ".."), ".");
    if cfg!(unix) {
        assert_eq!(join_relative("/etc", "passwd"), "/etc/passwd");
    }
}

#[tokio::test]
async fn refuses_a_scope_with_more_than_ten_thousand_entries() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    // Listed paths that do not exist cost nothing to visit and still count.
    let at_limit: Vec<String> = (0..10_000).map(|index| format!("missing-{index}")).collect();
    assert!(is_digest(&topology_path_fingerprint(root, &at_limit).await.unwrap()));
    let over_limit: Vec<String> = (0..10_001).map(|index| format!("missing-{index}")).collect();
    let error = topology_path_fingerprint(root, &over_limit).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "The worktree is too large to review safely for removal."
    );
    assert!(!error.is_expected());

    // A directory is refused as soon as its listing would pass the limit.
    std::fs::create_dir(root.join("big")).unwrap();
    for index in 0..9_999 {
        std::fs::write(root.join(format!("big/{index}")), "").unwrap();
    }
    assert!(is_digest(&fingerprint_of(root, &["big"]).await));
    std::fs::write(root.join("big/one-more"), "").unwrap();
    assert_eq!(
        failure(root, &["big"]).await.to_string(),
        "The worktree is too large to review safely for removal."
    );
}

#[tokio::test]
async fn reports_filesystem_failures_other_than_a_missing_entry() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    let too_long = "n".repeat(5_000);
    let error = failure(root, &[&too_long]).await;
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert!(!error.is_not_found());
    assert!(is_digest(&fingerprint_of(root, &["no/such/child"]).await));
}

/// Git still names the deleted files of a folder that a file has taken the place of. The digest
/// must cover the rest, or an edit after the review goes unnoticed.
#[tokio::test]
async fn a_path_below_a_file_is_missing() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    write(root, "folder", "now a file\n");
    write(root, "other.txt", "one\n");
    let paths = ["folder", "folder/deleted.txt", "other.txt"];
    let reviewed = fingerprint_of(root, &paths).await;
    assert!(is_digest(&reviewed));
    write(root, "other.txt", "edited after the review\n");
    assert_ne!(fingerprint_of(root, &paths).await, reviewed);
}

#[tokio::test]
async fn fingerprints_the_changes_git_reports_for_a_worktree() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "changed\n");
    repository.write("untracked dir/new.txt", "new\n");
    repository.write(".gitignore", "ignored/\n");
    repository.write("ignored/cache.bin", "cache\n");
    let status = repository
        .git(&[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignored=matching",
            "-z",
            "--",
        ])
        .await;
    let records = crate::repositories::working_tree::parse_working_tree_status(status.as_bytes()).unwrap();
    let paths: Vec<&str> = records.iter().map(|record| record.path.as_str()).collect();
    assert!(paths.contains(&"ignored/"), "{paths:?}");
    let reviewed = topology_path_fingerprint(&repository.path, &paths).await.unwrap();
    assert_eq!(
        topology_path_fingerprint(&repository.path, &paths).await.unwrap(),
        reviewed
    );
    // The ignored directory is listed by name only; its content still belongs to the review.
    repository.write("ignored/cache.bin", "a newer and longer cache\n");
    assert_ne!(
        topology_path_fingerprint(&repository.path, &paths).await.unwrap(),
        reviewed
    );
}

#[test]
fn sorts_like_javascript() {
    // U+FF5E sorts after U+1F600 in UTF-16 code units and before it in code points.
    let mut names = vec![
        "\u{ff5e}".to_owned(),
        "\u{1f600}".to_owned(),
        "a".to_owned(),
        "B".to_owned(),
    ];
    names.sort_by(|left, right| compare_utf16(left, right));
    assert_eq!(names, ["B", "a", "\u{1f600}", "\u{ff5e}"]);
}

// ---------------------------------------------------------------------------------------------
// find_unrelated_repository
// ---------------------------------------------------------------------------------------------

async fn find(root: &Path, allowed: &[PathBuf]) -> RepositorySearch {
    find_unrelated_repository(root, allowed, REPOSITORY_SEARCH_TIMEOUT)
        .await
        .unwrap()
}

/// The answer of a search that finished.
async fn has_unrelated_repository(root: &Path, allowed: &[PathBuf]) -> bool {
    match find(root, allowed).await {
        RepositorySearch::Clear => false,
        RepositorySearch::Found(_) => true,
        RepositorySearch::Incomplete(obstacle) => panic!("the search stopped: {obstacle:?}"),
    }
}

#[tokio::test]
async fn finds_no_repository_in_an_ordinary_child() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path().join("child");
    write(&root, "src/deep/file.txt", "content\n");
    write(&root, "cache/local.txt", "cache\n");
    assert!(!has_unrelated_repository(&root, &[]).await);

    // The child's own repository link, as a file (submodule, linked worktree) or a directory.
    write(&root, ".git", "gitdir: ../.git/modules/child\n");
    assert!(!has_unrelated_repository(&root, &[]).await);
    std::fs::remove_file(root.join(".git")).unwrap();
    write(&root, ".git/HEAD", "ref: refs/heads/main\n");
    assert!(!has_unrelated_repository(&root, &[]).await);

    // A root that is already gone has nothing to protect.
    assert!(!has_unrelated_repository(&directory.path().join("absent"), &[]).await);
}

#[tokio::test]
async fn finds_an_independently_initialized_repository_inside_the_child() {
    let repository = TempRepo::with_commit().await;
    let child = repository.path.join("child");
    write(&child, ".git", "gitdir: ../.git/modules/child\n");
    write(&child, "src/file.txt", "content\n");
    assert!(!has_unrelated_repository(&child, &[]).await);

    let unrelated = child.join("src/independent");
    std::fs::create_dir_all(&unrelated).unwrap();
    repository
        .git_in(&unrelated, &["init", "--quiet", "--initial-branch=main"])
        .await;
    write(&unrelated, "precious.txt", "preserve\n");
    assert!(has_unrelated_repository(&child, &[]).await);
    assert_eq!(
        std::fs::read_to_string(unrelated.join("precious.txt")).unwrap(),
        "preserve\n"
    );

    // A gitlink file marks a repository just as a directory does.
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path().join("child");
    write(&root, "vendor/library/.git", "gitdir: /elsewhere\n");
    assert!(has_unrelated_repository(&root, &[]).await);
}

#[tokio::test]
async fn accepts_reviewed_nested_children_but_nothing_hidden_inside_them() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path().join("child");
    write(&root, ".git", "gitdir: ../.git/modules/child\n");
    write(
        &root,
        "modules/nested/.git",
        "gitdir: ../../../.git/modules/child/modules/nested\n",
    );
    write(&root, "modules/nested/file.txt", "nested\n");
    assert!(has_unrelated_repository(&root, &[]).await);

    let nested = root.join("modules/nested");
    assert!(!has_unrelated_repository(&root, std::slice::from_ref(&nested)).await);
    // Listing the root or an unrelated directory does not excuse the nested child.
    assert!(has_unrelated_repository(&root, &[root.clone(), root.join("modules")]).await);

    write(&nested, "deeper/unrelated/.git/HEAD", "ref: refs/heads/main\n");
    assert!(has_unrelated_repository(&root, std::slice::from_ref(&nested)).await);
    assert!(!has_unrelated_repository(&root, &[nested.clone(), nested.join("deeper/unrelated")]).await);
}

#[tokio::test]
async fn finds_a_repository_among_more_entries_than_a_review_can_hold() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path().join("child");
    std::fs::create_dir_all(root.join("many/deep/er")).unwrap();
    for index in 0..30_000 {
        std::fs::write(root.join(format!("many/{index}")), "").unwrap();
    }
    write(&root, ".git", "gitdir: elsewhere\n");
    write(&root, "known/.git/HEAD", "x\n");
    let known = [root.join("known")];
    assert!(matches!(find(&root, &known).await, RepositorySearch::Clear));
    let RepositorySearch::Found(path) = find(&root, &[]).await else {
        panic!("a child that is not known is unrelated");
    };
    assert_eq!(path, root.join("known"));

    write(&root, "many/deep/er/.git", "gitdir: elsewhere\n");
    let RepositorySearch::Found(path) = find(&root, &known).await else {
        panic!("the hidden repository was missed");
    };
    assert_eq!(path, root.join("many/deep/er"));
}

#[tokio::test]
async fn a_search_that_ran_out_of_time_or_was_kept_out_is_incomplete() {
    let directory = temporary_directory("git-workbench-topology-");
    let root = directory.path();
    assert!(matches!(
        find_unrelated_repository(root, &[], Duration::ZERO).await.unwrap(),
        RepositorySearch::Incomplete(SearchObstacle::TimedOut)
    ));
    assert!(matches!(find(&root.join("absent"), &[]).await, RepositorySearch::Clear));
    write(root, "file.txt", "not a directory\n");
    let RepositorySearch::Incomplete(SearchObstacle::Unreadable { directory, .. }) =
        find(&root.join("file.txt"), &[]).await
    else {
        panic!("a file cannot be searched");
    };
    assert_eq!(directory, root.join("file.txt"));
}

#[cfg(unix)]
#[tokio::test]
async fn does_not_follow_links_to_other_repositories() {
    let directory = temporary_directory("git-workbench-topology-");
    write(directory.path(), "other/.git/HEAD", "x\n");
    let root = directory.path().join("child");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(directory.path().join("other"), root.join("link")).unwrap();
    assert!(matches!(find(&root, &[]).await, RepositorySearch::Clear));
}
