//! The program Git runs to install a reviewed interactive-rebase plan.
//!
//! An interactive rebase asks an editor to rewrite its todo list. The application never opens an
//! editor for that: it reviews the plan with the user first, writes it to a private file inside
//! the Git directory and names itself as `GIT_SEQUENCE_EDITOR`. Git then starts the application
//! binary a second time, with a hidden first argument, and that second process only copies the
//! reviewed plan over Git's todo file and exits. No window, no runtime, no user program.
//!
//! The process is started in one of two forms. `<plan.json> <todo>` is the sequence editor
//! itself. `--append-message <message>` is used from an `exec` line of the plan: it appends a
//! reviewed message to the commit that was just created, which a squash into an amended commit
//! needs.
//!
//! Everything here is blocking and uses only the standard library for I/O, because it runs
//! before anything else in `main` and must not depend on the application having started. The
//! editor reads no environment variables of its own. It finds `git` through `PATH`, which Git
//! extends with its own program directory before it starts an editor or an `exec` command.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::stash_application::journal_file::LiteralOne;
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::is_ecmascript_whitespace;
use crate::text::{contract_len, utf16_len};

/// The hidden first argument that turns the application binary into the sequence editor. `main`
/// must test for it before it does anything else; see [`editor_arguments`].
pub const SEQUENCE_EDITOR_ARGUMENT: &str = "--git-workbench-rebase-sequence-editor";

/// In place of the plan path: append the message file named by the next argument to `HEAD`.
pub const APPEND_MESSAGE_ARGUMENT: &str = "--append-message";

/// A replacement line with this exact text stands for the line Git generated for the commit. It
/// keeps a merge commit's `merge -C <commit> <labels>` instruction, which only Git can write.
pub const MERGE_PLACEHOLDER: &str = "$MERGE";

/// What the editor prints on standard error for every failure, before it exits with status 1.
/// Git then stops the rebase before it has changed anything.
pub const FAILURE_MESSAGE: &str =
    "The reviewed rebase plan could not be installed. The original history is retained.\n";

const PLAN_FILE_LIMIT: u64 = 16 * 1024 * 1024;
const TODO_LIMIT: u64 = 8 * 1024 * 1024;
const MESSAGE_FILE_LIMIT: u64 = 262_144;
const GIT_OUTPUT_LIMIT: usize = 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// The reviewed todo list of one commit, for a rebase that preserves merges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceReplacement {
    /// The full ID (40 or 64 lowercase hexadecimal digits) of a commit Git is expected to list.
    pub commit_id: String,
    /// At most 8 lines, each at most 32,768 code points, that take the place of Git's line
    /// for the commit. A line equal to [`MERGE_PLACEHOLDER`] is Git's own line.
    pub lines: Vec<String>,
}

/// The private input of the sequence editor: `plan.json` in the rebase's artifact directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SequencePlan {
    /// The complete todo list, at most 8 MiB (in UTF-16 code units). It is installed as written
    /// unless `replacements` is present.
    pub todo: String,
    /// Present for a rebase with `--rebase-merges`. Git's generated todo list is then kept as the
    /// frame (its `label`, `reset` and `merge` instructions) and every `pick` or `merge -C` line in
    /// it is replaced by the reviewed lines of that commit. Git must list every commit named here
    /// exactly once and no other; otherwise nothing is installed. At most 500 entries.
    pub replacements: Option<Vec<SequenceReplacement>>,
    /// With `replacements`: the `refs/heads/…` names (each at most 4,096 code points, at
    /// most 10,000) whose generated `update-ref` lines are kept. Every other one is removed.
    pub update_refs: Option<Vec<String>>,
}

/// The plan as it is stored: format marker first, then the fields in their fixed order.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanDocument {
    version: LiteralOne,
    todo: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    replacements: Option<Vec<SequenceReplacement>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    update_refs: Option<Vec<String>>,
}

impl SequencePlan {
    /// A plan that installs `todo` as written.
    pub fn new(todo: impl Into<String>) -> Self {
        Self {
            todo: todo.into(),
            replacements: None,
            update_refs: None,
        }
    }

