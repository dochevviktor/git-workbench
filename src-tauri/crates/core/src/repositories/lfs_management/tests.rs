use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::error::ErrorCode;
use crate::repositories::lfs::fixtures::{
    command_error, installed_lfs_runner, sample_operation, succeed, FakeLfs, Handle,
};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const ENDPOINTS: &str = "git-lfs/3.8.0 (test)\ngit version 2.55.0\n\n\
    Endpoint=https://user:secret@lfs.example.test/one/info/lfs (auth=basic)\n\
    Endpoint (mirror)=https://lfs.example.test/two/info/lfs (auth=none)\n\
    LocalWorkingDir=/work\n";
const PATTERNS: &str = r#"{"patterns":[
    {"pattern":"*.bin","source":".gitattributes","lockable":false,"tracked":true,"extra":1},
    {"pattern":"*.lock","source":".gitattributes","lockable":true,"tracked":false},
    {"pattern":"*.off","source":".gitattributes","lockable":false,"tracked":false}
]}"#;
const HELP: &str = "Options:\n\n--prune:\n--refetch:\n  Also fetch objects that are already present locally.\n";

fn repository_id() -> String {
    format!("repo-{}", "4".repeat(64))
}

fn expected(error: &Error) -> (ErrorCode, &str) {
    let error = error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected failure, not {error:?}"));
    (error.code, &error.message)
}

/// Answers the local commands of a working installation; `None` for a server command.
fn local_answer(args: &[String]) -> Option<Result<CommandResult>> {
    match args[0].as_str() {
        "version" => Some(succeed("git-lfs/3.8.0 (test)\n")),
        "env" => Some(succeed(ENDPOINTS)),
        "fetch" if args.get(1).is_some_and(|argument| argument == "-h") => Some(succeed(HELP)),
        "track" if args.get(1).is_some_and(|argument| argument == "--json") => Some(succeed(PATTERNS)),
        _ => None,
    }
}

fn fake(repository: &TempRepo, server: impl Fn(&[String]) -> Result<CommandResult> + Send + Sync + 'static) -> FakeLfs {
    FakeLfs::new(repository, move |args, _| {
        local_answer(args).unwrap_or_else(|| server(args))
    })
}

fn no_server(repository: &TempRepo) -> FakeLfs {
    fake(repository, |args| panic!("an unexpected LFS command: {args:?}"))
}

async fn repository() -> TempRepo {
    let repository = TempRepo::init().await;
    repository.write(".gitattributes", "*.bin filter=lfs diff=lfs merge=lfs -text\n");
    repository.write("sample.bin", "content");
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "--quiet", "-m", "baseline"]).await;
    repository
        .git(&["remote", "add", "origin", "https://user:secret@example.test/one.git"])
        .await;
    repository
        .git(&["remote", "add", "mirror", "https://example.test/two.git"])
        .await;
    repository
}

async fn context(runner: &dyn GitRun, repository: &TempRepo) -> LfsContext {
    read_lfs_context(runner, &repository.path, &repository_id())
        .await
        .unwrap()
}

async fn act(runner: &FakeLfs, repository: &TempRepo, action: LfsAction, handle: &Handle) -> Result<OperationOutcome> {
    let request = LfsOperationRequest {
        id: repository_id(),
        snapshot: context(runner, repository).await.snapshot,
        action,
    };
    apply_lfs_operation(runner, &repository.path, &request, handle).await
}

fn lock_action() -> LfsAction {
    LfsAction::Lock {
        remote: "origin".to_owned(),
        path: "sample.bin".to_owned(),
    }
}

fn unlock_action(lock_id: &str) -> LfsAction {
    LfsAction::Unlock {
        remote: "origin".to_owned(),
        lock_id: lock_id.to_owned(),
        path: "sample.bin".to_owned(),
    }
}

#[tokio::test]
async fn describes_a_repository_without_git_lfs() {
    let repository = TempRepo::init().await;
    let runner = FakeLfs::new(&repository, |_, _| Err(GitError::Spawn.into()));
    let empty = context(&runner, &repository).await;
    assert!(!empty.available && !empty.supports_refetch);
    assert_eq!((empty.version.as_deref(), empty.head.as_deref()), (None, None));
    assert!(empty.remotes.is_empty() && empty.patterns.is_empty());
    assert_eq!(empty.default_remote, None);
    sample("lfsContextSchema", &empty);
    assert_eq!(
        runner.lfs_calls(),
        [git_args!["version"]],
        "nothing else asks an absent tool"
    );
}

