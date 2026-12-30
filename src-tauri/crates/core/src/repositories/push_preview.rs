//! The review that precedes a force push.
//!
//! A review records the exact local objects, the remote-tracking tips they would replace and the
//! push destination. Confirming it yields a push whose leases are those reviewed tips, so nothing
//! that happened after the review (a fetch, a retargeted URL, a moved branch) can widen it.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::network::{check_branch_name, NetworkPushRequest, RepositoryPushTarget};
use crate::clock::{system_clock, Clock};
use crate::git::{GitRun, RunOptions};
use crate::ipc::validate::{
    check, is_ecmascript_whitespace, is_object_id, is_reference_name, is_remote_name, is_repository_id, items_between,
    Validate, Validation,
};
use crate::operations::registry::OwnerId;
use crate::text::contract_len;
use crate::{git_args, Error, Result};

const PREVIEW_DEADLINE: Duration = Duration::from_secs(10);
const PREVIEW_TIMEOUT_MS: u64 = 10_000;
const PREVIEW_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const PREVIEW_LIFETIME: time::Duration = time::Duration::minutes(5);
const PREVIEW_LIMIT: usize = 64;
const TAG_LIMIT: usize = 1_000;
/// The most characters of tags that are named one by one on the command line.
const TAG_ARGUMENTS_LIMIT: usize = 16 * 1024;

const LOCAL_BRANCH_PREFIX: &str = "refs/heads/";

pub(crate) const MISSING_BRANCH: &str = "The selected local branch no longer exists.";
pub(crate) const INVALID_DESTINATION: &str = "Enter a valid destination branch name before pushing.";

/// `repositoryPushPreviewRequestSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryPushPreviewRequest {
    pub id: String,
    pub remote: String,
    pub targets: Vec<RepositoryPushTarget>,
    pub tags: bool,
}

impl Validate for RepositoryPushPreviewRequest {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")?;
        check(is_remote_name(&self.remote), "remote name")?;
        items_between(&self.targets, 1, 50, "push targets")?;
        self.targets.validate()
    }
}

/// One reviewed branch of `repositoryPushPreviewSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPushPreviewTarget {
    pub full_name: String,
    pub remote_branch: String,
    /// The commit that would be pushed.
    pub local_id: String,
    /// The remote-tracking tip the push would replace; `None` when the branch is not known to exist.
    pub remote_id: Option<String>,
    /// Commits reachable from the remote-tracking tip that the push would discard.
    pub replaced_commits: u64,
}

/// `repositoryPushPreviewSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryPushPreview {
    pub token: String,
    pub remote: String,
    pub targets: Vec<RepositoryPushPreviewTarget>,
    pub tag_count: u32,
}

struct SavedPreview {
    owner_id: OwnerId,
    repository_id: String,
    expires: OffsetDateTime,
    request: RepositoryPushPreviewRequest,
    preview: RepositoryPushPreview,
    destination: String,
    tags: String,
}

/// One-use, window-owned reviews. Fetch may move tracking refs but cannot change a reviewed lease.
pub struct PushPreviewStore {
    /// Oldest first.
    entries: Mutex<Vec<SavedPreview>>,
    clock: Clock,
}

impl Default for PushPreviewStore {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl PushPreviewStore {
    pub fn new() -> Self {
        Self::with_clock(system_clock())
    }

