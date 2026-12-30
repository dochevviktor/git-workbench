//! One page of commits for the history view, with the references, stashes and tracking state the
//! graph needs beside it.
//!
//! This is the read that runs most often and on the largest repositories. Git's output is parsed as
//! bytes in one pass: a record borrows its fields from the output, every record is checked, and text
//! is decoded only for the commits that are on the page. Nothing a caller supplies becomes a revision
//! expression, an option or a pattern: object IDs are checked, and search text is one escaped
//! argument.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use super::file_history::{
    js_trim, RepositoryHistoryCommit, RepositoryHistoryDecoration, RepositoryHistoryReferenceKind,
};
use super::person::{contract_date, RepositoryHistoryPerson, RAW_DATES};
use super::stash::{non_blank, outside_contract, read_stashes, RepositoryStashEntry};
use crate::dto::{HeadState, RepositoryHead};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_object_id, is_repository_id, is_uuid, len_between, Validate, Validation};
use crate::text::{contract_len, truncate_utf16};

const HISTORY_READ_TIMEOUT_MS: u64 = 15_000;
const HISTORY_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
/// Enough for the IDs of `MAX_LOCATED_COMMITS` commits.
const LOCATE_OUTPUT_LIMIT: usize = 14 * 1024 * 1024;
const MAX_HISTORY_OFFSET: usize = 1_000_000;
const MAX_LOST_COMMITS: usize = 20_000;
const MAX_LOCATED_COMMITS: usize = 200_000;
const MAX_REFERENCES: usize = 10_000;
/// How many references Git lists at most for one page. Those the page carries are chosen from them.
const MAX_LISTED_REFERENCES: usize = 50_000;
const REFERENCE_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// The names under which stashes are listed. Git has no such references.
const STASH_REFERENCE_PREFIX: &str = "refs/git-workbench/stash/";
const COMMIT_FIELD_COUNT: usize = 10;
const REFERENCE_FIELD_COUNT: usize = 6;
/// Dates are printed as seconds and offset (see `RAW_DATES`), because Git's own ISO form of an unusual
/// date is not always a date.
const COMMIT_PRETTY: &str = "--pretty=format:%H%x00%P%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b%x00";
/// The limits of the shared contract for one item. An item beyond a limit is cut, never refused:
/// one unusual commit or reference must not hide the history.
pub(super) const MAX_PERSON_TEXT: usize = 4_096;
pub(super) const MAX_SUBJECT: usize = 16_384;
pub(super) const MAX_BODY: usize = 262_144;
pub(super) const MAX_PARENTS: usize = 128;
const MAX_REFERENCE_NAME: usize = 4_096;
const MAX_FULL_REFERENCE_NAME: usize = 32_768;
const REFERENCE_FORMAT: &str =
    "--format=%(refname)%00%(objectname)%00%(objecttype)%00%(upstream)%00%(upstream:short)%00%(HEAD)%00";

/// `repositoryHistoryReferenceSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryReference {
    pub name: String,
    pub full_name: String,
    pub kind: RepositoryHistoryReferenceKind,
    /// The object the reference resolves to; for an annotated tag, what the tag finally points at.
    pub target: String,
    pub is_head: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub upstream: Option<String>,
    /// A configured upstream that no longer exists locally, so the branch is stale.
    pub upstream_gone: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub ahead: Option<u32>,
    #[serde(deserialize_with = "strict::nullable")]
    pub behind: Option<u32>,
}

/// `repositoryHistoryTrackingSchema`: the current branch against its upstream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryTracking {
    #[serde(deserialize_with = "strict::nullable")]
    pub upstream: Option<String>,
    #[serde(deserialize_with = "strict::nullable")]
    pub ahead: Option<u32>,
    #[serde(deserialize_with = "strict::nullable")]
    pub behind: Option<u32>,
}

/// The commit field a search looks in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HistorySearchField {
    Message,
    Author,
    Path,
    Content,
    Hash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HistorySearchScope {
    Repository,
    CurrentBranch,
}

fn trimmed<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(js_trim(&value).to_owned())
}

/// `repositoryHistoryFilterSchema`. Named search fields and scopes keep Git arguments
/// backend-owned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryHistoryFilter {
    All {},
    /// The ancestry of one commit.
    Reference {
        target: String,
    },
    CommitSearch {
        /// Literal text. Surrounding white space is removed when the request is read.
        #[serde(deserialize_with = "trimmed")]
        query: String,
        /// `None` searches messages.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        field: Option<HistorySearchField>,
        /// `None` searches the whole repository.
        #[serde(
            default,
            deserialize_with = "strict::optional",
            skip_serializing_if = "Option::is_none"
        )]
        scope: Option<HistorySearchScope>,
    },
}

impl RepositoryHistoryFilter {
    fn is_current_branch_search(&self) -> bool {
        matches!(
            self,
            Self::CommitSearch {
                scope: Some(HistorySearchScope::CurrentBranch),
                ..
            }
        )
    }
}

impl Validate for RepositoryHistoryFilter {
    fn validate(&self) -> Validation {
        match self {
            Self::All {} => Ok(()),
            Self::Reference { target } => check(is_object_id(target), "history filter target"),
            Self::CommitSearch { query, .. } => {
                len_between(query, 1, 256, "history filter query")?;
                check(!query.contains('\0'), "history filter query")
            }
        }
    }
}

/// `repositoryHistoryAnchorSchema`: a position to page to without knowing its offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryHistoryAnchor {
    /// The page with this commit in its middle.
    Commit { commit_id: String },
    /// The last page.
    Oldest {},
}