#[tokio::test]
async fn describes_remotes_rules_and_the_tool_without_credentials() {
    let repository = repository().await;
    let runner = no_server(&repository);
    let value = context(&runner, &repository).await;
    assert!(value.available && value.supports_refetch);
    assert_eq!(value.version.as_deref(), Some("3.8.0"));
    assert_eq!(value.head, Some(repository.head().await));
    assert_eq!(value.default_remote.as_deref(), Some("origin"));
    let remote = |name: &str| value.remotes.iter().find(|remote| remote.name == name).unwrap();
    assert_eq!(
        remote("origin").endpoint.as_deref(),
        Some("https://<redacted>@lfs.example.test/one/info/lfs")
    );
    assert_eq!(remote("origin").url, "https://<redacted>@example.test/one.git");
    assert_eq!(remote("origin").push_url, "https://<redacted>@example.test/one.git");
    assert_eq!(
        remote("mirror").endpoint.as_deref(),
        Some("https://lfs.example.test/two/info/lfs")
    );
    let rules: Vec<(&str, bool)> = value
        .patterns
        .iter()
        .map(|item| (item.pattern.as_str(), item.lockable))
        .collect();
    assert_eq!(rules, [("*.bin", false), ("*.lock", true)]);
    let serialized = sample("lfsContextSchema", &value);
    assert!(!serialized.to_string().contains("secret"));
    assert_eq!(context(&runner, &repository).await, value, "reading is repeatable");
}

#[tokio::test]
async fn push_destinations_follow_the_precedence_of_git_lfs() {
    let repository = repository().await;
    let runner = no_server(&repository);
    let push_url = || async {
        let value = context(&runner, &repository).await;
        value
            .remotes
            .into_iter()
            .find(|remote| remote.name == "mirror")
            .unwrap()
            .push_url
    };
    let configure = |key: &'static str, value: &'static str| {
        let repository = &repository;
        async move {
            repository.git(&["config", key, value]).await;
        }
    };
    configure("remote.mirror.pushurl", "https://example.test/push.git").await;
    assert_eq!(push_url().await, "https://example.test/push.git");
    repository.write(
        ".lfsconfig",
        "[remote \"mirror\"]\n\tlfsurl = https://file.test/lfsurl\n",
    );
    assert_eq!(push_url().await, "https://file.test/lfsurl");
    configure("remote.mirror.lfspushurl", "https://example.test/lfspushurl").await;
    assert_eq!(push_url().await, "https://example.test/lfspushurl");
    repository.write(".lfsconfig", "[lfs]\n\turl = https://file.test/url\n");
    assert_eq!(push_url().await, "https://file.test/url");
    configure("lfs.url", "https://example.test/url").await;
    assert_eq!(push_url().await, "https://example.test/url");
    repository.write(".lfsconfig", "[lfs]\n\tpushurl = https://file.test/pushurl\n");
    assert_eq!(push_url().await, "https://file.test/pushurl");
    configure("lfs.pushurl", "https://example.test/pushurl").await;
    assert_eq!(push_url().await, "https://example.test/pushurl");
}

#[tokio::test]
async fn chooses_the_default_remote() {
    let repository = TempRepo::with_commit().await;
    let resolve = |selected: Option<&'static str>| {
        let repository = &repository;
        async move { resolve_lfs_remote(&*repository.runner, &repository.path, selected).await }
    };
    let error = resolve(None).await.unwrap_err();
    let missing = (
        ErrorCode::Unavailable,
        "Configure a remote to retrieve the missing LFS payload.",
    );
    assert_eq!(expected(&error), missing);
    for name in ["alpha", "beta"] {
        repository
            .git(&["remote", "add", name, "https://example.test/x.git"])
            .await;
    }
    assert_eq!(resolve(None).await.unwrap(), "alpha");
    repository
        .git(&["remote", "add", "origin", "https://example.test/x.git"])
        .await;
    assert_eq!(resolve(None).await.unwrap(), "origin");
    repository.git(&["config", "branch.main.remote", "beta"]).await;
    assert_eq!(resolve(None).await.unwrap(), "beta");
    repository.git(&["config", "remote.lfsdefault", "unknown"]).await;
    assert_eq!(resolve(None).await.unwrap(), "beta");
    repository.git(&["config", "remote.lfsdefault", "alpha"]).await;
    assert_eq!(resolve(None).await.unwrap(), "alpha");
    assert_eq!(resolve(Some("origin")).await.unwrap(), "origin");
    assert_eq!(expected(&resolve(Some("gamma")).await.unwrap_err()), missing);
}

