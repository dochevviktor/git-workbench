use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::error::GitError;
use crate::git::{CommandResult, GitVersion};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

const HEX: &str = "5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef";

fn pointer(oid: &str) -> RepositoryLfsPointer {
    RepositoryLfsPointer {
        version: POINTER_VERSION.to_owned(),
        oid: oid.to_owned(),
        size: 7,
    }
}

fn object() -> RepositoryLfsPointer {
    pointer(&format!("sha256:{HEX}"))
}

fn object_path(storage: &Path) -> PathBuf {
    storage.join(&HEX[..2]).join(&HEX[2..4]).join(HEX)
}

fn store(storage: &Path) -> PathBuf {
    let path = object_path(storage);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "payload").unwrap();
    path
}

async fn locate(repository: &TempRepo, pointer: &RepositoryLfsPointer) -> Option<LfsPayload> {
    locate_payload(&*repository.runner, &repository.path, pointer)
        .await
        .unwrap()
}

fn found(path: PathBuf) -> Option<LfsPayload> {
    Some(LfsPayload { path, byte_length: 7 })
}

#[test]
fn parses_exactly_a_version_one_pointer() {
    let text = format!("version {POINTER_VERSION}\noid sha256:{HEX}\nsize 32768\n");
    let parsed = parse_lfs_pointer(&text).unwrap();
    assert_eq!(parsed.oid, format!("sha256:{HEX}"));
    assert_eq!(parsed.size, 32_768);
    sample("repositoryLfsPointerSchema", &parsed);
    // Extension fields, any order and leading zeros are accepted.
    let extended = format!("size 007\next-0-name sha256:{HEX}\noid sha256:{HEX}\nversion {POINTER_VERSION}\n");
    assert_eq!(parse_lfs_pointer(&extended).unwrap().size, 7);
    let largest = format!("version {POINTER_VERSION}\noid sha256:{HEX}\nsize 1000000000000\n");
    assert_eq!(parse_lfs_pointer(&largest).unwrap().size, 1_000_000_000_000);
}

#[test]
fn rejects_everything_else() {
    let version = format!("version {POINTER_VERSION}\n");
    let oid = format!("oid sha256:{HEX}\n");
    let filler = format!("{version}{oid}size 1\nx {}\n", "a".repeat(POINTER_LIMIT));
    for content in [
        String::new(),
        "\n".to_owned(),
        "ordinary text\n".to_owned(),
        format!("{version}{oid}size 1"),
        format!("{version}{oid}size 1\n\n"),
        format!("{version}{oid}size 1\r\n"),
        format!("{version}{oid}size  1\n"),
        format!("{version}{oid}size 1 \n"),
        format!("{version}{oid}size\n"),
        format!("{version}{oid}size \n"),
        format!("{version}{oid}size -1\n"),
        format!("{version}{oid}size +1\n"),
        format!("{version}{oid}size 1.0\n"),
        format!("{version}{oid}size 1000000000001\n"),
        format!("{version}{oid}size 99999999999999999999999999\n"),
        format!("{version}{oid}size 1\nsize 1\n"),
        format!("{version}{oid}size 1\nKey value\n"),
        format!("{version}{oid}size 1\n value\n"),
        format!("{version}{oid}"),
        format!("{version}size 1\n"),
        format!("{oid}size 1\n"),
        format!("version https://git-lfs.github.com/spec/v2\n{oid}size 1\n"),
        format!("{version}oid sha256:{}\nsize 1\n", HEX.to_uppercase()),
        format!("{version}oid sha256:{}\nsize 1\n", &HEX[1..]),
        format!("{version}oid sha256:{HEX}0\nsize 1\n"),
        format!("{version}oid sha512:{HEX}\nsize 1\n"),
        format!("{version}oid {HEX}\nsize 1\n"),
        format!("{version}oid sha256:../../{}\nsize 1\n", &HEX[6..]),
        filler,
    ] {
        assert_eq!(parse_lfs_pointer(&content), None, "{content:?}");
    }
}

#[test]
fn containment_compares_whole_components() {
    let root = Path::new("/work/storage");
    assert!(inside(root, root));
    assert!(inside(root, Path::new("/work/storage/a")));
    assert!(inside(root, Path::new("/work/storage/..a")));
    assert!(!inside(root, Path::new("/work/storage-other/a")));
    assert!(!inside(root, Path::new("/work")));
    assert!(inside(Path::new("/"), root));
}

