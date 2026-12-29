//! The files an interactive rebase keeps inside the Git directory.
//!
//! Every interactive rebase gets a directory of its own, named by a fresh UUID, under
//! `git-workbench-interactive-rebase/`. It holds `backup.json`, the record of where the branch
//! pointed before the rebase, and, while the rebase runs, the reviewed plan (`plan.json`) and
//! the commit messages (`message-<n>.txt`) that the plan's `exec` lines read. The backup is
//! paired with a reference under `refs/git-workbench/rebase-backup/` that keeps the original
//! commits reachable. When the rebase ends, the plan and the messages are removed; the backup
//! and its reference stay until the user dismisses them in Recovery.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::rebase_sequence_editor::{EditorCommand, SequencePlan};
use super::stash_application::journal_file::{remove_if_present, write_private_file, LiteralOne};
use crate::error::{Error, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::{is_object_id, is_uuid};
use crate::text::contract_len;

/// The directory inside the Git directory that holds one subdirectory per interactive rebase.
pub const INTERACTIVE_REBASE_ARTIFACT_ROOT: &str = "git-workbench-interactive-rebase";

/// The name of the reviewed plan inside a rebase's directory. The sequence editor command in
/// [`InteractiveRebaseArtifacts::sequence_editor`] reads exactly this file.
pub const REBASE_PLAN_FILE: &str = "plan.json";

const BACKUP_FILE: &str = "backup.json";
const BACKUP_FILE_LIMIT: u64 = 65_536;
const BACKUP_LIMIT: usize = 100;

/// The reference that keeps the commits of a rebased branch reachable until the backup with this
/// `id` is dismissed.
pub fn rebase_backup_ref(id: &str) -> String {
    format!("refs/git-workbench/rebase-backup/{id}")
}

/// `repositoryRebaseBackupSchema`: where a branch pointed before an interactive rebase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRebaseBackup {
    /// A UUID. It names the rebase's directory and its backup reference.
    pub id: String,
    /// The commit the branch pointed at before the rebase.
    pub commit_id: String,
    /// The short name of the rebased branch (1 to 4,096 code points).
    pub branch_name: String,
    /// The visible branch created at the original commit, when the user asked for one.
    #[serde(deserialize_with = "strict::nullable")]
    pub backup_branch: Option<String>,
    /// When the rebase started: a UTC timestamp such as `2026-01-31T12:00:00.000Z`.
    pub created_at: String,
}

impl RepositoryRebaseBackup {
    /// Whether the value satisfies every bound of `repositoryRebaseBackupSchema`.
    pub fn is_valid(&self) -> bool {
        let name = |value: &str| (1..=4_096).contains(&contract_len(value));
        is_uuid(&self.id)
            && is_object_id(&self.commit_id)
            && name(&self.branch_name)
            && self.backup_branch.as_deref().is_none_or(name)
            && is_utc_datetime(&self.created_at)
    }
}

/// `z.string().datetime()`: a calendar date that exists, `T`, a time with seconds and an optional
/// fraction of any length, and `Z`. Offsets, a missing `Z` and lowercase letters are refused.
pub fn is_utc_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        bytes.get(range)?.iter().try_fold(0_u32, |number, byte| {
            byte.is_ascii_digit().then(|| number * 10 + u32::from(byte - b'0'))
        })
    };
    let is = |index: usize, expected: u8| bytes.get(index) == Some(&expected);
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        digits(0..4),
        digits(5..7),
        digits(8..10),
        digits(11..13),
        digits(14..16),
        digits(17..19),
    ) else {
        return false;
    };
    if !(is(4, b'-') && is(7, b'-') && is(10, b'T') && is(13, b':') && is(16, b':')) {
        return false;
    }
    let leap = if year % 100 == 0 {
        (year / 100) % 4 == 0
    } else {
        year % 4 == 0
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    if !(1..=days).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return false;
    }
    match &bytes[19..] {
        [b'Z'] => true,
        [b'.', fraction @ .., b'Z'] => !fraction.is_empty() && fraction.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// The directory name of a rebase: a UUID in lowercase, so that it is the same name on file
/// systems that fold case and on those that do not.
fn is_artifact_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// The backup as it is stored: format marker first, then the fields in their fixed order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackupDocument<'a> {
    version: LiteralOne,
    id: &'a str,
    commit_id: &'a str,
    branch_name: &'a str,
    backup_branch: Option<&'a str>,
    created_at: &'a str,
}