#[tokio::test]
async fn the_snapshot_covers_what_an_action_depends_on() {
    let repository = repository().await;
    let runner = no_server(&repository);
    let mut seen = vec![context(&runner, &repository).await.snapshot];
    repository.git(&["config", "lfs.concurrenttransfers", "2"]).await;
    seen.push(context(&runner, &repository).await.snapshot);
    repository.write(".gitattributes", "*.bin filter=lfs\n# note\n");
    seen.push(context(&runner, &repository).await.snapshot);
    repository.git(&["add", ".gitattributes"]).await;
    seen.push(context(&runner, &repository).await.snapshot);
    repository.write(".lfsconfig", "[lfs]\n");
    seen.push(context(&runner, &repository).await.snapshot);
    repository
        .git(&["commit", "--quiet", "--allow-empty", "-m", "next"])
        .await;
    seen.push(context(&runner, &repository).await.snapshot);
    let distinct: std::collections::HashSet<&String> = seen.iter().collect();
    assert_eq!(distinct.len(), seen.len());
}

#[tokio::test]
async fn refuses_configuration_it_cannot_review() {
    let repository = repository().await;
    let runner = no_server(&repository);
    let failure = || async {
        read_lfs_context(&runner, &repository.path, &repository_id())
            .await
            .unwrap_err()
    };
    const ATTRIBUTES: (ErrorCode, &str) = (
        ErrorCode::Unavailable,
        "The root .gitattributes must be a regular file smaller than 1 MiB.",
    );
    const CONFIG: (ErrorCode, &str) = (
        ErrorCode::Unavailable,
        "The LFS configuration must be a regular file smaller than 64 KiB.",
    );
    repository.write(".lfsconfig", "#".repeat(65_537));
    assert_eq!(expected(&failure().await), CONFIG);
    std::fs::remove_file(repository.path.join(".lfsconfig")).unwrap();
    repository.write(".gitattributes", "#".repeat(1024 * 1024 + 1));
    assert_eq!(expected(&failure().await), ATTRIBUTES);
    #[cfg(unix)]
    {
        let external = repository.sibling("attributes");
        std::fs::write(&external, "retained\n").unwrap();
        let attributes = repository.path.join(".gitattributes");
        std::fs::remove_file(&attributes).unwrap();
        std::os::unix::fs::symlink(&external, &attributes).unwrap();
        assert_eq!(expected(&failure().await), ATTRIBUTES);
        std::fs::remove_file(&attributes).unwrap();
        assert_eq!(std::fs::read(&external).unwrap(), b"retained\n");
    }
    #[cfg(not(unix))]
    std::fs::remove_file(repository.path.join(".gitattributes")).unwrap();

    let config = (2..=100)
        .map(|index| format!("[remote \"r{index}\"]\n\turl = https://example.test/{index}\n"))
        .collect::<String>();
    let path = repository.git_dir().join("config");
    let original = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{original}{config}")).unwrap();
    assert_eq!(
        expected(&failure().await),
        (ErrorCode::Unavailable, "LFS management supports up to 100 remotes.")
    );
}

#[tokio::test]
async fn values_the_contract_refuses_are_internal_failures() {
    let repository = repository().await;
    for output in [
        r#"{"patterns":[{"pattern":"!*.bin","source":"a","lockable":true,"tracked":true}]}"#,
        r#"{"patterns":[{"pattern":"*.bin","source":"a","lockable":true}]}"#,
        "not json",
    ] {
        let runner = FakeLfs::new(&repository, move |args, _| match args[0].as_str() {
            "track" => succeed(output),
            _ => local_answer(args).unwrap(),
        });
        let error = read_lfs_context(&runner, &repository.path, &repository_id())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Internal(_) | Error::Json(_)), "{output}");
    }
}

#[test]
fn reads_endpoints_by_remote_name() {
    let endpoints = parse_endpoints(&ENDPOINTS.replace('\n', "\r\n"), Some("origin"));
    assert_eq!(endpoints.len(), 2);
    assert_eq!(endpoints["origin"], "https://<redacted>@lfs.example.test/one/info/lfs");
    assert_eq!(endpoints["mirror"], "https://lfs.example.test/two/info/lfs");
    let named = "Endpoint=https://a (auth=none)\nEndpoint (origin)=https://b (auth=none)\n";
    assert_eq!(parse_endpoints(named, Some("origin"))["origin"], "https://b");
    assert!(parse_endpoints("Endpoint=https://a (auth=none)\n", None).is_empty());
}

#[test]
fn reads_the_last_progress_record() {
    for (content, percent) in [
        ("", None),
        ("download 1/1 5/10", None),
        ("checkout 1/1 5/10 a.bin\n", None),
        ("download 1/1 5/10 a.bin\n", Some(50)),
        ("download 1/4 10/10 a.bin\nupload 2/4 5/10 b.bin\n", Some(37)),
        (
            "download 1/4 10/10 a.bin\ndownload 3/4 0/0 b.bin\ndownload 4/4 1",
            Some(75),
        ),
        ("download 0/0 0/0 a.bin\n", Some(0)),
        ("download 0/2 0/10 a.bin\n", Some(0)),
        ("download 3/2 10/10 a.bin\n", Some(100)),
        ("download 99999999999999999999999/1 1/1 \u{fffd}.bin\n", Some(100)),
    ] {
        assert_eq!(parse_transfer_progress(content), percent, "{content:?}");
    }
    let directory = crate::testing::temporary_directory("workbench-lfs-progress-");
    let path = directory.path().join("progress");
    assert_eq!(read_transfer_progress(&path), None);
    let mut content = "download 1/1 10/100 a.bin\n".repeat(1_000);
    content.push_str("download 1/1 25/100 a.bin\n");
    std::fs::write(&path, content).unwrap();
    assert_eq!(read_transfer_progress(&path), Some(25));
}

