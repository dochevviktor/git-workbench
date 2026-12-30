//! What a directory is as a repository: its Git directories, its `HEAD`, whether it is dirty, and
//! whether it is still the repository that was opened.

use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Backend;
use crate::dto::{HeadState, RepositoryHead, RepositorySummary, RepositoryWorkingTree};
use crate::error::{Error, ErrorCode, GitError, Result};
use crate::git::{CommandResult, GitRun, RunOptions};
use crate::git_args;
use crate::process::{canonicalize, canonicalize_blocking};
use crate::repositories::remote::{remote_url_problem, RemoteUrlProblem};
use crate::stores::support::{basename, is_absolute_path, trim};

/// How long a read that a window waits for may take.
pub const REPOSITORY_READ_TIMEOUT_MS: u64 = 10_000;
/// How much output such a read may produce.
pub const REPOSITORY_READ_OUTPUT_LIMIT: usize = 128 * 1024;

const STATUS_ARGUMENTS: [&str; 5] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "--no-optional-locks",
];

/// Turns a failure of Git into the failure the user is shown. An expected failure passes
/// unchanged; `fallback` says what could not be done, and the cause follows where it is known.
pub fn map_git_failure(error: Error, fallback: &str) -> Error {
    match error {
        Error::Expected(_) => error,
        Error::Git(ref git) if !matches!(git, GitError::Command(_)) => Error::Expected(error.shown()),
        _ => Error::operation_failed(match error.cause() {
            Some(cause) => format!("{fallback} {cause}"),
            None => fallback.to_owned(),
        }),
    }
}

/// The identity of an open repository: its working tree and its common Git directory.
pub(super) fn repository_id(worktree_path: Option<&str>, common_dir: &str) -> String {
    let identity = format!("{}\0{common_dir}", worktree_path.unwrap_or_default());
    format!("repo-{}", hex::encode(Sha256::digest(identity.as_bytes())))
}

