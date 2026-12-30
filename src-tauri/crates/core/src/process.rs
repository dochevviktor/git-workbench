//! Starting and stopping native programs without a command shell.
//!
//! Every child leads its own process group on POSIX, so cancelling a fetch also stops the transport
//! helper and the `ssh` it started. Windows has no process groups of that kind and uses
//! `taskkill /T /F` on the tree instead.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::git::executable::windows_git_directories;

/// The signal sent to a process tree. Windows ignores the distinction and always ends the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// Ask the processes to exit (`SIGTERM`).
    Graceful,
    /// End the processes now (`SIGKILL`).
    Forced,
}

fn has_path_separator(name: &str) -> bool {
    name.contains('/') || name.contains('\\')
}

#[cfg(unix)]
async fn is_program(path: &Path) -> bool {
    let candidate = path.to_owned();
    tokio::task::spawn_blocking(move || {
        std::fs::metadata(&candidate).is_ok_and(|details| details.is_file())
            && rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_ok()
    })
    .await
    .unwrap_or(false)
}

#[cfg(not(unix))]
async fn is_program(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|details| details.is_file())
}

/// Canonical form of a path, without the `\\?\` prefix Windows adds where a plain path works.
pub async fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let canonical = tokio::fs::canonicalize(path).await?;
    Ok(simplified(canonical))
}

/// Blocking variant of [`canonicalize`].
pub fn canonicalize_blocking(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    Ok(simplified(std::fs::canonicalize(path)?))
}

#[cfg(windows)]
fn simplified(path: PathBuf) -> PathBuf {
    // Git, and most programs it starts, do not understand verbatim paths. A verbatim drive path
    // within the classic length limit means the same as its plain form.
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
            && rest.len() < 260
        {
            return PathBuf::from(rest);
        }
        if let Some(share) = rest.strip_prefix(r"UNC\") {
            if rest.len() < 260 {
                return PathBuf::from(format!(r"\\{share}"));
            }
        }
    }
    path
}

#[cfg(not(windows))]
fn simplified(path: PathBuf) -> PathBuf {
    path
}

/// Resolves a program without invoking a command shell or searching the repository directory.
///
/// A bare name is looked up in the absolute entries of `PATH`; anything with a separator is taken
/// as a path. Returns the canonical path of the first regular, executable file.
pub async fn find_program(name: &str) -> Option<PathBuf> {
    find_program_in(name, std::env::var_os("PATH").as_deref()).await
}

/// [`find_program`] with an explicit search path, for callers that hold their own environment.
pub async fn find_program_in(name: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    let candidates: Vec<PathBuf> = if Path::new(name).is_absolute() || has_path_separator(name) {
        let path = Path::new(name);
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        vec![absolute]
    } else {
        let needs_extension = cfg!(windows) && !has_native_extension(name);
        search_path
            .map(std::env::split_paths)
            .into_iter()
            .flatten()
            .filter(|directory| directory.is_absolute())
            .flat_map(|directory| {
                if needs_extension {
                    vec![
                        directory.join(format!("{name}.exe")),
                        directory.join(format!("{name}.com")),
                    ]
                } else {
                    vec![directory.join(name)]
                }
            })
            .collect()
    };
    for candidate in candidates {
        if is_program(&candidate).await {
            if let Ok(resolved) = canonicalize(&candidate).await {
                return Some(resolved);
            }
        }
    }
    None
}

fn has_native_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.ends_with(".com")
}

/// Finds Bash. Git for Windows ships it beside Git; the Windows WSL stub is never used.
pub async fn find_bash() -> Option<PathBuf> {
    if !cfg!(windows) {
        return find_program("/bin/bash").await;
    }
    if let Some(git) = find_program("git").await {
        if let Some(directory) = git.parent() {
            for relative in ["../bin/bash.exe", "../../bin/bash.exe"] {
                if let Some(path) = directory.join(relative).to_str() {
                    if let Some(bash) = find_program(path).await {
                        return Some(bash);
                    }
                }
            }
        }
    }
    if let Some(bash) = find_program("bash").await {
        let lower = bash.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
        if !lower.contains("\\windows\\system32\\") && !lower.contains("\\windows\\syswow64\\") {
            return Some(bash);
        }
    }
    // Git is not on `PATH`: an installation at a standard location, then the copy that comes with
    // the application, whose Bash is there under the name of the POSIX shell only.
    let application = std::env::current_exe().ok();
    for directory in windows_git_directories(|name| std::env::var_os(name), application.as_deref()) {
        for relative in ["bin/bash.exe", "usr/bin/bash.exe", "usr/bin/sh.exe"] {
            if let Some(path) = directory.join(relative).to_str() {
                if let Some(bash) = find_program(path).await {
                    return Some(bash);
                }
            }
        }
    }
    None
}

/// A program and the arguments to start it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramInvocation {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

/// The reason a selected program cannot be started directly.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InvocationError {
    #[error("Program is unavailable.")]
    Unavailable,
    #[error(
        "Select a native executable or a Node CLI with an installed Node runtime. Windows batch and PowerShell scripts require an explicitly configured interpreter."
    )]
    Unsupported,
}