/// Writes progress the way Git LFS does, then ends after a while.
struct Transfer;

#[async_trait::async_trait]
impl GitRun for Transfer {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let hooks = Path::new(args[1].strip_prefix("core.hooksPath=").unwrap());
        assert_eq!(args[0], "-c");
        assert_eq!(std::fs::read_dir(hooks).unwrap().count(), 0, "no hook can run");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(hooks).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let (_, path) = options.env.iter().find(|(name, _)| name == "GIT_LFS_PROGRESS").unwrap();
        std::fs::write(path, "upload 1/2 5/10 a.bin\n").unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(path, "upload 1/2 5/10 a.bin\nupload 2/2 5/10 b.bin\n").unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        succeed("")
    }

    async fn version(&self) -> Result<crate::git::GitVersion> {
        unreachable!("not asked for")
    }
}

#[tokio::test]
async fn a_transfer_reports_progress_until_it_ends() {
    let handle = Handle::new();
    run_lfs_transfer(
        &Transfer,
        Path::new("/fixture"),
        TransferDirection::Upload,
        git_args!["lfs", "push", "origin", "HEAD"],
        &handle,
        TransferExtra::default(),
    )
    .await
    .unwrap();
    let reported = handle.reported();
    assert!(reported
        .iter()
        .all(|progress| progress.phase == "Uploading LFS objects"));
    assert_eq!(reported[0].percent, None);
    let percents = handle.percents();
    assert_eq!((percents.first(), percents.last()), (Some(&25), Some(&75)));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(handle.reported().len(), reported.len());
}

const LOCKS_JSON: &str = r#"{
    "ours":[{"id":"100","path":"sample.bin","locked_at":"2026-01-02T03:04:05Z","owner":{"name":"alice"}}],
    "theirs":[
        {"id":"102","path":"zeta.bin","locked_at":"2026-01-02T03:04:05Z"},
        {"id":"101","path":"art/long name.bin","locked_at":"2026-01-02T03:04:05Z","owner":{"name":"Zoë"}}
    ]}"#;
const LOCKS_TABLE: &str =
    "  art/long name.bin\tZoë \tID:101\nO sample.bin       \talice\tID:100\n  zeta.bin         \t     \tID:102\n";

fn lock_answer(table: &str, listing: &str, args: &[String]) -> Result<CommandResult> {
    assert_eq!((args[0].as_str(), args[1].as_str()), ("locks", "--verify"));
    succeed(if args.iter().any(|argument| argument == "--json") {
        listing
    } else {
        table
    })
}

#[tokio::test]
async fn lists_locks_only_when_both_reads_agree() {
    let repository = repository().await;
    let runner = fake(&repository, |args| lock_answer(LOCKS_TABLE, LOCKS_JSON, args));
    let handle = Handle::new();
    let locks = read_lfs_locks(&runner, &repository.path, "origin", &handle)
        .await
        .unwrap();
    let rows: Vec<(&str, &str, bool)> = locks
        .locks
        .iter()
        .map(|lock| (lock.id.as_str(), lock.owner.as_str(), lock.ours))
        .collect();
    assert_eq!(
        rows,
        [("100", "alice", true), ("102", "Unknown", false), ("101", "Zoë", false)]
    );
    assert!(!locks.truncated);
    sample("lfsLocksSchema", &locks);
    assert_eq!(
        runner.lfs_calls(),
        [
            git_args!["locks", "--verify", "--limit=1000", "--remote=origin"],
            git_args!["locks", "--verify", "--json", "--limit=1000", "--remote=origin"]
        ]
    );
    for (_, options) in runner.calls() {
        assert_eq!(options.authentication, AuthPolicy::Prompt);
        assert_eq!(options.timeout_ms, Some(120_000));
    }

    let windows = fake(&repository, |args| {
        lock_answer(&LOCKS_TABLE.replace('\n', "\r\n"), LOCKS_JSON, args)
    });
    assert!(read_lfs_locks(&windows, &repository.path, "origin", &handle)
        .await
        .is_ok());

    let empty = fake(&repository, |args| lock_answer("", r#"{"ours":null}"#, args));
    let none = read_lfs_locks(&empty, &repository.path, "origin", &handle)
        .await
        .unwrap();
    assert!(none.locks.is_empty());
    sample("lfsLocksSchema", &none);

    let stolen = fake(&repository, |args| {
        lock_answer(&LOCKS_TABLE.replace("O ", "  "), LOCKS_JSON, args)
    });
    let error = read_lfs_locks(&stolen, &repository.path, "origin", &handle)
        .await
        .unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::OperationFailed,
            "LFS locks changed while verifying ownership. Refresh the lock list."
        )
    );

    let hostile = fake(&repository, |args| {
        let listing = r#"{"ours":[{"id":"1","path":"../outside","locked_at":""}]}"#;
        lock_answer("O ../outside\t\tID:1\n", listing, args)
    });
    let error = read_lfs_locks(&hostile, &repository.path, "origin", &handle)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Internal(_)));
}

