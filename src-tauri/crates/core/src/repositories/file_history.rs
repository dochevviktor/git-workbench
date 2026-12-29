//! File history, line attribution and exact historical file bytes.
//!
//! Everything here reads committed objects only: nothing is checked out and the working tree is
//! neither read nor changed. Git's output is treated as data. It is decoded as UTF-8 with invalid
//! bytes replaced by U+FFFD before any parsing, so a path or a name in another encoding is shown
//! with replacement characters instead of failing the read, and every response is checked against
//! the limits of the shared contract before it leaves the service.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::history::{clip, contract_date, MAX_BODY, MAX_PARENTS, MAX_PERSON_TEXT, MAX_SUBJECT, RAW_DATES};
use super::patch::{decode_c_string, CEscapes};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_repository_id, is_uuid, Invalid, Validate, Validation,
};
use crate::text::contract_len;

const FILE_HISTORY_READ_TIMEOUT_MS: u64 = 20_000;
const FILE_HISTORY_READ_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
/// Revisions one file history returns. One more is requested to learn whether there are more.
pub const MAXIMUM_FILE_HISTORY_REVISIONS: usize = 2_000;
/// The largest file that is attributed line by line.
pub const MAXIMUM_BLAME_BYTES: u64 = 4 * 1024 * 1024;
pub const MAXIMUM_BLAME_LINES: usize = 100_000;
pub const MAXIMUM_BLAME_COMMITS: usize = 2_000;
/// The largest historical file that is read whole.
pub const MAXIMUM_HISTORICAL_FILE_BYTES: usize = 8 * 1024 * 1024;
/// Used together with [`RAW_DATES`], so that `%ad` and `%cd` print what [`contract_date`] reads.
const COMMIT_FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b%x00";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

/// Removes leading and trailing white space as JavaScript's `String.prototype.trim` does.
pub(super) fn js_trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// `repositoryRevisionPathSchema`; the empty string is the root.
pub use super::working_tree::is_revision_path;

/// The contract's path of a file or directory inside a revision: a revision path that is not the
/// root.
pub fn is_historical_file_path(value: &str) -> bool {
    !value.is_empty() && is_revision_path(value)
}

/// `z.string().datetime({ offset: true })`: an RFC 3339 date and time with seconds, an optional
/// fraction, and `Z` or a numeric offset. The calendar date has to exist.
pub fn is_contract_datetime(value: &str) -> bool {
    static DATETIME: LazyLock<Regex> = LazyLock::new(|| {
        let date = concat!(
            r"(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29",
            r"|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])",
            r"|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)",
            r"|(?:02)-(?:0[1-9]|1[0-9]|2[0-8])))"
        );
        let time = r"(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\.[0-9]+)?";
        let zone = r"(?:Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])";
        pattern(&format!("^{date}T{time}{zone}$"))
    });
    DATETIME.is_match(value)
}

/// `repositoryHistoryReferenceKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryHistoryReferenceKind {
    Head,
    Branch,
    Remote,
    Tag,
    Stash,
    Other,
}

/// `repositoryHistoryDecorationSchema`: a reference that points at a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryDecoration {
    pub name: String,
    pub full_name: String,
    pub kind: RepositoryHistoryReferenceKind,
    pub target: String,
    pub is_head: bool,
}

/// `repositoryHistoryPersonSchema`. The date is strict ISO 8601 with the person's own offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryPerson {
    pub name: String,
    pub email: String,
    pub date: String,
}

/// `repositoryHistoryCommitSchema`. File history and blame never decorate commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryCommit {
    pub id: String,
    pub parents: Vec<String>,
    pub author: RepositoryHistoryPerson,
    pub committer: RepositoryHistoryPerson,
    pub subject: String,
    pub body: String,
    pub decorations: Vec<RepositoryHistoryDecoration>,
}

/// `repositoryCommitChangeStatusSchema`.
pub use super::raw_changes::RepositoryCommitChangeStatus;

/// `repositoryHistoryScopeSchema`: what a history follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryHistoryScope {
    /// One file, followed across renames.
    File {},
    /// Everything below a directory, with files renamed out of it still followed.
    Directory {},
    /// A range of lines of one file, counted from one and inclusive.
    Lines { start: u32, end: u32 },
}

impl Validate for RepositoryHistoryScope {
    fn validate(&self) -> Validation {
        match *self {
            Self::File {} | Self::Directory {} => Ok(()),
            Self::Lines { start, end } => {
                check((1..=1_000_000).contains(&start), "history scope start")?;
                check((1..=1_000_000).contains(&end), "history scope end")?;
                check(end >= start && end - start < 100_000, "history scope range")
            }
        }
    }
}

/// `repositoryHistoricalFileRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoricalFileRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
}