/// Decides how to start `program`.
///
/// POSIX starts the program as given, shebangs included. Windows accepts native executables and an
/// explicit Node shebang only; batch and PowerShell text is never handed to a shell.
pub async fn program_invocation(program: &str, args: &[String]) -> Result<ProgramInvocation, InvocationError> {
    if !cfg!(windows) {
        return Ok(ProgramInvocation {
            executable: PathBuf::from(program),
            args: args.to_vec(),
        });
    }
    let executable = find_program(program).await.ok_or(InvocationError::Unavailable)?;
    if has_native_extension(&executable.to_string_lossy()) {
        return Ok(ProgramInvocation {
            executable,
            args: args.to_vec(),
        });
    }
    let header = read_first_line(&executable).await.ok_or(InvocationError::Unavailable)?;
    if is_node_shebang(&header) {
        if let Some(node) = find_program("node").await {
            let mut node_args = vec![executable.to_string_lossy().into_owned()];
            node_args.extend(args.iter().cloned());
            return Ok(ProgramInvocation {
                executable: node,
                args: node_args,
            });
        }
    }
    Err(InvocationError::Unsupported)
}

async fn read_first_line(path: &Path) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = vec![0_u8; 256];
    let read = file.read(&mut bytes).await.ok()?;
    let text = String::from_utf8_lossy(&bytes[..read]).into_owned();
    Some(text.split(['\r', '\n']).next().unwrap_or_default().to_owned())
}

fn is_node_shebang(header: &str) -> bool {
    let Some(rest) = header.strip_prefix("#!") else {
        return false;
    };
    let rest = rest.trim();
    if rest == "/usr/bin/node" {
        return true;
    }
    match rest.strip_prefix("/usr/bin/env") {
        Some(tail) => tail.starts_with(char::is_whitespace) && tail.trim() == "node",
        None => false,
    }
}

/// Names Windows needs in every child environment for the system and the user profile to resolve.
const WINDOWS_ENVIRONMENT: [&str; 11] = [
    "SystemRoot",
    "WINDIR",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PATHEXT",
    "COMSPEC",
];

/// Copies only the named variables from this process's environment.
///
/// Windows environment names are case-insensitive, so copying `PATH` twice under two spellings
/// could silently select the wrong one. Each name is looked up once and stored under the spelling
/// that was asked for.
pub fn selected_environment(names: &[&str]) -> Vec<(String, OsString)> {
    selected_environment_from(names, std::env::vars_os())
}

/// [`selected_environment`] over an explicit environment.
pub fn selected_environment_from(
    names: &[&str],
    source: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(String, OsString)> {
    let source: Vec<(OsString, OsString)> = source.into_iter().collect();
    let mut allowed: Vec<&str> = names.to_vec();
    if cfg!(windows) {
        allowed.extend(WINDOWS_ENVIRONMENT);
    }
    let mut selected: Vec<(String, OsString)> = Vec::new();
    for name in allowed {
        if selected.iter().any(|(existing, _)| existing == name) {
            continue;
        }
        let value = source.iter().find_map(|(key, value)| {
            let key = key.to_str()?;
            let matches = if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            };
            matches.then(|| value.clone())
        });
        if let Some(value) = value {
            selected.push((name.to_owned(), value));
        }
    }
    selected
}

/// Sends `termination` to the process tree rooted at `pid` and waits until the request is delivered.
///
/// On POSIX the child must lead its own process group (see [`isolate`]) and must not have been
/// waited for: from then on its number, and that of its group, may belong to somebody else.
async fn terminate_process_tree(pid: u32, termination: Termination) {
    #[cfg(unix)]
    signal_group(pid, termination);
    #[cfg(windows)]
    {
        let _ = termination;
        if let Some(command) = taskkill(pid) {
            let _ = tokio::process::Command::from(command).status().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, termination);
    }
}

/// Ends the process tree without waiting, for a destructor that cannot be asynchronous.
fn terminate_process_tree_detached(pid: u32) {
    #[cfg(unix)]
    signal_group(pid, Termination::Forced);
    #[cfg(windows)]
    if let Some(mut command) = taskkill(pid) {
        let _ = command.spawn();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
    }
}

/// Whether `pid` is a child of this process that has not been waited for, running or exited. Its
/// number and the group it leads cannot be given to another process as long as it is.
#[cfg(unix)]
fn is_held(pid: u32) -> bool {
    !matches!(exit_state(pid), ExitState::NotOurs)
}

#[cfg(unix)]
enum ExitState {
    Running,
    /// It has exited and waits to be collected.
    Exited,
    /// It is not, or no longer, a child of this process.
    NotOurs,
}

/// Looks at a child without collecting it.
#[cfg(unix)]
fn exit_state(pid: u32) -> ExitState {
    use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};
    let Some(process) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return ExitState::NotOurs;
    };
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        return match waitid(WaitId::Pid(process), options) {
            Ok(None) => ExitState::Running,
            Ok(Some(_)) => ExitState::Exited,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => ExitState::NotOurs,
        };
    }
}

