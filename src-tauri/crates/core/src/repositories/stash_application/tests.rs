use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::repositories::merge_rebase::fixtures::InterferingRunner;
use crate::testing::{temporary_directory, TempRepo};

const UNREADABLE: &str = "The saved stash-application state could not be read. Its Git stash has been retained.";

/// Records every Git command, and can fail one command after Git has run it.
struct Observed {
    inner: Arc<GitRunner>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
    /// Fails the next `checkout --no-recurse-submodules` after it has completed.
    interrupt_checkout: AtomicBool,
}

impl Observed {
    fn new(repository: &TempRepo) -> Self {
        Self {
            inner: repository.runner.clone(),
            calls: Mutex::new(Vec::new()),
            interrupt_checkout: AtomicBool::new(false),
        }
    }

    fn commands(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(args, _)| args.join(" "))
            .collect()
    }

    fn options(&self) -> Vec<RunOptions> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, options)| options.clone())
            .collect()
    }
}

#[async_trait]
impl GitRun for Observed {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        let result = self.inner.run(args, options).await?;
        if args.first().map(String::as_str) == Some("checkout")
            && args.get(1).map(String::as_str) == Some("--no-recurse-submodules")
            && self.interrupt_checkout.swap(false, Ordering::SeqCst)
        {
            return Err(Error::internal(
                "Simulated interruption after returning to the original branch.",
            ));
        }
        Ok(result)
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn code(error: &Error) -> Option<ErrorCode> {
    error.as_expected().map(|expected| expected.code)
}

fn message(error: &Error) -> String {
    error
        .as_expected()
        .map(|expected| expected.message.clone())
        .unwrap_or_else(|| format!("unexpected: {error:?}"))
}

fn journal_path(repository: &TempRepo) -> std::path::PathBuf {
    repository.git_dir().join(STASH_APPLICATION_FILE)
}

fn stored(repository: &TempRepo) -> Value {
    serde_json::from_str(&std::fs::read_to_string(journal_path(repository)).unwrap()).unwrap()
}

async fn journal(repository: &TempRepo) -> StashApplication {
    read_stash_application(&repository.git_dir())
        .await
        .unwrap()
        .expect("a recorded application")
}

async fn begin(repository: &TempRepo, source: &str, origin: Option<StashCheckoutOrigin>) -> Result<()> {
    begin_stash_application(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        source,
        origin,
    )
    .await
}

async fn abort(repository: &TempRepo) -> Result<()> {
    abort_stash_application(&*repository.runner, &repository.path, &repository.git_dir(), false).await
}

async fn return_to_origin(repository: &TempRepo) -> Result<()> {
    return_from_stash_checkout(&*repository.runner, &repository.path, &repository.git_dir()).await
}

/// Every command runs within `timeout_ms` and 4 MiB of output, except the listings of files and the
/// search for ignored files in the way.
#[track_caller]
fn assert_limits(observed: &Observed, timeout_ms: u64) {
    for (command, options) in observed.commands().iter().zip(observed.options()) {
        let (timeout_ms, limit) = match command.as_str() {
            command if command.starts_with("diff-tree -r -z --raw") || command.starts_with("ls-files --others") => {
                (120_000, 256)
            }
            "ls-files -v -z" => (120_000, 64),
            command
                if ["ls-files ", "ls-tree ", "diff-tree ", "show -s "]
                    .iter()
                    .any(|name| command.starts_with(name)) =>
            {
                (timeout_ms, 64)
            }
            _ => (timeout_ms, 4),
        };
        assert_eq!(options.timeout_ms, Some(timeout_ms), "{command}");
        assert_eq!(options.max_output_bytes, Some(limit * 1024 * 1024), "{command}");
    }
}

/// The command that lists what one part of a stash writes: its working files, or with `^2` its index.
/// A name that Git quotes. Windows has no file with a quotation mark in its name.
const ODD_NAME: &str = if cfg!(windows) {
    "new dir/ünï 'q'.txt"
} else {
    "new dir/ünï \"q\".txt"
};

/// The search for ignored files at the places of `paths`, on systems whose names have no case too.
fn ignored_at(paths: &[&str]) -> String {
    let magic = if cfg!(any(windows, target_os = "macos")) {
        "top,literal,icase"
    } else {
        "top,literal"
    };
    let places: String = paths.iter().map(|path| format!(" :({magic}){path}")).collect();
    format!("ls-files --others --ignored --exclude-standard -z --{places}")
}

fn incoming(source: &str, part: &str) -> String {
    format!("diff-tree -r -z --raw --no-renames --diff-filter=AMT {source}^1 {source}{part} --")
}

/// Saves every local change, untracked files included, and returns the stash commit.
async fn stash_everything(repository: &TempRepo) -> String {
    repository
        .git(&["stash", "push", "--quiet", "--include-untracked"])
        .await;
    repository.git(&["rev-parse", "--verify", "refs/stash"]).await
}

/// `base.txt` and `staged.txt` are committed. The stash holds an unstaged edit, an edit that was
/// staged and then undone in the working file, a staged addition and an untracked file.
async fn mixed_stash() -> (TempRepo, String, String) {
    let repository = TempRepo::init().await;
    repository.write("base.txt", "base\n");
    repository.write("staged.txt", "base\n");
    repository.write("untouched.txt", "untouched\n");
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    let head = repository.head().await;
    repository.write("base.txt", "changed\n");
    repository.write("staged.txt", "staged\n");
    repository.git(&["add", "--", "staged.txt"]).await;
    repository.write("staged.txt", "base\n");
    repository.write("added.txt", "added\n");
    repository.git(&["add", "--", "added.txt"]).await;
    repository.write(ODD_NAME, "new\n");
    let source = stash_everything(&repository).await;
    (repository, head, source)
}

/// The state the application leaves after a checkout whose saved changes conflict with the new
/// branch: `topic` is checked out, the stash of `main`'s local changes was applied and stopped on
/// a conflict in `base.txt`. Returns the repository, the stash commit, `main` and `topic`.
async fn conflicted_checkout() -> (TempRepo, String, String, String) {
    let repository = TempRepo::init().await;
    let main = repository.commit_file("base.txt", "base\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    let topic = repository.commit_file("base.txt", "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("base.txt", "staged\n");
    repository.git(&["add", "--", "base.txt"]).await;
    repository.write("base.txt", "staged\nunstaged\n");
    repository.write("new.txt", "untracked\n");
    let source = stash_everything(&repository).await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    begin(
        &repository,
        &source,
        Some(StashCheckoutOrigin {
            branch: "main".into(),
            commit: main.clone(),
        }),
    )
    .await
    .unwrap();
    let applied = repository.try_git(&["stash", "apply", "--index", &source]).await;
    assert!(applied.is_err(), "the saved changes conflict with the new branch");
    if repository.git(&["ls-files", "--unmerged"]).await.is_empty() {
        // Git refuses the saved index before it merges anything; the application then retries
        // without restoring the index.
        assert!(repository.try_git(&["stash", "apply", &source]).await.is_err());
    }
    assert_ne!(repository.git(&["ls-files", "--unmerged"]).await, "");
    (repository, source, main, topic)
}

#[tokio::test]
async fn records_the_rollback_scope_before_the_stash_is_applied() {
    let (repository, head, source) = mixed_stash().await;
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
    let observed = Observed::new(&repository);
    begin_stash_application(&observed, &repository.path, &repository.git_dir(), &source, None)
        .await
        .unwrap();

    // The same document the original backend wrote for this stash.
    assert_eq!(
        std::fs::read_to_string(journal_path(&repository)).unwrap(),
        format!(
            r#"{{"version":1,"head":"{head}","source":"{source}","paths":["base.txt","staged.txt"],"createdPaths":["added.txt",{odd}]}}"#,
            odd = json!(ODD_NAME)
        )
    );
    assert_eq!(
        journal(&repository).await,
        StashApplication {
            head: head.clone(),
            source: source.clone(),
            paths: vec!["base.txt".into(), "staged.txt".into()],
            created_paths: vec!["added.txt".into(), ODD_NAME.into()],
            checkout_from: None,
            checkout_branch: None,
            returning: false,
        }
    );
    let third = repository.git(&["rev-parse", &format!("{source}^3")]).await;
    assert_eq!(
        observed.commands(),
        [
            "rev-parse --verify HEAD".to_owned(),
            "ls-files -v -z".to_owned(),
            incoming(&source, ""),
            incoming(&source, "^2"),
            ignored_at(&["base.txt", "staged.txt"]),
            format!("show -s --format=%P {source}"),
            format!("diff-tree --no-commit-id --name-only --no-renames -r -z {source}^1 {source} --"),
            format!("diff-tree --no-commit-id --name-only --no-renames -r -z {source}^1 {source}^2 --"),
            format!("ls-tree -r --name-only -z {third}"),
            format!("ls-tree -r --name-only -z {head}"),
            "ls-files -z".to_owned(),
        ]
    );
    assert_limits(&observed, 15_000);
    for options in observed.options() {
        assert_eq!(options.cwd, repository.path);
        assert!(options.cancel.is_none());
    }
    // Recording changes nothing Git can see.
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
}

#[cfg(unix)]
#[tokio::test]
async fn keeps_the_record_private_and_leaves_no_unfinished_copy() {
    use std::os::unix::fs::PermissionsExt;

    let (repository, _, source) = mixed_stash().await;
    let before: Vec<_> = std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    begin(&repository, &source, None).await.unwrap();
    let mode = std::fs::metadata(journal_path(&repository))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let added: Vec<_> = std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| !before.contains(name))
        .collect();
    assert_eq!(added, [std::ffi::OsString::from(STASH_APPLICATION_FILE)]);
}

#[tokio::test]
async fn a_record_that_cannot_be_kept_leaves_no_unfinished_copy() {
    let (repository, _, source) = mixed_stash().await;
    let journal = journal_path(&repository);
    let blocked = journal.clone();
    // A folder takes the place of the record after Git was asked for the last time.
    let runner = InterferingRunner::after(repository.runner.clone(), move |args| {
        if args[0] == "ls-files" && args.len() == 2 {
            std::fs::create_dir(&blocked).unwrap();
        }
    });
    begin_stash_application(&runner, &repository.path, &repository.git_dir(), &source, None)
        .await
        .unwrap_err();
    let left: Vec<_> = std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains(STASH_APPLICATION_FILE))
        .collect();
    assert_eq!(left, [journal]);
}

