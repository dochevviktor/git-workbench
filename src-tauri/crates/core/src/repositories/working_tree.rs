//! The working tree as Git reports it: `git status --porcelain=v2 -z`, parsed into the staged,
//! unstaged, untracked and ignored changes the renderer lists.
//!
//! The read is bounded in time, in output and in the number of changes it returns, and it never
//! takes an optional lock, so a background refresh cannot rewrite the index. Paths stay opaque
//! strings exactly as Git prints them (`/`-separated, relative to the working tree); nothing here
//! interprets them as pathspecs or touches the filesystem.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, Validate, Validation};
use crate::text::utf16_len;

const WORKING_TREE_READ_TIMEOUT_MS: u64 = 10_000;
const WORKING_TREE_READ_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// The most changes one area of a [`RepositoryWorkingChanges`] carries. The contract rejects more.
pub const WORKING_CHANGE_LIMIT: usize = 10_000;

/// The largest count a [`RepositoryWorkingChangeCounts`] field reports.
pub const WORKING_CHANGE_COUNT_LIMIT: usize = 100_000;

/// The longest path the contract accepts, in UTF-16 code units.
const PATH_LIMIT: usize = 32_768;

/// `repositoryWorkingChangeAreaSchema`: the list a change is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryWorkingChangeArea {
    /// The index compared with `HEAD`.
    Staged,
    /// The working tree compared with the index. Conflicted paths are listed here.
    Unstaged,
    Untracked,
    Ignored,
}

/// `repositoryWorkingChangeStatusSchema`: what happened to the path within its area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryWorkingChangeStatus {
    Added,
    Copied,
    Deleted,
    Modified,
    Renamed,
    TypeChanged,
    Unmerged,
    Untracked,
    Ignored,
    Unknown,
}

/// `repositoryWorkingChangeSchema`: one path in one area.
///
/// A path that is both staged and modified again appears twice, once per area, each time with the
/// modes and object IDs of that area's two sides. The three status codes are single characters from
/// `.ACDMRTUX?!`: `.` means unchanged, `X` stands for a code Git printed that this reader does not
/// know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChange {
    pub area: RepositoryWorkingChangeArea,
    pub status: RepositoryWorkingChangeStatus,
    /// The code this entry is listed for: the index code in the staged area, the worktree code in
    /// the unstaged area, `U` for a conflict, `?` for untracked and `!` for ignored paths.
    pub status_code: char,
    /// The index (`X`) column of the record, the same in every area the path appears in. For a
    /// conflict this is the first letter of Git's conflict pair (`UU`, `AA`, `DU`, ...).
    pub index_status: char,
    /// The worktree (`Y`) column of the record; for a conflict, the second letter of the pair.
    pub worktree_status: char,
    pub path: String,
    /// The path a rename or copy came from.
    #[serde(deserialize_with = "strict::nullable")]
    pub previous_path: Option<String>,
    /// Git's similarity score of a rename or copy, 0 to 100.
    #[serde(deserialize_with = "strict::nullable")]
    pub similarity: Option<u8>,
    /// Six octal digits. `None` when that side does not exist, and always for untracked, ignored
    /// and conflicted entries (a conflicted entry carries only `new_mode`, the worktree's).
    #[serde(deserialize_with = "strict::nullable")]
    pub old_mode: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub new_mode: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub old_object_id: Option<String>,
    /// `None` in the unstaged area: porcelain v2 does not expose a worktree object ID without
    /// reading the file contents.
    #[serde(deserialize_with = "strict::nullable")]
    pub new_object_id: Option<String>,
    /// An untracked folder that is a repository (or a linked worktree) of its own. Its path ends
    /// with a slash. Git does not list its files here, and cannot stage them as files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_repository: bool,
}

const SUBMODULE_MODE: &str = "160000";

impl RepositoryWorkingChange {
    /// What is changed is a submodule, not a file: it was added, moved to another commit or place, or
    /// removed. One that a file has replaced is a changed file.
    pub fn is_submodule(&self) -> bool {
        let is = |mode: &Option<String>| mode.as_deref() == Some(SUBMODULE_MODE);
        is(&self.new_mode) || is(&self.old_mode) && self.status == RepositoryWorkingChangeStatus::Deleted
    }