impl Validate for RepositoryHistoryAnchor {
    fn validate(&self) -> Validation {
        match self {
            Self::Commit { commit_id } => check(is_object_id(commit_id), "history anchor"),
            Self::Oldest {} => Ok(()),
        }
    }
}

/// `repositoryHistoryModeSchema`: the normal graph, or one that starts with the commits only
/// reflogs still reach.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryHistoryMode {
    #[default]
    Normal,
    Reflog,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HistorySortOrder {
    #[default]
    Topological,
    Date,
}

/// `repositoryHistoryRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryRequest {
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_order: Option<HistorySortOrder>,
    pub id: String,
    pub offset: u32,
    pub limit: u32,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub filter: Option<RepositoryHistoryFilter>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub anchor: Option<RepositoryHistoryAnchor>,
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<RepositoryHistoryMode>,
    /// Names the read so that the window can cancel it.
    #[serde(
        default,
        deserialize_with = "strict::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_id: Option<String>,
}

impl Validate for RepositoryHistoryRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(self.offset as usize <= MAX_HISTORY_OFFSET, "history offset")?;
        check((1..=100).contains(&self.limit), "history limit")?;
        self.filter.validate()?;
        self.anchor.validate()?;
        check(self.read_id.as_deref().is_none_or(is_uuid), "read id")
    }
}

/// `repositoryHistoryPageSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryHistoryPage {
    pub repository_id: String,
    /// Where the page starts. An anchored read finds this position itself.
    pub offset: u32,
    pub commits: Vec<RepositoryHistoryCommit>,
    pub references: Vec<RepositoryHistoryReference>,
    /// The repository has references that are not in `references`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub references_incomplete: bool,
    pub head: RepositoryHead,
    pub tracking: RepositoryHistoryTracking,
    pub has_more: bool,
    #[serde(deserialize_with = "strict::nullable")]
    pub next_offset: Option<u32>,
}

/// What one history read works on. `None` stands for the whole repository, no anchor, the normal
/// mode and topological order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadHistoryInput {
    pub repository_id: String,
    /// The working tree, or the common directory of a bare repository.
    pub cwd: PathBuf,
    pub head: RepositoryHead,
    /// Ignored when there is an anchor.
    pub offset: usize,
    pub limit: usize,
    pub filter: Option<RepositoryHistoryFilter>,
    pub anchor: Option<RepositoryHistoryAnchor>,
    pub mode: Option<RepositoryHistoryMode>,
    pub sort_order: Option<HistorySortOrder>,
}

impl ReadHistoryInput {
    /// A page of the complete normal history.
    pub fn new(
        repository_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        head: RepositoryHead,
        offset: usize,
        limit: usize,
    ) -> Self {
        Self {
            repository_id: repository_id.into(),
            cwd: cwd.into(),
            head,
            offset,
            limit,
            filter: None,
            anchor: None,
            mode: None,
            sort_order: None,
        }
    }
}

/// The parts of a read that every `git log` of it shares.
struct HistoryQuery<'a> {
    runner: &'a dyn GitRun,
    cwd: &'a Path,
    head_commit: Option<&'a str>,
    filter: &'a RepositoryHistoryFilter,
    sort_order: HistorySortOrder,
    stashes: &'a [RepositoryStashEntry],
}

/// The most commits a command line names. Windows allows 32,767 characters.
const MAX_NAMED_COMMITS: usize = 100;

struct NormalHistoryPage {
    commits: Vec<RepositoryHistoryCommit>,
    has_more: bool,
}

/// Reads one bounded, machine-formatted history page.
pub async fn read_repository_history(runner: &dyn GitRun, input: ReadHistoryInput) -> Result<RepositoryHistoryPage> {
    let ReadHistoryInput {
        repository_id,
        cwd,
        head,
        limit,
        filter,
        anchor,
        ..
    } = input;
    let filter = filter.unwrap_or(RepositoryHistoryFilter::All {});
    let reflog = input.mode == Some(RepositoryHistoryMode::Reflog);
    if reflog && filter != (RepositoryHistoryFilter::All {}) {
        return Err(Error::invalid_request(
            "Reflog mode is only available for the complete repository history.",
        ));
    }
    let (stashes, more_stashes) = read_stashes(runner, &cwd).await?;
    let query = HistoryQuery {
        runner,
        cwd: &cwd,
        head_commit: head.commit.as_deref(),
        filter: &filter,
        sort_order: input.sort_order.unwrap_or_default(),
        stashes: &stashes,
    };

    let commits = async {
        let lost_output = if reflog {
            read_lost_commits(runner, &cwd).await?
        } else {
            Vec::new()
        };
        let lost = parse_lost_commits(&lost_output)?;
        let offset = match &anchor {
            Some(anchor) => query.locate(anchor, limit, &lost).await?,
            None => input.offset,
        };

        let page_end = offset.saturating_add(limit);
        let lost_page = &lost[offset.min(lost.len())..page_end.min(lost.len())];
        let mut commits: Vec<RepositoryHistoryCommit> = lost_page.iter().map(CommitRecord::to_commit).collect();
        let has_more = if page_end >= lost.len() {
            let normal = query.read(offset.saturating_sub(lost.len()), limit).await?;
            // Behind lost commits the normal history fills only the rest of the page.
            let normal_slots = if lost_page.is_empty() {
                normal.commits.len()
            } else {
                limit - lost_page.len()
            };
            let has_more = normal.has_more || normal.commits.len() > normal_slots;
            commits.extend(normal.commits.into_iter().take(normal_slots));
            has_more
        } else {
            true
        };
        Ok((commits, has_more, offset, page_end))
    };
    // The references do not depend on the page, so nobody waits for them after it.
    let ((mut commits, has_more_from_git, offset, page_end), listing, peeled_output) = tokio::try_join!(
        commits,
        list_references(runner, &cwd, &head),
        read_dereferenced(runner, &cwd),
    )?;
    let mut raw_references = listing.parse()?;
    raw_references.retain(|reference| reference.full_name != "refs/stash");
    let peeled_output = match peeled_output {
        Some(output) => output,
        None => peel_listed(runner, &cwd, &raw_references).await?,
    };
    let peeled_targets = parse_peeled_targets(&peeled_output);
    let mut references = create_references(&raw_references, listing.complete, &peeled_targets, &head, &stashes);
    let tracking = read_tracking(runner, &cwd, &head, &references, &raw_references).await?;
    for reference in &mut references {
        if reference.is_head && reference.kind == RepositoryHistoryReferenceKind::Branch {
            reference.ahead = tracking.ahead;
            reference.behind = tracking.behind;
        }
    }
    let references_incomplete =
        limit_references(&mut references, &commits, &raw_references) || more_stashes || !listing.complete;
    add_decorations(&mut commits, &references);

    let can_continue = has_more_from_git && page_end <= MAX_HISTORY_OFFSET;
    let page = RepositoryHistoryPage {
        repository_id,
        offset: u32::try_from(offset).map_err(|_| outside_contract("history offset"))?,
        commits,
        references,
        references_incomplete,
        head,
        tracking,
        has_more: can_continue,
        next_offset: can_continue.then_some(page_end as u32),
    };
    check_page(&page)?;
    Ok(page)
}