/// Imports commits, trees or files without touching the working tree.
async fn import(repository: &TempRepo, stream: String) {
    // A busy computer needs its time for tens of thousands of files.
    let options = RunOptions::new(&repository.path).stdin(stream).timeout_ms(300_000);
    let args = git_args!["fast-import", "--quiet", "--force"];
    repository.runner.run(&args, options).await.unwrap();
}

#[tokio::test]
async fn a_repository_with_many_long_file_names_takes_a_stash() {
    let repository = TempRepo::with_commit().await;
    // Not longer: Git for Windows opens no path beyond 260 characters.
    let name = "n".repeat(165);
    let files: String = (0..30_000)
        .map(|index| format!("M 100644 inline {name}{index}\ndata 0\n"))
        .collect();
    let base = repository.head().await;
    import(
        &repository,
        format!("commit refs/heads/main\ncommitter T <t@example.test> 1 +0000\ndata 0\nfrom {base}\n{files}\n"),
    )
    .await;
    repository.git(&["read-tree", "HEAD"]).await;
    repository
        .git(&["sparse-checkout", "set", "--no-cone", "/file.txt"])
        .await;
    repository.write("file.txt", "stashed\n");
    let source = stash_everything(&repository).await;
    begin(&repository, &source, None).await.unwrap();
    assert_eq!(journal(&repository).await.paths, ["file.txt"]);
}

#[tokio::test]
async fn says_that_a_stash_has_too_many_files() {
    let repository = TempRepo::with_commit().await;
    let base = repository.head().await;
    let files: String = (0..PATH_LIMIT + 1)
        .map(|index| format!("M 100644 inline new{index}\ndata 0\n"))
        .collect();
    let who = "committer T <t@example.test> 1 +0000\ndata 0";
    import(
        &repository,
        format!(
            "commit refs/heads/made\nmark :1\n{who}\nfrom {base}\n\ncommit refs/heads/made\n{who}\nfrom \
             {base}\nmerge :1\n{files}\n"
        ),
    )
    .await;
    let source = repository.git(&["rev-parse", "refs/heads/made"]).await;
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert!(message(&error).contains("more files than can be put back"), "{error}");
    assert!(!journal_path(&repository).exists());
}

