//! What Git printed while another module interpreted it.
//!
//! The status and diff readers hand out text. Two things are lost on the way that matter to an
//! action: the exact bytes of a diff line, and the exact name of a file whose name is not UTF-8.
//! [`Observed`] sits between such a reader and Git and keeps the raw output, so that the action
//! works on precisely what the reader saw and no command runs twice.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;

use super::super::working_tree::{RepositoryWorkingChangeArea, RepositoryWorkingChangeTarget};
use crate::error::Result;
use crate::git::{git_command_index, CommandResult, GitRun, GitVersion, RunOptions};
use crate::git_args;

const SUBMODULE_MODE: &[u8] = b"160000";
const SYMLINK_MODE: &[u8] = b"120000";

/// Git's own form of a diff. The user can configure other path prefixes, and `git apply`, which
/// always removes one directory, would then change a file of the same name one directory up. A
/// configured order would break the correspondence between files and patches, and blank context
/// lines without their marker are not accepted by [`super::selection`].
const PLAIN_DIFF: [&str; 10] = [
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.srcPrefix=a/",
    "-c",
    "diff.dstPrefix=b/",
    "-c",
    "diff.suppressBlankEmpty=false",
];

/// Runs Git through `inner`, puts every `git diff` into its plain form, and keeps the output of the
/// last `diff` and `status`.
pub(in crate::repositories) struct Observed<'a> {
    inner: &'a dyn GitRun,
    diff: Mutex<Vec<u8>>,
    status: Mutex<Vec<u8>>,
}

impl<'a> Observed<'a> {
    pub fn new(inner: &'a dyn GitRun) -> Self {
        Self {
            inner,
            diff: Mutex::default(),
            status: Mutex::default(),
        }
    }