#[tokio::test]
async fn marks_a_full_lock_list_as_truncated() {
    let repository = repository().await;
    let entry = |index: usize| (format!("{index:04}.bin"), index);
    let listing: Vec<_> = (0..1_000)
        .map(entry)
        .map(|(path, id)| json!({ "id": id.to_string(), "path": path, "locked_at": "", "owner": { "name": "bob" } }))
        .collect();
    let listing = json!({ "ours": null, "theirs": listing }).to_string();
    let table: String = (0..1_000)
        .map(entry)
        .map(|(path, id)| format!("  {path}\tbob\tID:{id}\n"))
        .collect();
    let runner = fake(&repository, move |args| lock_answer(&table, &listing, args));
    let locks = read_lfs_locks(&runner, &repository.path, "origin", &Handle::new())
        .await
        .unwrap();
    assert!(locks.truncated);
    assert_eq!(locks.locks.len(), 1_000);
    sample("lfsLocksSchema", &locks);
}

#[tokio::test]
async fn refuses_actions_that_were_not_reviewed_or_cannot_run() {
    let repository = repository().await;
    let runner = no_server(&repository);
    let handle = Handle::new();
    let fetch = |remote: &str, refetch| LfsAction::Fetch {
        remote: remote.to_owned(),
        refetch,
    };
    let stale = LfsOperationRequest {
        id: repository_id(),
        snapshot: "0".repeat(64),
        action: fetch("origin", None),
    };
    let error = apply_lfs_operation(&runner, &repository.path, &stale, &handle)
        .await
        .unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::StaleSnapshot,
            "LFS settings or the checkout changed. Refresh and review the action again."
        )
    );
    let error = act(&runner, &repository, fetch("upstream", None), &handle)
        .await
        .unwrap_err();
    assert_eq!(
        expected(&error),
        (ErrorCode::InvalidRequest, "Choose a configured remote.")
    );
    let untrack = LfsAction::Untrack {
        pattern: "*.psd".to_owned(),
    };
    let error = act(&runner, &repository, untrack, &handle).await.unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::InvalidRequest,
            "Only a pattern from the root .gitattributes can be removed here."
        )
    );
    let absent = FakeLfs::new(&repository, |_, _| Err(GitError::Spawn.into()));
    let error = act(&absent, &repository, fetch("origin", None), &handle)
        .await
        .unwrap_err();
    assert_eq!(
        expected(&error),
        (ErrorCode::Unavailable, "Install Git LFS to use this action.")
    );
    let old = FakeLfs::new(&repository, |args, _| match args[0].as_str() {
        "fetch" => succeed("--prune:\n"),
        _ => local_answer(args).unwrap(),
    });
    let error = act(&old, &repository, fetch("origin", Some(true)), &handle)
        .await
        .unwrap_err();
    assert_eq!(expected(&error).0, ErrorCode::Unavailable);
    assert!(error.to_string().contains("does not support"));

    let unborn = TempRepo::init().await;
    unborn
        .git(&["remote", "add", "origin", "https://example.test/x.git"])
        .await;
    let push = LfsAction::Push {
        remote: "origin".to_owned(),
    };
    let error = act(&no_server(&unborn), &unborn, push, &handle).await.unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::Unavailable,
            "Create a commit before transferring LFS objects."
        )
    );
    assert!(handle.reported().is_empty());
}