/// Waits until a child has exited, but does not collect it: what is left of its group can still be
/// signalled then, because [`tokio::process::Child::wait`] is what gives its number away.
#[cfg(unix)]
async fn exited(pid: u32) {
    use tokio::signal::unix::{signal, SignalKind};
    // Listening begins before the first look, so an exit in between is not missed.
    let mut changes = signal(SignalKind::child()).ok();
    while matches!(exit_state(pid), ExitState::Running) {
        let told = match &mut changes {
            Some(changes) => changes.recv().await.is_some(),
            None => false,
        };
        if !told {
            changes = None;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

#[cfg(unix)]
fn signal_group(pid: u32, termination: Termination) {
    debug_assert!(is_held(pid), "a process that was waited for must not be signalled");
    let signal = match termination {
        Termination::Graceful => rustix::process::Signal::TERM,
        Termination::Forced => rustix::process::Signal::KILL,
    };
    if let Some(group) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) {
        if rustix::process::kill_process_group(group, signal).is_err() {
            // Not a group leader: fall back to the process itself.
            let _ = rustix::process::kill_process(group, signal);
        }
    }
}

#[cfg(windows)]
fn taskkill(pid: u32) -> Option<std::process::Command> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let root = std::env::var_os("SystemRoot")?;
    let mut command = std::process::Command::new(PathBuf::from(root).join("System32").join("taskkill.exe"));
    command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    Some(command)
}

/// Makes the child the leader of a new process group, so the whole tree can be signalled.
pub fn isolate(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    command.process_group(0);
    hide_window(command);
}

/// Keeps a console window from flashing up for a child of this GUI process.
#[allow(unused_variables)]
pub fn hide_window(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Receives decoded text as a stream produces it. The text is raw program output.
pub type ChunkCallback = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// How long a stopped program has to exit after it was asked to, unless a caller has a reason for
/// another [`Supervised::grace`].
pub const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long output is still read once a stopped program and its process group have ended. The
/// streams close with the last process that holds them, and one that left the group must not keep
/// the caller waiting.
const DRAIN_AFTER_STOP: std::time::Duration = std::time::Duration::from_secs(1);

/// A limit on what a program prints on standard output and standard error together, in bytes as the
/// program wrote them, and what happens to a program that prints more. Either way the read that
/// crosses the limit is cut there: what fits is kept and handed to the callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombinedLimit {
    /// The program is stopped with [`Stopped::OutputLimit`] naming the stream that crossed the limit.
    Stop(usize),
    /// The program goes on: the rest of its output is read and thrown away, so that it never waits
    /// for a reader, and [`ProgramOutput::output_cut`] says so. For a program a person works in.
    Discard(usize),
}

impl CombinedLimit {
    fn bytes(self) -> usize {
        match self {
            CombinedLimit::Stop(bytes) | CombinedLimit::Discard(bytes) => bytes,
        }
    }
}

/// One supervised run of a program: explicit argv and environment, bounded output and lifetime.
pub struct Supervised {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The complete child environment. Nothing is inherited implicitly.
    pub env: Vec<(String, OsString)>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: std::time::Duration,
    pub stdout_limit: usize,
    pub stderr_limit: usize,
    /// Drain standard output without keeping or counting it.
    pub discard_stdout: bool,
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    pub on_stdout: Option<ChunkCallback>,
    pub on_stderr: Option<ChunkCallback>,
    /// How long a stopped program has to exit after it was asked to, before it is killed:
    /// [`STOP_GRACE`] as a rule.
    pub grace: std::time::Duration,
    /// A limit on standard output and standard error together. The limits of the single streams apply
    /// as well; they keep nothing of the read that crosses them.
    pub combined_limit: Option<CombinedLimit>,
    /// Go on reading both streams while the program is being stopped, until it has exited and they
    /// are closed, so that what it prints on its way out still reaches the callbacks. The program
    /// then counts as ended only when its streams are closed too: a process that holds them and
    /// ignores the request to exit is given the whole grace period. Without this the streams are
    /// closed as soon as the program is to be stopped.
    pub read_while_stopping: bool,
    /// Kill what is left of the program's process group once the program has exited on its own, so
    /// that nothing it started in the background outlives the call. POSIX only. The group of a
    /// program that was stopped is killed either way.
    pub end_group_after_exit: bool,
    /// Keep an incomplete UTF-8 sequence at the end of a stream from its callback. Without this it
    /// is handed over as U+FFFD.
    pub drop_incomplete_text: bool,
}

/// Why a supervised program was stopped before it exited on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// The program could not be started.
    Spawn,
    Timeout,
    Cancelled,
    OutputLimit(crate::error::OutputStream),
}

/// What a program that ran to its own exit produced.
#[derive(Debug, Clone)]
pub struct ProgramOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    /// The signal that ended the program, where the platform reports one.
    pub signal: Option<i32>,
    /// Whether the program printed more than [`CombinedLimit::Discard`] let it keep.
    pub output_cut: bool,
    /// Whether the program closed its standard input, or ended, before all of it could be written.
    /// What still fitted into the pipe counts as written, whether it was read or not.
    pub input_refused: bool,
}

/// Ends the process tree if the supervising future is dropped before the program exits.
struct TreeGuard {
    pid: Option<u32>,
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            terminate_process_tree_detached(pid);
        }
    }
}

/// Decodes UTF-8 that arrives in arbitrary chunks, keeping an incomplete sequence for the next one.
#[derive(Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    text.push_str(&String::from_utf8_lossy(&self.pending[..valid]));
                    match error.error_len() {
                        // An invalid sequence: replace it and continue after it.
                        Some(length) => {
                            text.push('\u{fffd}');
                            self.pending.drain(..valid + length);
                        }
                        // An incomplete sequence at the end: wait for the rest.
                        None => {
                            self.pending.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
        text
    }

    /// Whatever is left when the stream ends.
    pub fn finish(&mut self) -> String {
        let rest = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        rest
    }
}

/// What two streams have written against the limit they share.
struct SharedLimit {
    limit: CombinedLimit,
    written: std::sync::atomic::AtomicUsize,
    /// The stream whose output crossed the limit.
    crossed_by: std::sync::OnceLock<crate::error::OutputStream>,
    crossed: tokio_util::sync::CancellationToken,
}

