//! The repository manager: the repositories found below the user's source directories, the ones
//! listed by hand, and the scans that keep the list current.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use futures::future::try_join_all;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::mutation::inherit_scopes;
use super::state::{AsOwner, ScanJob};
use super::Backend;
use crate::clock::iso_timestamp;
use crate::dto::RepositoryWorkingTree;
use crate::error::{Error, ErrorCode, Result};
use crate::git_args;
use crate::ipc::validate::is_ecmascript_whitespace;
use crate::ipc::OwnerId;
use crate::repositories::person::{contract_date, earliest_contract_date, RAW_DATES};
use crate::repositories::remote::read_remotes;
use crate::stores::manager::{
    RepositoryGroup, RepositoryManagerAction, RepositoryManagerLocation, SourceDirectoryRecord,
};
use crate::stores::support::{basename, path_key, trim};
use crate::watch::source_scanner::{
    scan_source_directory, DiscoveredRepositoryKind, RepositoryManagerWarning, RepositoryManagerWarningCode,
    SourceScanCancelled, SourceScanResult,
};

/// How many repositories one snapshot lists.
const MANAGER_MAX_REPOSITORIES: usize = 5_000;
/// How many folders one snapshot lists.
const MANAGER_MAX_FOLDERS: usize = 20_000;
const MANAGER_MAX_WARNINGS: usize = 100;

/// `sourceDirectoryStatusSchema`: what is at a configured path now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceDirectoryStatus {
    Available,
    Missing,
    NotDirectory,
    Unreadable,
}

/// The status of a repository that is listed by hand. The same values as a source directory's;
/// a listed repository is never reported as unreadable.
pub type ManagedRepositoryStatus = SourceDirectoryStatus;

/// `repositoryManagerSourceDirectorySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryManagerSource {
    pub id: String,
    pub name: String,
    pub path: String,
    pub status: SourceDirectoryStatus,
    pub repository_count: usize,
    pub last_scanned_at: Option<String>,
    /// A limit kept the scan from listing everything below this directory.
    pub truncated: bool,
}

/// `repositoryManagerFolderSchema`: a directory between a source directory and a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryManagerFolder {
    pub id: String,
    pub source_directory_id: String,
    pub name: String,
    pub relative_path: String,
    pub parent_id: Option<String>,
}

/// `repositoryManagerRepositorySchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryManagerRepository {
    pub id: String,
    /// `None` for a repository that is listed by hand.
    pub source_directory_id: Option<String>,
    pub folder_id: Option<String>,
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub kind: DiscoveredRepositoryKind,
    /// The asking window's session of this repository, when it has it open.
    pub session_id: Option<String>,
    /// The logical folder the user put it in. Absent for a repository the user never touched;
    /// `Some(None)` for one that is listed at the top level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ManagedRepositoryStatus>,
}

/// `repositoryManagerSnapshotSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryManagerSnapshot {
    pub source_directories: Vec<RepositoryManagerSource>,
    pub folders: Vec<RepositoryManagerFolder>,
    pub repositories: Vec<RepositoryManagerRepository>,
    pub warnings: Vec<RepositoryManagerWarning>,
    pub groups: Vec<RepositoryGroup>,
    pub default_source_id: Option<String>,
}

/// `state` of `repositoryManagerScanSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanState {
    Idle,
    Scanning,
    Complete,
    Cancelled,
    Failed,
}

fn shared_snapshot<S: Serializer>(
    snapshot: &Option<Arc<RepositoryManagerSnapshot>>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    snapshot.as_deref().serialize(serializer)
}

/// `repositoryManagerScanSchema`: one window's scan of the repository manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepositoryManagerScan {
    /// Counts the scans this window started.
    pub generation: u64,
    pub state: ScanState,
    /// The last complete list. A scan that is running, was cancelled or failed keeps showing it.
    #[serde(serialize_with = "shared_snapshot")]
    pub snapshot: Option<Arc<RepositoryManagerSnapshot>>,
    pub error: Option<String>,
}