#[tokio::test]
async fn transfers_exactly_the_reviewed_commit() {
    let repository = repository().await;
    let runner = fake(&repository, |_| succeed(""));
    let handle = Handle::new();
    let head = repository.head().await;
    let transfer = |action| act(&runner, &repository, action, &handle);
    let last = || runner.calls().pop().unwrap().0.split_off(2);
    let outcome = transfer(LfsAction::Fetch {
        remote: "origin".to_owned(),
        refetch: Some(true),
    })
    .await
    .unwrap();
    assert_eq!(outcome.message, "LFS objects downloaded. The checkout is unchanged.");
    assert_eq!(
        last(),
        git_args![
            "-c",
            "lfs.fetchrecentalways=false",
            "lfs",
            "fetch",
            "--include=",
            "--exclude=",
            "--refetch",
            "origin",
            head.as_str()
        ]
    );
    transfer(LfsAction::Fetch {
        remote: "origin".to_owned(),
        refetch: Some(false),
    })
    .await
    .unwrap();
    assert!(!last().contains(&"--refetch".to_owned()));
    let outcome = transfer(LfsAction::Push {
        remote: "mirror".to_owned(),
    })
    .await
    .unwrap();
    assert_eq!(outcome.message, "LFS objects uploaded. Git references are unchanged.");
    assert_eq!(last(), git_args!["lfs", "push", "mirror", head]);
}

#[tokio::test]
async fn the_progress_phase_follows_the_action_and_not_a_remote_named_push() {
    let repository = repository().await;
    for remote in ["push", "fetch"] {
        repository
            .git(&["remote", "add", remote, "https://example.test/x.git"])
            .await;
    }
    let runner = fake(&repository, |_| succeed(""));
    let phases = |action| async {
        let handle = Handle::new();
        act(&runner, &repository, action, &handle).await.unwrap();
        handle
            .reported()
            .into_iter()
            .map(|progress| progress.phase)
            .collect::<Vec<_>>()
    };
    let fetch = LfsAction::Fetch {
        remote: "push".to_owned(),
        refetch: None,
    };
    assert_eq!(phases(fetch).await, ["Downloading LFS objects"]);
    let push = LfsAction::Push {
        remote: "fetch".to_owned(),
    };
    assert_eq!(phases(push).await, ["Uploading LFS objects"]);
}

#[tokio::test]
async fn locks_and_unlocks_only_with_confirmed_ownership() {
    let repository = repository().await;
    let ours = r#"{"ours":[{"id":"100","path":"sample.bin","locked_at":"","owner":{"name":"alice"}}]}"#;
    let theirs = r#"{"theirs":[{"id":"100","path":"sample.bin","locked_at":"","owner":{"name":"bob"}}]}"#;
    let server = |table: &'static str, listing: &'static str| {
        fake(&repository, move |args| match args[0].as_str() {
            "locks" => lock_answer(table, listing, args),
            _ => succeed("{}"),
        })
    };
    let handle = Handle::new();

    let free = server("", "{}");
    let outcome = act(&free, &repository, lock_action(), &handle).await.unwrap();
    assert!(outcome.succeeded);
    assert_eq!(outcome.message, "File locked. Refresh to see current ownership.");
    let lock = git_args!["lock", "--json", "--remote=origin", "--", "sample.bin"];
    assert_eq!(free.lfs_calls().last(), Some(&lock));
    assert_eq!(handle.reported().last().unwrap().phase, "Locking file");
    let error = act(&free, &repository, unlock_action("100"), &handle)
        .await
        .unwrap_err();
    let unconfirmed = (
        ErrorCode::OperationFailed,
        "Only a lock confirmed as yours can be unlocked. Refresh the lock list.",
    );
    assert_eq!(expected(&error), unconfirmed);

    let held = server("O sample.bin\talice\tID:100\n", ours);
    let error = act(&held, &repository, lock_action(), &handle).await.unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::OperationFailed,
            "This file is already locked. Refresh the lock list to see its owner."
        )
    );
    let error = act(&held, &repository, unlock_action("101"), &handle)
        .await
        .unwrap_err();
    assert_eq!(expected(&error), unconfirmed);
    let outcome = act(&held, &repository, unlock_action("100"), &handle).await.unwrap();
    assert_eq!(outcome.message, "File unlocked. Refresh to see current ownership.");
    let unlock = git_args!["unlock", "--json", "--remote=origin", "--id=100"];
    assert_eq!(held.lfs_calls().last(), Some(&unlock));

    let foreign = server("  sample.bin\tbob\tID:100\n", theirs);
    let error = act(&foreign, &repository, unlock_action("100"), &handle)
        .await
        .unwrap_err();
    assert_eq!(expected(&error), unconfirmed);

    let outcome = act(
        &held,
        &repository,
        LfsAction::Locks {
            remote: "origin".to_owned(),
        },
        &handle,
    )
    .await
    .unwrap();
    assert_eq!(outcome.message, "LFS locks refreshed.");
    assert_eq!(outcome.result.as_ref().unwrap().kind, "lfs-locks");
    sample_operation(outcome).await;
}

#[tokio::test]
async fn refuses_to_lock_when_the_destination_moved_during_the_review() {
    let repository = repository().await;
    let config = repository.git_dir().join("config");
    let runner = fake(&repository, move |args| {
        assert_eq!(args[0], "locks", "nothing is locked");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, original.replace("example.test/one", "example.test/other")).unwrap();
        lock_answer("", "{}", args)
    });
    let error = act(&runner, &repository, lock_action(), &Handle::new())
        .await
        .unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::StaleSnapshot,
            "The LFS destination or tracking rules changed. Review the action again."
        )
    );
}