impl HistoryQuery<'_> {
    /// Finds the offset of a distant selection without rendering every commit before it.
    async fn locate(&self, anchor: &RepositoryHistoryAnchor, limit: usize, lost: &[CommitRecord<'_>]) -> Result<usize> {
        let wanted = match anchor {
            RepositoryHistoryAnchor::Commit { commit_id } => Some(commit_id.as_str()),
            RepositoryHistoryAnchor::Oldest {} => None,
        };
        if let Some(index) = wanted.and_then(|id| lost.iter().position(|commit| commit.id == id)) {
            return Ok(index.saturating_sub(limit / 2));
        }

        let output = self.read_ids().await?;
        let mut count: usize = 0;
        let mut found = None;
        for id in commit_ids(&output) {
            let id = object_id(id).ok_or_else(|| Error::internal("Git returned an invalid history position."))?;
            if found.is_none() && wanted == Some(id) {
                found = Some(count);
            }
            count += 1;
        }
        let index = if wanted.is_some() { found } else { count.checked_sub(1) };
        if (wanted.is_none() || index.is_none()) && count > MAX_LOCATED_COMMITS {
            return Err(Error::operation_failed(
                "Direct history navigation is limited to 200,000 commits. Filter by a branch to narrow this history.",
            ));
        }
        let index = index.ok_or_else(|| {
            Error::operation_failed(
                "That commit is not present in the current history. Clear the branch filter or refresh the repository.",
            )
        })?;
        let offset = if wanted.is_some() {
            index.saturating_sub(limit / 2)
        } else {
            (index + 1).saturating_sub(limit)
        };
        Ok(lost.len() + offset)
    }

    /// The commits of the filtered history from `offset`, without the lost ones.
    async fn read(&self, offset: usize, limit: usize) -> Result<NormalHistoryPage> {
        // An unborn HEAD has no current-branch ancestry, even when other refs exist.
        let empty_current_branch = self.filter.is_current_branch_search() && self.head_commit.is_none();
        if let RepositoryHistoryFilter::CommitSearch {
            query,
            field: Some(HistorySearchField::Hash),
            ..
        } = self.filter
        {
            let is_abbreviation = (4..=64).contains(&query.len()) && query.bytes().all(|byte| byte.is_ascii_hexdigit());
            if is_abbreviation && !empty_current_branch {
                return self.search_hash(&query.to_ascii_lowercase(), offset, limit).await;
            }
        } else if !empty_current_branch {
            let output = self
                .runner
                .run(
                    &self.arguments(offset, limit, COMMIT_PRETTY),
                    self.options(HISTORY_READ_OUTPUT_LIMIT),
                )
                .await?
                .stdout;
            let records = parse_commits(&output)?;
            return Ok(NormalHistoryPage {
                commits: records.iter().take(limit).map(CommitRecord::to_commit).collect(),
                has_more: records.len() > limit,
            });
        }
        Ok(NormalHistoryPage {
            commits: Vec::new(),
            has_more: false,
        })
    }

    /// Searches only the selected history, including detached HEAD, never arbitrary revision
    /// syntax. Reading IDs first avoids materializing messages for a large repository.
    async fn search_hash(&self, prefix: &str, offset: usize, limit: usize) -> Result<NormalHistoryPage> {
        let output = self.read_ids().await?;
        let mut count = 0;
        let mut valid = true;
        let mut matches = 0;
        let page_end = offset.saturating_add(limit);
        let mut args = git_args![
            "log",
            "--no-walk=unsorted",
            "--no-decorate",
            "--no-color",
            RAW_DATES,
            COMMIT_PRETTY
        ];
        for id in commit_ids(&output) {
            count += 1;
            let Some(id) = object_id(id) else {
                valid = false;
                continue;
            };
            if id.starts_with(prefix) {
                if (offset..page_end).contains(&matches) {
                    args.push(id.to_owned());
                }
                matches += 1;
            }
        }
        if count > MAX_LOCATED_COMMITS {
            return Err(Error::unavailable(
                "Hash search is limited to 200,000 commits. Choose Current Branch to narrow the search.",
            ));
        }
        if !valid {
            return Err(Error::internal("Git returned an invalid commit ID."));
        }
        let commits = if matches > offset {
            args.push("--".to_owned());
            let output = self
                .runner
                .run(&args, read_options(self.cwd, HISTORY_READ_OUTPUT_LIMIT))
                .await?
                .stdout;
            parse_commits(&output)?.iter().map(CommitRecord::to_commit).collect()
        } else {
            Vec::new()
        };
        Ok(NormalHistoryPage {
            commits,
            has_more: page_end < matches,
        })
    }

    /// The IDs of the filtered history, one per line and one more than can be located.
    async fn read_ids(&self) -> Result<Vec<u8>> {
        let args = self.arguments(0, MAX_LOCATED_COMMITS, "--format=%H");
        let result = self.runner.run(&args, self.options(LOCATE_OUTPUT_LIMIT)).await?;
        Ok(result.stdout)
    }

    /// The stashes the history starts from beside the references, and whether they are too many for
    /// the command line. [`Self::options`] then hands them over through standard input.
    fn stash_commits(&self) -> (impl Iterator<Item = &str>, bool) {
        let stashes = match self.filter {
            RepositoryHistoryFilter::All {} => self.stashes,
            _ => &[],
        };
        let commits = stashes.iter().map(|stash| stash.commit_id.as_str());
        (commits, stashes.len() > MAX_NAMED_COMMITS)
    }

    /// The options for a command with [`Self::arguments`].
    fn options(&self, max_output_bytes: usize) -> RunOptions {
        let options = read_options(self.cwd, max_output_bytes);
        match self.stash_commits() {
            (commits, true) => options.stdin(commits.collect::<Vec<_>>().join("\n")),
            _ => options,
        }
    }

    fn arguments(&self, offset: usize, limit: usize, format: &str) -> Vec<String> {
        let mut args = git_args!["log"];
        let reference_target = match self.filter {
            RepositoryHistoryFilter::Reference { target } => Some(target.as_str()),
            _ => None,
        };
        if reference_target.is_none() && !self.filter.is_current_branch_search() {
            args.push("--all".to_owned());
        }
        args.extend(git_args![
            match self.sort_order {
                HistorySortOrder::Date => "--date-order",
                HistorySortOrder::Topological => "--topo-order",
            },
            "--no-decorate",
            "--no-color",
        ]);
        let mut pathspec = None;
        if let RepositoryHistoryFilter::CommitSearch { query, field, .. } = self.filter {
            // Search text is passed as one argument and treated literally. It never becomes shell
            // code or a regular expression supplied by the renderer.
            match field.unwrap_or(HistorySearchField::Message) {
                HistorySearchField::Message => args.extend(git_args![
                    "--fixed-strings",
                    "--regexp-ignore-case",
                    format!("--grep={query}"),
                ]),
                HistorySearchField::Author => args.extend(git_args![
                    "--fixed-strings",
                    "--regexp-ignore-case",
                    format!("--author={query}"),
                ]),
                // -G searches changed lines (including equal-count replacements). Escape POSIX ERE
                // operators so text stays literal; content matching is explicitly case-sensitive.
                HistorySearchField::Content => args.extend(git_args![
                    format!("-G{}", escape_extended_regex(query)),
                    "--no-ext-diff",
                    "--no-textconv",
                    "--diff-merges=first-parent",
                    "--no-patch",
                ]),
                HistorySearchField::Path => {
                    args.push("--full-history".to_owned());
                    pathspec = Some(format!(":(icase)*{}*", escape_pathspec(query)));
                }
                HistorySearchField::Hash => {}
            }
        }
        args.extend(git_args![
            format!("--skip={offset}"),
            format!("--max-count={}", limit + 1),
        ]);
        if format == COMMIT_PRETTY {
            args.push(RAW_DATES.to_owned());
        }
        args.push(format.to_owned());
        args.extend(reference_target.or(self.head_commit).map(str::to_owned));
        match self.stash_commits() {
            (_, true) => args.push("--stdin".to_owned()),
            (commits, false) => args.extend(commits.map(str::to_owned)),
        }
        args.push("--".to_owned());
        args.extend(pathspec);
        args
    }
}

