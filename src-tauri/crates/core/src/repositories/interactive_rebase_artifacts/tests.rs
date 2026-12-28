use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::*;
use crate::clock::now_iso;
use crate::git::{CommandResult, GitVersion};
use crate::repositories::rebase_sequence_editor::tests::harness_editor;
use crate::repositories::rebase_sequence_editor::{shell_quote, SEQUENCE_EDITOR_ARGUMENT};
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, TempRepo};

const FIRST: &str = "123e4567-e89b-42d3-a456-426614174000";
const SECOND: &str = "9b2f0c1e-7d4a-4b6e-8f3a-0c5d6e7f8a9b";

fn backup(id: &str, created_at: &str) -> RepositoryRebaseBackup {
    RepositoryRebaseBackup {
        id: id.to_owned(),
        commit_id: "a".repeat(40),
        branch_name: "main".to_owned(),
        backup_branch: None,
        created_at: created_at.to_owned(),
    }
}

fn root(git_dir: &Path) -> PathBuf {
    git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT)
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn internal(error: &Error) -> String {
    assert!(!error.is_expected(), "{error:?}");
    error.to_string()
}

fn application() -> EditorCommand {
    EditorCommand {
        program: "/opt/git workbench/git-workbench".into(),
        arguments: vec![SEQUENCE_EDITOR_ARGUMENT.into()],
    }
}

/// Writes a backup record by hand, as an earlier run of the application left it.
fn plant(git_dir: &Path, id: &str, document: &str) -> PathBuf {
    let directory = root(git_dir).join(id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("backup.json"), document).unwrap();
    directory
}

fn document(id: &str, created_at: &str) -> Value {
    json!({
        "version": 1,
        "id": id,
        "commitId": "a".repeat(40),
        "branchName": "main",
        "backupBranch": null,
        "createdAt": created_at,
    })
}

#[tokio::test]
async fn creates_a_private_directory_with_the_backup_and_the_messages() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let recorded = RepositoryRebaseBackup {
        backup_branch: Some("rebase-backup/main-123e4567".into()),
        branch_name: "ünï \"q\"".into(),
        ..backup(FIRST, "2026-01-31T12:00:00.000Z")
    };
    let messages = vec![
        "Reworded subject\n\nBody.\n".to_owned(),
        String::new(),
        "ünï 😀".to_owned(),
    ];
    let artifacts = create_interactive_rebase_artifacts_with(git_dir.path(), &recorded, &messages, &application())
        .await
        .unwrap();

    let directory = root(git_dir.path()).join(FIRST);
    let text = |name: &str| directory.join(name).to_str().unwrap().to_owned();
    assert_eq!(
        artifacts,
        InteractiveRebaseArtifacts {
            directory: directory.clone(),
            plan_file: directory.join("plan.json"),
            sequence_editor: format!(
                "'/opt/git workbench/git-workbench' '--git-workbench-rebase-sequence-editor' {}",
                shell_quote(&text("plan.json"))
            ),
            backup_ref: format!("refs/git-workbench/rebase-backup/{FIRST}"),
            message_files: vec![text("message-0.txt"), text("message-1.txt"), text("message-2.txt")],
            message_editor:
                "'/opt/git workbench/git-workbench' '--git-workbench-rebase-sequence-editor' '--append-message'".into(),
        }
    );
    // The plan is written later, by the rebase itself.
    assert_eq!(
        names(&directory),
        ["backup.json", "message-0.txt", "message-1.txt", "message-2.txt"]
    );
    // The same record the original backend wrote.
    assert_eq!(
        std::fs::read_to_string(directory.join("backup.json")).unwrap(),
        format!(
            concat!(
                r#"{{"version":1,"id":"{id}","commitId":"{commit}","branchName":"ünï \"q\"","#,
                r#""backupBranch":"rebase-backup/main-123e4567","createdAt":"2026-01-31T12:00:00.000Z"}}"#
            ),
            id = FIRST,
            commit = "a".repeat(40)
        )
    );
    for (index, message) in messages.iter().enumerate() {
        assert_eq!(
            std::fs::read_to_string(directory.join(format!("message-{index}.txt"))).unwrap(),
            *message
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root(git_dir.path())), 0o700);
        assert_eq!(mode(&directory), 0o700);
        for name in names(&directory) {
            assert_eq!(mode(&directory.join(&name)), 0o600, "{name}");
        }
    }
    assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap(), [recorded]);

    // A second rebase shares the root and gets a directory of its own.
    let other = backup(SECOND, "2026-02-01T08:30:00.000Z");
    let second = create_interactive_rebase_artifacts_with(git_dir.path(), &other, &[], &application())
        .await
        .unwrap();
    assert_eq!(second.directory, root(git_dir.path()).join(SECOND));
    assert!(second.message_files.is_empty());
    assert_eq!(names(&second.directory), ["backup.json"]);
    assert_eq!(
        std::fs::read_to_string(second.directory.join("backup.json")).unwrap(),
        format!(
            r#"{{"version":1,"id":"{SECOND}","commitId":"{}","branchName":"main","backupBranch":null,"createdAt":"2026-02-01T08:30:00.000Z"}}"#,
            "a".repeat(40)
        )
    );
}