/// What an interactive rebase needs to run under the application's control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractiveRebaseArtifacts {
    /// The rebase's private directory.
    pub directory: PathBuf,
    /// Where the reviewed plan must be written before the rebase starts: `plan.json` in
    /// `directory`. See [`write_rebase_plan`].
    pub plan_file: PathBuf,
    /// The value of `GIT_SEQUENCE_EDITOR` for the rebase.
    pub sequence_editor: String,
    /// The reference to create at the branch's original commit.
    pub backup_ref: String,
    /// The message files, in the order of the messages given, as text ready for a todo line.
    pub message_files: Vec<String>,
    /// The command of an `exec` todo line that appends a message file to the commit just made:
    /// `exec <message_editor> <shell-quoted message file>`.
    pub message_editor: String,
}

fn editor() -> Result<EditorCommand> {
    // A test binary cannot name itself as the editor the way the application does. Inside this
    // crate's tests the command goes through the test harness to the same entry function, so
    // every test of an interactive rebase runs the real editor under a real `git rebase`.
    #[cfg(test)]
    {
        super::rebase_sequence_editor::tests::harness_editor()
    }
    #[cfg(not(test))]
    {
        EditorCommand::application()
    }
}

/// Creates the private directory of a new interactive rebase with its backup record and message
/// files, and returns the editor commands that install the plan. The application itself is the
/// editor: no user editor program or command is evaluated.
///
/// The directory is new for every rebase; an `id` that is already in use is an error. Nothing is
/// created for a backup that [`read_rebase_backups`] would later refuse.
pub async fn create_interactive_rebase_artifacts(
    git_dir: &Path,
    backup: &RepositoryRebaseBackup,
    messages: &[String],
) -> Result<InteractiveRebaseArtifacts> {
    create_interactive_rebase_artifacts_with(git_dir, backup, messages, &editor()?).await
}

/// [`create_interactive_rebase_artifacts`] with an explicit editor command, for a host whose
/// executable is not the one Git should start.
pub async fn create_interactive_rebase_artifacts_with(
    git_dir: &Path,
    backup: &RepositoryRebaseBackup,
    messages: &[String],
    editor: &EditorCommand,
) -> Result<InteractiveRebaseArtifacts> {
    if !backup.is_valid() || !is_artifact_id(&backup.id) {
        return Err(Error::internal("Invalid rebase recovery metadata."));
    }
    let root = git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
    let directory = root.join(&backup.id);
    let plan_file = directory.join(REBASE_PLAN_FILE);
    // The commands are written into Git's todo file as text.
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::internal("The repository path cannot be used for an interactive rebase."))
    };
    let sequence_editor = editor.sequence_editor(&text(&plan_file)?);
    let message_paths: Vec<PathBuf> = (0..messages.len())
        .map(|index| directory.join(format!("message-{index}.txt")))
        .collect();
    let message_files = message_paths
        .iter()
        .map(|path| text(path))
        .collect::<Result<Vec<_>>>()?;

    match private_directory().create(&root).await {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error.into()),
        _ => {}
    }
    if !tokio::fs::symlink_metadata(&root).await?.is_dir() {
        return Err(Error::internal("Invalid rebase recovery directory."));
    }
    private_directory().create(&directory).await?;
    let document = serde_json::to_vec(&BackupDocument {
        version: LiteralOne,
        id: &backup.id,
        commit_id: &backup.commit_id,
        branch_name: &backup.branch_name,
        backup_branch: backup.backup_branch.as_deref(),
        created_at: &backup.created_at,
    })?;
    let unfinished = directory.join(format!("{BACKUP_FILE}.tmp"));
    write_private_file(&unfinished, &document).await?;
    tokio::fs::rename(&unfinished, directory.join(BACKUP_FILE)).await?;
    for (path, message) in message_paths.iter().zip(messages) {
        write_private_file(path, message.as_bytes()).await?;
    }
    Ok(InteractiveRebaseArtifacts {
        directory,
        plan_file,
        sequence_editor,
        backup_ref: rebase_backup_ref(&backup.id),
        message_files,
        message_editor: editor.message_editor(),
    })
}

fn private_directory() -> tokio::fs::DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
}

/// Writes the reviewed plan where the rebase's sequence editor reads it, private to the owner.
pub async fn write_rebase_plan(artifacts: &InteractiveRebaseArtifacts, plan: &SequencePlan) -> Result<()> {
    Ok(write_private_file(&artifacts.plan_file, plan.to_json()?.as_bytes()).await?)
}