#[tokio::test]
async fn refuses_to_lock_anything_but_a_tracked_working_file() {
    let repository = repository().await;
    let runner = no_server(&repository);
    repository.write("folder/plain.txt", "text");
    let check = |path: &'static str| {
        let (runner, repository) = (&runner, &repository);
        async move { assert_lfs_path(runner, &repository.path, path).await }
    };
    assert!(check("sample.bin").await.is_ok());
    let select = (
        ErrorCode::InvalidRequest,
        "Select a regular working file to lock or unlock.",
    );
    assert_eq!(expected(&check("absent.bin").await.unwrap_err()), select);
    assert_eq!(expected(&check("folder").await.unwrap_err()), select);
    assert_eq!(
        expected(&check("folder/plain.txt").await.unwrap_err()),
        (ErrorCode::InvalidRequest, "This file is not tracked by LFS.")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("sample.bin", repository.path.join("link.bin")).unwrap();
        assert_eq!(expected(&check("link.bin").await.unwrap_err()), select);
        std::fs::create_dir(repository.sibling("outside")).unwrap();
        std::fs::write(repository.sibling("outside/a.bin"), "").unwrap();
        symlink(repository.sibling("outside"), repository.path.join("alias")).unwrap();
        assert_eq!(
            expected(&check("alias/a.bin").await.unwrap_err()),
            (ErrorCode::InvalidRequest, "The file is outside the repository.")
        );
    }
}

#[tokio::test]
async fn a_failed_command_becomes_a_failed_outcome_and_a_cancellation_stays_one() {
    let repository = repository().await;
    let fetch = || LfsAction::Fetch {
        remote: "origin".to_owned(),
        refetch: None,
    };
    let refused = || -> Result<CommandResult> {
        Err(GitError::Command(Box::new(command_error("batch: HTTP 401 secret"))).into())
    };
    let runner = fake(&repository, move |_| refused());
    let outcome = act(&runner, &repository, fetch(), &Handle::new()).await.unwrap();
    assert!(!outcome.succeeded);
    assert_eq!(outcome.failure_reason, Some(FailureReason::Authentication));
    assert_eq!(
        outcome.message,
        "Git LFS: Authentication failed. Check the account, credential helper and LFS permissions, then retry."
    );
    assert_eq!(outcome.output, "");
    sample_operation(outcome).await;

    // Git LFS may die with an ordinary failure while it is being stopped.
    let handle = Arc::new(Handle::new());
    let token = handle.token.clone();
    let runner = fake(&repository, move |_| {
        token.cancel();
        refused()
    });
    let error = act(&runner, &repository, fetch(), &handle).await.unwrap_err();
    assert!(error.is_cancelled());
}

#[tokio::test]
async fn reports_tracking_that_did_not_change_the_rules() {
    let repository = repository().await;
    let ran = Arc::new(AtomicBool::new(false));
    let runner = {
        let ran = Arc::clone(&ran);
        fake(&repository, move |args| {
            assert_eq!(args, git_args!["track", "--not-lockable", "--", "*.psd"]);
            ran.store(true, Ordering::SeqCst);
            succeed("")
        })
    };
    let track = LfsAction::Track {
        pattern: "*.psd".to_owned(),
        lockable: false,
    };
    let error = act(&runner, &repository, track, &Handle::new()).await.unwrap_err();
    assert_eq!(
        expected(&error),
        (
            ErrorCode::OperationFailed,
            "Git LFS did not update this pattern. Check .gitattributes permissions and pattern syntax."
        )
    );
    assert!(ran.load(Ordering::SeqCst));
}

#[test]
fn classifies_failures_without_repeating_output() {
    for (output, reason, start) in [
        ("HTTP 403", FailureReason::Authentication, "Authentication failed."),
        (
            "Bad Credentials",
            FailureReason::Authentication,
            "Authentication failed.",
        ),
        ("[404] gone", FailureReason::NotFound, "The LFS server does not have"),
        (
            "Object does-not-exist not found",
            FailureReason::NotFound,
            "The LFS server does not have",
        ),
        (
            "Not Implemented",
            FailureReason::Other,
            "This LFS server does not support",
        ),
        (
            "locking is not supported",
            FailureReason::Other,
            "This LFS server does not support",
        ),
        (
            "Expected OID, got wrong hash",
            FailureReason::Other,
            "The received LFS payload failed",
        ),
        ("something odd", FailureReason::Other, "The LFS operation failed."),
    ] {
        let failure = lfs_failure(&command_error(output));
        assert_eq!(failure.reason, reason, "{output}");
        assert!(failure.message.starts_with(start), "{output}: {}", failure.message);
    }
    let output = "fatal: could not resolve host: example.test";
    let network = lfs_failure(&command_error(output));
    let classified = classify_network_failure(OperationKind::Lfs, output);
    assert_eq!(
        (network.reason, network.message),
        (classified.reason, classified.message)
    );
    assert_eq!(network.reason, FailureReason::Network);
    // Standard output counts too.
    let mut error = command_error("");
    error.stdout = b"missing object".to_vec();
    assert_eq!(lfs_failure(&error).reason, FailureReason::NotFound);
}