fn validate_historical_file(id: &str, commit_id: &str, path: &str) -> Validation {
    check(is_repository_id(id), "repository id")?;
    check(is_object_id(commit_id), "commit id")?;
    check(is_historical_file_path(path), "historical file path")
}

impl Validate for RepositoryHistoricalFileRequest {
    fn validate(&self) -> Validation {
        validate_historical_file(&self.id, &self.commit_id, &self.path)
    }
}

/// `repositoryFileHistoryRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryFileHistoryRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<RepositoryHistoryScope>,
    /// Names the read so that the window can cancel it.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
}

impl Validate for RepositoryFileHistoryRequest {
    fn validate(&self) -> Validation {
        validate_historical_file(&self.id, &self.commit_id, &self.path)?;
        self.scope.validate()?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "read id")
    }
}

/// The theme an inspector window opens with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InspectorTheme {
    System,
    Light,
    Dark,
}

/// `repositoryFileHistoryOpenRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryFileHistoryOpenRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<RepositoryHistoryScope>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
    pub theme: InspectorTheme,
}

impl Validate for RepositoryFileHistoryOpenRequest {
    fn validate(&self) -> Validation {
        validate_historical_file(&self.id, &self.commit_id, &self.path)?;
        self.scope.validate()?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "read id")
    }
}

/// `repositoryHistoricalChangeSchema`: how one path changed in one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoricalChange {
    /// The path at this revision, which can be the pre-rename name.
    pub path: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub previous_path: Option<String>,
    pub status: RepositoryCommitChangeStatus,
    #[serde(deserialize_with = "strict::nullable")]
    pub similarity: Option<u8>,
}

/// `repositoryFileHistoryRevisionSchema`: a commit and the change it made to the followed path.
/// A directory history also lists every change below the directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryFileHistoryRevision {
    pub path: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub previous_path: Option<String>,
    pub status: RepositoryCommitChangeStatus,
    #[serde(deserialize_with = "strict::nullable")]
    pub similarity: Option<u8>,
    pub commit: RepositoryHistoryCommit,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub changes: Option<Vec<RepositoryHistoricalChange>>,
}

/// `repositoryFileHistorySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryFileHistory {
    pub repository_id: String,
    pub starting_commit_id: String,
    pub path: String,
    pub revisions: Vec<RepositoryFileHistoryRevision>,
    pub truncated: bool,
}

/// `repositoryFileHistoryContextSchema`: what a file-history inspector window was opened for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryFileHistoryContext {
    pub repository_id: String,
    pub commit_id: String,
    pub path: String,
    pub theme: InspectorTheme,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope: Option<RepositoryHistoryScope>,
}

/// `repositoryBlameRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBlameRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    /// Names the read so that the window can cancel it.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
}

impl Validate for RepositoryBlameRequest {
    fn validate(&self) -> Validation {
        validate_historical_file(&self.id, &self.commit_id, &self.path)?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "read id")
    }
}

/// `repositoryBlameOpenRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBlameOpenRequest {
    pub id: String,
    pub commit_id: String,
    pub path: String,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
    pub theme: InspectorTheme,
}

impl Validate for RepositoryBlameOpenRequest {
    fn validate(&self) -> Validation {
        validate_historical_file(&self.id, &self.commit_id, &self.path)?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "read id")
    }
}

/// `repositoryBlameLineSchema`: one line of the file and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBlameLine {
    /// The line number in the blamed revision, counted from one.
    pub line: u32,
    pub commit_id: String,
    /// The line without its line ending.
    pub content: String,
    /// The path the line had in `commit_id`, which differs after a rename, a move or a copy.
    pub original_path: String,
    pub original_line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryBlameState {
    Text,
    Binary,
    TooLarge,
}

/// `repositoryBlameSchema`. Only the `Text` state carries lines and commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBlame {
    pub repository_id: String,
    pub commit_id: String,
    pub path: String,
    pub state: RepositoryBlameState,
    #[serde(deserialize_with = "strict::nullable")]
    pub byte_length: Option<u64>,
    /// The commits the lines refer to, each once.
    pub commits: Vec<RepositoryHistoryCommit>,
    pub lines: Vec<RepositoryBlameLine>,
    pub truncated: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub message: Option<String>,
}

/// `repositoryBlameContextSchema`: what a blame inspector window was opened for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryBlameContext {
    pub repository_id: String,
    pub commit_id: String,
    pub path: String,
    pub theme: InspectorTheme,
}

/// The selected revision does not exist in this repository (any more).
///
/// The repository facade recognises this type to tell the user that the revision is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The selected historical revision is not available.")]
pub struct FileHistoryNotFoundError;

/// The selected path cannot be read as asked at the selected revision. The message is written for
/// the user, and the repository facade recognises this type to pass it on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct FileHistoryPathError(pub String);