    /// A store whose reviews expire by `clock`.
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            clock,
        }
    }

    /// Reviews a push and remembers it for five minutes under a new token. The whole review has ten
    /// seconds; past that its Git command is stopped and the review fails as cancelled.
    pub async fn preview(
        &self,
        runner: &dyn GitRun,
        cwd: &Path,
        owner_id: OwnerId,
        request: &RepositoryPushPreviewRequest,
    ) -> Result<RepositoryPushPreview> {
        let deadline = CancellationToken::new();
        let review = self.review(runner, cwd, owner_id, request, &deadline);
        tokio::pin!(review);
        let timer = tokio::time::sleep(PREVIEW_DEADLINE);
        tokio::pin!(timer);
        let mut expired = false;
        loop {
            tokio::select! {
                result = &mut review => return result,
                // The review keeps running so the runner can stop Git and report the cancellation.
                () = &mut timer, if !expired => {
                    expired = true;
                    deadline.cancel();
                }
            }
        }
    }

    async fn review(
        &self,
        runner: &dyn GitRun,
        cwd: &Path,
        owner_id: OwnerId,
        request: &RepositoryPushPreviewRequest,
        deadline: &CancellationToken,
    ) -> Result<RepositoryPushPreview> {
        let options = || {
            RunOptions::new(cwd)
                .cancel(Some(deadline.clone()))
                .timeout_ms(PREVIEW_TIMEOUT_MS)
                .max_output_bytes(PREVIEW_OUTPUT_LIMIT)
        };
        let mut destinations: Vec<&str> = Vec::new();
        let mut targets = Vec::new();
        for target in &request.targets {
            if !target.full_name.starts_with(LOCAL_BRANCH_PREFIX)
                || destinations.contains(&target.remote_branch.as_str())
            {
                return Err(Error::invalid_request("Choose each destination branch once."));
            }
            destinations.push(&target.remote_branch);
            let branch = &target.full_name[LOCAL_BRANCH_PREFIX.len()..];
            check_branch_name(runner, options(), branch, MISSING_BRANCH).await?;
            check_branch_name(runner, options(), &target.remote_branch, INVALID_DESTINATION).await?;
            let local_id = runner
                .run(
                    &git_args![
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &target.full_name
                    ],
                    options(),
                )
                .await
                .map_err(|error| match error.git_command() {
                    // What `--quiet` answers for a name that is not there.
                    Some(command) if command.exit_code == Some(1) => Error::invalid_request(MISSING_BRANCH),
                    _ => error,
                })?
                .text();
            let local_id = trimmed(&local_id).to_owned();
            let tracking = format!("refs/remotes/{}/{}", request.remote, target.remote_branch);
            let remote_id = match runner
                .run(
                    &git_args!["rev-parse", "--verify", "--end-of-options", tracking],
                    options(),
                )
                .await
            {
                Ok(result) => Some(trimmed(&result.text()).to_owned()),
                Err(error) if error.is_git_command() => None,
                Err(error) => return Err(error),
            };
            let replaced_commits = match remote_id.as_deref().filter(|id| !id.is_empty()) {
                Some(remote_id) => {
                    let counted = runner
                        .run(
                            &git_args!["rev-list", "--count", remote_id, "--not", &local_id, "--"],
                            options(),
                        )
                        .await?;
                    parse_count(trimmed(&counted.text()))?
                }
                None => 0,
            };
            targets.push(RepositoryPushPreviewTarget {
                full_name: target.full_name.clone(),
                remote_branch: target.remote_branch.clone(),
                local_id,
                remote_id,
                replaced_commits,
            });
        }
        let destination = destination_fingerprint(runner, cwd, &request.remote, Some(deadline)).await?;
        let tags = if request.tags {
            read_tags(runner, cwd, Some(deadline)).await?
        } else {
            String::new()
        };
        let preview = conforming(RepositoryPushPreview {
            token: Uuid::new_v4().to_string(),
            remote: request.remote.clone(),
            targets,
            tag_count: u32::try_from(tag_lines(&tags).count()).unwrap_or(u32::MAX),
        })?;
        let now = (self.clock)();
        let mut entries = lock(&self.entries);
        entries.retain(|entry| entry.expires >= now);
        while entries.len() >= PREVIEW_LIMIT {
            entries.remove(0);
        }
        entries.push(SavedPreview {
            owner_id,
            repository_id: request.id.clone(),
            expires: now + PREVIEW_LIFETIME,
            request: request.clone(),
            preview: preview.clone(),
            destination,
            tags,
        });
        Ok(preview)
    }

    /// Spends a review and returns the arguments of the push it allows: the reviewed objects, each
    /// under an explicit lease on the reviewed remote tip.
    ///
    /// A token is refused, and stays usable by its owner, when another window or repository
    /// presents it. Once its owner presents it, it is spent whether or not the push may proceed.
    pub async fn consume(
        &self,
        runner: &dyn GitRun,
        cwd: &Path,
        owner_id: OwnerId,
        repository_id: &str,
        request: &NetworkPushRequest,
    ) -> Result<Vec<String>> {
        let saved = {
            let mut entries = lock(&self.entries);
            let position = request
                .preview_token
                .as_deref()
                .filter(|token| !token.is_empty())
                .and_then(|token| entries.iter().position(|entry| entry.preview.token == token))
                .filter(|index| {
                    let entry = &entries[*index];
                    entry.owner_id == owner_id && entry.repository_id == repository_id
                });
            match position {
                Some(index) => entries.remove(index),
                None => return Err(Error::stale_snapshot("Review the force push before confirming it.")),
            }
        };
        let stale = || Error::stale_snapshot("The push selection or local references changed. Review the push again.");
        if saved.expires < (self.clock)()
            || request.remote != saved.request.remote
            || request.tags != saved.request.tags
            || request.targets != saved.request.targets
        {
            return Err(stale());
        }
        if saved.destination != destination_fingerprint(runner, cwd, &request.remote, None).await? {
            return Err(stale());
        }
        for target in &saved.preview.targets {
            let current = runner
                .run(
                    &git_args!["rev-parse", "--verify", "--end-of-options", &target.full_name],
                    RunOptions::new(cwd),
                )
                .await?;
            if trimmed(&current.text()) != target.local_id {
                return Err(stale());
            }
        }
        if request.tags && saved.tags != read_tags(runner, cwd, None).await? {
            return Err(stale());
        }
        // Explicit expectations remain authoritative even if automatic fetching ran after the review.
        let mut args = git_args!["push", "--progress", "--no-follow-tags"];
        args.extend(saved.preview.targets.iter().map(|target| {
            format!(
                "--force-with-lease={LOCAL_BRANCH_PREFIX}{}:{}",
                target.remote_branch,
                target.remote_id.as_deref().unwrap_or_default()
            )
        }));
        args.extend(["--".to_owned(), request.remote.clone()]);
        args.extend(
            saved
                .preview
                .targets
                .iter()
                .map(|target| format!("{}:{LOCAL_BRANCH_PREFIX}{}", target.local_id, target.remote_branch)),
        );
        if saved.tags.len() > TAG_ARGUMENTS_LIMIT {
            // Windows has no command line for so many. They were compared with the review just now.
            args.push("refs/tags/*:refs/tags/*".to_owned());
        } else {
            args.extend(tag_lines(&saved.tags).map(|line| {
                let mut fields = line.split(' ');
                let object_id = fields.next().unwrap_or_default();
                let full_name = fields.next().unwrap_or_default();
                format!("{object_id}:{full_name}")
            }));
        }
        Ok(args)
    }

    /// Forgets one review.
    pub fn forget(&self, token: &str) {
        lock(&self.entries).retain(|entry| entry.preview.token != token);
    }

    /// Forgets the reviews of one window, of one repository, of both, or all of them.
    pub fn release(&self, owner_id: Option<OwnerId>, repository_id: Option<&str>) {
        lock(&self.entries).retain(|entry| {
            !(owner_id.is_none_or(|owner_id| entry.owner_id == owner_id)
                && repository_id.is_none_or(|repository_id| entry.repository_id == repository_id))
        });
    }
}

