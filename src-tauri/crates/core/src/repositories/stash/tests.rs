use std::sync::Mutex;

use async_trait::async_trait;

use super::fixtures::many_stashes;
use super::*;
use crate::error::{ErrorCode, GitCommandError};
use crate::git::GitVersion;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

/// Answers every command from a function and records the arguments.
struct Scripted<F> {
    answer: F,
    calls: Mutex<Vec<Vec<String>>>,
}

impl<F> Scripted<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl<F: Fn(&[String]) -> Result<Vec<u8>> + Send + Sync> GitRun for Scripted<F> {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], _options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        (self.answer)(args).map(|stdout| CommandResult {
            stdout,
            ..CommandResult::default()
        })
    }

    async fn version(&self) -> Result<GitVersion> {
        unreachable!("no service reads the version")
    }
}

/// `main` with `a.txt` and `b.txt` committed as "base".
async fn fixture() -> TempRepo {
    let repository = TempRepo::init().await;
    repository.write("a.txt", "a base\n");
    repository.write("b.txt", "b base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    repository
}

async fn stashes(repository: &TempRepo) -> Vec<RepositoryStashEntry> {
    let (stashes, more) = read_stashes(&*repository.runner, &repository.path).await.unwrap();
    assert!(!more);
    stashes
}

async fn details(repository: &TempRepo, stash_id: &str) -> Result<RepositoryStashDetails> {
    read_stash_details(
        &*repository.runner,
        ReadStashDetailsInput {
            repository_id: repository_id(),
            cwd: repository.path.clone(),
            stash_id: stash_id.to_owned(),
        },
    )
    .await
}

async fn patch(repository: &TempRepo, target: RepositoryPatchTarget) -> Result<Vec<u8>> {
    read_patch(
        &*repository.runner,
        ReadPatchInput {
            repository_id: repository_id(),
            cwd: repository.path.clone(),
            target,
        },
    )
    .await
}

fn working(paths: &[&str], include_untracked: bool) -> RepositoryPatchTarget {
    RepositoryPatchTarget::Working {
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        include_untracked,
        changes_snapshot: None,
    }
}

fn commit(commit_id: &str, parent: Option<u8>) -> RepositoryPatchTarget {
    RepositoryPatchTarget::Commit {
        commit_id: commit_id.to_owned(),
        parent,
    }
}

fn contains(bytes: &[u8], text: &str) -> bool {
    String::from_utf8_lossy(bytes).contains(text)
}

fn assert_not_found(error: &Error) {
    assert!(error.downcast_ref::<StashNotFoundError>().is_some(), "{error:?}");
}

#[tokio::test]
async fn inspects_and_exports_commit_stash_and_selected_working_patches() {
    let repository = fixture().await;
    repository.write("a.txt", "working\n");
    assert!(contains(
        &patch(&repository, working(&["a.txt"], true)).await.unwrap(),
        "working"
    ));

    repository.git(&["stash", "push", "--quiet", "-m", "export me"]).await;
    let entry = stashes(&repository).await.remove(0);
    let details = details(&repository, &entry.commit_id).await.unwrap();
    sample("repositoryStashDetailsSchema", &details);
    assert_eq!(details.state, RepositoryStashDetailsState::Text);
    assert_eq!(details.entry.message, "export me");
    assert!(details.content.contains("working"));
    assert_eq!(details.byte_length, Some(details.content.len() as u32));
    assert_eq!(details.message, None);

    let stash = RepositoryPatchTarget::Stash {
        stash_id: entry.commit_id,
    };
    assert!(contains(&patch(&repository, stash).await.unwrap(), "working"));
    let head = repository.head().await;
    assert!(contains(
        &patch(&repository, commit(&head, None)).await.unwrap(),
        "Subject: [PATCH] base"
    ));
}

#[tokio::test]
async fn exports_the_exact_root_and_selected_merge_parent_and_refuses_an_ambiguous_or_invalid_parent() {
    let repository = TempRepo::init().await;
    let root = repository.commit_file("root.txt", "root\n", "Baseline").await;
    let bytes = patch(&repository, commit(&root, None)).await.unwrap();
    assert!(contains(&bytes, "Subject: [PATCH] Baseline"));
    assert!(contains(&bytes, "new file mode"));
    repository.git(&["checkout", "-qb", "side"]).await;
    repository.commit_file("side.txt", "side\n", "Side").await;
    repository.git(&["checkout", "-q", "main"]).await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "Merge side", "side"])
        .await;
    let merge = repository.head().await;

    for parent in [None, Some(0), Some(3)] {
        let error = patch(&repository, commit(&merge, parent)).await.unwrap_err();
        let expected = error.as_expected().unwrap();
        assert_eq!(expected.code, ErrorCode::Unavailable);
        assert_eq!(expected.message, "Choose a valid parent for the merge commit patch.");
    }
    for parent in [1, 2] {
        let expected = repository
            .try_git(&[
                "diff",
                "--no-ext-diff",
                "--binary",
                "--full-index",
                "--find-renames",
                &format!("{merge}^{parent}"),
                &merge,
                "--",
            ])
            .await
            .unwrap()
            .stdout;
        assert_eq!(
            patch(&repository, commit(&merge, Some(parent))).await.unwrap(),
            expected
        );
    }
    // An ordinary commit has a first parent but no second one.
    let side = repository.git(&["rev-parse", "side"]).await;
    assert!(contains(
        &patch(&repository, commit(&side, Some(1))).await.unwrap(),
        "+side"
    ));
    assert!(patch(&repository, commit(&side, Some(2)))
        .await
        .unwrap_err()
        .is_expected());
}