    /// The target that names this change in a diff, staging or discard request.
    pub fn target(&self) -> RepositoryWorkingChangeTarget {
        RepositoryWorkingChangeTarget {
            area: self.area,
            path: self.path.clone(),
            previous_path: self.previous_path.clone(),
        }
    }
}

/// `repositoryWorkingChangeCountsSchema`: totals before the per-area limit, each capped at
/// [`WORKING_CHANGE_COUNT_LIMIT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChangeCounts {
    pub staged: u32,
    /// Includes conflicted paths.
    pub unstaged: u32,
    pub untracked: u32,
    pub ignored: u32,
    pub conflicted: u32,
}

/// `repositoryWorkingChangesSchema`: the response of the working-changes request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChanges {
    pub repository_id: String,
    pub staged: Vec<RepositoryWorkingChange>,
    /// Worktree changes of tracked paths, and every conflicted path (status `unmerged`).
    pub unstaged: Vec<RepositoryWorkingChange>,
    pub untracked: Vec<RepositoryWorkingChange>,
    pub ignored: Vec<RepositoryWorkingChange>,
    pub counts: RepositoryWorkingChangeCounts,
    /// True when an area held more than [`WORKING_CHANGE_LIMIT`] changes and was cut short.
    pub truncated: bool,
}

impl RepositoryWorkingChanges {
    /// The changes listed in `area`.
    pub fn area(&self, area: RepositoryWorkingChangeArea) -> &[RepositoryWorkingChange] {
        match area {
            RepositoryWorkingChangeArea::Staged => &self.staged,
            RepositoryWorkingChangeArea::Unstaged => &self.unstaged,
            RepositoryWorkingChangeArea::Untracked => &self.untracked,
            RepositoryWorkingChangeArea::Ignored => &self.ignored,
        }
    }

    /// Whether a file of this repository is changed, which a stash can hold. Submodules and nested
    /// repositories are not: Git saves nothing when only those changed.
    pub fn has_changed_files(&self) -> bool {
        self.truncated
            || self
                .staged
                .iter()
                .chain(&self.unstaged)
                .any(|change| !change.is_submodule())
            || self.untracked.iter().any(|change| !change.nested_repository)
    }

    /// Whether a stash can be applied: nothing is staged, and no tracked file differs.
    pub fn accepts_stash(&self) -> bool {
        !self.truncated && self.staged.is_empty() && self.unstaged.iter().all(RepositoryWorkingChange::is_submodule)
    }

    /// The change a target names: same area, path and previous path.
    pub fn find(&self, target: &RepositoryWorkingChangeTarget) -> Option<&RepositoryWorkingChange> {
        self.area(target.area)
            .iter()
            .find(|change| change.path == target.path && change.previous_path == target.previous_path)
    }
}

/// `repositoryWorkingChangesRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChangesRequest {
    pub id: String,
    pub include_untracked: bool,
    pub include_ignored: bool,
}

impl Validate for RepositoryWorkingChangesRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")
    }
}

/// `repositoryWorkingChangeTargetSchema`: names one change of a [`RepositoryWorkingChanges`] in a
/// later request. The path is data, never a pathspec.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkingChangeTarget {
    pub area: RepositoryWorkingChangeArea,
    pub path: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub previous_path: Option<String>,
}

impl Validate for RepositoryWorkingChangeTarget {
    fn validate(&self) -> Validation {
        check(
            !self.path.is_empty() && is_revision_path(&self.path),
            "working change path",
        )?;
        check(
            self.previous_path
                .as_deref()
                .is_none_or(|path| !path.is_empty() && is_revision_path(path)),
            "working change previous path",
        )
    }
}

/// `repositoryRevisionPathSchema`: at most 32,768 UTF-16 code units, no NUL, and either empty or a
/// relative, normalized, `/`-separated path (no leading or trailing slash, no empty, `.` or `..`
/// component). Schemas that need a non-empty path add that rule themselves.
pub fn is_revision_path(value: &str) -> bool {
    utf16_len(value) <= PATH_LIMIT
        && !value.contains('\0')
        && (value.is_empty()
            || (!value.starts_with('/')
                && !value.ends_with('/')
                && !value.contains("//")
                && !value.split('/').any(|part| part == "." || part == "..")))
}

