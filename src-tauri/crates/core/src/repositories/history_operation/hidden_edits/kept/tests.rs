use super::*;
use crate::error::ErrorCode;
use crate::testing::TempRepo;

/// What Git does when a rebase is aborted or a merge is refused.
const RESET: &[&str] = &["read-tree", "--reset", "-u", "HEAD"];

async fn repository(names: &[&str]) -> TempRepo {
    let repository = TempRepo::init().await;
    for name in names {
        repository.write(name, "stored\n");
    }
    repository.git(&["add", "--all"]).await;
    repository.git(&["commit", "--quiet", "-m", "Files"]).await;
    repository
}

async fn hide(repository: &TempRepo, mark: &str, name: &str, content: &str) {
    repository.git(&["update-index", mark, "--", name]).await;
    repository.write(name, content);
}

async fn keep(repository: &TempRepo) -> Result<KeptEdits> {
    keep_hidden_edits(
        &*repository.runner,
        &repository.path,
        &repository.git_dir(),
        Threat::Reset,
    )
    .await
}

/// The folders of kept files in the Git directory.
fn folders(repository: &TempRepo) -> Vec<PathBuf> {
    std::fs::read_dir(repository.git_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(FOLDER))
        .collect()
}

#[track_caller]
fn refusal(result: Result<KeptEdits>) -> String {
    let error = result.err().expect("a refusal");
    let expected = error.as_expected().expect("an expected failure");
    assert_eq!(expected.code, ErrorCode::OperationFailed);
    expected.message.clone()
}