impl Default for FileHistoryPathError {
    fn default() -> Self {
        Self(String::from("The selected historical file path is not available."))
    }
}

fn path_error(message: &str) -> Error {
    Error::other(FileHistoryPathError(message.to_owned()))
}

/// What a file-history, blame or historical-file read works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFileHistoryInput {
    pub repository_id: String,
    /// The working tree, or the common directory of a bare repository.
    pub cwd: PathBuf,
    pub commit_id: String,
    pub path: String,
    /// Only a file history has a scope; `None` follows the file.
    pub scope: Option<RepositoryHistoryScope>,
}

pub type ReadBlameInput = ReadFileHistoryInput;

/// One commit of a file-history log with every change Git listed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFileHistoryRecord {
    pub commit: RepositoryHistoryCommit,
    pub changes: Vec<RepositoryHistoricalChange>,
}

fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(FILE_HISTORY_READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
}

fn assert_revision_path(path: &str) -> Result<()> {
    if !is_revision_path(path) || path.is_empty() {
        return Err(path_error("The historical file path is not valid."));
    }
    Ok(())
}

async fn ensure_commit(runner: &dyn GitRun, cwd: &Path, commit_id: &str) -> Result<()> {
    if !is_object_id(commit_id) {
        return Err(Error::other(FileHistoryNotFoundError));
    }
    match runner
        .run(
            &git_args!["cat-file", "-e", format!("{commit_id}^{{commit}}")],
            read_options(cwd, 1_024),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_git_command() => Err(Error::other(FileHistoryNotFoundError)),
        Err(error) => Err(error),
    }
}

fn parse_blob_size(value: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::internal("Git returned an invalid historical file size."));
    }
    match value.parse::<u64>() {
        Ok(size) if size <= 1_000_000_000_000 => Ok(size),
        _ => Err(Error::internal("Git returned an unsupported historical file size.")),
    }
}

fn outside_contract(what: &str) -> Error {
    Error::internal(format!("Git returned a value the contract does not allow: {what}."))
}

fn within(condition: bool, what: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(outside_contract(what))
    }
}

fn check_person(person: &RepositoryHistoryPerson) -> Result<()> {
    within(contract_len(&person.name) <= 4_096, "person name")?;
    within(contract_len(&person.email) <= 4_096, "person email")?;
    within(is_contract_datetime(&person.date), "person date")
}

fn check_commit(commit: &RepositoryHistoryCommit) -> Result<()> {
    within(is_object_id(&commit.id), "commit id")?;
    within(
        commit.parents.len() <= 128 && commit.parents.iter().all(|parent| is_object_id(parent)),
        "commit parents",
    )?;
    check_person(&commit.author)?;
    check_person(&commit.committer)?;
    within(contract_len(&commit.subject) <= 16_384, "commit subject")?;
    within(contract_len(&commit.body) <= 262_144, "commit body")?;
    within(commit.decorations.len() <= 10_000, "commit decorations")?;
    for decoration in &commit.decorations {
        within((1..=4_096).contains(&contract_len(&decoration.name)), "decoration name")?;
        within(
            (1..=32_768).contains(&contract_len(&decoration.full_name)),
            "decoration full name",
        )?;
        within(is_object_id(&decoration.target), "decoration target")?;
    }
    Ok(())
}

fn check_change(path: &str, previous_path: Option<&str>, similarity: Option<u8>) -> Result<()> {
    within(is_historical_file_path(path), "change path")?;
    within(
        previous_path.is_none_or(is_historical_file_path),
        "previous change path",
    )?;
    within(
        similarity.is_none_or(|similarity| similarity <= 100),
        "change similarity",
    )
}

/// The limits `repositoryFileHistorySchema` puts on a response.
fn check_file_history(history: &RepositoryFileHistory) -> Result<()> {
    within(is_repository_id(&history.repository_id), "repository id")?;
    within(is_object_id(&history.starting_commit_id), "starting commit id")?;
    within(is_historical_file_path(&history.path), "history path")?;
    within(
        history.revisions.len() <= MAXIMUM_FILE_HISTORY_REVISIONS,
        "revision count",
    )?;
    for revision in &history.revisions {
        check_change(&revision.path, revision.previous_path.as_deref(), revision.similarity)?;
        check_commit(&revision.commit)?;
        if let Some(changes) = &revision.changes {
            within(changes.len() <= 10_000, "revision change count")?;
            for change in changes {
                check_change(&change.path, change.previous_path.as_deref(), change.similarity)?;
            }
        }
    }
    Ok(())
}

