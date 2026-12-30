//! Reads the references, remotes and worktree checkouts, and derives the compare-and-swap token.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    ReferenceContextInput, ReferencePurpose, RepositoryBranch, RepositoryReferenceContext, RepositoryTag,
    FULL_NAME_LIMIT, REFERENCE_READ_TIMEOUT_MS, REMOTE_NAME_LIMIT, TAG_MESSAGE_LIMIT,
};
use crate::dto::{HeadState, RepositoryHead};
use crate::git::{GitRun, RunOptions};
use crate::ipc::validate::{is_ecmascript_whitespace, is_object_id, is_repository_id};
use crate::repositories::pending_operation::detect_pending_operation;
use crate::repositories::working_tree::{read_working_changes, ReadWorkingChangesInput};
use crate::text::{contract_len, strip_final_newline, truncate_utf16};
use crate::{git_args, Error, Result};

/// The budget of each read. Branches, tags and remote-tracking branches have one each, so a
/// repository with much of one kind does not use up what another needs.
const REFERENCE_READ_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

const BRANCH_LIMIT: usize = 10_000;
const TAG_LIMIT: usize = 10_000;
const REMOTE_LIMIT: usize = 1_000;
const REMOTE_BRANCH_LIMIT: usize = 5_000;

pub(super) fn read_options(cwd: &Path) -> RunOptions {
    RunOptions::new(cwd)
        .timeout_ms(REFERENCE_READ_TIMEOUT_MS)
        .max_output_bytes(REFERENCE_READ_OUTPUT_LIMIT)
}

pub(super) fn trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

struct RawBranch {
    full_name: String,
    target: String,
    upstream_short: Option<String>,
    upstream_full_name: Option<String>,
    upstream_remote: Option<String>,
    upstream_branch: Option<String>,
    track: Option<String>,
    is_head: bool,
}

/// A list that keeps its first `limit` items and remembers whether there were more.
struct Bounded<T> {
    items: Vec<T>,
    limit: usize,
    truncated: bool,
}