    /// The last diff, byte for byte.
    pub fn diff(&self) -> Vec<u8> {
        std::mem::take(&mut *self.diff.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// What the last status says beyond the parsed changes.
    pub fn status(&self) -> StatusDetails {
        StatusDetails::parse(&self.status.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl GitRun for Observed<'_> {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        let command = args.get(git_command_index(args)).map(String::as_str);
        let store = match command {
            Some("diff") => &self.diff,
            Some("status") => &self.status,
            _ => return self.inner.run(args, options).await,
        };
        let result = if command == Some("diff") {
            let mut plain: Vec<String> = PLAIN_DIFF.map(String::from).to_vec();
            plain.extend_from_slice(args);
            self.inner.run(&plain, options).await
        } else {
            self.inner.run(args, options).await
        };
        let output = match &result {
            Ok(output) => output.stdout.clone(),
            // `git diff --no-index` exits with 1 when the files differ.
            Err(error) => error
                .git_command()
                .map(|command| command.stdout.clone())
                .unwrap_or_default(),
        };
        *store.lock().unwrap_or_else(PoisonError::into_inner) = output;
        result
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// The fields of a `git status --porcelain=v2 -z` output that the working-tree reader drops.
#[derive(Debug, Default)]
pub(in crate::repositories) struct StatusDetails {
    /// The names behind each displayed path that contains U+FFFD, almost always none.
    odd_names: HashMap<String, Vec<Vec<u8>>>,
    /// The submodule field of each changed submodule: `S`, then `C` for a changed commit, `M` for
    /// changed files and `U` for untracked files, each `.` when it does not apply.
    submodules: HashMap<String, String>,
    /// The modes in `HEAD`, in the index and in the working tree of each path that is a submodule or a
    /// symbolic link in one of them.
    link_modes: HashMap<String, [Vec<u8>; 3]>,
    /// Paths marked with `git add --intent-to-add`.
    pub intended: Vec<String>,
    /// Conflicted paths.
    pub unmerged: Vec<String>,
}

impl StatusDetails {
    fn parse(output: &[u8]) -> Self {
        let mut details = Self::default();
        let mut records = output.split(|byte| *byte == 0);
        while let Some(record) = records.next() {
            let fields = match record.first() {
                Some(b'1') => 8,
                Some(b'2') => 9,
                Some(b'u') => 10,
                Some(b'?' | b'!') => 1,
                _ => continue,
            };
            let mut parts = record.splitn(fields + 1, |byte| *byte == b' ');
            let head: Vec<&[u8]> = parts.by_ref().take(fields).collect();
            let Some(path) = parts.next() else {
                continue;
            };
            let shown = String::from_utf8_lossy(path);
            details.note_name(path, &shown);
            if fields == 9 {
                if let Some(origin) = records.next() {
                    details.note_name(origin, &String::from_utf8_lossy(origin));
                }
            }
            if fields == 10 {
                details.unmerged.push(shown.into_owned());
            } else if fields > 1 {
                if head[2].first() == Some(&b'S') {
                    details
                        .submodules
                        .insert(shown.to_string(), String::from_utf8_lossy(head[2]).into_owned());
                }
                let modes = [head[3], head[4], head[5]];
                if modes.iter().any(|mode| is_link_mode(mode)) {
                    details.link_modes.insert(shown.to_string(), modes.map(<[u8]>::to_vec));
                }
                // An addition, or a rename or copy, between the index and the working tree: the index
                // has an entry for the path, but no content.
                if matches!(head[1].get(1), Some(b'A' | b'R' | b'C')) {
                    details.intended.push(shown.into_owned());
                }
            }
        }
        details
    }

    fn note_name(&mut self, name: &[u8], shown: &str) {
        if shown.contains('\u{fffd}') {
            let names = self.odd_names.entry(shown.to_owned()).or_default();
            if !names.iter().any(|known| known == name) {
                names.push(name.to_vec());
            }
        }
    }

    /// The names a displayed path stands for: the path itself, unless it hides bytes that are not
    /// UTF-8. Files that are displayed alike cannot be told apart and are all returned.
    pub fn names(&self, shown: &str) -> Vec<Vec<u8>> {
        self.odd_names
            .get(shown)
            .cloned()
            .unwrap_or_else(|| vec![shown.as_bytes().to_vec()])
    }

    /// Whether the path is a file whose displayed name is not its real one.
    pub fn is_odd(&self, shown: &str) -> bool {
        self.odd_names
            .get(shown)
            .is_some_and(|names| names.len() > 1 || names.iter().any(|name| name != shown.as_bytes()))
    }

    fn modes(&self, target: &RepositoryWorkingChangeTarget) -> &[Vec<u8>] {
        match (self.link_modes.get(&target.path), target.area) {
            (Some(modes), RepositoryWorkingChangeArea::Staged) => &modes[..2],
            (Some(modes), RepositoryWorkingChangeArea::Unstaged) => &modes[1..],
            _ => &[],
        }
    }

    /// Whether one side of the change is a submodule or a symbolic link.
    pub fn is_link(&self, target: &RepositoryWorkingChangeTarget) -> bool {
        self.modes(target).iter().any(|mode| is_link_mode(mode))
    }

    /// Whether one side of the change is a submodule.
    pub fn is_submodule(&self, target: &RepositoryWorkingChangeTarget) -> bool {
        self.modes(target).iter().any(|mode| mode == SUBMODULE_MODE)
    }

    /// Whether the path is a submodule in which only files changed, not the commit it is at. The
    /// repository has nothing to record about it.
    pub fn is_only_dirty_inside(&self, shown: &str) -> bool {
        self.submodules
            .get(shown)
            .is_some_and(|state| state.as_bytes().get(1) == Some(&b'.'))
    }
}

fn is_link_mode(mode: &[u8]) -> bool {
    mode == SUBMODULE_MODE || mode == SYMLINK_MODE
}

/// Paths as the NUL-terminated records that `-z` and `--pathspec-file-nul` read.
pub(in crate::repositories) fn nul_terminated<Name: AsRef<[u8]>>(names: impl IntoIterator<Item = Name>) -> Vec<u8> {
    let mut data = Vec::new();
    for name in names {
        data.extend_from_slice(name.as_ref());
        data.push(0);
    }
    data
}

/// Records the current state of exactly the files on standard input, whether they are new, changed
/// or deleted. Unlike `git add`, whose paths also select what is below them, this never takes in the
/// files of a directory that has replaced a deleted file, it reads any number of names, and a name
/// Git refuses to track is passed over instead of failing the rest. The index is written once.
pub(in crate::repositories) fn stage_arguments() -> Vec<String> {
    git_args!["update-index", "--add", "--remove", "--replace", "-z", "--stdin"]
}