    /// Whether the plan satisfies every bound of its format. The editor refuses one that does not.
    pub fn is_valid(&self) -> bool {
        utf16_len(&self.todo) <= 8 * 1024 * 1024
            && self.update_refs.as_ref().is_none_or(|names| {
                names.len() <= 10_000
                    && names
                        .iter()
                        .all(|name| name.starts_with("refs/heads/") && contract_len(name) <= 4_096)
            })
            && self.replacements.as_ref().is_none_or(|rows| {
                rows.len() <= 500
                    && rows.iter().all(|row| {
                        is_full_commit_id(&row.commit_id)
                            && row.lines.len() <= 8
                            && row.lines.iter().all(|line| contract_len(line) <= 32_768)
                    })
            })
    }

    /// The contents of `plan.json`. Fails for a plan the editor would refuse.
    pub fn to_json(&self) -> Result<String> {
        if !self.is_valid() {
            return Err(Error::internal("The reviewed rebase plan is too large to install."));
        }
        Ok(serde_json::to_string(&PlanDocument {
            version: LiteralOne,
            todo: self.todo.clone(),
            replacements: self.replacements.clone(),
            update_refs: self.update_refs.clone(),
        })?)
    }

    /// Reads `plan.json`. `None` for anything that is not a valid plan.
    pub fn from_json(text: &str) -> Option<Self> {
        let document: PlanDocument = serde_json::from_str(text).ok()?;
        Some(Self {
            todo: document.todo,
            replacements: document.replacements,
            update_refs: document.update_refs,
        })
        .filter(Self::is_valid)
    }

    /// The todo list to hand back to Git, given the one Git `generated`.
    ///
    /// Without `replacements` this is `todo`. With them, Git's list is the frame: blank lines,
    /// comments, `label` and `reset` lines stay, each `pick` or `merge -C` line becomes the
    /// reviewed lines of its commit, an `update-ref` line stays only for a reviewed branch, and
    /// any other instruction, an unknown or repeated commit, or a reviewed commit that Git left
    /// out is an error (the text says which).
    pub fn install(&self, generated: &str) -> std::result::Result<String, &'static str> {
        let Some(replacements) = &self.replacements else {
            return Ok(self.todo.clone());
        };
        let mut consumed: HashSet<&str> = HashSet::new();
        let mut output: Vec<&str> = Vec::new();
        for line in generated.split('\n') {
            if line.trim_matches(is_ecmascript_whitespace).is_empty() || line.starts_with('#') {
                output.push(line);
            } else if let Some(abbreviated) = generated_commit(line) {
                let row = replacements
                    .iter()
                    .find(|row| row.commit_id.starts_with(abbreviated))
                    .filter(|row| !consumed.contains(row.commit_id.as_str()))
                    .ok_or("Git generated an unexpected commit.")?;
                consumed.insert(&row.commit_id);
                output.extend(row.lines.iter().map(|replacement| {
                    if replacement == MERGE_PLACEHOLDER {
                        line
                    } else {
                        replacement.as_str()
                    }
                }));
            } else if let Some(reference) = line.strip_prefix("update-ref ") {
                let reference = reference.trim_matches(is_ecmascript_whitespace);
                if self
                    .update_refs
                    .as_ref()
                    .is_some_and(|names| names.iter().any(|name| name == reference))
                {
                    output.push(line);
                }
            } else if line.starts_with("label ") || line.starts_with("reset ") {
                output.push(line);
            } else {
                return Err("Git generated an unsupported plan instruction.");
            }
        }
        if consumed.len() != replacements.len() {
            return Err("Git omitted a reviewed commit.");
        }
        Ok(output.join("\n"))
    }
}

fn is_full_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The abbreviated commit ID of a generated `pick <id> …` or `merge -C <id> …` line: a run of
/// lowercase hexadecimal digits that ends at a word boundary.
fn generated_commit(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("pick ").or_else(|| line.strip_prefix("merge -C "))?;
    let end = rest
        .bytes()
        .position(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .unwrap_or(rest.len());
    let boundary = rest[end..]
        .bytes()
        .next()
        .is_none_or(|byte| !(byte.is_ascii_alphanumeric() || byte == b'_'));
    (end > 0 && boundary).then(|| &rest[..end])
}

/// Quotes one word for the POSIX shell Git uses to start an editor or an `exec` command.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// How Git starts the editor: a program and the arguments that come before the editor's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorCommand {
    pub program: String,
    pub arguments: Vec<String>,
}