/// The limits `repositoryBlameSchema` puts on a response.
fn check_blame(blame: &RepositoryBlame) -> Result<()> {
    within(is_repository_id(&blame.repository_id), "repository id")?;
    within(is_object_id(&blame.commit_id), "blame commit id")?;
    within(is_historical_file_path(&blame.path), "blame path")?;
    within(
        blame.byte_length.is_none_or(|bytes| bytes <= 1_000_000_000_000),
        "blame byte length",
    )?;
    within(blame.commits.len() <= MAXIMUM_BLAME_COMMITS, "blame commit count")?;
    for commit in &blame.commits {
        check_commit(commit)?;
    }
    within(blame.lines.len() <= MAXIMUM_BLAME_LINES, "blame line count")?;
    for line in &blame.lines {
        within((1..=1_000_000).contains(&line.line), "blame line number")?;
        within(is_object_id(&line.commit_id), "blame line commit")?;
        within(contract_len(&line.content) <= 262_144, "blame line content")?;
        within(is_historical_file_path(&line.original_path), "blame original path")?;
        within((1..=1_000_000).contains(&line.original_line), "blame original line")?;
    }
    within(
        blame
            .message
            .as_deref()
            .is_none_or(|message| contract_len(message) <= 512),
        "blame message",
    )
}

/// Reads one bounded file timeline. Git's --follow output is kept backend-owned and parsed as data.
///
/// A file is followed across renames. A directory history lists the commits that changed anything
/// below the directory, and a line history only those that changed the selected lines. At most
/// 2,000 revisions are returned; `truncated` tells whether Git had more.
pub async fn read_file_history(runner: &dyn GitRun, input: ReadFileHistoryInput) -> Result<RepositoryFileHistory> {
    assert_revision_path(&input.path)?;
    ensure_commit(runner, &input.cwd, &input.commit_id).await?;
    let scope = input.scope.unwrap_or(RepositoryHistoryScope::File {});
    scope
        .validate()
        .map_err(|Invalid(reason)| Error::internal(format!("The history scope is not valid: {reason}.")))?;
    let directory = scope == RepositoryHistoryScope::Directory {};
    let maximum = format!("--max-count={}", MAXIMUM_FILE_HISTORY_REVISIONS + 1);
    let mut line_commits: Option<HashSet<String>> = None;
    if let RepositoryHistoryScope::Lines { start, end } = scope {
        let bytes = historical_file(runner, &input).await?;
        if bytes.contains(&0) {
            return Err(path_error("Select lines in a text file."));
        }
        let count = if bytes.is_empty() {
            0
        } else {
            bytes.iter().filter(|byte| **byte == b'\n').count() + 1 - usize::from(bytes.last() == Some(&b'\n'))
        };
        if usize::try_from(end).unwrap_or(usize::MAX) > count {
            return Err(path_error("The selected lines are outside this revision."));
        }
        let output = runner
            .run(
                &git_args![
                    "log",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-patch",
                    "--format=%H",
                    &maximum,
                    format!("-L{start},{end}:{}", input.path),
                    &input.commit_id
                ],
                read_options(&input.cwd, FILE_HISTORY_READ_OUTPUT_LIMIT),
            )
            .await?;
        let text = output.text();
        let commits: HashSet<String> = js_trim(&text)
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if commits.iter().any(|id| !is_object_id(id)) {
            return Err(Error::internal("Invalid line-history output."));
        }
        line_commits = Some(commits);
    }
    if directory {
        let kind = runner
            .run(
                &git_args!["cat-file", "-t", format!("{}:{}", input.commit_id, input.path)],
                read_options(&input.cwd, FILE_HISTORY_READ_OUTPUT_LIMIT),
            )
            .await?;
        if js_trim(&kind.text()) != "tree" {
            return Err(path_error("Select a directory at this revision."));
        }
    }
    let mut args = git_args!["-c", "core.quotepath=false", "log"];
    if directory {
        args.extend(git_args!["--full-history", "--topo-order"]);
    } else {
        args.push(String::from("--follow"));
    }
    args.extend(git_args![
        "--find-renames",
        "--no-ext-diff",
        "--no-textconv",
        &maximum,
        RAW_DATES,
        COMMIT_FORMAT,
        "--name-status",
        "-z",
        &input.commit_id,
        "--"
    ]);
    if !directory {
        args.push(input.path.clone());
    }
    let result = runner
        .run(&args, read_options(&input.cwd, FILE_HISTORY_READ_OUTPUT_LIMIT))
        .await?;
    let records = parse_file_history_log(&result.text())?;
    let record_count = records.len();
    let below = format!("{}/", input.path);
    // Track individual renamed descendants, without inferring that one moved file renamed a directory.
    let mut followed: HashSet<String> = HashSet::new();
    let mut revisions: Vec<RepositoryFileHistoryRevision> = Vec::new();
    for record in records {
        if line_commits
            .as_ref()
            .is_some_and(|commits| !commits.contains(&record.commit.id))
        {
            continue;
        }
        if directory {
            let changes: Vec<RepositoryHistoricalChange> = record
                .changes
                .into_iter()
                .filter(|change| {
                    change.path.starts_with(&below)
                        || followed.contains(&change.path)
                        || change
                            .previous_path
                            .as_deref()
                            .is_some_and(|previous| previous.starts_with(&below))
                })
                .collect();
            for change in &changes {
                if let Some(previous) = change.previous_path.as_deref().filter(|previous| !previous.is_empty()) {
                    if change.status == RepositoryCommitChangeStatus::Renamed {
                        followed.remove(&change.path);
                        followed.insert(previous.to_owned());
                    }
                }
            }
            if let Some(first) = changes.first().cloned() {
                revisions.push(RepositoryFileHistoryRevision {
                    path: first.path,
                    previous_path: first.previous_path,
                    status: first.status,
                    similarity: first.similarity,
                    commit: record.commit,
                    changes: Some(changes),
                });
            }
            continue;
        }
        if let Some(change) = choose_file_history_change(record.changes, &input.path) {
            revisions.push(RepositoryFileHistoryRevision {
                path: change.path,
                previous_path: change.previous_path,
                status: change.status,
                similarity: change.similarity,
                commit: record.commit,
                changes: None,
            });
        }
    }
    let truncated = revisions.len() > MAXIMUM_FILE_HISTORY_REVISIONS || record_count > MAXIMUM_FILE_HISTORY_REVISIONS;
    revisions.truncate(MAXIMUM_FILE_HISTORY_REVISIONS);
    let response = RepositoryFileHistory {
        repository_id: input.repository_id,
        starting_commit_id: input.commit_id,
        path: input.path,
        revisions,
        truncated,
    };
    check_file_history(&response)?;
    Ok(response)
}