#[tokio::test]
async fn lists_stashes_newest_first_with_branch_message_date_and_untracked_parent() {
    let repository = fixture().await;
    assert!(stashes(&repository).await.is_empty());
    let dated = async |args: &[&str], date: &str| {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        let options = RunOptions::new(&repository.path)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
        repository.runner.run(&args, options).await.unwrap();
    };
    repository.write("a.txt", "first stash\n");
    dated(
        &["stash", "push", "--quiet", "-m", "first: with colon"],
        "2026-02-01T12:00:00+02:00",
    )
    .await;
    repository.git(&["checkout", "--quiet", "--detach"]).await;
    repository.write("untracked.txt", "second stash\n");
    dated(
        &["stash", "push", "--quiet", "--include-untracked"],
        "2026-02-02T12:00:00+00:00",
    )
    .await;

    let entries = stashes(&repository).await;
    for entry in &entries {
        sample("repositoryStashEntrySchema", entry);
    }
    let short = repository.git(&["rev-parse", "--short", "HEAD"]).await;
    assert_eq!(
        entries,
        [
            RepositoryStashEntry {
                selector: "stash@{0}".to_owned(),
                commit_id: repository.git(&["rev-parse", "stash@{0}"]).await,
                message: format!("{short} base"),
                branch: Some("(no branch)".to_owned()),
                created_at: "2026-02-02T12:00:00.000Z".to_owned(),
                includes_untracked: true,
            },
            RepositoryStashEntry {
                selector: "stash@{1}".to_owned(),
                commit_id: repository.git(&["rev-parse", "stash@{1}"]).await,
                message: "first: with colon".to_owned(),
                branch: Some("main".to_owned()),
                created_at: "2026-02-01T10:00:00.000Z".to_owned(),
                includes_untracked: false,
            },
        ]
    );
    // The older stash is found by its commit although its selector moved.
    let details = details(&repository, &entries[1].commit_id).await.unwrap();
    assert!(details.content.contains("+first stash"));
}

#[tokio::test]
async fn lists_an_index_only_stash_with_new_files_as_two_parents() {
    let repository = fixture().await;
    repository.write("a.txt", "staged\n");
    repository.write("new.txt", "new file\n");
    repository.git(&["add", "--all"]).await;
    repository.write("a.txt", "unstaged\n");
    repository.git(&["stash", "push", "--quiet"]).await;
    let entry = stashes(&repository).await.remove(0);
    let parents = repository.git(&["show", "-s", "--format=%P", &entry.commit_id]).await;
    assert_eq!(parents.split(' ').count(), 2);
    assert!(!entry.includes_untracked);
}

#[test]
fn separates_the_branch_from_the_message_as_the_original_expression_does() {
    for (subject, branch, message) in [
        ("On main: selected work", Some("main"), "selected work"),
        (
            "WIP on feature/x: 1234567 subject: with colon",
            Some("feature/x"),
            "1234567 subject: with colon",
        ),
        ("index on main: 1234567 base", Some("main"), "1234567 base"),
        ("WIP on (no branch): 1234567 base", Some("(no branch)"), "1234567 base"),
        ("On main:", Some("main"), ""),
        ("On main: \u{feff}\u{a0} padded ", Some("main"), "padded "),
        ("On : x", None, "On : x"),
        ("On : x: y", Some(": x"), "y"),
        ("On main", None, "On main"),
        ("on main: x", None, "on main: x"),
        ("On main: a\rb", None, "On main: a\rb"),
        ("On main: a\u{2028}b: c", None, "On main: a\u{2028}b: c"),
        ("On main:\u{2028}x", Some("main"), "x"),
        ("renamed café", None, "renamed café"),
    ] {
        assert_eq!(parse_subject(subject), (branch, message), "{subject:?}");
    }
}

fn line(selector: &str, id: &str, parents: &str, time: &str, subject: &str) -> String {
    format!("{selector}\0{id}\0{parents}\0{time}\0{subject}")
}

