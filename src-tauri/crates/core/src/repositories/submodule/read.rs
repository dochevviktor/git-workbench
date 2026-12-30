//! Reading the submodules of a repository and of its submodules.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    fit_contract, is_safe_submodule_path, read_options, resolve, safe_directory_path, submodule_id,
    ReadSubmoduleContextInput, RepositorySubmodule, RepositorySubmoduleContext, RepositorySubmoduleParentStatus,
    RepositorySubmoduleRevisions, RepositorySubmoduleState, RepositorySubmoduleStatusCode, READ_OUTPUT_LIMIT,
};
use crate::error::{Error, Result};
use crate::git::{redact_url_credentials, GitRun};
use crate::git_args;
use crate::ipc::validate::{is_object_id, is_repository_id};
use crate::process::canonicalize;
use crate::repositories::history_operation::read_hidden_edits;
use crate::repositories::topology_paths::topology_path_fingerprint;
use crate::repositories::working_tree::{is_revision_path, parse_working_tree_status, RawWorkingChangeKind};

const SUBMODULE_LIMIT: usize = 1_000;
const DEPTH_LIMIT: usize = 16;
const CHILD_PATH_LIMIT: usize = 10_000;
const CHILD_COUNT_LIMIT: usize = 100_000;
/// Enough for about 300,000 changed or ignored files.
const CHILD_STATUS_LIMIT: usize = 32 * 1024 * 1024;
/// For listings that grow with the repository. An index entry takes about 85 bytes.
pub(super) const LISTING_LIMIT: usize = 256 * 1024 * 1024;

static DEFINITION_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^submodule\.([^\n\r\x{2028}\x{2029}]+)\.(path|url|branch)$").expect("a valid built-in pattern")
});

/// One `[submodule "name"]` section of `.gitmodules`.
struct Definition {
    section: String,
    /// `None` until a usable path is seen.
    path: Option<String>,
    url: String,
    branch: Option<String>,
}

/// The two status columns the owning repository prints for a gitlink.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ParentStatus {
    index: char,
    worktree: char,
}

impl ParentStatus {
    const CLEAN: Self = Self {
        index: '.',
        worktree: '.',
    };
    /// Git could not compute it.
    const UNREADABLE: Self = Self {
        index: 'X',
        worktree: 'X',
    };
}

#[derive(Default)]
struct ChildState {
    exists: bool,
    head: Option<String>,
    branch: Option<String>,
    dirty_paths: Vec<String>,
    /// `None` for an initialized child that could not be inspected.
    dirty_file_count: Option<u32>,
    missing_expected_revision: bool,
    ignored_paths: Vec<String>,
    fingerprint: String,
    /// Something in the child itself could not be read.
    unreadable: bool,
}

impl ChildState {
    /// Something is there, but not the submodule's own repository.
    fn uninitialized() -> Self {
        Self {
            exists: true,
            ..Self::default()
        }
    }

    fn unreadable() -> Self {
        Self {
            unreadable: true,
            ..Self::uninitialized()
        }
    }
}

/// The gitlinks of one repository.
struct Level {
    definitions: Vec<Definition>,
    head: Vec<(String, String)>,
    index: Vec<(String, Option<String>)>,
}

#[derive(Default)]
struct Collected {
    submodules: Vec<RepositorySubmodule>,
    fingerprints: Vec<String>,
    truncated: bool,
}