/// Without the white space JavaScript's `trim` removes from both ends.
fn trimmed(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

fn tag_lines(tags: &str) -> impl Iterator<Item = &str> {
    tags.split('\n').filter(|line| !line.is_empty())
}

/// Reads `rev-list --count`. The number is what the user decides on, so none is no zero.
fn parse_count(text: &str) -> Result<u64> {
    text.parse().map_err(|_| {
        Error::operation_failed("Git did not say how many commits the push would replace. Review the push again.")
    })
}

/// Refuses a review the renderer's schema would reject, here where the cause is known.
fn conforming(preview: RepositoryPushPreview) -> Result<RepositoryPushPreview> {
    let acceptable = is_remote_name(&preview.remote)
        && (1..=50).contains(&preview.targets.len())
        && preview.targets.iter().all(|target| {
            target.full_name.starts_with(LOCAL_BRANCH_PREFIX)
                && contract_len(&target.full_name) <= 32_768
                && is_reference_name(&target.remote_branch)
                && is_object_id(&target.local_id)
                && target.remote_id.as_deref().is_none_or(is_object_id)
        });
    if acceptable {
        Ok(preview)
    } else {
        Err(Error::internal("A push preview is outside the IPC contract."))
    }
}

async fn destination_fingerprint(
    runner: &dyn GitRun,
    cwd: &Path,
    remote: &str,
    cancel: Option<&CancellationToken>,
) -> Result<String> {
    let urls = runner
        .run(
            &git_args!["remote", "get-url", "--push", "--all", "--", remote],
            RunOptions::new(cwd).cancel(cancel.cloned()),
        )
        .await?
        .text();
    if trimmed(&urls).split('\n').count() != 1 {
        return Err(Error::unavailable(
            "Force push requires one push URL. Choose a remote with a single destination.",
        ));
    }
    Ok(hex::encode(Sha256::digest(urls.as_bytes())))
}

async fn read_tags(runner: &dyn GitRun, cwd: &Path, cancel: Option<&CancellationToken>) -> Result<String> {
    let tags = runner
        .run(
            &git_args!["for-each-ref", "--format=%(objectname) %(refname)", "refs/tags"],
            RunOptions::new(cwd)
                .cancel(cancel.cloned())
                .max_output_bytes(PREVIEW_OUTPUT_LIMIT)
                .timeout_ms(PREVIEW_TIMEOUT_MS),
        )
        .await?
        .text();
    if tag_lines(&tags).count() > TAG_LIMIT {
        return Err(Error::unavailable(
            "Push tags separately when a repository has more than 1,000 tags.",
        ));
    }
    Ok(trimmed(&tags).to_owned())
}

#[cfg(test)]
mod tests;