#[tokio::test]
async fn a_file_that_already_exists_is_never_in_rollback_scope() {
    let (repository, _, source) = mixed_stash().await;
    // Somebody recreated one of the stash's new files before the application.
    repository.write("added.txt", "mine\n");
    begin(&repository, &source, None).await.unwrap();
    let recorded = journal(&repository).await;
    assert_eq!(recorded.paths, ["base.txt", "staged.txt"]);
    assert_eq!(recorded.created_paths, [ODD_NAME]);

    // Git refuses to overwrite the file, and an abort leaves it alone.
    assert!(repository
        .try_git(&["stash", "apply", "--index", &source])
        .await
        .is_err());
    abort(&repository).await.unwrap();
    assert_eq!(repository.read("added.txt"), "mine\n");
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
}

#[tokio::test]
async fn refuses_a_second_application_while_one_is_recorded() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    let before = std::fs::read_to_string(journal_path(&repository)).unwrap();
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(message(&error), "Finish or abort the previous stash application first.");
    assert_eq!(std::fs::read_to_string(journal_path(&repository)).unwrap(), before);

    // An unreadable record blocks a new application as well, and is not replaced.
    std::fs::write(journal_path(&repository), "{").unwrap();
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(message(&error), UNREADABLE);
    assert_eq!(std::fs::read_to_string(journal_path(&repository)).unwrap(), "{");

    finish_stash_application(&repository.git_dir()).await.unwrap();
    begin(&repository, &source, None).await.unwrap();
}

#[tokio::test]
async fn records_nothing_when_the_stash_cannot_be_described() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    // Not a commit at all.
    let error = begin(&repository, &"f".repeat(40), None).await.unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    // A commit without a second parent is not a stash.
    let error = begin(&repository, &head, None).await.unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    assert!(!journal_path(&repository).exists());

    // An unborn branch has no HEAD to return to.
    let unborn = TempRepo::init().await;
    let error = begin(&unborn, &head, None).await.unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    assert!(!journal_path(&unborn).exists());
}

/// A commit shaped like a stash whose working-tree side adds `directory/file`. Git's own commands
/// refuse to stage such names, so the tree is written directly.
async fn forged_stash(repository: &TempRepo, directory: &str, file: &str) -> String {
    let run = |args: Vec<String>, stdin: Vec<u8>| {
        let runner = repository.runner.clone();
        let cwd = repository.path.clone();
        async move {
            runner
                .run(&args, RunOptions::new(cwd).stdin(stdin))
                .await
                .unwrap()
                .text()
                .trim()
                .to_owned()
        }
    };
    let blob = run(
        git_args!["hash-object", "-w", "--stdin"],
        b"[core]\n\tfsmonitor = /bin/false\n".to_vec(),
    )
    .await;
    let inner = run(
        git_args!["mktree", "-z"],
        format!("100644 blob {blob}\t{file}\0").into_bytes(),
    )
    .await;
    let head = repository.head().await;
    let base_tree = repository.git(&["ls-tree", "-z", &head]).await;
    let mut entries = base_tree.into_bytes();
    if !entries.is_empty() && entries.last() != Some(&0) {
        entries.push(0);
    }
    entries.extend(format!("040000 tree {inner}\t{directory}\0").into_bytes());
    let tree = run(git_args!["mktree", "-z"], entries).await;
    // The second parent of a stash is the commit of its index.
    let index = run(
        git_args![
            "commit-tree",
            format!("{head}^{{tree}}"),
            "-p",
            head.as_str(),
            "-m",
            "index"
        ],
        Vec::new(),
    )
    .await;
    run(
        git_args![
            "commit-tree",
            tree,
            "-p",
            head.as_str(),
            "-p",
            index.as_str(),
            "-m",
            "forged"
        ],
        Vec::new(),
    )
    .await
}

#[tokio::test]
async fn refuses_a_stash_that_reaches_into_a_git_directory() {
    let repository = TempRepo::with_commit().await;
    for directory in [".git", ".GIT", ".Git"] {
        let source = forged_stash(&repository, directory, "config").await;
        let error = begin(&repository, &source, None).await.unwrap_err();
        assert_eq!(code(&error), Some(ErrorCode::InvalidRequest), "{directory}");
        assert_eq!(message(&error), "The stash contains an unsafe path.");
        assert!(!journal_path(&repository).exists());
    }
    // A nested component is refused too.
    let source = forged_stash(&repository, "vendor", ".git").await;
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(message(&error), "The stash contains an unsafe path.");

    // A path that is not normalized is not an expected failure: Git never produces one.
    let source = forged_stash(&repository, "..", "escape.txt").await;
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert!(!error.is_expected(), "{error:?}");
    assert!(!journal_path(&repository).exists());
    assert!(!repository.sibling("escape.txt").exists());

    // A name that merely resembles the directory is an ordinary path.
    let source = forged_stash(&repository, ".github", ".gitignore").await;
    begin(&repository, &source, None).await.unwrap();
    assert_eq!(journal(&repository).await.created_paths, [".github/.gitignore"]);
}

#[tokio::test]
async fn does_not_start_over_a_staged_file_that_is_missing_on_disk() {
    let (repository, _, source) = mixed_stash().await;
    repository.write("added.txt", "only in the index\n");
    repository.git(&["add", "added.txt"]).await;
    std::fs::remove_file(repository.path.join("added.txt")).unwrap();
    let staged = repository.git(&["ls-files", "--stage"]).await;
    let error = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(
        message(&error),
        "'added.txt' is staged, but not in the working folder. Restore or unstage it before applying the saved changes, which are retained."
    );
    // Without a record there is nothing to abort, so the entry stays.
    abort(&repository).await.unwrap();
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, staged);

    repository.git(&["restore", "added.txt"]).await;
    repository.git(&["rm", "--quiet", "--force", "added.txt"]).await;
    begin(&repository, &source, None).await.unwrap();
}

/// Git replaces an ignored file without a word when the stash holds an added file of that name.
#[tokio::test]
async fn does_not_start_over_an_ignored_file() {
    let (repository, _, source) = mixed_stash().await;
    repository.ignore("added.txt");
    repository.write("added.txt", "mine\n");
    let refused = begin(&repository, &source, None).await.unwrap_err();
    assert_eq!(
        message(&refused),
        "Git ignores 'added.txt' here, and applying the stash would overwrite it, so it was not started. Move or \
         rename it first, then try again. The saved changes are retained."
    );
    assert!(!journal_path(&repository).exists());
    assert_eq!(repository.read("added.txt"), "mine\n");
}

