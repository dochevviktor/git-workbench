//! Taking back a clone that did not become a submodule.
//!
//! `git submodule add` clones first and registers the submodule afterwards. When it fails or is
//! stopped in between, for example because the chosen branch does not exist, the clone stays: Git
//! then refuses to add a submodule at that path until the user deletes a folder inside `.git`.

use std::path::{Path, PathBuf};

use super::{read_options, resolve, READ_OUTPUT_LIMIT};
use crate::git::GitRun;
use crate::git_args;
use crate::repositories::unfinished_clone::{remove_tree, remove_unfinished_clone, Leftover};

/// Follows no link: something at the path itself, whatever it is.
pub(super) async fn exists(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok()
}

/// What adding a submodule will create, noted before Git runs.
pub(super) struct NewClone {
    target: PathBuf,
    /// The repository of the submodule, inside the one of its parent.
    git_dir: PathBuf,
    /// The folders above both that are not there yet, for each the deepest first.
    parents: Vec<PathBuf>,
    /// The setting that holds the URL before the submodule is registered, when it is not set yet.
    url_key: Option<String>,
}

impl NewClone {
    /// `None` when something is at the path already, or Git keeps a repository for it: then what is
    /// there is not from this action.
    pub(super) async fn at(runner: &dyn GitRun, root: &Path, path: &str) -> Option<Self> {
        let target = resolve(root, path);
        let arguments = git_args!["rev-parse", "--git-path", format!("modules/{path}")];
        let git_dir = runner
            .run(&arguments, read_options(root, READ_OUTPUT_LIMIT))
            .await
            .ok()?
            .line();
        if git_dir.is_empty() {
            return None;
        }
        let git_dir = root.join(git_dir);
        if exists(&target).await || exists(&git_dir).await {
            return None;
        }
        let mut parents = Vec::new();
        for created in [&target, &git_dir] {
            for parent in created.ancestors().skip(1) {
                if exists(parent).await {
                    break;
                }
                parents.push(parent.to_owned());
            }
        }
        let url_key = format!("submodule.{path}.url");
        let recorded = git_args!["config", "--local", "--get", url_key.as_str()];
        let recorded = runner.run(&recorded, read_options(root, READ_OUTPUT_LIMIT)).await;
        Some(Self {
            target,
            git_dir,
            parents,
            url_key: recorded.is_err().then_some(url_key),
        })
    }

    /// Removes the clone, unless its folder holds a file that is not from it. Only for a submodule
    /// that is not registered.
    pub(super) async fn remove(&self, runner: &dyn GitRun, root: &Path) -> Leftover {
        let mut left = remove_unfinished_clone(runner, &self.target).await;
        if left == Leftover::Kept {
            return left;
        }
        if exists(&self.git_dir).await {
            if !remove_tree(&self.git_dir).await {
                return Leftover::Kept;
            }
            left = Leftover::Removed;
        }
        for parent in &self.parents {
            // This removes an empty folder and nothing else.
            let _ = tokio::fs::remove_dir(parent).await;
        }
        if let Some(url_key) = &self.url_key {
            let forget = git_args!["config", "--local", "--unset", url_key.as_str()];
            let _ = runner.run(&forget, read_options(root, READ_OUTPUT_LIMIT)).await;
        }
        left
    }
}