impl EditorCommand {
    /// The running application as its own editor: its executable and [`SEQUENCE_EDITOR_ARGUMENT`].
    /// Fails when the executable cannot be located or its path is not valid Unicode, since the
    /// command is written into Git's todo file as text.
    pub fn application() -> Result<Self> {
        let program = std::env::current_exe()?
            .into_os_string()
            .into_string()
            .map_err(|_| Error::internal("The application's own path cannot be used as a Git editor."))?;
        Ok(Self {
            program,
            arguments: vec![SEQUENCE_EDITOR_ARGUMENT.to_owned()],
        })
    }

    fn quoted(&self, last: &str) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.arguments.iter().map(String::as_str))
            .chain(std::iter::once(last))
            .map(shell_quote)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The value of `GIT_SEQUENCE_EDITOR` for the plan stored at `plan`. Git appends the path of
    /// its todo file when it runs the command.
    pub fn sequence_editor(&self, plan: &str) -> String {
        self.quoted(plan)
    }

    /// The command of an `exec` todo line that appends a message file to the commit just made.
    /// The line is this text, a space and the shell-quoted path of the message file.
    pub fn message_editor(&self) -> String {
        self.quoted(APPEND_MESSAGE_ARGUMENT)
    }
}

/// The editor's own arguments when the process was started as the sequence editor: everything
/// after [`SEQUENCE_EDITOR_ARGUMENT`], provided it is the first argument. `arguments` are the
/// process arguments without the program name. `None` means an ordinary application start.
///
/// ```ignore
/// let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
/// if let Some(editor) = rebase_sequence_editor::editor_arguments(&arguments) {
///     std::process::exit(rebase_sequence_editor::run(editor));
/// }
/// ```
pub fn editor_arguments(arguments: &[OsString]) -> Option<&[OsString]> {
    match arguments.split_first() {
        Some((first, rest)) if first == SEQUENCE_EDITOR_ARGUMENT => Some(rest),
        _ => None,
    }
}

/// Runs the editor and returns the process exit status: 0 when the plan was installed (or the
/// message appended), otherwise 1 after printing [`FAILURE_MESSAGE`] on standard error.
///
/// `arguments` are those after the hidden one: `[plan, todo]`, where Git supplies `todo`, or
/// `["--append-message", message]`. Git commands run in the current directory with the inherited
/// environment, which is the worktree and the environment Git prepared for the rebase.
pub fn run(arguments: &[OsString]) -> i32 {
    match edit(arguments, &GitInvocation::inherited()) {
        Ok(()) => 0,
        Err(_) => {
            let _ = std::io::stderr().write_all(FAILURE_MESSAGE.as_bytes());
            1
        }
    }
}

/// Why the editor gave up. Only the tests look at it: the user is told one fixed sentence.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    Input(&'static str),
    Io(std::io::ErrorKind),
    Git(&'static str),
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Failure::Io(error.kind())
    }
}

/// Where and how the editor runs Git.
struct GitInvocation {
    program: OsString,
    cwd: Option<PathBuf>,
    /// When set, the complete environment of the child; otherwise it is inherited.
    environment: Option<Vec<(OsString, OsString)>>,
    timeout: Duration,
    /// Whether what Git writes on standard error is passed on to this process's standard error.
    forward_diagnostics: bool,
}

impl GitInvocation {
    fn inherited() -> Self {
        Self {
            program: OsString::from("git"),
            cwd: None,
            environment: None,
            timeout: GIT_TIMEOUT,
            forward_diagnostics: true,
        }
    }
}

fn edit(arguments: &[OsString], git: &GitInvocation) -> std::result::Result<(), Failure> {
    let first = arguments.first().filter(|value| !value.is_empty());
    let second = arguments.get(1).filter(|value| !value.is_empty());
    if let (Some(first), Some(message)) = (first, second) {
        if first == APPEND_MESSAGE_ARGUMENT {
            return append_message(Path::new(message), git);
        }
    }
    let (Some(plan_path), Some(todo_path)) = (first, second) else {
        return Err(Failure::Input("Invalid sequence editor input."));
    };
    if std::fs::metadata(plan_path)?.len() > PLAN_FILE_LIMIT {
        return Err(Failure::Input("Invalid sequence editor input."));
    }
    let plan =
        SequencePlan::from_json(&read_text(plan_path)?).ok_or(Failure::Input("Invalid sequence editor input."))?;
    let todo = if plan.replacements.is_some() {
        if std::fs::metadata(todo_path)?.len() > TODO_LIMIT {
            return Err(Failure::Input("The Git plan is too large."));
        }
        plan.install(&read_text(todo_path)?).map_err(Failure::Input)?
    } else {
        plan.todo
    };
    std::fs::write(todo_path, todo)?;
    Ok(())
}

