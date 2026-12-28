//! A disposable repository with its own GnuPG home and signing key.
//!
//! Every GnuPG and Git process started here receives a `GNUPGHOME` inside the fixture's temporary
//! directory, so the developer's keyring, agent and Git configuration are never read or changed.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::error::Result;
use crate::git::{CommandResult, Environment, GitRun, GitRunner, GitRunnerOptions, RunOptions};
use crate::process::{find_program_in, supervise, Supervised, STOP_GRACE};
use crate::testing::{isolated_environment, temporary_root};

/// The passphrase of a protected fixture key. It protects nothing outside the fixture.
const PASSPHRASE: &str = "synthetic-p10-passphrase";

/// Answers the agent's passphrase request from files in the fixture's GnuPG home: `pinentry-mode`
/// selects `accept`, `cancel` or `wait`, and `pinentry-started` records that the agent asked.
#[cfg(unix)]
const PINENTRY: &str = r#"#!/bin/sh
# Only installed in an isolated fixture GNUPGHOME. No application passphrase entry is introduced.
directory="${GNUPGHOME:-$(dirname "$0")}"
printf 'OK Fixture pinentry\n'
while IFS= read -r line; do
  case "$line" in
    GETPIN)
      printf 'started' > "$directory/pinentry-started"
      mode=$(cat "$directory/pinentry-mode")
      case "$mode" in
        wait) ;;
        cancel) printf 'ERR 83886179 Operation cancelled\n' ;;
        *)
          pin=$(cat "$directory/fixture-passphrase")
          printf 'D %s\nOK\n' "$pin"
          ;;
      esac
      ;;
    BYE)
      printf 'OK\n'
      exit 0
      ;;
    'GETINFO pid'*) printf 'D %s\nOK\n' "$$" ;;
    *) printf 'OK\n' ;;
  esac
done
"#;

/// Runs a program without input or output and reports whether it exited successfully in time.
fn succeeds(program: &str, args: &[&OsStr], environment: Option<&Environment>, limit: Duration) -> bool {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(environment) = environment {
        command.env_clear().envs(environment.iter());
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether GnuPG and its configuration tool can be started. Signing tests skip themselves without them.
pub(crate) fn gpg_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let version = [OsStr::new("--version")];
        let limit = Duration::from_secs(5);
        succeeds("gpg", &version, None, limit) && succeeds("gpgconf", &version, None, limit)
    })
}

/// The form of a GnuPG home that the installed GnuPG understands in its environment.
#[cfg(not(windows))]
pub(crate) fn gpg_home(path: &Path) -> OsString {
    path.as_os_str().to_owned()
}

/// MSYS GnuPG interprets environment paths itself; native Gpg4win takes Windows paths.
#[cfg(windows)]
pub(crate) fn gpg_home(path: &Path) -> OsString {
    static MSYS: OnceLock<bool> = OnceLock::new();
    let msys = *MSYS.get_or_init(|| {
        std::env::var_os("PATH")
            .map(|search| std::env::split_paths(&search).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .find(|directory| directory.join("gpg.exe").is_file())
            .is_some_and(|directory| directory.join("msys-2.0.dll").exists())
    });
    let forward = path.to_string_lossy().replace('\\', "/");
    let bytes = forward.as_bytes();
    if msys && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        OsString::from(format!("/{}{}", forward[..1].to_ascii_lowercase(), &forward[2..]))
    } else {
        OsString::from(forward)
    }
}

/// Stops the GnuPG daemons that serve `home` and removes their socket directory. The home is named
/// explicitly, so daemons of any other home keep running.
pub(crate) fn stop_daemons(home: &Path, environment: &Environment) {
    let home = gpg_home(home);
    let limit = Duration::from_secs(5);
    for action in [&["--kill", "all"][..], &["--remove-socketdir"][..]] {
        let mut args = vec![OsStr::new("--homedir"), home.as_os_str()];
        args.extend(action.iter().map(OsStr::new));
        succeeds("gpgconf", &args, Some(environment), limit);
    }
}

/// A repository on `main` with one unsigned commit, whose `user.signingkey` is a freshly generated
/// key in a private GnuPG home.
pub(crate) struct SigningFixture {
    /// Owns the directory tree; dropping the fixture stops its agent and removes everything.
    root: TempDir,
    pub cwd: PathBuf,
    pub gnupg: PathBuf,
    /// The environment of every process of the fixture: isolated Git configuration and GnuPG home.
    pub environment: Environment,
    pub runner: Arc<GitRunner>,
    pub fingerprint: String,
    pub repository_id: String,
}