fn read_options(cwd: &Path, max_output_bytes: usize) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(HISTORY_READ_TIMEOUT_MS)
        .max_output_bytes(max_output_bytes)
}

fn escape_extended_regex(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if ".*+?^${}()|[]\\".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Escapes Git's wildcards. Default wildcards span slash separators, so the caller's own `*` on both
/// sides makes this a contains match over current and historical paths.
///
/// Backslash escapes are normalized as path separators by Git for Windows. Bracket classes keep
/// literal wildcard characters intact on both native Windows and POSIX Git.
fn escape_pathspec(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '?' | '*' | '[' | ']' => {
                escaped.push('[');
                escaped.push(character);
                escaped.push(']');
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Reads only commits that are named by a reflog but are unreachable from current refs.
async fn read_lost_commits(runner: &dyn GitRun, cwd: &Path) -> Result<Vec<u8>> {
    let args = git_args![
        "log",
        "--reflog",
        "--all",
        "--not",
        "--all",
        "--topo-order",
        "--no-decorate",
        "--no-color",
        format!("--max-count={}", MAX_LOST_COMMITS + 1),
        RAW_DATES,
        COMMIT_PRETTY,
        "--",
    ];
    let result = runner.run(&args, read_options(cwd, HISTORY_READ_OUTPUT_LIMIT)).await?;
    Ok(result.stdout)
}

fn parse_lost_commits(output: &[u8]) -> Result<Vec<CommitRecord<'_>>> {
    let commits = parse_commits(output)?;
    if commits.len() > MAX_LOST_COMMITS {
        return Err(Error::unavailable(
            "Reflog mode is limited to 20,000 lost commits. Recover or prune older entries before inspecting more.",
        ));
    }
    Ok(commits)
}

/// The non-empty lines of a list of commit IDs.
fn commit_ids(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .trim_ascii()
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
}

fn object_id(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok().filter(|id| is_object_id(id))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Cuts a text to `max_units` UTF-16 code units.
pub(super) fn clip(mut value: String, max_units: usize) -> String {
    // A string never has more UTF-16 code units than UTF-8 bytes, which are known without counting.
    if value.len() > max_units {
        value.truncate(truncate_utf16(&value, max_units).len());
    }
    value
}

/// One commit as Git printed it: its IDs are checked, its dates and free text still undecoded.
struct CommitRecord<'a> {
    id: &'a str,
    parents: &'a str,

    fields: [&'a [u8]; COMMIT_FIELD_COUNT],
}

impl CommitRecord<'_> {
    fn to_commit(&self) -> RepositoryHistoryCommit {
        let [_, _, author_name, author_email, author_date, committer_name, committer_email, committer_date, subject, body] =
            self.fields;
        let person = |name, email, date| RepositoryHistoryPerson {
            name: clip(text(name), MAX_PERSON_TEXT),
            email: clip(text(email), MAX_PERSON_TEXT),
            date: contract_date(std::str::from_utf8(date).unwrap_or_default()),
        };
        RepositoryHistoryCommit {
            id: self.id.to_owned(),
            parents: self.parent_ids().take(MAX_PARENTS).map(str::to_owned).collect(),
            author: person(author_name, author_email, author_date),
            committer: person(committer_name, committer_email, committer_date),
            subject: clip(text(subject), MAX_SUBJECT),
            body: clip(text(body), MAX_BODY),
            decorations: Vec::new(),
        }
    }

    fn parent_ids(&self) -> impl Iterator<Item = &str> {
        self.parents.split(' ').filter(|parent| !parent.is_empty())
    }
}

fn parse_commits(output: &[u8]) -> Result<Vec<CommitRecord<'_>>> {
    nul_records::<COMMIT_FIELD_COUNT>(output, "commit")?
        .into_iter()
        .map(commit_record)
        .collect()
}

fn commit_record(fields: [&[u8]; COMMIT_FIELD_COUNT]) -> Result<CommitRecord<'_>> {
    let id = object_id(fields[0]).ok_or_else(|| Error::internal("Git returned an invalid commit ID."))?;
    let parents = std::str::from_utf8(fields[1])
        .ok()
        .filter(|parents| {
            parents
                .split(' ')
                .all(|parent| parent.is_empty() || is_object_id(parent))
        })
        .ok_or_else(|| Error::internal("Git returned an invalid parent commit ID."))?;
    Ok(CommitRecord { id, parents, fields })
}