impl RepositoryManagerScan {
    fn idle() -> Self {
        Self {
            generation: 0,
            state: ScanState::Idle,
            snapshot: None,
            error: None,
        }
    }

    pub(super) fn is_scanning(&self) -> bool {
        self.state == ScanState::Scanning
    }
}

/// One line of the overview's branch and tag lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewReference {
    pub name: String,
    pub subject: String,
    pub author: String,
    pub date: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverviewRemote {
    pub name: String,
    pub url: String,
}

/// `repositoryManagerOverviewSchema`: what the manager shows about a repository before it is
/// opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryManagerOverview {
    pub name: String,
    pub path: String,
    pub working_tree: RepositoryWorkingTree,
    pub commit_count: Option<u64>,
    pub first_commit_at: Option<String>,
    pub last_commit_at: Option<String>,
    pub branches: Vec<OverviewReference>,
    pub tags: Vec<OverviewReference>,
    pub remotes: Vec<OverviewRemote>,
}

fn digest(prefix: &str, identity: &str) -> String {
    format!("{prefix}-{}", hex::encode(Sha256::digest(identity.as_bytes())))
}

pub(super) fn source_directory_id(path: &str) -> String {
    digest("source", &path_key(path))
}

fn manager_folder_id(source_directory_id: &str, relative_path: &str) -> String {
    digest("folder", &format!("{source_directory_id}\0{relative_path}"))
}

fn manager_repository_id(path: &str) -> String {
    digest("manager-repo", &path_key(path))
}

fn source_not_found() -> Error {
    Error::expected(
        ErrorCode::SourceDirectoryNotFound,
        "That source directory is no longer configured.",
    )
}

fn cancelled(cancel: Option<&CancellationToken>) -> Result<()> {
    match cancel {
        Some(cancel) if cancel.is_cancelled() => Err(Error::other(SourceScanCancelled)),
        _ => Ok(()),
    }
}

/// One source directory's scan with what was found at its path.
struct SourceScan {
    status: SourceDirectoryStatus,
    result: SourceScanResult,
}

/// The snapshot while it is being put together.
#[derive(Default)]
struct Build {
    source_directories: Vec<RepositoryManagerSource>,
    folders: Vec<RepositoryManagerFolder>,
    repositories: Vec<RepositoryManagerRepository>,
    warnings: Vec<RepositoryManagerWarning>,
    /// Path key → position in `repositories`.
    positions: HashMap<String, usize>,
    /// Source directory and relative folder path → folder identifier.
    folder_ids: HashMap<String, String>,
    /// Path key → the asking window's session.
    open_by_path: HashMap<String, String>,
}

impl Build {
    fn warn(&mut self, warning: RepositoryManagerWarning) {
        if self.warnings.len() < MANAGER_MAX_WARNINGS {
            self.warnings.push(warning);
        }
    }

    /// The folder a repository at `relative_repository_path` lies in, creating it and its
    /// ancestors. `Err(())` when the folder limit is reached.
    fn ensure_folders(
        &mut self,
        source_directory_id: &str,
        relative_repository_path: &str,
    ) -> std::result::Result<Option<String>, ()> {
        let mut parts: Vec<&str> = if relative_repository_path.is_empty() {
            Vec::new()
        } else {
            relative_repository_path.split('/').collect()
        };
        parts.pop();
        let mut parent_id: Option<String> = None;
        let mut relative_folder_path = String::new();
        for part in parts {
            if !relative_folder_path.is_empty() {
                relative_folder_path.push('/');
            }
            relative_folder_path.push_str(part);
            let key = format!("{source_directory_id}\0{relative_folder_path}");
            if let Some(existing) = self.folder_ids.get(&key) {
                parent_id = Some(existing.clone());
                continue;
            }
            if self.folders.len() >= MANAGER_MAX_FOLDERS {
                return Err(());
            }
            let id = manager_folder_id(source_directory_id, &relative_folder_path);
            self.folder_ids.insert(key, id.clone());
            self.folders.push(RepositoryManagerFolder {
                id: id.clone(),
                source_directory_id: source_directory_id.to_owned(),
                name: part.to_owned(),
                relative_path: relative_folder_path.clone(),
                parent_id,
            });
            parent_id = Some(id);
        }
        Ok(parent_id)
    }

