//! Tests of the external-tool service.
//!
//! The tools are `/bin/sh` with a small script as an argument, in temporary repositories. Nothing
//! graphical is started. The scripts use lower-case and positional variables only, because every
//! `$NAME` of a tool argument is a placeholder.

#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::path::Path;
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use super::*;
use crate::dto::{
    OperationKind, OperationSource, OperationStatus, RepositoryHead, RepositoryOperation, RepositoryWorkingTree,
};
use crate::error::ErrorCode;
use crate::operations::{OperationDescriptor, OperationRegistry};
use crate::repositories::conflict::{
    resolve_conflict, RepositoryConflictResolution, RepositoryConflictState, RepositoryResolveConflictRequest,
};
use crate::stores::external_tools::{ExternalToolDefinition, ExternalToolSave};
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, test_runner, TempRepo};

/// Separates the values a tool script prints. No test value contains it.
const SEPARATOR: char = '\u{1e}';

/// A file name that would do harm if a shell or an option parser ever read it.
const HOSTILE_NAME: &str = "-value ' $(touch injected);\n.txt";
/// What a copy of that file is called.
const HOSTILE_COPY: &str = "-value ' $(touch injected);_.txt";

/// Prints the name and the bytes (in hexadecimal) of every file it is given.
const DUMP: &str =
    "for f in \"$@\"; do printf '%s\\036' \"$f\"; od -An -v -tx1 \"$f\" | tr -d ' \\n'; printf '\\036'; done";

/// Prints the content of its two files.
const PAIR: &str = "cat \"$1\"; printf '\\036'; cat \"$2\"";

/// Starts a child that ignores SIGTERM and records its process ID, then waits to be stopped.
const TREE: &str = "/bin/sh -c 'trap \"\" TERM; echo $$ > \"$1\"; while :; do sleep 1; done' child \"$1\" </dev/null >/dev/null 2>&1 &\ntrap 'exit 0' TERM\nwhile :; do sleep 1; done\n";

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A tool that runs `script` with `/bin/sh`; `arguments` become `$1`, `$2`, ...
fn tool(kind: ExternalToolKind, script: &str, arguments: &[&str]) -> ExternalToolDefinition {
    let mut args = vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()];
    args.extend(arguments.iter().map(|argument| (*argument).to_owned()));
    ExternalToolDefinition {
        is_default: None,
        kind,
        name: "Test tool".to_owned(),
        executable: "/bin/sh".to_owned(),
        args,
    }
}

fn revision(path: &str, commit_id: &str) -> ExternalTarget {
    ExternalTarget::Revision {
        path: path.to_owned(),
        commit_id: commit_id.to_owned(),
        line: 1,
    }
}

fn working(path: &str, area: ExternalWorkingArea) -> ExternalTarget {
    ExternalTarget::Working {
        path: path.to_owned(),
        area,
        line: 1,
    }
}

async fn eventually<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1500 {
        if let Some(value) = probe() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the expected state was not reached in time");
}

/// `Z` for a process that has ended and waits to be reaped, `gone` for one that no longer exists.
#[cfg(unix)]
fn process_state(pid: i32) -> String {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // The state follows the command name, which is in parentheses and may contain spaces.
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("unknown")
                .to_owned(),
            Err(_) => "gone".to_owned(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let alive = rustix::process::Pid::from_raw(pid)
            .is_some_and(|process| rustix::process::test_kill_process(process).is_ok());
        if alive { "running" } else { "gone" }.to_owned()
    }
}

/// One run of a tool as an operation, the way the facade starts it.
struct Running {
    registry: OperationRegistry,
    operation: RepositoryOperation,
    outcome: oneshot::Receiver<Result<OperationOutcome>>,
}

/// What a run returned, and the finished operation record.
struct Finished {
    outcome: Result<OperationOutcome>,
    record: RepositoryOperation,
}

impl Finished {
    fn output(&self) -> &str {
        &self.outcome.as_ref().expect("the tool was started").output
    }

    /// What a script printed between separators.
    fn parts(&self) -> Vec<String> {
        self.output().split(SEPARATOR).map(str::to_owned).collect()
    }
}

impl Running {
    async fn finish(self) -> Finished {
        let outcome = self.outcome.await.expect("the run reports its result");
        self.registry.settled().await;
        let record = self.registry.get(&self.operation.id).expect("the operation is kept");
        Finished { outcome, record }
    }
}

struct Fixture {
    repository: TempRepo,
    /// The file the fixture committed three times.
    path: String,
    base: String,
    middle: String,
    store: Arc<ExternalToolStore>,
    service: Arc<ExternalToolService>,
    registry: OperationRegistry,
    summary: RepositorySummary,
}

impl Fixture {
    /// A repository in a folder with an awkward name, with three commits that each rewrite `path`.
    async fn new(path: &str) -> Self {
        let root = temporary_directory("workbench-f33-");
        let cwd = root.path().join("Café '$() ; repository");
        std::fs::create_dir(&cwd).unwrap();
        let repository = TempRepo {
            root,
            path: cwd,
            runner: test_runner(),
        };
        repository.git(&["init", "-q", "-b", "main"]).await;
        repository.git(&["config", "user.name", "F33 Test"]).await;
        repository.git(&["config", "user.email", "f33@example.test"]).await;
        repository.git(&["config", "core.autocrlf", "false"]).await;
        repository.write(path, "base\r\n");
        repository.git(&["add", "."]).await;
        repository.git(&["commit", "-qm", "Base"]).await;
        let base = repository.head().await;
        repository.write(path, "middle\r\n");
        repository.git(&["commit", "-qam", "Middle"]).await;
        let middle = repository.head().await;
        repository.write(path, "latest\r\n");
        repository.git(&["commit", "-qam", "Latest"]).await;

        let store = Arc::new(ExternalToolStore::new(
            repository
                .root
                .path()
                .join("profile")
                .join("recent.json.external-tools"),
        ));
        let service = Arc::new(ExternalToolService::new(Arc::clone(&store), repository.runner.clone()));
        let location = text(&repository.path);
        let git_dir = text(&repository.git_dir());
        let summary = RepositorySummary {
            trusted: Some(true),
            id: format!("repo-{}", hex::encode(Sha256::digest(location.as_bytes()))),
            name: "repository".to_owned(),
            path: location.clone(),
            worktree_path: Some(location),
            git_dir: git_dir.clone(),
            common_dir: git_dir,
            bare: false,
            head: RepositoryHead::from_parts(Some("main".to_owned()), Some(repository.head().await)),
            working_tree: RepositoryWorkingTree::unknown(),
            reference_version: None,
        };
        Self {
            repository,
            path: path.to_owned(),
            base,
            middle,
            store,
            service,
            registry: OperationRegistry::default(),
            summary,
        }
    }

    fn cwd(&self) -> String {
        self.summary.path.clone()
    }

    /// A directory beside the repository, for markers.
    fn beside(&self, name: &str) -> std::path::PathBuf {
        self.repository.root.path().join(name)
    }

    async fn save(&self, definition: ExternalToolDefinition) -> ExternalToolSelection {
        let saved = self
            .store
            .save(ExternalToolSave {
                id: None,
                revision: None,
                definition,
            })
            .await
            .unwrap();
        let tool = saved.last().unwrap();
        ExternalToolSelection {
            id: tool.id.clone(),
            revision: tool.revision.clone(),
        }
    }

    fn request(&self, tool: ExternalToolSelection, target: ExternalTarget) -> ExternalToolRun {
        ExternalToolRun {
            repository_id: self.summary.id.clone(),
            tool,
            target,
        }
    }

