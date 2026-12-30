//! The journal of a stash application, and the rollback it makes possible.
//!
//! `git stash apply` can stop half way: some paths applied, others conflicted. Git keeps no record
//! of what the application touched, so before the application starts this module writes one into
//! the Git directory: where `HEAD` was, which stash is being applied, which tracked paths it may
//! change and which files it may create. With that record an interrupted application can be
//! finished (the record is removed), aborted (exactly the recorded paths are put back) or, when
//! the application followed a checkout, taken back to the branch it came from. The stash itself
//! is never dropped here.

pub(crate) mod journal_file;

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use self::journal_file::{read_regular_file, remove_if_present, temporary_sibling, write_new_private_file, LiteralOne};
use super::files_in_the_way::{refuse_overwriting_ignored, Incoming, KEEP_IGNORED};
use super::history_operation::{read_hidden_edits, shown_hidden_edits, HiddenEdit, HIDDEN_LISTING_LIMIT};
use super::staging::{nul_terminated, shown_paths};
use super::working_tree::is_revision_path;
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::is_object_id;
use crate::text::utf16_len;

/// The journal's name inside the Git directory of the worktree the stash is applied in.
pub const STASH_APPLICATION_FILE: &str = "git-workbench-stash-apply.json";

const JOURNAL_SIZE_LIMIT: u64 = 1024 * 1024;
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const BEGIN_TIMEOUT_MS: u64 = 15_000;
const ROLLBACK_TIMEOUT_MS: u64 = 120_000;

/// The most paths a journal lists in each of its two scopes.
const PATH_LIMIT: usize = 10_000;

/// The branch a checkout left before its saved changes were reapplied on the new branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StashCheckoutOrigin {
    /// The short name of the branch that was checked out before (1 to 4,096 UTF-16 code units,
    /// not starting with a dash).
    pub branch: String,
    /// The commit that branch pointed at. A return is refused once the branch has moved.
    pub commit: String,
}

/// The record of one stash application in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashApplication {
    /// `HEAD` when the application began. An abort is refused once `HEAD` has moved.
    pub head: String,
    /// The stash commit being applied.
    pub source: String,
    /// Paths the stash changes that exist in `HEAD`: an abort restores them from `HEAD`, in the
    /// index and in the working tree.
    pub paths: Vec<String>,
    /// Paths the stash adds that existed neither in `HEAD` nor in the index nor in the working
    /// tree: an abort removes them. A file that was already there is in neither list and is never
    /// touched.
    pub created_paths: Vec<String>,
    /// Present when the application reapplies changes saved around a checkout.
    pub checkout_from: Option<StashCheckoutOrigin>,
    /// The branch checked out when the application began. `None` when the application did not
    /// follow a checkout, `Some(None)` for a detached `HEAD`, otherwise the full reference name.
    pub checkout_branch: Option<Option<String>>,
    /// Set once a return to the original branch has rolled the application back, so that a
    /// restarted return does not roll back or check out a second time.
    pub returning: bool,
}

impl StashApplication {
    /// Whether the record satisfies every bound of its format. One that does not is neither
    /// written nor accepted when read.
    pub fn is_valid(&self) -> bool {
        is_object_id(&self.head)
            && is_object_id(&self.source)
            && self.paths.len() <= PATH_LIMIT
            && self.created_paths.len() <= PATH_LIMIT
            && self
                .paths
                .iter()
                .chain(&self.created_paths)
                .all(|path| is_stash_path(path))
            && self.checkout_from.as_ref().is_none_or(|origin| {
                (1..=4_096).contains(&utf16_len(&origin.branch))
                    && !origin.branch.starts_with('-')
                    && is_object_id(&origin.commit)
            })
            && self
                .checkout_branch
                .as_ref()
                .and_then(Option::as_deref)
                .is_none_or(|branch| branch.starts_with("refs/heads/"))
    }
}

fn has_git_component(path: &str) -> bool {
    path.split('/').any(|part| part.to_lowercase() == ".git")
}

/// A path a rollback may restore or delete: relative, normalized, not empty, and never inside a
/// `.git` directory, whatever the case of its name.
fn is_stash_path(path: &str) -> bool {
    is_revision_path(path) && !path.is_empty() && !has_git_component(path)
}