#[test]
fn accepts_blank_lines_and_crlf_and_refuses_records_that_are_not_exact() {
    let id = "b".repeat(40);
    let first = line("stash@{0}", &id, "p q r", "1700000000", "On main: x\r");
    let second = line("stash@{12}", &"c".repeat(64), "", "0", "plain");
    let entries = parse_stash_list(format!("\n{first}\r\n\r\n{second}\n").as_bytes()).unwrap();
    assert_eq!(entries.len(), 2);
    // Only one carriage return belongs to the line ending, and the other keeps the prefix whole.
    assert_eq!(entries[0].message, "On main: x\r");
    assert!(entries[0].includes_untracked);
    assert_eq!(entries[0].created_at, "2023-11-14T22:13:20.000Z");
    assert_eq!(entries[1].created_at, "1970-01-01T00:00:00.000Z");
    assert!(!entries[1].includes_untracked);

    let good = line("stash@{0}", &id, "", "1", "ok");
    for bad in [
        line("stash@{}", &id, "", "1", "x"),
        line("stash@{2026-01-01}", &id, "", "1", "x"),
        line("stash@{0}", "HEAD", "", "1", "x"),
        line("stash@{0}", &id, "", "1", "x\0y"),
        "stash@{0}".to_owned(),
    ] {
        let error = parse_stash_list(format!("{good}\n\n{bad}\n").as_bytes()).unwrap_err();
        assert_eq!(error.to_string(), "Git returned an invalid stash record at index 1.");
        assert!(!error.is_expected());
    }
}

#[test]
fn an_unusual_stash_is_cut_to_the_contract_and_never_hides_the_others() {
    let id = "b".repeat(40);
    let lines = [
        line("stash@{0}", &id, "", "", "On main: no date"),
        line("stash@{1}", &id, "", "99999999999999999999999", "On main: no such date"),
        line("stash@{2}", &id, "", "253402300800", "On main: year 10000"),
        line("stash@{3}", &id, "", "253402300799", &"m".repeat(16_385)),
        line(
            "stash@{4}",
            &id,
            "",
            "1",
            &format!("On {}: long branch", "b".repeat(4_097)),
        ),
        line("stash@{5}", &id, "", "1", ""),
    ];
    let entries = parse_stash_list(lines.join("\n").as_bytes()).unwrap();
    for entry in &entries {
        sample("repositoryStashEntrySchema", entry);
    }
    let dates: Vec<&str> = entries.iter().map(|entry| entry.created_at.as_str()).collect();
    assert_eq!(dates[..3], ["1970-01-01T00:00:00.000Z"; 3]);
    assert_eq!(dates[3], "9999-12-31T23:59:59.000Z");
    assert_eq!(entries[3].message, "m".repeat(16_384));
    assert_eq!(entries[4].branch.as_deref(), Some("b".repeat(4_096).as_str()));
    assert_eq!((entries[5].message.as_str(), &entries[5].branch), ("", &None));
}

#[tokio::test]
async fn lists_a_stash_stored_without_a_message_among_the_others() {
    let repository = fixture().await;
    repository.write("a.txt", "ordinary\n");
    repository.git(&["stash", "push", "--quiet", "-m", "ordinary"]).await;
    repository.write("a.txt", "work\n");
    let created = repository.git(&["stash", "create"]).await;
    repository.git(&["stash", "store", "-m", "", &created]).await;
    let entries = stashes(&repository).await;
    let listed: Vec<_> = entries.iter().map(|entry| entry.message.as_str()).collect();
    assert_eq!(listed, ["", "ordinary"]);
    assert_eq!(entries[0].commit_id, created);
    sample("repositoryStashEntrySchema", &entries[0]);
    let details = details(&repository, &created).await.unwrap();
    assert!(details.content.contains("+work"));
}

#[tokio::test]
async fn keeps_messages_with_other_bytes_and_control_characters() {
    let repository = fixture().await;
    repository.write("a.txt", "work\n");
    let created = repository.git(&["stash", "create"]).await;
    let log = repository.git_dir().join("logs/refs/stash");
    repository
        .git(&["stash", "store", "-m", "On main: placeholder", &created])
        .await;
    let written = std::fs::read(&log).unwrap();
    let at = written.windows(11).position(|window| window == b"placeholder").unwrap();
    let mut replaced = written[..at].to_vec();
    replaced.extend_from_slice(b"caf\xe9 \x01\x1b[0m\x1f end\n");
    std::fs::write(&log, replaced).unwrap();
    let entry = stashes(&repository).await.remove(0);
    assert_eq!(entry.message, "caf\u{fffd} \u{1}\u{1b}[0m\u{1f} end");
    assert_eq!(entry.branch.as_deref(), Some("main"));
}