/// What to read, and for which open repository.
#[derive(Debug, Clone)]
pub struct ReadWorkingChangesInput {
    /// Echoed in the response; the session ID of the repository (`repo-` and 64 hex digits).
    pub repository_id: String,
    /// The working tree to read.
    pub cwd: PathBuf,
    /// List untracked files, each one individually (`--untracked-files=all`).
    pub include_untracked: bool,
    /// List ignored paths. Git scans untracked files for this too, but they are reported only
    /// when `include_untracked` is set as well.
    pub include_ignored: bool,
    pub cancel: Option<CancellationToken>,
}

impl ReadWorkingChangesInput {
    /// Tracked changes only. Add the other lists with [`Self::untracked`] and [`Self::ignored`].
    pub fn new(repository_id: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            repository_id: repository_id.into(),
            cwd: cwd.into(),
            include_untracked: false,
            include_ignored: false,
            cancel: None,
        }
    }

    pub fn untracked(mut self, include: bool) -> Self {
        self.include_untracked = include;
        self
    }

    pub fn ignored(mut self, include: bool) -> Self {
        self.include_ignored = include;
        self
    }

    pub fn cancel(mut self, token: Option<CancellationToken>) -> Self {
        self.cancel = token;
        self
    }
}

/// Which kind of porcelain-v2 record a [`RawWorkingChange`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RawWorkingChangeKind {
    /// An ordinary (`1`) or rename/copy (`2`) record.
    Tracked,
    /// A conflict (`u`) record.
    Unmerged,
    /// A `?` record.
    Untracked,
    /// A `!` record.
    Ignored,
}

/// One porcelain-v2 record before it is split into areas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawWorkingChange {
    pub kind: RawWorkingChangeKind,
    pub path: String,
    /// The origin of a rename or copy record.
    pub previous_path: Option<String>,
    /// The `X` column, normalized to `.ACDMRTUX?!`. `?` and `!` for untracked and ignored records.
    pub index_status: char,
    /// The `Y` column, normalized the same way.
    pub worktree_status: char,
    /// Modes are six octal digits; an absent side (`000000`) is `None`. A conflict record keeps
    /// only its worktree mode.
    pub head_mode: Option<String>,
    pub index_mode: Option<String>,
    pub worktree_mode: Option<String>,
    /// Object IDs are full lower-case hexadecimal; the all-zero ID is `None`.
    pub head_object_id: Option<String>,
    pub index_object_id: Option<String>,
    pub similarity: Option<u8>,
}

/// Reads bounded porcelain-v2 status data without exposing Git arguments to the renderer.
///
/// Tracked changes are always read. Untracked files are scanned when either flag of the input asks
/// for it and reported only with `include_untracked`. A path with staged and unstaged changes is
/// returned in both areas; a conflicted path is returned once, in the unstaged area, and counted in
/// `counts.conflicted`.
///
/// Fails with the runner's error when Git fails (not a repository, timeout, cancellation, more
/// than 4 MiB of status output), and with an internal error when Git's output is malformed.
pub async fn read_working_changes(
    runner: &dyn GitRun,
    input: ReadWorkingChangesInput,
) -> Result<RepositoryWorkingChanges> {
    let mut args = git_args![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        if input.include_untracked || input.include_ignored {
            "--untracked-files=all"
        } else {
            "--untracked-files=no"
        },
    ];
    if input.include_ignored {
        args.push("--ignored=matching".to_owned());
    }
    args.push("-z".to_owned());
    args.push("--".to_owned());

    let result = runner
        .run(
            &args,
            RunOptions::new(&input.cwd)
                .timeout_ms(WORKING_TREE_READ_TIMEOUT_MS)
                .max_output_bytes(WORKING_TREE_READ_OUTPUT_LIMIT)
                .cancel(input.cancel.clone()),
        )
        .await?;
    let records = parse_working_tree_status(&result.stdout)?;
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut ignored = Vec::new();
    let mut conflicted = HashSet::new();

    for record in &records {
        match record.kind {
            RawWorkingChangeKind::Untracked => {
                if input.include_untracked {
                    untracked.push(to_change(record, RepositoryWorkingChangeArea::Untracked, '?'));
                }
            }
            RawWorkingChangeKind::Ignored => {
                ignored.push(to_change(record, RepositoryWorkingChangeArea::Ignored, '!'));
            }
            RawWorkingChangeKind::Unmerged => {
                conflicted.insert((record.path.as_str(), record.previous_path.as_deref()));
                unstaged.push(to_change(record, RepositoryWorkingChangeArea::Unstaged, 'U'));
            }
            RawWorkingChangeKind::Tracked => {
                if record.index_status != '.' {
                    staged.push(to_change(
                        record,
                        RepositoryWorkingChangeArea::Staged,
                        record.index_status,
                    ));
                }
                if record.worktree_status != '.' {
                    unstaged.push(to_change(
                        record,
                        RepositoryWorkingChangeArea::Unstaged,
                        record.worktree_status,
                    ));
                }
            }
        }
    }

    let counts = RepositoryWorkingChangeCounts {
        staged: bounded_count(staged.len()),
        unstaged: bounded_count(unstaged.len()),
        untracked: bounded_count(untracked.len()),
        ignored: bounded_count(ignored.len()),
        conflicted: bounded_count(conflicted.len()),
    };
    let truncated = [&staged, &unstaged, &untracked, &ignored]
        .iter()
        .any(|changes| changes.len() > WORKING_CHANGE_LIMIT);
    for changes in [&mut staged, &mut unstaged, &mut untracked, &mut ignored] {
        changes.truncate(WORKING_CHANGE_LIMIT);
    }
    let response = RepositoryWorkingChanges {
        repository_id: input.repository_id,
        staged,
        unstaged,
        untracked,
        ignored,
        counts,
        truncated,
    };
    ensure_contract(&response)?;
    Ok(response)
}