/// The record as it is stored: format marker first, then the fields in their fixed order.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Document {
    version: LiteralOne,
    head: String,
    source: String,
    paths: Vec<String>,
    created_paths: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    checkout_from: Option<StashCheckoutOrigin>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::nullable_optional"
    )]
    checkout_branch: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    returning: Option<bool>,
}

impl From<Document> for StashApplication {
    fn from(document: Document) -> Self {
        Self {
            head: document.head,
            source: document.source,
            paths: document.paths,
            created_paths: document.created_paths,
            checkout_from: document.checkout_from,
            checkout_branch: document.checkout_branch,
            returning: document.returning.unwrap_or(false),
        }
    }
}

impl From<&StashApplication> for Document {
    fn from(journal: &StashApplication) -> Self {
        Self {
            version: LiteralOne,
            head: journal.head.clone(),
            source: journal.source.clone(),
            paths: journal.paths.clone(),
            created_paths: journal.created_paths.clone(),
            checkout_from: journal.checkout_from.clone(),
            checkout_branch: journal.checkout_branch.clone(),
            returning: journal.returning.then_some(true),
        }
    }
}

/// Reads the record of the application in progress. `Ok(None)` means there is none.
///
/// A record that exists but cannot be trusted (not a regular file, larger than 1 MiB, not the
/// expected document, or naming a path a rollback must never touch) is the expected failure
/// `OPERATION_FAILED`: the caller must not treat it as "no application in progress".
pub async fn read_stash_application(git_dir: &Path) -> Result<Option<StashApplication>> {
    let unreadable = || {
        Error::operation_failed("The saved stash-application state could not be read. Its Git stash has been retained.")
    };
    let text = match read_regular_file(&git_dir.join(STASH_APPLICATION_FILE), JOURNAL_SIZE_LIMIT).await {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    serde_json::from_str::<Document>(&text)
        .ok()
        .map(StashApplication::from)
        .filter(StashApplication::is_valid)
        .map(Some)
        .ok_or_else(unreadable)
}

fn options(cwd: &Path, timeout_ms: u64) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(timeout_ms)
        .max_output_bytes(OUTPUT_LIMIT)
}

/// The non-empty fields of NUL-separated output.
fn nul_separated(output: &[u8]) -> impl Iterator<Item = String> + '_ {
    output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned())
}

/// The branch `HEAD` names, or `None` when it is detached or cannot be read.
async fn current_branch(runner: &dyn GitRun, options: RunOptions) -> Option<String> {
    runner
        .run(&git_args!["symbolic-ref", "--quiet", "HEAD"], options)
        .await
        .ok()
        .map(|result| result.text().trim().to_owned())
}

/// Every path the stash commit `source` changes, some of them more than once.
async fn stash_paths(runner: &dyn GitRun, source: &str, options: &RunOptions) -> Result<Vec<String>> {
    let shown = runner
        .run(&git_args!["show", "-s", "--format=%P", source], options.clone())
        .await?
        .text();
    let third = shown.trim().split(' ').nth(2).filter(|parent| !parent.is_empty());
    let diff = |other: String| {
        git_args![
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "-r",
            "-z",
            format!("{source}^1"),
            other,
            "--",
        ]
    };
    let mut changed: Vec<String> =
        nul_separated(&runner.run(&diff(source.to_owned()), options.clone()).await?.stdout).collect();
    // A staged edit can have been undone in the working file; it still belongs to rollback scope.
    changed.extend(nul_separated(
        &runner.run(&diff(format!("{source}^2")), options.clone()).await?.stdout,
    ));
    if let Some(third) = third {
        changed.extend(nul_separated(
            &runner
                .run(&git_args!["ls-tree", "-r", "--name-only", "-z", third], options.clone())
                .await?
                .stdout,
        ));
    }
    Ok(changed)
}

/// Every edited file that Git was told to ignore changes to, with either mark.
async fn hidden_edits(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<HiddenEdit>> {
    let limits = options(cwd, ROLLBACK_TIMEOUT_MS).max_output_bytes(HIDDEN_LISTING_LIMIT);
    read_hidden_edits(runner, cwd, limits).await
}

fn among<'a>(mut edits: Vec<HiddenEdit>, paths: impl Iterator<Item = &'a String>) -> Vec<HiddenEdit> {
    let paths: HashSet<&str> = paths.map(String::as_str).collect();
    edits.retain(|edit| paths.contains(edit.path.as_str()));
    edits
}