#[tokio::test]
async fn finishing_forgets_the_application_and_keeps_its_result() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    finish_stash_application(&repository.git_dir()).await.unwrap();
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
    assert_eq!(repository.read("base.txt"), "changed\n");
    assert_eq!(repository.git(&["show", ":staged.txt"]).await, "staged");
    assert_eq!(repository.read(ODD_NAME), "new\n");
    // Finishing twice, or aborting afterwards, changes nothing.
    finish_stash_application(&repository.git_dir()).await.unwrap();
    abort(&repository).await.unwrap();
    assert_eq!(repository.read("base.txt"), "changed\n");
}

#[tokio::test]
async fn aborting_restores_exactly_the_recorded_paths() {
    let (repository, head, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    // Work outside the stash's scope, made after the application began.
    repository.write("unrelated.txt", "keep\n");
    repository.write("untouched.txt", "edited\n");
    repository.write("new dir/other.txt", "keep too\n");

    let observed = Observed::new(&repository);
    abort_stash_application(&observed, &repository.path, &repository.git_dir(), false)
        .await
        .unwrap();
    assert_eq!(
        observed.commands(),
        [
            "rev-parse --verify HEAD".to_owned(),
            "ls-files -v -z".to_owned(),
            format!(
                "--literal-pathspecs restore --source={head} --staged --worktree --pathspec-from-file=- \
                 --pathspec-file-nul"
            ),
            "update-index --force-remove -z --stdin".to_owned(),
        ]
    );
    assert_limits(&observed, 120_000);

    assert_eq!(repository.read("base.txt"), "base\n");
    assert_eq!(repository.read("staged.txt"), "base\n");
    assert_eq!(repository.git(&["show", ":staged.txt"]).await, "base");
    assert!(!repository.path.join("added.txt").exists());
    assert!(!repository.path.join(ODD_NAME).exists());
    assert_eq!(repository.read("unrelated.txt"), "keep\n");
    assert_eq!(repository.read("untouched.txt"), "edited\n");
    assert_eq!(repository.read("new dir/other.txt"), "keep too\n");
    assert_eq!(
        repository
            .git(&["status", "--porcelain", "--untracked-files=all"])
            .await,
        " M untouched.txt\n?? \"new dir/other.txt\"\n?? unrelated.txt"
    );
    assert_eq!(repository.head().await, head);
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
    // The stash still applies after the rollback.
    repository.git(&["checkout", "--quiet", "--", "untouched.txt"]).await;
    repository.git(&["stash", "apply", "--index", &source]).await;
    assert_eq!(repository.read("base.txt"), "changed\n");
}

#[tokio::test]
async fn aborting_treats_recorded_paths_literally() {
    // Windows has no file with the second name.
    let names = &["[ab].txt", ":(top)odd"][..if cfg!(windows) { 1 } else { 2 }];
    let repository = TempRepo::init().await;
    for name in names {
        repository.write(name, "base\n");
    }
    repository.write("a.txt", "a\n");
    let add = [&["--literal-pathspecs", "add", "--", "a.txt"], names].concat();
    repository.git(&add).await;
    repository.git(&["commit", "--quiet", "-m", "base"]).await;
    for name in names {
        repository.write(name, "changed\n");
    }
    let source = stash_everything(&repository).await;
    begin(&repository, &source, None).await.unwrap();
    let mut recorded = journal(&repository).await.paths;
    recorded.sort_by_key(|path| path.starts_with(':'));
    assert_eq!(recorded, names);
    repository.git(&["stash", "apply", "--index", &source]).await;
    // `a.txt` is not part of the stash although the recorded name `[ab].txt` would match it.
    repository.write("a.txt", "mine\n");
    abort(&repository).await.unwrap();
    for name in names {
        assert_eq!(repository.read(name), "base\n", "{name}");
    }
    assert_eq!(repository.read("a.txt"), "mine\n");
}

#[tokio::test]
async fn aborting_without_a_record_does_nothing() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "local\n");
    let observed = Observed::new(&repository);
    abort_stash_application(&observed, &repository.path, &repository.git_dir(), false)
        .await
        .unwrap();
    assert!(observed.commands().is_empty());
    assert_eq!(repository.read("file.txt"), "local\n");
}

#[tokio::test]
async fn refuses_to_abort_after_head_moved() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    repository.git(&["commit", "--quiet", "-m", "moved"]).await;
    let before = repository.git(&["status", "--porcelain=v2"]).await;
    let error = abort(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::StaleSnapshot));
    assert_eq!(
        message(&error),
        "HEAD moved since the stash was applied. Resolve the remaining files and finish the application."
    );
    assert_eq!(repository.git(&["status", "--porcelain=v2"]).await, before);
    assert_eq!(repository.read("base.txt"), "changed\n");
    assert!(journal_path(&repository).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_to_abort_through_a_replaced_directory() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    let outside = temporary_directory("git-workbench-outside-");
    std::fs::write(outside.path().join("ünï \"q\".txt"), "outside\n").unwrap();
    std::fs::remove_dir_all(repository.path.join("new dir")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repository.path.join("new dir")).unwrap();

    let observed = Observed::new(&repository);
    let error = abort_stash_application(&observed, &repository.path, &repository.git_dir(), false)
        .await
        .unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(
        message(&error),
        "A stash path now traverses a symlink. Resolve that path before aborting."
    );
    // Nothing was restored or removed, inside or outside the repository.
    assert_eq!(observed.commands(), ["rev-parse --verify HEAD"]);
    assert_eq!(
        std::fs::read_to_string(outside.path().join("ünï \"q\".txt")).unwrap(),
        "outside\n"
    );
    assert_eq!(repository.read("base.txt"), "changed\n");
    assert!(repository.path.join("added.txt").exists());
    assert!(journal_path(&repository).exists());

    // A file in place of the directory is refused the same way.
    std::fs::remove_file(repository.path.join("new dir")).unwrap();
    repository.write("new dir", "now a file\n");
    let error = abort(&repository).await.unwrap_err();
    assert_eq!(
        message(&error),
        "A stash path now traverses a symlink. Resolve that path before aborting."
    );
    assert_eq!(repository.read("new dir"), "now a file\n");

    // Once the path is resolved the abort goes through.
    std::fs::remove_file(repository.path.join("new dir")).unwrap();
    abort(&repository).await.unwrap();
    assert_eq!(repository.read("base.txt"), "base\n");
    assert!(!repository.path.join("added.txt").exists());
}