#[tokio::test]
async fn details_report_an_unknown_an_empty_and_a_too_large_stash() {
    let repository = fixture().await;
    assert_not_found(&details(&repository, &"d".repeat(40)).await.unwrap_err());
    assert_not_found(&details(&repository, "stash@{0}").await.unwrap_err());

    let id = "e".repeat(40);
    let list = line("stash@{3}", &id, "", "1", "On main: x");
    let input = || ReadStashDetailsInput {
        repository_id: repository_id(),
        cwd: PathBuf::from("/repository"),
        stash_id: id.clone(),
    };
    let empty = Scripted::new(|args: &[String]| {
        Ok(if args[1] == "list" {
            list.clone().into_bytes()
        } else {
            Vec::new()
        })
    });
    let read = read_stash_details(&empty, input()).await.unwrap();
    sample("repositoryStashDetailsSchema", &read);
    assert_eq!(read.byte_length, Some(0));
    assert_eq!(
        read.message.as_deref(),
        Some("This stash has no displayable file changes.")
    );
    assert_eq!(
        empty.calls.lock().unwrap()[1],
        [
            "stash",
            "show",
            "--patch",
            "--binary",
            "--include-untracked",
            "--no-color",
            "--format=",
            &id
        ]
    );

    let large = Scripted::new(|args: &[String]| {
        if args[1] == "list" {
            Ok(list.clone().into_bytes())
        } else {
            Err(GitError::OutputLimit(OutputStream::Stdout).into())
        }
    });
    let read = read_stash_details(&large, input()).await.unwrap();
    sample("repositoryStashDetailsSchema", &read);
    assert_eq!(read.state, RepositoryStashDetailsState::TooLarge);
    assert_eq!((read.content.as_str(), read.byte_length), ("", None));
    assert_eq!(
        read.message.as_deref(),
        Some("This stash is too large to display inline.")
    );

    // Decoded text can outgrow the limit the raw output met.
    let inflated = Scripted::new(|args: &[String]| {
        Ok(if args[1] == "list" {
            list.clone().into_bytes()
        } else {
            vec![0xff; 3 * 1024 * 1024]
        })
    });
    assert_eq!(read_stash_details(&inflated, input()).await.unwrap(), read);
}

#[tokio::test]
async fn details_replace_bytes_that_are_not_utf8() {
    let repository = fixture().await;
    repository.write("a.txt", b"caf\xe9\n");
    repository.git(&["stash", "push", "--quiet"]).await;
    let entry = stashes(&repository).await.remove(0);
    let read = details(&repository, &entry.commit_id).await.unwrap();
    assert!(read.content.contains("+caf\u{fffd}"));
    assert_eq!(read.byte_length, Some(read.content.len() as u32));
    // The exported patch keeps them.
    let stash = RepositoryPatchTarget::Stash {
        stash_id: entry.commit_id,
    };
    let bytes = patch(&repository, stash).await.unwrap();
    assert!(bytes.windows(5).any(|window| window == b"+caf\xe9"));
}

#[tokio::test]
async fn refuses_patches_of_commits_and_stashes_that_do_not_exist() {
    let repository = fixture().await;
    let blob = repository.git(&["rev-parse", "HEAD:a.txt"]).await;
    for id in ["f".repeat(40), blob, "HEAD".to_owned(), "--all".to_owned()] {
        let error = patch(&repository, commit(&id, None)).await.unwrap_err();
        assert!(error.downcast_ref::<PatchCommitNotFoundError>().is_some(), "{error:?}");
        assert_eq!(
            error.to_string(),
            "That commit is no longer available. Refresh the history and try again."
        );
        let stash = RepositoryPatchTarget::Stash { stash_id: id };
        let error = patch(&repository, stash).await.unwrap_err();
        assert_not_found(&error);
        assert_eq!(
            error.to_string(),
            "That stash is no longer available. Refresh the stash list and try again."
        );
    }
}

#[tokio::test]
async fn exports_staged_unstaged_renamed_and_untracked_paths_once_each() {
    let repository = fixture().await;
    repository.git(&["mv", "b.txt", "renamed.txt"]).await;
    repository.write("a.txt", "a changed\n");
    repository.write("new [1].txt", b"new\xff\n");
    let bytes = patch(
        &repository,
        working(&["new [1].txt", "b.txt", "a.txt", "renamed.txt", "a.txt"], true),
    )
    .await
    .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert_eq!(text.matches("+a changed").count(), 1);
    assert!(text.contains("rename from b.txt\nrename to renamed.txt"));
    assert!(bytes.windows(5).any(|window| window == b"+new\xff"));
    // Tracked changes come first, whatever the order of the selection.
    assert!(text.find("a changed") < text.find("new [1].txt"));
    // The window names a renamed file by its new name only. The patch still removes the old one.
    let bytes = patch(&repository, working(&["renamed.txt"], true)).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(text.contains("rename from b.txt\nrename to renamed.txt"), "{text}");
    assert_eq!(text.matches("diff --git ").count(), 1);

    let error = patch(&repository, working(&["new [1].txt"], false)).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "The selected patch includes untracked files, but untracked files were excluded."
    );
    let error = patch(&repository, working(&["a.txt", "missing.txt"], true))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "A selected working-tree path is no longer changed. Refresh and try again."
    );
}