/// How many entries a porcelain v2 status lists.
fn status_entry_count(output: &str) -> usize {
    let mut records = output.split('\0').filter(|record| !record.is_empty());
    let mut count = 0;
    while let Some(record) = records.next() {
        if record.starts_with("# ") {
            continue;
        }
        count += 1;
        // A rename or copy record carries the original path as a second NUL-delimited field.
        if record.starts_with("2 ") {
            records.next();
        }
    }
    count
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
fn file_identity(_path: &Path, details: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((details.dev(), details.ino()))
}

/// The volume serial number and the file index are what Windows offers as device and inode.
#[cfg(windows)]
fn file_identity(path: &Path, _details: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    let information = winapi_util::file::information(&handle)?;
    Ok((information.volume_serial_number(), information.file_index()))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_path: &Path, _details: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    Ok((0, 0))
}

/// Everything that changes when a repository is moved, replaced or re-linked: the canonical path
/// and file identity of its directories and of the working tree's `.git` entry, and the content
/// of that entry when it is a file that points somewhere else.
fn topology_key_blocking(summary: &RepositorySummary) -> Result<String> {
    let mut identities = Vec::new();
    for path in [&summary.path, &summary.git_dir, &summary.common_dir] {
        let path = Path::new(path);
        let details = std::fs::metadata(path)?;
        let (device, inode) = file_identity(path, &details)?;
        identities.push(json!([path_text(&canonicalize_blocking(path)?), device, inode]));
    }
    if let Some(worktree_path) = &summary.worktree_path {
        let marker = Path::new(worktree_path).join(".git");
        let details = std::fs::symlink_metadata(&marker)?;
        if details.is_file() && details.len() > 32_768 {
            return Err(Error::internal("Invalid Git directory marker."));
        }
        let (device, inode) = file_identity(&marker, &details)?;
        identities.push(json!([path_text(&canonicalize_blocking(&marker)?), device, inode]));
        if details.is_file() {
            let content = String::from_utf8_lossy(&std::fs::read(&marker)?).into_owned();
            return Ok(json!([identities, content]).to_string());
        }
    }
    Ok(Value::Array(identities).to_string())
}

impl Backend {
    /// Runs a read a window waits for, through the coordinated runner, with the time and output
    /// limits such reads have.
    pub async fn run_read(&self, args: &[String], directory: impl AsRef<Path>) -> Result<CommandResult> {
        self.reads
            .run(
                args,
                RunOptions::new(directory.as_ref())
                    .timeout_ms(REPOSITORY_READ_TIMEOUT_MS)
                    .max_output_bytes(REPOSITORY_READ_OUTPUT_LIMIT),
            )
            .await
    }

    async fn required_output(&self, directory: &str, args: Vec<String>) -> Result<String> {
        match self.run_read(&args, directory).await {
            Ok(result) => Ok(result.line()),
            Err(error) => {
                if let Some(command) = error.git_command() {
                    if command.stderr.contains("detected dubious ownership") {
                        return Err(Error::operation_failed(
                            "Git refused this repository because of its ownership. Review its ownership and Git safe.directory settings outside the application.",
                        ));
                    }
                    return Err(Error::expected(
                        ErrorCode::NotARepository,
                        "The selected directory is not a Git repository.",
                    ));
                }
                Err(map_git_failure(error, "Git could not inspect the selected directory."))
            }
        }
    }

    async fn optional_output(&self, directory: &str, args: Vec<String>) -> Result<Option<String>> {
        match self.run_read(&args, directory).await {
            Ok(result) => Ok(Some(result.line()).filter(|output| !output.is_empty())),
            Err(error) if error.is_git_command() => Ok(None),
            Err(error) => Err(map_git_failure(error, "Git could not inspect the selected directory.")),
        }
    }

    async fn resolve_git_path(&self, raw_path: &str, directory: &str) -> Result<String> {
        // Joining an absolute path replaces the directory.
        canonicalize(Path::new(directory).join(raw_path))
            .await
            .map(|path| path_text(&path))
            .map_err(|_| Error::operation_failed("Git returned an inaccessible repository path."))
    }

    /// The canonical form of a directory the user chose.
    pub async fn canonical_directory(&self, input_path: &str) -> Result<String> {
        if !is_absolute_path(input_path) || input_path.contains('\0') {
            return Err(Error::invalid_request("Choose an absolute directory path."));
        }
        let inaccessible = || Error::operation_failed("The selected directory could not be accessed.");
        let canonical = match canonicalize(input_path).await {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::expected(
                    ErrorCode::PathNotFound,
                    "The selected directory no longer exists.",
                ));
            }
            Err(_) => return Err(inaccessible()),
        };
        let details = tokio::fs::metadata(&canonical).await.map_err(|_| inaccessible())?;
        if !details.is_dir() {
            return Err(Error::expected(
                ErrorCode::NotADirectory,
                "Choose a directory, not a file.",
            ));
        }
        Ok(path_text(&canonical))
    }

    /// Reads what `directory` is as a repository and registers its directories with the trust
    /// gate. `display_name` names the repository when the user has given it no alias.
    pub(super) async fn discover(&self, directory: &str, display_name: Option<&str>) -> Result<RepositorySummary> {
        // Three independent questions; the answers are taken in the order they were asked, so
        // the first failure is the one a sequential reader would have met.
        let (git_dir, common_dir, bare) = tokio::join!(
            self.required_output(directory, git_args!["rev-parse", "--absolute-git-dir"]),
            self.required_output(directory, git_args!["rev-parse", "--git-common-dir"]),
            self.required_output(directory, git_args!["rev-parse", "--is-bare-repository"]),
        );
        let absolute_git_dir = self.resolve_git_path(&git_dir?, directory).await?;
        let common_dir = self.resolve_git_path(&common_dir?, directory).await?;
        let bare = trim(&bare?) == "true";
        let worktree_path = if bare {
            None
        } else {
            let top_level = self
                .required_output(directory, git_args!["rev-parse", "--show-toplevel"])
                .await?;
            Some(self.resolve_git_path(&top_level, directory).await?)
        };
        let mut registered = vec![directory.to_owned(), absolute_git_dir.clone(), common_dir.clone()];
        registered.extend(worktree_path.clone());
        self.gate.register(common_dir.as_str(), registered);

        let (head, working_tree) = tokio::join!(
            self.discover_head(directory),
            self.inspect_working_tree(worktree_path.as_deref()),
        );
        let head = head?;
        let display_path = worktree_path.clone().unwrap_or_else(|| common_dir.clone());
        let alias = self
            .manager_store
            .configuration()
            .await?
            .repositories
            .into_iter()
            .find(|entry| entry.path == display_path)
            .map(|entry| entry.name)
            .filter(|name| !name.is_empty());
        let id = repository_id(worktree_path.as_deref(), &common_dir);
        let name = alias
            .or_else(|| display_name.filter(|name| !name.is_empty()).map(str::to_owned))
            .or_else(|| Some(basename(&display_path).to_owned()).filter(|name| !name.is_empty()))
            .unwrap_or_else(|| display_path.clone());
        let summary = RepositorySummary {
            trusted: Some(self.trust.is_trusted(&common_dir).await),
            id: id.clone(),
            name,
            path: display_path,
            worktree_path,
            git_dir: absolute_git_dir,
            common_dir,
            bare,
            head,
            working_tree,
            reference_version: None,
        };
        let key = self.topology_key(&summary).await?;
        self.state().topology_keys.insert(id, key);
        Ok(summary)
    }

    /// Where `HEAD` points: a branch with or without a commit, a detached commit, or nothing Git
    /// can name.
    pub async fn discover_head(&self, directory: &str) -> Result<RepositoryHead> {
        let (full_name, commit) = tokio::join!(
            self.optional_output(directory, git_args!["symbolic-ref", "--quiet", "HEAD"]),
            self.optional_output(directory, git_args!["rev-parse", "--verify", "--quiet", "HEAD"]),
        );
        let branch = full_name?.map(|name| match name.strip_prefix("refs/heads/") {
            Some(short) => short.to_owned(),
            None => name,
        });
        Ok(RepositoryHead::from_parts(branch, commit?))
    }

    /// Counts the changed files of a working tree. A status that cannot be read is reported as
    /// unknown: the tab stays visible without a guess that it is clean.
    pub(super) async fn inspect_working_tree(&self, worktree_path: Option<&str>) -> RepositoryWorkingTree {
        let Some(worktree_path) = worktree_path else {
            return RepositoryWorkingTree::unavailable();
        };
        let mut args: Vec<String> = STATUS_ARGUMENTS.iter().map(|argument| (*argument).to_owned()).collect();
        args.extend(git_args![
            "status",
            "--porcelain=v2",
            "--untracked-files=normal",
            "-z",
            "--"
        ]);
        match self.run_read(&args, worktree_path).await {
            Ok(result) => RepositoryWorkingTree::counted(status_entry_count(&result.text())),
            Err(_) => RepositoryWorkingTree::unknown(),
        }
    }

    /// The summary as the tab bar shows it now: trust, `HEAD`, the changed-file count and a
    /// version of the references. One status and one reference listing answer all of it. A
    /// trusted working tree whose state cannot be read is reported as unknown.
    pub(super) async fn refresh_summary(&self, mut summary: RepositorySummary) -> Result<RepositorySummary> {
        let trusted = self.trust.is_trusted(&summary.common_dir).await;
        summary.trusted = Some(trusted);
        if !trusted {
            return Ok(RepositorySummary {
                head: self.discover_head(&summary.path).await?,
                working_tree: RepositoryWorkingTree::unknown(),
                ..summary
            });
        }
        if summary.bare {
            return Ok(RepositorySummary {
                head: self.discover_head(&summary.path).await?,
                ..summary
            });
        }
        Ok(match self.read_state(&summary).await {
            Ok((head, changed_file_count, reference_version)) => RepositorySummary {
                head,
                working_tree: RepositoryWorkingTree::counted(changed_file_count),
                reference_version: Some(reference_version),
                ..summary
            },
            Err(_) => RepositorySummary {
                head: RepositoryHead::unknown(),
                working_tree: RepositoryWorkingTree::unknown(),
                ..summary
            },
        })
    }

    async fn read_state(&self, summary: &RepositorySummary) -> Result<(RepositoryHead, usize, String)> {
        let mut status_args: Vec<String> = STATUS_ARGUMENTS.iter().map(|argument| (*argument).to_owned()).collect();
        status_args.extend(git_args![
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
            "-z",
            "--"
        ]);
        let reference_args = git_args!["for-each-ref", "--format=%(refname)%00%(objectname)%00%(upstream)"];
        let (status, references) = tokio::try_join!(
            self.run_read(&status_args, &summary.path),
            self.reads.run(
                &reference_args,
                RunOptions::new(&summary.path)
                    .max_output_bytes(4 * 1024 * 1024)
                    .timeout_ms(REPOSITORY_READ_TIMEOUT_MS),
            ),
        )?;
        let status = status.text();
        let field = |prefix: &str| {
            status
                .split('\0')
                .find_map(|field| field.strip_prefix(prefix))
                .filter(|value| !value.is_empty())
        };
        let commit = field("# branch.oid ")
            .filter(|oid| {
                (40..=64).contains(&oid.len()) && oid.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .map(str::to_owned);
        let head = match field("# branch.head ") {
            None => self.discover_head(&summary.path).await?,
            Some("(detached)") => RepositoryHead {
                state: HeadState::Detached,
                name: None,
                commit,
            },
            Some(name) => RepositoryHead {
                state: if commit.is_some() {
                    HeadState::Branch
                } else {
                    HeadState::Unborn
                },
                name: Some(name.to_owned()),
                commit,
            },
        };
        let mut version = Sha256::new();
        version.update(serde_json::to_string(&head)?.as_bytes());
        version.update(references.text().as_bytes());
        Ok((head, status_entry_count(&status), hex::encode(version.finalize())))
    }

    /// See [`topology_key_blocking`]. One blocking task answers every file-system question.
    pub(super) async fn topology_key(&self, summary: &RepositorySummary) -> Result<String> {
        let summary = summary.clone();
        tokio::task::spawn_blocking(move || topology_key_blocking(&summary))
            .await
            .map_err(|error| Error::internal(format!("The repository topology could not be read: {error}")))?
    }

    /// Why the application does not contact `remote` at its configured URL, if there is a reason.
    /// With `push` that is every URL Git would push to: `pushurl` and `pushInsteadOf` can name
    /// others than the one it fetches from. A remote Git cannot name has no address it could use.
    pub async fn configured_url_problem(
        &self,
        cwd: impl AsRef<Path>,
        remote: &str,
        push: bool,
    ) -> Result<Option<RemoteUrlProblem>> {
        let args = if push {
            git_args!["remote", "get-url", "--push", "--all", "--", remote]
        } else {
            git_args!["remote", "get-url", "--", remote]
        };
        match self.run_read(&args, cwd).await {
            Ok(result) => Ok(trim(&result.text())
                .split('\n')
                .find_map(|url| remote_url_problem(url.trim_end_matches('\r')))),
            Err(error) if error.is_git_command() => Ok(Some(RemoteUrlProblem::Invalid)),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_status_entries_and_skips_headers_and_rename_origins() {
        assert_eq!(status_entry_count(""), 0);
        assert_eq!(status_entry_count("# branch.oid abc\0# branch.head main\0"), 0);
        let output = "# branch.head main\x001 .M N... 100644 100644 100644 a b file.txt\0? new.txt\0\
                      2 R. N... 100644 100644 100644 a b R100 renamed.txt\0original.txt\0";
        assert_eq!(status_entry_count(output), 3);
    }

    #[test]
    fn an_open_repository_is_identified_by_its_working_tree_and_common_directory() {
        let worktree = repository_id(Some("/work/project"), "/work/project/.git");
        let linked = repository_id(Some("/work/linked"), "/work/project/.git");
        let bare = repository_id(None, "/work/project/.git");
        assert!(crate::ipc::validate::is_repository_id(&worktree));
        assert_ne!(worktree, linked);
        assert_ne!(worktree, bare);
        assert_eq!(worktree, repository_id(Some("/work/project"), "/work/project/.git"));
    }

    #[test]
    fn git_failures_become_the_messages_the_user_is_shown() {
        let message = |error: Error| {
            let mapped = map_git_failure(error, "Fallback.");
            let expected = mapped.as_expected().expect("an expected failure").clone();
            (expected.code, expected.message)
        };
        assert_eq!(
            message(Error::not_open("Kept.")),
            (ErrorCode::RepositoryNotOpen, "Kept.".to_owned())
        );
        assert_eq!(
            message(
                crate::GitError::Executable {
                    executable: "git".into()
                }
                .into()
            ),
            (
                ErrorCode::GitUnavailable,
                "Git is not available on this computer.".to_owned()
            )
        );
        assert_eq!(
            message(crate::GitError::Cancelled.into()),
            (
                ErrorCode::OperationFailed,
                "The Git operation was cancelled.".to_owned()
            )
        );
        assert_eq!(
            message(crate::GitError::Timeout.into()),
            (ErrorCode::OperationFailed, "Git took too long to respond.".to_owned())
        );
        let refused = |stderr: &str| {
            message(Error::from(GitError::Command(Box::new(
                crate::error::GitCommandError {
                    args: Vec::new(),
                    exit_code: Some(128),
                    signal: None,
                    stdout: Vec::new(),
                    stderr: stderr.to_owned(),
                },
            ))))
        };
        assert_eq!(
            refused("fatal: something new"),
            (ErrorCode::OperationFailed, "Fallback.".to_owned())
        );
        assert_eq!(
            refused("error: unable to write file: No space left on device"),
            (
                ErrorCode::OperationFailed,
                "Fallback. The disk is full. Free some space and try again.".to_owned()
            )
        );
        assert_eq!(
            message(crate::GitError::OutputLimit(crate::error::OutputStream::Stdout).into()),
            (
                ErrorCode::OperationFailed,
                "Git returned more output than the application can read.".to_owned()
            )
        );
        assert_eq!(
            message(crate::GitError::Spawn.into()),
            (ErrorCode::GitUnavailable, "Git could not be started.".to_owned())
        );
        assert_eq!(
            message(Error::internal("detail")),
            (ErrorCode::OperationFailed, "Fallback.".to_owned())
        );
    }
}