fn read_text(path: &OsStr) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

/// Amends `HEAD` so that its message is followed by a blank line and the reviewed message.
fn append_message(message: &Path, git: &GitInvocation) -> std::result::Result<(), Failure> {
    if std::fs::metadata(message)?.len() > MESSAGE_FILE_LIMIT {
        return Err(Failure::Input("The message is too large."));
    }
    let suffix = read_text(message.as_os_str())?;
    let shown = run_git(git, &["show", "-s", "--format=%B", "HEAD"], None)?;
    let current = String::from_utf8_lossy(&shown).into_owned();
    let current = current.trim_end_matches(is_ecmascript_whitespace);
    let suffix = suffix.trim_end_matches(is_ecmascript_whitespace);
    let input = if current.is_empty() {
        format!("{suffix}\n")
    } else {
        format!("{current}\n\n{suffix}\n")
    };
    run_git(
        git,
        &[
            "commit",
            "--amend",
            "--allow-empty",
            "--allow-empty-message",
            "--cleanup=verbatim",
            "--no-verify",
            "--file=-",
        ],
        Some(input.into_bytes()),
    )?;
    Ok(())
}

/// Reads a pipe to its end, keeping at most [`GIT_OUTPUT_LIMIT`] bytes. More than that sets
/// `overflow`, and the reader stops so that the waiting side can end the child.
fn collect(mut pipe: impl Read + Send + 'static, overflow: Arc<AtomicBool>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut collected = Vec::new();
        let mut chunk = [0_u8; 8 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    collected.extend_from_slice(&chunk[..read]);
                    if collected.len() > GIT_OUTPUT_LIMIT {
                        overflow.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        collected
    })
}

/// Asks the child to stop the way a terminal would, so that Git removes its lock files.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw);
        if let Some(pid) = pid {
            if rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok() {
                return;
            }
        }
    }
    let _ = child.kill();
}

/// Runs Git to completion and returns its standard output. A non-zero exit status, more than
/// 1 MiB on either output stream and a run longer than the time limit are failures. What Git
/// wrote on standard error is passed on, so that it appears in the rebase's own output.
fn run_git(git: &GitInvocation, arguments: &[&str], input: Option<Vec<u8>>) -> std::result::Result<Vec<u8>, Failure> {
    let mut command = Command::new(&git.program);
    command
        .args(arguments)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &git.cwd {
        command.current_dir(cwd);
    }
    if let Some(environment) = &git.environment {
        command.env_clear();
        command.envs(environment.iter().map(|(name, value)| (name, value)));
    }
    let mut child = command.spawn()?;
    let writer = input.and_then(|data| {
        let mut pipe = child.stdin.take()?;
        // A child that exits without reading closes the pipe; its exit status tells the story.
        Some(std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        }))
    });
    let overflow = Arc::new(AtomicBool::new(false));
    let stdout = child.stdout.take().map(|pipe| collect(pipe, overflow.clone()));
    let stderr = child.stderr.take().map(|pipe| collect(pipe, overflow.clone()));

    let deadline = Instant::now() + git.timeout;
    let mut pause = Duration::from_millis(1);
    let mut stopped: Option<&'static str> = None;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stopped.is_none() {
            if overflow.load(Ordering::SeqCst) {
                stopped = Some("Git wrote more output than expected.");
            } else if Instant::now() >= deadline {
                stopped = Some("Git did not finish in time.");
            }
            if stopped.is_some() {
                terminate(&mut child);
            }
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let output = stdout.and_then(|reader| reader.join().ok()).unwrap_or_default();
    let diagnostics = stderr.and_then(|reader| reader.join().ok()).unwrap_or_default();
    if git.forward_diagnostics {
        let _ = std::io::stderr().write_all(&diagnostics);
    }
    if let Some(reason) = stopped {
        return Err(Failure::Git(reason));
    }
    if overflow.load(Ordering::SeqCst) {
        return Err(Failure::Git("Git wrote more output than expected."));
    }
    if !status.success() {
        return Err(Failure::Git("Git reported a failure."));
    }
    Ok(output)
}

#[cfg(test)]
pub(crate) mod tests;