#[test]
fn relative_paths_climb_to_the_shared_directory() {
    let relative = |from: &str, to: &str| relative_slash_path(Path::new(from), Path::new(to));
    assert_eq!(relative("/work/repo", "/tmp/a/info"), "../../tmp/a/info");
    assert_eq!(relative("/work/repo", "/work/a/info"), "../a/info");
    assert_eq!(relative("/work", "/work/a/info"), "a/info");
}

#[test]
fn requests_follow_the_contract() {
    let request = |action: serde_json::Value| {
        serde_json::from_value::<LfsOperationRequest>(
            json!({ "id": repository_id(), "snapshot": "a".repeat(64), "action": action }),
        )
    };
    for action in [
        json!({ "kind": "fetch", "remote": "origin" }),
        json!({ "kind": "fetch", "remote": "origin", "refetch": true }),
        json!({ "kind": "push", "remote": "origin" }),
        json!({ "kind": "locks", "remote": "origin" }),
        json!({ "kind": "lock", "remote": "origin", "path": "a/b.bin" }),
        json!({ "kind": "unlock", "remote": "origin", "lockId": "a-1:2._", "path": "a/b.bin" }),
        json!({ "kind": "track", "pattern": "*.bin", "lockable": false }),
        json!({ "kind": "untrack", "pattern": "a b" }),
    ] {
        let parsed = request(action.clone()).unwrap();
        assert!(parsed.validate().is_ok(), "{action}");
        assert_eq!(parsed.action.kind(), action["kind"]);
        assert_eq!(sample("lfsOperationRequestSchema", &parsed)["action"], action);
    }
    for action in [
        json!({ "kind": "prune", "remote": "origin" }),
        json!({ "kind": "fetch", "remote": "origin", "refetch": null }),
        json!({ "kind": "fetch", "remote": "" }),
        json!({ "kind": "fetch", "remote": "--all" }),
        json!({ "kind": "fetch", "remote": "a b" }),
        json!({ "kind": "push", "remote": "origin", "force": true }),
        json!({ "kind": "lock", "remote": "origin", "path": "/a" }),
        json!({ "kind": "lock", "remote": "origin", "path": "a/../b" }),
        json!({ "kind": "lock", "remote": "origin", "path": "a\\b" }),
        json!({ "kind": "lock", "remote": "origin", "path": "a/.GIT/config" }),
        json!({ "kind": "unlock", "remote": "origin", "lockId": "a b", "path": "a" }),
        json!({ "kind": "unlock", "remote": "origin", "path": "a" }),
        json!({ "kind": "track", "pattern": "!a", "lockable": false }),
        json!({ "kind": "track", "pattern": "-a", "lockable": false }),
        json!({ "kind": "track", "pattern": "a\nb", "lockable": false }),
        json!({ "kind": "untrack", "pattern": "a".repeat(1_025) }),
    ] {
        let accepted = request(action.clone()).is_ok_and(|parsed| parsed.validate().is_ok());
        assert!(!accepted, "{action}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn maps_info_attributes_through_an_aliased_temporary_directory() {
    let Some(runner) = installed_lfs_runner("the info attributes test").await else {
        return;
    };
    let repository = repository().await;
    let temporary = repository.sibling("temporary");
    let alias = repository.sibling("temporary-alias");
    std::fs::create_dir(&temporary).unwrap();
    std::os::unix::fs::symlink(&temporary, &alias).unwrap();
    std::fs::create_dir_all(repository.git_dir().join("info")).unwrap();
    std::fs::write(
        repository.git_dir().join("info/attributes"),
        "*.raw filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let patterns = read_patterns(&runner, &repository.path, &alias).await.unwrap();
    let raw = patterns.iter().find(|entry| entry.pattern == "*.raw").unwrap();
    assert_eq!(raw.source, ".git/info/attributes");
    assert!(patterns
        .iter()
        .all(|entry| !entry.pattern.contains("workbench-lfs-inspect-")));
    assert_eq!(
        std::fs::read_dir(&temporary).unwrap().count(),
        0,
        "nothing is left behind"
    );
    sample("lfsContextSchema", &context(&runner, &repository).await);
}