/// Reads gitlinks and child repositories separately. The parent stores a commit ID, while the
/// child can point elsewhere and have its own dirty worktree.
///
/// Read only, and without optional locks. Child repositories that are initialized are entered up
/// to 16 levels deep; a child that is a symbolic link, or lies behind one, is never entered and
/// reads as `missing`. Entries of `.gitmodules` with an unusable path are left out.
///
/// A child that cannot be inspected, because its index or its `.gitmodules` is damaged for example,
/// is listed as `unknown` without a file count and without the submodules in it that could not be
/// read; the rest of the list is complete. So is a child with a value too long for the contract. The
/// call fails when the opened repository itself cannot be read.
pub async fn read_submodule_context(
    runner: &dyn GitRun,
    input: &ReadSubmoduleContextInput,
) -> Result<RepositorySubmoduleContext> {
    let mut collected = Collected::default();
    visit(runner, input, None, 0, &mut collected).await?;
    let Collected {
        submodules,
        fingerprints,
        truncated,
    } = collected;

    let mut hash = Sha256::new();
    hash.update(layout_digest(&submodules));
    hash.update(json!(fingerprints).to_string());
    if !is_repository_id(&input.repository_id) {
        return Err(Error::internal("A submodule context is outside the IPC contract."));
    }
    Ok(RepositorySubmoduleContext {
        repository_id: input.repository_id.clone(),
        submodules,
        snapshot: hex::encode(hash.finalize()),
        truncated,
    })
}

/// A failure that says something about the repository it was met in, not about Git or the caller.
fn concerns_the_repository(error: &Error) -> bool {
    !error.is_cancelled() && !error.is_git_executable()
}

/// Reads each gitlink in its owning index. Recursive status text is neither NUL-delimited nor
/// sufficient to distinguish a nested parent's HEAD/index from the root repository's pointers.
///
/// `owner` is the position of the owning submodule in the list; `None` at the top level.
fn visit<'a>(
    runner: &'a dyn GitRun,
    input: &'a ReadSubmoduleContextInput,
    owner: Option<usize>,
    depth: usize,
    collected: &'a mut Collected,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let owner_path = owner.map_or_else(String::new, |owner| collected.submodules[owner].path.clone());
        let cwd = resolve(&input.cwd, &owner_path);
        let level = match read_level(runner, &cwd).await {
            Ok(level) => level,
            Err(error) => {
                let Some(owner) = owner.filter(|_| concerns_the_repository(&error)) else {
                    return Err(error);
                };
                // What is in this child is not known, so nothing in it may be deleted.
                let owner = &mut collected.submodules[owner];
                owner.dirty_file_count = None;
                if owner.state != RepositorySubmoduleState::Conflicted {
                    owner.state = RepositorySubmoduleState::Unknown;
                }
                return Ok(());
            }
        };
        collected.fingerprints.push(definitions_digest(&level.definitions));
        let mut paths: Vec<String> = level
            .definitions
            .iter()
            .filter_map(|definition| definition.path.clone())
            .chain(level.index.iter().map(|(path, _)| path.clone()))
            .collect();
        paths.sort_by_cached_key(|path| (path.to_lowercase(), path.clone()));
        paths.dedup();
        // One more than can be listed, so that the loop below still sees that some are left out.
        paths.truncate(SUBMODULE_LIMIT + 1 - collected.submodules.len());
        let parent_statuses = read_parent_statuses(runner, &cwd, &paths).await?;
        for relative_path in paths {
            if collected.submodules.len() >= SUBMODULE_LIMIT || depth > DEPTH_LIMIT {
                collected.truncated = true;
                return Ok(());
            }
            let path = if owner_path.is_empty() {
                relative_path.clone()
            } else {
                format!("{owner_path}/{relative_path}")
            };
            let definition = level
                .definitions
                .iter()
                .find(|definition| definition.path.as_ref() == Some(&relative_path));
            let parent_status = parent_status(
                last(&parent_statuses, &relative_path)
                    .copied()
                    .unwrap_or(ParentStatus::CLEAN),
            );
            let head = last(&level.head, &relative_path).cloned();
            let index = last(&level.index, &relative_path).cloned().flatten();
            let child = read_child_state(runner, &input.cwd, &path, index.as_deref()).await?;
            collected.fingerprints.push(child.fingerprint.clone());
            let index_changed = head != index;
            let working_changed = index != child.head;
            let status_code = if parent_status == RepositorySubmoduleParentStatus::Unmerged {
                RepositorySubmoduleStatusCode::Unmerged
            } else if child.head.is_none() {
                RepositorySubmoduleStatusCode::Uninitialized
            } else if working_changed {
                RepositorySubmoduleStatusCode::Changed
            } else {
                RepositorySubmoduleStatusCode::Current
            };
            let detached = child.head.is_some() && child.branch.is_none();
            let state = submodule_state(parent_status, &child, detached, index_changed, working_changed);
            let initialized = child.head.is_some();
            let submodule = fit_contract(RepositorySubmodule {
                id: submodule_id(&input.repository_id, &path),
                name: path.rsplit('/').next().unwrap_or(&path).to_owned(),
                url: definition.map_or_else(String::new, |definition| redact_url_credentials(&definition.url)),
                branch: definition.and_then(|definition| definition.branch.clone()),
                nested: !owner_path.is_empty(),
                owner_path: owner_path.clone(),
                relative_path,
                initialized,
                detached,
                state,
                parent_status,
                status_code,
                dirty_file_count: child.dirty_file_count,
                revisions: RepositorySubmoduleRevisions {
                    head,
                    index,
                    working: child.head,
                },
                index_changed,
                working_changed,
                dirty_paths: child.dirty_paths,
                ignored_paths: child.ignored_paths,
                path,
            });
            let Some(submodule) = submodule else {
                collected.truncated = true;
                continue;
            };
            collected.submodules.push(submodule);
            if initialized {
                let owner = collected.submodules.len() - 1;
                visit(runner, input, Some(owner), depth + 1, &mut *collected).await?;
            }
        }
        Ok(())
    })
}