    fn add_source(&mut self, source_directory: &SourceDirectoryRecord, scan: SourceScan, scanned_at: String) {
        let name = basename(&source_directory.path);
        self.source_directories.push(RepositoryManagerSource {
            id: source_directory.id.clone(),
            name: if name.is_empty() {
                source_directory.path.clone()
            } else {
                name.to_owned()
            },
            path: source_directory.path.clone(),
            status: scan.status,
            repository_count: 0,
            last_scanned_at: Some(scanned_at),
            truncated: scan.result.truncated,
        });
        let source = self.source_directories.len() - 1;
        for warning in scan.result.warnings {
            self.warn(warning);
        }
        for repository in scan.result.repositories {
            let key = path_key(&repository.path).into_owned();
            if self.positions.contains_key(&key) {
                continue;
            }
            if self.repositories.len() >= MANAGER_MAX_REPOSITORIES {
                self.source_directories[source].truncated = true;
                self.warn(RepositoryManagerWarning {
                    code: RepositoryManagerWarningCode::ScanLimit,
                    path: source_directory.path.clone(),
                    message: "The repository manager reached its total repository limit.".to_owned(),
                });
                break;
            }
            let Ok(folder_id) = self.ensure_folders(&source_directory.id, &repository.relative_path) else {
                self.source_directories[source].truncated = true;
                self.warn(RepositoryManagerWarning {
                    code: RepositoryManagerWarningCode::ScanLimit,
                    path: repository.path.clone(),
                    message: "The repository manager reached its folder limit.".to_owned(),
                });
                break;
            };
            self.positions.insert(key.clone(), self.repositories.len());
            self.repositories.push(RepositoryManagerRepository {
                id: manager_repository_id(&repository.path),
                source_directory_id: Some(source_directory.id.clone()),
                folder_id,
                name: repository.name,
                session_id: self.open_by_path.get(&key).cloned(),
                path: repository.path,
                relative_path: repository.relative_path,
                kind: repository.kind,
                group_id: None,
                status: None,
            });
            self.source_directories[source].repository_count += 1;
        }
    }
}

/// What is at the path of a repository that is listed by hand: how it keeps its data, and
/// whether it is still there.
fn listed_repository_state(path: &str) -> (DiscoveredRepositoryKind, ManagedRepositoryStatus) {
    let kind = if std::fs::symlink_metadata(Path::new(path).join(".git")).is_ok() {
        DiscoveredRepositoryKind::Worktree
    } else {
        DiscoveredRepositoryKind::Bare
    };
    let status = match std::fs::metadata(path) {
        Ok(details) if details.is_dir() => ManagedRepositoryStatus::Available,
        Ok(_) => ManagedRepositoryStatus::NotDirectory,
        Err(_) => ManagedRepositoryStatus::Missing,
    };
    (kind, status)
}

impl Backend {
    async fn scan_source(
        &self,
        source_directory: &SourceDirectoryRecord,
        cancel: Option<CancellationToken>,
    ) -> Result<SourceScan> {
        let status = match tokio::fs::metadata(&source_directory.path).await {
            Ok(details) if details.is_dir() => SourceDirectoryStatus::Available,
            Ok(_) => SourceDirectoryStatus::NotDirectory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SourceDirectoryStatus::Missing,
            Err(_) => SourceDirectoryStatus::Unreadable,
        };
        if status != SourceDirectoryStatus::Available {
            return Ok(SourceScan {
                status,
                result: SourceScanResult {
                    repositories: Vec::new(),
                    warnings: Vec::new(),
                    scanned_entries: 0,
                    truncated: false,
                    root_readable: false,
                },
            });
        }
        let result = scan_source_directory(&source_directory.path, self.source_scan_options, cancel).await?;
        Ok(SourceScan {
            status: if result.root_readable {
                SourceDirectoryStatus::Available
            } else {
                SourceDirectoryStatus::Unreadable
            },
            result,
        })
    }