/// Refuses to apply the stash commit `source` while it changes a file with an edit that Git was
/// told to ignore, or has a file where one is that Git ignores. [`begin_stash_application`] does
/// this itself; a caller that changes something before it asks first.
///
/// Git replaces an ignored file without a word. It would refuse the rest too, but only after the
/// application is recorded, and with words about local changes that no list shows. Aborting the
/// application would then restore the file over the edit.
pub(super) async fn refuse_stash_over_edits(runner: &dyn GitRun, cwd: &Path, source: &str) -> Result<()> {
    let edits = async {
        let edits = hidden_edits(runner, cwd).await?;
        if edits.is_empty() {
            return Ok(edits);
        }
        let listing = options(cwd, BEGIN_TIMEOUT_MS).max_output_bytes(HIDDEN_LISTING_LIMIT);
        let paths = stash_paths(runner, source, &listing).await?;
        Ok::<_, Error>(among(edits, paths.iter()))
    };
    match edits.await {
        Ok(edits) if edits.is_empty() => {
            let incoming = Incoming::Stash(source);
            match refuse_overwriting_ignored(runner, cwd, incoming, "applying the stash").await? {
                Some(refusal) => Err(Error::operation_failed(format!(
                    "{refusal} The saved changes are retained."
                ))),
                None => Ok(()),
            }
        }
        Ok(edits) => Err(Error::operation_failed(format!(
            "Git is set to ignore changes to {}, which the saved changes also contain, so they were not applied. \
             Clear that setting with git update-index (--no-assume-unchanged or --no-skip-worktree), then commit, \
             stash, or restore them. The saved changes are retained.",
            shown_hidden_edits(&edits)
        ))),
        Err(_) => Err(Error::operation_failed(
            "The files Git is set to ignore changes to could not be checked for edits, so the saved changes were \
             not applied. They are retained.",
        )),
    }
}

/// Persist provenance and exact rollback scope before the application can change the index.
///
/// `source` is the stash commit about to be applied in `cwd`. `checkout_from` is given when the
/// application reapplies changes that were saved around a checkout; it enables
/// [`return_from_stash_checkout`].
///
/// Fails with `OPERATION_FAILED` while an earlier application is still recorded, when the stash
/// changes a file with an edit that Git was told to ignore, when it adds one that is staged here but
/// missing on disk, or when it changes more files than the record holds, with `INVALID_REQUEST` when
/// it names a path inside a `.git` directory, and with an internal error when Git fails. Nothing is
/// recorded in any of those cases.
pub async fn begin_stash_application(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    source: &str,
    checkout_from: Option<StashCheckoutOrigin>,
) -> Result<()> {
    if read_stash_application(git_dir).await?.is_some() {
        return Err(Error::operation_failed(
            "Finish or abort the previous stash application first.",
        ));
    }
    let options = options(cwd, BEGIN_TIMEOUT_MS);
    // A repository of any size lists its files here.
    let listing = options.clone().max_output_bytes(HIDDEN_LISTING_LIMIT);
    let head = runner
        .run(&git_args!["rev-parse", "--verify", "HEAD"], options.clone())
        .await?
        .text()
        .trim()
        .to_owned();
    refuse_stash_over_edits(runner, cwd, source).await?;
    let changed = stash_paths(runner, source, &listing).await?;
    let head_tree = runner
        .run(
            &git_args!["ls-tree", "-r", "--name-only", "-z", head.as_str()],
            listing.clone(),
        )
        .await?;
    let head_paths: HashSet<String> = nul_separated(&head_tree.stdout).collect();
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    let mut created_paths = Vec::new();
    for path in changed {
        if !seen.insert(path.clone()) {
            continue;
        }
        if !is_revision_path(&path) {
            return Err(Error::internal("The stash contains a path that is not normalized."));
        }
        if has_git_component(&path) {
            return Err(Error::invalid_request("The stash contains an unsafe path."));
        }
        if head_paths.contains(&path) {
            paths.push(path);
        } else if tokio::fs::symlink_metadata(cwd.join(&path)).await.is_err() {
            created_paths.push(path);
        }
    }
    if !created_paths.is_empty() {
        // A rollback removes these paths. One that is staged without its file would lose the only
        // place its content is in.
        let index = runner.run(&git_args!["ls-files", "-z"], listing).await?;
        let index: HashSet<String> = nul_separated(&index.stdout).collect();
        let staged: Vec<String> = created_paths
            .iter()
            .filter(|path| index.contains(*path))
            .cloned()
            .collect();
        if !staged.is_empty() {
            let (verb, them) = if staged.len() == 1 {
                ("is", "it")
            } else {
                ("are", "them")
            };
            return Err(Error::operation_failed(format!(
                "{} {verb} staged, but not in the working folder. Restore or unstage {them} before applying the saved \
                 changes, which are retained.",
                shown_paths(&staged)
            )));
        }
    }
    let checkout_branch = match checkout_from {
        Some(_) => Some(current_branch(runner, options).await),
        None => None,
    };
    let journal = StashApplication {
        head,
        source: source.to_owned(),
        paths,
        created_paths,
        checkout_from,
        checkout_branch,
        returning: false,
    };
    save_journal(git_dir, &journal).await
}