#[tokio::test]
async fn names_the_running_program_as_the_editor_by_default() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let artifacts = create_interactive_rebase_artifacts(git_dir.path(), &backup(FIRST, &now_iso()), &["m".to_owned()])
        .await
        .unwrap();
    // In this crate's tests that is the test binary, entered through the editor's test entry.
    let editor = harness_editor().unwrap();
    assert_eq!(
        artifacts.sequence_editor,
        editor.sequence_editor(artifacts.plan_file.to_str().unwrap())
    );
    assert_eq!(artifacts.message_editor, editor.message_editor());
    assert!(artifacts
        .sequence_editor
        .starts_with(&shell_quote(std::env::current_exe().unwrap().to_str().unwrap())));
    assert!(artifacts.sequence_editor.contains(SEQUENCE_EDITOR_ARGUMENT));
}

#[tokio::test]
async fn refuses_to_reuse_or_misplace_a_rebase_directory() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let recorded = backup(FIRST, "2026-01-31T12:00:00.000Z");
    create_interactive_rebase_artifacts_with(git_dir.path(), &recorded, &["first".to_owned()], &application())
        .await
        .unwrap();
    let before = std::fs::read_to_string(root(git_dir.path()).join(FIRST).join("backup.json")).unwrap();

    let again = RepositoryRebaseBackup {
        commit_id: "b".repeat(40),
        ..recorded.clone()
    };
    let error =
        create_interactive_rebase_artifacts_with(git_dir.path(), &again, &["second".to_owned()], &application())
            .await
            .unwrap_err();
    assert!(
        matches!(&error, Error::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root(git_dir.path()).join(FIRST).join("backup.json")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_to_string(root(git_dir.path()).join(FIRST).join("message-0.txt")).unwrap(),
        "first"
    );

    // Something else occupies the root.
    let occupied = temporary_directory("git-workbench-rebase-");
    std::fs::write(root(occupied.path()), "not a directory").unwrap();
    let error = create_interactive_rebase_artifacts_with(occupied.path(), &recorded, &[], &application())
        .await
        .unwrap_err();
    assert_eq!(internal(&error), "Invalid rebase recovery directory.");
    assert_eq!(
        internal(&read_rebase_backups(occupied.path()).await.unwrap_err()),
        "Invalid rebase recovery directory."
    );
    assert_eq!(
        std::fs::read_to_string(root(occupied.path())).unwrap(),
        "not a directory"
    );

    #[cfg(unix)]
    {
        // A link is not followed, wherever it points.
        let linked = temporary_directory("git-workbench-rebase-");
        let elsewhere = temporary_directory("git-workbench-elsewhere-");
        std::os::unix::fs::symlink(elsewhere.path(), root(linked.path())).unwrap();
        let error = create_interactive_rebase_artifacts_with(linked.path(), &recorded, &[], &application())
            .await
            .unwrap_err();
        assert_eq!(internal(&error), "Invalid rebase recovery directory.");
        assert!(names(elsewhere.path()).is_empty());
        assert_eq!(
            internal(&read_rebase_backups(linked.path()).await.unwrap_err()),
            "Invalid rebase recovery directory."
        );
    }

    // A Git directory that does not exist is not created.
    let absent = git_dir.path().join("absent");
    assert!(
        create_interactive_rebase_artifacts_with(&absent, &recorded, &[], &application())
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(!absent.exists());
}

#[tokio::test]
async fn creates_nothing_for_a_backup_that_could_not_be_read_back() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let valid = backup(FIRST, "2026-01-31T12:00:00.000Z");
    let invalid = [
        RepositoryRebaseBackup {
            id: FIRST.to_uppercase(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            id: "../../escape".into(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            id: String::new(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            id: "123e4567-e89b-02d3-a456-426614174000".into(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            commit_id: "HEAD".into(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            branch_name: String::new(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            branch_name: "b".repeat(4_097),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            backup_branch: Some(String::new()),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            created_at: "yesterday".into(),
            ..valid.clone()
        },
        RepositoryRebaseBackup {
            created_at: "2026-01-31T12:00:00+01:00".into(),
            ..valid.clone()
        },
    ];
    for value in &invalid {
        assert!(!value.is_valid() || value.id != value.id.to_lowercase(), "{value:?}");
        let error = create_interactive_rebase_artifacts_with(git_dir.path(), value, &[], &application())
            .await
            .unwrap_err();
        assert_eq!(internal(&error), "Invalid rebase recovery metadata.", "{value:?}");
    }
    assert!(names(git_dir.path()).is_empty());
    assert!(!git_dir.path().parent().unwrap().join("escape").exists());

    // The record of a rebase is written with the clock's own timestamp format.
    assert!(is_utc_datetime(&now_iso()));
    assert!(backup(&uuid::Uuid::new_v4().to_string(), &now_iso()).is_valid());
}

#[tokio::test]
async fn lists_backups_newest_first_and_skips_what_is_not_a_backup() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap(), []);
    assert_eq!(read_rebase_backups(&git_dir.path().join("absent")).await.unwrap(), []);

    let ids = [
        ("00000000-0000-4000-8000-000000000001", "2026-01-01T00:00:00.000Z"),
        ("00000000-0000-4000-8000-000000000002", "2026-03-01T00:00:00.000Z"),
        ("00000000-0000-4000-8000-000000000003", "2026-02-01T00:00:00.000Z"),
        ("00000000-0000-4000-8000-000000000004", "2026-03-01T00:00:00.001Z"),
        ("00000000-0000-4000-8000-000000000005", "2026-03-01T00:00:00Z"),
    ];
    for (id, created_at) in ids {
        plant(git_dir.path(), id, &document(id, created_at).to_string());
    }
    // Not backups: other names, a file with a backup's name, a directory without a record.
    std::fs::create_dir(root(git_dir.path()).join("notes")).unwrap();
    std::fs::write(root(git_dir.path()).join("README.txt"), "").unwrap();
    std::fs::write(
        root(git_dir.path()).join("00000000-0000-4000-8000-00000000000a"),
        "a file",
    )
    .unwrap();
    std::fs::create_dir(root(git_dir.path()).join("00000000-0000-4000-8000-00000000000b")).unwrap();
    std::fs::write(
        root(git_dir.path())
            .join("00000000-0000-4000-8000-00000000000b")
            .join("plan.json"),
        "{}",
    )
    .unwrap();
    // An uppercase directory name is never one of ours, whatever it contains.
    plant(git_dir.path(), "00000000-0000-4000-8000-00000000000C", "not json");
    plant(git_dir.path(), "00000000-0000-4000-8000-00000000000d.bak", "not json");

    let listed = read_rebase_backups(git_dir.path()).await.unwrap();
    assert_eq!(
        listed.iter().map(|backup| backup.id.as_str()).collect::<Vec<_>>(),
        [
            "00000000-0000-4000-8000-000000000005",
            "00000000-0000-4000-8000-000000000004",
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000003",
            "00000000-0000-4000-8000-000000000001",
        ]
    );
    for backup in &listed {
        sample("repositoryRebaseBackupSchema", backup);
    }
}

#[tokio::test]
async fn refuses_the_whole_list_when_one_record_cannot_be_trusted() {
    let valid = document(FIRST, "2026-01-31T12:00:00.000Z");
    let altered = |change: &dyn Fn(&mut Value)| {
        let mut value = valid.clone();
        change(&mut value);
        value.to_string()
    };
    let cases: Vec<(String, &str)> = vec![
        (String::new(), "Invalid rebase recovery metadata."),
        ("{".to_owned(), "Invalid rebase recovery metadata."),
        ("null".to_owned(), "Unsupported rebase recovery metadata."),
        ("[]".to_owned(), "Unsupported rebase recovery metadata."),
        ("1".to_owned(), "Unsupported rebase recovery metadata."),
        (
            altered(&|value| value["version"] = json!(2)),
            "Unsupported rebase recovery metadata.",
        ),
        (
            altered(&|value| value["version"] = json!("1")),
            "Unsupported rebase recovery metadata.",
        ),
        (
            altered(&|value| {
                value.as_object_mut().unwrap().remove("version");
            }),
            "Unsupported rebase recovery metadata.",
        ),
        (
            altered(&|value| value["extra"] = json!(1)),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| {
                value.as_object_mut().unwrap().remove("backupBranch");
            }),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["backupBranch"] = json!("")),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["commitId"] = json!("A".repeat(40))),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["branchName"] = json!(7)),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["createdAt"] = json!("2026-02-30T12:00:00.000Z")),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["id"] = json!("not-a-uuid")),
            "Invalid rebase recovery metadata.",
        ),
        (
            altered(&|value| value["id"] = json!(SECOND)),
            "Invalid rebase recovery identity.",
        ),
        (
            altered(&|value| value["id"] = json!(FIRST.to_uppercase())),
            "Invalid rebase recovery identity.",
        ),
        (
            format!("{}{}", valid, " ".repeat(65_536)),
            "Invalid rebase recovery metadata.",
        ),
    ];
    for (content, expected) in &cases {
        let git_dir = temporary_directory("git-workbench-rebase-");
        // A valid neighbour does not make the list partially readable.
        plant(
            git_dir.path(),
            SECOND,
            &document(SECOND, "2026-01-01T00:00:00.000Z").to_string(),
        );
        let directory = plant(git_dir.path(), FIRST, content);
        let shown: String = content.chars().take(120).collect();
        let error = read_rebase_backups(git_dir.path()).await.unwrap_err();
        assert_eq!(internal(&error), *expected, "{shown}");
        // Nothing acts on a list that cannot be read, and nothing is removed.
        std::fs::write(directory.join("plan.json"), "{}").unwrap();
        assert!(cleanup_interactive_rebase_artifacts(git_dir.path()).await.is_err());
        assert!(directory.join("plan.json").exists());
        assert_eq!(
            std::fs::read_to_string(directory.join("backup.json")).unwrap(),
            *content
        );
    }

    let git_dir = temporary_directory("git-workbench-rebase-");
    // The size limit itself, and a version written as 1.0, are accepted.
    let padded = format!("{}{}", valid, " ".repeat(65_536 - valid.to_string().len()));
    plant(git_dir.path(), FIRST, &padded);
    assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap().len(), 1);
    plant(git_dir.path(), FIRST, &altered(&|value| value["version"] = json!(1.0)));
    assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap().len(), 1);

    // A record that is not a regular file.
    let record = root(git_dir.path()).join(FIRST).join("backup.json");
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    assert_eq!(
        internal(&read_rebase_backups(git_dir.path()).await.unwrap_err()),
        "Invalid rebase recovery metadata."
    );
    #[cfg(unix)]
    {
        std::fs::remove_dir(&record).unwrap();
        let elsewhere = git_dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, valid.to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &record).unwrap();
        assert_eq!(
            internal(&read_rebase_backups(git_dir.path()).await.unwrap_err()),
            "Invalid rebase recovery metadata."
        );
        // A linked directory with a backup's name is skipped like any other non-directory.
        std::fs::remove_dir_all(root(git_dir.path()).join(FIRST)).unwrap();
        let target = plant(git_dir.path(), "target", &valid.to_string());
        std::os::unix::fs::symlink(&target, root(git_dir.path()).join(FIRST)).unwrap();
        assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap(), []);
    }
}

