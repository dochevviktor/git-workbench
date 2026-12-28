//! Finds repositories under a source directory.
//!
//! The scan reads directory entries and nothing else: it never executes Git, never follows a
//! symbolic link and never descends into the private data of a repository it has found. Depth,
//! entry, repository and warning limits bound both the work and the result, so that a home
//! directory or a network share cannot stall the repository manager. A truncated scan says so
//! instead of presenting a partial list as complete.

use std::cmp::Ordering;
use std::fs::FileType;
use std::path::{Path, MAIN_SEPARATOR};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

/// How a discovered repository keeps its data: `kind` of `repositoryManagerRepositorySchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscoveredRepositoryKind {
    Worktree,
    Bare,
}

/// `code` of `repositoryManagerWarningSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryManagerWarningCode {
    Unreadable,
    ScanLimit,
    DepthLimit,
    SymlinkSkipped,
}

/// `repositoryManagerWarningSchema`: why a repository list may be incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryManagerWarning {
    pub code: RepositoryManagerWarningCode,
    pub path: String,
    pub message: String,
}

/// The scanner's warnings are the repository manager's warnings; the manager forwards them as is.
pub type SourceScanWarning = RepositoryManagerWarning;
pub type SourceScanWarningCode = RepositoryManagerWarningCode;

/// One repository root found by a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceScanRepository {
    /// The directory's own name.
    pub name: String,
    pub path: String,
    /// Relative to the scanned directory, `/`-separated; empty when that directory is itself the
    /// repository.
    pub relative_path: String,
    pub kind: DiscoveredRepositoryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceScanResult {
    pub repositories: Vec<SourceScanRepository>,
    pub warnings: Vec<SourceScanWarning>,
    /// Entries examined in the folders that were descended into.
    pub scanned_entries: usize,
    /// A limit stopped the scan before it had seen everything.
    pub truncated: bool,
    /// False when the scanned directory itself could not be listed.
    pub root_readable: bool,
}

/// The bounds of one scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceScanOptions {
    /// Folders nested deeper than this below the scanned directory are not listed.
    pub max_depth: usize,
    pub max_entries: usize,
    pub max_repositories: usize,
    pub max_warnings: usize,
}

impl Default for SourceScanOptions {
    fn default() -> Self {
        Self {
            max_depth: 12,
            max_entries: 25_000,
            max_repositories: 2_000,
            max_warnings: 100,
        }
    }
}

/// The scan was stopped through its cancellation token. Wrapped with [`Error::other`]; the
/// repository manager recognises it with `error.downcast_ref::<SourceScanCancelled>()` to tell a
/// cancelled scan from a failed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The source scan was cancelled.")]
pub struct SourceScanCancelled;

/// Finds repository roots below `source_path` using filesystem markers.
///
/// Fails only with [`SourceScanCancelled`]; an unreadable folder, the scanned directory included,
/// becomes a warning. The walk runs on the blocking pool and stops soon after `cancel` fires or
/// the returned future is dropped.
pub async fn scan_source_directory(
    source_path: impl AsRef<Path>,
    options: SourceScanOptions,
    cancel: Option<CancellationToken>,
) -> Result<SourceScanResult> {
    let source_path = source_path.as_ref().to_owned();
    let stop = cancel.map(|cancel| cancel.child_token()).unwrap_or_default();
    // A caller that stops waiting must not leave the walk running to its limits.
    let _stop_when_abandoned = stop.clone().drop_guard();
    let walk = tokio::task::spawn_blocking(move || {
        let mut scan = Scan {
            limits: options,
            stop,
            repositories: Vec::new(),
            warnings: Vec::new(),
            scanned_entries: 0,
            truncated: false,
            root_readable: true,
            repository_limit_reported: false,
        };
        scan.visit(&source_path, "", 0)?;
        Ok(SourceScanResult {
            repositories: scan.repositories,
            warnings: scan.warnings,
            scanned_entries: scan.scanned_entries,
            truncated: scan.truncated,
            root_readable: scan.root_readable,
        })
    });
    match walk.await {
        Ok(result) => result,
        Err(_) => Err(Error::internal("The source scan stopped unexpectedly.")),
    }
}

struct Entry {
    /// Decoded lossily, as every path in the result is text.
    name: String,
    /// The entry's own type: a symbolic link is a link, whatever it points at.
    file_type: FileType,
}

struct Scan {
    limits: SourceScanOptions,
    stop: CancellationToken,
    repositories: Vec<SourceScanRepository>,
    warnings: Vec<SourceScanWarning>,
    scanned_entries: usize,
    truncated: bool,
    root_readable: bool,
    repository_limit_reported: bool,
}