async fn save_journal(git_dir: &Path, journal: &StashApplication) -> Result<()> {
    let contents = serde_json::to_vec(&Document::from(journal))?;
    // The record is read back before anything is undone, so it has to stay within what is read.
    if journal.paths.len() > PATH_LIMIT
        || journal.created_paths.len() > PATH_LIMIT
        || contents.len() as u64 > JOURNAL_SIZE_LIMIT
    {
        return Err(Error::operation_failed(
            "These saved changes touch more files than can be put back safely, so they were not applied. Apply them \
             with git stash apply instead.",
        ));
    }
    if !journal.is_valid() {
        return Err(Error::internal("The stash application could not be recorded."));
    }
    let temporary = temporary_sibling(git_dir, STASH_APPLICATION_FILE);
    let result = async {
        write_new_private_file(&temporary, &contents).await?;
        tokio::fs::rename(&temporary, git_dir.join(STASH_APPLICATION_FILE)).await
    }
    .await;
    if result.is_err() {
        let _ = remove_if_present(&temporary).await;
    }
    Ok(result?)
}

/// Forgets the application: it completed, or the user resolved what it left behind. A record that
/// is already gone is not an error.
pub async fn finish_stash_application(git_dir: &Path) -> Result<()> {
    Ok(remove_if_present(&git_dir.join(STASH_APPLICATION_FILE)).await?)
}

/// Forgets an application that failed without changing anything, so that nothing is left to finish
/// or abort. Expects that no tracked file is changed now, as was so when the application began.
///
/// Returns whether that was the case: no file the application would have created is there. A record
/// that cannot be read or removed stays, and Recovery offers what it always does.
pub async fn forget_refused_stash_application(git_dir: &Path, cwd: &Path) -> bool {
    let Ok(Some(journal)) = read_stash_application(git_dir).await else {
        return false;
    };
    for path in &journal.created_paths {
        match tokio::fs::symlink_metadata(cwd.join(path)).await {
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            _ => return false,
        }
    }
    finish_stash_application(git_dir).await.is_ok()
}