#[tokio::test]
async fn refuses_more_than_a_hundred_backups() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let id = |index: usize| format!("00000000-0000-4000-8000-{index:012x}");
    for index in 0..100 {
        plant(
            git_dir.path(),
            &id(index),
            &document(&id(index), "2026-01-31T12:00:00.000Z").to_string(),
        );
    }
    let listed = read_rebase_backups(git_dir.path()).await.unwrap();
    assert_eq!(listed.len(), 100);
    // Records of the same instant keep the order of their names.
    assert_eq!(listed[0].id, id(0));
    assert_eq!(listed[99].id, id(99));

    plant(
        git_dir.path(),
        &id(100),
        &document(&id(100), "2026-01-31T12:00:00.000Z").to_string(),
    );
    let error = read_rebase_backups(git_dir.path()).await.unwrap_err();
    assert_eq!(
        internal(&error),
        "Too many rebase backups. Review Recovery before continuing."
    );
    // A new rebase is still recorded; the caller decides before it starts one.
    create_interactive_rebase_artifacts_with(
        git_dir.path(),
        &backup(FIRST, "2026-01-31T12:00:00.000Z"),
        &[],
        &application(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn cleanup_removes_the_plan_and_the_messages_and_keeps_the_backup() {
    let git_dir = temporary_directory("git-workbench-rebase-");
    let recorded = backup(FIRST, "2026-01-31T12:00:00.000Z");
    let messages: Vec<String> = (0..12).map(|index| format!("message {index}\n")).collect();
    let artifacts = create_interactive_rebase_artifacts_with(git_dir.path(), &recorded, &messages, &application())
        .await
        .unwrap();
    write_rebase_plan(&artifacts, &SequencePlan::new("noop\n"))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&artifacts.plan_file).unwrap(),
        r#"{"version":1,"todo":"noop\n"}"#
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&artifacts.plan_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Files the application did not write stay.
    for name in [
        "notes.txt",
        "message-x.txt",
        "message-.txt",
        "message-1.txt.bak",
        "xmessage-1.txt",
        "plan.json.bak",
    ] {
        std::fs::write(artifacts.directory.join(name), "keep").unwrap();
    }
    // A directory without a record is not a backup and is left as it is.
    let legacy = root(git_dir.path()).join(SECOND);
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("plan.json"), "{}").unwrap();

    cleanup_interactive_rebase_artifacts(git_dir.path()).await.unwrap();
    assert_eq!(
        names(&artifacts.directory),
        [
            "backup.json",
            "message-.txt",
            "message-1.txt.bak",
            "message-x.txt",
            "notes.txt",
            "plan.json.bak",
            "xmessage-1.txt",
        ]
    );
    assert!(legacy.join("plan.json").exists());
    assert_eq!(read_rebase_backups(git_dir.path()).await.unwrap(), [recorded]);
    // Cleaning up again, or with nothing recorded, is harmless.
    cleanup_interactive_rebase_artifacts(git_dir.path()).await.unwrap();
    cleanup_interactive_rebase_artifacts(&git_dir.path().join("absent"))
        .await
        .unwrap();

    // A plan the editor would refuse is not written.
    let refused = write_rebase_plan(&artifacts, &SequencePlan::new("x".repeat(8 * 1024 * 1024 + 1))).await;
    assert!(refused.is_err());
    assert!(!artifacts.plan_file.exists());
}

