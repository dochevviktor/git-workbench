use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::actions::{blocked_paths, classify_failure, contains, holds_another_repository};
use super::*;
use crate::dto::WorkingTreeState;
use crate::error::GitError;
use crate::git::{CommandResult, GitVersion};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

use RepositoryWorktreeActionKind as Kind;
use RepositoryWorktreeFailureReason as Reason;

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

struct Fixture {
    repository: TempRepo,
}

impl Fixture {
    async fn new() -> Self {
        let repository = TempRepo::with_commit().await;
        repository.git(&["branch", "feature"]).await;
        Self { repository }
    }

    fn input(&self) -> WorktreeContextInput {
        WorktreeContextInput {
            repository_id: repository_id(),
            cwd: self.repository.path.clone(),
            common_dir: self.repository.git_dir(),
            current_worktree_path: Some(self.repository.path.clone()),
        }
    }

    async fn context(&self) -> RepositoryWorktreeContext {
        let context = read_worktree_context(&*self.repository.runner, &self.input())
            .await
            .unwrap();
        sample("repositoryWorktreeContextSchema", &context);
        context
    }

    async fn find(&self, path: &Path) -> RepositoryWorktree {
        let path = text(path);
        let context = self.context().await;
        context
            .worktrees
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("{path} is not listed"))
    }

    async fn apply(&self, action: RepositoryWorktreeAction) -> RepositoryWorktreeActionResult {
        self.apply_with(&*self.repository.runner, action).await.unwrap()
    }

    /// Reviews the layout with the real Git and applies the action through `runner`.
    async fn apply_with(
        &self,
        runner: &dyn GitRun,
        action: RepositoryWorktreeAction,
    ) -> Result<RepositoryWorktreeActionResult> {
        sample("repositoryWorktreeActionSchema", &action);
        let snapshot = self.context().await.snapshot;
        let result = apply_worktree_action(runner, WorktreeActionInput::new(self.input(), action, snapshot)).await;
        if let Ok(value) = &result {
            sample("repositoryWorktreeActionResultSchema", value);
        }
        result
    }

    async fn add(&self, name: &str, branch: &str) -> PathBuf {
        let path = self.repository.sibling(name);
        self.repository
            .git(&["worktree", "add", "--quiet", &text(&path), branch])
            .await;
        path
    }

    async fn remove(&self, path: &Path, force: bool) -> RepositoryWorktreeActionResult {
        let worktree_id = self.find(path).await.id;
        self.apply(RepositoryWorktreeAction::Remove { worktree_id, force })
            .await
    }

    /// The registrations, references and administrative directories, as Git and the disk have them.
    async fn state(&self) -> (Vec<u8>, String, Vec<std::ffi::OsString>) {
        let list = self
            .repository
            .try_git(&["worktree", "list", "--porcelain", "-z"])
            .await
            .unwrap()
            .stdout;
        let references = self
            .repository
            .git(&["for-each-ref", "--format=%(objectname) %(refname)"])
            .await;
        let mut registered: Vec<_> = std::fs::read_dir(self.repository.git_dir().join("worktrees"))
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default();
        registered.sort();
        (list, references, registered)
    }

    async fn listed(&self) -> String {
        self.repository.git(&["worktree", "list", "--porcelain"]).await
    }

    #[cfg(unix)]
    fn hook(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hooks = self.repository.git_dir().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let path = hooks.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn create(path: &Path, source: &str) -> RepositoryWorktreeAction {
    RepositoryWorktreeAction::Create {
        path: text(path),
        source_full_name: source.to_owned(),
        branch_name: None,
    }
}

fn create_from_remote(path: &Path, source: &str, name: &str) -> RepositoryWorktreeAction {
    RepositoryWorktreeAction::Create {
        path: text(path),
        source_full_name: source.to_owned(),
        branch_name: Some(name.to_owned()),
    }
}

fn detached(path: &Path, commit: &str) -> RepositoryWorktreeAction {
    RepositoryWorktreeAction::CreateDetached {
        path: text(path),
        commit_id: commit.to_owned(),
    }
}

fn assert_blocked(result: &RepositoryWorktreeActionResult, reason: Reason) {
    assert_eq!(result.reason(), Some(reason), "{result:?}");
}

fn assert_applied(result: &RepositoryWorktreeActionResult) {
    assert!(result.is_applied(), "{result:?}");
}

type Before = Box<dyn Fn() + Send + Sync>;

/// Interferes with `git worktree add|remove|lock|…`: something else happens just before the
/// command, or the command never reports an exit status.
struct Interfering {
    inner: Arc<crate::git::GitRunner>,
    before: Option<Before>,
    fail: Option<GitError>,
    listing: Option<Vec<u8>>,
    /// Runs once, before the first command with this argument.
    during: Mutex<Option<(&'static str, Before)>>,
    /// The command whose failure is simulated, and the failure.
    broken: Option<(&'static str, GitError)>,
    seen: Mutex<Vec<Vec<String>>>,
}

impl Interfering {
    fn new(fixture: &Fixture) -> Self {
        Self {
            inner: fixture.repository.runner.clone(),
            before: None,
            fail: None,
            listing: None,
            during: Mutex::default(),
            broken: None,
            seen: Mutex::default(),
        }
    }
}

#[async_trait]
impl GitRun for Interfering {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.seen.lock().unwrap().push(args.to_vec());
        if let Some((_, change)) = self
            .during
            .lock()
            .unwrap()
            .take_if(|(argument, _)| args.iter().any(|arg| arg == argument))
        {
            change();
        }
        if let Some((command, error)) = &self.broken {
            if args.iter().any(|arg| arg == command) {
                return Err(error.clone().into());
            }
        }
        if args[0] == "worktree" {
            if args[1] == "list" {
                if let Some(listing) = &self.listing {
                    return Ok(CommandResult {
                        stdout: listing.clone(),
                        ..CommandResult::default()
                    });
                }
            } else {
                if let Some(before) = &self.before {
                    before();
                }
                if let Some(error) = &self.fail {
                    return Err(error.clone().into());
                }
            }
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// Runs Git synchronously, for use inside [`Interfering::before`].
fn blocking_git(cwd: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[tokio::test]
async fn invalidates_force_removal_reviews_when_a_dirty_file_changes_without_changing_the_path_count() {
    let f = Fixture::new().await;
    let path = f.repository.sibling("reviewed");
    let created = f.apply(create(&path, "refs/heads/feature")).await;
    std::fs::write(path.join("local.txt"), "old\n").unwrap();
    let before = f.context().await;
    let id = f.find(&path).await.id;
    assert_eq!(created.worktree_id(), Some(id.as_str()));
    std::fs::write(path.join("local.txt"), "new\n").unwrap();
    let state = f.state().await;
    let action = RepositoryWorktreeAction::Remove {
        worktree_id: id,
        force: true,
    };
    let error = apply_worktree_action(
        &*f.repository.runner,
        WorktreeActionInput::new(f.input(), action, before.snapshot),
    )
    .await
    .unwrap_err();
    assert!(error.downcast_ref::<StaleWorktreeSnapshotError>().is_some());
    assert_eq!(
        error.to_string(),
        "The worktree layout changed after it was read. Refresh and try again."
    );
    assert_eq!(std::fs::read_to_string(path.join("local.txt")).unwrap(), "new\n");
    assert_eq!(f.state().await, state);
}

#[tokio::test]
async fn creates_detached_worktrees_locks_and_unlocks_them_and_protects_nested_repositories_on_force_removal() {
    let f = Fixture::new().await;
    let head = f.repository.head().await;
    let path = f.repository.sibling("detached");
    assert_blocked(
        &f.apply(detached(&f.repository.path.join("nested"), &head)).await,
        Reason::InvalidPath,
    );
    let created = f.apply(detached(&path, &head)).await;
    assert_applied(&created);
    assert_eq!(created.message(), "Created a worktree at a detached HEAD.");
    let tree = f.find(&path).await;
    assert_eq!((tree.branch_name, tree.head.as_deref()), (None, Some(head.as_str())));
    let locked = f
        .apply(RepositoryWorktreeAction::Lock {
            worktree_id: tree.id.clone(),
            reason: "Portable disk".into(),
        })
        .await;
    assert_applied(&locked);
    assert_eq!(locked.message(), "Locked worktree.");
    let now = f.find(&path).await;
    assert_eq!((now.locked, now.lock_reason.as_deref()), (true, Some("Portable disk")));
    assert!(f.listed().await.contains("locked Portable disk"));
    let unlocked = f
        .apply(RepositoryWorktreeAction::Unlock {
            worktree_id: tree.id.clone(),
        })
        .await;
    assert_eq!(unlocked.message(), "Unlocked worktree.");
    assert!(!f.listed().await.contains("locked"));

    let nested = path.join("unrelated");
    std::fs::create_dir(&nested).unwrap();
    f.repository.git_in(&nested, &["init", "--quiet"]).await;
    std::fs::write(nested.join("precious.txt"), "preserve").unwrap();
    let state = f.state().await;
    assert_blocked(&f.remove(&path, true).await, Reason::InvalidPath);
    assert_eq!(
        std::fs::read_to_string(nested.join("precious.txt")).unwrap(),
        "preserve"
    );
    assert_eq!(f.state().await, state);
    assert_eq!(f.repository.git(&["rev-parse", "main"]).await, head);
}

#[tokio::test]
async fn retains_locked_missing_registrations_when_pruning_other_stale_worktrees() {
    let f = Fixture::new().await;
    f.repository.git(&["branch", "other"]).await;
    let path = f.add("portable", "feature").await;
    let stale = f.add("stale", "other").await;
    let id = f.find(&path).await.id;
    f.apply(RepositoryWorktreeAction::Lock {
        worktree_id: id.clone(),
        reason: "Offline".into(),
    })
    .await;
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::remove_dir_all(&stale).unwrap();
    let pruned = f.apply(RepositoryWorktreeAction::Prune {}).await;
    assert_eq!(pruned.message(), "Pruned stale worktree registrations.");
    assert!(pruned.output().contains("worktrees/stale"), "{pruned:?}");
    let tree = f.find(&path).await;
    assert_eq!((tree.id, tree.exists, tree.locked), (id, false, true));
    assert_eq!(f.state().await.2, ["portable"]);

    let nothing = f.apply(RepositoryWorktreeAction::Prune {}).await;
    assert_applied(&nothing);
    assert_eq!(
        nothing.message(),
        "There were no stale worktree registrations to prune."
    );
}

#[tokio::test]
async fn creates_and_removes_a_linked_worktree_without_changing_the_parent_branch() {
    let f = Fixture::new().await;
    let linked = f.repository.sibling("linked");
    let created = f.apply(create(&linked, "refs/heads/feature")).await;
    assert_applied(&created);
    assert_eq!(created.path(), Some(text(&linked).as_str()));
    assert_eq!(created.message(), "Created worktree 'feature'.");
    let tree = f.find(&linked).await;
    assert_eq!(tree.branch_name.as_deref(), Some("feature"));
    assert!(!tree.is_current && !tree.is_main && tree.exists);
    assert_eq!(tree.working_tree.state, WorkingTreeState::Clean);
    assert_eq!(f.repository.git(&["branch", "--show-current"]).await, "main");
    assert_eq!(
        f.repository.git_in(&linked, &["branch", "--show-current"]).await,
        "feature"
    );

    let parent = f.find(&f.repository.path).await;
    assert!(parent.is_current && parent.is_main);
    assert_blocked(&f.remove(&f.repository.path, true).await, Reason::Current);

    let removed = f.remove(&linked, false).await;
    assert_applied(&removed);
    assert_eq!(removed.path(), Some(text(&linked).as_str()));
    assert_eq!(removed.message(), format!("Removed worktree '{}'.", linked.display()));
    assert_eq!(f.context().await.worktrees.len(), 1);
    assert!(!linked.exists() && f.repository.path.join("file.txt").exists());
    let (_, references, registered) = f.state().await;
    assert!(registered.is_empty() && references.contains("refs/heads/feature"));
}

#[tokio::test]
async fn reports_an_occupied_branch_before_git_is_asked_to_create_a_duplicate_worktree() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let state = f.state().await;
    let result = f
        .apply(create(&f.repository.sibling("second"), "refs/heads/feature"))
        .await;
    assert_blocked(&result, Reason::CheckedOut);
    assert_eq!(
        result.message(),
        format!(
            "That branch is already checked out in the worktree at {}.",
            linked.display()
        )
    );
    assert_eq!(f.state().await, state);
    assert!(!f.repository.sibling("second").exists());
}

async fn with_remote_branch(f: &Fixture) {
    let remote = text(&f.repository.sibling("origin.git"));
    f.repository.git(&["init", "--quiet", "--bare", &remote]).await;
    f.repository.git(&["remote", "add", "origin", &remote]).await;
    f.repository
        .git(&["push", "--quiet", "origin", "main:remote-feature"])
        .await;
    f.repository.git(&["fetch", "--quiet", "origin"]).await;
}

const REMOTE_FEATURE: &str = "refs/remotes/origin/remote-feature";

#[tokio::test]
async fn creates_a_local_branch_worktree_from_a_remote_tracking_branch() {
    let f = Fixture::new().await;
    with_remote_branch(&f).await;
    let path = f.repository.sibling("remote-linked");
    let linked = f.apply(create_from_remote(&path, REMOTE_FEATURE, "from-remote")).await;
    assert_applied(&linked);
    assert_eq!(
        f.repository
            .git(&["rev-parse", "--abbrev-ref", "from-remote@{upstream}"])
            .await,
        "origin/remote-feature"
    );
    assert_eq!(
        f.repository.git_in(&path, &["branch", "--show-current"]).await,
        "from-remote"
    );
}

#[tokio::test]
async fn refuses_unusable_branch_selections_without_changing_anything() {
    let f = Fixture::new().await;
    with_remote_branch(&f).await;
    let state = f.state().await;
    let path = f.repository.sibling("refused");
    for (action, reason, message) in [
        (
            create(&path, "refs/heads/missing"),
            Reason::NotFound,
            "That branch is no longer available.",
        ),
        (
            create(&path, REMOTE_FEATURE),
            Reason::InvalidPath,
            "Choose a local branch name for the remote worktree.",
        ),
        (
            create_from_remote(&path, REMOTE_FEATURE, "bad..name"),
            Reason::InvalidPath,
            "Git does not accept 'bad..name' as a branch name.",
        ),
        (
            create_from_remote(&path, REMOTE_FEATURE, "-D"),
            Reason::InvalidPath,
            "Git does not accept '-D' as a branch name.",
        ),
        (
            create_from_remote(&path, REMOTE_FEATURE, "feature"),
            Reason::Exists,
            "A local branch named 'feature' already exists.",
        ),
        (
            create_from_remote(&path, "refs/heads/feature", "copy"),
            Reason::Other,
            "A new local branch name is only used for a remote-tracking source.",
        ),
        (
            detached(&path, &"0123456789".repeat(4)),
            Reason::NotFound,
            "The selected commit is no longer available.",
        ),
    ] {
        // Some of these are refused by request validation already; the service does not rely on it.
        let snapshot = f.context().await.snapshot;
        let input = WorktreeActionInput::new(f.input(), action, snapshot);
        let result = apply_worktree_action(&*f.repository.runner, input).await.unwrap();
        sample("repositoryWorktreeActionResultSchema", &result);
        assert_blocked(&result, reason);
        assert_eq!(result.message(), message);
    }
    assert_eq!(f.state().await, state);
    assert!(!path.exists());
}

#[tokio::test]
async fn requires_explicit_force_for_dirty_and_locked_removals() {
    let f = Fixture::new().await;
    let dirty = f.add("dirty", "feature").await;
    std::fs::write(dirty.join("local.txt"), "uncommitted\n").unwrap();
    assert_eq!(f.find(&dirty).await.working_tree.state, WorkingTreeState::Dirty);
    let state = f.state().await;
    assert_blocked(&f.remove(&dirty, false).await, Reason::Dirty);
    assert_eq!(f.state().await, state);
    assert_eq!(
        std::fs::read_to_string(dirty.join("local.txt")).unwrap(),
        "uncommitted\n"
    );
    assert_applied(&f.remove(&dirty, true).await);
    assert!(!dirty.exists());

    let locked = f.add("locked", "feature").await;
    f.repository
        .git(&["worktree", "lock", "--reason", "keep for review", &text(&locked)])
        .await;
    let state = f.state().await;
    let refused = f.remove(&locked, false).await;
    assert_blocked(&refused, Reason::Locked);
    assert_eq!(refused.message(), "The worktree is locked: keep for review");
    assert_eq!(f.state().await, state);
    assert!(locked.join("file.txt").exists());
    assert_applied(&f.remove(&locked, true).await);
    assert!(!locked.exists() && !f.listed().await.contains("locked"));
}

#[tokio::test]
async fn prunes_a_missing_linked_registration_without_touching_the_parent_worktree() {
    let f = Fixture::new().await;
    let linked = f.add("missing", "feature").await;
    std::fs::remove_dir_all(&linked).unwrap();
    let tree = f.find(&linked).await;
    assert!(tree.prunable && !tree.exists && tree.prune_reason.is_some());
    assert_eq!(tree.working_tree.state, WorkingTreeState::Unavailable);
    let refused = f.remove(&linked, false).await;
    assert_blocked(&refused, Reason::NotFound);
    assert_eq!(
        refused.message(),
        "The worktree directory is missing. Prune its stale registration instead."
    );
    assert_applied(&f.apply(RepositoryWorktreeAction::Prune {}).await);
    assert_eq!(f.context().await.worktrees.len(), 1);
    assert!(f.state().await.2.is_empty() && f.repository.path.join("file.txt").exists());
}

#[tokio::test]
async fn a_forced_removal_of_a_dirty_worktree_removes_only_that_worktree() {
    let f = Fixture::new().await;
    f.repository.git(&["branch", "other"]).await;
    let dirty = f.add("dirty", "feature").await;
    let neighbour = f.add("dirty-neighbour", "other").await;
    for tree in [&dirty, &neighbour, &f.repository.path] {
        std::fs::write(tree.join("file.txt"), "edited\n").unwrap();
        std::fs::write(tree.join("untracked.txt"), "mine\n").unwrap();
    }
    assert_applied(&f.remove(&dirty, true).await);
    assert!(!dirty.exists());
    for tree in [&neighbour, &f.repository.path] {
        assert_eq!(std::fs::read_to_string(tree.join("file.txt")).unwrap(), "edited\n");
        assert_eq!(std::fs::read_to_string(tree.join("untracked.txt")).unwrap(), "mine\n");
    }
    let (_, references, registered) = f.state().await;
    assert_eq!(registered, ["dirty-neighbour"]);
    assert!(references.contains("refs/heads/feature"));
}

#[tokio::test]
async fn the_main_worktree_is_protected_when_another_one_is_current() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let input = WorktreeContextInput {
        cwd: linked.clone(),
        current_worktree_path: Some(linked),
        ..f.input()
    };
    let context = read_worktree_context(&*f.repository.runner, &input).await.unwrap();
    let main = &context.worktrees[0];
    assert!(main.is_main && !main.is_current && context.worktrees[1].is_current);
    let state = f.state().await;
    for (action, message) in [
        (
            RepositoryWorktreeAction::Remove {
                worktree_id: main.id.clone(),
                force: true,
            },
            "The main worktree cannot be removed.",
        ),
        (
            RepositoryWorktreeAction::Lock {
                worktree_id: main.id.clone(),
                reason: String::new(),
            },
            "The main worktree cannot be locked.",
        ),
    ] {
        let input = WorktreeActionInput::new(input.clone(), action, context.snapshot.clone());
        let result = apply_worktree_action(&*f.repository.runner, input).await.unwrap();
        assert_blocked(&result, Reason::Main);
        assert_eq!(result.message(), message);
    }
    assert_eq!(f.state().await, state);
    assert!(f.repository.path.join("file.txt").exists());
}

#[tokio::test]
async fn lock_actions_report_a_state_that_is_already_reached_and_an_unknown_worktree() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let id = f.find(&linked).await.id;
    let unlock = RepositoryWorktreeAction::Unlock {
        worktree_id: id.clone(),
    };
    let result = f.apply(unlock).await;
    assert_blocked(&result, Reason::Stale);
    assert_eq!(result.message(), "The worktree is already unlocked. Refresh its state.");
    // An empty reason locks without one; a reason that looks like an option is only a reason.
    let lock = |reason: &str| RepositoryWorktreeAction::Lock {
        worktree_id: id.clone(),
        reason: reason.into(),
    };
    assert_applied(&f.apply(lock("")).await);
    let tree = f.find(&linked).await;
    assert_eq!((tree.locked, tree.lock_reason), (true, None));
    assert_blocked(&f.apply(lock("again")).await, Reason::Stale);
    f.repository.git(&["worktree", "unlock", &text(&linked)]).await;
    assert_applied(&f.apply(lock("--force\nsecond line")).await);
    assert_eq!(
        f.find(&linked).await.lock_reason.as_deref(),
        Some("--force\nsecond line")
    );
    let unknown = RepositoryWorktreeAction::Remove {
        worktree_id: format!("worktree-{}", "0".repeat(64)),
        force: true,
    };
    let result = f.apply(unknown).await;
    assert_blocked(&result, Reason::NotFound);
    assert_eq!(result.message(), "That worktree is no longer registered.");
}

#[tokio::test]
async fn checks_where_a_new_worktree_may_be_created() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    f.repository.git(&["branch", "free"]).await;
    let empty = f.repository.sibling("empty");
    std::fs::create_dir(&empty).unwrap();
    let state = f.state().await;
    let outside = "Choose a location outside the existing worktrees and Git metadata.";
    for (path, reason, message) in [
        (
            PathBuf::from("relative/path"),
            Reason::InvalidPath,
            "Choose an absolute worktree destination.",
        ),
        (
            PathBuf::from("--force"),
            Reason::InvalidPath,
            "Choose an absolute worktree destination.",
        ),
        (
            f.repository.sibling("no/parent"),
            Reason::InvalidPath,
            "The worktree destination parent folder does not exist.",
        ),
        (
            empty,
            Reason::Exists,
            "The worktree destination already exists. Choose an empty path.",
        ),
        (f.repository.path.join("inside"), Reason::InvalidPath, outside),
        (linked.join("inside"), Reason::InvalidPath, outside),
        (f.repository.git_dir().join("inside"), Reason::InvalidPath, outside),
        (
            f.repository.root.path().join("linked/../repository/inside"),
            Reason::InvalidPath,
            outside,
        ),
    ] {
        let result = f.apply(create(&path, "refs/heads/free")).await;
        assert_blocked(&result, reason);
        assert_eq!(result.message(), message, "{}", path.display());
    }
    assert_eq!(f.state().await, state);
    // A sibling whose name merely begins like a worktree's is outside of it.
    let result = f
        .apply(create(&f.repository.sibling("linked-2"), "refs/heads/free"))
        .await;
    assert_applied(&result);
}

#[cfg(unix)]
#[tokio::test]
async fn follows_links_in_the_parent_and_refuses_a_link_as_the_destination() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new().await;
    f.repository.git(&["branch", "free"]).await;
    let into_repository = f.repository.sibling("into-repository");
    symlink(&f.repository.path, &into_repository).unwrap();
    let dangling = f.repository.sibling("dangling");
    symlink(f.repository.sibling("nowhere"), &dangling).unwrap();
    let state = f.state().await;
    assert_blocked(
        &f.apply(create(&into_repository.join("inside"), "refs/heads/free"))
            .await,
        Reason::InvalidPath,
    );
    let result = f.apply(create(&dangling, "refs/heads/free")).await;
    assert_blocked(&result, Reason::Exists);
    assert!(result.output().contains("already exists"));
    assert_eq!(f.state().await, state);
    assert!(!f.repository.sibling("nowhere").exists());

    // A linked parent outside every worktree is fine. Git registers the real path.
    let real = f.repository.sibling("real");
    std::fs::create_dir(&real).unwrap();
    symlink(&real, f.repository.sibling("alias")).unwrap();
    let result = f
        .apply(create(&f.repository.sibling("alias/tree"), "refs/heads/free"))
        .await;
    assert_applied(&result);
    assert!(f.find(&real.join("tree")).await.exists);
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_to_remove_a_worktree_whose_path_became_a_link() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let moved = f.repository.sibling("moved");
    std::fs::rename(&linked, &moved).unwrap();
    let target = f.repository.sibling("target");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("precious.txt"), "keep").unwrap();
    // Once to an unrelated directory, once to the worktree's own files at their new place.
    for destination in [&target, &moved] {
        std::os::unix::fs::symlink(destination, &linked).unwrap();
        let state = f.state().await;
        assert_blocked(&f.remove(&linked, true).await, Reason::InvalidPath);
        assert_eq!(f.state().await, state);
        assert!(linked.symlink_metadata().unwrap().is_symlink());
        std::fs::remove_file(&linked).unwrap();
    }
    assert_eq!(std::fs::read_to_string(target.join("precious.txt")).unwrap(), "keep");
    assert!(moved.join("file.txt").exists());
}