#[tokio::test]
async fn refuses_to_abort_over_a_directory_that_took_a_recorded_path() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    std::fs::remove_file(repository.path.join("added.txt")).unwrap();
    repository.write("added.txt/inner.txt", "user data\n");

    let error = abort(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(
        message(&error),
        "A directory now occupies an affected stash path. Move its contents before aborting."
    );
    assert_eq!(repository.read("added.txt/inner.txt"), "user data\n");
    assert_eq!(repository.read("base.txt"), "changed\n");
    assert!(journal_path(&repository).exists());
}

#[tokio::test]
async fn a_created_file_that_is_already_gone_does_not_stop_the_abort() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    std::fs::remove_file(repository.path.join("added.txt")).unwrap();
    std::fs::remove_dir_all(repository.path.join("new dir")).unwrap();
    abort(&repository).await.unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn retaining_the_record_leaves_it_for_the_next_step() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    repository.git(&["stash", "apply", "--index", &source]).await;
    let recorded = journal(&repository).await;
    abort_stash_application(&*repository.runner, &repository.path, &repository.git_dir(), true)
        .await
        .unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(journal(&repository).await, recorded);
}

#[tokio::test]
async fn records_the_branch_a_checkout_arrived_on() {
    let (repository, head, source) = mixed_stash().await;
    let origin = StashCheckoutOrigin {
        branch: "main".into(),
        commit: head.clone(),
    };
    repository.git(&["checkout", "--quiet", "-b", "other"]).await;
    let observed = Observed::new(&repository);
    begin_stash_application(
        &observed,
        &repository.path,
        &repository.git_dir(),
        &source,
        Some(origin.clone()),
    )
    .await
    .unwrap();
    assert_eq!(observed.commands().last().unwrap(), "symbolic-ref --quiet HEAD");
    assert_eq!(
        std::fs::read_to_string(journal_path(&repository)).unwrap(),
        format!(
            concat!(
                r#"{{"version":1,"head":"{head}","source":"{source}","paths":["base.txt","staged.txt"],"#,
                r#""createdPaths":["added.txt",{odd}],"#,
                r#""checkoutFrom":{{"branch":"main","commit":"{head}"}},"checkoutBranch":"refs/heads/other"}}"#
            ),
            head = head,
            source = source,
            odd = json!(ODD_NAME)
        )
    );
    let recorded = journal(&repository).await;
    assert_eq!(recorded.checkout_from, Some(origin.clone()));
    assert_eq!(recorded.checkout_branch, Some(Some("refs/heads/other".into())));
    finish_stash_application(&repository.git_dir()).await.unwrap();

    // A detached HEAD is recorded as "no branch", which is different from "no checkout".
    repository.git(&["checkout", "--quiet", "--detach"]).await;
    begin(&repository, &source, Some(origin.clone())).await.unwrap();
    assert_eq!(stored(&repository)["checkoutBranch"], Value::Null);
    assert_eq!(
        stored(&repository)["checkoutFrom"],
        json!({ "branch": "main", "commit": head })
    );
    assert_eq!(journal(&repository).await.checkout_branch, Some(None));
    // Aborting on the same detached HEAD is allowed.
    repository.git(&["stash", "apply", "--index", &source]).await;
    abort(&repository).await.unwrap();
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    // A branch name that could be read as an option is not recorded.
    let error = begin(
        &repository,
        &source,
        Some(StashCheckoutOrigin {
            branch: "--force".into(),
            commit: head,
        }),
    )
    .await
    .unwrap_err();
    assert!(!error.is_expected(), "{error:?}");
    assert!(!journal_path(&repository).exists());
}

#[tokio::test]
async fn staying_on_the_new_branch_discards_only_the_conflicted_application() {
    let (repository, source, _, topic) = conflicted_checkout().await;
    repository.write("unrelated.txt", "keep\n");
    abort(&repository).await.unwrap();
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert_eq!(repository.read("unrelated.txt"), "keep\n");
    assert_eq!(repository.git(&["ls-files", "--unmerged"]).await, "");
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(repository.head().await, topic);
    assert_eq!(repository.git(&["diff", "HEAD"]).await, "");
    assert!(!repository.path.join("new.txt").exists());
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
}

#[tokio::test]
async fn returning_restores_the_original_branch_with_its_index_and_untracked_files() {
    let (repository, source, main, _) = conflicted_checkout().await;
    repository.write("unrelated.txt", "keep\n");
    let observed = Observed::new(&repository);
    return_from_stash_checkout(&observed, &repository.path, &repository.git_dir())
        .await
        .unwrap();

    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert_eq!(repository.read("unrelated.txt"), "keep\n");
    assert_eq!(repository.git(&["ls-files", "--unmerged"]).await, "");
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "main");
    assert_eq!(repository.head().await, main);
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "staged");
    assert_eq!(repository.read("base.txt"), "staged\nunstaged\n");
    assert_eq!(repository.read("new.txt"), "untracked\n");
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);

    let topic = repository.git(&["rev-parse", "topic"]).await;
    assert_eq!(
        observed.commands(),
        [
            "symbolic-ref --quiet HEAD".to_owned(),
            "for-each-ref --format=%(refname)%00%(objectname)%00%(worktreepath) refs/heads/main".to_owned(),
            // The rollback on the new branch.
            "rev-parse --verify HEAD".to_owned(),
            "symbolic-ref --quiet HEAD".to_owned(),
            "ls-files -v -z".to_owned(),
            format!(
                "--literal-pathspecs restore --source={topic} --staged --worktree --pathspec-from-file=- \
                 --pathspec-file-nul"
            ),
            "update-index --force-remove -z --stdin".to_owned(),
            "checkout --no-recurse-submodules --no-overwrite-ignore main --".to_owned(),
            "rev-parse --verify HEAD".to_owned(),
            "symbolic-ref --quiet HEAD".to_owned(),
            "status --porcelain --untracked-files=no --ignore-submodules=all".to_owned(),
            "ls-files -v -z".to_owned(),
            incoming(&source, ""),
            incoming(&source, "^2"),
            ignored_at(&["base.txt"]),
            format!("stash apply --index {source}"),
        ]
    );
    assert_limits(&observed, 120_000);
}