/// Records the Git commands of a dismissal.
struct Recorded {
    repository_runner: std::sync::Arc<crate::git::GitRunner>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

#[async_trait]
impl GitRun for Recorded {
    fn executable(&self) -> String {
        self.repository_runner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options.clone()));
        self.repository_runner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.repository_runner.version().await
    }
}

#[tokio::test]
async fn dismissing_a_backup_deletes_its_reference_and_its_directory() {
    let repository = TempRepo::with_commit().await;
    let original = repository.head().await;
    let recorded = RepositoryRebaseBackup {
        commit_id: original.clone(),
        backup_branch: Some("rebase-backup/main-123e4567".into()),
        ..backup(FIRST, &now_iso())
    };
    let kept = RepositoryRebaseBackup {
        commit_id: original.clone(),
        ..backup(SECOND, "2020-01-01T00:00:00.000Z")
    };
    for value in [&recorded, &kept] {
        let artifacts = create_interactive_rebase_artifacts(&repository.git_dir(), value, &["m".to_owned()])
            .await
            .unwrap();
        repository
            .git(&["update-ref", &artifacts.backup_ref, &original, ""])
            .await;
    }
    repository
        .git(&["branch", "--", "rebase-backup/main-123e4567", &original])
        .await;
    sample("repositoryRebaseBackupSchema", &recorded);
    sample("repositoryRebaseBackupSchema", &kept);
    assert_eq!(
        read_rebase_backups(&repository.git_dir()).await.unwrap(),
        [recorded.clone(), kept.clone()]
    );
    // Git is not disturbed by the artifacts, and the backup keeps the commit reachable.
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(
        repository.git(&["rev-parse", &rebase_backup_ref(FIRST)]).await,
        original
    );

    let runner = Recorded {
        repository_runner: repository.runner.clone(),
        calls: Mutex::new(Vec::new()),
    };
    dismiss_rebase_backup(&runner, &repository.path, &repository.git_dir(), FIRST)
        .await
        .unwrap();
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0[0], "for-each-ref");
        assert_eq!(
            calls[1].0,
            [
                "update-ref".to_owned(),
                "-d".to_owned(),
                format!("refs/git-workbench/rebase-backup/{FIRST}"),
                original.clone(),
            ]
        );
        assert_eq!(calls[1].1.cwd, repository.path);
        assert_eq!(calls[1].1.timeout_ms, Some(15_000));
        assert_eq!(calls[1].1.max_output_bytes, Some(65_536));
    }
    assert!(repository
        .try_git(&["rev-parse", "--verify", "--quiet", &rebase_backup_ref(FIRST)])
        .await
        .is_err());
    assert!(!root(&repository.git_dir()).join(FIRST).exists());
    // The other backup and the visible branch remain.
    assert_eq!(
        read_rebase_backups(&repository.git_dir()).await.unwrap(),
        std::slice::from_ref(&kept)
    );
    assert_eq!(
        repository.git(&["rev-parse", &rebase_backup_ref(SECOND)]).await,
        original
    );
    assert_eq!(
        repository.git(&["rev-parse", "rebase-backup/main-123e4567"]).await,
        original
    );

    // Dismissing it again, or something that never existed, changes nothing.
    for id in [FIRST, "../outside", ""] {
        let error = dismiss_rebase_backup(&runner, &repository.path, &repository.git_dir(), id)
            .await
            .unwrap_err();
        assert_eq!(internal(&error), "That rebase backup no longer exists.", "{id:?}");
    }
    assert_eq!(runner.calls.lock().unwrap().len(), 2);

    // A reference that no longer points at the recorded commit is not deleted, and the record stays.
    let moved = repository.commit_file("file.txt", "two\n", "second").await;
    repository
        .git(&["update-ref", &rebase_backup_ref(SECOND), &moved])
        .await;
    let error = dismiss_rebase_backup(&runner, &repository.path, &repository.git_dir(), SECOND)
        .await
        .unwrap_err();
    assert!(error.is_git_command(), "{error:?}");
    assert_eq!(repository.git(&["rev-parse", &rebase_backup_ref(SECOND)]).await, moved);
    assert_eq!(read_rebase_backups(&repository.git_dir()).await.unwrap(), [kept]);
}