impl SharedLimit {
    fn new(limit: CombinedLimit) -> Self {
        Self {
            limit,
            written: std::sync::atomic::AtomicUsize::new(0),
            crossed_by: std::sync::OnceLock::new(),
            crossed: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Counts `read` more bytes and tells how many of them, from the first, are within the limit.
    fn admit(&self, read: usize) -> usize {
        let before = self.written.fetch_add(read, std::sync::atomic::Ordering::Relaxed);
        self.limit.bytes().saturating_sub(before).min(read)
    }

    fn is_crossed(&self) -> bool {
        self.written.load(std::sync::atomic::Ordering::Relaxed) > self.limit.bytes()
    }

    /// Whether the program has to be stopped for what it wrote.
    fn stops(&self) -> bool {
        matches!(self.limit, CombinedLimit::Stop(_)) && self.is_crossed()
    }
}

/// How one stream of a program is read.
struct StreamRead {
    limit: usize,
    discard: bool,
    callback: Option<ChunkCallback>,
    stream: crate::error::OutputStream,
    shared: Option<std::sync::Arc<SharedLimit>>,
    drop_incomplete_text: bool,
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>, how: StreamRead) -> Result<Vec<u8>, Stopped> {
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let mut collected = Vec::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut decoder = Utf8Stream::default();
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if how.discard {
            continue;
        }
        let kept = match &how.shared {
            Some(shared) => &buffer[..shared.admit(read)],
            None => &buffer[..read],
        };
        if collected.len() + kept.len() > how.limit {
            return Err(Stopped::OutputLimit(how.stream));
        }
        collected.extend_from_slice(kept);
        if let Some(callback) = &how.callback {
            let text = decoder.push(kept);
            if !text.is_empty() {
                callback(&text);
            }
        }
        if let Some(shared) = how.shared.as_ref().filter(|shared| shared.stops()) {
            // The supervisor stops the program; this stream is read on for as long as it wants.
            let _ = shared.crossed_by.set(how.stream);
            shared.crossed.cancel();
        }
    }
    if let Some(callback) = how.callback.as_ref().filter(|_| !how.drop_incomplete_text) {
        let rest = decoder.finish();
        if !rest.is_empty() {
            callback(&rest);
        }
    }
    Ok(collected)
}

/// Drives the reading of a program's streams to its end, unless it has got there before.
async fn finish_reading<F: std::future::Future>(reading: &mut std::pin::Pin<Box<F>>, ended: &mut bool) {
    if !*ended {
        let _ = reading.as_mut().await;
        *ended = true;
    }
}

/// Runs a program to completion, or stops its whole process tree on timeout, cancellation or
/// excessive output and reports why.
///
/// A stopped program is asked to exit, then killed after [`Supervised::grace`]. The call returns
/// only once the direct child has been reaped, so its files and locks are released before a caller
/// continues.
pub async fn supervise(request: Supervised) -> Result<ProgramOutput, Stopped> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    if request.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
        return Err(Stopped::Cancelled);
    }
    let mut command = tokio::process::Command::new(&request.program);
    command
        .args(&request.args)
        .current_dir(&request.cwd)
        .env_clear()
        .envs(request.env.iter().map(|(name, value)| (name, value)))
        .stdin(if request.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate(&mut command);
    let mut child = command.spawn().map_err(|_| Stopped::Spawn)?;
    let pid = child.id();
    let mut guard = TreeGuard { pid };

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let input = request.stdin;
    let write_input = async move {
        let mut refused = false;
        if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
            // A program may exit without reading everything; as a rule its exit status is what matters.
            refused = pipe.write_all(&bytes).await.is_err();
            let _ = pipe.shutdown().await;
        }
        Ok::<bool, Stopped>(refused)
    };
    let shared = request
        .combined_limit
        .map(|limit| std::sync::Arc::new(SharedLimit::new(limit)));
    let read_output = read_bounded(
        stdout,
        StreamRead {
            limit: request.stdout_limit,
            discard: request.discard_stdout,
            callback: request.on_stdout,
            stream: crate::error::OutputStream::Stdout,
            shared: shared.clone(),
            drop_incomplete_text: request.drop_incomplete_text,
        },
    );
    let read_errors = read_bounded(
        stderr,
        StreamRead {
            limit: request.stderr_limit,
            discard: false,
            callback: request.on_stderr,
            stream: crate::error::OutputStream::Stderr,
            shared: shared.clone(),
            drop_incomplete_text: request.drop_incomplete_text,
        },
    );
    // The streams are read by a future of their own, which owns them: dropping it closes them, and
    // keeping it lets them be read while the program is being stopped.
    let mut reading = Box::pin(async move { tokio::try_join!(write_input, read_output, read_errors) });
    let mut read_to_end = false;
    let cancelled = async {
        match &request.cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let over_limit = async {
        match &shared {
            Some(shared) => shared.crossed.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let crossed_by = || shared.as_ref().and_then(|shared| shared.crossed_by.get().copied());

    let finished = {
        let run = async {
            let streams = reading.as_mut().await;
            read_to_end = true;
            let (input_refused, stdout, stderr) = streams?;
            // A program can cross the limit and exit before anything else is looked at. It counts
            // as stopped all the same, and what it left behind goes with it.
            #[cfg(unix)]
            if let Some(pid) = pid.filter(|_| request.end_group_after_exit || crossed_by().is_some()) {
                exited(pid).await;
                signal_group(pid, Termination::Forced);
            }
            let status = child.wait().await.map_err(|_| Stopped::Spawn)?;
            Ok::<_, Stopped>((input_refused, stdout, stderr, status))
        };
        tokio::select! {
            biased;
            () = cancelled => Err(Stopped::Cancelled),
            () = tokio::time::sleep(request.timeout) => Err(Stopped::Timeout),
            () = over_limit => Err(Stopped::OutputLimit(crossed_by().unwrap_or(crate::error::OutputStream::Stdout))),
            result = run => result,
        }
    };

    match finished {
        Ok((input_refused, stdout, stderr, status)) => {
            guard.pid = None;
            if let Some(stream) = crossed_by() {
                return Err(Stopped::OutputLimit(stream));
            }
            #[cfg(unix)]
            let signal = std::os::unix::process::ExitStatusExt::signal(&status);
            #[cfg(not(unix))]
            let signal = None;
            Ok(ProgramOutput {
                stdout,
                stderr,
                exit_code: status.code(),
                signal,
                output_cut: shared.as_ref().is_some_and(|shared| shared.is_crossed()),
                input_refused,
            })
        }
        Err(reason) => {
            let mut reading = request.read_while_stopping.then_some(reading);
            if let Some(pid) = pid {
                terminate_process_tree(pid, Termination::Graceful).await;
                let ended = async {
                    if let Some(reading) = &mut reading {
                        finish_reading(reading, &mut read_to_end).await;
                    }
                    // Not collected yet: the group is signalled once more below.
                    #[cfg(unix)]
                    exited(pid).await;
                    #[cfg(not(unix))]
                    let _ = child.wait().await;
                };
                let in_time = tokio::time::timeout(request.grace, ended).await.is_ok();
                // The program can close its streams and exit before a descendant that ignores
                // SIGTERM, and a signal having been sent does not mean that the group exited.
                if cfg!(unix) || !in_time {
                    terminate_process_tree(pid, Termination::Forced).await;
                }
            }
            let _ = child.wait().await;
            guard.pid = None;
            if let Some(reading) = &mut reading {
                // Everything that wrote is gone now; what it wrote before may still be waiting.
                let _ = tokio::time::timeout(DRAIN_AFTER_STOP, finish_reading(reading, &mut read_to_end)).await;
            }
            Err(reason)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finds_programs_on_the_search_path_only_in_absolute_directories() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join(if cfg!(windows) { "tool.exe" } else { "tool" });
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let search = std::env::join_paths([Path::new("relative"), directory.path()]).unwrap();
        let found = find_program_in("tool", Some(&search)).await.unwrap();
        assert_eq!(found, canonicalize(&program).await.unwrap());
        assert_eq!(find_program_in("missing-tool", Some(&search)).await, None);
        assert_eq!(find_program_in("", Some(&search)).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ignores_files_that_are_not_executable() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("data"), "text").unwrap();
        assert_eq!(find_program_in("data", Some(directory.path().as_os_str())).await, None);
        assert_eq!(find_program(directory.path().to_str().unwrap()).await, None);
    }

    #[test]
    fn recognises_only_explicit_node_shebangs() {
        assert!(is_node_shebang("#!/usr/bin/env node"));
        assert!(is_node_shebang("#! /usr/bin/node"));
        assert!(!is_node_shebang("#!/usr/bin/env nodejs"));
        assert!(!is_node_shebang("#!/bin/sh"));
        assert!(!is_node_shebang("@echo off"));
    }

    #[test]
    fn selects_each_named_variable_once() {
        let source = vec![
            (OsString::from("PATH"), OsString::from("/bin")),
            (OsString::from("HOME"), OsString::from("/home/test")),
            (OsString::from("SECRET"), OsString::from("hidden")),
        ];
        let selected = selected_environment_from(&["PATH", "HOME", "PATH", "MISSING"], source);
        let names: Vec<&str> = selected.iter().map(|(name, _)| name.as_str()).collect();
        assert!(names.contains(&"PATH") && names.contains(&"HOME"));
        assert!(!names.contains(&"SECRET") && !names.contains(&"MISSING"));
        assert_eq!(names.iter().filter(|name| **name == "PATH").count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_exited_keeps_its_number_until_it_is_collected() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "exit 3"]);
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), exited(pid))
            .await
            .expect("the exit is noticed");
        assert!(is_held(pid), "looking must not collect the program");
        assert_eq!(child.wait().await.unwrap().code(), Some(3));
        assert!(!is_held(pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_a_whole_process_group() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "sleep 30 & wait"]);
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        terminate_process_tree(pid, Termination::Forced).await;
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect("the group leader exits")
            .unwrap();
        assert!(!status.success());
    }
    fn supervised(program: &str, args: &[&str]) -> Supervised {
        Supervised {
            program: PathBuf::from(program),
            args: args.iter().map(|value| (*value).to_owned()).collect(),
            cwd: std::env::temp_dir(),
            env: selected_environment(&["PATH"]),
            stdin: None,
            timeout: std::time::Duration::from_secs(20),
            stdout_limit: 1024 * 1024,
            stderr_limit: 1024 * 1024,
            discard_stdout: false,
            cancel: None,
            on_stdout: None,
            on_stderr: None,
            grace: STOP_GRACE,
            combined_limit: None,
            read_while_stopping: false,
            end_group_after_exit: false,
            drop_incomplete_text: false,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn collects_output_and_the_exit_status() {
        let mut request = supervised("/bin/sh", &["-c", "cat; echo problem >&2; exit 3"]);
        request.stdin = Some(b"from stdin".to_vec());
        let output = supervise(request).await.unwrap();
        assert_eq!(output.stdout, b"from stdin");
        assert_eq!(output.stderr, b"problem\n");
        assert_eq!(output.exit_code, Some(3));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_on_timeout_cancellation_and_output_limit() {
        let mut slow = supervised("/bin/sh", &["-c", "sleep 30"]);
        slow.timeout = std::time::Duration::from_millis(100);
        assert_eq!(supervise(slow).await.unwrap_err(), Stopped::Timeout);

        let token = tokio_util::sync::CancellationToken::new();
        let mut cancellable = supervised("/bin/sh", &["-c", "sleep 30"]);
        cancellable.cancel = Some(token.clone());
        let handle = tokio::spawn(supervise(cancellable));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        token.cancel();
        assert_eq!(handle.await.unwrap().unwrap_err(), Stopped::Cancelled);

        let mut noisy = supervised("/bin/sh", &["-c", "yes | head -c 100000"]);
        noisy.stdout_limit = 1000;
        assert_eq!(
            supervise(noisy).await.unwrap_err(),
            Stopped::OutputLimit(crate::error::OutputStream::Stdout)
        );

        let mut discarded = supervised("/bin/sh", &["-c", "yes | head -c 100000"]);
        discarded.stdout_limit = 1000;
        discarded.discard_stdout = true;
        assert!(supervise(discarded).await.unwrap().stdout.is_empty());
    }

    #[tokio::test]
    async fn reports_a_program_that_cannot_start() {
        let missing = supervised("/nonexistent/git-workbench-program", &[]);
        assert_eq!(supervise(missing).await.unwrap_err(), Stopped::Spawn);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_ignores_its_input_still_reports_its_status() {
        let mut request = supervised("/bin/sh", &["-c", "exit 7"]);
        request.stdin = Some(vec![b'x'; 1024 * 1024]);
        let output = supervise(request).await.unwrap();
        assert_eq!(output.exit_code, Some(7));
        assert!(output.input_refused);

        let mut request = supervised("/bin/sh", &["-c", "cat >/dev/null"]);
        request.stdin = Some(vec![b'x'; 1024 * 1024]);
        assert!(!supervise(request).await.unwrap().input_refused);
    }

    /// Hands what both streams print to one collector, in the order it arrives.
    #[cfg(unix)]
    fn collecting(request: &mut Supervised) -> std::sync::Arc<std::sync::Mutex<String>> {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&seen);
        let callback: ChunkCallback = std::sync::Arc::new(move |text: &str| sink.lock().unwrap().push_str(text));
        request.on_stdout = Some(std::sync::Arc::clone(&callback));
        request.on_stderr = Some(callback);
        seen
    }

    /// Cancels the request once the program has printed `ready`, so that a signal handler the
    /// program installs first is in place when it is stopped.
    #[cfg(unix)]
    fn cancelled_when_ready(request: &mut Supervised) -> std::sync::Arc<std::sync::Mutex<String>> {
        let token = tokio_util::sync::CancellationToken::new();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&seen);
        let stop = token.clone();
        let callback: ChunkCallback = std::sync::Arc::new(move |text: &str| {
            let mut seen = sink.lock().unwrap();
            seen.push_str(text);
            if seen.contains("ready") {
                stop.cancel();
            }
        });
        request.cancel = Some(token);
        request.on_stdout = Some(std::sync::Arc::clone(&callback));
        request.on_stderr = Some(callback);
        seen
    }

    /// Whether a process still runs. One that has exited and waits to be reaped does not.
    #[cfg(unix)]
    fn is_running(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        {
            // The state follows the command name, which is in parentheses and may contain spaces.
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .is_some_and(|state| state != "Z" && state != "X")
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            rustix::process::Pid::from_raw(pid)
                .is_some_and(|process| rustix::process::test_kill_process(process).is_ok())
        }
    }

    #[cfg(unix)]
    async fn ends_within(pid: i32, time: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + time;
        while is_running(pid) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    #[cfg(unix)]
    fn kill(pid: i32) {
        if let Some(process) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(process, rustix::process::Signal::KILL);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_program_has_the_grace_it_was_given_and_no_more() {
        // Asked to exit, the program works for a second, leaves a mark and exits on its own. Some
        // shells report that their `sleep` was terminated, which would end them here: nobody reads it.
        const SCRIPT: &str =
            "exec 2>/dev/null; trap 'sleep 1; echo finished > \"$1\"; exit 0' TERM; echo ready; while :; do sleep 0.05; done";
        let directory = tempfile::tempdir().unwrap();

        let patient = directory.path().join("patient");
        let mut request = supervised("/bin/sh", &["-c", SCRIPT, "sh", patient.to_str().unwrap()]);
        request.grace = std::time::Duration::from_secs(30);
        cancelled_when_ready(&mut request);
        assert_eq!(supervise(request).await.unwrap_err(), Stopped::Cancelled);
        assert_eq!(std::fs::read_to_string(&patient).unwrap(), "finished\n");

        let hasty = directory.path().join("hasty");
        let mut request = supervised("/bin/sh", &["-c", SCRIPT, "sh", hasty.to_str().unwrap()]);
        request.grace = std::time::Duration::from_millis(10);
        cancelled_when_ready(&mut request);
        assert_eq!(supervise(request).await.unwrap_err(), Stopped::Cancelled);
        // Killed with everything it started: the mark is not made later either.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!hasty.exists());

        // The same holds while the output is read to the end.
        let reading = directory.path().join("reading");
        let mut request = supervised("/bin/sh", &["-c", SCRIPT, "sh", reading.to_str().unwrap()]);
        request.grace = std::time::Duration::from_millis(10);
        request.read_while_stopping = true;
        cancelled_when_ready(&mut request);
        assert_eq!(supervise(request).await.unwrap_err(), Stopped::Cancelled);
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!reading.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_combined_limit_counts_both_streams_and_keeps_what_fits() {
        // Exactly the limit is not over it, and the output is whole.
        let mut within = supervised("/bin/sh", &["-c", "printf 1234; printf 5678 >&2"]);
        within.combined_limit = Some(CombinedLimit::Stop(8));
        let seen = collecting(&mut within);
        let output = supervise(within).await.unwrap();
        assert_eq!(
            (output.stdout.as_slice(), output.stderr.as_slice()),
            (&b"1234"[..], &b"5678"[..])
        );
        assert_eq!(seen.lock().unwrap().len(), 8);

        // The stream that crosses it is named, and its read is cut at the limit.
        let mut over = supervised(
            "/bin/sh",
            &["-c", "printf 12345; sleep 0.3; printf 67890 >&2; sleep 30"],
        );
        over.combined_limit = Some(CombinedLimit::Stop(8));
        let seen = collecting(&mut over);
        assert_eq!(
            supervise(over).await.unwrap_err(),
            Stopped::OutputLimit(crate::error::OutputStream::Stderr)
        );
        assert_eq!(*seen.lock().unwrap(), "12345678");

        // A program that crosses the limit and exits at once is reported like one that was stopped.
        let mut brief = supervised("/bin/sh", &["-c", "printf 123456789; exit 3"]);
        brief.combined_limit = Some(CombinedLimit::Stop(8));
        let seen = collecting(&mut brief);
        assert_eq!(
            supervise(brief).await.unwrap_err(),
            Stopped::OutputLimit(crate::error::OutputStream::Stdout)
        );
        assert_eq!(*seen.lock().unwrap(), "12345678");

        // The limit is in bytes: a character it cuts in half is incomplete text at the end of what
        // was kept, once the stream has been read to its end.
        for (drop_incomplete_text, kept) in [(false, "ab\u{fffd}"), (true, "ab")] {
            let mut cut = supervised("/bin/sh", &["-c", "printf 'ab\\303\\251c'"]);
            cut.combined_limit = Some(CombinedLimit::Stop(3));
            cut.read_while_stopping = true;
            cut.drop_incomplete_text = drop_incomplete_text;
            let seen = collecting(&mut cut);
            assert_eq!(
                supervise(cut).await.unwrap_err(),
                Stopped::OutputLimit(crate::error::OutputStream::Stdout)
            );
            assert_eq!(*seen.lock().unwrap(), kept);
        }

        // Beyond a limit that discards, the program goes on and ends as it wants to.
        let mut working = supervised(
            "/bin/sh",
            &[
                "-c",
                "printf 12345; head -c 300000 /dev/zero; sleep 0.2; printf x >&2; exit 3",
            ],
        );
        working.combined_limit = Some(CombinedLimit::Discard(4));
        let seen = collecting(&mut working);
        let output = supervise(working).await.unwrap();
        assert_eq!((output.exit_code, output.output_cut), (Some(3), true));
        assert_eq!((output.stdout.as_slice(), output.stderr.len()), (&b"1234"[..], 0));
        assert_eq!(*seen.lock().unwrap(), "1234");
        let mut quiet = supervised("/bin/sh", &["-c", "printf 1234"]);
        quiet.combined_limit = Some(CombinedLimit::Discard(4));
        assert!(!supervise(quiet).await.unwrap().output_cut);

        // Discarded output is not counted, and the limit of one stream still holds on its own.
        let mut discarded = supervised("/bin/sh", &["-c", "printf 123456789; printf err >&2"]);
        discarded.combined_limit = Some(CombinedLimit::Stop(8));
        discarded.discard_stdout = true;
        assert_eq!(supervise(discarded).await.unwrap().stderr, b"err");
        let mut narrow = supervised("/bin/sh", &["-c", "printf 12345; sleep 30"]);
        narrow.combined_limit = Some(CombinedLimit::Stop(8));
        narrow.stdout_limit = 4;
        let seen = collecting(&mut narrow);
        assert_eq!(
            supervise(narrow).await.unwrap_err(),
            Stopped::OutputLimit(crate::error::OutputStream::Stdout)
        );
        assert_eq!(*seen.lock().unwrap(), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_of_a_program_that_is_being_stopped_is_read_only_when_asked_for() {
        // Some shells report on standard error that their `sleep` was terminated.
        const SCRIPT: &str =
            "exec 3>&2 2>/dev/null; trap 'echo leaving; sleep 0.2; echo bye >&3; exit 0' TERM; echo ready; while :; do sleep 0.05; done";
        let mut closing = supervised("/bin/sh", &["-c", SCRIPT]);
        let seen = cancelled_when_ready(&mut closing);
        assert_eq!(supervise(closing).await.unwrap_err(), Stopped::Cancelled);
        assert_eq!(*seen.lock().unwrap(), "ready\n");

        let mut reading = supervised("/bin/sh", &["-c", SCRIPT]);
        reading.read_while_stopping = true;
        let seen = cancelled_when_ready(&mut reading);
        assert_eq!(supervise(reading).await.unwrap_err(), Stopped::Cancelled);
        assert_eq!(*seen.lock().unwrap(), "ready\nleaving\nbye\n");

        // The first reason to stop stays the reason, whatever is read afterwards.
        let mut noisy = supervised(
            "/bin/sh",
            &[
                "-c",
                "exec 2>/dev/null; trap 'printf 123456789; exit 0' TERM; echo ready; while :; do sleep 0.05; done",
            ],
        );
        noisy.read_while_stopping = true;
        noisy.combined_limit = Some(CombinedLimit::Stop(10));
        let seen = cancelled_when_ready(&mut noisy);
        assert_eq!(supervise(noisy).await.unwrap_err(), Stopped::Cancelled);
        assert_eq!(*seen.lock().unwrap(), "ready\n1234");

        // A program that ignores the request is read until it is killed.
        let mut stubborn = supervised(
            "/bin/sh",
            &[
                "-c",
                "exec 2>/dev/null; trap 'echo ignored' TERM; echo ready; while :; do sleep 0.05; done",
            ],
        );
        stubborn.read_while_stopping = true;
        stubborn.grace = std::time::Duration::from_millis(300);
        let seen = cancelled_when_ready(&mut stubborn);
        assert_eq!(supervise(stubborn).await.unwrap_err(), Stopped::Cancelled);
        assert_eq!(*seen.lock().unwrap(), "ready\nignored\n");
    }

    /// A process that left the group keeps the streams open after everything else was killed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reading_ends_although_a_process_outside_the_group_holds_the_output() {
        if find_program("setsid").await.is_none() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("holder");
        let mut request = supervised(
            "/bin/sh",
            &[
                "-c",
                "setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' sh \"$1\" & while [ ! -s \"$1\" ]; do sleep 0.05; done; echo ready; sleep 60",
                "sh",
                marker.to_str().unwrap(),
            ],
        );
        request.read_while_stopping = true;
        request.grace = std::time::Duration::from_millis(100);
        let seen = cancelled_when_ready(&mut request);
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(30), supervise(request)).await;
        let holder: i32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
        let held = is_running(holder);
        kill(holder);
        assert_eq!(stopped.expect("the call returns").unwrap_err(), Stopped::Cancelled);
        assert!(held, "the process holding the output had not ended");
        assert_eq!(*seen.lock().unwrap(), "ready\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_program_left_in_the_background_ends_with_it_only_when_asked_for() {
        const SCRIPT: &str = "sleep 60 </dev/null >/dev/null 2>&1 & printf '%s' \"$!\"";
        let left = supervise(supervised("/bin/sh", &["-c", SCRIPT])).await.unwrap();
        let pid: i32 = String::from_utf8(left.stdout).unwrap().parse().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let running = is_running(pid);
        kill(pid);
        assert!(running, "the background process was ended");

        let mut tidy = supervised("/bin/sh", &["-c", SCRIPT]);
        tidy.end_group_after_exit = true;
        let ended = supervise(tidy).await.unwrap();
        assert_eq!(ended.exit_code, Some(0));
        let pid: i32 = String::from_utf8(ended.stdout).unwrap().parse().unwrap();
        let gone = ends_within(pid, std::time::Duration::from_secs(10)).await;
        kill(pid);
        assert!(gone, "the background process is still running");

        // A program that failed is tidied up after as well, and its status is still its own.
        let mut failing = supervised("/bin/sh", &["-c", &format!("{SCRIPT}; exit 4")]);
        failing.end_group_after_exit = true;
        let ended = supervise(failing).await.unwrap();
        assert_eq!(ended.exit_code, Some(4));
        let pid: i32 = String::from_utf8(ended.stdout).unwrap().parse().unwrap();
        let gone = ends_within(pid, std::time::Duration::from_secs(10)).await;
        kill(pid);
        assert!(gone, "the background process is still running");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_incomplete_character_at_the_end_is_replaced_or_dropped() {
        for (drop_incomplete_text, text) in [(false, "a\u{fffd}"), (true, "a")] {
            let mut request = supervised("/bin/sh", &["-c", "printf 'a\\342\\202'; printf 'b\\303' >&2"]);
            request.drop_incomplete_text = drop_incomplete_text;
            let seen = std::sync::Arc::new(std::sync::Mutex::new((String::new(), String::new())));
            let (out, err) = (std::sync::Arc::clone(&seen), std::sync::Arc::clone(&seen));
            request.on_stdout = Some(std::sync::Arc::new(move |text: &str| {
                out.lock().unwrap().0.push_str(text)
            }));
            request.on_stderr = Some(std::sync::Arc::new(move |text: &str| {
                err.lock().unwrap().1.push_str(text)
            }));
            let output = supervise(request).await.unwrap();
            // The bytes themselves are returned as they were written.
            assert_eq!(output.stdout, b"a\xe2\x82");
            assert_eq!(output.stderr, b"b\xc3");
            let seen = seen.lock().unwrap();
            assert_eq!(seen.0, text);
            assert_eq!(seen.1, text.replace('a', "b"));
        }
    }

    #[test]
    fn decodes_text_split_across_chunks() {
        let mut stream = Utf8Stream::default();
        let euro = "€".as_bytes();
        assert_eq!(stream.push(&[b'a', euro[0]]), "a");
        assert_eq!(stream.push(&euro[1..]), "€");
        assert_eq!(stream.push(&[0xff, b'b']), "\u{fffd}b");
        assert_eq!(stream.push(&euro[..2]), "");
        assert_eq!(stream.finish(), "\u{fffd}");
    }
}