/// Splits output in which every field ends with NUL into records of `N` fields. Git separates the
/// records with a line ending, which stands before the first field of the next one.
///
/// Fields are counted, never recognised by their content, so an empty field cannot shift a record.
fn nul_records<'a, const N: usize>(output: &'a [u8], kind: &str) -> Result<Vec<[&'a [u8]; N]>> {
    let incomplete = || Error::internal(format!("Git returned an incomplete {kind} record."));
    let is_line_ending = |byte: &u8| matches!(byte, b'\r' | b'\n');
    let mut records = Vec::new();
    // `None` once the last field, the one no NUL follows, is taken.
    let mut rest = Some(output);
    while let Some(start) = rest {
        let mut fields = [&[][..]; N];
        for (index, field) in fields.iter_mut().enumerate() {
            let Some(remaining) = rest else {
                return Err(incomplete());
            };
            match remaining.iter().position(|byte| *byte == 0) {
                Some(end) => {
                    *field = &remaining[..end];
                    rest = Some(&remaining[end + 1..]);
                }
                // Only line endings may follow the last record.
                None if index == 0 && N > 1 && remaining.iter().all(is_line_ending) => return Ok(records),
                None => {
                    *field = remaining;
                    rest = None;
                }
            }
        }
        fields[0] = fields[0]
            .strip_prefix(b"\r\n")
            .or_else(|| fields[0].strip_prefix(b"\n"))
            .unwrap_or(fields[0]);
        if fields[0].is_empty() && start.iter().all(|byte| *byte == 0 || is_line_ending(byte)) {
            return Err(incomplete());
        }
        records.push(fields);
    }
    Ok(records)
}

/// The references as Git listed them.
struct ReferenceListing {
    outputs: Vec<Vec<u8>>,
    /// False when the repository has more than Git was asked for.
    complete: bool,
}

impl ReferenceListing {
    /// Each reference once.
    fn parse(&self) -> Result<Vec<RawReference<'_>>> {
        let Some((first, others)) = self.outputs.split_first() else {
            return Ok(Vec::new());
        };
        let mut references = parse_references(first)?;
        for output in others {
            let known: HashSet<String> = references
                .iter()
                .map(|reference| reference.full_name.to_string())
                .collect();
            let more = parse_references(output)?;
            references.extend(
                more.into_iter()
                    .filter(|reference| !known.contains(reference.full_name.as_ref())),
            );
        }
        Ok(references)
    }
}