/// A thousand paths can be selected, more than fit on one command line of Windows.
#[tokio::test]
async fn exports_many_paths_with_several_commands_and_names_a_rename_in_one() {
    let repository = fixture().await;
    let folder = "a folder with a long name/".repeat(6);
    let paths: Vec<String> = (0..300).map(|number| format!("{folder}{number:03}.txt")).collect();
    for path in &paths {
        repository.write(path, format!("content of {path}\n"));
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "many"]).await;
    // A pattern would select other files as well.
    repository.write("[ab].txt", "tracked\n");
    repository.git(&["add", "--all"]).await;
    repository.write("a.txt", "not selected\n");
    let mut selected = vec!["[ab].txt".to_owned()];
    for path in &paths {
        let renamed = path.replace("a folder", "z folder");
        std::fs::create_dir_all(repository.path.join(&renamed).parent().unwrap()).unwrap();
        std::fs::rename(repository.path.join(path), repository.path.join(&renamed)).unwrap();
        selected.extend([path.clone(), renamed]);
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["reset", "--quiet", "--", "a.txt"]).await;

    let selected: Vec<&str> = selected.iter().map(String::as_str).collect();
    let bytes = patch(&repository, working(&selected, false)).await.unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert_eq!(text.matches("\nrename from ").count(), 300, "{}", &text[..2_000]);
    assert_eq!(text.matches("diff --git ").count(), 301);
    assert!(!text.contains("not selected"));

    // Together they are the change.
    repository.git(&["checkout", "--quiet", "--", "a.txt"]).await;
    let staged = repository.git(&["write-tree"]).await;
    repository.git(&["reset", "--quiet", "--hard"]).await;
    let file = repository.sibling("many.patch");
    std::fs::write(&file, bytes).unwrap();
    repository.git(&["apply", "--index", file.to_str().unwrap()]).await;
    assert_eq!(repository.git(&["write-tree"]).await, staged);
}

#[tokio::test]
async fn exports_the_index_before_the_first_commit() {
    let repository = TempRepo::init().await;
    repository.write("first.txt", "first\n");
    repository.git(&["add", "first.txt"]).await;
    let bytes = patch(&repository, working(&["first.txt"], false)).await.unwrap();
    assert!(contains(&bytes, "new file mode"));
    assert!(contains(&bytes, "+first"));
}

/// More than one command line holds. The patch has every file once, and only those.
#[tokio::test]
async fn exports_more_files_than_fit_on_a_command_line() {
    let repository = TempRepo::init().await;
    let folder = "a folder with a long name/".repeat(4);
    let names: Vec<String> = (0..1_200).map(|index| format!("{folder}file {index:04}")).collect();
    for name in &names {
        repository.write(name, "base\n");
    }
    // Git takes these characters for a pattern that also matches the first file.
    repository.write("file[1]", "base\n");
    repository.write("file1", "base\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "--message", "Base"]).await;
    for name in &names {
        repository.write(name, "changed\n");
    }
    repository.write("file[1]", "changed\n");
    repository.write("file1", "changed\n");
    let new: Vec<String> = (0..20).map(|index| format!("new {index:02}")).collect();
    for name in &new {
        repository.write(name, "new\n");
    }

    let mut selected: Vec<&str> = names.iter().chain(&new).map(String::as_str).collect();
    selected.push("file[1]");
    let exported = String::from_utf8(patch(&repository, working(&selected, true)).await.unwrap()).unwrap();
    let headers = |text: &str| text.lines().filter(|line| line.starts_with("diff --git ")).count();
    assert_eq!(headers(&exported), 1_221);
    assert!(exported.contains("b/file[1]\n") && !exported.contains("b/file1\n"));
    // New files in the order they were asked for.
    let position = |name: &str| exported.find(&format!("+++ b/{name}")).unwrap();
    assert!(new.windows(2).all(|pair| position(&pair[0]) < position(&pair[1])));

    // It is whole: it takes a clean copy to the same state.
    let changed = repository.git(&["status", "--porcelain"]).await;
    repository.git(&["stash", "--quiet", "--include-untracked"]).await;
    let file = repository.sibling("exported.patch");
    std::fs::write(&file, exported).unwrap();
    repository.git(&["apply", file.to_str().unwrap()]).await;
    repository.write("file1", "changed\n");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, changed);
}

#[tokio::test]
async fn refuses_patches_over_the_export_limit() {
    let limit = Scripted::new(|args: &[String]| match args[0].as_str() {
        "format-patch" => Err(GitError::OutputLimit(OutputStream::Stdout).into()),
        "show" => Ok(b"\n".to_vec()),
        _ => Ok(Vec::new()),
    });
    let input = |target| ReadPatchInput {
        repository_id: repository_id(),
        cwd: PathBuf::from("/repository"),
        target,
    };
    let error = read_patch(&limit, input(commit(&"a".repeat(40), None)))
        .await
        .unwrap_err();
    let too_large = "The patch is larger than 8 MiB, which is the most that can be copied or saved.";
    assert_eq!(error.as_expected().unwrap().message, too_large);

    // Each file fits, their sum does not. `--no-index` reports the difference with status 1.
    let sum = Scripted::new(|args: &[String]| {
        if args.iter().any(|argument| argument == "status") {
            return Ok(b"? one\0? two\0".to_vec());
        }
        Err(GitError::Command(Box::new(GitCommandError {
            args: args.to_vec(),
            exit_code: Some(1),
            signal: None,
            stdout: vec![b'x'; 5 * 1024 * 1024],
            stderr: String::new(),
        }))
        .into())
    });
    let single = read_patch(&sum, input(working(&["one"], true))).await.unwrap();
    assert_eq!(single.len(), 5 * 1024 * 1024);
    let error = read_patch(&sum, input(working(&["one", "two"], true)))
        .await
        .unwrap_err();
    let expected = error.as_expected().unwrap();
    assert_eq!(expected.code, ErrorCode::Unavailable);
    assert_eq!(expected.message, too_large);
}