#[tokio::test]
async fn refuses_to_return_to_a_branch_that_moved() {
    let (repository, source, _, topic) = conflicted_checkout().await;
    repository.git(&["update-ref", "refs/heads/main", &topic]).await;
    repository.write("unrelated.txt", "keep\n");
    let before = repository.git(&["ls-files", "--stage"]).await;

    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::StaleSnapshot));
    assert_eq!(
        message(&error),
        "The original branch moved, was deleted, or is checked out in another worktree. The stash is retained."
    );
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert_eq!(repository.read("unrelated.txt"), "keep\n");
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "topic");
    assert!(!journal(&repository).await.returning);
}

#[tokio::test]
async fn refuses_to_return_to_a_branch_that_was_deleted() {
    let (repository, _, _, _) = conflicted_checkout().await;
    repository.git(&["branch", "--quiet", "-D", "main"]).await;
    // A branch whose name merely starts with the original's is not the original.
    repository.git(&["branch", "--quiet", "main/next"]).await;
    let before = repository.git(&["ls-files", "--stage"]).await;
    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::StaleSnapshot));
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "topic");
}

#[tokio::test]
async fn refuses_to_return_to_a_branch_checked_out_in_another_worktree() {
    let (repository, source, _, _) = conflicted_checkout().await;
    let other = repository.sibling("other");
    repository
        .git(&["worktree", "add", "--quiet", other.to_str().unwrap(), "main"])
        .await;
    let before = repository.git(&["ls-files", "--stage"]).await;

    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::StaleSnapshot));
    assert_eq!(
        message(&error),
        "The original branch moved, was deleted, or is checked out in another worktree. The stash is retained."
    );
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "topic");
    assert_eq!(repository.git_in(&other, &["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn refuses_to_abort_or_return_from_another_branch_than_the_checkout_reached() {
    let (repository, _, _, topic) = conflicted_checkout().await;
    // Same commit, different branch: HEAD did not move but the checkout is not the recorded one.
    repository.git(&["branch", "--quiet", "elsewhere", &topic]).await;
    repository.git(&["symbolic-ref", "HEAD", "refs/heads/elsewhere"]).await;
    let before = repository.git(&["ls-files", "--stage"]).await;

    let error = abort(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::StaleSnapshot));
    assert_eq!(
        message(&error),
        "The checked-out branch changed since the stash was applied."
    );
    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(
        message(&error),
        "The checked-out branch changed since the stash was applied."
    );
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
    assert!(!journal(&repository).await.returning);

    // Detaching at the same commit is a change of branch as well.
    repository.git(&["update-ref", "--no-deref", "HEAD", &topic]).await;
    assert!(repository.try_git(&["symbolic-ref", "--quiet", "HEAD"]).await.is_err());
    let error = abort(&repository).await.unwrap_err();
    assert_eq!(
        message(&error),
        "The checked-out branch changed since the stash was applied."
    );
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, before);
}

#[tokio::test]
async fn an_application_without_a_checkout_has_nowhere_to_return_to() {
    let (repository, _, source) = mixed_stash().await;
    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(message(&error), "This stash application has no checkout to return to.");

    begin(&repository, &source, None).await.unwrap();
    let observed = Observed::new(&repository);
    let error = return_from_stash_checkout(&observed, &repository.path, &repository.git_dir())
        .await
        .unwrap_err();
    assert_eq!(message(&error), "This stash application has no checkout to return to.");
    assert!(observed.commands().is_empty());
    assert!(journal_path(&repository).exists());
}

#[tokio::test]
async fn resumes_an_interrupted_return_without_rolling_back_twice() {
    let repository = TempRepo::init().await;
    let main = repository.commit_file("base.txt", "base\n", "base").await;
    repository.git(&["checkout", "--quiet", "-b", "topic"]).await;
    repository.commit_file("base.txt", "topic\n", "topic").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    repository.write("base.txt", "saved index\n");
    repository.git(&["add", "--", "base.txt"]).await;
    let source = stash_everything(&repository).await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    begin(
        &repository,
        &source,
        Some(StashCheckoutOrigin {
            branch: "main".into(),
            commit: main.clone(),
        }),
    )
    .await
    .unwrap();
    assert!(repository
        .try_git(&["stash", "apply", "--index", &source])
        .await
        .is_err());
    if repository.git(&["ls-files", "--unmerged"]).await.is_empty() {
        assert!(repository.try_git(&["stash", "apply", &source]).await.is_err());
    }

    let observed = Observed::new(&repository);
    observed.interrupt_checkout.store(true, Ordering::SeqCst);
    let error = return_from_stash_checkout(&observed, &repository.path, &repository.git_dir())
        .await
        .unwrap_err();
    assert!(!error.is_expected(), "{error:?}");
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "main");
    assert!(journal(&repository).await.returning);
    assert_eq!(stored(&repository)["returning"], json!(true));
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    // After a restart the return continues with the reapplication only.
    let resumed = Observed::new(&repository);
    return_from_stash_checkout(&resumed, &repository.path, &repository.git_dir())
        .await
        .unwrap();
    assert_eq!(
        resumed.commands(),
        [
            "symbolic-ref --quiet HEAD".to_owned(),
            "for-each-ref --format=%(refname)%00%(objectname)%00%(worktreepath) refs/heads/main".to_owned(),
            "rev-parse --verify HEAD".to_owned(),
            "symbolic-ref --quiet HEAD".to_owned(),
            "status --porcelain --untracked-files=no --ignore-submodules=all".to_owned(),
            "ls-files -v -z".to_owned(),
            incoming(&source, ""),
            incoming(&source, "^2"),
            ignored_at(&["base.txt"]),
            format!("stash apply --index {source}"),
        ]
    );
    assert_eq!(repository.git(&["show", ":base.txt"]).await, "saved index");
    assert_ne!(repository.git(&["stash", "list"]).await, "");
    assert_eq!(read_stash_application(&repository.git_dir()).await.unwrap(), None);
}