impl<T> Bounded<T> {
    fn new(limit: usize) -> Self {
        Self {
            items: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, item: impl FnOnce() -> T) {
        if self.items.len() < self.limit {
            self.items.push(item());
        } else {
            self.truncated = true;
        }
    }
}

/// Reads the branches, tags, remotes, worktree checkouts, and working-tree state that the branch and
/// tag workflows need, plus a compare-and-swap token over the parts a mutation depends on.
pub async fn read_reference_context(
    runner: &dyn GitRun,
    input: &ReferenceContextInput,
    purpose: ReferencePurpose,
) -> Result<RepositoryReferenceContext> {
    let cwd = input.cwd.as_path();
    let display = purpose == ReferencePurpose::Display;
    let (raw_branches, tags, remote_branches, remotes, worktrees, merged, pending_operation, changes) = tokio::try_join!(
        read_branches(runner, cwd, display),
        read_tags(runner, cwd, display),
        read_remote_branches(runner, cwd),
        read_remotes(runner, cwd),
        read_worktree_branches(runner, cwd),
        async {
            if display {
                read_merged_branches(runner, cwd, &input.head).await
            } else {
                Ok(HashSet::new())
            }
        },
        detect_pending_operation(&input.git_dir),
        read_working_changes(
            runner,
            ReadWorkingChangesInput::new(input.repository_id.as_str(), cwd).untracked(true)
        ),
    )?;

    let head_full_name = (input.head.state == HeadState::Branch)
        .then(|| format!("refs/heads/{}", input.head.name.as_deref().unwrap_or_default()));
    let worktree_path = input.worktree_path.to_string_lossy();
    let truncated = raw_branches.truncated || tags.truncated || remote_branches.truncated || remotes.truncated;
    let branches: Vec<RepositoryBranch> = raw_branches
        .items
        .into_iter()
        .map(|branch| {
            let is_head = branch.is_head || head_full_name.as_deref() == Some(branch.full_name.as_str());
            let (ahead, behind) = parse_tracking(branch.track.as_deref(), branch.upstream_short.is_some());
            RepositoryBranch {
                name: branch.full_name["refs/heads/".len()..].to_owned(),
                is_head,
                upstream_gone: branch.track.as_deref() == Some("gone"),
                ahead,
                behind,
                // This worktree's own branch is never another worktree's, even where the two recorded
                // paths differ, such as a worktree reached through a symbolic link.
                worktree_path: if is_head {
                    None
                } else {
                    worktrees
                        .get(&branch.full_name)
                        .filter(|assigned| !assigned.is_empty() && **assigned != *worktree_path)
                        .cloned()
                },
                merged: merged.contains(&branch.full_name),
                full_name: branch.full_name,
                target: branch.target,
                upstream: branch.upstream_short,
                upstream_full_name: branch.upstream_full_name,
                upstream_remote: branch.upstream_remote,
                upstream_branch: branch.upstream_branch,
            }
        })
        .collect();
    let tags = tags.items;
    let snapshot = reference_snapshot(&input.head, &branches, &tags)?;
    conforming(RepositoryReferenceContext {
        repository_id: input.repository_id.clone(),
        head: input.head.clone(),
        branches,
        tags,
        remotes: remotes.items,
        remote_branches: remote_branches.items,
        dirty: changes.counts.staged > 0 || changes.counts.unstaged > 0,
        untracked_count: changes.counts.untracked,
        conflicted_count: changes.counts.conflicted,
        pending_operation,
        truncated,
        snapshot,
    })
}

/// Refuses a listing the renderer's schema would reject, here where the cause is known.
fn conforming(context: RepositoryReferenceContext) -> Result<RepositoryReferenceContext> {
    let named = |name: &str, full_name: &str| {
        (1..=4_096).contains(&contract_len(name)) && (1..=FULL_NAME_LIMIT).contains(&contract_len(full_name))
    };
    let within =
        |value: &Option<String>, limit: usize| value.as_deref().is_none_or(|value| contract_len(value) <= limit);
    let counted = |value: Option<u64>| value.is_none_or(|value| value <= 1_000_000_000);
    let acceptable = is_repository_id(&context.repository_id)
        && conforming_head(&context.head)
        && context.branches.iter().all(|branch| {
            named(&branch.name, &branch.full_name)
                && within(&branch.upstream, FULL_NAME_LIMIT)
                && within(&branch.upstream_full_name, FULL_NAME_LIMIT)
                && within(&branch.upstream_remote, REMOTE_NAME_LIMIT)
                && within(&branch.upstream_branch, FULL_NAME_LIMIT)
                && within(&branch.worktree_path, 32_768)
                && counted(branch.ahead)
                && counted(branch.behind)
        })
        && context
            .tags
            .iter()
            .all(|tag| named(&tag.name, &tag.full_name) && within(&tag.tagger, 16_384) && within(&tag.tagged_at, 128))
        && context
            .remotes
            .iter()
            .all(|remote| contract_len(remote) <= REMOTE_NAME_LIMIT)
        && context
            .remote_branches
            .iter()
            .all(|name| (1..=FULL_NAME_LIMIT).contains(&contract_len(name)))
        && context.untracked_count <= 100_000
        && context.conflicted_count <= 100_000;
    if acceptable {
        Ok(context)
    } else {
        Err(Error::internal("A reference context is outside the IPC contract."))
    }
}

pub(super) fn conforming_head(head: &RepositoryHead) -> bool {
    head.commit.as_deref().is_none_or(is_object_id)
}

/// Lists one namespace with the fields its records consist of. Each kind of reference has its own
/// read because the fields differ in cost: the type, target and text of a tag make Git open every
/// listed object, which a branch or a remote-tracking branch does not need. The reads run side by
/// side under the same deadline.
async fn list_namespace(runner: &dyn GitRun, cwd: &Path, namespace: &str, fields: &[&str]) -> Result<Vec<u8>> {
    let args = git_args!["for-each-ref", format!("--format={}", fields.join("%00")), namespace];
    Ok(runner.run(&args, read_options(cwd)).await?.stdout)
}

fn invalid_record() -> Error {
    Error::internal("Git returned an invalid reference record.")
}

/// `%(upstream:track)` makes Git count ahead and behind for every branch in the same pass, which is
/// what the sidebar shows beside each name; validating a checkout needs identities, not every
/// branch's ancestry counts.
async fn read_branches(runner: &dyn GitRun, cwd: &Path, display: bool) -> Result<Bounded<RawBranch>> {
    let fields = [
        "%(refname)",
        "%(objectname)",
        "%(upstream)",
        "%(upstream:short)",
        if display { "%(upstream:track,nobracket)" } else { "" },
        "%(HEAD)",
        "%(upstream:remotename)",
        "%(upstream:remoteref)",
    ];
    let output = list_namespace(runner, cwd, "refs/heads", &fields).await?;
    let mut branches = Bounded::new(BRANCH_LIMIT);
    for record in output.split(|byte| *byte == b'\n') {
        let record = String::from_utf8_lossy(record);
        if trim(&record).is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.split('\0').collect();
        let field = |index: usize| fields.get(index).copied().unwrap_or_default();
        let (full_name, target) = (field(0), field(1));
        if !full_name.starts_with("refs/heads/") || !is_object_id(target) {
            return Err(invalid_record());
        }
        let is_head = trim(field(5)) == "*";
        if is_head && branches.items.len() == BRANCH_LIMIT {
            // Most actions are about the branch that is checked out, so it is never left out.
            branches.items.pop();
            branches.truncated = true;
        }
        branches.push(|| RawBranch {
            full_name: full_name.to_owned(),
            target: target.to_owned(),
            upstream_short: non_empty(trim(field(3))),
            upstream_full_name: non_empty(field(2)),
            upstream_remote: non_empty(field(6)),
            upstream_branch: field(7).strip_prefix("refs/heads/").map(str::to_owned),
            track: non_empty(trim(field(4))),
            is_head,
        });
    }
    Ok(branches)
}

/// What the hosting service's page for a new pull request needs to know of a local branch.
pub struct PullRequestBranch {
    pub name: String,
    pub upstream_remote: Option<String>,
    pub upstream_branch: Option<String>,
}

/// Reads the one branch `full_name`, wherever it is among the branches: a listing stops at its
/// limit. `None` when there is no such branch.
pub async fn read_pull_request_branch(
    runner: &dyn GitRun,
    cwd: &Path,
    full_name: &str,
) -> Result<Option<PullRequestBranch>> {
    let fields = ["%(refname)", "%(upstream:remotename)", "%(upstream:remoteref)"];
    let output = list_namespace(runner, cwd, full_name, &fields).await?;
    let output = String::from_utf8_lossy(&output);
    // The pattern of a name also matches what is below it, or what its characters stand for.
    Ok(output
        .split('\n')
        .map(|record| record.split('\0').collect::<Vec<_>>())
        .find(|fields| fields[0] == full_name)
        .and_then(|fields| {
            let field = |index: usize| fields.get(index).copied().unwrap_or_default();
            Some(PullRequestBranch {
                name: field(0).strip_prefix("refs/heads/")?.to_owned(),
                upstream_remote: non_empty(field(1)),
                upstream_branch: field(2).strip_prefix("refs/heads/").map(str::to_owned),
            })
        }))
}

/// A checkout still needs to know what each tag points at, but none of its text.
async fn read_tags(runner: &dyn GitRun, cwd: &Path, display: bool) -> Result<Bounded<RepositoryTag>> {
    let shown = |field: &'static str| if display { field } else { "" };
    let fields = [
        "%(refname)",
        "%(objectname)",
        "%(objecttype)",
        "%(*objectname)",
        shown("%(taggername) %(taggeremail)"),
        shown("%(taggerdate:iso-strict)"),
        shown("%(if:equals=tag)%(objecttype)%(then)%(contents)%(end)"),
        "",
    ];
    let output = list_namespace(runner, cwd, "refs/tags", &fields).await?;
    let mut tags = Bounded::new(TAG_LIMIT);
    for record in tag_records(&output) {
        let record = String::from_utf8_lossy(record);
        if trim(&record).is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.split('\0').collect();
        let field = |index: usize| fields.get(index).copied().unwrap_or_default();
        let (full_name, object_id) = (field(0), field(1));
        let Some(name) = full_name.strip_prefix("refs/tags/").filter(|_| is_object_id(object_id)) else {
            return Err(invalid_record());
        };
        let annotated = field(2) == "tag";
        tags.push(|| RepositoryTag {
            name: name.to_owned(),
            full_name: full_name.to_owned(),
            target: if is_object_id(field(3)) { field(3) } else { object_id }.to_owned(),
            annotated,
            object_id: object_id.to_owned(),
            tagger: annotated.then(|| non_empty(trim(field(4)))).flatten(),
            tagged_at: annotated.then(|| non_empty(field(5))).flatten(),
            message: if annotated {
                truncate_utf16(field(6), TAG_MESSAGE_LIMIT).to_owned()
            } else {
                String::new()
            },
        });
    }
    Ok(tags)
}

/// Remote-tracking branches are used by name only.
async fn read_remote_branches(runner: &dyn GitRun, cwd: &Path) -> Result<Bounded<String>> {
    let output = list_namespace(runner, cwd, "refs/remotes", &["%(refname)", "%(symref)"]).await?;
    let mut names = Bounded::new(REMOTE_BRANCH_LIMIT);
    for record in output.split(|byte| *byte == b'\n') {
        let record = String::from_utf8_lossy(record);
        if trim(&record).is_empty() {
            continue;
        }
        let fields = record.split_once('\0');
        let Some((name, symbolic_target)) =
            fields.and_then(|(full_name, target)| Some((full_name.strip_prefix("refs/remotes/")?, target)))
        else {
            return Err(invalid_record());
        };
        // `origin/HEAD` is a symbolic pointer, not a branch a user picks as an upstream.
        if symbolic_target.is_empty() {
            names.push(|| name.to_owned());
        }
    }
    Ok(names)
}

/// Splits the tag listing into its records, which end with NUL and a line feed. A tag message may
/// contain line feeds, but nothing Git prints contains a NUL.
fn tag_records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(output);
    std::iter::from_fn(move || {
        let current = rest?;
        let mut from = 0;
        while let Some(offset) = current[from..].iter().position(|byte| *byte == 0) {
            let end = from + offset;
            if current.get(end + 1) == Some(&b'\n') {
                rest = Some(&current[end + 2..]);
                return Some(&current[..end]);
            }
            from = end + 1;
        }
        rest = None;
        Some(current)
    })
}