/// The bounds of `repositoryWorkingChangesSchema` that the construction above does not already
/// guarantee. A response the renderer would reject is refused here instead.
fn ensure_contract(response: &RepositoryWorkingChanges) -> Result<()> {
    if !is_repository_id(&response.repository_id) {
        return Err(Error::internal(
            "The working-tree response names an invalid repository.",
        ));
    }
    let within_limit = |path: &str| (1..=PATH_LIMIT).contains(&utf16_len(path));
    let valid = [
        &response.staged,
        &response.unstaged,
        &response.untracked,
        &response.ignored,
    ]
    .iter()
    .flat_map(|changes| changes.iter())
    .all(|change| within_limit(&change.path) && change.previous_path.as_deref().is_none_or(within_limit));
    if valid {
        Ok(())
    } else {
        Err(Error::internal("Git returned a working-tree path that is too long."))
    }
}

/// Parses NUL-delimited porcelain-v2 records; paths remain opaque strings.
///
/// `output` is the standard output of `git status --porcelain=v2 -z` (any untracked, ignored or
/// submodule options). Header lines (`# ...`) are skipped. Bytes that are not UTF-8 become U+FFFD.
/// A record that is incomplete or has an invalid field is an error: a path is never guessed.
pub fn parse_working_tree_status(output: &[u8]) -> Result<Vec<RawWorkingChange>> {
    let records: Vec<String> = output
        .split(|byte| *byte == 0)
        .map(|record| String::from_utf8_lossy(record).into_owned())
        .collect();
    let mut changes = Vec::new();
    let mut cursor = 0;
    while cursor < records.len() {
        let record = records[cursor].as_str();
        cursor += 1;
        let Some(kind) = record.chars().next() else {
            continue;
        };
        match kind {
            '#' => {}
            '1' => {
                let (tokens, path) = parse_prefix(record, 8)?;
                if tokens[0] != "1" {
                    return Err(malformed("Git returned an incomplete working-tree record."));
                }
                let (index_status, worktree_status) = parse_status_pair(tokens[1])?;
                changes.push(RawWorkingChange {
                    kind: RawWorkingChangeKind::Tracked,
                    path: path.to_owned(),
                    previous_path: None,
                    index_status,
                    worktree_status,
                    head_mode: parse_mode(tokens[3])?,
                    index_mode: parse_mode(tokens[4])?,
                    worktree_mode: parse_mode(tokens[5])?,
                    head_object_id: parse_object_id(tokens[6])?,
                    index_object_id: parse_object_id(tokens[7])?,
                    similarity: None,
                });
            }
            '2' => {
                let (tokens, path) = parse_prefix(record, 9)?;
                // The origin of a rename or copy is the next NUL-terminated field.
                let previous_path = records.get(cursor).map(String::as_str).unwrap_or_default();
                cursor += 1;
                if tokens[0] != "2" || previous_path.is_empty() {
                    return Err(malformed("Git returned an incomplete rename/copy record."));
                }
                let (index_status, worktree_status) = parse_status_pair(tokens[1])?;
                let rename_token = tokens[8];
                if !rename_token.starts_with(['R', 'C']) {
                    return Err(malformed("Git returned an invalid rename/copy record."));
                }
                changes.push(RawWorkingChange {
                    kind: RawWorkingChangeKind::Tracked,
                    path: path.to_owned(),
                    previous_path: Some(previous_path.to_owned()),
                    index_status,
                    worktree_status,
                    head_mode: parse_mode(tokens[3])?,
                    index_mode: parse_mode(tokens[4])?,
                    worktree_mode: parse_mode(tokens[5])?,
                    head_object_id: parse_object_id(tokens[6])?,
                    index_object_id: parse_object_id(tokens[7])?,
                    similarity: parse_similarity(rename_token),
                });
            }
            'u' => {
                let (tokens, path) = parse_prefix(record, 10)?;
                if tokens[0] != "u" {
                    return Err(malformed("Git returned an incomplete conflict record."));
                }
                let (index_status, worktree_status) = parse_status_pair(tokens[1])?;
                // The three stage modes and object IDs are validated although only the worktree
                // mode is kept: a record with a malformed field is not trusted for its path.
                parse_mode(tokens[3])?;
                parse_mode(tokens[4])?;
                parse_mode(tokens[5])?;
                let worktree_mode = parse_mode(tokens[6])?;
                parse_object_id(tokens[7])?;
                parse_object_id(tokens[8])?;
                parse_object_id(tokens[9])?;
                changes.push(RawWorkingChange {
                    kind: RawWorkingChangeKind::Unmerged,
                    path: path.to_owned(),
                    previous_path: None,
                    index_status,
                    worktree_status,
                    head_mode: None,
                    index_mode: None,
                    worktree_mode,
                    head_object_id: None,
                    index_object_id: None,
                    similarity: None,
                });
            }
            '?' => changes.push(visibility_record(
                RawWorkingChangeKind::Untracked,
                '?',
                record,
                "Git returned an empty untracked path.",
            )?),
            '!' => changes.push(visibility_record(
                RawWorkingChangeKind::Ignored,
                '!',
                record,
                "Git returned an empty ignored path.",
            )?),
            _ => return Err(malformed("Git returned an invalid working-tree record.")),
        }
    }
    Ok(changes)
}