    /// Starts a saved tool as the operation of window 1.
    fn start(&self, tool: ExternalToolSelection, target: ExternalTarget) -> Running {
        let request = self.request(tool, target);
        let (service, summary) = (Arc::clone(&self.service), self.summary.clone());
        let (report, outcome) = oneshot::channel();
        let operation = self
            .registry
            .start(
                OperationDescriptor {
                    owner_id: 1,
                    repository_id: self.summary.id.clone(),
                    kind: OperationKind::ExternalTool,
                    source: OperationSource::User,
                    title: "External tool".to_owned(),
                    command: String::new(),
                },
                move |handle| async move {
                    let result = service.run(1, &summary, &request, &handle).await;
                    let reported = match &result {
                        Ok(outcome) => Ok(outcome.clone()),
                        Err(error) => Err(match error.as_expected() {
                            Some(expected) => Error::expected(expected.code, expected.message.clone()),
                            None => Error::internal(error.to_string()),
                        }),
                    };
                    let _ = report.send(reported);
                    result
                },
            )
            .expect("no other operation runs for the repository");
        Running {
            registry: self.registry.clone(),
            operation,
            outcome,
        }
    }

    /// Saves the definition, runs it on the target and waits for its end.
    async fn execute(&self, definition: ExternalToolDefinition, target: ExternalTarget) -> Finished {
        let tool = self.save(definition).await;
        self.start(tool, target).finish().await
    }

    fn output_of(&self, operation: &RepositoryOperation) -> String {
        self.registry
            .get(&operation.id)
            .map(|record| record.output)
            .unwrap_or_default()
    }

    fn context(&self) -> ConflictContext<'_> {
        ConflictContext {
            repository_id: &self.summary.id,
            cwd: Path::new(&self.summary.path),
            git_dir: Path::new(&self.summary.git_dir),
        }
    }

    /// Leaves the fixture's file conflicted between `main` and a branch made from the first commit.
    async fn conflict(&self) -> RepositoryConflictState {
        self.repository.git(&["checkout", "-qb", "side", &self.base]).await;
        self.repository.write(&self.path, "side\r\n");
        self.repository.git(&["commit", "-qam", "Side"]).await;
        self.repository.git(&["checkout", "-q", "main"]).await;
        assert!(self.repository.try_git(&["merge", "side"]).await.is_err());
        read_conflict_state(&*self.repository.runner, &self.context(), Some(&self.path))
            .await
            .unwrap()
    }
}