impl SigningFixture {
    /// A fixture whose key has no passphrase, or `None` when GnuPG is not installed.
    pub(crate) async fn create() -> Option<Self> {
        Self::build(false).await
    }

    /// A fixture whose key is protected by a passphrase that only the agent's pinentry supplies.
    /// The pinentry is a shell script, so this exists on POSIX systems only.
    #[cfg(unix)]
    pub(crate) async fn create_protected() -> Option<Self> {
        Self::build(true).await
    }

    async fn build(protected: bool) -> Option<Self> {
        if !gpg_available() {
            eprintln!("skipped: GnuPG (gpg and gpgconf) is not available");
            return None;
        }
        // All agent sockets must fit Darwin's 104-byte sockaddr_un, including the longest suffix.
        let temporary = temporary_root();
        let socket_template = temporary
            .join("workbench-signing-XXXXXX")
            .join("gnupg")
            .join("S.gpg-agent.browser");
        let parent = if !cfg!(windows) && socket_template.as_os_str().len() >= 104 {
            crate::process::canonicalize_blocking("/tmp").expect("a canonical /tmp")
        } else {
            temporary.to_owned()
        };
        let root = tempfile::Builder::new()
            .prefix("workbench-signing-")
            .tempdir_in(parent)
            .expect("a temporary directory");
        let cwd = root.path().join("repo");
        let gnupg = root.path().join("gnupg");
        let mut environment = isolated_environment();
        environment.set("GNUPGHOME", gpg_home(&gnupg));
        environment.set("GIT_CONFIG_GLOBAL", root.path().join("global-config").into_os_string());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        let runner = Arc::new(GitRunner::new(GitRunnerOptions {
            environment: Some(environment.clone()),
            ..GitRunnerOptions::default()
        }));
        std::fs::create_dir(&cwd).expect("a repository directory");
        create_private_directory(&gnupg);
        // From here on the fixture owns a GnuPG home: dropping it stops whatever was started.
        let mut fixture = Self {
            root,
            cwd,
            gnupg,
            environment,
            runner,
            fingerprint: String::new(),
            repository_id: format!("repo-{}", "f".repeat(64)),
        };
        if protected {
            fixture.install_pinentry();
        }
        fixture
            .gpg(
                "key generation",
                &[
                    "--batch",
                    "--pinentry-mode",
                    "loopback",
                    "--passphrase-fd",
                    "0",
                    "--quick-generate-key",
                    "Workbench Test <signing@example.test>",
                    "ed25519",
                    "sign",
                    "0",
                ],
                Some(if protected {
                    format!("{PASSPHRASE}\n")
                } else {
                    "\n".to_owned()
                }),
            )
            .await;
        let keys = fixture
            .gpg("key listing", &["--batch", "--with-colons", "--list-secret-keys"], None)
            .await;
        fixture.fingerprint = keys
            .split('\n')
            .find(|line| line.starts_with("fpr:"))
            .and_then(|line| line.split(':').nth(9))
            .filter(|fingerprint| !fingerprint.is_empty())
            .expect("Fixture key was not generated.")
            .to_owned();
        fixture.run(&["init", "-q", "-b", "main"]).await;
        fixture.run(&["config", "user.name", "Workbench Test"]).await;
        fixture.run(&["config", "user.email", "signing@example.test"]).await;
        let fingerprint = fixture.fingerprint.clone();
        fixture.run(&["config", "user.signingkey", &fingerprint]).await;
        fixture
            .run(&["commit", "--allow-empty", "--no-gpg-sign", "-qm", "Unsigned baseline"])
            .await;
        Some(fixture)
    }