async fn read_remotes(runner: &dyn GitRun, cwd: &Path) -> Result<Bounded<String>> {
    let result = runner.run(&git_args!["remote"], read_options(cwd)).await?;
    let mut remotes = Bounded::new(REMOTE_LIMIT);
    for name in result.text().split('\n').map(trim).filter(|name| !name.is_empty()) {
        remotes.push(|| name.to_owned());
    }
    Ok(remotes)
}

/// Git prints worktree paths with forward slashes on Windows, where the rest of the application
/// uses native ones.
fn native_path(path: &str) -> String {
    if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path.to_owned()
    }
}

/// Maps each branch that a linked worktree has checked out to that worktree's path.
async fn read_worktree_branches(runner: &dyn GitRun, cwd: &Path) -> Result<HashMap<String, String>> {
    let mut assignments = HashMap::new();
    let result = match runner
        .run(&git_args!["worktree", "list", "--porcelain", "-z"], read_options(cwd))
        .await
    {
        Ok(result) => result,
        // An old Git or an unreadable worktree list leaves the checkouts unknown rather than empty.
        Err(error) if error.is_git_command() => return Ok(assignments),
        Err(error) => return Err(error),
    };
    let mut worktree_path: Option<String> = None;
    for line in result.text().split('\0') {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktree_path = non_empty(&native_path(path));
        } else if let (Some(branch), Some(path)) = (line.strip_prefix("branch "), &worktree_path) {
            assignments.insert(branch.to_owned(), path.clone());
        } else if trim(line).is_empty() {
            worktree_path = None;
        }
    }
    Ok(assignments)
}