#[tokio::test]
async fn does_not_reapply_over_local_changes_on_the_original_branch() {
    let (repository, source, _, _) = conflicted_checkout().await;
    let observed = Observed::new(&repository);
    observed.interrupt_checkout.store(true, Ordering::SeqCst);
    assert!(
        return_from_stash_checkout(&observed, &repository.path, &repository.git_dir())
            .await
            .is_err()
    );
    assert_eq!(repository.git(&["branch", "--show-current"]).await, "main");
    // The user edits the original branch before the return is retried.
    repository.write("base.txt", "edited meanwhile\n");

    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(
        message(&error),
        "The original branch has local changes. Review them and continue the stash application; the saved stash is retained."
    );
    assert_eq!(repository.read("base.txt"), "edited meanwhile\n");
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
    assert!(journal(&repository).await.returning);

    // Once the edit is gone the return completes.
    repository.git(&["checkout", "--quiet", "--", "base.txt"]).await;
    return_to_origin(&repository).await.unwrap();
    assert_eq!(repository.read("base.txt"), "staged\nunstaged\n");
    assert_eq!(repository.read("new.txt"), "untracked\n");
}

#[tokio::test]
async fn refuses_a_record_that_cannot_be_trusted_without_removing_it() {
    let (repository, head, source) = mixed_stash().await;
    begin(
        &repository,
        &source,
        Some(StashCheckoutOrigin {
            branch: "main".into(),
            commit: head,
        }),
    )
    .await
    .unwrap();
    let document = stored(&repository);
    let altered = |change: &dyn Fn(&mut Value)| {
        let mut value = document.clone();
        change(&mut value);
        value.to_string()
    };
    let rejected = [
        String::new(),
        "{".to_owned(),
        "null".to_owned(),
        "[]".to_owned(),
        altered(&|value| value["version"] = json!(2)),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("version");
        }),
        altered(&|value| value["extra"] = json!(1)),
        altered(&|value| value["head"] = json!("HEAD")),
        altered(&|value| value["source"] = json!("stash@{0}")),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("createdPaths");
        }),
        altered(&|value| value["paths"] = json!("base.txt")),
        altered(&|value| value["paths"] = json!([""])),
        altered(&|value| value["paths"] = json!(["/etc/passwd"])),
        altered(&|value| value["paths"] = json!(["../outside.txt"])),
        altered(&|value| value["paths"] = json!(["a/../b"])),
        altered(&|value| value["paths"] = json!(["a//b"])),
        altered(&|value| value["paths"] = json!(["a/"])),
        altered(&|value| value["paths"] = json!(["./a"])),
        altered(&|value| value["paths"] = json!(["nul\u{0}byte"])),
        altered(&|value| value["paths"] = json!([".git/config"])),
        altered(&|value| value["createdPaths"] = json!(["vendor/.GIT/hooks/pre-commit"])),
        altered(&|value| value["createdPaths"] = json!(["p".repeat(32_769)])),
        altered(&|value| value["paths"] = json!(vec!["same.txt"; 10_001])),
        altered(&|value| value["checkoutFrom"] = Value::Null),
        altered(&|value| value["checkoutFrom"]["branch"] = json!("")),
        altered(&|value| value["checkoutFrom"]["branch"] = json!("-b")),
        altered(&|value| value["checkoutFrom"]["branch"] = json!("b".repeat(4_097))),
        altered(&|value| value["checkoutFrom"]["commit"] = json!("main")),
        altered(&|value| value["checkoutFrom"]["extra"] = json!(1)),
        altered(&|value| {
            value["checkoutFrom"].as_object_mut().unwrap().remove("commit");
        }),
        altered(&|value| value["checkoutBranch"] = json!("main")),
        altered(&|value| value["checkoutBranch"] = json!(false)),
        altered(&|value| value["returning"] = Value::Null),
        altered(&|value| value["returning"] = json!("yes")),
    ];
    for content in &rejected {
        std::fs::write(journal_path(&repository), content).unwrap();
        let error = read_stash_application(&repository.git_dir()).await.unwrap_err();
        let shown: String = content.chars().take(200).collect();
        assert_eq!(code(&error), Some(ErrorCode::OperationFailed), "{shown}");
        assert_eq!(message(&error), UNREADABLE, "{shown}");
        // Neither an abort nor a return acts on it.
        assert_eq!(message(&abort(&repository).await.unwrap_err()), UNREADABLE);
        assert_eq!(message(&return_to_origin(&repository).await.unwrap_err()), UNREADABLE);
        assert_eq!(std::fs::read_to_string(journal_path(&repository)).unwrap(), *content);
    }

    let accepted = [
        altered(&|value| value["paths"] = json!(vec!["same.txt"; 10_000])),
        altered(&|value| value["createdPaths"] = json!(["p".repeat(32_768)])),
        altered(&|value| value["checkoutFrom"]["branch"] = json!("b".repeat(4_096))),
        altered(&|value| value["checkoutBranch"] = Value::Null),
        altered(&|value| value["returning"] = json!(false)),
        altered(&|value| value["paths"] = json!([".gitignore", "a/.github/b", "git/.gitx"])),
        altered(&|value| {
            let fields = value.as_object_mut().unwrap();
            fields.remove("checkoutFrom");
            fields.remove("checkoutBranch");
        }),
    ];
    for content in &accepted {
        std::fs::write(journal_path(&repository), content).unwrap();
        let shown: String = content.chars().take(200).collect();
        assert!(
            read_stash_application(&repository.git_dir()).await.unwrap().is_some(),
            "{shown}"
        );
    }
}