async fn read_level(runner: &dyn GitRun, cwd: &Path) -> Result<Level> {
    let (definitions, head) = tokio::try_join!(read_definitions(runner, cwd), read_tree_pointers(runner, cwd))?;
    let index = read_index_pointers(runner, cwd, head.as_deref()).await?;
    Ok(Level {
        definitions,
        head: head.unwrap_or_default(),
        index,
    })
}

/// The value of the last entry for `path`: a later record replaces an earlier one.
fn last<'a, T>(entries: &'a [(String, T)], path: &str) -> Option<&'a T> {
    entries
        .iter()
        .rev()
        .find(|(candidate, _)| candidate == path)
        .map(|(_, value)| value)
}

/// The sections of `.gitmodules` that name a usable path, one per path. When two sections name the
/// same path the later one describes it. A `.gitmodules` that is a symbolic link is not read.
async fn read_definitions(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<Definition>> {
    match tokio::fs::symlink_metadata(cwd.join(".gitmodules")).await {
        Ok(details) if details.is_symlink() => return Ok(Vec::new()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let arguments = git_args![
        "config",
        "--null",
        "--file",
        ".gitmodules",
        "--get-regexp",
        r"^submodule\..*\.(path|url|branch)$",
    ];
    let output = match runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await {
        Ok(output) => output.text(),
        // Nothing matches.
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut sections: Vec<Definition> = Vec::new();
    for record in output.split('\0') {
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        let Some(captures) = DEFINITION_KEY.captures(key) else {
            continue;
        };
        let (section, property) = (&captures[1], &captures[2]);
        let position = match sections.iter().position(|known| known.section == section) {
            Some(position) => position,
            None => {
                sections.push(Definition {
                    section: section.to_owned(),
                    path: None,
                    url: String::new(),
                    branch: None,
                });
                sections.len() - 1
            }
        };
        let current = &mut sections[position];
        match property {
            "path" if is_safe_submodule_path(value) => current.path = Some(value.to_owned()),
            "url" => current.url = value.to_owned(),
            "branch" => current.branch = Some(value.to_owned()),
            _ => {}
        }
    }
    let mut by_path: Vec<Definition> = Vec::new();
    for definition in sections.into_iter().filter(|definition| definition.path.is_some()) {
        match by_path.iter_mut().find(|known| known.path == definition.path) {
            Some(known) => *known = definition,
            None => by_path.push(definition),
        }
    }
    Ok(by_path)
}

fn definitions_digest(definitions: &[Definition]) -> String {
    let entries: Vec<_> = definitions
        .iter()
        .map(|definition| {
            json!([
                definition.path,
                { "name": definition.section, "url": definition.url, "branch": definition.branch }
            ])
        })
        .collect();
    hex::encode(Sha256::digest(json!(entries).to_string()))
}

/// What the owning repository's status says about `paths`. A clean path has no entry.
///
/// Git is asked about these paths only, a limited number at a time, so the answer stays small in
/// any repository. Status looks into each child, and one damaged child makes the whole command
/// fail; the paths are then asked about one by one, and only the damaged one is unreadable.
async fn read_parent_statuses(
    runner: &dyn GitRun,
    cwd: &Path,
    paths: &[String],
) -> Result<Vec<(String, ParentStatus)>> {
    // A path too long to be listed can also be too long for a command line.
    let (paths, too_long): (Vec<String>, Vec<String>) = paths.iter().cloned().partition(|path| is_revision_path(path));
    let mut statuses: Vec<_> = too_long
        .into_iter()
        .map(|path| (path, ParentStatus::UNREADABLE))
        .collect();
    let mut rest = &paths[..];
    while !rest.is_empty() {
        // Windows limits a command line to 32,767 characters.
        let mut length = 0;
        let fitting = rest.iter().take_while(|path| {
            length += path.len() + 3;
            length <= 16_384
        });
        let (group, later) = rest.split_at(fitting.count().max(1));
        rest = later;
        match read_status_records(runner, cwd, group).await {
            Ok(records) => statuses.extend(records),
            Err(error) if concerns_the_repository(&error) => {
                for path in group {
                    match read_status_records(runner, cwd, std::slice::from_ref(path)).await {
                        Ok(records) => statuses.extend(records),
                        Err(error) if concerns_the_repository(&error) => {
                            statuses.push((path.clone(), ParentStatus::UNREADABLE));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(statuses)
}

async fn read_status_records(runner: &dyn GitRun, cwd: &Path, paths: &[String]) -> Result<Vec<(String, ParentStatus)>> {
    let mut arguments = git_args![
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "--ignore-submodules=none",
        "--untracked-files=all",
        "-z",
        "--",
    ];
    arguments.extend(paths.iter().cloned());
    let output = runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await?;
    Ok(parse_parent_statuses(&output.text()))
}

fn parse_parent_statuses(output: &str) -> Vec<(String, ParentStatus)> {
    let mut statuses = Vec::new();
    let mut records = output.split('\0');
    while let Some(record) = records.next() {
        let separators = match record.get(..2) {
            Some("1 ") => 8,
            Some("2 ") => {
                // The old name follows as a field of its own. It can look like any record.
                records.next();
                9
            }
            Some("u ") => 10,
            Some("? ") => {
                let path = &record[2..];
                if is_safe_submodule_path(path) {
                    let untracked = ParentStatus {
                        index: '?',
                        worktree: '?',
                    };
                    statuses.push((path.to_owned(), untracked));
                }
                continue;
            }
            _ => continue,
        };
        let mut pair = record.split(' ').nth(1).unwrap_or_default().chars();
        let (Some(index), Some(worktree), None) = (pair.next(), pair.next(), pair.next()) else {
            continue;
        };
        let path = path_after_fields(record, separators);
        if !is_safe_submodule_path(path) {
            continue;
        }
        let status = if separators == 10 {
            ParentStatus {
                index: 'U',
                worktree: 'U',
            }
        } else {
            ParentStatus {
                index: normalize_status(index),
                worktree: normalize_status(worktree),
            }
        };
        statuses.push((path.to_owned(), status));
    }
    statuses
}

/// What follows the first `separators` spaces of a status record; empty when there are fewer.
fn path_after_fields(record: &str, separators: usize) -> &str {
    let rest = record.splitn(separators + 1, ' ').nth(separators).unwrap_or_default();
    rest.strip_prefix('\t').unwrap_or(rest)
}

fn normalize_status(value: char) -> char {
    if ".ACDMRTUX?!".contains(value) {
        value
    } else {
        'X'
    }
}

fn parent_status(status: ParentStatus) -> RepositorySubmoduleParentStatus {
    let ParentStatus { index, worktree } = status;
    if index == 'X' || worktree == 'X' {
        RepositorySubmoduleParentStatus::Unknown
    } else if index == '?' || worktree == '?' {
        RepositorySubmoduleParentStatus::Untracked
    } else if index == 'U' || worktree == 'U' {
        RepositorySubmoduleParentStatus::Unmerged
    } else if index == 'M' && worktree != '.' {
        RepositorySubmoduleParentStatus::StagedAndModified
    } else if index != '.' {
        RepositorySubmoduleParentStatus::Staged
    } else if worktree != '.' {
        RepositorySubmoduleParentStatus::Modified
    } else {
        RepositorySubmoduleParentStatus::Clean
    }
}

/// The gitlinks of `HEAD`, or `None` when there is no commit yet. Git is asked for directories and
/// gitlinks only, not for the files.
async fn read_tree_pointers(runner: &dyn GitRun, cwd: &Path) -> Result<Option<Vec<(String, String)>>> {
    let arguments = git_args!["ls-tree", "-r", "-d", "-z", "HEAD", "--"];
    let output = match runner.run(&arguments, read_options(cwd, LISTING_LIMIT)).await {
        Ok(output) => output.stdout,
        Err(error) if error.is_git_command() => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(gitlinks(&output, 2).map(|link| (link.path, link.id)).collect()))
}

/// The gitlinks of the index. An unmerged one has no single commit and reads as `None`.
///
/// Git cannot list the gitlinks of an index alone, and the whole index is large in a large
/// repository. So they are the gitlinks of `HEAD` with the staged changes applied, and only
/// without a commit, or with more staged changes than fit, is the whole index listed.
async fn read_index_pointers(
    runner: &dyn GitRun,
    cwd: &Path,
    head: Option<&[(String, String)]>,
) -> Result<Vec<(String, Option<String>)>> {
    if let Some(head) = head {
        let arguments = git_args![
            "diff-index",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--ignore-submodules=none",
            "HEAD",
            "--",
        ];
        match runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await {
            Ok(staged) => {
                let unmerged = runner
                    .run(
                        &git_args!["ls-files", "--unmerged", "-z", "--"],
                        read_options(cwd, LISTING_LIMIT),
                    )
                    .await?;
                return Ok(apply_staged_changes(head, &staged.stdout, &unmerged.stdout));
            }
            Err(error) if error.is_git_command() || error.is_output_limit() => {}
            Err(error) => return Err(error),
        }
    }
    let arguments = git_args!["ls-files", "--stage", "-z", "--"];
    let output = runner.run(&arguments, read_options(cwd, LISTING_LIMIT)).await?;
    Ok(index_entries(&output.stdout))
}

fn index_entries(output: &[u8]) -> Vec<(String, Option<String>)> {
    gitlinks(output, 1)
        .map(|link| (link.path, (link.third == "0").then_some(link.id)))
        .collect()
}

/// `staged` holds `:old-mode new-mode old-id new-id status` and a path for each staged change.
fn apply_staged_changes(head: &[(String, String)], staged: &[u8], unmerged: &[u8]) -> Vec<(String, Option<String>)> {
    let mut entries: BTreeMap<String, Option<String>> =
        head.iter().map(|(path, id)| (path.clone(), Some(id.clone()))).collect();
    let mut fields = staged.split(|byte| *byte == 0);
    while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
        let path = String::from_utf8_lossy(path).into_owned();
        let change = String::from_utf8_lossy(change);
        let change: Vec<&str> = change.split(' ').collect();
        entries.remove(&path);
        if let [_, "160000", _, id, _] = change[..] {
            if is_object_id(id) && is_safe_submodule_path(&path) {
                entries.insert(path, Some(id.to_owned()));
            }
        }
    }
    entries.extend(index_entries(unmerged));
    entries.into_iter().collect()
}

pub(super) struct Gitlink {
    pub(super) id: String,
    /// The third field: the object ID of `ls-tree`, the stage of `ls-files`.
    third: String,
    pub(super) path: String,
}

/// The mode-160000 records of `ls-tree -z` and `ls-files --stage -z`, with the object ID in field
/// `id_field`.
pub(super) fn gitlinks(output: &[u8], id_field: usize) -> impl Iterator<Item = Gitlink> + '_ {
    output
        .split(|byte| *byte == 0)
        .filter(|record| record.starts_with(b"160000 "))
        .filter_map(move |record| {
            let record = String::from_utf8_lossy(record);
            let (prefix, path) = record.split_once('\t')?;
            let fields: Vec<&str> = prefix.split_ascii_whitespace().collect();
            let id = *fields.get(id_field)?;
            (is_object_id(id) && is_safe_submodule_path(path)).then(|| Gitlink {
                id: id.to_owned(),
                third: fields.get(2).copied().unwrap_or_default().to_owned(),
                path: path.to_owned(),
            })
        })
}

/// What an initialized child would lose with its working tree.
struct Inspection {
    dirty: Vec<String>,
    count: u32,
    ignored: Vec<String>,
    fingerprint: String,
}

/// Lists the child's changes and ignored files, at most 10,000 of each.
///
/// Edits in files marked assume-unchanged or skip-worktree are changes too. They come first, so
/// that they are always among the listed ones: Git's status never mentions them.
async fn inspect_child(runner: &dyn GitRun, child_cwd: &Path) -> Result<Inspection> {
    let status = match read_child_status(runner, child_cwd, "all", "matching").await {
        // Too many files to name each one; the directories that hold them say enough.
        Err(error) if error.is_output_limit() => read_child_status(runner, child_cwd, "normal", "traditional").await?,
        other => other?,
    };
    let hidden = read_hidden_edits(runner, child_cwd, read_options(child_cwd, LISTING_LIMIT)).await?;
    if hidden.len() > CHILD_PATH_LIMIT {
        return Err(Error::internal("The child hides more edits than can be listed."));
    }
    let mut dirty: Vec<String> = hidden.into_iter().map(|edit| edit.path).collect();
    let known: HashSet<String> = dirty.iter().cloned().collect();
    let mut ignored = Vec::new();
    let mut count = dirty.len();
    for record in parse_working_tree_status(&status)? {
        let path = record.path.strip_suffix('/').unwrap_or(&record.path);
        if record.kind == RawWorkingChangeKind::Ignored {
            if ignored.len() < CHILD_PATH_LIMIT {
                ignored.push(path.to_owned());
            }
        } else if !known.contains(path) {
            count += 1;
            if dirty.len() < CHILD_PATH_LIMIT {
                dirty.push(path.to_owned());
            }
        }
    }
    let mut hash = Sha256::new();
    hash.update(&status);
    hash.update(scope_fingerprint(child_cwd, &dirty, &ignored).await);
    Ok(Inspection {
        dirty,
        count: u32::try_from(count.min(CHILD_COUNT_LIMIT)).unwrap_or(u32::MAX),
        ignored,
        fingerprint: hex::encode(hash.finalize()),
    })
}

async fn read_child_status(runner: &dyn GitRun, child_cwd: &Path, untracked: &str, ignored: &str) -> Result<Vec<u8>> {
    let arguments = git_args![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "--ignore-submodules=none",
        format!("--untracked-files={untracked}"),
        format!("--ignored={ignored}"),
        "-z",
        "--",
    ];
    let output = runner
        .run(&arguments, read_options(child_cwd, CHILD_STATUS_LIMIT))
        .await?;
    Ok(output.stdout)
}

/// A digest of everything a removal would delete, so that a review expires when a file changes.
///
/// A scope too large for that is covered as far as possible: the changes without the ignored
/// files, then only the names Git listed.
async fn scope_fingerprint(child_cwd: &Path, dirty: &[String], ignored: &[String]) -> String {
    let everything: Vec<&String> = dirty.iter().chain(ignored).collect();
    if let Ok(digest) = topology_path_fingerprint(child_cwd, &everything).await {
        return digest;
    }
    match topology_path_fingerprint(child_cwd, dirty).await {
        Ok(digest) => format!("changes only: {digest}"),
        Err(_) => "names only".to_owned(),
    }
}

async fn read_child_state(
    runner: &dyn GitRun,
    parent_cwd: &Path,
    path: &str,
    expected_revision: Option<&str>,
) -> Result<ChildState> {
    let child_cwd = resolve(parent_cwd, path);
    match safe_directory_path(parent_cwd, path).await {
        Ok(true) => {}
        Ok(false) => return Ok(ChildState::default()),
        // A name too long for the file system, or a directory that cannot be entered.
        Err(_) => return Ok(ChildState::unreadable()),
    }
    match tokio::fs::symlink_metadata(&child_cwd).await {
        Ok(details) if details.is_dir() => {}
        Ok(_) => return Ok(ChildState::default()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ChildState::default()),
        Err(_) => return Ok(ChildState::unreadable()),
    }

    let head = match read_child_head(runner, &child_cwd).await {
        Ok(head) => head,
        Err(error) if error.is_git_command() || error.is_not_found() => None,
        Err(error) if concerns_the_repository(&error) => return Ok(ChildState::unreadable()),
        Err(error) => return Err(error),
    };
    if head.is_none() {
        return Ok(ChildState::uninitialized());
    }
    let mut child = ChildState {
        exists: true,
        head,
        ..ChildState::default()
    };
    match read_child_details(runner, &child_cwd, expected_revision, &mut child).await {
        Ok(()) => {}
        Err(error) if concerns_the_repository(&error) => child.unreadable = true,
        Err(error) => return Err(error),
    }
    Ok(child)
}

async fn read_child_details(
    runner: &dyn GitRun,
    child_cwd: &Path,
    expected_revision: Option<&str>,
    child: &mut ChildState,
) -> Result<()> {
    child.branch = read_child_branch(runner, child_cwd).await?;
    if let Some(expected) = expected_revision {
        let arguments = git_args!["cat-file", "-e", format!("{expected}^{{commit}}")];
        match runner.run(&arguments, read_options(child_cwd, 1_024)).await {
            Ok(_) => {}
            Err(error) if error.is_git_command() => child.missing_expected_revision = true,
            Err(error) => return Err(error),
        }
    }
    let inspection = inspect_child(runner, child_cwd).await?;
    child.dirty_file_count = Some(inspection.count);
    child.dirty_paths = inspection.dirty;
    child.ignored_paths = inspection.ignored;
    child.fingerprint = inspection.fingerprint;
    Ok(())
}

/// Where Git gets the submodules of the repository at `cwd` from: path and URL. The URL `git
/// submodule init` registered comes before the one in `.gitmodules`.
pub(super) async fn read_sources(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<(String, String)>> {
    let arguments = git_args!["config", "--null", "--get-regexp", r"^submodule\..*\.url$"];
    let registered = match runner.run(&arguments, read_options(cwd, READ_OUTPUT_LIMIT)).await {
        Ok(output) => output.text(),
        Err(error) if error.is_git_command() => String::new(),
        Err(error) => return Err(error),
    };
    let registered = |section: &str| {
        let key = format!("submodule.{section}.url");
        registered
            .rsplit('\0')
            .filter_map(|record| record.split_once('\n'))
            .find(|(name, _)| *name == key)
            .map(|(_, url)| url.to_owned())
    };
    Ok(read_definitions(runner, cwd)
        .await?
        .into_iter()
        .filter_map(|definition| {
            let url = registered(&definition.section).unwrap_or(definition.url);
            Some((definition.path?, url))
        })
        .collect())
}

/// The commit checked out in the child, or `None` when the directory is not a repository of its
/// own. An existing empty submodule directory otherwise discovers the parent repository's `HEAD`.
pub(in crate::repositories) async fn read_child_head(runner: &dyn GitRun, child_cwd: &Path) -> Result<Option<String>> {
    let marker = tokio::fs::symlink_metadata(child_cwd.join(".git")).await?;
    if marker.is_symlink() {
        return Ok(None);
    }
    let top = runner
        .run(
            &git_args!["rev-parse", "--show-toplevel"],
            read_options(child_cwd, 32_768),
        )
        .await?
        .text();
    if canonicalize(top.trim_end()).await? != canonicalize(child_cwd).await? {
        return Ok(None);
    }
    let head = runner
        .run(
            &git_args!["rev-parse", "--verify", "--quiet", "HEAD"],
            read_options(child_cwd, 1_024),
        )
        .await?
        .text();
    Ok(Some(head.trim().to_owned()).filter(|id| is_object_id(id)))
}

async fn read_child_branch(runner: &dyn GitRun, child_cwd: &Path) -> Result<Option<String>> {
    let arguments = git_args!["symbolic-ref", "--quiet", "--short", "HEAD"];
    match runner.run(&arguments, read_options(child_cwd, 1_024)).await {
        Ok(output) => Ok(Some(output.text().trim().to_owned()).filter(|branch| !branch.is_empty())),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

fn submodule_state(
    parent_status: RepositorySubmoduleParentStatus,
    child: &ChildState,
    detached: bool,
    index_changed: bool,
    working_changed: bool,
) -> RepositorySubmoduleState {
    if parent_status == RepositorySubmoduleParentStatus::Unmerged {
        RepositorySubmoduleState::Conflicted
    } else if child.unreadable {
        RepositorySubmoduleState::Unknown
    } else if !child.exists {
        RepositorySubmoduleState::Missing
    } else if child.head.is_none() {
        RepositorySubmoduleState::Uninitialized
    } else if child.missing_expected_revision {
        RepositorySubmoduleState::MissingCommit
    } else if child.dirty_file_count.is_some_and(|count| count > 0) {
        RepositorySubmoduleState::Dirty
    } else if index_changed || working_changed {
        RepositorySubmoduleState::Changed
    } else if detached {
        RepositorySubmoduleState::Detached
    } else if parent_status == RepositorySubmoduleParentStatus::Unknown {
        RepositorySubmoduleState::Unknown
    } else {
        RepositorySubmoduleState::Clean
    }
}

fn layout_digest(submodules: &[RepositorySubmodule]) -> String {
    let entries: Vec<_> = submodules
        .iter()
        .map(|submodule| {
            json!([
                submodule.id,
                submodule.path,
                submodule.owner_path,
                submodule.url,
                submodule.parent_status,
                submodule.state,
                submodule.revisions,
                submodule.dirty_paths,
            ])
        })
        .collect();
    hex::encode(Sha256::digest(json!(entries).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_name_of_a_rename_is_not_a_record() {
        let id = "a".repeat(40);
        let output = format!(
            "2 R. N... 100644 100644 100644 {id} {id} R100 new name\0? modules/demo\0\
             1 .M S.M. 160000 160000 160000 {id} {id} other\0\
             2 RM N... 100644 100644 100644 {id} {id} R100 b\01 M. x\0? file\0"
        );
        let paths: Vec<String> = parse_parent_statuses(&output)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(paths, ["new name", "other", "b", "file"]);
    }
}