async fn historical_file(runner: &dyn GitRun, input: &ReadFileHistoryInput) -> Result<Vec<u8>> {
    assert_revision_path(&input.path)?;
    ensure_commit(runner, &input.cwd, &input.commit_id).await?;
    let object = format!("{}:{}", input.commit_id, input.path);
    let kind = runner
        .run(&git_args!["cat-file", "-t", &object], read_options(&input.cwd, 1_024))
        .await?;
    if js_trim(&kind.text()) != "blob" {
        return Err(path_error("The selected path is not a file."));
    }
    let size = runner
        .run(&git_args!["cat-file", "-s", &object], read_options(&input.cwd, 1_024))
        .await?;
    if parse_blob_size(js_trim(&size.text()))? > MAXIMUM_HISTORICAL_FILE_BYTES as u64 {
        return Err(path_error("Historical Save As supports files up to 8 MiB."));
    }
    let result = runner
        .run(
            &git_args!["cat-file", "blob", &object],
            read_options(&input.cwd, MAXIMUM_HISTORICAL_FILE_BYTES),
        )
        .await?;
    Ok(result.stdout)
}

/// Exact object bytes, never a worktree read or a checkout.
///
/// Only a file of at most 8 MiB is read. No line-ending or text conversion is applied.
pub async fn read_historical_file(runner: &dyn GitRun, input: ReadFileHistoryInput) -> Result<Vec<u8>> {
    historical_file(runner, &input).await
}

