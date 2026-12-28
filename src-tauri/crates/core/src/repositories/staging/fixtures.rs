//! Helpers for the tests of this module and of the partial stashes.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::super::diff::{
    read_repository_diff, ReadRepositoryDiffInput, RepositoryDiff, RepositoryDiffOptions, RepositoryDiffTarget,
};
use super::super::working_tree::{
    read_working_changes, ReadWorkingChangesInput, RepositoryWorkingChangeArea, RepositoryWorkingChangeTarget,
    RepositoryWorkingChanges,
};
use super::{
    apply_working_change, preview_discard, ApplyWorkingChangeInput, PreviewDiscardInput, RepositoryDiscardPreview,
    RepositoryWorkingChangeAction, RepositoryWorkingChangeSelection,
};
use crate::error::Result;
use crate::git::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::testing::TempRepo;

pub use RepositoryWorkingChangeAction::{Discard, Stage, Unstage};
pub use RepositoryWorkingChangeArea::{Ignored, Staged, Unstaged, Untracked};

pub type Selection = RepositoryWorkingChangeSelection;
pub type Target = RepositoryWorkingChangeTarget;

pub const FILE: Selection = Selection::File {};

pub fn repository_id() -> String {
    format!("repo-{}", "c".repeat(64))
}

pub fn target(area: RepositoryWorkingChangeArea, path: &str) -> Target {
    Target {
        area,
        path: path.to_owned(),
        previous_path: None,
    }
}

pub fn renamed(area: RepositoryWorkingChangeArea, path: &str, previous: &str) -> Target {
    Target {
        previous_path: Some(previous.to_owned()),
        ..target(area, path)
    }
}

pub fn hunk(hunk: u32) -> Selection {
    Selection::Hunk {
        hunk,
        context_lines: None,
        entire_file: None,
    }
}

pub fn lines(hunk: u32, line_indexes: &[u32]) -> Selection {
    Selection::Lines {
        hunk,
        line_indexes: line_indexes.to_vec(),
        context_lines: None,
        entire_file: None,
    }
}

/// The index of a line, marker included, within a hunk.
pub fn line_index(content: &str, hunk: usize, line: &str) -> u32 {
    let mut hunks = content.split("\n@@ -").skip(1);
    let body = hunks.nth(hunk).expect("the hunk exists");
    let position = body.split('\n').skip(1).position(|candidate| candidate == line);
    position.unwrap_or_else(|| panic!("{line:?} is not in {body:?}")) as u32
}

pub async fn diff(repository: &TempRepo, target: &Target) -> RepositoryDiff {
    diff_with(repository, target, RepositoryDiffOptions::default()).await
}

pub async fn diff_with(repository: &TempRepo, target: &Target, options: RepositoryDiffOptions) -> RepositoryDiff {
    let target = RepositoryDiffTarget::from(target.clone());
    let input = ReadRepositoryDiffInput::new(repository_id(), &repository.path, target).options(options);
    read_repository_diff(&*repository.runner, input).await.unwrap()
}

pub fn request(
    cwd: &Path,
    action: RepositoryWorkingChangeAction,
    targets: &[Target],
    snapshot: Option<String>,
    selection: Selection,
) -> ApplyWorkingChangeInput {
    ApplyWorkingChangeInput {
        repository_id: repository_id(),
        cwd: cwd.to_owned(),
        action,
        targets: targets.to_vec(),
        snapshot,
        selection,
    }
}

pub async fn apply(
    repository: &TempRepo,
    action: RepositoryWorkingChangeAction,
    target: &Target,
    snapshot: Option<String>,
    selection: Selection,
) -> Result<()> {
    let input = request(
        &repository.path,
        action,
        std::slice::from_ref(target),
        snapshot,
        selection,
    );
    apply_working_change(&*repository.runner, &input).await
}

/// Applies a whole-file action to several files without a token.
pub async fn apply_all(repository: &TempRepo, action: RepositoryWorkingChangeAction, targets: &[Target]) -> Result<()> {
    let input = request(&repository.path, action, targets, None, FILE);
    apply_working_change(&*repository.runner, &input).await
}

pub async fn preview(
    repository: &TempRepo,
    targets: &[Target],
    selection: Option<Selection>,
) -> Result<RepositoryDiscardPreview> {
    let input = PreviewDiscardInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        targets: targets.to_vec(),
        selection,
    };
    preview_discard(&*repository.runner, &input).await
}

/// Previews and discards whole files.
pub async fn discard(repository: &TempRepo, targets: &[Target]) -> Result<()> {
    let snapshot = preview(repository, targets, None).await?.snapshot;
    let input = request(&repository.path, Discard, targets, Some(snapshot), FILE);
    apply_working_change(&*repository.runner, &input).await
}

pub async fn changes(repository: &TempRepo) -> RepositoryWorkingChanges {
    let input = ReadWorkingChangesInput::new(repository_id(), &repository.path).untracked(true);
    read_working_changes(&*repository.runner, input).await.unwrap()
}

/// The bytes of an object, for example `:file.txt`.
pub async fn blob(repository: &TempRepo, object: &str) -> Vec<u8> {
    repository.try_git(&["cat-file", "blob", object]).await.unwrap().stdout
}

pub fn bytes(repository: &TempRepo, path: &str) -> Vec<u8> {
    std::fs::read(repository.path.join(path)).unwrap()
}

/// `line 1`, `line 2`, ... with line feeds.
pub fn numbered(count: usize) -> String {
    (1..=count).map(|number| format!("line-{number}\n")).collect()
}

type Interruption = Box<dyn Fn(&str) + Send + Sync>;

/// Records the commands that run, and lets a test act before one of them.
pub struct Recorder {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Vec<String>>>,
    before: Option<Interruption>,
}

impl Recorder {
    pub fn new(repository: &TempRepo) -> Self {
        Self {
            inner: repository.runner.clone(),
            calls: Mutex::default(),
            before: None,
        }
    }

    /// Calls `action` with the name of each Git command before it runs.
    pub fn before(repository: &TempRepo, action: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            before: Some(Box::new(action)),
            ..Self::new(repository)
        }
    }

    /// The commands so far, without global options.
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub fn names(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call[0].clone()).collect()
    }
}

#[async_trait]
impl GitRun for Recorder {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let command = args[git_command_index(args)..].to_vec();
        if let Some(before) = &self.before {
            before(&command[0]);
        }
        self.calls.lock().unwrap().push(command);
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}