#[test]
fn a_details_request_is_strict() {
    let request = serde_json::json!({ "id": repository_id(), "stashId": "a".repeat(40) });
    let parsed: RepositoryStashDetailsRequest = serde_json::from_value(request).unwrap();
    assert!(parsed.validate().is_ok());
    sample("repositoryStashDetailsRequestSchema", &parsed);
    let selector = RepositoryStashDetailsRequest {
        id: repository_id(),
        stash_id: "stash@{0}".to_owned(),
    };
    assert!(selector.validate().is_err());
    let extra = serde_json::json!({ "id": repository_id(), "stashId": "a".repeat(40), "args": [] });
    assert!(serde_json::from_value::<RepositoryStashDetailsRequest>(extra).is_err());
}

// Changes of the list

/// Runs another program's commands just before a chosen command.
struct Intervening<'a> {
    repository: &'a TempRepo,
    before: &'static str,
    commands: Mutex<Vec<Vec<String>>>,
}

impl<'a> Intervening<'a> {
    fn new(repository: &'a TempRepo, before: &'static str, commands: &[&[&str]]) -> Self {
        let owned = |args: &&[&str]| args.iter().map(|value| (*value).to_owned()).collect();
        Self {
            repository,
            before,
            commands: Mutex::new(commands.iter().map(owned).collect()),
        }
    }
}

#[async_trait]
impl GitRun for Intervening<'_> {
    fn executable(&self) -> String {
        self.repository.runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.join(" ").starts_with(self.before) {
            let commands = std::mem::take(&mut *self.commands.lock().unwrap());
            for command in commands {
                self.repository
                    .runner
                    .run(&command, RunOptions::new(&options.cwd))
                    .await?;
            }
        }
        self.repository.runner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.repository.runner.version().await
    }
}

/// Saves a stash per name, the last one on top, and returns their commits.
async fn stash_names(repository: &TempRepo, names: &[&str]) -> Vec<String> {
    let mut commits = Vec::new();
    for name in names {
        repository.write("a.txt", format!("{name}\n"));
        repository.git(&["stash", "push", "--quiet", "-m", name]).await;
        commits.push(repository.git(&["rev-parse", "refs/stash"]).await);
    }
    commits
}

/// The commits of the list with their messages, without the common prefix.
async fn listed(repository: &TempRepo) -> Vec<(String, String)> {
    read_stash_list(&*repository.runner, &repository.path)
        .await
        .unwrap()
        .into_iter()
        .map(|line| (line.commit_id, line.message.replace("On main: ", "")))
        .collect()
}

fn pairs(expected: &[(&String, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(commit, message)| ((*commit).clone(), (*message).to_owned()))
        .collect()
}

#[tokio::test]
async fn lists_a_thousand_stashes_and_finds_every_one() {
    let repository = TempRepo::with_commit().await;
    let commits = many_stashes(&repository, LISTED_STASHES).await;
    let listed = stashes(&repository).await;
    assert_eq!(listed.len(), LISTED_STASHES);
    assert_eq!(listed[LISTED_STASHES - 1].message, "stash 0");

    many_stashes(&repository, 5).await;
    let (listed, more) = read_stashes(&*repository.runner, &repository.path).await.unwrap();
    assert_eq!((listed.len(), more), (LISTED_STASHES, true));
    let oldest = &commits[0];
    assert!(listed.iter().all(|entry| entry.commit_id != *oldest));
    let found = read_stash(&*repository.runner, &repository.path, oldest).await.unwrap();
    let found = found.unwrap();
    assert_eq!(
        (found.message.as_str(), found.selector.as_str()),
        ("stash 0", "stash@{1004}")
    );
    assert_eq!(details(&repository, oldest).await.unwrap().entry, found);
    let dropped = drop_stash(&*repository.runner, &repository.path, oldest).await;
    assert_eq!(dropped.unwrap(), Some(StashDrop::Dropped));
    assert_eq!(
        read_stash_list(&*repository.runner, &repository.path)
            .await
            .unwrap()
            .len(),
        1_004
    );
}

#[tokio::test]
async fn a_stash_with_two_names_is_one_stash() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["first", "second", "third"]).await;
    repository
        .git(&["stash", "store", "-m", "On main: again", &commits[0]])
        .await;
    let shown: Vec<_> = stashes(&repository)
        .await
        .into_iter()
        .map(|entry| (entry.commit_id, entry.message, entry.selector))
        .collect();
    let entry = |commit: &String, message: &str, selector: &str| (commit.clone(), message.into(), selector.into());
    assert_eq!(
        shown,
        [
            entry(&commits[0], "again", "stash@{0}"),
            entry(&commits[2], "third", "stash@{1}"),
            entry(&commits[1], "second", "stash@{2}"),
        ]
    );
    // Deleting it leaves no older name behind.
    let dropped = drop_stash(&*repository.runner, &repository.path, &commits[0]).await;
    assert_eq!(dropped.unwrap(), Some(StashDrop::Dropped));
    assert_eq!(
        listed(&repository).await,
        pairs(&[(&commits[2], "third"), (&commits[1], "second")])
    );
}