/// Reads line attribution at a committed revision without reading or changing the checkout.
///
/// Lines moved within the file or copied from other files are attributed to where they came from.
/// A file over 4 MiB or with more than 2,000 attributing commits is reported as too large, a file
/// with a NUL byte as binary; neither carries lines. At most 100,000 lines are returned.
pub async fn read_blame(runner: &dyn GitRun, input: ReadBlameInput) -> Result<RepositoryBlame> {
    assert_revision_path(&input.path)?;
    ensure_commit(runner, &input.cwd, &input.commit_id).await?;
    let object = format!("{}:{}", input.commit_id, input.path);
    let kind = runner
        .run(&git_args!["cat-file", "-t", &object], read_options(&input.cwd, 1_024))
        .await?;
    if js_trim(&kind.text()) != "blob" {
        return Err(path_error("The selected revision path is not a file."));
    }
    let size = runner
        .run(&git_args!["cat-file", "-s", &object], read_options(&input.cwd, 1_024))
        .await?;
    let byte_length = parse_blob_size(js_trim(&size.text()))?;
    let without_lines = |state: RepositoryBlameState, truncated: bool, message: &str| -> Result<RepositoryBlame> {
        let response = RepositoryBlame {
            repository_id: input.repository_id.clone(),
            commit_id: input.commit_id.clone(),
            path: input.path.clone(),
            state,
            byte_length: Some(byte_length),
            commits: Vec::new(),
            lines: Vec::new(),
            truncated,
            message: Some(message.to_owned()),
        };
        check_blame(&response)?;
        Ok(response)
    };
    if byte_length > MAXIMUM_BLAME_BYTES {
        return without_lines(
            RepositoryBlameState::TooLarge,
            false,
            "This file is too large for inline blame.",
        );
    }

    let result = runner
        .run(
            &git_args![
                "-c",
                "core.quotepath=false",
                "blame",
                "--line-porcelain",
                "-M",
                "-C",
                "-C",
                &input.commit_id,
                "--",
                &input.path
            ],
            read_options(&input.cwd, FILE_HISTORY_READ_OUTPUT_LIMIT),
        )
        .await?;
    if result.stdout.contains(&0) {
        return without_lines(
            RepositoryBlameState::Binary,
            false,
            "Binary files do not have inline blame.",
        );
    }

    let mut lines = parse_blame_porcelain(&result.text())?;
    let mut seen: HashSet<&str> = HashSet::new();
    let unique_commit_ids: Vec<&str> = lines
        .iter()
        .map(|line| line.commit_id.as_str())
        .filter(|id| seen.insert(id))
        .collect();
    if unique_commit_ids.len() > MAXIMUM_BLAME_COMMITS {
        return without_lines(
            RepositoryBlameState::TooLarge,
            true,
            "This file has too many attribution groups for inline blame.",
        );
    }
    let commits = read_commit_metadata(runner, &input.cwd, &unique_commit_ids).await?;
    let truncated = lines.len() > MAXIMUM_BLAME_LINES;
    lines.truncate(MAXIMUM_BLAME_LINES);
    let response = RepositoryBlame {
        repository_id: input.repository_id,
        commit_id: input.commit_id,
        path: input.path,
        state: RepositoryBlameState::Text,
        byte_length: Some(byte_length),
        commits,
        lines,
        truncated,
        message: None,
    };
    check_blame(&response)?;
    Ok(response)
}

/// The failures of one commit header, worded for the read that parses it.
struct CommitMessages {
    invalid: &'static str,
    incomplete: &'static str,
    metadata: &'static str,
}

const FILE_HISTORY_MESSAGES: CommitMessages = CommitMessages {
    invalid: "Git returned an invalid file-history commit.",
    incomplete: "Git returned an incomplete file-history commit.",
    metadata: "Git returned invalid file-history metadata.",
};

const BLAME_MESSAGES: CommitMessages = CommitMessages {
    invalid: "Git returned an invalid blame commit.",
    incomplete: "Git returned an incomplete blame commit.",
    metadata: "Git returned invalid blame metadata.",
};

/// The ten NUL-terminated fields of [`COMMIT_FORMAT`] starting at `cursor`, or `None` at the end
/// of the output.
///
/// An unusual date, a long text or a long list of parents is cut to the contract as the repository
/// history does it: every commit that history lists can be read here as well.
fn parse_commit_fields(
    fields: &[&str],
    cursor: usize,
    messages: &CommitMessages,
) -> Result<Option<RepositoryHistoryCommit>> {
    let id = match fields.get(cursor) {
        Some(field) => normalize_commit_id_field(field),
        None => return Ok(None),
    };
    if id.is_empty() {
        return Ok(None);
    }
    if !is_object_id(id) {
        return Err(Error::internal(messages.invalid));
    }
    let Some(
        [parents, author_name, author_email, author_date, committer_name, committer_email, committer_date, subject, body],
    ) = fields.get(cursor + 1..cursor + 10)
    else {
        return Err(Error::internal(messages.incomplete));
    };
    if !is_object_id_list(parents) {
        return Err(Error::internal(messages.metadata));
    }
    Ok(Some(RepositoryHistoryCommit {
        id: id.to_owned(),
        parents: parents
            .split(' ')
            .filter(|parent| !parent.is_empty())
            .take(MAX_PARENTS)
            .map(str::to_owned)
            .collect(),
        author: person(author_name, author_email, author_date),
        committer: person(committer_name, committer_email, committer_date),
        subject: clip((*subject).to_owned(), MAX_SUBJECT),
        body: clip((*body).to_owned(), MAX_BODY),
        decorations: Vec::new(),
    }))
}