/// Undoes a recorded application: the recorded tracked paths are restored from `HEAD` in the index
/// and the working tree, the files it created are removed, and everything else is left alone.
/// Without a record this does nothing.
///
/// Every check happens before the first change. The rollback is refused with `STALE_SNAPSHOT`
/// when `HEAD` (or, after a checkout, the checked-out branch) is no longer what was recorded, and
/// with `OPERATION_FAILED` when a recorded path now leads through something that is not a real
/// directory, is occupied by a directory, or holds an edit that Git was told to ignore: the state
/// the user reviewed does not mention such an edit. `retain_journal` keeps the record for a caller
/// that continues with another step.
pub async fn abort_stash_application(
    runner: &dyn GitRun,
    cwd: &Path,
    git_dir: &Path,
    retain_journal: bool,
) -> Result<()> {
    let Some(journal) = read_stash_application(git_dir).await? else {
        return Ok(());
    };
    let options = options(cwd, ROLLBACK_TIMEOUT_MS);
    let head = runner
        .run(&git_args!["rev-parse", "--verify", "HEAD"], options.clone())
        .await?
        .text()
        .trim()
        .to_owned();
    if head != journal.head {
        return Err(Error::stale_snapshot(
            "HEAD moved since the stash was applied. Resolve the remaining files and finish the application.",
        ));
    }
    if journal.checkout_from.is_some() {
        let branch = current_branch(runner, options.clone()).await;
        if journal.checkout_branch.as_ref() != Some(&branch) {
            return Err(Error::stale_snapshot(
                "The checked-out branch changed since the stash was applied.",
            ));
        }
    }
    let mut directories = HashSet::new();
    // Preflight every affected path before restoring anything. Never traverse a replaced directory.
    for path in journal.paths.iter().chain(&journal.created_paths) {
        let mut parent = cwd.to_owned();
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        for part in parts {
            parent.push(part);
            // `symlink_metadata` does not follow a link, so a link to a directory is not one.
            if tokio::fs::symlink_metadata(&parent)
                .await
                .is_ok_and(|details| !details.is_dir())
            {
                return Err(Error::operation_failed(
                    "A stash path now traverses a symlink. Resolve that path before aborting.",
                ));
            }
        }
        if tokio::fs::symlink_metadata(cwd.join(path))
            .await
            .is_ok_and(|details| details.is_dir())
        {
            directories.insert(path.as_str());
        }
    }
    let submodules = submodules_among(runner, &journal, &directories, &options).await?;
    if submodules.len() < directories.len() {
        return Err(Error::operation_failed(
            "A directory now occupies an affected stash path. Move its contents before aborting.",
        ));
    }
    let recorded = journal.paths.iter().chain(&journal.created_paths);
    match hidden_edits(runner, cwd).await.map(|edits| among(edits, recorded)) {
        Ok(edits) if edits.is_empty() => {}
        Ok(edits) => {
            return Err(Error::operation_failed(format!(
                "Git is set to ignore changes to {}, and undoing the stash application would overwrite them. Copy \
                 them elsewhere, then clear that setting with git update-index (--no-assume-unchanged or \
                 --no-skip-worktree). The stash is retained.",
                shown_hidden_edits(&edits)
            )));
        }
        Err(_) => {
            return Err(Error::operation_failed(
                "The files Git is set to ignore changes to could not be checked for edits, so nothing was undone. \
                 The stash is retained.",
            ));
        }
    }
    // A stash can hold more paths than a command line does.
    if !journal.paths.is_empty() {
        let args = git_args![
            "--literal-pathspecs",
            "restore",
            format!("--source={}", journal.head),
            "--staged",
            "--worktree",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ];
        runner
            .run(&args, options.clone().stdin(nul_terminated(&journal.paths)))
            .await?;
    }
    if !journal.created_paths.is_empty() {
        let args = git_args!["update-index", "--force-remove", "-z", "--stdin"];
        runner
            .run(&args, options.clone().stdin(nul_terminated(&journal.created_paths)))
            .await?;
    }
    for path in &journal.created_paths {
        if submodules.contains(path.as_str()) {
            // Git created the folder. With something in it, it stays.
            let _ = tokio::fs::remove_dir(cwd.join(path)).await;
        } else {
            remove_if_present(&cwd.join(path)).await?;
        }
    }
    if !retain_journal {
        finish_stash_application(git_dir).await?;
    }
    Ok(())
}

/// Those of the `directories` at recorded paths that are submodules: Git restores their index entries
/// and leaves their folders alone. What the stash created, the stash knows.
async fn submodules_among<'a>(
    runner: &dyn GitRun,
    journal: &'a StashApplication,
    directories: &HashSet<&str>,
    options: &RunOptions,
) -> Result<HashSet<&'a str>> {
    let mut found = HashSet::new();
    for (commit, paths) in [
        (&journal.head, &journal.paths),
        (&journal.source, &journal.created_paths),
    ] {
        let paths = || {
            paths
                .iter()
                .map(String::as_str)
                .filter(|path| directories.contains(path))
        };
        if paths().next().is_none() {
            continue;
        }
        let args = git_args!["ls-tree", "-r", "-z", commit.as_str()];
        let listing = options.clone().max_output_bytes(HIDDEN_LISTING_LIMIT);
        let tree = runner.run(&args, listing).await?;
        let submodules: HashSet<String> = nul_separated(&tree.stdout)
            .filter(|entry| entry.starts_with("160000 "))
            .filter_map(|entry| Some(entry.split_once('\t')?.1.to_owned()))
            .collect();
        found.extend(paths().filter(|path| submodules.contains(*path)));
    }
    Ok(found)
}