#[tokio::test]
async fn deletes_the_chosen_stash_wherever_it_is_now() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["first", "second", "third"]).await;
    let dropped = drop_stash(&*repository.runner, &repository.path, &commits[1]).await;
    assert_eq!(dropped.unwrap(), Some(StashDrop::Dropped));
    assert_eq!(
        listed(&repository).await,
        pairs(&[(&commits[2], "third"), (&commits[0], "first")])
    );
    let gone = drop_stash(&*repository.runner, &repository.path, &commits[1]).await;
    assert_eq!(gone.unwrap(), None);
}

#[tokio::test]
async fn puts_back_a_stash_that_moved_to_the_chosen_position() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["first", "second", "third"]).await;
    // A renamed stash: its name is in the list only. It moves to where the first one was.
    repository.git(&["stash", "drop", "--quiet", "stash@{1}"]).await;
    repository
        .git(&["stash", "store", "-m", "On main: renamed", &commits[1]])
        .await;
    let other = repository
        .git(&[
            "commit-tree",
            "-p",
            "HEAD",
            "-p",
            "refs/stash^2",
            "-m",
            "On main: other",
            "HEAD^{tree}",
        ])
        .await;
    let store: &[&str] = &["stash", "store", "-m", "On main: other", &other];

    let runner = Intervening::new(&repository, "stash drop", &[store]);
    let dropped = drop_stash(&runner, &repository.path, &commits[0]).await.unwrap();
    assert_eq!(
        dropped,
        Some(StashDrop::AnotherPutBack {
            message: "On main: third".into()
        })
    );
    assert_eq!(
        listed(&repository).await,
        pairs(&[
            (&commits[2], "third"),
            (&other, "other"),
            (&commits[1], "renamed"),
            (&commits[0], "first")
        ])
    );

    // A stash that was not in the list when it was read gets the name of its commit.
    repository.git(&["stash", "drop", "--quiet", "stash@{1}"]).await;
    let runner = Intervening::new(&repository, "stash drop", &[store]);
    let dropped = drop_stash(&runner, &repository.path, &commits[2]).await.unwrap();
    assert_eq!(
        dropped,
        Some(StashDrop::AnotherPutBack {
            message: "On main: other".into()
        })
    );
    assert_eq!(
        listed(&repository).await,
        pairs(&[
            (&other, "other"),
            (&commits[2], "third"),
            (&commits[1], "renamed"),
            (&commits[0], "first")
        ])
    );

    let runner = Intervening::new(&repository, "stash drop", &[&["stash", "drop", "--quiet", "stash@{0}"]]);
    let dropped = drop_stash(&runner, &repository.path, &commits[1]).await.unwrap();
    assert_eq!(
        dropped,
        Some(StashDrop::AnotherPutBack {
            message: "On main: first".into()
        })
    );
    assert_eq!(listed(&repository).await.len(), 3);
}

async fn rename(runner: &dyn GitRun, repository: &TempRepo, commit_id: &str, name: &str) -> StashRename {
    let renamed = rename_stash(runner, &repository.path, commit_id, &format!("On main: {name}")).await;
    // Nothing is left behind, however it ended.
    let guards = repository.git(&["for-each-ref", "refs/git-workbench"]).await;
    assert_eq!(guards, "");
    renamed.unwrap()
}

#[tokio::test]
async fn renames_a_stash_at_the_top_in_the_middle_and_at_the_bottom() {
    let repository = fixture().await;
    let runner = &*repository.runner;
    let commits = stash_names(&repository, &["first", "second", "third"]).await;
    let (first, second, third) = (&commits[0], &commits[1], &commits[2]);
    for (commit, name, expected) in [
        (third, "top", [(third, "top"), (second, "second"), (first, "first")]),
        (third, "top", [(third, "top"), (second, "second"), (first, "first")]),
        (second, "middle", [(second, "middle"), (third, "top"), (first, "first")]),
        // The next one keeps its name but still moves up.
        (first, "first", [(first, "first"), (second, "middle"), (third, "top")]),
        (first, "third", [(first, "third"), (second, "middle"), (third, "top")]),
    ] {
        assert_eq!(rename(runner, &repository, commit, name).await, StashRename::Renamed);
        assert_eq!(listed(&repository).await, pairs(&expected), "{name}");
    }
    repository.git(&["stash", "clear"]).await;
    assert_eq!(rename(runner, &repository, first, "gone").await, StashRename::NotFound);
}