    /// Scans the source directories and lists every repository of the manager. The identifiers
    /// of the listed repositories are issued to the window: only they are accepted from it later.
    pub async fn list_manager(&self, owner: impl AsOwner) -> Result<RepositoryManagerSnapshot> {
        self.list_manager_until(owner.owner_id(), None).await
    }

    async fn list_manager_until(
        &self,
        owner_id: OwnerId,
        cancel: Option<CancellationToken>,
    ) -> Result<RepositoryManagerSnapshot> {
        let window_closed = || Error::not_open("The repository window was closed.");
        self.ensure_sessions(owner_id).await?;
        cancelled(cancel.as_ref())?;
        let owner_generation = {
            let mut state = self.state();
            if !state.sessions.contains_key(&owner_id) {
                return Err(window_closed());
            }
            if !state.manager_owners.contains(&owner_id) {
                state.manager_owners.push(owner_id);
            }
            state.owner_generation(owner_id)
        };
        let source_directories = self.manager_store.list().await?;
        cancelled(cancel.as_ref())?;
        let mut build = Build::default();
        {
            let mut state = self.state();
            if state.owner_generation(owner_id) != owner_generation {
                return Err(window_closed());
            }
            if let Some(sessions) = state.sessions.get(&owner_id) {
                build.open_by_path = sessions
                    .values()
                    .iter()
                    .map(|repository| (path_key(&repository.path).into_owned(), repository.id.clone()))
                    .collect();
            }
            for source_directory in &source_directories {
                self.watch_source_directory(&mut state, &source_directory.id, &source_directory.path);
            }
        }
        // The directories are independent of each other; the list keeps their configured order.
        let scans = try_join_all(
            source_directories
                .iter()
                .map(|source_directory| self.scan_source(source_directory, cancel.clone())),
        )
        .await?;
        for (source_directory, scan) in source_directories.iter().zip(scans) {
            build.add_source(source_directory, scan, iso_timestamp((self.clock)()));
        }

        let configuration = self.manager_store.configuration().await?;
        cancelled(cancel.as_ref())?;
        // The repositories that are listed by hand and were not found by a scan are examined in
        // one go, off the runtime's threads.
        let mut seen: HashSet<String> = build.positions.keys().cloned().collect();
        let unlisted: Vec<String> = configuration
            .repositories
            .iter()
            .filter(|saved| seen.insert(path_key(&saved.path).into_owned()))
            .map(|saved| saved.path.clone())
            .collect();
        let examined: HashMap<String, (DiscoveredRepositoryKind, ManagedRepositoryStatus)> =
            tokio::task::spawn_blocking(move || {
                unlisted
                    .into_iter()
                    .map(|path| {
                        let state = listed_repository_state(&path);
                        (path, state)
                    })
                    .collect()
            })
            .await
            .map_err(|error| Error::internal(format!("The listed repositories could not be examined: {error}")))?;
        for saved in &configuration.repositories {
            let key = path_key(&saved.path).into_owned();
            if let Some(position) = build.positions.get(&key) {
                let existing = &mut build.repositories[*position];
                if !saved.name.is_empty() {
                    existing.name.clone_from(&saved.name);
                }
                existing.group_id = Some(saved.group_id.clone());
                continue;
            }
            if build.repositories.len() >= MANAGER_MAX_REPOSITORIES {
                break;
            }
            let (kind, status) = examined
                .get(&saved.path)
                .copied()
                .unwrap_or((DiscoveredRepositoryKind::Bare, ManagedRepositoryStatus::Missing));
            build.positions.insert(key.clone(), build.repositories.len());
            build.repositories.push(RepositoryManagerRepository {
                id: manager_repository_id(&saved.path),
                source_directory_id: None,
                folder_id: None,
                name: if saved.name.is_empty() {
                    basename(&saved.path).to_owned()
                } else {
                    saved.name.clone()
                },
                path: saved.path.clone(),
                relative_path: String::new(),
                kind,
                session_id: build.open_by_path.get(&key).cloned(),
                group_id: Some(saved.group_id.clone()),
                status: Some(status),
            });
        }
        cancelled(cancel.as_ref())?;
        {
            let mut state = self.state();
            if state.owner_generation(owner_id) != owner_generation {
                return Err(window_closed());
            }
            let issued: HashMap<String, String> = build
                .repositories
                .iter()
                .map(|repository| (repository.id.clone(), repository.path.clone()))
                .collect();
            state.manager_repository_paths.insert(owner_id, Arc::new(issued));
        }
        Ok(RepositoryManagerSnapshot {
            source_directories: build.source_directories,
            folders: build.folders,
            repositories: build.repositories,
            warnings: build.warnings,
            groups: configuration.groups,
            default_source_id: configuration.default_source_id,
        })
    }