/// Lists the references, all of them unless there are more than 50,000.
///
/// Git lists them by name, so with more a namespace such as the pull requests of a mirror could
/// leave no room for the branches. The branches and tags are then asked for by themselves, and so
/// are the current branch and its upstream, which must not be missing.
async fn list_references(runner: &dyn GitRun, cwd: &Path, head: &RepositoryHead) -> Result<ReferenceListing> {
    let list = async |patterns: &[&str]| {
        let count = format!("--count={}", MAX_LISTED_REFERENCES + 1);
        let mut args = git_args!["for-each-ref", count, REFERENCE_FORMAT];
        args.extend(patterns.iter().map(|pattern| (*pattern).to_owned()));
        let result = runner.run(&args, read_options(cwd, REFERENCE_OUTPUT_LIMIT)).await?;
        Ok::<_, Error>(result.stdout)
    };
    let all = list(&[]).await?;
    if all.iter().filter(|byte| **byte == b'\n').count() <= MAX_LISTED_REFERENCES {
        return Ok(ReferenceListing {
            outputs: vec![all],
            complete: true,
        });
    }
    let mut outputs = vec![list(&["refs/heads", "refs/remotes", "refs/tags"]).await?];
    if let (HeadState::Branch, Some(name)) = (head.state, &head.name) {
        let current = list(&[&format!("refs/heads/{name}")]).await?;
        let upstream = parse_references(&current)?
            .first()
            .and_then(|branch| branch.upstream_full_name.clone());
        if let Some(upstream) = upstream {
            outputs.push(list(&[&upstream]).await?);
        }
        outputs.push(current);
    }
    outputs.push(all);
    Ok(ReferenceListing {
        outputs,
        complete: false,
    })
}

struct RawReference<'a> {
    full_name: Cow<'a, str>,
    target: &'a str,
    is_tag_object: bool,
    is_head: bool,
    upstream_full_name: Option<String>,
    upstream: Option<String>,
}

fn parse_references(output: &[u8]) -> Result<Vec<RawReference<'_>>> {
    let blank_as_none = |field: &[u8]| non_blank(&String::from_utf8_lossy(field)).map(str::to_owned);
    nul_records::<REFERENCE_FIELD_COUNT>(output, "reference")?
        .into_iter()
        .map(
            |[full_name, target, object_type, upstream_full_name, upstream, head_marker]| {
                let target = object_id(target)
                    .filter(|_| !full_name.is_empty() && !object_type.is_empty())
                    .ok_or_else(|| Error::internal("Git returned an invalid reference."))?;
                Ok(RawReference {
                    full_name: String::from_utf8_lossy(full_name),
                    target,
                    is_tag_object: object_type == b"tag",
                    is_head: head_marker.trim_ascii() == b"*",
                    upstream_full_name: blank_as_none(upstream_full_name),
                    upstream: blank_as_none(upstream).map(|name| clip(name, MAX_FULL_REFERENCE_NAME)),
                })
            },
        )
        .collect()
}