#[tokio::test]
async fn an_interactive_rebase_runs_on_the_artifacts_from_start_to_cleanup() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("base.txt", "base\n", "base").await;
    let one = repository.commit_file("one.txt", "one\n", "one").await;
    let two = repository.commit_file("two.txt", "two\n", "two").await;
    let original = repository.head().await;
    let recorded = RepositoryRebaseBackup {
        commit_id: original.clone(),
        ..backup(&uuid::Uuid::new_v4().to_string(), &now_iso())
    };
    let artifacts = create_interactive_rebase_artifacts(
        &repository.git_dir(),
        &recorded,
        &["two, reworded\n".to_owned(), "and one\n".to_owned()],
    )
    .await
    .unwrap();
    repository
        .git(&["update-ref", &artifacts.backup_ref, &original, ""])
        .await;
    let todo = [
        "# Git Workbench writes this reviewed plan.".to_owned(),
        format!("pick {two} two"),
        format!(
            "exec git commit --amend --allow-empty --allow-empty-message --cleanup=verbatim --no-verify --file {}",
            shell_quote(&artifacts.message_files[0])
        ),
        format!("fixup {one} one"),
        format!(
            "exec {} {}",
            artifacts.message_editor,
            shell_quote(&artifacts.message_files[1])
        ),
        String::new(),
    ]
    .join("\n");
    write_rebase_plan(&artifacts, &SequencePlan::new(todo)).await.unwrap();

    let arguments: Vec<String> = [
        "-c",
        "rebase.abbreviateCommands=false",
        "rebase",
        "--interactive",
        "--no-autostash",
        "--no-autosquash",
        "--no-rebase-merges",
        "--no-update-refs",
        "--onto",
        &base,
        &base,
        "main",
    ]
    .iter()
    .map(|value| (*value).to_owned())
    .collect();
    let result = repository
        .runner
        .run(
            &arguments,
            RunOptions::new(&repository.path)
                .timeout_ms(120_000)
                .env("GIT_SEQUENCE_EDITOR", artifacts.sequence_editor.as_str()),
        )
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        repository.git(&["log", "--format=%B", &format!("{base}..main")]).await,
        "two, reworded\n\nand one"
    );
    assert_eq!(
        repository.git(&["show", "--format=", "--name-only", "main"]).await,
        "one.txt\ntwo.txt"
    );

    cleanup_interactive_rebase_artifacts(&repository.git_dir())
        .await
        .unwrap();
    assert_eq!(names(&artifacts.directory), ["backup.json"]);
    // The original history is still there to return to.
    assert_eq!(
        read_rebase_backups(&repository.git_dir()).await.unwrap(),
        std::slice::from_ref(&recorded)
    );
    assert_eq!(repository.git(&["rev-parse", &artifacts.backup_ref]).await, original);
    assert_eq!(
        repository
            .git(&["log", "--format=%s", &format!("{base}..{}", artifacts.backup_ref)])
            .await,
        "two\none"
    );
    dismiss_rebase_backup(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        &recorded.id,
    )
    .await
    .unwrap();
    assert_eq!(read_rebase_backups(&repository.git_dir()).await.unwrap(), []);
}