    /// Starts scanning for the window and returns at once. A scan that is already running is
    /// returned as it is. While a scan runs, the window keeps the list of the previous one.
    pub fn start_manager_scan(&self, owner: impl AsOwner) -> RepositoryManagerScan {
        let owner_id = owner.owner_id();
        let (scan, cancel, token) = {
            let mut state = self.state();
            let previous = state.manager_scans.get(&owner_id).map(|job| job.state.clone());
            if let Some(previous) = previous.as_ref().filter(|previous| previous.is_scanning()) {
                return previous.clone();
            }
            let scan = RepositoryManagerScan {
                generation: previous.as_ref().map_or(0, |previous| previous.generation) + 1,
                state: ScanState::Scanning,
                snapshot: previous.and_then(|previous| previous.snapshot),
                error: None,
            };
            let (token, cancel) = (state.token(), CancellationToken::new());
            state.manager_scans.insert(
                owner_id,
                ScanJob {
                    token,
                    state: scan.clone(),
                    cancel: cancel.clone(),
                },
            );
            (scan, cancel, token)
        };
        let Some(backend) = self.this.upgrade() else {
            return scan;
        };
        self.runtime.spawn(inherit_scopes(async move {
            let outcome = backend.list_manager_until(owner_id, Some(cancel.clone())).await;
            let rescan = {
                let mut state = backend.state();
                if cancel.is_cancelled() {
                    return;
                }
                let Some(job) = state.manager_scans.get_mut(&owner_id).filter(|job| job.token == token) else {
                    return;
                };
                match outcome {
                    Ok(snapshot) => {
                        job.state.state = ScanState::Complete;
                        job.state.snapshot = Some(Arc::new(snapshot));
                        state.manager_rescan_pending.remove(&owner_id)
                    }
                    Err(error) => {
                        job.state.state = ScanState::Failed;
                        job.state.error = Some(match error.as_expected() {
                            Some(expected) => expected.message.clone(),
                            None => "Source directories could not be scanned.".to_owned(),
                        });
                        false
                    }
                }
            };
            // The source directories changed while they were being scanned.
            if rescan {
                backend.start_manager_scan(owner_id);
            }
        }));
        scan
    }

    pub fn manager_scan(&self, owner: impl AsOwner) -> RepositoryManagerScan {
        self.state()
            .manager_scans
            .get(&owner.owner_id())
            .map_or_else(RepositoryManagerScan::idle, |job| job.state.clone())
    }

    /// Stops the window's scan. The list of the previous scan stays.
    pub fn cancel_manager_scan(&self, owner: impl AsOwner) {
        let owner_id = owner.owner_id();
        let mut state = self.state();
        state.manager_rescan_pending.remove(&owner_id);
        if let Some(job) = state
            .manager_scans
            .get_mut(&owner_id)
            .filter(|job| job.state.is_scanning())
        {
            job.cancel.cancel();
            job.state.state = ScanState::Cancelled;
        }
    }