#[tokio::test]
async fn renames_in_a_list_longer_than_the_one_shown() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["oldest", "a", "b"]).await;
    // Two commits in turn: Git does not store one that is at the top already.
    for index in 0..150 {
        repository
            .git(&["stash", "store", "-m", "filler", &commits[1 + index % 2]])
            .await;
    }
    let renamed = rename(&*repository.runner, &repository, &commits[0], "renamed").await;
    assert_eq!(renamed, StashRename::Renamed);
    let list = listed(&repository).await;
    assert_eq!(list.len(), 153);
    assert_eq!(list[0], (commits[0].clone(), "renamed".to_owned()));
    assert_eq!(list.iter().filter(|(commit, _)| *commit == commits[0]).count(), 1);
}

#[tokio::test]
async fn a_rename_survives_a_list_that_changes_at_the_same_time() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["first", "second"]).await;
    let (first, second) = (&commits[0], &commits[1]);
    let other = repository
        .git(&[
            "commit-tree",
            "-p",
            "HEAD",
            "-p",
            "refs/stash^2",
            "-m",
            "On main: other",
            "HEAD^{tree}",
        ])
        .await;
    let store: &[&str] = &["stash", "store", "-m", "On main: other", &other];

    // The other stash arrives before the old entry is deleted: the position now is another one's.
    let runner = Intervening::new(&repository, "stash drop", &[store]);
    assert_eq!(
        rename(&runner, &repository, first, "renamed").await,
        StashRename::OldNameKept {
            put_back: Some("On main: second".into())
        }
    );
    assert_eq!(
        listed(&repository).await,
        pairs(&[
            (second, "second"),
            (&other, "other"),
            (first, "renamed"),
            (first, "first")
        ])
    );

    // The same for the stash at the top. Nothing is renamed, nothing is lost.
    repository.git(&["stash", "drop", "--quiet", "stash@{1}"]).await;
    let runner = Intervening::new(&repository, "stash drop", &[store]);
    assert_eq!(
        rename(&runner, &repository, second, "renamed").await,
        StashRename::NotRenamed {
            put_back: Some("On main: other".into())
        }
    );
    assert_eq!(
        listed(&repository).await[..2],
        pairs(&[(&other, "other"), (second, "second")])
    );

    // Two stashes arrive, so the position is that of the new entry. It has the same commit.
    let restart = async || {
        repository.git(&["stash", "clear"]).await;
        for (name, commit) in [("On main: first", first), ("On main: second", second)] {
            repository.git(&["stash", "store", "-m", name, commit]).await;
        }
    };
    restart().await;
    let runner = Intervening::new(
        &repository,
        "stash drop",
        &[store, &["stash", "store", "-m", "On main: second", second]],
    );
    assert_eq!(
        rename(&runner, &repository, first, "renamed").await,
        StashRename::NotRenamed { put_back: None }
    );
    assert_eq!(
        listed(&repository).await,
        pairs(&[
            (second, "second"),
            (&other, "other"),
            (second, "second"),
            (first, "first")
        ])
    );

    // The stash gets to the top just before it is stored under its new name.
    restart().await;
    let drop: &[&str] = &["stash", "drop", "--quiet", "stash@{0}"];
    let runner = Intervening::new(&repository, "stash store", &[drop]);
    assert_eq!(
        rename(&runner, &repository, first, "renamed").await,
        StashRename::Renamed
    );
    assert_eq!(listed(&repository).await, pairs(&[(first, "renamed")]));
}

#[tokio::test]
async fn a_failed_rename_of_the_newest_stash_keeps_it_in_the_list() {
    let repository = fixture().await;
    let commits = stash_names(&repository, &["first", "second"]).await;
    // Git refuses the new name once; the old one is stored again.
    let runner = Failing {
        repository: &repository,
        command: "stash store --message On main: renamed",
    };
    let error = rename_stash(&runner, &repository.path, &commits[1], "On main: renamed")
        .await
        .unwrap_err();
    assert!(error.is_git_command());
    assert_eq!(
        listed(&repository).await,
        pairs(&[(&commits[1], "second"), (&commits[0], "first")])
    );

    // Nothing can be stored at all: the contents stay reachable, and the message says how.
    let runner = Failing {
        repository: &repository,
        command: "stash store",
    };
    let error = rename_stash(&runner, &repository.path, &commits[1], "On main: renamed")
        .await
        .unwrap_err();
    assert_eq!(
        error.as_expected().unwrap().message,
        format!(
            "The stash left the list while it was renamed. Its contents are kept: restore it with git stash store {}",
            commits[1]
        )
    );
    let kept = repository
        .git(&["for-each-ref", "--format=%(objectname)", "refs/git-workbench"])
        .await;
    assert_eq!(kept, commits[1]);
}

/// Refuses the commands that begin with `command`.
struct Failing<'a> {
    repository: &'a TempRepo,
    command: &'static str,
}

#[async_trait]
impl GitRun for Failing<'_> {
    fn executable(&self) -> String {
        self.repository.runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.join(" ").starts_with(self.command) {
            return Err(GitError::Command(Box::new(GitCommandError {
                args: args.to_vec(),
                exit_code: Some(1),
                signal: None,
                stdout: Vec::new(),
                stderr: "refused".into(),
            }))
            .into());
        }
        self.repository.runner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.repository.runner.version().await
    }
}