#[tokio::test]
async fn finds_an_object_in_the_default_storage() {
    let repository = TempRepo::init().await;
    assert_eq!(locate(&repository, &object()).await, None, "nothing is stored yet");
    let path = store(&repository.git_dir().join("lfs/objects"));
    assert_eq!(locate(&repository, &object()).await, found(path));
    let other = pointer(&format!("sha256:{}", "0".repeat(64)));
    assert_eq!(locate(&repository, &other).await, None);
}

#[tokio::test]
async fn refuses_an_object_id_that_is_not_64_hex_digits() {
    let repository = TempRepo::init().await;
    let storage = repository.git_dir().join("lfs/objects");
    store(&storage);
    // Files a naive join would reach.
    std::fs::write(storage.join("outside"), "payload").unwrap();
    for oid in [
        String::new(),
        "sha256:".to_owned(),
        "sha256:../../config".to_owned(),
        format!("sha256:{}", &HEX[..63]),
        format!("sha256:{HEX}0"),
        format!("sha256:{HEX}\n"),
        format!("sha256:{}", HEX.to_uppercase()),
        format!("sha256:..{}", &HEX[2..]),
        format!("sha256:{}/..", &HEX[..61]),
        format!("sha256:\u{e9}{}", &HEX[2..]),
        format!("sha25\u{e9}\u{e9}{HEX}"),
    ] {
        assert_eq!(locate(&repository, &pointer(&oid)).await, None, "{oid:?}");
    }
}

#[tokio::test]
async fn honors_a_configured_storage_directory() {
    let repository = TempRepo::init().await;
    store(&repository.git_dir().join("lfs/objects"));

    let absolute = repository.sibling("cache");
    repository
        .git(&["config", "lfs.storage", &absolute.to_string_lossy()])
        .await;
    assert_eq!(
        locate(&repository, &object()).await,
        None,
        "the default storage is not consulted any more"
    );
    let path = store(&absolute.join("objects"));
    assert_eq!(locate(&repository, &object()).await, found(path));

    // Relative paths start at the Git directory, never at the working directory.
    repository.git(&["config", "lfs.storage", "local/./cache"]).await;
    store(&repository.path.join("local/cache/objects"));
    assert_eq!(locate(&repository, &object()).await, None);
    let path = store(&repository.git_dir().join("local/cache/objects"));
    assert_eq!(locate(&repository, &object()).await, found(path));
    repository.git(&["config", "lfs.storage", "../../cache"]).await;
    assert_eq!(
        locate(&repository, &object()).await,
        found(object_path(&absolute.join("objects")))
    );

    // An empty value falls back to the default.
    repository.git(&["config", "lfs.storage", ""]).await;
    assert_eq!(
        locate(&repository, &object()).await,
        found(object_path(&repository.git_dir().join("lfs/objects")))
    );
}

#[tokio::test]
async fn a_linked_worktree_shares_the_relative_storage_of_its_repository() {
    let repository = TempRepo::with_commit().await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", &linked.to_string_lossy()])
        .await;
    repository.git(&["config", "lfs.storage", "cache"]).await;
    store(&repository.git_dir().join("worktrees/linked/cache/objects"));
    let locate = || async { locate_payload(&*repository.runner, &linked, &object()).await.unwrap() };
    assert_eq!(locate().await, None);
    let path = store(&repository.git_dir().join("cache/objects"));
    assert_eq!(locate().await, found(path));
}

#[cfg(unix)]
#[tokio::test]
async fn a_relative_storage_directory_is_checked_as_strictly_as_any_other() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let outside = repository.sibling("outside");
    store(&outside);
    repository.git(&["config", "lfs.storage", "cache"]).await;
    let storage = repository.git_dir().join("cache/objects");
    std::fs::create_dir_all(&storage).unwrap();

    let first = storage.join(&HEX[..2]);
    symlink(outside.join(&HEX[..2]), &first).unwrap();
    assert!(object_path(&storage).is_file(), "the link does reach an object");
    assert_eq!(locate(&repository, &object()).await, None);
    std::fs::remove_file(&first).unwrap();

    let path = object_path(&storage);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(object_path(&outside), &path).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
    let path = store(&storage);
    assert_eq!(locate(&repository, &object()).await, found(path));
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_links_that_leave_the_storage_directory() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let storage = repository.git_dir().join("lfs/objects");
    let outside = repository.sibling("outside");
    store(&outside);
    std::fs::create_dir_all(&storage).unwrap();

    // The first directory level leaves the storage.
    let first = storage.join(&HEX[..2]);
    symlink(outside.join(&HEX[..2]), &first).unwrap();
    assert!(object_path(&storage).is_file(), "the link does reach an object");
    assert_eq!(locate(&repository, &object()).await, None);
    std::fs::remove_file(&first).unwrap();

    // The object itself is a link.
    let path = object_path(&storage);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(object_path(&outside), &path).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
    std::fs::remove_file(&path).unwrap();
    symlink(outside.join("absent"), &path).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
}