/// Parses `git log --name-status -z` output written with the service's commit format: NUL-separated
/// commit fields followed by the commit's changes. It never accepts Git expressions as input.
///
/// A commit Git lists without changes (a merge, for instance) yields a record with none.
pub fn parse_file_history_log(output: &str) -> Result<Vec<ParsedFileHistoryRecord>> {
    let fields: Vec<&str> = output.split('\0').collect();
    let mut records = Vec::new();
    let mut cursor = 0;
    while cursor < fields.len() {
        cursor = skip_empty_fields(&fields, cursor);
        let Some(commit) = parse_commit_fields(&fields, cursor, &FILE_HISTORY_MESSAGES)? else {
            break;
        };
        cursor += 10;
        let mut changes: Vec<RepositoryHistoricalChange> = Vec::new();
        while let Some(raw_status) = fields.get(cursor) {
            let status = normalize_status(raw_status);
            if status.is_empty() {
                cursor += 1;
                continue;
            }
            if is_object_id(normalize_commit_id_field(status)) {
                break;
            }
            let code = match status.chars().next() {
                Some(code) if is_status(status) => code,
                _ => return Err(Error::internal("Git returned an invalid file-history change.")),
            };
            if code == 'R' || code == 'C' {
                let (Some(previous_path), Some(path)) = (fields.get(cursor + 1), fields.get(cursor + 2)) else {
                    return Err(Error::internal("Git returned an incomplete file-history rename."));
                };
                if previous_path.is_empty() || path.is_empty() {
                    return Err(Error::internal("Git returned an incomplete file-history rename."));
                }
                changes.push(RepositoryHistoricalChange {
                    status: if code == 'R' {
                        RepositoryCommitChangeStatus::Renamed
                    } else {
                        RepositoryCommitChangeStatus::Copied
                    },
                    path: (*path).to_owned(),
                    previous_path: Some((*previous_path).to_owned()),
                    similarity: parse_similarity(status),
                });
                cursor += 3;
            } else {
                let Some(path) = fields.get(cursor + 1).filter(|path| !path.is_empty()) else {
                    return Err(Error::internal("Git returned an incomplete file-history path."));
                };
                changes.push(RepositoryHistoricalChange {
                    status: change_status(code),
                    path: (*path).to_owned(),
                    previous_path: None,
                    similarity: None,
                });
                cursor += 2;
            }
        }
        records.push(ParsedFileHistoryRecord { commit, changes });
    }
    Ok(records)
}

/// Parses `git blame --line-porcelain` output: for every line a header naming the commit and the
/// line numbers, the commit's metadata including the original file name, and the content after a
/// tab. A carriage return before the line feed belongs to the line ending, not to the content.
pub fn parse_blame_porcelain(output: &str) -> Result<Vec<RepositoryBlameLine>> {
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"^([0-9a-f]{40}|[0-9a-f]{64}) ([0-9]+) ([0-9]+)(?: [0-9]+)?$"));
    let lines: Vec<&str> = output.split('\n').collect();
    let mut result = Vec::new();
    let mut cursor = 0;
    while cursor < lines.len() {
        let header = lines[cursor].strip_suffix('\r').unwrap_or(lines[cursor]);
        if header.is_empty() {
            cursor += 1;
            continue;
        }
        let Some(captures) = HEADER.captures(header) else {
            return Err(Error::internal("Git returned an invalid blame line header."));
        };
        let line = match captures[3].parse::<u64>() {
            Ok(line @ 1..=1_000_000) => line as u32,
            _ => return Err(Error::internal("Git returned an invalid blame line number.")),
        };
        cursor += 1;
        let mut content: Option<&str> = None;
        let mut original_path: Option<String> = None;
        while cursor < lines.len() {
            let metadata = lines[cursor];
            if let Some(filename) = metadata.strip_prefix("filename ") {
                original_path = Some(decode_git_path(filename)?);
            }
            if let Some(text) = metadata.strip_prefix('\t') {
                content = Some(text.strip_suffix('\r').unwrap_or(text));
                cursor += 1;
                break;
            }
            cursor += 1;
        }
        let (Some(content), Some(original_path)) = (content, original_path.filter(|path| !path.is_empty())) else {
            return Err(Error::internal("Git returned an incomplete blame line."));
        };
        result.push(RepositoryBlameLine {
            line,
            commit_id: captures[1].to_owned(),
            content: content.to_owned(),
            original_path,
            // A number too large to represent is as invalid as any other above the contract's limit.
            original_line: captures[2].parse::<u32>().unwrap_or(u32::MAX),
        });
    }
    Ok(result)
}

/// A file name as blame prints it: verbatim, or as a quoted C string when it contains a control
/// character, a quote or a backslash.
fn decode_git_path(value: &str) -> Result<String> {
    if !value.starts_with('"') {
        return Ok(value.to_owned());
    }
    // The first and the last UTF-16 code unit are dropped, whatever the last one is. Dropping half
    // of a character outside the Basic Multilingual Plane leaves a half that is no character.
    let mut characters = value.chars();
    characters.next();
    let last = characters.next_back();
    let mut inner = characters.as_str().to_owned();
    if last.is_some_and(|last| last.len_utf16() == 2) {
        inner.push(char::REPLACEMENT_CHARACTER);
    }
    decode_c_string(&inner, CEscapes::All).ok_or_else(|| Error::internal("Git returned an invalid quoted blame path."))
}