/// The rebase backups recorded in `git_dir`, newest first. A Git directory without any is an
/// empty list.
///
/// Only directories named by a lowercase UUID are considered, and one without `backup.json` is
/// skipped: it predates the record and keeps its backup reference. Anything else that is not as
/// the application wrote it is an internal error for the whole list, as are more than 100
/// backups, so that a caller never acts on a partial view.
pub async fn read_rebase_backups(git_dir: &Path) -> Result<Vec<RepositoryRebaseBackup>> {
    let root = git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT);
    let details = match tokio::fs::symlink_metadata(&root).await {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !details.is_dir() {
        return Err(Error::internal("Invalid rebase recovery directory."));
    }
    let mut ids = Vec::new();
    match tokio::fs::read_dir(&root).await {
        Ok(mut entries) => {
            while let Some(entry) = entries.next_entry().await? {
                if let Some(name) = entry.file_name().to_str().filter(|name| is_artifact_id(name)) {
                    ids.push(name.to_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // The order a directory lists its entries in is not defined; the result must not depend on it.
    ids.sort();
    let mut backups = Vec::new();
    for id in ids {
        if !tokio::fs::symlink_metadata(root.join(&id)).await?.is_dir() {
            continue;
        }
        let path = root.join(&id).join(BACKUP_FILE);
        let Ok(details) = tokio::fs::symlink_metadata(&path).await else {
            // Pre-P07 artifacts retain their recovery ref.
            continue;
        };
        if !details.is_file() || details.len() > BACKUP_FILE_LIMIT {
            return Err(Error::internal("Invalid rebase recovery metadata."));
        }
        let text = String::from_utf8_lossy(&tokio::fs::read(&path).await?).into_owned();
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|_| Error::internal("Invalid rebase recovery metadata."))?;
        let serde_json::Value::Object(mut fields) = value else {
            return Err(Error::internal("Unsupported rebase recovery metadata."));
        };
        let version = fields.remove("version");
        if version.as_ref().and_then(serde_json::Value::as_f64) != Some(1.0) {
            return Err(Error::internal("Unsupported rebase recovery metadata."));
        }
        let backup = serde_json::from_value::<RepositoryRebaseBackup>(serde_json::Value::Object(fields))
            .ok()
            .filter(RepositoryRebaseBackup::is_valid)
            .ok_or_else(|| Error::internal("Invalid rebase recovery metadata."))?;
        if backup.id != id {
            return Err(Error::internal("Invalid rebase recovery identity."));
        }
        backups.push(backup);
    }
    if backups.len() > BACKUP_LIMIT {
        return Err(Error::internal(
            "Too many rebase backups. Review Recovery before continuing.",
        ));
    }
    backups.sort_by(|left, right| right.created_at.cmp(&left.created_at));
    Ok(backups)
}

fn is_message_file(name: &str) -> bool {
    name.strip_prefix("message-")
        .and_then(|rest| rest.strip_suffix(".txt"))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Completion/Abort removes executable artifacts, but retains original history until confirmation.
///
/// Removes the plan and the message files of every recorded rebase. The backup records and their
/// references stay.
pub async fn cleanup_interactive_rebase_artifacts(git_dir: &Path) -> Result<()> {
    for backup in read_rebase_backups(git_dir).await? {
        let directory = git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT).join(&backup.id);
        let mut entries = tokio::fs::read_dir(&directory).await?;
        let mut removable = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|name| name == REBASE_PLAN_FILE || is_message_file(name))
            {
                removable.push(entry.path());
            }
        }
        for path in removable {
            remove_if_present(&path).await?;
        }
    }
    Ok(())
}

/// Gives up a rebase backup: deletes its reference, provided it still points at the recorded
/// commit, and then its directory. A reference that is already gone counts as deleted. An `id`
/// without a recorded backup is an internal error, and when Git refuses to delete the reference
/// the directory is kept.
///
/// The reference goes first: a dismissal that stops in between leaves a record that is still
/// listed, and dismissing it again finishes the job. The other order would leave a reference that
/// nothing lists and that keeps the old history alive for good.
pub async fn dismiss_rebase_backup(runner: &dyn GitRun, cwd: &Path, git_dir: &Path, id: &str) -> Result<()> {
    let backup = read_rebase_backups(git_dir)
        .await?
        .into_iter()
        .find(|backup| backup.id == id)
        .ok_or_else(|| Error::internal("That rebase backup no longer exists."))?;
    let options = || RunOptions::new(cwd).timeout_ms(15_000).max_output_bytes(65_536);
    let reference = rebase_backup_ref(id);
    // Lists nothing, successfully, when the reference is absent. Any failure to look is an error.
    let listed = runner
        .run(
            &git_args!["for-each-ref", "--format=%(refname)", reference.as_str()],
            options(),
        )
        .await?
        .text();
    if listed.lines().any(|name| name == reference) {
        runner
            .run(&git_args!["update-ref", "-d", reference, backup.commit_id], options())
            .await?;
    }
    // Only this validated, application-owned directory is removed; optional visible branches remain.
    tokio::fs::remove_dir_all(git_dir.join(INTERACTIVE_REBASE_ARTIFACT_ROOT).join(id)).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