#[tokio::test]
async fn refuses_a_record_that_is_not_a_bounded_regular_file() {
    let (repository, _, source) = mixed_stash().await;
    begin(&repository, &source, None).await.unwrap();
    let document = std::fs::read_to_string(journal_path(&repository)).unwrap();
    let recorded = journal(&repository).await;

    let padded = format!("{document}{}", " ".repeat(1024 * 1024));
    std::fs::write(journal_path(&repository), padded).unwrap();
    let error = read_stash_application(&repository.git_dir()).await.unwrap_err();
    assert_eq!(message(&error), UNREADABLE);
    let at_limit = format!("{document}{}", " ".repeat(1024 * 1024 - document.len()));
    std::fs::write(journal_path(&repository), at_limit).unwrap();
    assert_eq!(journal(&repository).await, recorded);

    std::fs::remove_file(journal_path(&repository)).unwrap();
    std::fs::create_dir(journal_path(&repository)).unwrap();
    let error = read_stash_application(&repository.git_dir()).await.unwrap_err();
    assert_eq!(message(&error), UNREADABLE);
    // Finishing does not remove something that is not the record.
    assert!(finish_stash_application(&repository.git_dir()).await.is_err());
    std::fs::remove_dir(journal_path(&repository)).unwrap();

    #[cfg(unix)]
    {
        let elsewhere = repository.sibling("elsewhere.json");
        std::fs::write(&elsewhere, &document).unwrap();
        std::os::unix::fs::symlink(&elsewhere, journal_path(&repository)).unwrap();
        let error = read_stash_application(&repository.git_dir()).await.unwrap_err();
        assert_eq!(message(&error), UNREADABLE);
    }

    // A Git directory that does not exist has no record.
    assert_eq!(
        read_stash_application(&repository.sibling("absent")).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn reads_the_three_states_of_the_recorded_branch() {
    let directory = temporary_directory("git-workbench-stash-");
    let path = directory.path().join(STASH_APPLICATION_FILE);
    let base = json!({
        "version": 1,
        "head": "a".repeat(40),
        "source": "b".repeat(64),
        "paths": [],
        "createdPaths": [],
    });
    std::fs::write(&path, base.to_string()).unwrap();
    let plain = read_stash_application(directory.path()).await.unwrap().unwrap();
    assert_eq!(plain.checkout_branch, None);
    assert_eq!(plain.checkout_from, None);
    assert!(!plain.returning);
    assert!(plain.is_valid());

    let mut detached = base.clone();
    detached["checkoutBranch"] = Value::Null;
    detached["returning"] = json!(true);
    std::fs::write(&path, detached.to_string()).unwrap();
    let read = read_stash_application(directory.path()).await.unwrap().unwrap();
    assert_eq!(read.checkout_branch, Some(None));
    assert!(read.returning);

    let mut branch = base.clone();
    branch["checkoutBranch"] = json!("refs/heads/topic");
    std::fs::write(&path, branch.to_string()).unwrap();
    let read = read_stash_application(directory.path()).await.unwrap().unwrap();
    assert_eq!(read.checkout_branch, Some(Some("refs/heads/topic".into())));
}

// Edits Git was told to ignore

/// Everything a refusal must leave alone: files, index with its marks, stashes, and the record.
async fn whole_state(repository: &TempRepo, files: &[&str]) -> Vec<String> {
    let mut state: Vec<String> = files.iter().map(|file| repository.read(file)).collect();
    state.push(repository.git(&["ls-files", "-v", "--stage"]).await);
    state.push(repository.git(&["stash", "list", "--format=%H"]).await);
    state.push(std::fs::read_to_string(journal_path(repository)).unwrap());
    state.push(repository.git(&["symbolic-ref", "HEAD"]).await);
    state
}

#[tokio::test]
async fn refuses_to_abort_over_an_edit_git_was_told_to_ignore() {
    for (set, clear) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        for path in ["base.txt", "added.txt"] {
            let (repository, _, source) = mixed_stash().await;
            begin(&repository, &source, None).await.unwrap();
            repository.git(&["stash", "apply", "--index", &source]).await;
            repository.git(&["update-index", set, path]).await;
            repository.write(path, "hidden\n");
            let files = ["base.txt", "staged.txt", "added.txt", "untouched.txt"];
            let before = whole_state(&repository, &files).await;
            let error = abort(&repository).await.unwrap_err();
            assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
            assert_eq!(
                message(&error),
                format!("Git is set to ignore changes to '{path}', and undoing the stash application would overwrite them. Copy them elsewhere, then clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree). The stash is retained.")
            );
            assert_eq!(whole_state(&repository, &files).await, before);

            repository.git(&["update-index", clear, path]).await;
            abort(&repository).await.unwrap();
            assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
        }
    }
}

#[tokio::test]
async fn an_ignored_edit_outside_the_application_does_not_stop_the_abort() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let (repository, _, source) = mixed_stash().await;
        begin(&repository, &source, None).await.unwrap();
        repository.git(&["stash", "apply", "--index", &source]).await;
        repository.git(&["update-index", mark, "untouched.txt"]).await;
        repository.write("untouched.txt", "hidden\n");
        abort(&repository).await.unwrap();
        assert_eq!(repository.read("untouched.txt"), "hidden\n");
        assert_eq!(repository.read("base.txt"), "base\n");
    }
}

#[tokio::test]
async fn refuses_to_return_over_an_edit_git_was_told_to_ignore() {
    let (repository, _, _, _) = conflicted_checkout().await;
    repository.write("base.txt", "resolved\n");
    repository.git(&["add", "--", "base.txt"]).await;
    repository
        .git(&["update-index", "--assume-unchanged", "base.txt"])
        .await;
    repository.write("base.txt", "hidden\n");
    let before = whole_state(&repository, &["base.txt", "new.txt"]).await;
    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(code(&error), Some(ErrorCode::OperationFailed));
    assert_eq!(whole_state(&repository, &["base.txt", "new.txt"]).await, before);
}

#[tokio::test]
async fn a_resumed_return_does_not_apply_over_an_edit_git_was_told_to_ignore() {
    let (repository, source, main, _) = conflicted_checkout().await;
    let observed = Observed::new(&repository);
    observed.interrupt_checkout.store(true, Ordering::SeqCst);
    return_from_stash_checkout(&observed, &repository.path, &repository.git_dir())
        .await
        .unwrap_err();
    assert_eq!(repository.head().await, main);
    repository
        .git(&["update-index", "--assume-unchanged", "base.txt"])
        .await;
    repository.write("base.txt", "hidden\n");
    let before = whole_state(&repository, &["base.txt"]).await;
    let error = return_to_origin(&repository).await.unwrap_err();
    assert_eq!(
        message(&error),
        "Git is set to ignore changes to 'base.txt', which the saved changes also contain, so they were not applied. Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, stash, or restore them. The saved changes are retained."
    );
    assert_eq!(whole_state(&repository, &["base.txt"]).await, before);

    repository
        .git(&["update-index", "--no-assume-unchanged", "base.txt"])
        .await;
    repository.git(&["restore", "base.txt"]).await;
    return_to_origin(&repository).await.unwrap();
    assert_eq!(repository.read("base.txt"), "staged\nunstaged\n");
    assert_eq!(repository.git(&["rev-parse", "refs/stash"]).await, source);
}