#[tokio::test]
async fn refuses_to_remove_a_path_that_now_holds_another_repository_or_another_worktree() {
    let f = Fixture::new().await;
    f.repository.git(&["branch", "other"]).await;
    let replaced = f.add("replaced", "feature").await;
    std::fs::remove_dir_all(&replaced).unwrap();
    f.repository
        .git(&["clone", "--quiet", &text(&f.repository.path), &text(&replaced)])
        .await;
    let state = f.state().await;
    let result = f.remove(&replaced, true).await;
    assert_blocked(&result, Reason::InvalidPath);
    assert_eq!(
        result.message(),
        "The worktree path now belongs to a different repository."
    );
    assert_eq!(f.state().await, state);
    assert!(replaced.join(".git/HEAD").exists());

    let outer = f.add("outer", "other").await;
    let inner = text(&outer.join("inner"));
    f.repository
        .git(&["worktree", "add", "--quiet", "--detach", &inner])
        .await;
    // Even a missing nested registration keeps the outer directory: only its path is compared.
    std::fs::remove_dir_all(&inner).unwrap();
    let state = f.state().await;
    assert_blocked(&f.remove(&outer, true).await, Reason::InvalidPath);
    assert_eq!(f.state().await, state);
    assert!(outer.join("file.txt").exists());
}