fn decode_hex(value: &str) -> Vec<u8> {
    hex::decode(value).expect("the script printed hexadecimal digits")
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_on_owner_close_and_releases_temporary_files_across_repeated_launches() {
    let f = Fixture::new(HOSTILE_NAME).await;
    let marker = f.beside("materialized-path");
    let tool = f
        .save(tool(
            ExternalToolKind::Editor,
            "printf '%s' \"$2\" > \"$1\"; while :; do sleep 1; done",
            &[&text(&marker), "$LOCAL"],
        ))
        .await;
    for _ in 0..3 {
        let running = f.start(tool.clone(), revision(&f.path, &f.middle));
        let path = eventually(|| {
            std::fs::read_to_string(&marker)
                .ok()
                .filter(|path| path.contains("git-workbench-tool-") && path.ends_with(".txt"))
        })
        .await;
        assert!(Path::new(&path).exists());
        f.registry.dispose_owner(1);
        eventually(|| (!Path::new(&path).exists()).then_some(())).await;
        // The whole directory of the run is gone, not only the file.
        let directory = Path::new(&path).parent().and_then(Path::parent).unwrap();
        eventually(|| (!directory.exists()).then_some(())).await;
        let _ = running.outcome.await;
        std::fs::remove_file(&marker).unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn hands_off_exact_historical_versions_and_byte_preserving_binary_copies_without_changing_git_or_checkout() {
    let f = Fixture::new(HOSTILE_NAME).await;
    let before = f.repository.git(&["show-ref"]).await;
    let index = f.repository.git(&["write-tree"]).await;
    let result = f
        .execute(
            tool(ExternalToolKind::Diff, DUMP, &["$REMOTE", "$LOCAL"]),
            revision(&f.path, &f.middle),
        )
        .await;
    assert_eq!(result.record.status, OperationStatus::Succeeded);
    assert_eq!(result.record.message, "Command completed.");
    let parts = result.parts();
    assert_eq!(parts.len(), 5, "{parts:?}");
    assert_eq!(decode_hex(&parts[1]), b"base\r\n");
    assert_eq!(decode_hex(&parts[3]), b"middle\r\n");
    for (side, path) in [("REMOTE", &parts[0]), ("LOCAL", &parts[2])] {
        // Each side is a file of its own, named like the repository's file but for the line break, in
        // a private directory.
        // It stays after the tool has ended, which may have handed it to an open window.
        assert!(path.contains("git-workbench-tool-"), "{path}");
        assert!(path.ends_with(&format!("/{side}/{HOSTILE_COPY}")), "{path}");
        assert!(Path::new(path).is_absolute());
        assert!(Path::new(path).exists());
    }
    f.service.dispose_owner(1);
    f.service.settled().await;
    assert!(!Path::new(&parts[0]).exists() && !Path::new(&parts[2]).exists());
    assert_eq!(f.repository.read(&f.path), "latest\r\n");
    assert_eq!(f.repository.git(&["show-ref"]).await, before);
    assert_eq!(f.repository.git(&["write-tree"]).await, index);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
    assert!(!f.repository.path.join("injected").exists());

    let binary = [0_u8, 255, 128, 13, 10];
    f.repository.write("binary.bin", binary);
    f.repository.git(&["add", "."]).await;
    f.repository.git(&["commit", "-qm", "Binary"]).await;
    let viewed = f
        .execute(
            tool(ExternalToolKind::Editor, DUMP, &["$LOCAL"]),
            revision("binary.bin", &f.repository.head().await),
        )
        .await;
    assert_eq!(decode_hex(&viewed.parts()[1]), binary);
}

#[cfg(unix)]
#[tokio::test]
async fn distinguishes_staged_and_unstaged_versions_additions_deletions_and_renames() {
    let f = Fixture::new(HOSTILE_NAME).await;
    let reader = || tool(ExternalToolKind::Diff, PAIR, &["$REMOTE", "$LOCAL"]);
    f.repository.write(&f.path, "index\n");
    f.repository.git(&["add", "--", &f.path]).await;
    f.repository.write(&f.path, "working\n");
    assert_eq!(
        f.execute(reader(), working(&f.path, ExternalWorkingArea::Staged))
            .await
            .parts(),
        ["latest\r\n", "index\n"]
    );
    assert_eq!(
        f.execute(reader(), working(&f.path, ExternalWorkingArea::Unstaged))
            .await
            .parts(),
        ["index\n", "working\n"]
    );
    std::fs::remove_file(f.repository.path.join(&f.path)).unwrap();
    assert_eq!(
        f.execute(reader(), working(&f.path, ExternalWorkingArea::Unstaged))
            .await
            .parts(),
        ["index\n", ""]
    );
    f.repository.write(&f.path, "working\n");
    f.repository.write("new.txt", "new\n");
    assert_eq!(
        f.execute(reader(), working("new.txt", ExternalWorkingArea::Untracked))
            .await
            .parts(),
        ["", "new\n"]
    );
    f.repository.git(&["add", "."]).await;
    f.repository.git(&["commit", "-qm", "Changes"]).await;
    f.repository.git(&["mv", "--", &f.path, "renamed.txt"]).await;
    assert_eq!(
        f.execute(reader(), working("renamed.txt", ExternalWorkingArea::Staged))
            .await
            .parts(),
        ["working\n", "working\n"]
    );
    f.repository.git(&["commit", "-qm", "Rename"]).await;
    assert_eq!(
        f.execute(reader(), revision("renamed.txt", &f.repository.head().await))
            .await
            .parts(),
        ["working\n", "working\n"]
    );
    f.repository.git(&["rm", "-q", "--", "renamed.txt"]).await;
    assert_eq!(
        f.execute(reader(), working("renamed.txt", ExternalWorkingArea::Staged))
            .await
            .parts(),
        ["working\n", ""]
    );
    // There is nothing to edit, and no other side has the change.
    for (kind, area, message) in [
        (
            ExternalToolKind::Editor,
            ExternalWorkingArea::Staged,
            "The selected file is no longer available.",
        ),
        (
            ExternalToolKind::Diff,
            ExternalWorkingArea::Unstaged,
            "This file changed or is conflicted. Refresh Local Changes or use the conflict editor.",
        ),
    ] {
        let run = f
            .execute(tool(kind, "echo opened", &["$LOCAL"]), working("renamed.txt", area))
            .await;
        assert_eq!(run.record.status, OperationStatus::Failed);
        assert_eq!(run.record.message, message);
    }
    f.repository.git(&["commit", "-qm", "Delete"]).await;
    assert_eq!(
        f.execute(reader(), revision("renamed.txt", &f.repository.head().await))
            .await
            .parts(),
        ["working\n", ""]
    );
}

/// The list of a commit's changes ends after 10,000 files, the commit does not.
#[cfg(unix)]
#[tokio::test]
async fn shows_a_file_that_comes_after_the_listed_changes_of_a_commit() {
    let f = Fixture::new("file.txt").await;
    f.repository.write("zz-moved.txt", "a line\n".repeat(50));
    f.repository.git(&["add", "."]).await;
    f.repository.git(&["commit", "-qm", "Before"]).await;
    // The files are created in the index alone: ten thousand of them would take a while on disk.
    let blob = f.repository.git(&["rev-parse", "HEAD:zz-moved.txt"]).await;
    let entry = |path: &str| format!("100644 {} 0\t{path}\n", blob.trim());
    let mut entries: String = (0..10_001).map(|index| entry(&format!("many/{index}.txt"))).collect();
    entries.push_str(&entry("zz-target.txt"));
    let gone = "0".repeat(blob.trim().len());
    entries.push_str(&format!("0 {gone} 0\tzz-moved.txt\n"));
    let options = RunOptions::new(&f.repository.path).stdin(entries.into_bytes());
    let args = git_args!["update-index", "--index-info"];
    f.repository.runner.run(&args, options).await.unwrap();
    f.repository.git(&["commit", "-qm", "Many"]).await;
    let head = f.repository.head().await;

    let shown = f
        .execute(
            tool(ExternalToolKind::Diff, PAIR, &["$REMOTE", "$LOCAL"]),
            revision("zz-target.txt", &head),
        )
        .await;
    assert_eq!(
        shown.record.status,
        OperationStatus::Succeeded,
        "{}",
        shown.record.message
    );
    assert_eq!(shown.parts()[1], "a line\n".repeat(50));
    let unchanged = f
        .execute(
            tool(ExternalToolKind::Diff, PAIR, &["$REMOTE", "$LOCAL"]),
            revision("file.txt", &head),
        )
        .await;
    assert_eq!(unchanged.record.message, "Select a changed file for an external diff.");
}

/// The person comparing corrects a line in the diff tool: that must reach the working file.
#[cfg(unix)]
#[tokio::test]
async fn the_working_side_of_a_diff_is_the_working_file_itself() {
    let f = Fixture::new("file.txt").await;
    let edit = || {
        tool(
            ExternalToolKind::Diff,
            "printf '%s' \"$2\"; echo edited >> \"$1\"; echo edited >> \"$2\"",
            &["$REMOTE", "$LOCAL"],
        )
    };
    f.repository.write("file.txt", "working\n");
    f.repository.write("new.txt", "new\n");
    for (path, area, expected) in [
        ("file.txt", ExternalWorkingArea::Unstaged, "working\nedited\n"),
        ("new.txt", ExternalWorkingArea::Untracked, "new\nedited\n"),
    ] {
        let run = f.execute(edit(), working(path, area)).await;
        assert_eq!(run.record.status, OperationStatus::Succeeded);
        assert_eq!(run.output(), format!("{}/{path}", f.cwd()));
        assert_eq!(f.repository.read(path), expected);
    }

    // The two sides of a staged diff are in the object database: copies, which change nothing.
    f.repository.git(&["add", "--", "file.txt"]).await;
    let index = f.repository.git(&["write-tree"]).await;
    let run = f
        .execute(edit(), working("file.txt", ExternalWorkingArea::Staged))
        .await;
    assert_eq!(run.record.status, OperationStatus::Succeeded);
    assert!(run.output().contains("git-workbench-tool-"), "{}", run.output());
    assert_eq!(f.repository.read("file.txt"), "working\nedited\n");
    assert_eq!(f.repository.git(&["write-tree"]).await, index);

    // A link in the place of an untracked file is not followed.
    std::os::unix::fs::symlink(f.beside("outside"), f.repository.path.join("link")).unwrap();
    std::fs::write(f.beside("outside"), "outside\n").unwrap();
    let run = f.execute(edit(), working("link", ExternalWorkingArea::Untracked)).await;
    assert_eq!(run.record.status, OperationStatus::Failed);
    assert_eq!(run.record.message, "External tools do not follow repository symlinks.");
    assert_eq!(std::fs::read_to_string(f.beside("outside")).unwrap(), "outside\n");
}

#[cfg(unix)]
#[tokio::test]
async fn opens_a_working_file_and_line_with_exact_argv_and_repository_cwd_and_refuses_symlinks_oversized_blobs_and_missing_executables(
) {
    let f = Fixture::new(HOSTILE_NAME).await;
    let reader = || {
        tool(
            ExternalToolKind::Editor,
            "printf '%s' \"$#\"; printf '\\036%s' \"$(pwd)\" \"$@\"",
            &["$LOCAL", "$LINE", "$REPO"],
        )
    };
    let target = ExternalTarget::Working {
        path: f.path.clone(),
        area: ExternalWorkingArea::Unstaged,
        line: 37,
    };
    let result = f.execute(reader(), target.clone()).await;
    assert_eq!(
        result.parts(),
        [
            "3".to_owned(),
            f.cwd(),
            format!("{}/{}", f.cwd(), f.path),
            "37".to_owned(),
            f.cwd()
        ]
    );

    std::os::unix::fs::symlink(f.repository.path.join(&f.path), f.repository.path.join("link")).unwrap();
    f.repository.git(&["add", "--", "link"]).await;
    let linked = f
        .execute(
            reader(),
            ExternalTarget::Working {
                path: "link".to_owned(),
                area: ExternalWorkingArea::Unstaged,
                line: 37,
            },
        )
        .await;
    assert_eq!(linked.record.status, OperationStatus::Failed);
    assert_eq!(
        linked.record.message,
        "External tools do not follow repository symlinks."
    );

    // What is wrong with the program is said: each needs another remedy.
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(f.beside("plain"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(f.beside("plain"), std::fs::Permissions::from_mode(0o644)).unwrap();
    for (executable, message) in [
        (
            f.beside("missing"),
            "There is no file at the configured tool's path. Update External Tools settings.",
        ),
        (
            f.beside("plain").join("below-a-file"),
            "There is no file at the configured tool's path. Update External Tools settings.",
        ),
        (
            f.repository.root.path().to_owned(),
            "The configured tool is a folder. Select the program itself in External Tools settings.",
        ),
        (
            f.beside("plain"),
            "The configured tool may not be executed. Make the file executable or select another one in External \
             Tools settings.",
        ),
    ] {
        let refused = f
            .execute(
                ExternalToolDefinition {
                    executable: text(&executable),
                    ..reader()
                },
                target.clone(),
            )
            .await;
        assert_eq!(refused.record.status, OperationStatus::Failed);
        assert_eq!(refused.record.message, message);
    }

    f.repository.write("large", vec![0_u8; 8 * 1024 * 1024 + 1]);
    f.repository.git(&["add", "."]).await;
    f.repository.git(&["commit", "-qm", "Large"]).await;
    let large = f.execute(reader(), revision("large", &f.repository.head().await)).await;
    assert_eq!(large.record.status, OperationStatus::Failed);
    assert_eq!(large.record.message, "External tools support blobs up to 8 MiB.");
    // The limit is one of copies. The working file is opened itself, however large it is.
    let opened = f
        .execute(reader(), working("large", ExternalWorkingArea::Unstaged))
        .await;
    assert_eq!(
        opened.record.status,
        OperationStatus::Succeeded,
        "{}",
        opened.record.message
    );
    assert_eq!(opened.parts()[2], format!("{}/large", f.cwd()));

    // What is not a file is refused without waiting for it.
    std::fs::remove_file(f.repository.path.join("large")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(f.repository.path.join("large"))
        .status();
    assert!(made.unwrap().success());
    let pipe = f
        .execute(reader(), working("large", ExternalWorkingArea::Unstaged))
        .await;
    assert_eq!(pipe.record.status, OperationStatus::Failed);
    assert_eq!(pipe.record.message, "External tools open regular files only.");

    let terminal = f
        .execute(
            tool(ExternalToolKind::Terminal, "pwd", &[]),
            ExternalTarget::Repository {},
        )
        .await;
    assert_eq!(terminal.output().trim(), f.cwd());
    assert_eq!(terminal.record.command, "Test tool");
}

#[cfg(unix)]
#[tokio::test]
async fn returns_merge_output_for_explicit_review_without_writing_or_staging_and_preserves_the_conflict_snapshot_guard()
{
    let f = Fixture::new("conflict.txt").await;
    let state = f.conflict().await;
    let before = std::fs::read(f.repository.path.join(&f.path)).unwrap();
    let index = f.repository.git(&["ls-files", "-u"]).await;
    let merger = || {
        tool(
            ExternalToolKind::Merge,
            "printf 'reviewed\\r\\n' > \"$1\"",
            &["$MERGED"],
        )
    };
    let target = ExternalTarget::Conflict {
        path: f.path.clone(),
        snapshot: state.snapshot.clone(),
    };
    let result = f.execute(merger(), target.clone()).await;
    assert_eq!(result.record.status, OperationStatus::Succeeded);
    assert_eq!(
        result.record.message,
        "Merge output is ready for review. Nothing has been written or staged."
    );
    let merged = result.record.result.clone().expect("the merge output is the result");
    assert_eq!(merged.kind, "external-merge");
    let kept = merged.value["keptPath"].as_str().expect("where the saved file stays");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "reviewed\r\n");
    assert_eq!(
        merged.value,
        json!({ "path": f.path, "snapshot": state.snapshot, "content": "reviewed\r\n", "keptPath": kept })
    );
    sample("repositoryOperationSchema", &result.record);
    sample("externalMergeDraftSchema", &merged.value);
    assert_eq!(std::fs::read(f.repository.path.join(&f.path)).unwrap(), before);
    assert_eq!(f.repository.git(&["ls-files", "-u"]).await, index);

    f.repository.write(&f.path, "external edit\n");
    let stale = f.execute(merger(), target).await;
    assert_eq!(stale.record.status, OperationStatus::Failed);
    assert_eq!(
        stale.record.message,
        "The conflict changed. Refresh the conflict editor."
    );
    assert_eq!(
        stale.outcome.unwrap_err().as_expected().map(|error| error.code),
        Some(ErrorCode::StaleSnapshot)
    );
    let refused = resolve_conflict(
        &*f.repository.runner,
        &f.context(),
        &RepositoryResolveConflictRequest {
            id: f.summary.id.clone(),
            path: f.path.clone(),
            snapshot: state.snapshot.clone(),
            resolution: RepositoryConflictResolution::Content("reviewed\r\n".to_owned()),
        },
        None,
    )
    .await
    .unwrap_err();
    assert!(refused.to_string().contains("changed"), "{refused}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_merge_tool_is_shown_every_side_and_what_it_saved_decides_the_result() {
    let f = Fixture::new("conflict.txt").await;
    let state = f.conflict().await;
    let target = || ExternalTarget::Conflict {
        path: f.path.clone(),
        snapshot: state.snapshot.clone(),
    };
    let sides = f
        .execute(
            tool(
                ExternalToolKind::Merge,
                DUMP,
                &["$BASE", "$LOCAL", "$REMOTE", "$MERGED"],
            ),
            target(),
        )
        .await;
    let parts = sides.parts();
    assert_eq!(decode_hex(&parts[1]), b"base\r\n");
    assert_eq!(decode_hex(&parts[3]), b"latest\r\n");
    assert_eq!(decode_hex(&parts[5]), b"side\r\n");
    let conflicted = std::fs::read(f.repository.path.join(&f.path)).unwrap();
    assert_eq!(decode_hex(&parts[7]), conflicted);
    for (key, path) in [
        ("BASE", &parts[0]),
        ("LOCAL", &parts[2]),
        ("REMOTE", &parts[4]),
        ("MERGED", &parts[6]),
    ] {
        assert!(path.ends_with(&format!("/{key}/conflict.txt")), "{path}");
    }
    // Neither the files nor the folders they are in are open to others.
    let mode = |path: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    };
    for path in [&parts[0], &parts[2], &parts[4], &parts[6]] {
        assert_eq!(
            (mode(Path::new(path)), mode(Path::new(path).parent().unwrap())),
            (0o600, 0o700)
        );
    }
    // The tool saved nothing: the file with its conflict markers is never offered as a merge.
    let nothing_saved = "The tool closed without saving a merge. The conflicted file is unchanged.";
    assert_eq!(sides.record.status, OperationStatus::Failed);
    let handed_over = format!(
        "{nothing_saved} It closed at once: if it handed the file to a window that was already open, add the option \
         that makes it wait (often --wait) to its arguments in External Tools and launch it again."
    );
    assert_eq!(sides.record.message, handed_over);
    assert_eq!(sides.record.result, None);

    let merge = |script: &str| tool(ExternalToolKind::Merge, script, &["$MERGED"]);
    let ready = "Merge output is ready for review. Nothing has been written or staged.";
    for (script, saved, message) in [
        // What was saved counts, whatever the tool exits with afterwards.
        (
            "printf 'saved\\n' > \"$1\"; exit 3",
            Some("saved\n"),
            format!("{ready} The tool exited with status 3."),
        ),
        // Saved through a new file that replaces the first, as editors do.
        (
            "printf 'moved\\n' > \"$1.new\"; mv \"$1.new\" \"$1\"",
            Some("moved\n"),
            ready.to_owned(),
        ),
        // An empty file can be the merge.
        (": > \"$1\"", Some(""), ready.to_owned()),
        // Markers that are left are offered, and said.
        (
            "printf 'mine\\n<<<<<<< HEAD\\na\\n=======\\nb\\n>>>>>>> side\\n' > \"$1\"",
            Some("mine\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> side\n"),
            format!("{ready} It still contains conflict markers."),
        ),
        (
            "exit 1",
            None,
            format!("{nothing_saved} The tool exited with status 1."),
        ),
        // Writing the same bytes again is not a merge either.
        ("cp \"$1\" \"$1.new\"; mv \"$1.new\" \"$1\"", None, handed_over.clone()),
        (
            "rm \"$1\"",
            None,
            "The tool deleted its output file, so there is no merge to review.".to_owned(),
        ),
        (
            "rm \"$1\"; ln -s /etc/hostname \"$1\"",
            None,
            "The tool put a link or a folder in the place of its output file, so there is no merge to review."
                .to_owned(),
        ),
        (
            "rm \"$1\"; mkdir \"$1\"",
            None,
            "The tool put a link or a folder in the place of its output file, so there is no merge to review."
                .to_owned(),
        ),
        (
            "printf 'caf\\351\\n' > \"$1\"",
            None,
            "The merge the tool saved is not UTF-8 text, so it cannot be reviewed here.".to_owned(),
        ),
        (
            "head -c 2097153 /dev/zero | tr '\\000' x > \"$1\"",
            None,
            "The merge the tool saved is larger than 2 MiB, the most that can be reviewed here.".to_owned(),
        ),
    ] {
        let run = f.execute(merge(script), target()).await;
        // A saved file that cannot be shown is the user's work all the same: the message says where it is.
        let told = match run
            .record
            .message
            .split_once(" Until this window closes the saved file is ")
        {
            Some((told, path)) => {
                assert!(
                    saved.is_none() && Path::new(path.trim_end_matches('.')).exists(),
                    "{path}"
                );
                told
            }
            None => run.record.message.as_str(),
        };
        assert_eq!(told, message, "{script}");
        let content = run.record.result.map(|result| result.value["content"].clone());
        assert_eq!(content, saved.map(|saved| json!(saved)), "{script}");
        let status = if saved.is_some() {
            OperationStatus::Succeeded
        } else {
            OperationStatus::Failed
        };
        assert_eq!(run.record.status, status, "{script}");
    }

    // A tool of another kind is not started on a conflict, nor a merge tool on anything else.
    let wrong = f
        .execute(tool(ExternalToolKind::Diff, PAIR, &["$REMOTE", "$LOCAL"]), target())
        .await;
    assert_eq!(wrong.record.message, "This tool does not support the selected target.");
    let wrong = f
        .execute(
            tool(ExternalToolKind::Merge, "exit 0", &["$MERGED"]),
            revision(&f.path, &f.middle),
        )
        .await;
    assert_eq!(wrong.record.message, "This tool does not support the selected target.");
    assert_eq!(
        std::fs::read(f.repository.path.join(&f.path)).unwrap(),
        decode_hex(&parts[7])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_a_tool_whose_settings_changed_and_validates_the_ipc_surface() {
    let f = Fixture::new("file.txt").await;
    let definition = ExternalToolDefinition {
        is_default: None,
        kind: ExternalToolKind::Diff,
        name: "Viewer".to_owned(),
        executable: "/bin/sh".to_owned(),
        args: vec!["$LOCAL".to_owned()],
    };
    let tool = f.save(definition.clone()).await;
    let reopened = ExternalToolStore::new(f.beside("profile").join("recent.json.external-tools"));
    reopened
        .save(ExternalToolSave {
            id: Some(tool.id.clone()),
            revision: Some(tool.revision.clone()),
            definition: ExternalToolDefinition {
                name: "Renamed".to_owned(),
                ..definition
            },
        })
        .await
        .unwrap();
    let result = f.start(tool.clone(), revision(&f.path, &f.middle)).finish().await;
    assert_eq!(result.record.status, OperationStatus::Failed);
    assert_eq!(
        result.record.message,
        "Tool settings changed. Reopen External Tools and review them."
    );
    assert_eq!(
        result.outcome.unwrap_err().as_expected().map(|error| error.code),
        Some(ErrorCode::StaleSnapshot)
    );

    // A request names a saved tool and a target, and nothing else: it cannot carry a program.
    let request = json!({
        "repositoryId": f.summary.id,
        "tool": { "id": tool.id, "revision": tool.revision },
        "target": { "kind": "working", "path": "../escape", "line": 1 },
        "executable": "/bin/sh",
    });
    assert!(serde_json::from_value::<ExternalToolRun>(request.clone()).is_err());
    let mut without_program = request;
    without_program.as_object_mut().unwrap().remove("executable");
    let parsed: ExternalToolRun = serde_json::from_value(without_program).unwrap();
    assert!(parsed.validate().is_err());

    for value in ["a b'$(touch nope)", "line\nbreak", "日本語", "$LOCAL", "--option"] {
        assert_eq!(
            expand_tool_arguments(
                ExternalToolKind::Diff,
                &["$LOCAL".to_owned(), "prefix=$REMOTE".to_owned()],
                &[("LOCAL", value), ("REMOTE", value)],
            )
            .unwrap(),
            [value.to_owned(), format!("prefix={value}")]
        );
    }
}

/// The settings only save an absolute path; whoever edits their file by hand can write anything. The
/// check and the start look a name up in the same places, and neither is the repository.
#[cfg(unix)]
#[tokio::test]
async fn a_tool_without_an_absolute_path_is_looked_up_like_it_is_started() {
    let f = Fixture::new("file.txt").await;
    let saved = f.save(tool(ExternalToolKind::Terminal, "printf ran", &[])).await;
    let document = f
        .repository
        .root
        .path()
        .join("profile")
        .join("recent.json.external-tools");
    let written = std::fs::read_to_string(&document).unwrap();
    std::os::unix::fs::symlink("/bin/sh", f.repository.path.join("gw-planted")).unwrap();
    for (executable, message) in [
        ("sh", "Command completed."),
        (
            "gw-planted",
            "The configured tool was not found on the search path. Select the program itself in External Tools \
             settings.",
        ),
        (
            "./gw-planted",
            "The path of the configured tool is not absolute. Select the program itself in External Tools settings.",
        ),
    ] {
        let edited = written.replace("\"/bin/sh\"", &format!("\"{executable}\""));
        assert_ne!(edited, written);
        std::fs::write(&document, edited).unwrap();
        let run = f.start(saved.clone(), ExternalTarget::Repository {}).finish().await;
        assert_eq!(run.record.message, message, "{executable}");
        assert_eq!(run.record.output.contains("ran"), executable == "sh", "{executable}");
    }
}

/// In a terminal the person types Git commands, so Git may ask there. A diff or merge tool has nobody
/// who could answer.
#[cfg(unix)]
#[tokio::test]
async fn git_may_ask_for_credentials_in_a_terminal_only() {
    let f = Fixture::new("file.txt").await;
    let asks = |kind| tool(kind, "env | grep '^GIT_TERMINAL_PROMPT=' || printf 'may ask'", &[]);
    let terminal = f
        .execute(asks(ExternalToolKind::Terminal), ExternalTarget::Repository {})
        .await;
    assert_eq!(terminal.output(), "may ask");
    let editor = f
        .execute(
            asks(ExternalToolKind::Editor),
            working(&f.path, ExternalWorkingArea::Unstaged),
        )
        .await;
    assert_eq!(editor.output().trim(), "GIT_TERMINAL_PROMPT=0");
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_running_tools_cleans_materializations_reports_nonzero_exit_and_bounds_output() {
    let f = Fixture::new(HOSTILE_NAME).await;
    let waiting = f
        .save(tool(
            ExternalToolKind::Editor,
            "printf '%s\\n' \"$1\"; while :; do sleep 1; done",
            &["$LOCAL"],
        ))
        .await;
    let running = f.start(waiting, revision(&f.path, &f.middle));
    eventually(|| {
        f.output_of(&running.operation)
            .contains("git-workbench-tool-")
            .then_some(())
    })
    .await;
    f.registry.cancel(1, &running.operation.id);
    let result = running.finish().await;
    assert_eq!(result.record.status, OperationStatus::Cancelled);
    let materialized = result.record.output.trim().to_owned();
    assert!(materialized.contains("git-workbench-tool-") && materialized.ends_with(".txt"));
    assert!(!Path::new(&materialized).exists());

    let exited = f
        .execute(
            tool(ExternalToolKind::Editor, "exit 7", &[]),
            working(&f.path, ExternalWorkingArea::Unstaged),
        )
        .await;
    assert_eq!(exited.record.status, OperationStatus::Failed);
    assert!(exited.record.message.contains('7'), "{}", exited.record.message);

    // A graphical tool that logs a lot is left alone: the first 64 KiB are kept, the rest is dropped.
    let noisy = f
        .execute(
            tool(
                ExternalToolKind::Editor,
                "head -c 3000000 /dev/zero | tr '\\000' x; printf 'still here' > \"$1\"",
                &["$LOCAL"],
            ),
            working(&f.path, ExternalWorkingArea::Unstaged),
        )
        .await;
    assert_eq!(noisy.record.status, OperationStatus::Succeeded);
    assert_eq!(
        noisy.record.message,
        "Command completed. Only the first 64 KiB of its output are kept."
    );
    assert_eq!(noisy.output().len(), 64 * 1024);
    assert_eq!(f.repository.read(&f.path), "still here");
}

/// Text the conflict editor cannot show, because of its encoding or its size, is merged by the tool in
/// the working file: it gets the exact bytes, nothing is staged, and what the file held stays readable.
#[cfg(unix)]
#[tokio::test]
async fn merges_text_the_editor_cannot_show_in_the_working_file() {
    let large = |line: &[u8]| [b"x\n".repeat(1_500_000).as_slice(), line].concat();
    for (base, side, main) in [
        (b"caf\xe9\n".to_vec(), b"th\xe9\n".to_vec(), b"\xe9t\xe9\n".to_vec()),
        (large(b"base\n"), large(b"side\n"), large(b"main\n")),
    ] {
        let f = Fixture::new("other.txt").await;
        let git = |args: &'static [&'static str]| f.repository.git(args);
        f.repository.write("text.txt", &base);
        git(&["add", "."]).await;
        git(&["commit", "-qm", "Text"]).await;
        git(&["checkout", "-qb", "side"]).await;
        f.repository.write("text.txt", &side);
        git(&["commit", "-qam", "Side"]).await;
        git(&["checkout", "-q", "main"]).await;
        f.repository.write("text.txt", &main);
        git(&["commit", "-qam", "Main"]).await;
        assert!(f.repository.try_git(&["merge", "side"]).await.is_err());
        let file = f.repository.path.join("text.txt");
        let conflicted = std::fs::read(&file).unwrap();
        let unmerged = git(&["ls-files", "-u"]).await;
        let state = || async {
            read_conflict_state(&*f.repository.runner, &f.context(), Some("text.txt"))
                .await
                .unwrap()
        };
        let merge = |script: &'static str| async {
            let target = ExternalTarget::Conflict {
                path: "text.txt".to_owned(),
                snapshot: state().await.snapshot,
            };
            let arguments = ["$BASE", "$LOCAL", "$REMOTE", "$MERGED"];
            f.execute(tool(ExternalToolKind::Merge, script, &arguments), target)
                .await
        };
        let kept = |message: &str| {
            let (_, rest) = message
                .split_once("Until this window closes the file as it was before is ")
                .expect("where the file is");
            std::fs::read(rest.trim_end_matches('.')).unwrap()
        };

        // The exact versions, and the working file itself.
        let shown =
            merge("cat \"$1\" > \"$4.seen\"; cat \"$2\" >> \"$4.seen\"; cat \"$3\" >> \"$4.seen\"; printf '%s' \"$4\"")
                .await;
        assert_eq!(shown.output(), text(&file));
        let seen = std::fs::read(f.repository.path.join("text.txt.seen")).unwrap();
        assert!(seen == [base, main.clone(), side.clone()].concat());
        assert_eq!(shown.record.status, OperationStatus::Failed);
        assert!(
            shown
                .record
                .message
                .starts_with("The tool closed without saving a merge."),
            "{}",
            shown.record.message
        );

        // Saved with markers left: said, and it cannot be staged yet.
        let marked = merge("printf 'more\\n' >> \"$4\"").await;
        assert_eq!(marked.record.status, OperationStatus::Failed);
        assert!(
            marked
                .record
                .message
                .starts_with("The tool saved the working file, but it still contains conflict markers."),
            "{}",
            marked.record.message
        );
        assert!(kept(&marked.record.message) == conflicted);

        let merged = merge("cp \"$2\" \"$4\"").await;
        assert_eq!(
            merged.record.status,
            OperationStatus::Succeeded,
            "{}",
            merged.record.message
        );
        assert!(
            merged
                .record
                .message
                .starts_with("The merge was saved in the working file. Check it, then choose Use working file"),
            "{}",
            merged.record.message
        );
        assert_eq!(merged.record.result, None);
        assert!(std::fs::read(&file).unwrap() == main);
        assert!(kept(&merged.record.message) == [conflicted.as_slice(), b"more\n"].concat());
        assert_eq!(git(&["ls-files", "-u"]).await, unmerged);

        // Stopped after it had saved.
        let target = ExternalTarget::Conflict {
            path: "text.txt".to_owned(),
            snapshot: state().await.snapshot,
        };
        let waiting = f
            .save(tool(
                ExternalToolKind::Merge,
                "cp \"$1\" \"$2\"; printf 'saved\\n'; while :; do sleep 1; done",
                &["$REMOTE", "$MERGED"],
            ))
            .await;
        let running = f.start(waiting, target);
        eventually(|| f.output_of(&running.operation).contains("saved").then_some(())).await;
        f.registry.cancel(1, &running.operation.id);
        let stopped = running.finish().await;
        assert_eq!(stopped.record.status, OperationStatus::Cancelled);
        assert!(
            stopped
                .record
                .message
                .starts_with("The working file was changed before the tool was stopped."),
            "{}",
            stopped.record.message
        );
        assert!(kept(&stopped.record.message) == main);
        assert!(std::fs::read(&file).unwrap() == side);

        let gone = merge("rm \"$4\"").await;
        assert_eq!(gone.record.status, OperationStatus::Failed);
        assert!(kept(&gone.record.message) == side);
        // Without a working file there is nothing to save to.
        let refused = merge("exit 0").await;
        assert_eq!(
            refused.record.message,
            "There is no working file a merge tool could save to. Choose one of the versions first."
        );
    }
}

/// A merge tool that saves `merged` once the test lets it, while the test changes the repository.
#[cfg(unix)]
struct OpenMerge {
    running: Running,
    release: std::path::PathBuf,
}

#[cfg(unix)]
impl OpenMerge {
    async fn start(f: &Fixture, snapshot: &str) -> Self {
        let (opened, release) = (f.beside("opened"), f.beside("release"));
        let _ = (std::fs::remove_file(&opened), std::fs::remove_file(&release));
        let tool = f
            .save(tool(
                ExternalToolKind::Merge,
                "echo merged > \"$1\"; echo x > \"$2\"; while [ ! -e \"$3\" ]; do sleep 0.05; done",
                &["$MERGED", &text(&opened), &text(&release)],
            ))
            .await;
        let target = ExternalTarget::Conflict {
            path: f.path.clone(),
            snapshot: snapshot.to_owned(),
        };
        let running = f.start(tool, target);
        eventually(|| opened.exists().then_some(())).await;
        Self { running, release }
    }

    /// The tool closes. Returns the finished operation and the draft it carries.
    async fn close(self) -> (RepositoryOperation, ExternalMergeDraft) {
        std::fs::write(&self.release, "").unwrap();
        let record = self.running.finish().await.record;
        let draft = serde_json::from_value(record.result.clone().expect("the merge").value).unwrap();
        (record, draft)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_merge_is_never_lost_when_its_conflict_changes_while_the_tool_is_open() {
    let f = Fixture::new("conflict.txt").await;
    let state = f.conflict().await;
    let conflicted = f.repository.read(&f.path);

    // The file was edited elsewhere: the merge is handed over with the state it was made from.
    let open = OpenMerge::start(&f, &state.snapshot).await;
    f.repository.write(&f.path, "edited elsewhere\n");
    let (record, draft) = open.close().await;
    assert_eq!(record.status, OperationStatus::Failed);
    let kept = draft.kept_path.clone().unwrap();
    assert_eq!(
        record.message,
        format!(
            "The conflict changed while the tool was open. Compare the merge with the file as it is now before you \
             stage it. Until this window closes the saved file is {kept}."
        )
    );
    assert_eq!((draft.content.as_str(), &draft.snapshot), ("merged\n", &state.snapshot));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "merged\n");
    assert_eq!(f.repository.read(&f.path), "edited elsewhere\n");
    sample("repositoryOperationSchema", &record);

    // The file was resolved elsewhere.
    f.repository.write(&f.path, &conflicted);
    let again = read_conflict_state(&*f.repository.runner, &f.context(), Some(&f.path))
        .await
        .unwrap();
    let open = OpenMerge::start(&f, &again.snapshot).await;
    f.repository.git(&["add", "--", &f.path]).await;
    let (record, draft) = open.close().await;
    assert_eq!(record.status, OperationStatus::Failed);
    assert_eq!(
        record.message,
        format!(
            "The file is no longer in conflict, so the merge the tool saved was not used. Until this window closes the \
             saved file is {}.",
            draft.kept_path.unwrap()
        )
    );
    assert_eq!(draft.content, "merged\n");
}

/// The snapshot covers every conflicted file. Merging two of them at once must work.
#[cfg(unix)]
#[tokio::test]
async fn resolving_another_file_while_the_tool_is_open_does_not_spoil_the_merge() {
    let f = Fixture::new("conflict.txt").await;
    f.repository.git(&["checkout", "-qb", "side", &f.base]).await;
    for (branch, content) in [("side", "side\n"), ("main", "main\n")] {
        f.repository.git(&["checkout", "-q", branch]).await;
        f.repository.write(&f.path, content);
        f.repository.write("other.txt", content);
        f.repository.git(&["add", "."]).await;
        f.repository.git(&["commit", "-qm", branch]).await;
    }
    assert!(f.repository.try_git(&["merge", "side"]).await.is_err());
    let read = || async {
        read_conflict_state(&*f.repository.runner, &f.context(), Some(&f.path))
            .await
            .unwrap()
    };
    let before = read().await;
    let open = OpenMerge::start(&f, &before.snapshot).await;
    f.repository.write("other.txt", "resolved\n");
    f.repository.git(&["add", "other.txt"]).await;
    let (record, draft) = open.close().await;
    assert_eq!(record.status, OperationStatus::Succeeded, "{}", record.message);
    let now = read().await;
    assert_ne!(now.snapshot, before.snapshot);
    assert_eq!(draft.snapshot, now.snapshot, "the merge can be staged as it is");
}

/// A tool whose launcher never returns can only be cancelled, although the merge in it is saved.
#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_merge_tool_that_had_saved_keeps_the_merge() {
    let f = Fixture::new("conflict.txt").await;
    let state = f.conflict().await;
    let open = OpenMerge::start(&f, &state.snapshot).await;
    f.registry.cancel(1, &open.running.operation.id);
    let (record, draft) = open.close().await;
    assert_eq!(record.status, OperationStatus::Cancelled);
    assert_eq!((draft.content.as_str(), &draft.snapshot), ("merged\n", &state.snapshot));
    let kept = draft.kept_path.unwrap();
    assert!(record.output.contains(&kept), "{}", record.output);
    assert!(
        record
            .message
            .starts_with("A merge was saved before the tool was stopped. Until this window closes the saved file is "),
        "{}",
        record.message
    );
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "merged\n");

    // Closing the window ends the tool and removes its files, saved or not.
    let open = OpenMerge::start(&f, &state.snapshot).await;
    f.service.dispose_owner(1);
    f.registry.dispose_owner(1);
    f.registry.settled().await;
    f.service.settled().await;
    let outcome = open.running.outcome.await.unwrap().unwrap();
    let draft: ExternalMergeDraft = serde_json::from_value(outcome.result.unwrap().value).unwrap();
    assert!(!Path::new(&draft.kept_path.unwrap()).exists() && !Path::new(&kept).exists());
}

/// What a tool leaves behind is no reason to lose a merge that was saved.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_may_not_be_written_neither_fails_the_run_nor_stays_behind() {
    let f = Fixture::new("conflict.txt").await;
    let state = f.conflict().await;
    let run = f
        .execute(
            tool(
                ExternalToolKind::Merge,
                "folder=$(dirname \"$1\"); mkdir \"$folder/cache\"; echo x > \"$folder/cache/file\"; \
                 chmod 500 \"$folder/cache\"; echo merged > \"$1\"; printf '%s' \"$folder\"",
                &["$MERGED"],
            ),
            ExternalTarget::Conflict {
                path: f.path.clone(),
                snapshot: state.snapshot.clone(),
            },
        )
        .await;
    assert_eq!(run.record.status, OperationStatus::Succeeded, "{}", run.record.message);
    assert_eq!(run.record.result.as_ref().unwrap().value["content"], "merged\n");
    let folder = Path::new(run.output());
    assert!(folder.is_absolute() && folder.exists(), "{folder:?}");
    f.service.dispose();
    f.service.settled().await;
    assert!(!folder.exists());
}

/// Like `code` without `--wait`: the program ends at once and another process shows the file.
#[cfg(unix)]
#[tokio::test]
async fn a_tool_that_hands_its_files_over_leaves_them_to_whoever_shows_them() {
    let f = Fixture::new("conflict.txt").await;
    let (go, seen) = (f.beside("go"), f.beside("seen"));
    // The process stays in the group of the tool, as one that a script started in the background does.
    let detached = "(while [ ! -e \"$2\" ]; do sleep 0.05; done; cat \"$1\" > \"$3.new\"; mv \"$3.new\" \"$3\"; \
                    echo later > \"$1\") </dev/null >/dev/null 2>&1 &";
    let run = f
        .execute(
            tool(
                ExternalToolKind::Editor,
                detached,
                &["$LOCAL", &text(&go), &text(&seen)],
            ),
            revision(&f.path, &f.middle),
        )
        .await;
    assert_eq!(run.record.message, "Command completed.");
    std::fs::write(&go, "").unwrap();
    assert_eq!(eventually(|| std::fs::read_to_string(&seen).ok()).await, "middle\r\n");

    std::fs::remove_file(&go).unwrap();
    std::fs::remove_file(&seen).unwrap();
    let state = f.conflict().await;
    let merge = f
        .execute(
            tool(
                ExternalToolKind::Merge,
                detached,
                &["$MERGED", &text(&go), &text(&seen)],
            ),
            ExternalTarget::Conflict {
                path: f.path.clone(),
                snapshot: state.snapshot.clone(),
            },
        )
        .await;
    assert_eq!(merge.record.status, OperationStatus::Failed);
    assert!(
        merge.record.message.contains("add the option that makes it wait"),
        "{}",
        merge.record.message
    );
    std::fs::write(&go, "").unwrap();
    let shown = eventually(|| std::fs::read_to_string(&seen).ok()).await;
    assert_eq!(shown, state.selected.unwrap().result.content);
}

/// The time limit of a custom command is five minutes; a person takes as long as they need.
#[cfg(unix)]
#[tokio::test]
async fn a_tool_has_no_time_limit() {
    let f = Fixture::new("file.txt").await;
    let (started, release) = (f.beside("started"), f.beside("release"));
    let script = "echo x > \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.05; done; echo done";
    let tool = f
        .save(tool(
            ExternalToolKind::Terminal,
            script,
            &[&text(&started), &text(&release)],
        ))
        .await;
    let running = f.start(tool, ExternalTarget::Repository {});
    eventually(|| started.exists().then_some(())).await;
    // With the clock stopped, every timer that is due within a day fires at once.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        f.registry.get(&running.operation.id).unwrap().status,
        OperationStatus::Running
    );
    std::fs::write(&release, "").unwrap();
    let finished = running.finish().await;
    assert_eq!(finished.record.status, OperationStatus::Succeeded);
    assert_eq!(finished.output(), "done\n");
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_the_tool_process_tree_before_releasing_the_request() {
    let f = Fixture::new("file.txt").await;
    let marker = f.beside("child");
    let tool = f.save(tool(ExternalToolKind::Terminal, TREE, &[&text(&marker)])).await;
    let running = f.start(tool, ExternalTarget::Repository {});
    let pid: i32 = eventually(|| {
        std::fs::read_to_string(&marker)
            .ok()
            .and_then(|content| content.trim().parse().ok())
    })
    .await;
    assert_ne!(process_state(pid), "gone");
    f.registry.cancel(1, &running.operation.id);
    let finished = running.finish().await;
    let outcome = finished.outcome.unwrap();
    assert!(!outcome.succeeded);
    assert_eq!(outcome.message, "The tool was stopped.");
    // The child ignored the request to stop: it was killed with the rest of the tool's processes.
    eventually(|| matches!(process_state(pid).as_str(), "Z" | "gone").then_some(())).await;
}

#[test]
fn fuzzes_tool_substitutions_as_literal_single_pass_data_including_shell_punctuation_and_unicode() {
    let fragments = [
        " ",
        "'",
        "\"",
        "\n",
        "$HOME",
        "$(false)",
        "`false`",
        "${input:1}",
        "Café 日本",
        "\\",
        ";",
        "--option",
    ];
    for index in 0..240 {
        let value = format!(
            "{}{}-{index}",
            fragments[index % fragments.len()],
            fragments[(index * 7 + 3) % fragments.len()]
        );
        assert_eq!(
            expand_tool_arguments(
                ExternalToolKind::Editor,
                &["$LOCAL".to_owned(), "--line=$LINE".to_owned()],
                &[("LOCAL", &value), ("LINE", "4")],
            )
            .unwrap(),
            [value.clone(), "--line=4".to_owned()]
        );
    }
}

#[test]
fn a_copy_is_named_like_the_file_without_control_characters() {
    for (path, name) in [
        ("src/main.rs", "main.rs"),
        ("naïve – 日本 'x' $(y).txt", "naïve – 日本 'x' $(y).txt"),
        ("dir/one\ntwo\r\n.txt", "one_two__.txt"),
        ("\u{1b}]0;title\u{7}.c", "_]0;title_.c"),
        ("a\tb\u{7f}\u{9b}2J\u{2028}\u{2029}", "a_b__2J__"),
        ("\n", "_"),
    ] {
        assert_eq!(copy_name(path), name);
    }
}

#[test]
fn requests_and_targets_are_checked_as_the_contract_checks_them() {
    let repository = format!("repo-{}", "a".repeat(64));
    let selection = json!({
        "id": "123e4567-e89b-42d3-a456-426614174000",
        "revision": "123e4567-e89b-42d3-a456-426614174001",
    });
    let commit = "c".repeat(40);
    let snapshot = "d".repeat(64);
    let accepted = [
        json!({ "kind": "repository" }),
        json!({ "kind": "working", "path": "src/a file.txt" }),
        json!({ "kind": "working", "path": "a", "area": "staged", "line": 10_000_000 }),
        json!({ "kind": "working", "path": "-n", "area": "untracked", "line": 1 }),
        json!({ "kind": "revision", "path": "a/b", "commitId": commit }),
        json!({ "kind": "revision", "path": "ä\n", "commitId": "e".repeat(64), "line": 7 }),
        json!({ "kind": "conflict", "path": "a".repeat(4096), "snapshot": snapshot }),
    ];
    for target in &accepted {
        let parsed: ExternalTarget = serde_json::from_value(target.clone()).unwrap();
        assert_eq!(parsed.validate(), Ok(()), "{target}");
        // What the schema fills in is filled in here too, and nothing else is added.
        let written = sample("externalTargetSchema", &parsed);
        for (key, value) in target.as_object().unwrap() {
            assert_eq!(&written[key], value);
        }
        let request: ExternalToolRun = serde_json::from_value(json!({
            "repositoryId": repository,
            "tool": selection,
            "target": target,
        }))
        .unwrap();
        assert_eq!(request.validate(), Ok(()));
        sample("externalToolRunSchema", &request);
    }
    assert_eq!(
        serde_json::from_value::<ExternalTarget>(json!({ "kind": "working", "path": "a" })).unwrap(),
        ExternalTarget::Working {
            path: "a".to_owned(),
            area: ExternalWorkingArea::Unstaged,
            line: 1
        }
    );

    // Refused by the shape.
    for target in [
        json!({ "kind": "repository", "path": "a" }),
        json!({ "kind": "working", "path": "a", "commitId": commit }),
        json!({ "kind": "working", "path": "a", "area": "ignored" }),
        json!({ "kind": "working", "path": "a", "area": null }),
        json!({ "kind": "working", "path": "a", "line": null }),
        json!({ "kind": "working", "path": "a", "line": -1 }),
        json!({ "kind": "working", "path": "a", "line": 1.5 }),
        json!({ "kind": "revision", "path": "a" }),
        json!({ "kind": "conflict", "path": "a" }),
        json!({ "kind": "conflict", "path": "a", "snapshot": snapshot, "line": 1 }),
        json!({ "kind": "terminal" }),
        json!({ "path": "a" }),
    ] {
        assert!(
            serde_json::from_value::<ExternalTarget>(target.clone()).is_err(),
            "{target}"
        );
    }
    // Refused by a bound.
    for target in [
        json!({ "kind": "working", "path": "" }),
        json!({ "kind": "working", "path": "/etc/passwd" }),
        json!({ "kind": "working", "path": "a/../b" }),
        json!({ "kind": "working", "path": "./a" }),
        json!({ "kind": "working", "path": "a//b" }),
        json!({ "kind": "working", "path": "a/" }),
        json!({ "kind": "working", "path": "a\\b" }),
        json!({ "kind": "working", "path": "a\u{0}b" }),
        json!({ "kind": "working", "path": "a".repeat(4097) }),
        json!({ "kind": "working", "path": "a", "line": 0 }),
        json!({ "kind": "working", "path": "a", "line": 10_000_001 }),
        json!({ "kind": "revision", "path": "a", "commitId": "c".repeat(39) }),
        json!({ "kind": "revision", "path": "a", "commitId": "C".repeat(40) }),
        json!({ "kind": "revision", "path": "a", "commitId": "c".repeat(50) }),
        json!({ "kind": "conflict", "path": "a", "snapshot": "d".repeat(40) }),
    ] {
        let parsed: ExternalTarget = serde_json::from_value(target.clone()).unwrap();
        assert!(parsed.validate().is_err(), "{target}");
    }
    // The limit of a path is in code points: 4,096 characters outside the basic plane fit.
    let astral: ExternalTarget =
        serde_json::from_value(json!({ "kind": "working", "path": "😀".repeat(4096) })).unwrap();
    assert_eq!(astral.validate(), Ok(()));
    sample("externalTargetSchema", &astral);

    for request in [
        json!({ "repositoryId": "repo-1", "tool": selection, "target": { "kind": "repository" } }),
        json!({ "repositoryId": repository, "tool": { "id": "1", "revision": "2" }, "target": { "kind": "repository" } }),
    ] {
        let parsed: ExternalToolRun = serde_json::from_value(request.clone()).unwrap();
        assert!(parsed.validate().is_err(), "{request}");
    }
    assert!(serde_json::from_value::<ExternalToolRun>(json!({
        "repositoryId": repository,
        "tool": selection,
        "target": { "kind": "repository" },
        "args": ["-rf"],
    }))
    .is_err());
}