    #[cfg(unix)]
    fn install_pinentry(&self) {
        use std::os::unix::fs::PermissionsExt;

        let program = self.gnupg.join("pinentry.sh");
        std::fs::write(&program, PINENTRY).expect("a writable pinentry");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).expect("an executable pinentry");
        std::fs::write(
            self.gnupg.join("gpg-agent.conf"),
            format!(
                "pinentry-program {}\ndefault-cache-ttl 0\nmax-cache-ttl 0\n",
                program.display()
            ),
        )
        .expect("a writable agent configuration");
        self.set_pinentry_mode("accept");
        let passphrase = self.gnupg.join("fixture-passphrase");
        std::fs::write(&passphrase, PASSPHRASE).expect("a writable passphrase file");
        std::fs::set_permissions(&passphrase, std::fs::Permissions::from_mode(0o600))
            .expect("a private passphrase file");
    }

    #[cfg(not(unix))]
    fn install_pinentry(&self) {
        panic!("the fixture pinentry is a POSIX shell script");
    }

    /// Selects how the fixture pinentry answers the next request: `accept`, `cancel` or `wait`.
    pub(crate) fn set_pinentry_mode(&self, mode: &str) {
        std::fs::write(self.gnupg.join("pinentry-mode"), mode).expect("a writable pinentry mode");
    }

    /// Whether the agent has asked the fixture pinentry for the passphrase.
    pub(crate) fn pinentry_started(&self) -> bool {
        std::fs::read_to_string(self.gnupg.join("pinentry-started")).is_ok_and(|content| content == "started")
    }

    /// Stops the fixture's agent, so that the next signature needs the passphrase again.
    pub(crate) fn kill_agent(&self) {
        let home = gpg_home(&self.gnupg);
        succeeds(
            "gpgconf",
            &[
                OsStr::new("--homedir"),
                home.as_os_str(),
                OsStr::new("--kill"),
                OsStr::new("gpg-agent"),
            ],
            Some(&self.environment),
            Duration::from_secs(5),
        );
    }

    /// The fixture's temporary directory, the parent of the repository and the GnuPG home.
    pub(crate) fn root(&self) -> &Path {
        self.root.path()
    }

    async fn gpg(&self, phase: &str, args: &[&str], input: Option<String>) -> String {
        let program = find_program_in("gpg", self.environment.get("PATH").map(OsString::as_os_str))
            .await
            .expect("gpg on the search path");
        let output = supervise(Supervised {
            program,
            args: args.iter().map(|value| (*value).to_owned()).collect(),
            cwd: self.root.path().to_owned(),
            env: self.environment.clone().into_pairs(),
            stdin: input.map(String::into_bytes),
            timeout: Duration::from_secs(15),
            stdout_limit: 64 * 1024,
            stderr_limit: 64 * 1024,
            discard_stdout: false,
            cancel: None,
            on_stdout: None,
            on_stderr: None,
            grace: STOP_GRACE,
            combined_limit: None,
            read_while_stopping: false,
            end_group_after_exit: false,
            drop_incomplete_text: false,
        })
        .await;
        match output {
            Ok(output) if output.exit_code == Some(0) => String::from_utf8_lossy(&output.stdout).into_owned(),
            Ok(output) => panic!(
                "GPG fixture {phase} failed with status {:?}:\n{}",
                output.exit_code,
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(stopped) => panic!("GPG fixture {phase} failed: {stopped:?}"),
        }
    }

    /// Runs Git in the repository and returns its trimmed standard output. Panics with Git's
    /// diagnostics when the command fails.
    pub(crate) async fn run(&self, args: &[&str]) -> String {
        self.run_in(&self.cwd, args).await
    }

    /// Like [`SigningFixture::run`], in another directory (a linked worktree).
    pub(crate) async fn run_in(&self, directory: &Path, args: &[&str]) -> String {
        match self.try_run_in(directory, args, None).await {
            Ok(result) => result.text().trim().to_owned(),
            Err(error) => {
                let detail = error
                    .git_command()
                    .map(|command| command.stderr.clone())
                    .unwrap_or_else(|| error.to_string());
                panic!("git {args:?} failed in {}: {detail}", directory.display())
            }
        }
    }

    /// Runs Git in the repository with optional standard input and returns the raw outcome.
    pub(crate) async fn try_run(&self, args: &[&str], stdin: Option<Vec<u8>>) -> Result<CommandResult> {
        self.try_run_in(&self.cwd, args, stdin).await
    }

    async fn try_run_in(&self, directory: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<CommandResult> {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        let mut options = RunOptions::new(directory);
        if let Some(stdin) = stdin {
            options = options.stdin(stdin);
        }
        self.runner.run(&args, options).await
    }
}

impl Drop for SigningFixture {
    fn drop(&mut self) {
        stop_daemons(&self.gnupg, &self.environment);
    }
}

#[cfg(unix)]
fn create_private_directory(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .expect("a private directory");
}

#[cfg(not(unix))]
fn create_private_directory(path: &Path) {
    std::fs::create_dir(path).expect("a private directory");
}

/// A private, empty GnuPG home inside a fixture: a keyring that knows no key.
pub(crate) fn create_empty_gnupg_home(path: &Path) {
    create_private_directory(path);
}