#[test]
fn validates_a_backup_like_the_contract() {
    for (value, expected) in [
        ("2024-01-01T00:00:00.000Z", true),
        ("2024-01-01T00:00:00Z", true),
        ("2024-01-01T00:00Z", false),
        ("2024-01-01T00:00:00.1Z", true),
        ("2024-01-01T00:00:00.123456789Z", true),
        ("2024-01-01T00:00:00+00:00", false),
        ("2024-01-01T00:00:00", false),
        ("2024-02-30T00:00:00Z", false),
        ("2024-02-29T00:00:00Z", true),
        ("2023-02-29T00:00:00Z", false),
        ("2024-01-01T24:00:00Z", false),
        ("2024-01-01T23:59:60Z", false),
        ("2024-01-01t00:00:00z", false),
        ("2024-01-01 00:00:00Z", false),
        ("2024-01-01T00:00:00.Z", false),
        ("1900-02-29T00:00:00Z", false),
        ("2000-02-29T00:00:00Z", true),
        ("0000-01-01T00:00:00Z", true),
        ("2024-01-01T00:00:00Z\n", false),
        ("+002024-01-01T00:00:00Z", false),
        ("2024-00-10T00:00:00Z", false),
        ("2024-13-10T00:00:00Z", false),
        ("2024-04-31T00:00:00Z", false),
        ("2024-04-30T23:59:59Z", true),
        ("2024-12-31T23:59:59.999Z", true),
        ("2024-01-00T00:00:00Z", false),
        ("2024-01-01T00:60:00Z", false),
        ("2024-01-01T00:00:00.١Z", false),
        ("２０２４-01-01T00:00:00Z", false),
        ("", false),
        ("Z", false),
    ] {
        assert_eq!(is_utc_datetime(value), expected, "{value:?}");
    }

    let valid = backup(FIRST, "2024-01-01T00:00:00.000Z");
    assert!(valid.is_valid());
    for (id, expected) in [
        ("123E4567-E89B-42D3-A456-426614174000", true),
        ("123e4567-e89b-02d3-a456-426614174000", false),
        ("123e4567-e89b-92d3-a456-426614174000", false),
        ("123e4567-e89b-82d3-a456-426614174000", true),
        ("123e4567-e89b-42d3-c456-426614174000", false),
        ("00000000-0000-0000-0000-000000000000", true),
        ("ffffffff-ffff-ffff-ffff-ffffffffffff", true),
        ("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF", false),
        ("123e4567e89b42d3a456426614174000", false),
        ("{123e4567-e89b-42d3-a456-426614174000}", false),
    ] {
        let value = RepositoryRebaseBackup {
            id: id.to_owned(),
            ..valid.clone()
        };
        assert_eq!(value.is_valid(), expected, "{id}");
    }
    let with = |change: &dyn Fn(&mut RepositoryRebaseBackup)| {
        let mut value = valid.clone();
        change(&mut value);
        value.is_valid()
    };
    assert!(with(&|value| value.branch_name = "b".repeat(4_096)));
    assert!(!with(&|value| value.branch_name = "b".repeat(4_097)));
    assert!(!with(&|value| value.branch_name = String::new()));
    assert!(with(
        &|value| value.backup_branch = Some("rebase-backup/main-123e4567".into())
    ));
    assert!(!with(&|value| value.backup_branch = Some(String::new())));
    assert!(!with(&|value| value.backup_branch = Some("b".repeat(4_097))));
    assert!(with(&|value| value.commit_id = "a".repeat(64)));
    assert!(!with(&|value| value.commit_id = "A".repeat(40)));

    // The serialized form, and the keys a reader insists on.
    let serialized = sample("repositoryRebaseBackupSchema", &valid);
    assert_eq!(
        serialized,
        json!({
            "id": FIRST,
            "commitId": "a".repeat(40),
            "branchName": "main",
            "backupBranch": null,
            "createdAt": "2024-01-01T00:00:00.000Z",
        })
    );
    assert_eq!(
        serde_json::from_value::<RepositoryRebaseBackup>(serialized.clone()).unwrap(),
        valid
    );
    let mut missing = serialized.clone();
    missing.as_object_mut().unwrap().remove("backupBranch");
    assert!(serde_json::from_value::<RepositoryRebaseBackup>(missing).is_err());
    let mut extra = serialized;
    extra["version"] = json!(1);
    assert!(serde_json::from_value::<RepositoryRebaseBackup>(extra).is_err());
    assert_eq!(
        rebase_backup_ref(FIRST),
        format!("refs/git-workbench/rebase-backup/{FIRST}")
    );
    assert_eq!(INTERACTIVE_REBASE_ARTIFACT_ROOT, "git-workbench-interactive-rebase");
    assert_eq!(REBASE_PLAN_FILE, "plan.json");
}

#[tokio::test]
async fn dismissing_a_backup_whose_reference_is_gone_removes_the_record() {
    let repository = TempRepo::with_commit().await;
    let recorded = RepositoryRebaseBackup {
        commit_id: repository.head().await,
        ..backup(FIRST, &now_iso())
    };
    create_interactive_rebase_artifacts(&repository.git_dir(), &recorded, &[])
        .await
        .unwrap();
    dismiss_rebase_backup(&*repository.runner, &repository.path, &repository.git_dir(), FIRST)
        .await
        .unwrap();
    assert_eq!(read_rebase_backups(&repository.git_dir()).await.unwrap(), []);
    assert!(!root(&repository.git_dir()).join(FIRST).exists());
}