    async fn manager_location_path(&self, owner_id: OwnerId, location: &RepositoryManagerLocation) -> Result<String> {
        let path = match location {
            RepositoryManagerLocation::Recent { id } => self
                .recent_store
                .list()
                .await?
                .into_iter()
                .find(|entry| entry.id == *id)
                .map(|entry| entry.path),
            RepositoryManagerLocation::ManagerRepository { id } => self
                .state()
                .manager_repository_paths
                .get(&owner_id)
                .and_then(|paths| paths.get(id).cloned()),
        };
        path.filter(|path| !path.is_empty())
            .ok_or_else(|| Error::expected(ErrorCode::PathNotFound, "That repository is no longer listed."))
    }

    /// Applies one edit to the manager: a source directory, a logical folder, or the name and
    /// folder of a repository.
    pub async fn edit_manager(&self, owner: impl AsOwner, action: RepositoryManagerAction) -> Result<()> {
        let owner_id = owner.owner_id();
        if let RepositoryManagerAction::AddSource { path } = &action {
            let path = self.canonical_directory(path).await?;
            self.manager_store
                .add(SourceDirectoryRecord {
                    id: source_directory_id(&path),
                    path,
                })
                .await?;
            self.invalidate_manager();
            return Ok(());
        }
        let renamed = match &action {
            RepositoryManagerAction::EditRepository { location, name, .. } => {
                Some((self.manager_location_path(owner_id, location).await?, name.clone()))
            }
            _ => None,
        };
        self.manager_store
            .edit(action, renamed.as_ref().map(|(path, _)| path.as_str()))
            .await?;
        if let Some((path, name)) = renamed {
            let name = if name.is_empty() {
                basename(&path).to_owned()
            } else {
                name
            };
            // An open tab of the repository shows the new name at once.
            let mut shown: Vec<(OwnerId, String)> = {
                let mut state = self.state();
                state
                    .sessions
                    .iter_mut()
                    .flat_map(|(owner_id, sessions)| {
                        sessions
                            .values_mut()
                            .iter_mut()
                            .map(move |summary| (*owner_id, summary))
                    })
                    .filter(|(_, summary)| summary.path == path)
                    .map(|(owner_id, summary)| {
                        summary.name.clone_from(&name);
                        (owner_id, summary.id.clone())
                    })
                    .collect()
            };
            shown.sort();
            for (owner_id, id) in shown {
                self.publish_repository_invalidation(owner_id, &id);
            }
        }
        self.invalidate_manager();
        Ok(())
    }