/// `complete` tells whether these are all references of the repository.
fn create_references(
    raw_references: &[RawReference<'_>],
    complete: bool,
    peeled_targets: &HashMap<Cow<'_, str>, &str>,
    head: &RepositoryHead,
    stashes: &[RepositoryStashEntry],
) -> Vec<RepositoryHistoryReference> {
    // An upstream that no reference resolves to is gone, which marks the branch as stale. Asking
    // `for-each-ref` for `%(upstream:track)` instead would walk history for every branch.
    let existing: HashSet<&str> = raw_references
        .iter()
        .map(|reference| reference.full_name.as_ref())
        .collect();
    let head_branch = match (head.state, &head.name) {
        (HeadState::Branch, Some(name)) => Some(format!("refs/heads/{name}")),
        _ => None,
    };
    let mut references = Vec::with_capacity(raw_references.len() + stashes.len() + 1);
    references.extend(raw_references.iter().map(|reference| {
        let full_name = reference.full_name.as_ref();
        RepositoryHistoryReference {
            name: clip(display_reference_name(full_name).to_owned(), MAX_REFERENCE_NAME),
            full_name: full_name.to_owned(),
            kind: reference_kind(full_name),
            target: peeled_targets
                .get(full_name)
                .copied()
                .unwrap_or(reference.target)
                .to_owned(),
            is_head: reference.is_head || head_branch.as_deref() == Some(full_name),
            upstream: reference.upstream.clone(),
            upstream_gone: complete
                && reference
                    .upstream_full_name
                    .as_deref()
                    .is_some_and(|upstream| !existing.contains(upstream)),
            ahead: None,
            behind: None,
        }
    }));
    let unconfigured = |name: String, full_name: String, kind, target: &str, is_head| RepositoryHistoryReference {
        name,
        full_name,
        kind,
        target: target.to_owned(),
        is_head,
        upstream: None,
        upstream_gone: false,
        ahead: None,
        behind: None,
    };
    if let (HeadState::Detached, Some(commit)) = (head.state, &head.commit) {
        if !existing.contains("HEAD") {
            references.push(unconfigured(
                "HEAD".to_owned(),
                "HEAD".to_owned(),
                RepositoryHistoryReferenceKind::Head,
                commit,
                true,
            ));
        }
    }
    references.extend(stashes.iter().map(|stash| {
        unconfigured(
            clip(format!("{}: {}", stash.selector, stash.message), MAX_REFERENCE_NAME),
            format!("{STASH_REFERENCE_PREFIX}{}", stash.commit_id),
            RepositoryHistoryReferenceKind::Stash,
            &stash.commit_id,
            false,
        )
    }));
    references.sort_by(|left, right| {
        kind_order(left.kind)
            .cmp(&kind_order(right.kind))
            .then_with(|| compare_names(&left.full_name, &right.full_name))
    });
    references
}

/// Drops references the contract has no room for, keeping the order of the others. Returns whether
/// there were any.
///
/// What the view cannot do without stays first: a detached `HEAD`, the current branch, its upstream
/// and the listed stashes, of which there are at most 1,000. Then come the labels of this page's
/// commits, then what the sidebar lists: local branches, remote branches and tags.
fn limit_references(
    references: &mut Vec<RepositoryHistoryReference>,
    commits: &[RepositoryHistoryCommit],
    raw_references: &[RawReference<'_>],
) -> bool {
    let all = references.len();
    let fits = |name: &str| name.len() <= MAX_FULL_REFERENCE_NAME || contract_len(name) <= MAX_FULL_REFERENCE_NAME;
    references.retain(|reference| fits(&reference.full_name));
    if references.len() <= MAX_REFERENCES {
        return references.len() < all;
    }
    let upstream = references
        .iter()
        .find(|reference| reference.is_head && reference.kind == RepositoryHistoryReferenceKind::Branch)
        .and_then(|branch| raw_references.iter().find(|raw| raw.full_name == branch.full_name))
        .and_then(|raw| raw.upstream_full_name.as_deref());
    let on_page: HashSet<&str> = commits.iter().map(|commit| commit.id.as_str()).collect();
    let rank = |reference: &RepositoryHistoryReference| {
        if reference.is_head
            || upstream == Some(reference.full_name.as_str())
            || reference.full_name.starts_with(STASH_REFERENCE_PREFIX)
        {
            return 0;
        }
        if on_page.contains(reference.target.as_str()) {
            return 1;
        }
        match reference.kind {
            RepositoryHistoryReferenceKind::Branch => 2,
            RepositoryHistoryReferenceKind::Remote => 3,
            RepositoryHistoryReferenceKind::Tag => 4,
            _ => 5,
        }
    };
    let mut ranked: Vec<(u8, usize)> = references.iter().map(rank).zip(0..).collect();
    ranked.sort_unstable();
    let mut keep = vec![false; references.len()];
    for (_, index) in &ranked[..MAX_REFERENCES] {
        keep[*index] = true;
    }
    let mut keep = keep.into_iter();
    references.retain(|_| keep.next().unwrap_or(false));
    true
}

/// The output of `show-ref --dereference`, which lists each annotated tag a second time as
/// `<object> <name>^{}` with the object the chain of tags ends at. `None` when there are too many
/// references for it.
async fn read_dereferenced(runner: &dyn GitRun, cwd: &Path) -> Result<Option<Vec<u8>>> {
    let args = git_args!["show-ref", "--dereference"];
    match runner.run(&args, read_options(cwd, HISTORY_READ_OUTPUT_LIMIT)).await {
        Ok(result) => Ok(Some(result.stdout)),
        Err(error) if error.is_output_limit() => Ok(None),
        // show-ref exits 1 for an empty repository. for-each-ref still gives the authoritative
        // empty list.
        Err(error) if error.git_command().is_some_and(|command| command.exit_code == Some(1)) => Ok(Some(Vec::new())),
        Err(error) => Err(error),
    }
}

/// What [`read_dereferenced`] tells, in the same form, for the listed references alone.
async fn peel_listed(runner: &dyn GitRun, cwd: &Path, references: &[RawReference<'_>]) -> Result<Vec<u8>> {
    let tags: Vec<&RawReference<'_>> = references.iter().filter(|reference| reference.is_tag_object).collect();
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let objects: String = tags.iter().map(|tag| format!("{}^{{}}\n", tag.target)).collect();
    let options = read_options(cwd, REFERENCE_OUTPUT_LIMIT).stdin(objects);
    let args = git_args!["cat-file", "--batch-check=%(objectname)"];
    let output = runner.run(&args, options).await?.stdout;
    // One line for each, in their order. A line about a missing object holds no ID and is left out later.
    let mut dereferenced = Vec::with_capacity(output.len() * 2);
    for (object, tag) in output.split(|byte| *byte == b'\n').zip(tags) {
        dereferenced.extend_from_slice(object);
        dereferenced.extend_from_slice(format!(" {}^{{}}\n", tag.full_name).as_bytes());
    }
    Ok(dereferenced)
}

fn parse_peeled_targets(output: &[u8]) -> HashMap<Cow<'_, str>, &str> {
    output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line).strip_suffix(b"^{}")?;
            let space = line.iter().position(|byte| *byte == b' ')?;
            let target = object_id(&line[..space])?;
            let name = String::from_utf8_lossy(&line[space + 1..]);
            (!name.is_empty()).then_some((name, target))
        })
        .collect()
}

