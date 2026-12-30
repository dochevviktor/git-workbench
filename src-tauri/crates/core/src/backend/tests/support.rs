//! What the session core's tests share: failure assertions and runners that observe or hold Git.

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::Notify;

use crate::error::{BackendError, Error, ErrorCode, Result};
use crate::git::{CommandResult, GitRun, GitVersion, RunOptions};
use crate::testing::{temporary_directory, test_runner};

/// The expected failure of `result`, which must have `code`.
#[track_caller]
pub(super) fn failure<T: Debug>(result: Result<T>, code: ErrorCode) -> BackendError {
    match result {
        Ok(value) => panic!("expected {code:?}, got {value:?}"),
        Err(error) => match error.as_expected() {
            Some(expected) if expected.code == code => expected.clone(),
            _ => panic!("expected {code:?}, got {error:?}"),
        },
    }
}

/// The failure of a routed request, which must have `code`.
#[track_caller]
pub(super) fn refused<T: Debug>(result: std::result::Result<T, BackendError>, code: ErrorCode) -> BackendError {
    match result {
        Ok(value) => panic!("expected {code:?}, got {value:?}"),
        Err(error) if error.code == code => error,
        Err(error) => panic!("expected {code:?}, got {error:?}"),
    }
}

pub(super) fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A new directory below a new temporary root. The root is removed with the returned guard.
pub(super) fn directory(name: &str) -> (tempfile::TempDir, PathBuf) {
    let root = temporary_directory("git-workbench-backend-");
    let path = root.path().join(name);
    std::fs::create_dir_all(&path).expect("a fixture directory");
    (root, path)
}

/// Renames a folder nothing uses any more. A process that was just stopped keeps its folder on
/// Windows for a moment after its end was reported.
pub(super) async fn move_folder(from: &Path, to: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return,
            Err(error) if cfg!(windows) && std::time::Instant::now() < deadline => {
                assert_eq!(error.raw_os_error(), Some(32), "{error}");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => panic!("{} cannot be moved: {error}", from.display()),
        }
    }
}

/// Whether Git is asked for `word` anywhere in its arguments.
fn names(args: &[String], word: &str) -> bool {
    args.iter().any(|argument| argument == word)
}

/// The installed Git, with every command recorded and, when armed, one command held until the
/// test lets it go.
pub(super) struct Probe {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Vec<String>>>,
    held_word: Mutex<Option<String>>,
    /// Signalled when the held command has arrived.
    pub(super) entered: Notify,
    /// Lets the held command go.
    pub(super) release: Notify,
}

impl Probe {
    pub(super) fn new() -> Arc<Self> {
        Self::over(test_runner())
    }

    pub(super) fn over(inner: Arc<dyn GitRun>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            calls: Mutex::new(Vec::new()),
            held_word: Mutex::new(None),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }

    /// Holds the next command that names `word` until [`Probe::release`] is notified.
    pub(super) fn hold_next(&self, word: &str) {
        *self.held_word.lock().unwrap() = Some(word.to_owned());
    }

    pub(super) fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
}

#[async_trait]
impl GitRun for Probe {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        let held = {
            let mut word = self.held_word.lock().unwrap();
            let held = word.as_deref().is_some_and(|word| names(args, word));
            if held {
                *word = None;
            }
            held
        };
        if held {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

/// Two runners behind one: the first until [`Switch::flip`] is called, the second from then on.
pub(super) struct Switch {
    first: Arc<dyn GitRun>,
    second: Arc<dyn GitRun>,
    flipped: AtomicBool,
}

impl Switch {
    pub(super) fn new(first: Arc<dyn GitRun>, second: Arc<dyn GitRun>) -> Arc<Self> {
        Arc::new(Self {
            first,
            second,
            flipped: AtomicBool::new(false),
        })
    }

    pub(super) fn flip(&self) {
        self.flipped.store(true, Ordering::SeqCst);
    }

    fn current(&self) -> &Arc<dyn GitRun> {
        if self.flipped.load(Ordering::SeqCst) {
            &self.second
        } else {
            &self.first
        }
    }
}

#[async_trait]
impl GitRun for Switch {
    fn executable(&self) -> String {
        self.current().executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.current().run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.current().version().await
    }
}

/// A Git that reports `version` and must never be run.
pub(super) struct Unsupported {
    pub(super) version: &'static str,
}

#[async_trait]
impl GitRun for Unsupported {
    fn executable(&self) -> String {
        "/fixture/git".to_owned()
    }

    async fn run(&self, _args: &[String], _options: RunOptions) -> Result<CommandResult> {
        Err(Error::internal("Unsupported Git must not run"))
    }

    async fn version(&self) -> Result<GitVersion> {
        Ok(GitVersion {
            executable: "/fixture/git".to_owned(),
            version: self.version.to_owned(),
        })
    }
}