fn malformed(message: &'static str) -> Error {
    Error::internal(message)
}

/// Splits `token_count` space-separated fields off the front of a record. The rest is the path,
/// which may itself contain spaces.
fn parse_prefix(record: &str, token_count: usize) -> Result<(Vec<&str>, &str)> {
    let mut tokens = Vec::with_capacity(token_count);
    let mut cursor = 0;
    for _ in 0..token_count {
        let Some(length) = record[cursor..].find(' ') else {
            return Err(malformed("Git returned an incomplete working-tree record."));
        };
        if length == 0 {
            return Err(malformed("Git returned an invalid working-tree field."));
        }
        tokens.push(&record[cursor..cursor + length]);
        cursor += length + 1;
    }
    let path = &record[cursor..];
    if path.is_empty() {
        return Err(malformed("Git returned an empty working-tree path."));
    }
    Ok((tokens, path))
}

fn parse_status_pair(pair: &str) -> Result<(char, char)> {
    let units: Vec<u16> = pair.encode_utf16().collect();
    match units[..] {
        [index, worktree] => Ok((normalize_status_code(index), normalize_status_code(worktree))),
        _ => Err(malformed("Git returned an invalid working-tree status.")),
    }
}

/// Maps one code unit of a status pair onto the contract's alphabet.
fn normalize_status_code(unit: u16) -> char {
    match u8::try_from(unit).map(char::from) {
        Ok(' ') => '.',
        Ok(code) if ".ACDMRTUX?!".contains(code) => code,
        _ => 'X',
    }
}