#[cfg(unix)]
#[tokio::test]
async fn accepts_directory_links_that_stay_inside_the_storage_directory() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let storage = repository.git_dir().join("lfs/objects");
    let relocated = storage.join("relocated");
    std::fs::create_dir_all(relocated.join(&HEX[2..4])).unwrap();
    std::fs::write(relocated.join(&HEX[2..4]).join(HEX), "payload").unwrap();
    symlink("relocated", storage.join(&HEX[..2])).unwrap();
    assert_eq!(locate(&repository, &object()).await, found(object_path(&storage)));

    // A final component that is a link is refused even when its target is inside.
    let path = object_path(&storage);
    std::fs::rename(&path, storage.join("object")).unwrap();
    symlink(storage.join("object"), &path).unwrap();
    assert!(path.is_file());
    assert_eq!(locate(&repository, &object()).await, None);
}

#[cfg(unix)]
#[tokio::test]
async fn follows_a_storage_directory_that_is_itself_a_link() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    let real = repository.sibling("real");
    store(&real.join("objects"));
    let alias = repository.sibling("alias");
    symlink(&real, &alias).unwrap();
    repository
        .git(&["config", "lfs.storage", &alias.to_string_lossy()])
        .await;
    assert_eq!(
        locate(&repository, &object()).await,
        found(object_path(&alias.join("objects")))
    );
}

#[tokio::test]
async fn refuses_an_object_that_is_a_directory() {
    let repository = TempRepo::init().await;
    std::fs::create_dir_all(object_path(&repository.git_dir().join("lfs/objects"))).unwrap();
    assert_eq!(locate(&repository, &object()).await, None);
}

/// Answers each command with the next scripted result and records what it was asked.
struct Scripted {
    results: Mutex<Vec<Result<CommandResult>>>,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(results: Vec<Result<CommandResult>>) -> Self {
        Self {
            results: Mutex::new(results),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options));
        self.results.lock().unwrap().remove(0)
    }

    async fn version(&self) -> Result<GitVersion> {
        unreachable!("the lookup never asks for the version")
    }
}

#[tokio::test]
async fn only_an_interrupted_command_is_an_error() {
    let refused = || {
        Err(GitError::Command(Box::new(crate::error::GitCommandError {
            args: Vec::new(),
            exit_code: Some(1),
            signal: None,
            stdout: Vec::new(),
            stderr: String::new(),
        }))
        .into())
    };
    let cwd = Path::new("/work/repository");
    let runner = Scripted::new(vec![refused(), refused()]);
    assert_eq!(locate_payload(&runner, cwd, &object()).await.unwrap(), None);
    let calls = std::mem::take(&mut *runner.calls.lock().unwrap());
    assert_eq!(calls[0].0, git_args!["config", "--get", "lfs.storage"]);
    assert_eq!(calls[1].0, git_args!["rev-parse", "--git-common-dir"]);
    for (_, options) in &calls {
        assert_eq!(options.cwd.as_path(), cwd);
        assert_eq!(options.timeout_ms, Some(20_000));
        assert_eq!(options.max_output_bytes, Some(4_096));
        assert_eq!(options.env, vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]);
    }

    let runner = Scripted::new(vec![Err(GitError::Timeout.into())]);
    assert!(locate_payload(&runner, cwd, &object()).await.unwrap_err().is_timeout());
    let runner = Scripted::new(vec![refused(), Err(GitError::Cancelled.into())]);
    assert!(locate_payload(&runner, cwd, &object())
        .await
        .unwrap_err()
        .is_cancelled());
}