    /// What the manager shows about a repository before it is opened.
    pub async fn manager_overview(
        &self,
        owner: impl AsOwner,
        location: &RepositoryManagerLocation,
    ) -> Result<RepositoryManagerOverview> {
        let path = self.manager_location_path(owner.owner_id(), location).await?;
        let directory = self.canonical_directory(&path).await?;
        let summary = self.discover(&directory, None).await?;
        let cwd = summary.path.as_str();
        let references = |prefix: &'static str| async move {
            let result = self
                .run_read(
                    &git_args![
                        "for-each-ref",
                        "--count=20",
                        // Sorted and printed as seconds and offset: Git ends the whole command
                        // when it has to format a local time before 1970 itself.
                        "--sort=-committerdate:raw",
                        "--format=%(refname:short)%00%(subject)%00%(authorname)%00%(committerdate:raw)",
                        prefix
                    ],
                    cwd,
                )
                .await?;
            let text = result.text();
            Ok::<_, Error>(
                text.trim_end_matches(is_ecmascript_whitespace)
                    .split('\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| {
                        let mut fields = line.split('\0').map(str::to_owned);
                        OverviewReference {
                            name: fields.next().unwrap_or_default(),
                            subject: fields.next().unwrap_or_default(),
                            author: fields.next().unwrap_or_default(),
                            // An annotated tag has no committer date, and stays without one.
                            date: fields
                                .next()
                                .filter(|raw| !raw.is_empty())
                                .map(|raw| contract_date(&raw))
                                .unwrap_or_default(),
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let read = |args: Vec<String>| async move { self.run_read(&args, cwd).await };
        let (count, first, last, branches, tags, remotes) = tokio::try_join!(
            read(git_args!["rev-list", "--all", "--count"]),
            read(git_args!["log", "--all", "--max-parents=0", RAW_DATES, "--format=%ad"]),
            read(git_args!["log", "--all", "-1", RAW_DATES, "--format=%ad"]),
            references("refs/heads"),
            references("refs/tags"),
            read_remotes(self.reads.as_ref(), Path::new(cwd)),
        )?;
        let (count, first, last) = (count.text(), first.text(), last.text());
        let count = trim(&count);
        Ok(RepositoryManagerOverview {
            name: summary.name.clone(),
            path: summary.path.clone(),
            working_tree: summary.working_tree.clone(),
            commit_count: if count.is_empty() { Some(0) } else { count.parse().ok() },
            // One line for each commit, also for one whose date Git cannot read.
            first_commit_at: earliest_contract_date(first.lines()),
            last_commit_at: last.lines().next().map(contract_date),
            branches,
            tags,
            remotes: remotes
                .into_iter()
                .take(100)
                .map(|remote| OverviewRemote {
                    name: remote.name,
                    url: remote.fetch_url,
                })
                .collect(),
        })
    }

    pub async fn add_source_directory(
        &self,
        owner: impl AsOwner,
        input_path: &str,
    ) -> Result<RepositoryManagerSnapshot> {
        let directory = self.canonical_directory(input_path).await?;
        self.manager_store
            .add(SourceDirectoryRecord {
                id: source_directory_id(&directory),
                path: directory,
            })
            .await?;
        self.invalidate_manager();
        self.list_manager(owner).await
    }

    pub async fn remove_source_directory(&self, id: &str) -> Result<()> {
        let removed = self.manager_store.remove(id).await?;
        let watcher = self.state().source_watches.remove(id);
        if let Some(watcher) = watcher {
            self.dispose_watcher(watcher);
        }
        self.invalidate_manager();
        if !removed {
            return Err(source_not_found());
        }
        Ok(())
    }

    pub async fn rescan_source_directory(&self, owner: impl AsOwner, id: &str) -> Result<RepositoryManagerSnapshot> {
        let source_directories = self.manager_store.list().await?;
        if !source_directories
            .iter()
            .any(|source_directory| source_directory.id == id)
        {
            return Err(source_not_found());
        }
        self.list_manager(owner).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_created_once_per_source_directory_and_path() {
        let mut build = Build::default();
        let source = format!("source-{}", "a".repeat(64));
        assert_eq!(build.ensure_folders(&source, ""), Ok(None));
        assert_eq!(build.ensure_folders(&source, "project"), Ok(None));
        let nested = build
            .ensure_folders(&source, "group/team/project")
            .expect("within the limit");
        assert_eq!(build.folders.len(), 2);
        assert_eq!(build.folders[0].relative_path, "group");
        assert_eq!(build.folders[0].parent_id, None);
        assert_eq!(build.folders[1].relative_path, "group/team");
        assert_eq!(build.folders[1].parent_id.as_ref(), Some(&build.folders[0].id));
        assert_eq!(nested.as_ref(), Some(&build.folders[1].id));
        assert_eq!(build.ensure_folders(&source, "group/team/other"), Ok(nested));
        assert_eq!(build.folders.len(), 2);
        assert!(crate::ipc::validate::is_manager_folder_id(&build.folders[1].id));
    }

    #[test]
    fn manager_identifiers_match_the_contract_formats() {
        assert!(crate::ipc::validate::is_source_directory_id(&source_directory_id(
            "/work"
        )));
        assert!(crate::ipc::validate::is_manager_repository_id(&manager_repository_id(
            "/work/project"
        )));
        assert_ne!(manager_repository_id("/work/a"), manager_repository_id("/work/b"));
    }
}