/// Return only to the recorded, unchanged source branch; never force checkout or reset that branch.
///
/// Undoes the recorded application, checks the original branch out again and applies the stash
/// there, index included, then forgets the application. The step that was reached is recorded, so
/// a return interrupted after the checkout continues with the reapplication instead of rolling
/// back twice.
///
/// Fails with `OPERATION_FAILED` when the record has no checkout to return to, or when the
/// original branch turns out to have local changes of its own; with `STALE_SNAPSHOT` when that
/// branch moved, was deleted, is checked out in another worktree, or changed during the checkout.
/// The stash is retained in every case.
pub async fn return_from_stash_checkout(runner: &dyn GitRun, cwd: &Path, git_dir: &Path) -> Result<()> {
    let journal = read_stash_application(git_dir).await?;
    let Some((journal, origin)) = journal.and_then(|journal| {
        let origin = journal.checkout_from.clone()?;
        Some((journal, origin))
    }) else {
        return Err(Error::operation_failed(
            "This stash application has no checkout to return to.",
        ));
    };
    let options = options(cwd, ROLLBACK_TIMEOUT_MS);
    let origin_ref = format!("refs/heads/{}", origin.branch);
    let branch = current_branch(runner, options.clone()).await;
    let listed = runner
        .run(
            &git_args![
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(worktreepath)",
                origin_ref.as_str(),
            ],
            options.clone(),
        )
        .await?
        .text();
    let original = listed
        .split('\n')
        .map(|line| line.split('\0').collect::<Vec<_>>())
        .find(|row| row.first() == Some(&origin_ref.as_str()));
    let on_origin = branch.as_deref() == Some(origin_ref.as_str());
    let unchanged = original.as_ref().is_some_and(|row| {
        row.get(1) == Some(&origin.commit.as_str())
            && (row.get(2).is_none_or(|worktree| worktree.is_empty()) || on_origin)
    });
    if !unchanged {
        return Err(Error::stale_snapshot(
            "The original branch moved, was deleted, or is checked out in another worktree. The stash is retained.",
        ));
    }
    if !journal.returning || !on_origin {
        abort_stash_application(runner, cwd, git_dir, true).await?;
        save_journal(
            git_dir,
            &StashApplication {
                returning: true,
                ..journal.clone()
            },
        )
        .await?;
        runner
            .run(
                &git_args![
                    "checkout",
                    "--no-recurse-submodules",
                    KEEP_IGNORED,
                    origin.branch.as_str(),
                    "--"
                ],
                options.clone(),
            )
            .await?;
    }
    let head_args = git_args!["rev-parse", "--verify", "HEAD"];
    let branch_args = git_args!["symbolic-ref", "--quiet", "HEAD"];
    let (returned_head, returned_branch) = tokio::try_join!(
        runner.run(&head_args, options.clone()),
        runner.run(&branch_args, options.clone()),
    )?;
    if returned_head.text().trim() != origin.commit || returned_branch.text().trim() != origin_ref {
        return Err(Error::stale_snapshot(
            "The original branch changed during checkout. Its saved changes have not been reapplied; the stash is retained.",
        ));
    }
    // A failed/restarted return must not apply twice over an already restored or edited worktree.
    let dirty = runner
        .run(
            &git_args![
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=all"
            ],
            options.clone(),
        )
        .await?;
    if !dirty.text().trim().is_empty() {
        return Err(Error::operation_failed(
            "The original branch has local changes. Review them and continue the stash application; the saved stash is retained.",
        ));
    }
    refuse_stash_over_edits(runner, cwd, &journal.source).await?;
    runner
        .run(
            &git_args!["stash", "apply", "--index", journal.source.as_str()],
            options,
        )
        .await?;
    finish_stash_application(git_dir).await
}

#[cfg(test)]
mod tests;