fn parse_mode(value: &str) -> Result<Option<String>> {
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed("Git returned an invalid working-tree mode."));
    }
    Ok((value != "000000").then(|| value.to_owned()))
}

fn parse_object_id(value: &str) -> Result<Option<String>> {
    if !value.is_empty() && value.bytes().all(|byte| byte == b'0') {
        return Ok(None);
    }
    if !is_object_id(value) {
        return Err(malformed("Git returned an invalid working-tree object ID."));
    }
    Ok(Some(value.to_owned()))
}

/// The score of an `R<score>` or `C<score>` field, when it is a whole number from 0 to 100.
fn parse_similarity(value: &str) -> Option<u8> {
    let digits = value.strip_prefix(['R', 'C'])?;
    if !(1..=3).contains(&digits.len()) || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok().filter(|similarity| *similarity <= 100)
}

/// An untracked (`? path`) or ignored (`! path`) record: everything after the marker and its
/// separator is the path.
fn visibility_record(
    kind: RawWorkingChangeKind,
    code: char,
    record: &str,
    empty: &'static str,
) -> Result<RawWorkingChange> {
    let mut rest = record.chars();
    rest.next();
    rest.next();
    let path = rest.as_str();
    if path.is_empty() {
        return Err(malformed(empty));
    }
    Ok(RawWorkingChange {
        kind,
        path: path.to_owned(),
        previous_path: None,
        index_status: code,
        worktree_status: code,
        head_mode: None,
        index_mode: None,
        worktree_mode: None,
        head_object_id: None,
        index_object_id: None,
        similarity: None,
    })
}

fn to_change(record: &RawWorkingChange, area: RepositoryWorkingChangeArea, code: char) -> RepositoryWorkingChange {
    let status = match record.kind {
        RawWorkingChangeKind::Unmerged => RepositoryWorkingChangeStatus::Unmerged,
        kind => status_for_code(kind, code),
    };
    let staged = area == RepositoryWorkingChangeArea::Staged;
    let unstaged = area == RepositoryWorkingChangeArea::Unstaged;
    let side = |staged_value: &Option<String>, unstaged_value: &Option<String>| {
        if staged {
            staged_value.clone()
        } else if unstaged {
            unstaged_value.clone()
        } else {
            None
        }
    };
    RepositoryWorkingChange {
        area,
        status,
        status_code: code,
        index_status: record.index_status,
        worktree_status: record.worktree_status,
        path: record.path.clone(),
        previous_path: record.previous_path.clone(),
        similarity: record.similarity,
        old_mode: side(&record.head_mode, &record.index_mode),
        new_mode: side(&record.index_mode, &record.worktree_mode),
        old_object_id: side(&record.head_object_id, &record.index_object_id),
        // Porcelain-v2 does not expose a worktree object ID without reading the file contents.
        new_object_id: if staged { record.index_object_id.clone() } else { None },
        // Git lists every untracked file by its name, except below a repository it does not enter.
        nested_repository: area == RepositoryWorkingChangeArea::Untracked && record.path.ends_with('/'),
    }
}

fn status_for_code(kind: RawWorkingChangeKind, code: char) -> RepositoryWorkingChangeStatus {
    match kind {
        RawWorkingChangeKind::Untracked => return RepositoryWorkingChangeStatus::Untracked,
        RawWorkingChangeKind::Ignored => return RepositoryWorkingChangeStatus::Ignored,
        RawWorkingChangeKind::Tracked | RawWorkingChangeKind::Unmerged => {}
    }
    match code {
        'A' => RepositoryWorkingChangeStatus::Added,
        'C' => RepositoryWorkingChangeStatus::Copied,
        'D' => RepositoryWorkingChangeStatus::Deleted,
        'M' => RepositoryWorkingChangeStatus::Modified,
        'R' => RepositoryWorkingChangeStatus::Renamed,
        'T' => RepositoryWorkingChangeStatus::TypeChanged,
        'U' => RepositoryWorkingChangeStatus::Unmerged,
        _ => RepositoryWorkingChangeStatus::Unknown,
    }
}

fn bounded_count(value: usize) -> u32 {
    value.min(WORKING_CHANGE_COUNT_LIMIT) as u32
}

#[cfg(test)]
mod tests;