impl Scan {
    fn check_cancelled(&self) -> Result<()> {
        if self.stop.is_cancelled() {
            Err(Error::other(SourceScanCancelled))
        } else {
            Ok(())
        }
    }

    fn add_warning(&mut self, code: SourceScanWarningCode, path: &Path, message: &str) {
        if self.warnings.len() < self.limits.max_warnings {
            self.warnings.push(SourceScanWarning {
                code,
                path: path.to_string_lossy().into_owned(),
                message: message.to_owned(),
            });
        }
    }

    fn mark_limit(&mut self, path: &Path, message: &str) {
        self.truncated = true;
        self.add_warning(SourceScanWarningCode::ScanLimit, path, message);
    }

    fn mark_repository_limit(&mut self, path: &Path) {
        if self.repository_limit_reported {
            return;
        }
        self.repository_limit_reported = true;
        self.mark_limit(path, "The source scan reached its repository limit.");
    }

    /// Lists `directory`, keeping no more entries than the scan may still examine. `None` when
    /// the folder cannot be read.
    fn read_entries(&mut self, directory: &Path) -> Result<Option<Vec<Entry>>> {
        let mut entries = Vec::new();
        let Ok(listing) = std::fs::read_dir(directory) else {
            self.check_cancelled()?;
            return Ok(None);
        };
        for entry in listing {
            let described = entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?)));
            let Ok((name, file_type)) = described else {
                self.check_cancelled()?;
                return Ok(None);
            };
            self.check_cancelled()?;
            if entries.len() >= self.limits.max_entries.saturating_sub(self.scanned_entries) {
                self.mark_limit(directory, "The source scan reached its entry limit.");
                break;
            }
            entries.push(Entry {
                name: name.to_string_lossy().into_owned(),
                file_type,
            });
        }
        Ok(Some(entries))
    }

    fn visit(&mut self, directory: &Path, relative_path: &str, depth: usize) -> Result<()> {
        self.check_cancelled()?;
        let Some(mut entries) = self.read_entries(directory)? else {
            if depth == 0 {
                self.root_readable = false;
            }
            self.add_warning(
                SourceScanWarningCode::Unreadable,
                directory,
                "This folder could not be read; the source scan may be incomplete.",
            );
            return Ok(());
        };

        if let Some(kind) = classify_repository(&entries) {
            if self.repositories.len() >= self.limits.max_repositories {
                self.mark_repository_limit(directory);
                return Ok(());
            }
            let path = directory.to_string_lossy().into_owned();
            self.repositories.push(SourceScanRepository {
                name: basename_from_path(&path).to_owned(),
                path,
                relative_path: relative_path.to_owned(),
                kind,
            });
            if self.repositories.len() >= self.limits.max_repositories {
                self.mark_repository_limit(directory);
            }
            return Ok(());
        }

        if depth >= self.limits.max_depth {
            if entries.iter().any(|entry| entry.file_type.is_dir()) {
                self.truncated = true;
                self.add_warning(
                    SourceScanWarningCode::DepthLimit,
                    directory,
                    "Some nested folders were not scanned because the depth limit was reached.",
                );
            }
            return Ok(());
        }

        entries.sort_by(|left, right| compare_names(&left.name, &right.name));
        for entry in &entries {
            self.check_cancelled()?;
            if self.scanned_entries >= self.limits.max_entries {
                self.mark_limit(directory, "The source scan reached its safety limit.");
                return Ok(());
            }
            self.scanned_entries += 1;

            if entry.name == ".git" {
                continue;
            }
            if entry.file_type.is_symlink() {
                self.add_warning(
                    SourceScanWarningCode::SymlinkSkipped,
                    &directory.join(&entry.name),
                    "Symbolic-link entries are skipped to keep the scan inside the selected source folder.",
                );
                continue;
            }
            if !entry.file_type.is_dir() {
                continue;
            }
            let child = if relative_path.is_empty() {
                entry.name.clone()
            } else {
                format!("{relative_path}/{}", entry.name)
            };
            self.visit(&directory.join(&entry.name), &child, depth + 1)?;
            if self.scanned_entries >= self.limits.max_entries && !self.truncated {
                self.mark_limit(directory, "The source scan reached its safety limit.");
            }
            if self.repositories.len() >= self.limits.max_repositories {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// A `.git` entry of any ordinary kind marks a working tree (a file is a linked worktree or a
/// submodule); `HEAD`, `config`, `objects` and `refs` together mark a bare repository.
fn classify_repository(entries: &[Entry]) -> Option<DiscoveredRepositoryKind> {
    let find = |name: &str| entries.iter().find(|entry| entry.name == name);
    if find(".git")
        .is_some_and(|marker| marker.file_type.is_dir() || marker.file_type.is_file() || marker.file_type.is_symlink())
    {
        return Some(DiscoveredRepositoryKind::Worktree);
    }
    let is_file = |name: &str| find(name).is_some_and(|entry| entry.file_type.is_file());
    let is_directory = |name: &str| find(name).is_some_and(|entry| entry.file_type.is_dir());
    if is_file("HEAD") && is_file("config") && is_directory("objects") && is_directory("refs") {
        return Some(DiscoveredRepositoryKind::Bare);
    }
    None
}

/// Orders names without regard to letter case, then by code point so that the order is total.
fn compare_names(left: &str, right: &str) -> Ordering {
    left.chars()
        .flat_map(char::to_lowercase)
        .cmp(right.chars().flat_map(char::to_lowercase))
        .then_with(|| left.cmp(right))
}

/// The last component of a path as it was given, without resolving it. A filesystem root is its
/// own name.
fn basename_from_path(path: &str) -> &str {
    let normalized = if path.ends_with(MAIN_SEPARATOR) && path.len() > MAIN_SEPARATOR.len_utf8() {
        &path[..path.len() - MAIN_SEPARATOR.len_utf8()]
    } else {
        path
    };
    match normalized.rfind(MAIN_SEPARATOR) {
        Some(separator) => {
            let name = &normalized[separator + MAIN_SEPARATOR.len_utf8()..];
            if name.is_empty() {
                normalized
            } else {
                name
            }
        }
        None => normalized,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::{contract, temporary_directory, TempRepo};

    fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn make_worktree(path: &Path) {
        fs::create_dir_all(path.join(".git")).unwrap();
    }

    fn make_bare(path: &Path) {
        fs::create_dir_all(path.join("objects")).unwrap();
        fs::create_dir_all(path.join("refs")).unwrap();
        fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(path.join("config"), "[core]\n\tbare = true\n").unwrap();
    }

    async fn scan(path: &Path, options: SourceScanOptions) -> SourceScanResult {
        scan_source_directory(path, options, None).await.unwrap()
    }

    fn codes(result: &SourceScanResult) -> Vec<SourceScanWarningCode> {
        result.warnings.iter().map(|warning| warning.code).collect()
    }

    // The scanner half of repository-service.test.ts, 'persists source directories and rebuilds a
    // nested repository manager tree'.
    #[tokio::test]
    async fn finds_nested_worktree_and_bare_repositories_without_following_links() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source folder");
        let outside = root.path().join("outside");
        make_worktree(&source.join("team").join("alpha"));
        make_worktree(&source.join("team").join("beta"));
        make_bare(&source.join("infra").join("mirror.git"));
        make_worktree(&outside);
        // A repository's own content is never listed, so a nested marker stays unseen.
        make_worktree(&source.join("team").join("alpha").join("vendored"));
        fs::write(source.join("notes.txt"), "not a folder\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, source.join("linked-outside")).unwrap();

        let result = scan(&source, SourceScanOptions::default()).await;

        assert_eq!(
            result.repositories,
            vec![
                SourceScanRepository {
                    name: "mirror.git".to_owned(),
                    path: text(&source.join("infra").join("mirror.git")),
                    relative_path: "infra/mirror.git".to_owned(),
                    kind: DiscoveredRepositoryKind::Bare,
                },
                SourceScanRepository {
                    name: "alpha".to_owned(),
                    path: text(&source.join("team").join("alpha")),
                    relative_path: "team/alpha".to_owned(),
                    kind: DiscoveredRepositoryKind::Worktree,
                },
                SourceScanRepository {
                    name: "beta".to_owned(),
                    path: text(&source.join("team").join("beta")),
                    relative_path: "team/beta".to_owned(),
                    kind: DiscoveredRepositoryKind::Worktree,
                },
            ]
        );
        assert!(!result.truncated);
        assert!(result.root_readable);
        // source: infra, linked-outside, notes.txt, team; infra: mirror.git; team: alpha, beta.
        #[cfg(unix)]
        {
            assert_eq!(result.scanned_entries, 7);
            assert_eq!(
                result.warnings,
                vec![SourceScanWarning {
                    code: SourceScanWarningCode::SymlinkSkipped,
                    path: text(&source.join("linked-outside")),
                    message: "Symbolic-link entries are skipped to keep the scan inside the selected source folder."
                        .to_owned(),
                }]
            );
        }
        for warning in &result.warnings {
            contract::sample("repositoryManagerWarningSchema", warning);
        }
        assert_eq!(
            serde_json::to_value(DiscoveredRepositoryKind::Worktree).unwrap(),
            "worktree"
        );
        assert_eq!(serde_json::to_value(DiscoveredRepositoryKind::Bare).unwrap(), "bare");
    }

    // The scanner half of repository-service.test.ts, 'reports missing roots and bounds source
    // scans without following links'.
    #[tokio::test]
    async fn reports_the_depth_limit_instead_of_listing_deeper_folders() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        let outside = root.path().join("outside");
        make_worktree(&source.join("one").join("two").join("repository"));
        fs::create_dir(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, source.join("outside-link")).unwrap();

        let result = scan(
            &source,
            SourceScanOptions {
                max_depth: 1,
                max_entries: 100,
                ..SourceScanOptions::default()
            },
        )
        .await;

        assert!(result.truncated);
        assert_eq!(result.repositories, vec![]);
        let depth = result
            .warnings
            .iter()
            .find(|warning| warning.code == SourceScanWarningCode::DepthLimit)
            .expect("a depth-limit warning");
        assert_eq!(depth.path, text(&source.join("one")));
        assert_eq!(
            depth.message,
            "Some nested folders were not scanned because the depth limit was reached."
        );
        for warning in &result.warnings {
            contract::sample("repositoryManagerWarningSchema", warning);
        }

        // A folder at the limit that holds no folders hides nothing.
        fs::remove_dir_all(source.join("one").join("two")).unwrap();
        fs::write(source.join("one").join("file.txt"), "leaf\n").unwrap();
        let shallow = scan(
            &source,
            SourceScanOptions {
                max_depth: 1,
                ..SourceScanOptions::default()
            },
        )
        .await;
        assert!(!shallow.truncated);
        assert!(!codes(&shallow).contains(&SourceScanWarningCode::DepthLimit));
    }

    #[tokio::test]
    async fn reports_an_unreadable_root_and_keeps_the_result_empty() {
        let root = temporary_directory("workbench-source-scan-");
        let missing = root.path().join("missing");

        let result = scan(&missing, SourceScanOptions::default()).await;

        assert!(!result.root_readable);
        assert!(!result.truncated);
        assert_eq!(result.repositories, vec![]);
        assert_eq!(result.scanned_entries, 0);
        assert_eq!(
            result.warnings,
            vec![SourceScanWarning {
                code: SourceScanWarningCode::Unreadable,
                path: text(&missing),
                message: "This folder could not be read; the source scan may be incomplete.".to_owned(),
            }]
        );
        contract::sample("repositoryManagerWarningSchema", &result.warnings[0]);

        // A file where a folder was expected is unreadable too.
        let file = root.path().join("file");
        fs::write(&file, "text\n").unwrap();
        assert!(!scan(&file, SourceScanOptions::default()).await.root_readable);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_an_unreadable_nested_folder_and_continues() {
        use std::os::unix::fs::PermissionsExt;

        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        let locked = source.join("a-locked");
        fs::create_dir_all(&locked).unwrap();
        make_worktree(&source.join("b-repository"));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            // A privileged user reads every folder; the case cannot be staged.
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let result = scan(&source, SourceScanOptions::default()).await;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(result.root_readable);
        assert_eq!(codes(&result), vec![SourceScanWarningCode::Unreadable]);
        assert_eq!(result.warnings[0].path, text(&locked));
        assert_eq!(result.repositories.len(), 1);
        assert_eq!(result.repositories[0].relative_path, "b-repository");
    }

    #[tokio::test]
    async fn stops_at_the_entry_limit_and_says_so() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        for name in ["a", "b", "c", "d"] {
            fs::create_dir_all(source.join(name).join("nested")).unwrap();
        }

        // Three entries fit the listing of the root; the fourth is never kept.
        let listing = scan(
            &source,
            SourceScanOptions {
                max_entries: 3,
                ..SourceScanOptions::default()
            },
        )
        .await;
        assert!(listing.truncated);
        assert_eq!(listing.scanned_entries, 3);
        assert_eq!(listing.warnings[0].code, SourceScanWarningCode::ScanLimit);
        assert_eq!(listing.warnings[0].path, text(&source));
        assert_eq!(listing.warnings[0].message, "The source scan reached its entry limit.");
        assert!(listing
            .warnings
            .iter()
            .all(|warning| warning.code == SourceScanWarningCode::ScanLimit));
        for warning in &listing.warnings {
            contract::sample("repositoryManagerWarningSchema", warning);
        }

        // With room to list the root, the budget runs out while descending.
        let descending = scan(
            &source,
            SourceScanOptions {
                max_entries: 5,
                ..SourceScanOptions::default()
            },
        )
        .await;
        assert!(descending.truncated);
        assert_eq!(descending.scanned_entries, 5);
        assert!(descending
            .warnings
            .iter()
            .any(|warning| warning.message == "The source scan reached its safety limit."));
        for warning in &descending.warnings {
            contract::sample("repositoryManagerWarningSchema", warning);
        }
    }

    #[tokio::test]
    async fn stops_at_the_repository_limit_and_reports_it_once() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        for name in ["a", "b", "c"] {
            make_worktree(&source.join("group").join(name));
        }
        make_worktree(&source.join("later"));

        let result = scan(
            &source,
            SourceScanOptions {
                max_repositories: 2,
                ..SourceScanOptions::default()
            },
        )
        .await;

        assert_eq!(
            result
                .repositories
                .iter()
                .map(|repository| repository.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["group/a", "group/b"]
        );
        assert!(result.truncated);
        assert_eq!(
            result.warnings,
            vec![SourceScanWarning {
                code: SourceScanWarningCode::ScanLimit,
                path: text(&source.join("group").join("b")),
                message: "The source scan reached its repository limit.".to_owned(),
            }]
        );
    }

    #[tokio::test]
    async fn keeps_no_more_warnings_than_its_limit() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        for index in 0..5 {
            fs::create_dir_all(source.join(format!("deep-{index}")).join("nested")).unwrap();
        }

        let result = scan(
            &source,
            SourceScanOptions {
                max_depth: 1,
                max_warnings: 3,
                ..SourceScanOptions::default()
            },
        )
        .await;

        assert_eq!(result.warnings.len(), 3);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn the_scanned_directory_can_itself_be_a_repository() {
        let repository = TempRepo::with_commit().await;
        let bare = TempRepo::init_bare().await;

        let worktree = scan(&repository.path, SourceScanOptions::default()).await;
        assert_eq!(
            worktree.repositories,
            vec![SourceScanRepository {
                name: "repository".to_owned(),
                path: text(&repository.path),
                relative_path: String::new(),
                kind: DiscoveredRepositoryKind::Worktree,
            }]
        );
        assert_eq!(worktree.scanned_entries, 0);

        let with_separator = format!("{}{MAIN_SEPARATOR}", text(&bare.path));
        let found = scan(Path::new(&with_separator), SourceScanOptions::default()).await;
        assert_eq!(found.repositories.len(), 1);
        assert_eq!(found.repositories[0].name, "remote.git");
        assert_eq!(found.repositories[0].kind, DiscoveredRepositoryKind::Bare);
        assert_eq!(found.repositories[0].path, with_separator);
    }

    #[tokio::test]
    async fn visits_folders_in_name_order_ignoring_letter_case() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        for name in ["beta", "Alpha", "alpha2", "Zeta", "_under"] {
            make_worktree(&source.join(name));
        }

        let result = scan(&source, SourceScanOptions::default()).await;

        assert_eq!(
            result
                .repositories
                .iter()
                .map(|repository| repository.name.as_str())
                .collect::<Vec<_>>(),
            vec!["_under", "Alpha", "alpha2", "beta", "Zeta"]
        );
        assert_eq!(compare_names("a", "A"), Ordering::Greater);
        assert_eq!(compare_names("A", "b"), Ordering::Less);
        assert_eq!(compare_names("same", "same"), Ordering::Equal);
    }

    #[tokio::test]
    async fn a_cancelled_scan_fails_instead_of_returning_a_partial_result() {
        let root = temporary_directory("workbench-source-scan-");
        let source = root.path().join("source");
        make_worktree(&source.join("repository"));
        let cancel = CancellationToken::new();
        cancel.cancel();

        let error = scan_source_directory(&source, SourceScanOptions::default(), Some(cancel))
            .await
            .unwrap_err();

        assert!(error.downcast_ref::<SourceScanCancelled>().is_some());
        assert!(!error.is_expected());

        // A token that never fires changes nothing.
        let live = CancellationToken::new();
        let result = scan_source_directory(&source, SourceScanOptions::default(), Some(live.clone()))
            .await
            .unwrap();
        assert_eq!(result.repositories.len(), 1);
        assert!(!live.is_cancelled());
    }

    #[test]
    fn names_a_path_by_its_last_component() {
        let separator = MAIN_SEPARATOR;
        assert_eq!(basename_from_path(&format!("{separator}a{separator}b")), "b");
        assert_eq!(basename_from_path(&format!("{separator}a{separator}b{separator}")), "b");
        assert_eq!(basename_from_path(&separator.to_string()), separator.to_string());
        assert_eq!(basename_from_path("plain"), "plain");
    }
}