#[tokio::test]
async fn a_worktree_that_cannot_be_inspected_is_not_removed() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let git_dir = PathBuf::from(f.repository.git_in(&linked, &["rev-parse", "--absolute-git-dir"]).await);
    std::fs::write(git_dir.join("index"), "not an index").unwrap();
    let tree = f.find(&linked).await;
    assert_eq!(tree.working_tree, RepositoryWorkingTree::unknown());
    let result = f.remove(&linked, true).await;
    assert_blocked(&result, Reason::Other);
    assert_eq!(
        result.message(),
        "The worktree could not be inspected. Refresh before removing it."
    );
    assert!(linked.join("file.txt").exists());
}

#[tokio::test]
async fn handles_unusual_names() {
    let f = Fixture::new().await;
    let mut names = vec!["with space", "déjà-vu 日本 😀", "it's 'quoted'"];
    if cfg!(unix) {
        names.extend(["line\nbreak", "trailing ", "tab\there", "back\\slash", "*glob?"]);
    }
    for name in names {
        let path = f.repository.sibling(name);
        let created = f.apply(create(&path, "refs/heads/feature")).await;
        assert_applied(&created);
        let tree = f.find(&path).await;
        assert_eq!(created.worktree_id(), Some(tree.id.as_str()));
        assert_eq!(tree.working_tree.state, WorkingTreeState::Clean);
        let lock = RepositoryWorktreeAction::Lock {
            worktree_id: tree.id.clone(),
            reason: "é".into(),
        };
        assert_applied(&f.apply(lock).await);
        assert_eq!(f.find(&path).await.lock_reason.as_deref(), Some("é"));
        assert_applied(&f.remove(&path, true).await);
        assert!(!path.exists() && f.state().await.2.is_empty(), "{name:?}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn never_acts_on_the_replacement_text_of_a_path_that_is_not_unicode() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new().await;
    f.repository.git(&["branch", "other"]).await;
    // Created under a plain name and moved: the runner takes text arguments only.
    let plain = f.add("plain", "feature").await;
    let raw = f.repository.root.path().join(std::ffi::OsStr::from_bytes(b"x\xff"));
    std::fs::rename(&plain, &raw).unwrap();
    f.repository.git_in(&raw, &["worktree", "repair"]).await;
    let shown = f.repository.sibling("x\u{fffd}");
    let tree = f.find(&shown).await;
    assert!(!tree.exists && !tree.prunable);
    assert_eq!(tree.working_tree.state, WorkingTreeState::Unavailable);

    // A second worktree at the replacement text shares the ID, so neither can be meant for sure.
    let lookalike = f.add("x\u{fffd}", "other").await;
    let same: Vec<_> = f.context().await.worktrees;
    assert_eq!(same.iter().filter(|item| item.id == tree.id).count(), 2);
    let state = f.state().await;
    for action in [
        RepositoryWorktreeAction::Remove {
            worktree_id: tree.id.clone(),
            force: true,
        },
        RepositoryWorktreeAction::Lock {
            worktree_id: tree.id.clone(),
            reason: String::new(),
        },
        RepositoryWorktreeAction::Unlock {
            worktree_id: tree.id.clone(),
        },
    ] {
        assert_blocked(&f.apply(action).await, Reason::InvalidPath);
    }
    assert_eq!(f.state().await, state);
    assert!(raw.join("file.txt").exists() && lookalike.join("file.txt").exists());
}

#[tokio::test]
async fn never_hands_git_a_registered_path_that_is_not_absolute() {
    let f = Fixture::new().await;
    let mut runner = Interfering::new(&f);
    let main = text(&f.repository.path);
    runner.listing = Some(format!("worktree {main}\0\0worktree --force\0detached\0\0").into_bytes());
    let context = read_worktree_context(&runner, &f.input()).await.unwrap();
    let odd = &context.worktrees[1];
    assert!(!odd.exists);
    let action = RepositoryWorktreeAction::Lock {
        worktree_id: odd.id.clone(),
        reason: String::new(),
    };
    let input = WorktreeActionInput::new(f.input(), action, context.snapshot.clone());
    let result = apply_worktree_action(&runner, input).await.unwrap();
    assert_blocked(&result, Reason::InvalidPath);
    assert!(!runner.seen.lock().unwrap().iter().flatten().any(|arg| arg == "--force"));
}

#[tokio::test]
async fn refuses_a_branch_name_git_would_read_as_an_option() {
    let f = Fixture::new().await;
    f.repository.commit_file("file.txt", "two\n", "second").await;
    // `git worktree add <path> -Bfeature` would silently move `feature` to this commit.
    for name in ["-Bfeature", "--detach", "-"] {
        let full_name = format!("refs/heads/{name}");
        f.repository.git(&["update-ref", &full_name, "HEAD"]).await;
        let state = f.state().await;
        let path = f.repository.sibling("option");
        let result = f.apply(create(&path, &full_name)).await;
        assert_blocked(&result, Reason::Other);
        assert_eq!(
            result.message(),
            format!("'{name}' begins with a dash, so Git could read it as an option. Rename the branch with Git first: git branch -m -- <old name> <new name>.")
        );
        assert_eq!(f.state().await, state);
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn prefers_the_branch_over_a_tag_with_the_same_name() {
    let f = Fixture::new().await;
    let first = f.repository.head().await;
    f.repository.commit_file("file.txt", "two\n", "second").await;
    f.repository.git(&["tag", "feature"]).await;
    let path = f.repository.sibling("linked");
    assert_applied(&f.apply(create(&path, "refs/heads/feature")).await);
    assert_eq!(f.repository.git_in(&path, &["rev-parse", "HEAD"]).await, first);
    assert_eq!(f.find(&path).await.branch_name.as_deref(), Some("feature"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_failing_post_checkout_hook_does_not_hide_a_created_worktree() {
    let f = Fixture::new().await;
    with_remote_branch(&f).await;
    let head = f.repository.head().await;
    f.hook(
        "post-checkout",
        "echo 'fatal: already exists, is locked, local changes' >&2\necho '  /absolute/path' >&2\nexit 3",
    );
    for (name, action, message) in [
        (
            "one",
            create(&f.repository.sibling("one"), "refs/heads/feature"),
            "Created worktree 'feature'.",
        ),
        (
            "two",
            create_from_remote(&f.repository.sibling("two"), REMOTE_FEATURE, "local"),
            "Created worktree 'local'.",
        ),
        (
            "three",
            detached(&f.repository.sibling("three"), &head),
            "Created a worktree at a detached HEAD.",
        ),
    ] {
        let result = f.apply(action).await;
        assert_applied(&result);
        assert_eq!(
            result.message(),
            format!("{message} The worktree is complete, but a hook reported a failure.")
        );
        assert!(result.output().contains("already exists"));
        let tree = f.find(&f.repository.sibling(name)).await;
        assert_eq!(result.worktree_id(), Some(tree.id.as_str()));
        assert_eq!(tree.working_tree.state, WorkingTreeState::Clean);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_talkative_hook_does_not_turn_a_created_worktree_into_an_error() {
    let f = Fixture::new().await;
    f.hook("post-checkout", "head -c 200000 /dev/zero | tr '\\0' 'x' >&2");
    let result = f
        .apply(create(&f.repository.sibling("linked"), "refs/heads/feature"))
        .await;
    assert_applied(&result);
    assert_eq!(result.output().len(), OUTPUT_LIMIT);
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_checkout_names_the_branch_git_created_before_it() {
    let f = Fixture::new().await;
    with_remote_branch(&f).await;
    // The filter's words must not be taken for Git's reason.
    f.repository
        .git(&[
            "config",
            "filter.broken.smudge",
            "echo 'already checked out: no such file or directory' >&2; false",
        ])
        .await;
    f.repository.git(&["config", "filter.broken.required", "true"]).await;
    f.repository.write(".git/info/attributes", "file.txt filter=broken\n");
    let path = f.repository.sibling("linked");
    let result = f.apply(create_from_remote(&path, REMOTE_FEATURE, "local")).await;
    assert_blocked(&result, Reason::Other);
    assert_eq!(
        result.message(),
        "Git could not create the worktree. The new local branch 'local' exists and was not removed."
    );
    let result = f.apply(create(&path, "refs/heads/feature")).await;
    assert_blocked(&result, Reason::Other);
    assert_eq!(result.message(), "Git could not create the worktree.");
    let (_, references, registered) = f.state().await;
    assert!(references.contains("refs/heads/local") && registered.is_empty() && !path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_removal_that_left_files_behind_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let guarded = linked.join("guarded");
    std::fs::create_dir(&guarded).unwrap();
    std::fs::write(guarded.join("file"), "x").unwrap();
    std::fs::set_permissions(&guarded, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(guarded.join("probe"), "").is_ok() {
        eprintln!("skipped: permissions do not apply to this user");
        return;
    }
    let result = f.remove(&linked, true).await;
    std::fs::set_permissions(&guarded, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_blocked(&result, Reason::Other);
    assert_eq!(
        result.message(),
        format!(
            "Git no longer registers the worktree, but could not delete all of its files. The rest is at '{}'.",
            linked.display()
        )
    );
    assert!(guarded.join("file").exists());
    assert_eq!(f.context().await.worktrees.len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_long_path_shortens_the_message_of_a_completed_removal() {
    let f = Fixture::new().await;
    let parent = f.repository.sibling(&format!("{0}/{0}/{0}", "n".repeat(200)));
    std::fs::create_dir_all(&parent).unwrap();
    let path = parent.join("linked");
    assert_applied(&f.apply(create(&path, "refs/heads/feature")).await);
    let result = f.remove(&path, false).await;
    assert_applied(&result);
    assert_eq!(result.message().len(), MESSAGE_LIMIT);
    assert!(!path.exists());
}

fn paths(result: &RepositoryWorktreeActionResult) -> &[String] {
    match result {
        RepositoryWorktreeActionResult::Blocked { paths, .. } => paths,
        RepositoryWorktreeActionResult::Applied { .. } => &[],
    }
}

/// Git's status does not show these edits, and its own check before a removal misses them too.
#[tokio::test]
async fn an_edit_git_status_hides_is_a_local_change_of_the_worktree() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::new().await;
        let linked = f.add("linked", "feature").await;
        f.repository.git_in(&linked, &["update-index", flag, "file.txt"]).await;
        // The mark alone is not a change.
        assert_eq!(f.find(&linked).await.working_tree, RepositoryWorkingTree::counted(0));

        std::fs::write(linked.join("file.txt"), "hidden edit\n").unwrap();
        assert_eq!(
            f.repository.git_in(&linked, &["status", "--porcelain"]).await,
            "",
            "{flag}"
        );
        assert_eq!(f.find(&linked).await.working_tree, RepositoryWorkingTree::counted(1));
        let state = f.state().await;
        let refused = f.remove(&linked, false).await;
        assert_blocked(&refused, Reason::Dirty);
        assert_eq!(
            refused.message(),
            "The worktree has uncommitted changes. Choose force removal only if they can be discarded. Git status does not show the edits in 'file.txt'."
        );
        assert_eq!(paths(&refused), ["file.txt"]);
        assert_eq!(f.state().await, state);

        // A review of one edit does not cover the next one.
        let reviewed = f.context().await.snapshot;
        std::fs::write(linked.join("file.txt"), "other edit!\n").unwrap();
        let action = RepositoryWorktreeAction::Remove {
            worktree_id: f.find(&linked).await.id,
            force: true,
        };
        let input = WorktreeActionInput::new(f.input(), action, reviewed);
        let error = apply_worktree_action(&*f.repository.runner, input).await.unwrap_err();
        assert!(error.downcast_ref::<StaleWorktreeSnapshotError>().is_some());
        assert_eq!(
            std::fs::read_to_string(linked.join("file.txt")).unwrap(),
            "other edit!\n"
        );

        assert_applied(&f.remove(&linked, true).await);
        assert!(!linked.exists() && f.state().await.2.is_empty());
    }
}

/// The last thing before the deletion is another look at the files, also with force.
#[tokio::test]
async fn what_is_written_while_a_removal_is_prepared_is_kept() {
    for (file, force) in [
        ("file.txt", false),
        ("file.txt", true),
        ("ignored.txt", false),
        ("new.txt", true),
    ] {
        let f = Fixture::new().await;
        let linked = f.add("linked", "feature").await;
        f.repository.write(".git/info/exclude", "ignored.txt\n");
        f.repository
            .git_in(&linked, &["update-index", "--assume-unchanged", "file.txt"])
            .await;
        let edited = linked.join(file);
        let target = edited.clone();
        let mut runner = Interfering::new(&f);
        runner.during = Mutex::new(Some((
            "--git-common-dir",
            Box::new(move || std::fs::write(&target, "just now\n").unwrap()),
        )));
        let context = f.context().await;
        let action = RepositoryWorktreeAction::Remove {
            worktree_id: f.find(&linked).await.id,
            force,
        };
        let input = WorktreeActionInput::new(f.input(), action, context.snapshot);
        let error = apply_worktree_action(&runner, input).await.unwrap_err();
        assert!(error.downcast_ref::<StaleWorktreeSnapshotError>().is_some(), "{file}");
        assert_eq!(std::fs::read_to_string(edited).unwrap(), "just now\n");
        assert_eq!(f.state().await.2.len(), 1, "{file} {force}");
    }
}

#[tokio::test]
async fn names_a_few_hidden_edits_and_lists_them_before_other_changes() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    for index in 0..5 {
        std::fs::write(linked.join(format!("m{index}")), "old\n").unwrap();
    }
    f.repository.git_in(&linked, &["add", "."]).await;
    f.repository
        .git_in(&linked, &["commit", "--quiet", "-m", "files"])
        .await;
    f.repository
        .git_in(
            &linked,
            &["update-index", "--assume-unchanged", "m0", "m1", "m2", "m3", "m4"],
        )
        .await;
    for index in 0..5 {
        std::fs::write(linked.join(format!("m{index}")), "edited\n").unwrap();
    }
    std::fs::write(linked.join("a-new-file"), "x").unwrap();
    let changes = f.find(&linked).await.changes.unwrap();
    assert!(changes.complete);
    let listed: Vec<(&str, bool)> = changes
        .paths
        .iter()
        .map(|change| (change.path.as_str(), change.hidden))
        .collect();
    assert_eq!(
        listed,
        [
            ("m0", true),
            ("m1", true),
            ("m2", true),
            ("m3", true),
            ("m4", true),
            ("a-new-file", false)
        ]
    );
    let refused = f.remove(&linked, false).await;
    assert_eq!(paths(&refused), ["m0", "m1", "m2", "m3", "m4", "a-new-file"]);
    assert!(refused
        .message()
        .ends_with(" Git status does not show the edits in 'm0', 'm1', 'm2' and 2 more."));
}

#[tokio::test]
async fn nothing_is_removed_when_the_check_for_hidden_edits_fails() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let mut runner = Interfering::new(&f);
    runner.broken = Some(("ls-files", GitError::Timeout));
    let context = read_worktree_context(&runner, &f.input()).await.unwrap();
    let tree = context
        .worktrees
        .iter()
        .find(|item| item.path == text(&linked))
        .unwrap();
    assert_eq!(tree.working_tree, RepositoryWorkingTree::unknown());
    for force in [false, true] {
        let action = RepositoryWorktreeAction::Remove {
            worktree_id: tree.id.clone(),
            force,
        };
        let input = WorktreeActionInput::new(f.input(), action, context.snapshot.clone());
        let result = apply_worktree_action(&runner, input).await.unwrap();
        assert_blocked(&result, Reason::Other);
        assert_eq!(result.message(), "The files Git is told to ignore in this worktree (assume-unchanged or skip-worktree) could not be checked for edits, so it cannot be removed safely. Refresh and try again.");
    }
    assert!(linked.join("file.txt").exists());
}

#[tokio::test]
async fn a_worktree_with_a_large_ignored_directory_stays_removable() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    f.repository.write(".git/info/exclude", "node_modules/\n");
    let modules = linked.join("node_modules");
    std::fs::create_dir(&modules).unwrap();
    for index in 0..20_000 {
        std::fs::write(modules.join(index.to_string()), "").unwrap();
    }
    assert_eq!(f.find(&linked).await.working_tree, RepositoryWorkingTree::counted(1));
    let before = f.context().await.snapshot;
    assert_eq!(f.context().await.snapshot, before, "the snapshot is stable");
    let state = f.state().await;
    let refused = f.remove(&linked, false).await;
    assert_blocked(&refused, Reason::Dirty);
    assert_eq!(paths(&refused), ["node_modules"]);
    assert_eq!(f.state().await, state);
    assert!(modules.join("19999").exists());
    // A nested repository is still found, however many files there are.
    let nested = modules.join("package");
    std::fs::create_dir(&nested).unwrap();
    assert_ne!(f.context().await.snapshot, before);
    f.repository.git_in(&nested, &["init", "--quiet"]).await;
    assert_blocked(&f.remove(&linked, true).await, Reason::InvalidPath);
    assert!(modules.join("19999").exists());
    std::fs::remove_dir_all(&nested).unwrap();

    assert_applied(&f.remove(&linked, true).await);
    assert!(!linked.exists() && f.state().await.2.is_empty());
}

#[tokio::test]
async fn a_worktree_with_many_untracked_files_stays_removable() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    for directory in 0..200 {
        let directory = linked.join(format!("d{directory:03}"));
        std::fs::create_dir(&directory).unwrap();
        for index in 0..100 {
            std::fs::write(directory.join(format!("{index:02}")), "x").unwrap();
        }
    }
    assert_eq!(
        f.find(&linked).await.working_tree,
        RepositoryWorkingTree::counted(20_000)
    );
    let state = f.state().await;
    let refused = f.remove(&linked, false).await;
    assert_blocked(&refused, Reason::Dirty);
    assert_eq!(paths(&refused).len(), 200);
    assert_eq!(paths(&refused)[0], "d000/00");
    assert!(refused.message().ends_with(" 200 of 20000 changed paths are listed."));
    let changes = f.find(&linked).await.changes.unwrap();
    assert_eq!((changes.paths.len(), changes.complete), (50, false));
    assert_eq!(f.state().await, state);
    // Every single file is part of the review, the last one too.
    let before = f.context().await.snapshot;
    std::fs::write(linked.join("d199/99"), "y").unwrap();
    assert_ne!(f.context().await.snapshot, before);

    assert_applied(&f.remove(&linked, true).await);
    assert!(!linked.exists() && f.state().await.2.is_empty());
}

#[tokio::test]
async fn more_changes_than_a_status_can_hold_are_local_changes_without_a_count() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let mut runner = Interfering::new(&f);
    runner.broken = Some(("status", GitError::OutputLimit(crate::error::OutputStream::Stdout)));
    let context = read_worktree_context(&runner, &f.input()).await.unwrap();
    sample("repositoryWorktreeContextSchema", &context);
    let tree = context
        .worktrees
        .iter()
        .find(|item| item.path == text(&linked))
        .unwrap();
    assert_eq!(tree.working_tree.state, WorkingTreeState::Dirty);
    assert_eq!(tree.working_tree.changed_file_count, None);
    let changes = tree.changes.as_ref().unwrap();
    assert!(changes.paths.is_empty() && !changes.complete);
    // The main worktree cannot be removed, so what a removal would discard is not sent.
    assert_eq!(context.worktrees[0].working_tree.state, WorkingTreeState::Dirty);
    assert_eq!(context.worktrees[0].changes, None);
    let remove = |force| {
        let action = RepositoryWorktreeAction::Remove {
            worktree_id: tree.id.clone(),
            force,
        };
        apply_worktree_action(
            &runner,
            WorktreeActionInput::new(f.input(), action, context.snapshot.clone()),
        )
    };
    let refused = remove(false).await.unwrap();
    assert_blocked(&refused, Reason::Dirty);
    assert!(refused
        .message()
        .ends_with(" There are too many changed paths to list."));
    assert!(linked.exists());
    assert_applied(&remove(true).await.unwrap());
    assert!(!linked.exists());
}

#[tokio::test]
async fn an_unfinished_search_for_nested_repositories_is_no_answer() {
    let f = Fixture::new().await;
    let search = |timeout| holds_another_repository(&f.repository.path, std::time::Duration::from_secs(timeout));
    assert_eq!(search(0).await.unwrap(), None);
    assert_eq!(search(60).await.unwrap(), Some(false));
}

#[cfg(unix)]
#[tokio::test]
async fn a_creation_below_a_linked_folder_returns_the_registered_id_and_path() {
    let f = Fixture::new().await;
    let head = f.repository.head().await;
    let real = f.repository.sibling("real");
    std::fs::create_dir(&real).unwrap();
    let alias = f.repository.sibling("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let mut actions = vec![
        ("one", create(&alias.join("one"), "refs/heads/feature")),
        ("two", detached(&alias.join("two"), &head)),
    ];
    for hook in [false, true] {
        if hook {
            f.hook("post-checkout", "exit 1");
            actions = vec![("three", detached(&alias.join("three"), &head))];
        }
        for (name, action) in actions.drain(..) {
            let result = f.apply(action).await;
            assert_applied(&result);
            let tree = f.find(&real.join(name)).await;
            assert_eq!(result.worktree_id(), Some(tree.id.as_str()));
            assert_eq!(result.path(), Some(tree.path.as_str()));
            assert_applied(&f.remove(&real.join(name), false).await);
        }
    }
}

#[tokio::test]
async fn the_checks_see_worktrees_beyond_the_listed_ones() {
    let f = Fixture::new().await;
    f.repository.git(&["branch", "free"]).await;
    let last = f.add("zz-last", "feature").await;
    // With the main worktree and the last one, 1,001 registrations. Git lists them by path.
    let head = f.repository.head().await;
    for index in 0..999 {
        let directory = f.repository.git_dir().join(format!("worktrees/a{index:03}"));
        std::fs::create_dir(&directory).unwrap();
        let path = f.repository.sibling(&format!("a{index:03}"));
        std::fs::write(directory.join("gitdir"), format!("{}/.git\n", path.display())).unwrap();
        std::fs::write(directory.join("commondir"), "../..\n").unwrap();
        std::fs::write(directory.join("HEAD"), format!("{head}\n")).unwrap();
    }
    let context = f.context().await;
    assert_eq!(context.worktrees.len(), WORKTREE_LIMIT);
    assert!(context.incomplete);
    assert!(!context.worktrees.iter().any(|item| item.path == text(&last)));
    // Opened in a tab, it is in the list, in the place of another.
    let input = WorktreeContextInput {
        cwd: last.clone(),
        current_worktree_path: Some(last.clone()),
        ..f.input()
    };
    let opened = read_worktree_context(&*f.repository.runner, &input).await.unwrap();
    assert_eq!(opened.worktrees.len(), WORKTREE_LIMIT);
    let current: Vec<_> = opened.worktrees.iter().filter(|item| item.is_current).collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].path, text(&last));
    assert!(opened.worktrees[0].is_main);
    assert!(f.listed().await.contains("zz-last"));
    let state = f.state().await;

    let refused = f
        .apply(create(&f.repository.sibling("second"), "refs/heads/feature"))
        .await;
    assert_blocked(&refused, Reason::CheckedOut);
    assert!(refused.message().contains(&text(&last)));
    assert_blocked(
        &f.apply(create(&last.join("inside"), "refs/heads/free")).await,
        Reason::InvalidPath,
    );
    let id = worktree_id(&f.repository.git_dir(), &text(&last));
    let remove = RepositoryWorktreeAction::Remove {
        worktree_id: id.clone(),
        force: true,
    };
    let refused = f.apply(remove).await;
    assert_blocked(&refused, Reason::Other);
    assert_eq!(refused.message(), "This worktree is not in the list, which holds the first 1,000, so its files were not reviewed. Remove it with Git in a terminal.");
    assert_eq!(f.state().await, state);
    assert!(last.join("file.txt").exists());

    let lock = |worktree_id| RepositoryWorktreeAction::Lock {
        worktree_id,
        reason: String::new(),
    };
    assert_applied(&f.apply(lock(id.clone())).await);
    assert_blocked(&f.apply(lock(id)).await, Reason::Stale);

    // A new worktree beyond the list is still reported with its registered ID.
    let created = f
        .apply(create(&f.repository.sibling("zz-new"), "refs/heads/free"))
        .await;
    assert_applied(&created);
    assert_eq!(
        created.worktree_id(),
        Some(worktree_id(&f.repository.git_dir(), &text(&f.repository.sibling("zz-new"))).as_str())
    );
}

#[tokio::test]
async fn a_nested_worktree_beyond_the_listed_ones_protects_its_parent() {
    let f = Fixture::new().await;
    let outer = f.add("outer", "feature").await;
    let inner = text(&outer.join("zz"));
    let mut runner = Interfering::new(&f);
    let main = text(&f.repository.path);
    let mut listing = format!("worktree {main}\0\0worktree {}\0detached\0\0", outer.display());
    for index in 0..999 {
        listing.push_str(&format!("worktree /missing/{index}\0detached\0\0"));
    }
    listing.push_str(&format!("worktree {inner}\0detached\0\0"));
    runner.listing = Some(listing.into_bytes());
    let context = read_worktree_context(&runner, &f.input()).await.unwrap();
    let action = RepositoryWorktreeAction::Remove {
        worktree_id: context.worktrees[1].id.clone(),
        force: true,
    };
    let input = WorktreeActionInput::new(f.input(), action, context.snapshot.clone());
    let result = apply_worktree_action(&runner, input).await.unwrap();
    assert_blocked(&result, Reason::InvalidPath);
    assert!(outer.join("file.txt").exists());
}

#[tokio::test]
async fn ignored_files_count_as_changes() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    f.repository.write(".git/info/exclude", "secret.env\n");
    std::fs::write(linked.join("secret.env"), "token").unwrap();
    assert_blocked(&f.remove(&linked, false).await, Reason::Dirty);
    assert!(linked.join("secret.env").exists());
}

#[tokio::test]
async fn reads_the_reason_of_a_lost_race_from_the_repository() {
    let f = Fixture::new().await;
    let linked = f.add("linked", "feature").await;
    let id = f.find(&linked).await.id;
    let remove = |force| RepositoryWorktreeAction::Remove {
        worktree_id: id.clone(),
        force,
    };
    let (cwd, path) = (f.repository.path.clone(), text(&linked));

    let mut runner = Interfering::new(&f);
    let (repository, target) = (cwd.clone(), path.clone());
    runner.before = Some(Box::new(move || {
        blocking_git(&repository, &["worktree", "lock", &target])
    }));
    let result = f.apply_with(&runner, remove(true)).await.unwrap();
    assert_blocked(&result, Reason::Locked);
    assert_eq!(result.message(), "Git refused to remove the locked worktree.");
    f.repository.git(&["worktree", "unlock", &path]).await;

    let mut runner = Interfering::new(&f);
    let file = linked.join("late.txt");
    runner.before = Some(Box::new(move || std::fs::write(&file, "late").unwrap()));
    let result = f.apply_with(&runner, remove(false)).await.unwrap();
    assert_blocked(&result, Reason::Dirty);
    assert_eq!(result.message(), "Git refused to remove the dirty worktree.");
    assert_eq!(std::fs::read_to_string(linked.join("late.txt")).unwrap(), "late");

    f.repository.git(&["branch", "raced"]).await;
    let mut runner = Interfering::new(&f);
    let (repository, target) = (cwd, text(&f.repository.sibling("winner")));
    runner.before = Some(Box::new(move || {
        blocking_git(&repository, &["worktree", "add", "--quiet", &target, "raced"])
    }));
    let loser = f.repository.sibling("loser");
    let result = f.apply_with(&runner, create(&loser, "refs/heads/raced")).await.unwrap();
    assert_blocked(&result, Reason::CheckedOut);
    assert!(!loser.exists());
}

#[tokio::test]
async fn an_action_without_an_exit_status_claims_nothing() {
    let f = Fixture::new().await;
    let action = || create(&f.repository.sibling("linked"), "refs/heads/feature");
    for error in [
        GitError::Timeout,
        GitError::OutputLimit(crate::error::OutputStream::Stderr),
    ] {
        let mut runner = Interfering::new(&f);
        runner.fail = Some(error);
        let result = f.apply_with(&runner, action()).await.unwrap();
        assert_blocked(&result, Reason::Other);
        assert_eq!(
            result.message(),
            "Git was stopped before it reported the result. Refresh the worktree list before retrying."
        );
    }
    let mut runner = Interfering::new(&f);
    runner.fail = Some(GitError::Cancelled);
    assert!(f.apply_with(&runner, action()).await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn reports_the_command_it_runs_and_honours_cancellation() {
    let f = Fixture::new().await;
    let path = f.repository.sibling("linked");
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let recorded = seen.clone();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let snapshot = f.context().await.snapshot;
    let mut input = WorktreeActionInput::new(f.input(), create(&path, "refs/heads/feature"), snapshot);
    input.cancel = Some(cancel);
    input.on_command = Some(Arc::new(move |args| recorded.lock().unwrap().push(args.to_vec())));
    let error = apply_worktree_action(&*f.repository.runner, input).await.unwrap_err();
    assert!(error.is_cancelled() && !path.exists());
    assert_eq!(
        *seen.lock().unwrap(),
        [git_args!["worktree", "add", "--quiet", text(&path), "feature"]]
    );
}

#[tokio::test]
async fn lists_a_bare_repository_as_the_main_entry() {
    let bare = TempRepo::init_bare().await;
    let input = WorktreeContextInput {
        repository_id: repository_id(),
        cwd: bare.path.clone(),
        common_dir: bare.path.clone(),
        current_worktree_path: None,
    };
    let context = read_worktree_context(&*bare.runner, &input).await.unwrap();
    sample("repositoryWorktreeContextSchema", &context);
    let main = &context.worktrees[0];
    assert!(main.is_main && !main.is_current && main.exists);
    assert_eq!((&main.head, &main.branch_name), (&None, &None));
    assert_eq!(main.working_tree, RepositoryWorkingTree::unavailable());
}

#[test]
fn parses_the_porcelain_list_defensively() {
    let id = "b".repeat(40);
    let long = "r".repeat(600);
    let output = format!(
        "HEAD {id}\0worktree /a b\nc\0HEAD {id}\0branch refs/heads/x\0locked\0\0worktree /d\0HEAD short\0branch refs/other/x\0prunable {long}\0future value\0worktree \0bare\0\0worktree /e\0bare"
    );
    let records = parse_worktree_list(output.as_bytes());
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].path, b"/a b\nc");
    assert_eq!(records[0].branch_full_name.as_deref(), Some("refs/heads/x"));
    assert!(records[0].locked && records[0].lock_reason.is_none());
    assert_eq!((&records[1].head, &records[1].branch_full_name), (&None, &None));
    assert_eq!(records[1].prune_reason.as_ref().unwrap().len(), 512);
    assert!(records[2].bare);
    assert!(parse_worktree_list(b"").is_empty());
}

#[test]
fn reads_git_wording_only_as_a_fallback() {
    for (kind, output, reason, message) in [
        (
            Kind::Create,
            "fatal: '/x' already exists",
            Reason::Exists,
            "Git refused the worktree because the destination or branch already exists.",
        ),
        (
            Kind::Create,
            "fatal: 'x' is already used by worktree at '/y'",
            Reason::CheckedOut,
            "That branch is already checked out in another worktree.",
        ),
        (
            Kind::Remove,
            "fatal: cannot remove a locked working tree",
            Reason::Locked,
            "Git refused to remove the locked worktree.",
        ),
        (
            Kind::Lock,
            "fatal: '/x' is already locked",
            Reason::Other,
            "Git could not lock the worktree.",
        ),
        (
            Kind::Remove,
            "fatal: '/x' contains modified or untracked files, use --force to delete it",
            Reason::Dirty,
            "Git refused to remove the dirty worktree.",
        ),
        (
            Kind::Create,
            "No such file or directory",
            Reason::InvalidPath,
            "Git rejected the worktree path.",
        ),
        (
            Kind::Create,
            "fatal: not a valid object name: x",
            Reason::NotFound,
            "The selected branch is no longer available.",
        ),
        (Kind::Prune, "", Reason::Other, "Git could not prune stale worktrees."),
    ] {
        assert_eq!(classify_failure(kind, output), (reason, message.to_owned()), "{output}");
    }
    assert_eq!(
        blocked_paths("error\n\tsrc/a b.txt\n  /absolute\n \n  ../up\nplain\n    c"),
        ["src/a b.txt", "c"]
    );
    assert_eq!(blocked_paths(&"\tx\n".repeat(300)).len(), 200);
}

#[cfg(unix)]
#[test]
fn containment_compares_whole_components() {
    let within = |parent, child| contains(Path::new(parent), Path::new(child));
    assert!(within("/a/b", "/a/b") && within("/a/b", "/a/b/c") && within("/", "/a"));
    assert!(within("/a/b", "/a/x/../b/c"));
    assert!(!within("/a/b", "/a/bc") && !within("/a/b", "/a") && !within("/a/b", "/a/b/../c"));
}

#[test]
fn requests_are_validated_like_the_contract() {
    let id = repository_id();
    let worktree_id = format!("worktree-{}", "b".repeat(64));
    let commit = "c".repeat(40);
    let request = |action: serde_json::Value| {
        serde_json::from_value::<RepositoryWorktreeActionRequest>(
            json!({ "id": id, "snapshot": "c".repeat(64), "action": action }),
        )
    };
    for action in [
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/heads/x" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/remotes/o/x", "branchName": "x" }),
        json!({ "kind": "create-detached", "path": "/w", "commitId": commit }),
        json!({ "kind": "lock", "worktreeId": worktree_id, "reason": "" }),
        json!({ "kind": "unlock", "worktreeId": worktree_id }),
        json!({ "kind": "remove", "worktreeId": worktree_id, "force": false }),
        json!({ "kind": "prune" }),
    ] {
        let value = request(action.clone()).unwrap();
        assert_eq!(value.validate(), Ok(()), "{action}");
        assert_eq!(serde_json::to_value(&value.action).unwrap(), action);
        sample("repositoryWorktreeActionRequestSchema", &value);
        sample("repositoryWorktreeActionKindSchema", &value.action.kind());
    }
    for action in [
        json!({ "kind": "create-detached", "path": "/worktree", "commitId": "HEAD~1" }),
        json!({ "kind": "create", "path": "", "sourceFullName": "refs/heads/x" }),
        json!({ "kind": "create", "path": "/w\0", "sourceFullName": "refs/heads/x" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/tags/x" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/heads/x\n" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/remotes/o/x" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/remotes/o/x", "branchName": "-D" }),
        json!({ "kind": "create", "path": "/w", "sourceFullName": "refs/heads/x", "branchName": null }),
        json!({ "kind": "lock", "worktreeId": worktree_id, "reason": "r".repeat(513) }),
        json!({ "kind": "lock", "worktreeId": worktree_id }),
        json!({ "kind": "unlock", "worktreeId": "worktree-1" }),
        json!({ "kind": "remove", "worktreeId": worktree_id }),
        json!({ "kind": "prune", "force": true }),
        json!({ "kind": "move", "worktreeId": worktree_id }),
    ] {
        assert!(
            request(action.clone()).map_or(true, |value| value.validate().is_err()),
            "{action}"
        );
    }
}