#[tokio::test]
async fn puts_back_what_a_hard_reset_replaced() {
    // Git quotes the second name. Windows has no file with a quotation mark in its name.
    let odd = if cfg!(windows) {
        "dir/ünï.txt"
    } else {
        "dir/ünï \"q\".txt"
    };
    let names = ["plain.txt", odd, "leftAlone.txt", "skipped.txt"];
    let repository = repository(&names).await;
    hide(&repository, "--assume-unchanged", names[0], "mine\n").await;
    hide(&repository, "--assume-unchanged", names[1], "mine too\n").await;
    hide(&repository, "--skip-worktree", names[3], "skipped\n").await;
    let kept = keep(&repository).await.unwrap();
    assert_eq!(folders(&repository).len(), 1);
    repository.git(RESET).await;
    assert_eq!(repository.read(names[0]), "stored\n", "Git replaces it");

    let done = kept.put_back(&*repository.runner).await;
    assert_eq!((done.restored.len(), done.left), (2, None));
    assert_eq!(repository.read(names[0]), "mine\n");
    assert_eq!(repository.read(names[1]), "mine too\n");
    assert_eq!(repository.read(names[2]), "stored\n");
    assert_eq!(repository.read(names[3]), "skipped\n");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert!(folders(&repository).is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn puts_back_links_and_modes_also_across_file_systems() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let shared = Path::new("/dev/shm");
    let elsewhere = shared
        .is_dir()
        .then(|| {
            tempfile::Builder::new()
                .prefix("git-workbench-test-")
                .tempdir_in(shared)
                .ok()
        })
        .flatten();
    for other in [false, true] {
        let repository = repository(&["script", "link"]).await;
        hide(&repository, "--assume-unchanged", "script", "mine\n").await;
        let script = repository.path.join("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
        repository
            .git(&["update-index", "--assume-unchanged", "--", "link"])
            .await;
        std::fs::remove_file(repository.path.join("link")).unwrap();
        symlink("nowhere", repository.path.join("link")).unwrap();
        let git_dir = match (other, &elsewhere) {
            (false, _) => repository.git_dir(),
            (true, Some(directory)) => directory.path().to_owned(),
            (true, None) => continue,
        };
        let kept = keep_hidden_edits(&*repository.runner, &repository.path, &git_dir, Threat::Reset)
            .await
            .unwrap();
        repository.git(RESET).await;
        assert!(!repository.path.join("link").is_symlink());
        let done = kept.put_back(&*repository.runner).await;
        assert_eq!((done.restored.len(), done.left), (2, None));
        assert_eq!(repository.read("script"), "mine\n");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        let target = std::fs::read_link(repository.path.join("link")).unwrap();
        assert_eq!(target, Path::new("nowhere"));
    }
}

#[tokio::test]
async fn keeps_the_newest_content_when_a_file_is_written_during_the_command() {
    let repository = repository(&["in-place.txt", "replaced.txt", "removed.txt"]).await;
    for name in ["in-place.txt", "replaced.txt", "removed.txt"] {
        hide(&repository, "--assume-unchanged", name, "mine\n").await;
    }
    let kept = keep(&repository).await.unwrap();
    // One program writes into the file, another one replaces it, a third removes one.
    repository.write("in-place.txt", "newer\n");
    let replaced = repository.path.join("replaced.txt");
    std::fs::remove_file(&replaced).unwrap();
    std::fs::write(&replaced, "newer\n").unwrap();
    std::fs::remove_file(repository.path.join("removed.txt")).unwrap();

    let done = kept.put_back(&*repository.runner).await;
    assert_eq!(repository.read("in-place.txt"), "newer\n");
    assert_eq!(repository.read("replaced.txt"), "newer\n");
    assert_eq!(repository.read("removed.txt"), "mine\n");
    assert_eq!(done.restored, ["removed.txt"]);
    let folder = folders(&repository).remove(0);
    assert_eq!(
        done.left.unwrap(),
        format!(
            "The edits in 'replaced.txt', which Git is set to ignore, could not be put back. They are kept in '{}'.",
            folder.display()
        )
    );
    assert_eq!(std::fs::read_to_string(folder.join("replaced.txt")).unwrap(), "mine\n");
}

#[cfg(unix)]
#[tokio::test]
async fn never_writes_through_a_link_that_took_the_place_of_a_folder() {
    let repository = repository(&["dir/file.txt"]).await;
    hide(&repository, "--assume-unchanged", "dir/file.txt", "mine\n").await;
    let kept = keep(&repository).await.unwrap();
    let outside = repository.root.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::remove_dir_all(repository.path.join("dir")).unwrap();
    std::os::unix::fs::symlink(&outside, repository.path.join("dir")).unwrap();

    let done = kept.put_back(&*repository.runner).await;
    assert!(done.restored.is_empty() && done.left.is_some());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    let copy = folders(&repository).remove(0).join("dir/file.txt");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "mine\n");
}

#[tokio::test]
async fn refuses_when_an_edit_cannot_be_kept() {
    let repository = repository(&["file.txt"]).await;
    repository
        .git(&["update-index", "--assume-unchanged", "file.txt"])
        .await;
    std::fs::remove_file(repository.path.join("file.txt")).unwrap();
    repository.write("file.txt/mine", "mine\n");
    assert_eq!(
        refusal(keep(&repository).await),
        "Git is set to ignore changes to 'file.txt', where a folder or a special file is now. Git could delete it, so nothing was done. Move it elsewhere first."
    );

    std::fs::remove_dir_all(repository.path.join("file.txt")).unwrap();
    repository.write("file.txt", "mine\n");
    let missing = repository.git_dir().join("missing");
    assert_eq!(
        refusal(keep_hidden_edits(&*repository.runner, &repository.path, &missing, Threat::Reset).await),
        "Git is set to ignore changes to 'file.txt' and could overwrite them. They could not be kept safe, so nothing was done."
    );

    let outside = repository.root.path();
    assert_eq!(
        refusal(keep_hidden_edits(&*repository.runner, outside, &repository.git_dir(), Threat::Reset).await),
        "The files Git is set to ignore changes to could not be checked for edits, so nothing was done."
    );
    assert!(folders(&repository).is_empty());
}

#[tokio::test]
async fn reports_folders_that_nobody_will_put_back() {
    let repository = repository(&["dir/plain.txt"]).await;
    hide(&repository, "--assume-unchanged", "dir/plain.txt", "mine\n").await;
    std::fs::create_dir_all(repository.git_dir().join(format!("{FOLDER}empty/dir"))).unwrap();
    assert!(abandoned_edits(&repository.git_dir()).await.is_empty());

    // An operation that runs puts its files back itself.
    let kept = keep(&repository).await.unwrap();
    assert!(abandoned_edits(&repository.git_dir()).await.is_empty());
    let folder = kept.folder.to_string_lossy().into_owned();
    // The application was killed: nothing is put back.
    drop(kept);
    assert_eq!(abandoned_edits(&repository.git_dir()).await, [folder]);

    let kept = keep(&repository).await.unwrap();
    kept.put_back(&*repository.runner).await;
    assert_eq!(abandoned_edits(&repository.git_dir()).await.len(), 1);
}