/// Reads `%(upstream:track,nobracket)` as `(ahead, behind)`. Git writes `ahead 1, behind 2`, `gone`,
/// or nothing at all. A branch with an upstream and no divergence is exactly level, so it counts as
/// zero and zero.
pub fn parse_tracking(track: Option<&str>, has_upstream: bool) -> (Option<u64>, Option<u64>) {
    static AHEAD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u:\b)ahead ([0-9]+)(?-u:\b)").expect("a valid built-in pattern"));
    static BEHIND: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u:\b)behind ([0-9]+)(?-u:\b)").expect("a valid built-in pattern"));
    if !has_upstream || track == Some("gone") {
        return (None, None);
    }
    let count = |pattern: &Regex| {
        track
            .and_then(|track| pattern.captures(track))
            // More digits than fit cannot be a commit count; the contract check refuses the value.
            .map_or(0, |captures| captures[1].parse().unwrap_or(u64::MAX))
    };
    (Some(count(&AHEAD)), Some(count(&BEHIND)))
}

async fn read_merged_branches(runner: &dyn GitRun, cwd: &Path, head: &RepositoryHead) -> Result<HashSet<String>> {
    let Some(commit) = head.commit.as_deref().filter(|commit| !commit.is_empty()) else {
        return Ok(HashSet::new());
    };
    let result = runner
        .run(
            &git_args![
                "for-each-ref",
                "--format=%(refname)",
                format!("--merged={commit}"),
                "refs/heads"
            ],
            read_options(cwd),
        )
        .await;
    match result {
        Ok(result) => Ok(result
            .text()
            .split('\n')
            .map(trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()),
        // Without this answer every deletion asks for a confirmation, which is the safe direction.
        Err(error) if error.is_git_command() => Ok(HashSet::new()),
        Err(error) => Err(error),
    }
}

/// HEAD as it is now, after a command that may have moved it.
pub(in crate::repositories) async fn read_head(runner: &dyn GitRun, cwd: &Path) -> Result<RepositoryHead> {
    let (branch, commit) = tokio::try_join!(
        optional_output(runner, cwd, git_args!["symbolic-ref", "--quiet", "HEAD"]),
        optional_output(runner, cwd, git_args!["rev-parse", "--verify", "--quiet", "HEAD"]),
    )?;
    let branch = branch.and_then(|name| non_empty(name.strip_prefix("refs/heads/").unwrap_or(&name)));
    Ok(RepositoryHead::from_parts(
        branch,
        commit.filter(|commit| is_object_id(commit)),
    ))
}

async fn optional_output(runner: &dyn GitRun, cwd: &Path, args: Vec<String>) -> Result<Option<String>> {
    let options = RunOptions::new(cwd)
        .timeout_ms(REFERENCE_READ_TIMEOUT_MS)
        .max_output_bytes(4_096);
    match runner.run(&args, options).await {
        Ok(result) => Ok(non_empty(strip_final_newline(&result.text()))),
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Hashes what a branch or tag action depends on: HEAD, the local branches with their upstreams and
/// worktree checkouts, and the tags. Remote-tracking refs are deliberately left out, so a background
/// fetch does not invalidate a dialog the user is still filling in.
fn reference_snapshot(head: &RepositoryHead, branches: &[RepositoryBranch], tags: &[RepositoryTag]) -> Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Branch<'a> {
        full_name: &'a str,
        target: &'a str,
        upstream: Option<&'a str>,
        remote: Option<&'a str>,
        remote_branch: Option<&'a str>,
        worktree_path: Option<&'a str>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Tag<'a> {
        full_name: &'a str,
        target: &'a str,
        object_id: &'a str,
    }
    #[derive(Serialize)]
    struct State<'a> {
        head: &'a RepositoryHead,
        branches: Vec<Branch<'a>>,
        tags: Vec<Tag<'a>>,
    }

    let mut branches: Vec<Branch> = branches
        .iter()
        .map(|branch| Branch {
            full_name: &branch.full_name,
            target: &branch.target,
            upstream: branch.upstream_full_name.as_deref().or(branch.upstream.as_deref()),
            remote: branch.upstream_remote.as_deref(),
            remote_branch: branch.upstream_branch.as_deref(),
            worktree_path: branch.worktree_path.as_deref(),
        })
        .collect();
    branches.sort_by_key(|branch| branch.full_name);
    let mut tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag {
            full_name: &tag.full_name,
            target: &tag.target,
            object_id: &tag.object_id,
        })
        .collect();
    tags.sort_by_key(|tag| tag.full_name);
    let state = serde_json::to_vec(&State { head, branches, tags })?;
    Ok(hex::encode(Sha256::digest(state)))
}