async fn read_tracking(
    runner: &dyn GitRun,
    cwd: &Path,
    head: &RepositoryHead,
    references: &[RepositoryHistoryReference],
    raw_references: &[RawReference<'_>],
) -> Result<RepositoryHistoryTracking> {
    let current = references
        .iter()
        .find(|reference| reference.is_head && reference.kind == RepositoryHistoryReferenceKind::Branch);
    let mut tracking = RepositoryHistoryTracking {
        upstream: current.and_then(|branch| branch.upstream.clone()),
        ahead: None,
        behind: None,
    };
    let (Some(commit), Some(branch), Some(upstream)) = (&head.commit, current, &tracking.upstream) else {
        return Ok(tracking);
    };
    let upstream_revision = raw_references
        .iter()
        .find(|reference| reference.full_name == branch.full_name)
        .and_then(|reference| reference.upstream_full_name.as_deref())
        .unwrap_or(upstream);
    let args = git_args![
        "rev-list",
        "--left-right",
        "--count",
        format!("{commit}...{upstream_revision}")
    ];
    let result = match runner.run(&args, read_options(cwd, 1_024)).await {
        Ok(result) => result,
        Err(error) if error.is_cancelled() => return Err(error),
        // A deleted or inaccessible upstream remains useful as a label, but its counts are unknown.
        Err(_) => return Ok(tracking),
    };
    let output = result.text();
    let mut counts = output.split_whitespace().map(parse_count);
    if let (Some(Some(ahead)), Some(Some(behind))) = (counts.next(), counts.next()) {
        tracking.ahead = Some(ahead);
        tracking.behind = Some(behind);
    }
    Ok(tracking)
}

/// A count the contract can carry.
fn parse_count(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|count| *count <= 1_000_000_000)
}

fn add_decorations(commits: &mut [RepositoryHistoryCommit], references: &[RepositoryHistoryReference]) {
    let mut by_target: HashMap<&str, Vec<&RepositoryHistoryReference>> =
        commits.iter().map(|commit| (commit.id.as_str(), Vec::new())).collect();
    for reference in references {
        if let Some(decorations) = by_target.get_mut(reference.target.as_str()) {
            decorations.push(reference);
        }
    }
    let decorations: Vec<Vec<RepositoryHistoryDecoration>> = commits
        .iter()
        .map(|commit| {
            let mut references = by_target.get(commit.id.as_str()).cloned().unwrap_or_default();
            references.sort_by(|left, right| compare_names(&left.full_name, &right.full_name));
            references
                .into_iter()
                .map(|reference| RepositoryHistoryDecoration {
                    name: reference.name.clone(),
                    full_name: reference.full_name.clone(),
                    kind: reference.kind,
                    target: reference.target.clone(),
                    is_head: reference.is_head,
                })
                .collect()
        })
        .collect();
    for (commit, decorations) in commits.iter_mut().zip(decorations) {
        commit.decorations = decorations;
    }
}

fn reference_kind(full_name: &str) -> RepositoryHistoryReferenceKind {
    if full_name == "HEAD" {
        RepositoryHistoryReferenceKind::Head
    } else if full_name.starts_with("refs/heads/") {
        RepositoryHistoryReferenceKind::Branch
    } else if full_name.starts_with("refs/remotes/") {
        RepositoryHistoryReferenceKind::Remote
    } else if full_name == "refs/stash" || full_name.starts_with("refs/stash/") {
        RepositoryHistoryReferenceKind::Stash
    } else if full_name.starts_with("refs/tags/") {
        RepositoryHistoryReferenceKind::Tag
    } else {
        RepositoryHistoryReferenceKind::Other
    }
}

fn display_reference_name(full_name: &str) -> &str {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| full_name.strip_prefix(prefix))
        .unwrap_or(full_name)
}

fn kind_order(kind: RepositoryHistoryReferenceKind) -> u8 {
    match kind {
        RepositoryHistoryReferenceKind::Head => 0,
        RepositoryHistoryReferenceKind::Branch => 1,
        RepositoryHistoryReferenceKind::Remote => 2,
        RepositoryHistoryReferenceKind::Tag => 3,
        RepositoryHistoryReferenceKind::Stash => 4,
        RepositoryHistoryReferenceKind::Other => 5,
    }
}

/// Orders names as the renderer's `localeCompare` does: punctuation, digits, then letters without
/// regard to case, and lower case first between names that are otherwise equal. Characters outside
/// ASCII follow the ASCII letters in code point order.
fn compare_names(left: &str, right: &str) -> Ordering {
    const PUNCTUATION: &[u8] = b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    const fn weights() -> [u8; 128] {
        let mut weights = [0; 128];
        let mut index = 0;
        while index < PUNCTUATION.len() {
            weights[PUNCTUATION[index] as usize] = index as u8 + 1;
            index += 1;
        }
        let mut digit = 0;
        while digit < 10 {
            weights[b'0' as usize + digit] = 40 + digit as u8;
            digit += 1;
        }
        let mut letter = 0;
        while letter < 26 {
            weights[b'a' as usize + letter] = 60 + letter as u8;
            weights[b'A' as usize + letter] = 60 + letter as u8;
            letter += 1;
        }
        weights
    }
    static WEIGHTS: [u8; 128] = weights();
    let weight = |character: char| match WEIGHTS.get(character as usize) {
        Some(weight) => u32::from(*weight),
        None => character.to_lowercase().next().map_or(0, u32::from) + 128,
    };
    left.chars()
        .map(weight)
        .cmp(right.chars().map(weight))
        .then_with(|| {
            let is_upper = |character: char| character.is_uppercase();
            left.chars().map(is_upper).cmp(right.chars().map(is_upper))
        })
        .then_with(|| left.cmp(right))
}

/// The bounds of the shared contract that depend on the caller. Everything Git supplies is cut to
/// its bounds where it is read.
fn check_page(page: &RepositoryHistoryPage) -> Result<()> {
    let within = |condition: bool, what: &str| if condition { Ok(()) } else { Err(outside_contract(what)) };
    within(is_repository_id(&page.repository_id), "repository id")?;
    within(page.offset as usize <= MAX_HISTORY_OFFSET, "history offset")?;
    within(page.head.commit.as_deref().is_none_or(is_object_id), "head commit")?;
    within(page.commits.len() <= 100, "history page size")
}

#[cfg(test)]
mod tests;