async fn read_commit_metadata(
    runner: &dyn GitRun,
    cwd: &Path,
    commit_ids: &[&str],
) -> Result<Vec<RepositoryHistoryCommit>> {
    if commit_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = git_args![
        "-c",
        "core.quotepath=false",
        "log",
        "--no-walk=unsorted",
        RAW_DATES,
        COMMIT_FORMAT
    ];
    args.extend(commit_ids.iter().map(|id| (*id).to_owned()));
    let result = runner
        .run(&args, read_options(cwd, FILE_HISTORY_READ_OUTPUT_LIMIT))
        .await?;
    parse_commit_metadata(&result.text())
}

fn parse_commit_metadata(output: &str) -> Result<Vec<RepositoryHistoryCommit>> {
    let fields: Vec<&str> = output.split('\0').collect();
    let mut commits = Vec::new();
    let mut cursor = 0;
    while cursor < fields.len() {
        cursor = skip_empty_fields(&fields, cursor);
        let Some(commit) = parse_commit_fields(&fields, cursor, &BLAME_MESSAGES)? else {
            break;
        };
        commits.push(commit);
        cursor += 10;
    }
    Ok(commits)
}

/// The change that belongs to the followed file: at the requested path, else renamed from it, else
/// the first one Git listed (the file under an earlier name).
fn choose_file_history_change(
    changes: Vec<RepositoryHistoricalChange>,
    requested_path: &str,
) -> Option<RepositoryHistoricalChange> {
    let index = changes
        .iter()
        .position(|change| change.path == requested_path)
        .or_else(|| {
            changes
                .iter()
                .position(|change| change.previous_path.as_deref() == Some(requested_path))
        })
        .unwrap_or(0);
    changes.into_iter().nth(index)
}

/// Skips the separators between commits: empty fields and fields holding only a line ending.
fn skip_empty_fields(fields: &[&str], mut cursor: usize) -> usize {
    while let Some(field) = fields.get(cursor) {
        if !field.is_empty() && *field != "\n" && *field != "\r\n" {
            break;
        }
        cursor += 1;
    }
    cursor
}

fn strip_line_ending(value: &str) -> Option<&str> {
    value.strip_prefix("\r\n").or_else(|| value.strip_prefix('\n'))
}

/// A change status: one letter, or `R` or `C` with a similarity of up to three digits.
fn is_status(value: &str) -> bool {
    match value.as_bytes() {
        [letter] => b"ACDMRTUX?".contains(letter),
        [b'R' | b'C', digits @ ..] => (1..=3).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// The status without the line endings Git puts between a commit's fields and its changes. A
/// field that is not a status is returned as it is.
fn normalize_status(value: &str) -> &str {
    let mut rest = value;
    while let Some(stripped) = strip_line_ending(rest) {
        rest = stripped;
    }
    if is_status(rest) {
        rest
    } else {
        value
    }
}

/// Removes one leading line ending when a whole object ID follows it.
fn normalize_commit_id_field(value: &str) -> &str {
    let Some(rest) = strip_line_ending(value) else {
        return value;
    };
    let bytes = rest.as_bytes();
    let digits = bytes
        .iter()
        .take_while(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .count();
    let ends_at = |length: usize| {
        digits >= length
            && bytes
                .get(length)
                .is_none_or(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))
    };
    if ends_at(64) || ends_at(40) {
        rest
    } else {
        value
    }
}

fn person(name: &str, email: &str, date: &str) -> RepositoryHistoryPerson {
    RepositoryHistoryPerson {
        name: clip(name.to_owned(), MAX_PERSON_TEXT),
        email: clip(email.to_owned(), MAX_PERSON_TEXT),
        date: contract_date(date),
    }
}

fn is_object_id_list(value: &str) -> bool {
    value.is_empty() || value.split(' ').all(is_object_id)
}

fn parse_similarity(status: &str) -> Option<u8> {
    let digits = status.strip_prefix(['R', 'C'])?;
    if !(1..=3).contains(&digits.len()) || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok().filter(|value| *value <= 100)
}

fn change_status(code: char) -> RepositoryCommitChangeStatus {
    match code {
        'A' => RepositoryCommitChangeStatus::Added,
        'D' => RepositoryCommitChangeStatus::Deleted,
        'M' => RepositoryCommitChangeStatus::Modified,
        'R' => RepositoryCommitChangeStatus::Renamed,
        'T' => RepositoryCommitChangeStatus::TypeChanged,
        'U' => RepositoryCommitChangeStatus::Unmerged,
        _ => RepositoryCommitChangeStatus::Unknown,
    }
}

#[cfg(test)]
mod tests;
