//! Tests of the custom command service.
//!
//! Commands run in temporary repositories and are small shell scripts. A script that is a file is
//! started as `/bin/sh <file>`, never executed directly: a test binary forks in many threads, and a
//! file that was just written cannot be executed while another thread's child still holds it open.

use std::path::Path;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::*;
use crate::dto::{
    FailureReason, OperationKind, OperationSource, OperationStatus, RepositoryHead, RepositoryOperation,
    RepositoryWorkingTree,
};
use crate::error::{BackendError, ErrorCode};
use crate::git::GitRun;
use crate::operations::{OperationDescriptor, OperationRegistry};
use crate::shell::Shell;
use crate::stores::custom_commands::{CustomCommand, CustomDefinition, CustomSave};
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, test_runner, FakeShell, TempRepo};

/// Long enough for a loaded machine, short enough that a command which hangs fails its test.
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Separates the values a fixture script prints. No test value contains it.
const SEPARATOR: char = '\u{1e}';

/// Prints how many arguments it received, then each one after a separator.
const ARGUMENTS: &str = "printf '%s' \"$#\"\nfor argument in \"$@\"; do printf '\\036%s' \"$argument\"; done\n";

/// Starts a child that ignores SIGTERM and records its process ID, then waits to be told to stop.
const TREE: &str = "/bin/sh -c 'trap \"\" TERM; echo $$ > \"$1\"; while :; do sleep 1; done' child \"$1\" </dev/null >/dev/null 2>&1 &\ntrap 'exit 0' TERM\nwhile :; do sleep 1; done\n";

fn expected(error: Error) -> BackendError {
    match error.as_expected() {
        Some(failure) => failure.clone(),
        None => panic!("an expected failure, not {error:?}"),
    }
}

fn invalid_request(message: &str) -> BackendError {
    BackendError::new(ErrorCode::InvalidRequest, message)
}

fn stale(message: &str) -> BackendError {
    BackendError::new(ErrorCode::StaleSnapshot, message)
}

fn bash(script: &str) -> CustomAction {
    CustomAction::Bash {
        script: script.to_owned(),
    }
}

fn process(executable: &str, args: &[&str]) -> CustomAction {
    CustomAction::Process {
        executable: executable.to_owned(),
        args: args.iter().map(|argument| (*argument).to_owned()).collect(),
    }
}

fn url(url: &str) -> CustomAction {
    CustomAction::Url { url: url.to_owned() }
}

fn variables(pairs: &[(&str, &str)]) -> CustomVariables {
    pairs.iter().copied().collect()
}

fn definition(target: CustomTarget, action: CustomAction) -> CustomDefinition {
    CustomDefinition {
        wait_for_exit: None,
        show_output: None,
        name: "Test command".to_owned(),
        target,
        action,
        fields: Vec::new(),
    }
}

fn field(kind: CustomFieldKind, label: &str, required: bool) -> CustomField {
    CustomField {
        label: label.to_owned(),
        kind,
        required,
        initial: String::new(),
    }
}

/// A command that only reads: the branch line of `git status` and the abbreviated `HEAD`. Git is
/// kept away from the developer's settings.
fn status_definition() -> CustomDefinition {
    CustomDefinition {
        name: "Read-only status".to_owned(),
        ..definition(
            CustomTarget::Repository,
            bash("export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1\ngit status --short --branch\ngit rev-parse --short HEAD"),
        )
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn write_script(directory: &Path, name: &str, body: &str) -> String {
    let path = directory.join(name);
    std::fs::write(&path, body).unwrap();
    text(&path)
}

/// A preview as the service would hand it to a run, for tests of the run alone.
fn preview_in(cwd: &Path, action: CustomAction, values: &[(&str, &str)]) -> CustomPreview {
    CustomPreview {
        wait_for_exit: None,
        show_output: None,
        token: uuid::Uuid::new_v4().to_string(),
        name: "Test".to_owned(),
        cwd: text(cwd),
        action,
        variables: variables(values),
    }
}

/// What `ARGUMENTS` printed, checked against the count it reported.
fn arguments_seen(output: &str) -> Vec<String> {
    let mut parts = output.split(SEPARATOR);
    let count: usize = parts.next().unwrap().parse().expect("an argument count");
    let seen: Vec<String> = parts.map(str::to_owned).collect();
    assert_eq!(seen.len(), count);
    seen
}

async fn eventually<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1500 {
        if let Some(value) = probe() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the expected state was not reached in time");
}

/// `Z` for a process that has ended and waits to be reaped, `gone` for one that no longer exists.
#[cfg(unix)]
fn process_state(pid: i32) -> String {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // The state follows the command name, which is in parentheses and may contain spaces.
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("unknown")
                .to_owned(),
            Err(_) => "gone".to_owned(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let alive = rustix::process::Pid::from_raw(pid)
            .is_some_and(|process| rustix::process::test_kill_process(process).is_ok());
        if alive { "running" } else { "gone" }.to_owned()
    }
}

/// One run of a command as an operation, the way the facade starts it.
struct Running {
    registry: OperationRegistry,
    operation: RepositoryOperation,
    outcome: oneshot::Receiver<Result<OperationOutcome>>,
    published: Arc<Mutex<Vec<RepositoryOperation>>>,
}

impl Running {
    fn cancel(&self) {
        self.registry.cancel(1, &self.operation.id);
    }

    /// What `run_custom_command` returned, and the finished operation record.
    async fn result(self) -> (Result<OperationOutcome>, RepositoryOperation) {
        let outcome = self.outcome.await.expect("the run reports its result");
        self.registry.settled().await;
        let record = self.registry.get(&self.operation.id).expect("the operation is kept");
        (outcome, record)
    }

    async fn finish(self) -> (OperationOutcome, RepositoryOperation) {
        let (outcome, record) = self.result().await;
        (outcome.expect("the run has an outcome"), record)
    }
}

fn start_opening<Open, Opening>(preview: &CustomPreview, timeout: Duration, open_url: Open) -> Running
where
    Open: FnOnce(String) -> Opening + Send + 'static,
    Opening: Future<Output = Result<()>> + Send + 'static,
{
    start_inheriting(preview, timeout, open_url, None)
}

/// Like [`start_opening`], with the variables the command inherits in place of this process's own.
fn start_inheriting<Open, Opening>(
    preview: &CustomPreview,
    timeout: Duration,
    open_url: Open,
    inherited: Option<Vec<(String, OsString)>>,
) -> Running
where
    Open: FnOnce(String) -> Opening + Send + 'static,
    Opening: Future<Output = Result<()>> + Send + 'static,
{
    let registry = OperationRegistry::default();
    let published = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&published);
    registry.subscribe(Arc::new(move |_, operation| {
        sink.lock().unwrap().push(operation.clone())
    }));
    let (report, outcome) = oneshot::channel();
    let preview = preview.clone();
    let operation = registry
        .start(
            OperationDescriptor {
                owner_id: 1,
                repository_id: format!("repo-{}", "a".repeat(64)),
                kind: OperationKind::CustomCommand,
                source: OperationSource::User,
                title: "Custom command".to_owned(),
                command: String::new(),
            },
            move |handle| async move {
                let result = match inherited {
                    Some(inherited) => run_in_environment(&preview, &handle, open_url, timeout, inherited).await,
                    None => run_custom_command_within(&preview, &handle, open_url, timeout).await,
                };
                let reported = match &result {
                    Ok(outcome) => Ok(outcome.clone()),
                    Err(error) => Err(Error::unavailable(error.to_string())),
                };
                let _ = report.send(result);
                reported
            },
        )
        .unwrap();
    Running {
        registry,
        operation,
        outcome,
        published,
    }
}

fn start(preview: &CustomPreview, timeout: Duration) -> Running {
    start_opening(preview, timeout, |url| async move {
        panic!("this command must not open {url}")
    })
}

async fn run(preview: &CustomPreview) -> OperationOutcome {
    start(preview, TEST_TIMEOUT).finish().await.0
}

/// What a script or a program is refused with for a name that begins with a dash.
fn option_like(value: &str) -> BackendError {
    invalid_request(&format!(
        "'{value}' begins with a dash, so a command could read it as an option. Custom commands are not run on such a name."
    ))
}

/// A run that inherits `inherited` in place of this process's own variables and opens nothing.
fn start_in(preview: &CustomPreview, inherited: Vec<(String, OsString)>) -> Running {
    start_inheriting(
        preview,
        TEST_TIMEOUT,
        |url| async move { panic!("this command must not open {url}") },
        Some(inherited),
    )
}

/// Ends a process a test started on its own, should the test not get to see it end.
#[cfg(unix)]
struct Ended(Option<i32>);

#[cfg(unix)]
impl Ended {
    /// The process was seen to end: its number is not this test's to signal any more.
    fn forget(mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for Ended {
    fn drop(&mut self) {
        if let Some(process) = self.0.and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process(process, rustix::process::Signal::KILL);
        }
    }
}

/// A repository with one commit, in a directory whose name is hostile to a shell.
async fn hostile_repository() -> TempRepo {
    let root = temporary_directory("git-workbench-commands-");
    let path = root.path().join("Café '$() ; repository");
    std::fs::create_dir(&path).unwrap();
    let repository = TempRepo {
        root,
        path,
        runner: test_runner(),
    };
    repository.git(&["init", "--quiet", "--initial-branch=main"]).await;
    repository.git(&["config", "user.name", "Test Author"]).await;
    repository.git(&["config", "user.email", "author@example.test"]).await;
    repository.commit_file("value.txt", "fixture\n", "Baseline").await;
    repository
}

/// The repository as the facade describes it to the service, read again on every call.
async fn summary_of(repository: &TempRepo) -> RepositorySummary {
    let path = text(&repository.path);
    let branch = repository
        .try_git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .ok()
        .map(|result| result.line());
    let commit = repository
        .try_git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .await
        .ok()
        .map(|result| result.line());
    let git_dir = text(&repository.git_dir());
    RepositorySummary {
        trusted: Some(true),
        id: format!("repo-{}", hex::encode(Sha256::digest(path.as_bytes()))),
        name: basename(&path).to_owned(),
        path: path.clone(),
        worktree_path: Some(path),
        git_dir: git_dir.clone(),
        common_dir: git_dir,
        bare: false,
        head: RepositoryHead::from_parts(branch, commit),
        working_tree: RepositoryWorkingTree::unknown(),
        reference_version: None,
    }
}

struct Fixture {
    repository: TempRepo,
    store: Arc<CustomCommandStore>,
    service: CustomCommandService,
    /// The time the service reads; tests move it forward.
    now: Arc<Mutex<OffsetDateTime>>,
    /// The saved "Read-only status" command.
    command: CustomCommand,
}

impl Fixture {
    async fn summary(&self) -> RepositorySummary {
        summary_of(&self.repository).await
    }

    /// A directory beside the repository, for scripts and markers.
    fn tools(&self) -> &Path {
        self.repository.root.path()
    }

    async fn save(&self, definition: CustomDefinition) -> CustomCommand {
        let saved = self
            .store
            .save(CustomSave {
                id: None,
                revision: None,
                definition,
                enabled: true,
            })
            .await
            .unwrap();
        saved.last().unwrap().clone()
    }

    fn request(
        &self,
        summary: &RepositorySummary,
        command: &CustomCommand,
        target: CustomTarget,
        value: &str,
        inputs: &[&str],
    ) -> CustomPreviewRequest {
        CustomPreviewRequest {
            command_id: command.id.clone(),
            context: CustomContext {
                repository_id: summary.id.clone(),
                target,
                value: value.to_owned(),
            },
            inputs: inputs.iter().map(|input| (*input).to_owned()).collect(),
        }
    }

    /// A preview for window 1 of the repository as it is now.
    async fn preview(
        &self,
        command: &CustomCommand,
        target: CustomTarget,
        value: &str,
        inputs: &[&str],
    ) -> Result<CustomPreview> {
        let summary = self.summary().await;
        let request = self.request(&summary, command, target, value, inputs);
        self.service.preview(1, &summary, request).await
    }

    async fn context(&self, target: CustomTarget, value: &str) -> Result<CustomVariables> {
        let summary = self.summary().await;
        let context = CustomContext {
            repository_id: summary.id.clone(),
            target,
            value: value.to_owned(),
        };
        self.service.context(&summary, &context).await
    }

    fn advance(&self, duration: time::Duration) {
        *self.now.lock().unwrap() += duration;
    }
}

async fn fixture() -> Fixture {
    let repository = hostile_repository().await;
    let store = Arc::new(CustomCommandStore::new(
        repository
            .root
            .path()
            .join("profile")
            .join("recent.json.custom-commands"),
    ));
    let now = Arc::new(Mutex::new(OffsetDateTime::now_utc()));
    let clock: Clock = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().unwrap())
    };
    let service = CustomCommandService::with_clock(Arc::clone(&store), repository.runner.clone(), clock);
    let fixture = Fixture {
        repository,
        store,
        service,
        now,
        command: CustomCommand {
            wait_for_exit: None,
            show_output: None,
            name: String::new(),
            target: CustomTarget::Repository,
            action: bash("true"),
            fields: Vec::new(),
            id: String::new(),
            enabled: false,
            revision: String::new(),
        },
    };
    let command = fixture.save(status_definition()).await;
    Fixture { command, ..fixture }
}

fn selection(command: &CustomCommand) -> CustomSelection {
    CustomSelection {
        id: command.id.clone(),
        revision: command.revision.clone(),
    }
}

/// Values a hostile repository or a careless user can supply. None of them may become syntax, an
/// extra argument or a different URL.
fn hostile_values() -> Vec<String> {
    let mut values: Vec<String> = [
        "",
        " ",
        "a b",
        "  two  spaces  ",
        "'",
        "\"",
        "'\"'\"'",
        "`id`",
        "$(id)",
        "$(touch pwned)",
        "`touch pwned`",
        "'; touch pwned; '",
        "\"; touch pwned; \"",
        "; touch pwned",
        "&& touch pwned",
        "| touch pwned",
        "> pwned",
        "< /etc/passwd",
        "$HOME",
        "${HOME}",
        "${input:1}",
        "${missing}",
        "$GW_REPO_PATH",
        "$IFS",
        "a$IFS$9b",
        "$((1+1))",
        "<(id)",
        "{a,b}",
        "\n",
        "a\nb",
        "line one\nline two\n",
        "\r\n",
        "\t",
        "-",
        "--",
        "-rf",
        "-e",
        "-n",
        "-c",
        "--option=value",
        "--help",
        "-- ",
        "*",
        "?",
        "[a-z]*",
        "~",
        "~root",
        "!!",
        "!$",
        "#comment",
        "\\",
        "\\n",
        "a\\ b",
        "%s%n",
        "%",
        "Café 日本",
        "😀",
        "e\u{301}",
        "\u{202e}rtl",
        "\u{feff}",
        "\u{1b}[31mred",
        "\u{7f}",
        "\u{1}",
        "=x",
        ":",
        ".",
        "..",
        "/",
        "//",
        "/etc/passwd",
        "../../etc/passwd",
    ]
    .iter()
    .map(|value| (*value).to_owned())
    .collect();
    values.push("x".repeat(4096));
    values.push("é".repeat(4096));
    values.push("😀".repeat(2048));
    values
}

/// Undoes percent-encoding, to check an encoded value against what was put in.
fn percent_decoded(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let digits = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
            decoded.push(u8::from_str_radix(digits, 16).unwrap());
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap()
}

const INVALID: &str = "Enter a valid HTTP or HTTPS URL.";
const UNSUPPORTED: &str = "Only HTTP and HTTPS URLs without credentials are supported.";

/// Checks one expansion: the expanded action, or the message it is refused with.
#[track_caller]
fn assert_expands(action: &CustomAction, values: &CustomVariables, result: std::result::Result<CustomAction, &str>) {
    let expanded = expand_command(action, values).map_err(expected);
    assert_eq!(expanded, result.map_err(invalid_request), "{action:?} with {values:?}");
}

// ---------------------------------------------------------------------------------------------
// Previews, the tokens they are run by, and what a run reports.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn validates_branch_and_file_inputs_and_rejects_a_moved_input_branch_after_review() {
    let f = fixture().await;
    let form = f
        .save(CustomDefinition {
            fields: vec![
                field(CustomFieldKind::Branch, "Branch", true),
                field(CustomFieldKind::File, "File", true),
            ],
            ..status_definition()
        })
        .await;
    let preview = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/main", "value.txt"])
        .await
        .unwrap();
    let head = f.repository.head().await;
    assert_eq!(
        preview.variables.get("input:2"),
        Some(text(&f.repository.path.join("value.txt")).as_str())
    );
    assert_eq!(preview.variables.get("input:1"), Some("refs/heads/main"));
    assert_eq!(preview.variables.get("input:1:sha"), Some(head.as_str()));
    sample("customPreviewSchema", &preview);

    let missing_branch = f
        .preview(&form, CustomTarget::Repository, "", &["", "value.txt"])
        .await
        .unwrap_err();
    assert_eq!(expected(missing_branch), invalid_request("Branch is required."));
    let blank_branch = f
        .preview(&form, CustomTarget::Repository, "", &[" \t\u{feff}", "value.txt"])
        .await
        .unwrap_err();
    assert_eq!(expected(blank_branch), invalid_request("Branch is required."));
    let missing_file = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/main", "missing"])
        .await
        .unwrap_err();
    assert_eq!(
        expected(missing_file),
        invalid_request("File must refer to an existing file.")
    );
    let directory = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/main", "."])
        .await
        .unwrap_err();
    assert_eq!(
        expected(directory),
        invalid_request("File must refer to an existing file.")
    );
    let not_a_branch = f
        .preview(&form, CustomTarget::Repository, "", &["--help", "value.txt"])
        .await
        .unwrap_err();
    assert_eq!(expected(not_a_branch), invalid_request("Choose an existing branch."));
    let tag = f
        .preview(&form, CustomTarget::Repository, "", &["refs/tags/v1", "value.txt"])
        .await
        .unwrap_err();
    assert_eq!(expected(tag), invalid_request("Choose an existing branch."));
    // Nothing is there where a file is in the way of the path, either.
    let through_a_file = f
        .preview(
            &form,
            CustomTarget::Repository,
            "",
            &["refs/heads/main", "value.txt/inside"],
        )
        .await
        .unwrap_err();
    assert_eq!(
        expected(through_a_file),
        invalid_request("File must refer to an existing file.")
    );
    // A file that could not be looked at is not said to be missing.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::symlink("circular", f.repository.path.join("circular")).unwrap();
        let too_long = "n".repeat(300);
        for unreadable in ["circular", "circular/inside", too_long.as_str()] {
            let error = f
                .preview(&form, CustomTarget::Repository, "", &["refs/heads/main", unreadable])
                .await
                .unwrap_err();
            assert_eq!(
                expected(error),
                invalid_request("File could not be read."),
                "{unreadable}"
            );
        }
        let closed = f.repository.path.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("inside.txt"), "content\n").unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let hidden = f
            .preview(
                &form,
                CustomTarget::Repository,
                "",
                &["refs/heads/main", "closed/inside.txt"],
            )
            .await;
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
        match hidden {
            Err(error) => assert_eq!(expected(error), invalid_request("File could not be read.")),
            // The administrator may look into every directory.
            Ok(_) => assert!(rustix::process::geteuid().is_root()),
        }
        std::fs::remove_dir_all(&closed).unwrap();
        std::fs::remove_file(f.repository.path.join("circular")).unwrap();
    }
    // A branch that does not exist is Git's failure, not a message of ours.
    let unknown = f
        .preview(
            &form,
            CustomTarget::Repository,
            "",
            &["refs/heads/unknown", "value.txt"],
        )
        .await
        .unwrap_err();
    assert!(unknown.is_git_command());
    let incomplete = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/main"])
        .await
        .unwrap_err();
    assert_eq!(
        expected(incomplete),
        invalid_request("Complete the command input form.")
    );

    f.repository.git(&["branch", "input"]).await;
    let prepared = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/input", "value.txt"])
        .await
        .unwrap();
    f.repository
        .git(&["commit", "--allow-empty", "--quiet", "-m", "next"])
        .await;
    f.repository.git(&["branch", "-f", "input", "HEAD"]).await;
    let moved = f
        .service
        .consume(1, &prepared.token, &f.summary().await)
        .await
        .unwrap_err();
    assert_eq!(
        expected(moved),
        stale("The repository target changed. Review the command again.")
    );

    // The input branch alone is enough: `HEAD` stays where it was reviewed.
    let prepared = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/input", "value.txt"])
        .await
        .unwrap();
    f.repository.git(&["branch", "-f", "input", "HEAD~1"]).await;
    let moved = f
        .service
        .consume(1, &prepared.token, &f.summary().await)
        .await
        .unwrap_err();
    assert_eq!(
        expected(moved),
        stale("The repository target changed. Review the command again.")
    );

    // So is the input file.
    let prepared = f
        .preview(&form, CustomTarget::Repository, "", &["refs/heads/main", "value.txt"])
        .await
        .unwrap();
    std::fs::remove_file(f.repository.path.join("value.txt")).unwrap();
    let vanished = f
        .service
        .consume(1, &prepared.token, &f.summary().await)
        .await
        .unwrap_err();
    assert_eq!(
        expected(vanished),
        invalid_request("File must refer to an existing file.")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn streams_output_while_a_command_runs_and_forgets_the_previews_of_a_closed_window() {
    let f = fixture().await;
    let slow = f
        .save(definition(
            CustomTarget::Repository,
            bash("printf \"started\\n\"; sleep 0.3; printf finished"),
        ))
        .await;
    let summary = f.summary().await;
    let first = f
        .service
        .preview(
            1,
            &summary,
            f.request(&summary, &slow, CustomTarget::Repository, "", &[]),
        )
        .await
        .unwrap();
    let second = f
        .service
        .preview(
            2,
            &summary,
            f.request(&summary, &slow, CustomTarget::Repository, "", &[]),
        )
        .await
        .unwrap();
    let reviewed = f.service.consume(1, &first.token, &summary).await.unwrap();
    assert_eq!(reviewed, first);
    let running = start(&reviewed, TEST_TIMEOUT);
    let published = Arc::clone(&running.published);
    let (outcome, record) = running.finish().await;
    // The first line was visible while the command was still running.
    assert!(published
        .lock()
        .unwrap()
        .iter()
        .any(|operation| operation.status == OperationStatus::Running && operation.output == "started\n"));
    assert_eq!(
        outcome,
        OperationOutcome::succeeded("Command completed.", "started\nfinished")
    );
    assert_eq!(record.output, "started\nfinished");

    assert_eq!(f.service.repository_for(2, &second.token).unwrap(), summary.id);
    f.service.dispose_owner(2);
    assert_eq!(
        expected(f.service.repository_for(2, &second.token).unwrap_err()),
        stale("Preview expired. Review the command again.")
    );
    assert_eq!(
        expected(f.service.consume(2, &second.token, &summary).await.unwrap_err()),
        stale("Preview expired. Review the command again.")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn runs_a_reviewed_command_once_without_changing_git_state() {
    let f = fixture().await;
    let before = f.repository.git(&["show-ref"]).await;
    let tree = f.repository.git(&["write-tree"]).await;
    let preview = f.preview(&f.command, CustomTarget::Repository, "", &[]).await.unwrap();
    assert_eq!(preview.cwd, text(&f.repository.path));
    assert_eq!(preview.name, "Read-only status");
    assert_eq!(preview.action, status_definition().action);
    let summary = f.summary().await;
    assert_eq!(f.service.repository_for(1, &preview.token).unwrap(), summary.id);
    let reviewed = f.service.consume(1, &preview.token, &summary).await.unwrap();
    assert_eq!(reviewed, preview);
    let (outcome, record) = start(&reviewed, TEST_TIMEOUT).finish().await;
    assert!(outcome.succeeded);
    assert_eq!(outcome.message, "Command completed.");
    assert_eq!(record.status, OperationStatus::Succeeded);
    assert_eq!(record.kind, OperationKind::CustomCommand);
    assert!(record.output.contains("## main"));
    assert!(record
        .output
        .contains(&f.repository.git(&["rev-parse", "--short", "HEAD"]).await));
    assert_eq!(f.repository.git(&["show-ref"]).await, before);
    assert_eq!(f.repository.git(&["write-tree"]).await, tree);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
    // A preview runs once.
    assert_eq!(
        expected(f.service.repository_for(1, &preview.token).unwrap_err()),
        stale("Preview expired. Review the command again.")
    );
    assert_eq!(
        expected(f.service.consume(1, &preview.token, &summary).await.unwrap_err()),
        stale("Preview expired. Review the command again.")
    );
    f.store.remove(&selection(&f.command)).await.unwrap();
    assert_eq!(f.store.list().await.unwrap(), Vec::new());
}

#[tokio::test]
async fn previews_only_enabled_commands_of_a_readable_store() {
    let f = fixture().await;
    let exported: Value = serde_json::from_str(&f.store.export(&selection(&f.command)).await.unwrap()).unwrap();
    let list = f.store.import(&exported).await.unwrap();
    assert_eq!(list.len(), 2);
    assert!(!list[1].enabled);
    let imported = f
        .preview(&list[1], CustomTarget::Repository, "", &[])
        .await
        .unwrap_err();
    assert_eq!(
        expected(imported),
        invalid_request("Select and enable this custom command before running it.")
    );
    let unknown = CustomCommand {
        id: uuid::Uuid::new_v4().to_string(),
        ..f.command.clone()
    };
    let missing = f
        .preview(&unknown, CustomTarget::Repository, "", &[])
        .await
        .unwrap_err();
    assert_eq!(
        expected(missing),
        invalid_request("Select and enable this custom command before running it.")
    );

    // A command that was disabled after its review does not run, and its preview is spent.
    let preview = f.preview(&f.command, CustomTarget::Repository, "", &[]).await.unwrap();
    f.store
        .save(CustomSave {
            id: Some(f.command.id.clone()),
            revision: Some(f.command.revision.clone()),
            definition: status_definition(),
            enabled: false,
        })
        .await
        .unwrap();
    let summary = f.summary().await;
    let disabled = f.service.consume(1, &preview.token, &summary).await.unwrap_err();
    assert_eq!(
        expected(disabled),
        stale("This custom command changed. Reload and review it again.")
    );
    // Saving gives a command a new revision, so only a definitions file that was changed by other
    // means can hold the reviewed revision disabled. That is refused as well.
    let other = f.save(status_definition()).await;
    let preview = f.preview(&other, CustomTarget::Repository, "", &[]).await.unwrap();
    let path = f.tools().join("profile").join("recent.json.custom-commands");
    let mut document: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for command in document["commands"].as_array_mut().unwrap() {
        command["enabled"] = json!(false);
    }
    std::fs::write(&path, document.to_string()).unwrap();
    let disabled = f.service.consume(1, &preview.token, &summary).await.unwrap_err();
    assert_eq!(expected(disabled), invalid_request("This command is disabled."));

    // Definitions that cannot be read are reported as such and nothing is previewed.
    let root = temporary_directory("git-workbench-commands-store-");
    let path = root.path().join("commands");
    std::fs::write(&path, "{broken").unwrap();
    let unreadable = CustomCommandService::new(Arc::new(CustomCommandStore::new(&path)), f.repository.runner.clone());
    let request = f.request(&summary, &f.command, CustomTarget::Repository, "", &[]);
    let refused = unreadable.preview(1, &summary, request).await.unwrap_err();
    assert_eq!(
        expected(refused),
        BackendError::new(
            ErrorCode::Unavailable,
            "Custom command definitions could not be read. The existing file has been preserved."
        )
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
}

#[tokio::test]
async fn binds_previews_to_owner_definition_revision_and_repository_head() {
    let f = fixture().await;
    let preview = f.preview(&f.command, CustomTarget::Repository, "", &[]).await.unwrap();
    assert_eq!(
        expected(f.service.repository_for(2, &preview.token).unwrap_err()),
        stale("Preview expired. Review the command again.")
    );
    assert_eq!(
        expected(
            f.service
                .consume(2, &preview.token, &f.summary().await)
                .await
                .unwrap_err()
        ),
        stale("Preview expired. Review the command again.")
    );
    // Another window's attempt does not spend the preview.
    assert!(f.service.repository_for(1, &preview.token).is_ok());

    f.repository
        .git(&["commit", "--allow-empty", "--quiet", "-m", "Moved"])
        .await;
    let moved = f
        .service
        .consume(1, &preview.token, &f.summary().await)
        .await
        .unwrap_err();
    assert_eq!(
        expected(moved),
        stale("The repository target changed. Review the command again.")
    );
    // A refused run spends the preview all the same.
    assert_eq!(
        expected(f.service.repository_for(1, &preview.token).unwrap_err()),
        stale("Preview expired. Review the command again.")
    );

    let next = f.preview(&f.command, CustomTarget::Repository, "", &[]).await.unwrap();
    f.store
        .save(CustomSave {
            id: Some(f.command.id.clone()),
            revision: Some(f.command.revision.clone()),
            definition: status_definition(),
            enabled: true,
        })
        .await
        .unwrap();
    let edited = f.service.consume(1, &next.token, &f.summary().await).await.unwrap_err();
    assert_eq!(
        expected(edited),
        stale("This custom command changed. Reload and review it again.")
    );
}

/// Git separates the path of an index entry with a tab. Windows has no file with one in its name.
#[cfg(not(windows))]
#[tokio::test]
async fn a_tab_in_a_name_does_not_make_the_target_something_else() {
    let f = fixture().await;
    let head = f.repository.head().await;
    // A directory is no submodule and no file because a file in it is named after it behind a tab,
    // whether that file is tracked or not.
    f.repository.write("160000 folder/inside\t160000 folder", "untracked\n");
    f.repository.write("folder/inside\tfolder", "untracked\n");
    f.repository.write("tracked folder/inside\ttracked folder", "tracked\n");
    f.repository
        .git(&["add", "--", "tracked folder/inside\ttracked folder"])
        .await;
    for (target, not_listed) in [
        (CustomTarget::Submodule, "160000 x"),
        (CustomTarget::Submodule, "160000 folder"),
        (CustomTarget::File, "160000 folder"),
        (CustomTarget::Submodule, "folder"),
        (CustomTarget::File, "folder"),
        (CustomTarget::Submodule, "tracked folder"),
        (CustomTarget::File, "tracked folder"),
    ] {
        let error = f.context(target, not_listed).await.unwrap_err();
        assert_eq!(
            expected(error),
            invalid_request("That path is no longer available in this repository."),
            "{target:?} {not_listed:?}"
        );
    }
    // The files themselves are files, tab and all.
    for listed in [
        "160000 folder/inside\t160000 folder",
        "folder/inside\tfolder",
        "tracked folder/inside\ttracked folder",
    ] {
        let values = f.context(CustomTarget::File, listed).await.unwrap();
        assert_eq!(values.get("file"), Some(listed));
        assert_eq!(values.get("file:name"), listed.rsplit('/').next());
    }
    // A gitlink is one under any name, and only a gitlink is.
    f.repository
        .git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},100644 link\tname"),
        ])
        .await;
    assert_eq!(
        f.context(CustomTarget::Submodule, "100644 link\tname")
            .await
            .unwrap()
            .get("submodule"),
        Some("100644 link\tname")
    );
    for file in ["value.txt", "tracked folder/inside\ttracked folder"] {
        let error = f.context(CustomTarget::Submodule, file).await.unwrap_err();
        assert_eq!(
            expected(error),
            invalid_request("That path is no longer available in this repository."),
            "{file:?}"
        );
    }
}

#[tokio::test]
async fn resolves_commit_branch_file_and_gitlink_targets_and_rejects_traversal_and_wrong_targets() {
    let f = fixture().await;
    let head = f.repository.head().await;
    let path = text(&f.repository.path);
    let git = f.repository.runner.executable();
    let abbreviated = &head[..7];
    let common = [
        ("repo:path", path.as_str()),
        ("repo:name", "Café '$() ; repository"),
        ("git", git.as_str()),
    ];
    let with = |more: &[(&str, &str)]| -> CustomVariables { common.iter().chain(more).copied().collect() };

    assert_eq!(
        f.context(CustomTarget::Repository, "").await.unwrap(),
        with(&[("sha", &head), ("sha:abbr", abbreviated)])
    );
    assert_eq!(
        f.context(CustomTarget::Commit, &head).await.unwrap(),
        with(&[("sha", &head), ("sha:abbr", abbreviated)])
    );
    assert_eq!(
        f.context(CustomTarget::Branch, "refs/heads/main").await.unwrap(),
        with(&[("sha", &head), ("branch", "main"), ("sha:abbr", abbreviated)])
    );
    assert_eq!(
        f.context(CustomTarget::File, "value.txt").await.unwrap(),
        with(&[
            ("file", "value.txt"),
            ("file:name", "value.txt"),
            ("sha", &head),
            ("sha:abbr", abbreviated)
        ])
    );
    f.repository
        .git(&["update-index", "--add", "--cacheinfo", &format!("160000,{head},child")])
        .await;
    assert_eq!(
        f.context(CustomTarget::Submodule, "child").await.unwrap(),
        with(&[
            ("file", "child"),
            ("file:name", "child"),
            ("submodule", "child"),
            ("sha", &head),
            ("sha:abbr", abbreviated)
        ])
    );
    // A gitlink is a path like any other to a file command.
    assert_eq!(
        f.context(CustomTarget::File, "child").await.unwrap().get("file"),
        Some("child")
    );

    // A remote-tracking branch keeps the name of its remote; an annotated tag's commit is named.
    f.repository
        .git(&["update-ref", "refs/remotes/origin/topic", &head])
        .await;
    let tracking = f
        .context(CustomTarget::Branch, "refs/remotes/origin/topic")
        .await
        .unwrap();
    assert_eq!(tracking.get("branch"), Some("origin/topic"));
    f.repository
        .git(&["tag", "--annotate", "--message", "release", "v1"])
        .await;
    let tag = f.repository.git(&["rev-parse", "refs/tags/v1"]).await;
    assert_ne!(tag, head);
    assert_eq!(
        f.context(CustomTarget::Commit, &tag).await.unwrap().get("sha"),
        Some(head.as_str())
    );

    // An untracked file is a file; an ignored one, a directory and a missing path are not.
    f.repository.write("nested/new file.txt", "new\n");
    f.repository.write(".git/info/exclude", "ignored.txt\n");
    f.repository.write("ignored.txt", "ignored\n");
    let untracked = f.context(CustomTarget::File, "nested/new file.txt").await.unwrap();
    assert_eq!(untracked.get("file"), Some("nested/new file.txt"));
    assert_eq!(untracked.get("file:name"), Some("new file.txt"));
    for unavailable in ["ignored.txt", "nested", "missing.txt", "value.txt/", "VALUE.TXT"] {
        let error = f.context(CustomTarget::File, unavailable).await.unwrap_err();
        assert_eq!(
            expected(error),
            invalid_request("That path is no longer available in this repository."),
            "{unavailable}"
        );
    }
    let not_a_submodule = f.context(CustomTarget::Submodule, "value.txt").await.unwrap_err();
    assert_eq!(
        expected(not_a_submodule),
        invalid_request("That path is no longer available in this repository.")
    );

    // What a name is made of does not make the file something else. An untracked file whose name
    // reads like the beginning of a gitlink's index entry is a file, not a submodule.
    f.repository.write("160000 x", "untracked\n");
    assert_eq!(
        f.context(CustomTarget::File, "160000 x").await.unwrap().get("file"),
        Some("160000 x")
    );

    for traversal in [
        "../value.txt",
        "",
        "/etc/passwd",
        ".",
        "..",
        "./value.txt",
        "nested/../value.txt",
        "nested/.",
        "nested//../x",
    ] {
        for target in [CustomTarget::File, CustomTarget::Submodule] {
            let error = f.context(target, traversal).await.unwrap_err();
            assert_eq!(
                expected(error),
                invalid_request("Select a repository-relative path."),
                "{traversal}"
            );
        }
    }
    for not_a_branch in [
        "--help",
        "main",
        "refs/tags/v1",
        "refs/heads",
        "HEAD",
        "",
        " refs/heads/main",
    ] {
        let error = f.context(CustomTarget::Branch, not_a_branch).await.unwrap_err();
        assert_eq!(expected(error), invalid_request("Select a branch."), "{not_a_branch}");
    }
    // Git decides what a branch name may be and whether the branch exists; its refusal is not ours.
    for refused in [
        "refs/heads/missing",
        "refs/heads/main^{tree}",
        "refs/heads/main..main",
        "refs/heads/main@{1}",
        "refs/heads/a b",
        "refs/heads/",
    ] {
        let error = f.context(CustomTarget::Branch, refused).await.unwrap_err();
        assert!(error.is_git_command(), "{refused}");
    }
    for not_a_commit in [
        "HEAD",
        "",
        abbreviated,
        &head.to_uppercase(),
        &format!("{head}\n"),
        &format!("-{}", &head[1..]),
        &"a".repeat(65),
        &format!("{head}^"),
    ] {
        let error = f.context(CustomTarget::Commit, not_a_commit).await.unwrap_err();
        assert_eq!(expected(error), invalid_request("Select a commit."), "{not_a_commit}");
    }
    assert!(f
        .context(CustomTarget::Commit, &"a".repeat(40))
        .await
        .unwrap_err()
        .is_git_command());
    let selected = f.context(CustomTarget::Repository, "value.txt").await.unwrap_err();
    assert_eq!(
        expected(selected),
        invalid_request("Repository commands do not take a selected object.")
    );

    let wrong_target = f
        .preview(&f.command, CustomTarget::Commit, &head, &[])
        .await
        .unwrap_err();
    assert_eq!(
        expected(wrong_target),
        invalid_request("This command does not apply to the selected target.")
    );
}

#[tokio::test]
async fn a_target_needs_a_working_tree_and_a_commit_only_where_there_is_one() {
    // Without a commit there is nothing to name.
    let unborn = TempRepo::init().await;
    let store = Arc::new(CustomCommandStore::new(unborn.sibling("commands")));
    let service = CustomCommandService::new(store, unborn.runner.clone());
    let summary = summary_of(&unborn).await;
    assert_eq!(summary.head.commit, None);
    let repository = CustomContext {
        repository_id: summary.id.clone(),
        target: CustomTarget::Repository,
        value: String::new(),
    };
    let values = service.context(&summary, &repository).await.unwrap();
    let names: Vec<&str> = values.iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["repo:path", "repo:name", "git"]);
    unborn.write("new.txt", "new\n");
    let file = CustomContext {
        target: CustomTarget::File,
        value: "new.txt".to_owned(),
        ..repository.clone()
    };
    let values = service.context(&summary, &file).await.unwrap();
    let names: Vec<&str> = values.iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["repo:path", "repo:name", "git", "file", "file:name"]);

    // File commands refer to the working path; a bare repository has none.
    let bare = RepositorySummary {
        worktree_path: None,
        bare: true,
        ..summary.clone()
    };
    for target in [CustomTarget::File, CustomTarget::Submodule] {
        let context = CustomContext { target, ..file.clone() };
        assert_eq!(
            expected(service.context(&bare, &context).await.unwrap_err()),
            invalid_request("This target requires a working tree.")
        );
    }
    let empty = RepositorySummary {
        worktree_path: Some(String::new()),
        ..summary.clone()
    };
    assert_eq!(
        expected(service.context(&empty, &file).await.unwrap_err()),
        invalid_request("This target requires a working tree.")
    );
    assert!(service.context(&bare, &repository).await.is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn passes_unusual_input_literally_through_bash_environment_and_direct_argv() {
    let f = fixture().await;
    let echo = write_script(f.tools(), "echo-argument.sh", "printf '%s' \"$1\"\n");
    let cwd = text(&f.repository.path);
    let values = [
        "'\"; $(touch injected) `touch injected`",
        "a\nb\t日本",
        "--leading * ? [a] \\",
        cwd.as_str(),
    ];
    for value in values {
        let preview = preview_in(
            &f.repository.path,
            bash("printf \"%s\" \"$GW_INPUT_1\""),
            &[("input:1", value)],
        );
        assert_eq!(run(&preview).await.output, value);
        let action = expand_command(&process("/bin/sh", &[&echo, "${input:1}"]), &preview.variables).unwrap();
        assert_eq!(action, process("/bin/sh", &[&echo, value]));
        assert_eq!(run(&CustomPreview { action, ..preview }).await.output, value);
    }
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(
        expand_command(
            &url("https://example.test/?q=${input:1}"),
            &variables(&[("input:1", "a&b#c")])
        )
        .unwrap(),
        url("https://example.test/?q=a%26b%23c")
    );
    assert_eq!(
        expected(expand_command(&url("file:///tmp/foo"), &CustomVariables::new()).unwrap_err()),
        invalid_request("Only HTTP and HTTPS URLs without credentials are supported.")
    );
    assert_eq!(
        expected(expand_command(&process("git", &["${unknown}"]), &CustomVariables::new()).unwrap_err()),
        invalid_request("Unavailable variable: unknown")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reports_nonzero_exit_missing_executable_bounded_output_timeout_and_cancellation() {
    let f = fixture().await;
    let cwd = f.repository.path.clone();
    let script = |script: &str| preview_in(&cwd, bash(script), &[]);

    assert_eq!(
        run(&script("printf err >&2; exit 7")).await,
        OperationOutcome::failed("Command exited with status 7.", "err")
    );
    let missing = run(&preview_in(&cwd, process("/no/such/executable", &[]), &[])).await;
    assert_eq!(
        missing,
        OperationOutcome::failed("The configured program could not be started.", "")
    );
    let large = run(&script("yes large")).await;
    assert!(!large.succeeded);
    assert_eq!(
        large.message,
        "Output limit reached (64 KiB). Changes already made are not rolled back."
    );
    assert_eq!(large.output.len(), 65_536);
    assert!(large.output.starts_with("large\nlarge\n"));

    let slow = start(&script("sleep 20"), Duration::from_millis(100)).finish().await.0;
    assert_eq!(
        slow,
        OperationOutcome::failed("Command timed out. Changes already made are not rolled back.", "")
    );

    let pending = start(&script("printf 'ready\\n'; sleep 20"), TEST_TIMEOUT);
    let registry = pending.registry.clone();
    let id = pending.operation.id.clone();
    eventually(|| registry.get(&id).filter(|operation| operation.output == "ready\n")).await;
    pending.cancel();
    let (cancelled, record) = pending.finish().await;
    assert_eq!(
        cancelled,
        OperationOutcome::failed("Cancelled. Changes already made are not rolled back.", "ready\n")
            .reason(FailureReason::Cancelled)
    );
    assert_eq!(record.status, OperationStatus::Cancelled);
    assert_eq!(record.message, "Cancelled. Changes already made are not rolled back.");
}

#[test]
fn a_run_request_names_a_preview_and_nothing_else() {
    let token = "123e4567-e89b-42d3-a456-426614174000";
    let run: CustomRun = serde_json::from_value(json!({ "token": token })).unwrap();
    assert!(run.validate().is_ok());
    assert_eq!(sample("customRunSchema", &run), json!({ "token": token }));
    for (request, verdict) in [
        (json!({ "token": token }), true),
        (json!({ "token": token.to_uppercase() }), true),
        (json!({ "script": "evil", "token": token }), false),
        (
            json!({ "token": token, "action": { "kind": "bash", "script": "evil" } }),
            false,
        ),
        (json!({ "token": token, "cwd": "/" }), false),
        (json!({}), false),
        (json!({ "token": null }), false),
        (json!({ "token": [token] }), false),
        (json!({ "token": "" }), false),
        (json!({ "token": "token" }), false),
        (json!({ "token": "123e4567-e89b-02d3-a456-426614174000" }), false),
        (json!({ "token": format!("{token}\n") }), false),
        (json!({ "token": format!(" {token}") }), false),
        (json!(token), false),
        (json!(null), false),
    ] {
        let accepted = serde_json::from_value::<CustomRun>(request.clone()).is_ok_and(|run| run.validate().is_ok());
        assert_eq!(accepted, verdict, "{request}");
    }
}

// ---------------------------------------------------------------------------------------------
// Single-pass substitution, and commands whose end is not waited for.
// ---------------------------------------------------------------------------------------------

#[test]
fn fuzzes_command_substitutions_as_literal_single_pass_data_including_shell_punctuation_and_unicode() {
    let fragments = [
        " ",
        "'",
        "\"",
        "\n",
        "$HOME",
        "$(false)",
        "`false`",
        "${input:1}",
        "Café 日本",
        "\\",
        ";",
        "--option",
    ];
    for index in 0..240 {
        let value = format!(
            "{}{}-{index}",
            fragments[index % fragments.len()],
            fragments[(index * 7 + 3) % fragments.len()]
        );
        let expanded = expand_command(&process("/tool", &["${input:1}"]), &variables(&[("input:1", &value)])).unwrap();
        assert_eq!(expanded, process("/tool", &[&value]));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn carries_background_command_options_to_the_preview_and_the_run() {
    let f = fixture().await;
    let marker = f.tools().join("background-ran");
    let background = f
        .save(CustomDefinition {
            wait_for_exit: Some(false),
            show_output: Some(CustomShowOutput::OnError),
            name: "Background".to_owned(),
            fields: vec![field(CustomFieldKind::Text, "Marker", true)],
            ..definition(
                CustomTarget::Repository,
                bash("sleep 0.3; printf printed; printf done > \"$GW_INPUT_1\""),
            )
        })
        .await;
    let preview = f
        .preview(&background, CustomTarget::Repository, "", &[&text(&marker)])
        .await
        .unwrap();
    assert_eq!(preview.wait_for_exit, Some(false));
    assert_eq!(preview.show_output, Some(CustomShowOutput::OnError));
    let recorded = sample("customPreviewSchema", &preview);
    assert_eq!(recorded["waitForExit"], json!(false));
    assert_eq!(recorded["showOutput"], json!("on-error"));
    // A command that is not waited for is started and left to itself: the run is over before the
    // command is, and nothing it prints is kept.
    let reviewed = f.service.consume(1, &preview.token, &f.summary().await).await.unwrap();
    assert_eq!(run(&reviewed).await, OperationOutcome::succeeded("Started.", ""));
    assert!(!marker.exists());
    eventually(|| (std::fs::read_to_string(&marker).ok()? == "done").then_some(())).await;

    // Waiting is the same whether it was asked for or not said.
    let foreground = f
        .save(CustomDefinition {
            wait_for_exit: Some(true),
            show_output: Some(CustomShowOutput::Always),
            ..definition(CustomTarget::Repository, bash("sleep 0.3; printf done"))
        })
        .await;
    let preview = f.preview(&foreground, CustomTarget::Repository, "", &[]).await.unwrap();
    let recorded = sample("customPreviewSchema", &preview);
    assert_eq!(recorded["waitForExit"], json!(true));
    assert_eq!(recorded["showOutput"], json!("always"));
    assert_eq!(
        run(&preview).await,
        OperationOutcome::succeeded("Command completed.", "done")
    );

    // A definition without the options yields a preview without them.
    let plain = f.preview(&f.command, CustomTarget::Repository, "", &[]).await.unwrap();
    let recorded = sample("customPreviewSchema", &plain);
    let keys: Vec<&str> = recorded.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["token", "name", "cwd", "action", "variables"]);
}

// ---------------------------------------------------------------------------------------------
// Cancelling a command that has started other processes.
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn cancels_the_command_process_tree_before_releasing_the_request() {
    let root = temporary_directory("git-workbench-process-tree-");
    let marker = root.path().join("child");
    let tree = write_script(root.path(), "tree.sh", TREE);
    let preview = preview_in(root.path(), process("/bin/sh", &[&tree, &text(&marker)]), &[]);
    let running = start(&preview, TEST_TIMEOUT);
    let pid: i32 = eventually(|| {
        std::fs::read_to_string(&marker)
            .ok()
            .and_then(|recorded| recorded.trim().parse().ok())
    })
    .await;
    assert!(!matches!(process_state(pid).as_str(), "Z" | "gone"));
    running.cancel();
    let (finished, _) = running.finish().await;
    assert!(!finished.succeeded);
    assert!(finished.message.contains("Cancelled"));
    eventually(|| matches!(process_state(pid).as_str(), "Z" | "gone").then_some(())).await;
}

// ---------------------------------------------------------------------------------------------
// Substitution and quoting.
// ---------------------------------------------------------------------------------------------

#[test]
fn placeholders_are_names_in_braces_replaced_in_one_pass() {
    // Each template with the value `-rf` for `a` and `input:1`.
    let cases: [(&str, std::result::Result<&str, &str>); 37] = [
        ("${a}", Ok("-rf")),
        ("x${a}y", Ok("x-rfy")),
        ("${a}${b}", Ok("-rfB")),
        ("$${a}", Ok("$-rf")),
        ("${}", Ok("${}")),
        ("${a", Ok("${a")),
        ("$a", Ok("$a")),
        ("${a}}", Ok("-rf}")),
        ("${${a}}", Err("Unavailable variable: ${a")),
        ("${a${b}", Err("Unavailable variable: a${b")),
        ("{a}", Ok("{a}")),
        ("$ {a}", Ok("$ {a}")),
        ("${a b}", Ok("spaced")),
        ("${a\nb}", Ok("lined")),
        ("${input:1}", Ok("-rf")),
        ("${INPUT:1}", Err("Unavailable variable: INPUT:1")),
        ("${ a }", Err("Unavailable variable:  a ")),
        ("${__proto__}", Ok("proto")),
        ("${constructor}", Err("Unavailable variable: constructor")),
        ("${toString}", Err("Unavailable variable: toString")),
        ("${hasOwnProperty}", Err("Unavailable variable: hasOwnProperty")),
        ("--flag=${a}", Ok("--flag=-rf")),
        ("${a} ${b}", Ok("-rf B")),
        ("${b}${a}${b}", Ok("B-rfB")),
        ("${a}${a}", Ok("-rf-rf")),
        ("$${", Ok("$${")),
        ("}${a}{", Ok("}-rf{")),
        ("${a}${", Ok("-rf${")),
        ("${}${a}", Ok("${}-rf")),
        ("${é}", Ok("accent")),
        ("${😀}", Ok("emoji")),
        ("${a}\u{0}", Ok("-rf\u{0}")),
        ("", Ok("")),
        ("plain", Ok("plain")),
        ("${missing}", Err("Unavailable variable: missing")),
        ("${a}${missing}", Err("Unavailable variable: missing")),
        ("${missing}${alsoMissing}", Err("Unavailable variable: missing")),
    ];
    let values = variables(&[
        ("a", "-rf"),
        ("b", "B"),
        ("input:1", "-rf"),
        ("a b", "spaced"),
        ("a\nb", "lined"),
        ("__proto__", "proto"),
        ("é", "accent"),
        ("😀", "emoji"),
    ]);
    for (template, result) in cases {
        // An argument is expanded on its own, wherever it stands, and so is the executable.
        assert_expands(
            &process("/tool", &[template, "fixed", template]),
            &values,
            result.map(|expanded| process("/tool", &[expanded, "fixed", expanded])),
        );
        assert_expands(
            &process(template, &[]),
            &values,
            result.map(|expanded| process(expanded, &[])),
        );
    }
    // A value that looks like a placeholder is not expanded again, whatever it names.
    for value in ["${b}", "${a}", "${missing}", "$${b}}", "${"] {
        assert_expands(
            &process("${a}", &["${a}${b}"]),
            &variables(&[("a", value), ("b", "B")]),
            Ok(process(value, &[&format!("{value}B")])),
        );
    }
    // A script is never expanded: not its placeholders, and not names that have no value.
    let script = bash("printf '%s' \"${a}\" \"$GW_A\" ${missing}");
    assert_expands(&script, &values, Ok(script.clone()));
    assert_expands(&script, &CustomVariables::new(), Ok(script.clone()));
    // The executable is reported before the arguments.
    assert_expands(
        &process("${first}", &["${second}"]),
        &values,
        Err("Unavailable variable: first"),
    );
}

#[test]
fn a_value_is_one_argument_whatever_it_contains() {
    let values = hostile_values();
    for value in &values {
        assert_expands(
            &process("/tool", &["--", "${input:1}", "--name=${input:1}", "${input:1}${b}"]),
            &variables(&[("input:1", value), ("b", "B")]),
            Ok(process(
                "/tool",
                &["--", value, &format!("--name={value}"), &format!("{value}B")],
            )),
        );
        // In the place of the program, too, a value is the whole name and nothing more.
        assert_expands(
            &process("${input:1}", &[]),
            &variables(&[("input:1", value)]),
            Ok(process(value, &[])),
        );
    }
    // Nothing is trimmed, split, joined or dropped, a NUL and a very long value included.
    let long = "a b\u{0}c ".repeat(40_000);
    assert_expands(
        &process("/tool", &["${v}", "${v}"]),
        &variables(&[("v", &long)]),
        Ok(process("/tool", &[&long, &long])),
    );
    assert_expands(
        &process("/tool", &["${v}", "after"]),
        &variables(&[("v", "")]),
        Ok(process("/tool", &["", "after"])),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hostile_values_reach_a_program_as_its_arguments_and_a_script_as_its_environment() {
    let f = fixture().await;
    let arguments = write_script(f.tools(), "arguments.sh", ARGUMENTS);
    let values = hostile_values();
    let names: Vec<String> = (1..=values.len()).map(|position| format!("input:{position}")).collect();
    let given: CustomVariables = names.iter().zip(&values).collect();

    // A program: one argument per placeholder, each exactly the value.
    let mut templates = vec![arguments.clone()];
    templates.extend(names.iter().map(|name| format!("${{{name}}}")));
    let action = expand_command(
        &CustomAction::Process {
            executable: "/bin/sh".to_owned(),
            args: templates,
        },
        &given,
    )
    .unwrap();
    let preview = CustomPreview {
        action,
        variables: given.clone(),
        ..preview_in(&f.repository.path, bash("true"), &[])
    };
    let outcome = run(&preview).await;
    assert!(outcome.succeeded, "{}", outcome.message);
    assert_eq!(arguments_seen(&outcome.output), values);

    // A script: the values are data in its environment. Its own text is what the user wrote, so
    // `${input:1}` in single quotes is still that text when Bash reads it.
    let script = format!(
        "printf '%s\\036' '${{input:1}}' {}",
        names
            .iter()
            .map(|name| format!("\"${}\"", command_environment_name(name)))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let preview = CustomPreview {
        action: expand_command(&bash(&script), &given).unwrap(),
        ..preview
    };
    assert_eq!(preview.action, bash(&script));
    let outcome = run(&preview).await;
    assert!(outcome.succeeded, "{}", outcome.message);
    let mut seen: Vec<&str> = outcome.output.split(SEPARATOR).collect();
    assert_eq!(seen.pop(), Some(""));
    assert_eq!(seen.remove(0), "${input:1}");
    assert_eq!(seen, values);

    // Nothing a value said was done.
    assert!(!f.repository.path.join("pwned").exists());
    assert!(!f.tools().join("pwned").exists());
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
}

#[test]
fn a_url_value_is_encoded_as_one_component() {
    // `https://example.test/?q=${a}` for each value of `a`.
    let cases = [
        ("", "https://example.test/?q="),
        (" ", "https://example.test/?q=%20"),
        ("a b", "https://example.test/?q=a%20b"),
        ("'", "https://example.test/?q=%27"),
        ("\"", "https://example.test/?q=%22"),
        ("`id`", "https://example.test/?q=%60id%60"),
        ("$(id)", "https://example.test/?q=%24(id)"),
        ("${a}", "https://example.test/?q=%24%7Ba%7D"),
        ("$HOME", "https://example.test/?q=%24HOME"),
        (";", "https://example.test/?q=%3B"),
        ("&&", "https://example.test/?q=%26%26"),
        ("|", "https://example.test/?q=%7C"),
        ("\n", "https://example.test/?q=%0A"),
        ("a\nb", "https://example.test/?q=a%0Ab"),
        ("\r\n", "https://example.test/?q=%0D%0A"),
        ("\t", "https://example.test/?q=%09"),
        ("-", "https://example.test/?q=-"),
        ("-rf", "https://example.test/?q=-rf"),
        ("--option=value", "https://example.test/?q=--option%3Dvalue"),
        ("-- ", "https://example.test/?q=--%20"),
        ("Café 日本", "https://example.test/?q=Caf%C3%A9%20%E6%97%A5%E6%9C%AC"),
        ("😀", "https://example.test/?q=%F0%9F%98%80"),
        ("e\u{301}", "https://example.test/?q=e%CC%81"),
        ("\u{202e}", "https://example.test/?q=%E2%80%AE"),
        ("\u{feff}", "https://example.test/?q=%EF%BB%BF"),
        ("%", "https://example.test/?q=%25"),
        ("%41", "https://example.test/?q=%2541"),
        ("%2e%2e", "https://example.test/?q=%252e%252e"),
        ("..", "https://example.test/?q=.."),
        ("/", "https://example.test/?q=%2F"),
        ("//evil.test/", "https://example.test/?q=%2F%2Fevil.test%2F"),
        ("\\", "https://example.test/?q=%5C"),
        ("\\\\evil", "https://example.test/?q=%5C%5Cevil"),
        ("@", "https://example.test/?q=%40"),
        ("user:pass@evil.test", "https://example.test/?q=user%3Apass%40evil.test"),
        ("#frag", "https://example.test/?q=%23frag"),
        ("?q=1&r=2", "https://example.test/?q=%3Fq%3D1%26r%3D2"),
        ("a=b&c=d", "https://example.test/?q=a%3Db%26c%3Dd"),
        (":8080", "https://example.test/?q=%3A8080"),
        ("[::1]", "https://example.test/?q=%5B%3A%3A1%5D"),
        ("\u{0}", "https://example.test/?q=%00"),
        ("a\u{0}b", "https://example.test/?q=a%00b"),
        ("\u{1}", "https://example.test/?q=%01"),
        ("\u{7f}", "https://example.test/?q=%7F"),
        ("\u{80}", "https://example.test/?q=%C2%80"),
        ("\u{a0}", "https://example.test/?q=%C2%A0"),
        ("\u{2028}", "https://example.test/?q=%E2%80%A8"),
        ("}", "https://example.test/?q=%7D"),
        ("${", "https://example.test/?q=%24%7B"),
        ("~", "https://example.test/?q=~"),
        ("!*()", "https://example.test/?q=!*()"),
        ("+", "https://example.test/?q=%2B"),
        (" leading", "https://example.test/?q=%20leading"),
        ("trailing ", "https://example.test/?q=trailing%20"),
        (
            "https://evil.test/path?x#y",
            "https://example.test/?q=https%3A%2F%2Fevil.test%2Fpath%3Fx%23y",
        ),
        ("javascript:alert(1)", "https://example.test/?q=javascript%3Aalert(1)"),
        ("A-Z_a-z.0-9", "https://example.test/?q=A-Z_a-z.0-9"),
        ("^", "https://example.test/?q=%5E"),
        ("<>", "https://example.test/?q=%3C%3E"),
        ("[]", "https://example.test/?q=%5B%5D"),
        ("`", "https://example.test/?q=%60"),
        (
            "'; touch pwned; '",
            "https://example.test/?q=%27%3B%20touch%20pwned%3B%20%27",
        ),
        ("$(touch pwned)", "https://example.test/?q=%24(touch%20pwned)"),
        ("a$IFS$9b", "https://example.test/?q=a%24IFS%249b"),
        ("*", "https://example.test/?q=*"),
        ("?", "https://example.test/?q=%3F"),
        ("\u{1b}[31m", "https://example.test/?q=%1B%5B31m"),
        (
            "example.test@evil.test",
            "https://example.test/?q=example.test%40evil.test",
        ),
    ];
    let query = url("https://example.test/?q=${a}");
    for (value, result) in cases {
        assert_expands(&query, &variables(&[("a", value)]), Ok(url(result)));
    }
    assert_expands(
        &query,
        &variables(&[("a", &"é".repeat(3000))]),
        Ok(url(&format!("https://example.test/?q={}", "%C3%A9".repeat(3000)))),
    );

    // Whatever the value, the address stays the one the definition names, and the value comes back
    // out of its one component unchanged.
    let everywhere = url("https://example.test/search/${a}/page?q=${a}&lang=en#${a}");
    for value in hostile_values() {
        let expanded = expand_command(&everywhere, &variables(&[("a", &value)])).unwrap();
        // A path segment of one or two dots is the one value that changes the path: see below.
        if value == "." || value == ".." {
            continue;
        }
        let CustomAction::Url { url: address } = expanded else {
            panic!("a URL stays a URL");
        };
        let parsed = url::Url::parse(&address).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("example.test"));
        assert_eq!(parsed.port(), None);
        assert_eq!(parsed.username(), "");
        let segments: Vec<&str> = parsed.path_segments().unwrap().collect();
        assert_eq!(segments.len(), 3, "{value:?}");
        assert_eq!((segments[0], segments[2]), ("search", "page"));
        assert_eq!(percent_decoded(segments[1]), value);
        let (query, language) = parsed.query().unwrap().split_once('&').unwrap();
        assert_eq!(language, "lang=en");
        assert_eq!(percent_decoded(query.strip_prefix("q=").unwrap()), value);
        assert_eq!(percent_decoded(parsed.fragment().unwrap()), value);
    }
    // Dots are not encoded, and a URL resolves dot segments, so these two values change the path.
    for (value, result) in [
        (".", "https://example.test/a/b"),
        ("..", "https://example.test/b"),
        ("...", "https://example.test/a/.../b"),
        ("%2e%2e", "https://example.test/a/%252e%252e/b"),
    ] {
        assert_expands(
            &url("https://example.test/a/${a}/b"),
            &variables(&[("a", value)]),
            Ok(url(result)),
        );
    }
    // A value cannot leave the place of a host either: what would end the host is refused.
    for value in [
        "evil.test/",
        "evil.test#",
        "evil.test?",
        "evil.test:80",
        "user@evil.test",
        "evil.test\\",
        "evil.test ",
        "[::1]",
    ] {
        assert_expands(
            &url("https://${a}.example.test/"),
            &variables(&[("a", value)]),
            Err(INVALID),
        );
    }
    assert_expands(
        &url("https://${a}.example.test/x"),
        &variables(&[("a", "Sub")]),
        Ok(url("https://sub.example.test/x")),
    );
    // A value cannot supply the whole address, nor what separates a scheme from the rest.
    for (template, value, message) in [
        ("${a}", "https://evil.test/", INVALID),
        ("${a}example.test/", "https://", INVALID),
        ("${a}//example.test/", "https:", INVALID),
        ("https:${a}example.test/", "//evil.test/", INVALID),
        ("${a}://example.test/", "javascript", UNSUPPORTED),
        ("${a}://example.test/", "file", UNSUPPORTED),
        ("https://user${a}@example.test/", "", UNSUPPORTED),
        ("https://user${a}@example.test/", "name", UNSUPPORTED),
        ("https://user${a}@example.test/", ":secret", UNSUPPORTED),
        ("https://${a}@example.test/", "user:secret", UNSUPPORTED),
        ("https://example.test/${missing}", "", "Unavailable variable: missing"),
    ] {
        assert_expands(&url(template), &variables(&[("a", value)]), Err(message));
    }
    // A definition that leaves the scheme to a value gets the scheme the value names, if it is one
    // of the two.
    assert_expands(
        &url("${a}://example.test/"),
        &variables(&[("a", "HTTP")]),
        Ok(url("http://example.test/")),
    );
}

#[test]
fn urls_are_normalized_and_only_http_without_credentials_is_accepted() {
    // A definition without placeholders and its normalized form, or the message it is refused with.
    let cases: &[(&str, std::result::Result<&str, &str>)] = &[
        ("https://example.test", Ok("https://example.test/")),
        ("https://example.test:443/", Ok("https://example.test/")),
        ("http://example.test:80/x", Ok("http://example.test/x")),
        ("https://example.test:8443", Ok("https://example.test:8443/")),
        ("http://example.test:443/", Ok("http://example.test:443/")),
        ("https://example.test:80/", Ok("https://example.test:80/")),
        ("HTTP://EXAMPLE.TEST/Path", Ok("http://example.test/Path")),
        ("https://example.test/a/../b/./c", Ok("https://example.test/b/c")),
        ("https://example.test/a%2e%2e/b", Ok("https://example.test/a%2e%2e/b")),
        ("https://example.test\\a\\b", Ok("https://example.test/a/b")),
        ("https:example.test", Ok("https://example.test/")),
        ("https:/example.test", Ok("https://example.test/")),
        ("https:///example.test", Ok("https://example.test/")),
        ("https://exa mple.test/", Err(INVALID)),
        (" https://example.test/ ", Ok("https://example.test/")),
        ("https://example.test/\tx\ny", Ok("https://example.test/xy")),
        ("https://[::1]:8080/", Ok("https://[::1]:8080/")),
        ("https://[::ffff:1.2.3.4]/", Ok("https://[::ffff:102:304]/")),
        ("https://[0:0:0:0:0:0:0:1]/", Ok("https://[::1]/")),
        ("https://127.1/", Ok("https://127.0.0.1/")),
        ("https://0x7f.0.0.1/", Ok("https://127.0.0.1/")),
        ("https://2130706433/", Ok("https://127.0.0.1/")),
        ("https://ex%41mple.test/", Ok("https://example.test/")),
        ("https://münchen.test/", Ok("https://xn--mnchen-3ya.test/")),
        (
            "https://日本.test/パス?ク=エ#フ",
            Ok("https://xn--wgv71a.test/%E3%83%91%E3%82%B9?%E3%82%AF=%E3%82%A8#%E3%83%95"),
        ),
        (
            "https://example.test/?q=a b&c=d'e\"f<g>h`i",
            Ok("https://example.test/?q=a%20b&c=d%27e%22f%3Cg%3Eh`i"),
        ),
        ("https://example.test/p?q#f#g", Ok("https://example.test/p?q#f#g")),
        (
            "https://example.test/a|b{c}d`e",
            Ok("https://example.test/a|b%7Bc%7Dd%60e"),
        ),
        ("https://example.test/%zz%", Ok("https://example.test/%zz%")),
        ("https://a:b@example.test/", Err(UNSUPPORTED)),
        ("https://a@example.test/", Err(UNSUPPORTED)),
        ("https://:@example.test/", Ok("https://example.test/")),
        ("https://:b@example.test/", Err(UNSUPPORTED)),
        ("https://@example.test/", Ok("https://example.test/")),
        ("https://user:pa%73s@example.test/", Err(UNSUPPORTED)),
        ("ftp://example.test/", Err(UNSUPPORTED)),
        ("file:///tmp/foo", Err(UNSUPPORTED)),
        ("javascript:alert(1)", Err(UNSUPPORTED)),
        ("mailto:a@b", Err(UNSUPPORTED)),
        ("data:text/plain,x", Err(UNSUPPORTED)),
        ("about:blank", Err(UNSUPPORTED)),
        ("ws://example.test/", Err(UNSUPPORTED)),
        ("", Err(INVALID)),
        ("example.test", Err(INVALID)),
        ("//example.test", Err(INVALID)),
        ("/path", Err(INVALID)),
        ("https://", Err(INVALID)),
        ("https://example.test:99999/", Err(INVALID)),
        ("https://example.test:abc/", Err(INVALID)),
        ("https://example.test./", Ok("https://example.test./")),
        ("https://example.test/a b", Ok("https://example.test/a%20b")),
        ("https://example.test/#a b", Ok("https://example.test/#a%20b")),
        ("https://example.test/é", Ok("https://example.test/%C3%A9")),
        ("https://example.test/a//b///c", Ok("https://example.test/a//b///c")),
        ("https://example.test/..", Ok("https://example.test/")),
        ("https://example.test/%2E%2E/x", Ok("https://example.test/x")),
        ("http://[1::2", Err(INVALID)),
        ("https://example.test:0/", Ok("https://example.test:0/")),
        ("https://example.test:/", Ok("https://example.test/")),
        ("https://1.2.3/", Ok("https://1.2.0.3/")),
        ("https://1.2.3.4.5/", Err(INVALID)),
        ("https://256.1.1.1/", Err(INVALID)),
        ("https://example.test\u{3002}com/", Ok("https://example.test.com/")),
        ("https://faß.test/", Ok("https://xn--fa-hia.test/")),
        ("https://ＥＸＡＭＰＬＥ.test/", Ok("https://example.test/")),
        ("https://ex\u{ad}ample.test/", Ok("https://example.test/")),
        ("https://example.test/😀", Ok("https://example.test/%F0%9F%98%80")),
        ("HtTpS://example.test", Ok("https://example.test/")),
        ("https://example.test?", Ok("https://example.test/?")),
        ("https://example.test/?#", Ok("https://example.test/?#")),
        (
            "https://example.test/it's(a)*test!~",
            Ok("https://example.test/it's(a)*test!~"),
        ),
        (
            "https://example.test/\"quoted\"",
            Ok("https://example.test/%22quoted%22"),
        ),
        ("http://example.test/?x=1^2", Ok("http://example.test/?x=1^2")),
        ("https://xn--/", Err(INVALID)),
        ("http://example.test/\\..\\x", Ok("http://example.test/x")),
        ("http:\\\\example.test\\x", Ok("http://example.test/x")),
        ("https://example.test/\u{0}", Ok("https://example.test/")),
        ("https://exam\u{0}ple.test/", Err(INVALID)),
        ("https://example.test/a\u{7f}b", Ok("https://example.test/a%7Fb")),
        ("https://exa\u{7f}mple.test/", Err(INVALID)),
        ("http://localhost/", Ok("http://localhost/")),
        ("http://LOCALHOST:3000/a", Ok("http://localhost:3000/a")),
        ("http://[fe80::1%25eth0]/", Err(INVALID)),
        ("http://ex%2dample.test/", Ok("http://ex-ample.test/")),
        ("http://example.test%2f/", Err(INVALID)),
        ("http://example.test%00/", Err(INVALID)),
        ("http://ex<ample>.test/", Err(INVALID)),
        ("http://ex\\ample.test/", Ok("http://ex/ample.test/")),
        ("http://4294967295/", Ok("http://255.255.255.255/")),
        ("http://4294967296/", Err(INVALID)),
        ("http://017700000001/", Ok("http://127.0.0.1/")),
        ("http://1.2.3.08/", Err(INVALID)),
        ("http://foo.1/", Err(INVALID)),
        ("http://1.foo/", Ok("http://1.foo/")),
    ];
    for (definition, result) in cases {
        assert_expands(&url(definition), &CustomVariables::new(), result.map(url));
    }
}

#[test]
fn environment_names_are_upper_case_behind_a_fixed_prefix() {
    // The full Unicode upper-case mapping applies, in which one letter can become two or three.
    for (name, variable) in [
        ("repo:path", "GW_REPO_PATH"),
        ("repo:name", "GW_REPO_NAME"),
        ("git", "GW_GIT"),
        ("sha", "GW_SHA"),
        ("sha:abbr", "GW_SHA_ABBR"),
        ("branch", "GW_BRANCH"),
        ("file", "GW_FILE"),
        ("file:name", "GW_FILE_NAME"),
        ("submodule", "GW_SUBMODULE"),
        ("input:1", "GW_INPUT_1"),
        ("input:8:sha", "GW_INPUT_8_SHA"),
        ("", "GW_"),
        (":", "GW__"),
        ("a:b:c", "GW_A_B_C"),
        ("straße", "GW_STRASSE"),
        ("ǆ", "GW_Ǆ"),
        ("ŉ", "GW_ʼN"),
        ("ΐ", "GW_Ι\u{308}\u{301}"),
        ("ı", "GW_I"),
        ("İ", "GW_İ"),
        ("ﬁ", "GW_FI"),
        ("mixed Case-1_2", "GW_MIXED CASE-1_2"),
        ("a=b", "GW_A=B"),
        ("ᾳ", "GW_ΑΙ"),
        ("ς", "GW_Σ"),
        ("😀", "GW_😀"),
        ("x\u{0}y", "GW_X\u{0}Y"),
    ] {
        assert_eq!(command_environment_name(name), variable, "{name:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Names a hostile repository chooses.
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn names_chosen_by_a_repository_stay_data_for_every_kind_of_command() {
    let f = fixture().await;
    let head = f.repository.head().await;
    let arguments = write_script(f.tools(), "arguments.sh", ARGUMENTS);
    let directory = "Café '$() ; repository";

    // Files: tracked, untracked, in a directory, and with a name as long as a file system allows.
    let long_name = "f".repeat(255);
    let long_option = format!("-{}", "o".repeat(254));
    let files: Vec<(&str, String)> = vec![
        ("-rf", "https://example.test/blob/-rf?name=-rf".to_owned()),
        (
            "--output=pwned",
            "https://example.test/blob/--output%3Dpwned?name=--output%3Dpwned".to_owned(),
        ),
        ("-", "https://example.test/blob/-?name=-".to_owned()),
        (
            "a b'c\"d$(touch pwned)`touch pwned`;&|<>*?[x]!#\\",
            "https://example.test/blob/a%20b'c%22d%24(touch%20pwned)%60touch%20pwned%60%3B%26%7C%3C%3E*%3F%5Bx%5D!%23%5C?name=a%20b%27c%22d%24(touch%20pwned)%60touch%20pwned%60%3B%26%7C%3C%3E*%3F%5Bx%5D!%23%5C".to_owned(),
        ),
        (
            "line\nbreak",
            "https://example.test/blob/line%0Abreak?name=line%0Abreak".to_owned(),
        ),
        (
            "tab\there",
            "https://example.test/blob/tab%09here?name=tab%09here".to_owned(),
        ),
        (
            "日本語 ファイル.txt",
            "https://example.test/blob/%E6%97%A5%E6%9C%AC%E8%AA%9E%20%E3%83%95%E3%82%A1%E3%82%A4%E3%83%AB.txt?name=%E6%97%A5%E6%9C%AC%E8%AA%9E%20%E3%83%95%E3%82%A1%E3%82%A4%E3%83%AB.txt".to_owned(),
        ),
        (
            "dir with space/-n",
            "https://example.test/blob/dir%20with%20space%2F-n?name=-n".to_owned(),
        ),
        (
            "not-an-option/x-",
            "https://example.test/blob/not-an-option%2Fx-?name=x-".to_owned(),
        ),
        (
            long_name.as_str(),
            format!("https://example.test/blob/{long_name}?name={long_name}"),
        ),
        (
            long_option.as_str(),
            format!("https://example.test/blob/{long_option}?name={long_option}"),
        ),
    ];
    for (index, (path, _)) in files.iter().enumerate() {
        f.repository.write(path, "content\n");
        // Every other file is committed; the rest stay untracked.
        if index % 2 == 0 {
            f.repository.git(&["add", "--", path]).await;
        }
    }
    f.repository.git(&["commit", "--quiet", "-m", "Hostile names"]).await;
    let head_after = f.repository.head().await;

    let file_script = f
        .save(definition(
            CustomTarget::File,
            bash("printf '%s\\036%s\\036%s\\036%s' \"$GW_FILE\" \"$GW_FILE_NAME\" \"$GW_REPO_NAME\" \"$GW_REPO_PATH\""),
        ))
        .await;
    let file_program = f
        .save(definition(
            CustomTarget::File,
            process(
                "/bin/sh",
                &[&arguments, "${file}", "${file:name}", "--path=${file}", "${repo:name}"],
            ),
        ))
        .await;
    // A program that is given the path alone, the name alone, and neither.
    let path_program = f
        .save(definition(
            CustomTarget::File,
            process("/bin/sh", &[&arguments, "--", "${file}"]),
        ))
        .await;
    let name_program = f
        .save(definition(
            CustomTarget::File,
            process("/bin/sh", &[&arguments, "--name=${file:name}"]),
        ))
        .await;
    let indifferent_program = f
        .save(definition(
            CustomTarget::File,
            process("/bin/sh", &[&arguments, "${repo:name}", "${sha:abbr}"]),
        ))
        .await;
    let file_address = f
        .save(definition(
            CustomTarget::File,
            url("https://example.test/blob/${file}?name=${file:name}"),
        ))
        .await;
    // What the window reviewed before stays reviewed when a later request is refused.
    let kept = f
        .preview(&file_script, CustomTarget::File, "value.txt", &[])
        .await
        .unwrap();
    let dashed = f.preview(&file_script, CustomTarget::File, "-rf", &[]).await;
    assert_eq!(expected(dashed.unwrap_err()), option_like("-rf"));
    assert!(f.service.repository_for(1, &kept.token).is_ok());
    // A message quotes at most 80 characters of a name.
    let refusal_of = |value: &str| match value.char_indices().nth(80) {
        Some((end, _)) => option_like(&format!("{}…", &value[..end])),
        None => option_like(value),
    };
    let mut refused = 0;
    for (path, address) in &files {
        let name = path.rsplit('/').next().unwrap();
        // The values are what they are; it is the command that is not made for them.
        let values = f.context(CustomTarget::File, path).await.unwrap();
        assert_eq!(values.get("file"), Some(*path));
        assert_eq!(values.get("file:name"), Some(name));
        // The message quotes the path when that is what begins with the dash, else the name.
        let dashed_path = path.starts_with('-');
        let dashed = dashed_path || name.starts_with('-');
        let refusal = refusal_of(if dashed_path { path } else { name });

        // A script is given every value, so it is refused for either.
        let script = f.preview(&file_script, CustomTarget::File, path, &[]).await;
        // A program is refused for the values its definition names.
        let program = f.preview(&file_program, CustomTarget::File, path, &[]).await;
        let by_path = f.preview(&path_program, CustomTarget::File, path, &[]).await;
        let by_name = f.preview(&name_program, CustomTarget::File, path, &[]).await;
        if dashed {
            refused += 1;
            assert_eq!(expected(script.unwrap_err()), refusal, "{path:?}");
            assert_eq!(expected(program.unwrap_err()), refusal, "{path:?}");
            assert_eq!(expected(by_name.unwrap_err()), refusal_of(name), "{path:?}");
        } else {
            let preview = script.unwrap();
            sample("customPreviewSchema", &preview);
            let outcome = run(&preview).await;
            assert!(outcome.succeeded, "{}", outcome.message);
            let seen: Vec<&str> = outcome.output.split(SEPARATOR).collect();
            assert_eq!(seen, [*path, name, directory, text(&f.repository.path).as_str()]);

            let preview = program.unwrap();
            sample("customPreviewSchema", &preview);
            assert_eq!(
                preview.action,
                process(
                    "/bin/sh",
                    &[&arguments, path, name, &format!("--path={path}"), directory]
                )
            );
            let outcome = run(&preview).await;
            assert!(outcome.succeeded, "{}", outcome.message);
            assert_eq!(
                arguments_seen(&outcome.output),
                [*path, name, &format!("--path={path}"), directory]
            );
            assert_eq!(
                arguments_seen(&run(&by_name.unwrap()).await.output),
                [format!("--name={name}")]
            );
        }
        if dashed_path {
            assert_eq!(expected(by_path.unwrap_err()), refusal, "{path:?}");
        } else {
            // `dir with space/-n`: the path does not begin with a dash, and the name is not given.
            assert_eq!(arguments_seen(&run(&by_path.unwrap()).await.output), ["--", *path]);
        }

        // A program that is given neither runs on any file, and a URL has no options.
        let preview = f
            .preview(&indifferent_program, CustomTarget::File, path, &[])
            .await
            .unwrap();
        assert_eq!(
            arguments_seen(&run(&preview).await.output),
            [directory, &head_after[..7]]
        );
        let preview = f.preview(&file_address, CustomTarget::File, path, &[]).await.unwrap();
        sample("customPreviewSchema", &preview);
        assert_eq!(preview.action, url(address), "{path:?}");
    }
    assert_eq!(refused, 5);

    // Branches: Git accepts every one of these names.
    let branches = [
        ("refs/heads/-x", "-x", "https://example.test/tree/-x?ref=-x"),
        (
            "refs/heads/--upload-pack=touch${IFS}pwned",
            "--upload-pack=touch${IFS}pwned",
            "https://example.test/tree/--upload-pack%3Dtouch%24%7BIFS%7Dpwned?ref=--upload-pack%3Dtouch%24%7BIFS%7Dpwned",
        ),
        (
            "refs/remotes/-o/topic",
            "-o/topic",
            "https://example.test/tree/-o%2Ftopic?ref=-o%2Ftopic",
        ),
        (
            "refs/heads/$(touch${IFS}pwned);`touch${IFS}pwned`;'\"&|<>",
            "$(touch${IFS}pwned);`touch${IFS}pwned`;'\"&|<>",
            "https://example.test/tree/%24(touch%24%7BIFS%7Dpwned)%3B%60touch%24%7BIFS%7Dpwned%60%3B'%22%26%7C%3C%3E?ref=%24(touch%24%7BIFS%7Dpwned)%3B%60touch%24%7BIFS%7Dpwned%60%3B%27%22%26%7C%3C%3E",
        ),
        (
            "refs/heads/日本語/ブランチ",
            "日本語/ブランチ",
            "https://example.test/tree/%E6%97%A5%E6%9C%AC%E8%AA%9E%2F%E3%83%96%E3%83%A9%E3%83%B3%E3%83%81?ref=%E6%97%A5%E6%9C%AC%E8%AA%9E%2F%E3%83%96%E3%83%A9%E3%83%B3%E3%83%81",
        ),
        (
            "refs/remotes/origin/-x;$(id)",
            "origin/-x;$(id)",
            "https://example.test/tree/origin%2F-x%3B%24(id)?ref=origin%2F-x%3B%24(id)",
        ),
    ];
    let branch_script = f
        .save(definition(
            CustomTarget::Branch,
            bash("printf '%s\\036%s' \"$GW_BRANCH\" \"$GW_SHA\""),
        ))
        .await;
    let branch_program = f
        .save(definition(
            CustomTarget::Branch,
            process("/bin/sh", &[&arguments, "${branch}", "--branch=${branch}", "${sha}"]),
        ))
        .await;
    let commit_of_branch = f
        .save(definition(
            CustomTarget::Branch,
            process("/bin/sh", &[&arguments, "${sha}"]),
        ))
        .await;
    let branch_address = f
        .save(definition(
            CustomTarget::Branch,
            url("https://example.test/tree/${branch}?ref=${branch}"),
        ))
        .await;
    for (reference, name, address) in branches {
        f.repository.git(&["update-ref", reference, &head]).await;
        let values = f.context(CustomTarget::Branch, reference).await.unwrap();
        assert_eq!(values.get("branch"), Some(name));
        assert_eq!(values.get("sha"), Some(head.as_str()));

        let script = f.preview(&branch_script, CustomTarget::Branch, reference, &[]).await;
        let program = f.preview(&branch_program, CustomTarget::Branch, reference, &[]).await;
        if name.starts_with('-') {
            assert_eq!(expected(script.unwrap_err()), option_like(name), "{reference}");
            assert_eq!(expected(program.unwrap_err()), option_like(name), "{reference}");
        } else {
            let preview = script.unwrap();
            sample("customPreviewSchema", &preview);
            let outcome = run(&preview).await;
            assert!(outcome.succeeded, "{}", outcome.message);
            assert_eq!(outcome.output, format!("{name}{SEPARATOR}{head}"));

            let outcome = run(&program.unwrap()).await;
            assert!(outcome.succeeded, "{}", outcome.message);
            assert_eq!(
                arguments_seen(&outcome.output),
                [name, &format!("--branch={name}"), head.as_str()]
            );
        }

        // The commit of such a branch has an ordinary name.
        let preview = f
            .preview(&commit_of_branch, CustomTarget::Branch, reference, &[])
            .await
            .unwrap();
        assert_eq!(arguments_seen(&run(&preview).await.output), [head.as_str()]);
        let preview = f
            .preview(&branch_address, CustomTarget::Branch, reference, &[])
            .await
            .unwrap();
        assert_eq!(preview.action, url(address), "{reference}");
    }

    // Gitlinks.
    let submodule_script = f
        .save(definition(
            CustomTarget::Submodule,
            bash("printf '%s' \"$GW_SUBMODULE\""),
        ))
        .await;
    let submodule_program = f
        .save(definition(
            CustomTarget::Submodule,
            process("/bin/sh", &[&arguments, "${submodule}"]),
        ))
        .await;
    for gitlink in ["-sub $(touch pwned)", "sub $(touch pwned) -x"] {
        f.repository
            .git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},{gitlink}"),
            ])
            .await;
        let script = f
            .preview(&submodule_script, CustomTarget::Submodule, gitlink, &[])
            .await;
        let program = f
            .preview(&submodule_program, CustomTarget::Submodule, gitlink, &[])
            .await;
        if gitlink.starts_with('-') {
            assert_eq!(expected(script.unwrap_err()), option_like(gitlink));
            assert_eq!(expected(program.unwrap_err()), option_like(gitlink));
        } else {
            let preview = script.unwrap();
            sample("customPreviewSchema", &preview);
            assert_eq!(run(&preview).await.output, gitlink);
            assert_eq!(arguments_seen(&run(&program.unwrap()).await.output), [gitlink]);
        }
    }

    // A commit and the repository itself, through a program, a script and a URL.
    let commit_program = f
        .save(definition(
            CustomTarget::Commit,
            process("/bin/sh", &[&arguments, "${sha}", "${sha:abbr}", "${repo:path}"]),
        ))
        .await;
    let preview = f
        .preview(&commit_program, CustomTarget::Commit, &head, &[])
        .await
        .unwrap();
    sample("customPreviewSchema", &preview);
    assert_eq!(
        arguments_seen(&run(&preview).await.output),
        [head.as_str(), &head[..7], text(&f.repository.path).as_str()]
    );
    let repository_address = f
        .save(definition(
            CustomTarget::Repository,
            url("https://example.test/blob/${repo:name}?name=${repo:name}"),
        ))
        .await;
    let preview = f
        .preview(&repository_address, CustomTarget::Repository, "", &[])
        .await
        .unwrap();
    sample("customPreviewSchema", &preview);
    assert_eq!(
        preview.action,
        url("https://example.test/blob/Caf%C3%A9%20'%24()%20%3B%20repository?name=Caf%C3%A9%20%27%24()%20%3B%20repository")
    );

    // No name did anything: the one file called `--output=pwned` is the file the test wrote.
    assert!(!f.repository.path.join("pwned").exists());
    assert!(!f.tools().join("pwned").exists());
    assert_eq!(f.repository.head().await, head_after);
}

/// A clone takes the name of the folder from the address, so it is not the user's either. A command
/// that has nothing to do with the name still runs, and what the user typed is an option if they
/// typed one.
#[test]
fn the_name_of_the_repository_counts_as_its_own_choice_and_what_the_user_typed_does_not() {
    let values = variables(&[("repo:name", "-rf"), ("repo:path", "/tmp/-rf"), ("input:1", "--force")]);
    for refused in [
        bash("tool \"$GW_REPO_NAME\""),
        process("/tool", &["--name", "${repo:name}"]),
        process("${repo:name}", &[]),
    ] {
        assert_eq!(
            expected(refuse_option_like_names(&refused, &values).unwrap_err()),
            option_like("-rf"),
            "{refused:?}"
        );
    }
    for accepted in [
        bash("tool \"$GW_REPO_PATH\" $GW_INPUT_1"),
        process("/tool", &["${repo:path}", "${input:1}"]),
        url("https://example.test/${repo:name}"),
    ] {
        assert!(refuse_option_like_names(&accepted, &values).is_ok(), "{accepted:?}");
    }
}

#[test]
fn a_program_can_use_a_display_that_needs_a_cookie() {
    let source = ["DISPLAY", "XAUTHORITY", "SECRET"].map(|name| (OsString::from(name), OsString::from("value")));
    let inherited = crate::process::selected_environment_from(&INHERITED_ENVIRONMENT, source);
    let names: Vec<&str> = inherited.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["DISPLAY", "XAUTHORITY"]);
}

#[test]
fn only_a_leading_dash_makes_a_value_look_like_an_option() {
    for refused in ["-", "--", "-x", "--option=value", "-rf", "- x", "-\n", "-日本"] {
        assert_eq!(
            expected(refuse_option_like(refused).unwrap_err()),
            option_like(refused),
            "{refused:?}"
        );
    }
    // Other dashes are not what a program reads options by, and a dash further on is in a name.
    for accepted in [
        "",
        " -x",
        "x-",
        "a-b",
        "\u{2013}x",
        "\u{2212}x",
        "\u{2010}x",
        "+x",
        "/-x",
        "./-x",
        "\"-x",
        "'-x",
        "\t-x",
        "\n-x",
    ] {
        assert!(refuse_option_like(accepted).is_ok(), "{accepted:?}");
    }
    // A long value is quoted up to 80 characters, and no character is cut in half.
    let long = format!("-{}", "v".repeat(200));
    assert_eq!(
        expected(refuse_option_like(&long).unwrap_err()),
        option_like(&format!("-{}…", "v".repeat(79)))
    );
    let exact = format!("-{}", "v".repeat(79));
    assert_eq!(expected(refuse_option_like(&exact).unwrap_err()), option_like(&exact));
    let wide = format!("-{}", "😀".repeat(60));
    assert_eq!(
        expected(refuse_option_like(&wide).unwrap_err()),
        option_like(&format!("-{}…", "😀".repeat(39)))
    );
}

// ---------------------------------------------------------------------------------------------
// Bounds.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_expanded_command_keeps_the_bounds_of_a_definition_and_refuses_nul() {
    const OVERSIZED: &str = "Expanded command exceeds the supported size. Shorten its arguments or inputs.";
    let f = fixture().await;
    let text_field = || vec![field(CustomFieldKind::Text, "Text", false)];
    let script = f
        .save(CustomDefinition {
            fields: text_field(),
            ..definition(CustomTarget::Repository, bash("printf '%s' \"$GW_INPUT_1\""))
        })
        .await;
    let program = f
        .save(CustomDefinition {
            fields: text_field(),
            ..definition(CustomTarget::Repository, process("/tool", &["--value=${input:1}"]))
        })
        .await;
    let executable = f
        .save(CustomDefinition {
            fields: text_field(),
            ..definition(CustomTarget::Repository, process("${input:1}", &[]))
        })
        .await;
    let address = f
        .save(CustomDefinition {
            fields: text_field(),
            ..definition(CustomTarget::Repository, url("https://example.test/?q=${input:1}"))
        })
        .await;
    let attempt = |command: &CustomCommand, input: String| {
        let command = command.clone();
        let f = &f;
        async move {
            f.preview(&command, CustomTarget::Repository, "", &[&input])
                .await
                .map_err(expected)
        }
    };
    let oversized = Err(invalid_request(OVERSIZED));

    // A value of a script: 32,768 characters, of whatever plane.
    assert!(attempt(&script, "x".repeat(32_768)).await.is_ok());
    assert!(attempt(&script, "😀".repeat(32_768)).await.is_ok());
    assert_eq!(attempt(&script, "x".repeat(32_769)).await, oversized);
    assert_eq!(attempt(&script, "😀".repeat(32_769)).await, oversized);
    // An argument of a program: 4,096, counting what the definition wrote around the value.
    assert!(attempt(&program, "x".repeat(4096 - "--value=".len())).await.is_ok());
    assert_eq!(attempt(&program, "x".repeat(4097 - "--value=".len())).await, oversized);
    assert!(attempt(&program, "é".repeat(4096 - "--value=".len())).await.is_ok());
    assert!(attempt(&program, "😀".repeat(4096 - "--value=".len())).await.is_ok());
    // An executable: 1 to 4,096.
    assert!(attempt(&executable, "x".repeat(4096)).await.is_ok());
    assert_eq!(attempt(&executable, "x".repeat(4097)).await, oversized);
    assert_eq!(attempt(&executable, String::new()).await, oversized);
    // A URL: 8,192 once the value is encoded.
    assert!(attempt(&address, "é".repeat(1361)).await.is_ok());
    assert_eq!(attempt(&address, "é".repeat(1362)).await, oversized);
    // A NUL cannot be an argument, an environment value or part of a reviewed value.
    for command in [&script, &program, &executable, &address] {
        assert_eq!(attempt(command, "a\u{0}b".to_owned()).await, oversized);
    }

    // A refused preview leaves the window's earlier one in place.
    let kept = attempt(&script, "kept".to_owned()).await.unwrap();
    assert_eq!(attempt(&script, "x".repeat(32_769)).await, oversized);
    assert!(f.service.repository_for(1, &kept.token).is_ok());

    // More than 64 arguments cannot come out of an expansion: a value is one argument.
    let many: Vec<&str> = vec!["${input:1}"; 64];
    let widest = f
        .save(CustomDefinition {
            fields: text_field(),
            ..definition(CustomTarget::Repository, process("/tool", &many))
        })
        .await;
    let preview = attempt(&widest, "a b c".to_owned()).await.unwrap();
    assert_eq!(preview.action, process("/tool", &vec!["a b c"; 64]));
}

#[test]
fn requests_and_previews_are_checked_as_the_contract_checks_them() {
    let id = "123e4567-e89b-42d3-a456-426614174000";
    let repository = format!("repo-{}", "a".repeat(64));
    let context = json!({ "repositoryId": repository, "target": "repository", "value": "" });
    let request = json!({ "commandId": id, "context": context, "inputs": [] });
    let preview = json!({
        "token": id,
        "name": "Status",
        "cwd": "/repository",
        "action": { "kind": "bash", "script": "git status" },
        "variables": { "repo:path": "/repository" }
    });
    let with = |base: &Value, change: &dyn Fn(&mut Value)| {
        let mut value = base.clone();
        change(&mut value);
        value
    };
    let without = |base: &Value, key: &str| {
        let mut value = base.clone();
        value.as_object_mut().unwrap().remove(key);
        value
    };
    fn accepted<T: serde::de::DeserializeOwned + Validate>(value: &Value) -> bool {
        serde_json::from_value::<T>(value.clone()).is_ok_and(|parsed| parsed.validate().is_ok())
    }

    let contexts: Vec<(Value, bool)> = vec![
        (context.clone(), true),
        (with(&context, &|value| value["target"] = json!("commit")), true),
        (with(&context, &|value| value["target"] = json!("branch")), true),
        (with(&context, &|value| value["target"] = json!("file")), true),
        (with(&context, &|value| value["target"] = json!("submodule")), true),
        (with(&context, &|value| value["value"] = json!("v".repeat(4096))), true),
        (with(&context, &|value| value["value"] = json!("😀".repeat(2048))), true),
        (with(&context, &|value| value["value"] = json!("-rf $(id)\n`id`")), true),
        (with(&context, &|value| value["cwd"] = json!("/")), false),
        (
            with(&context, &|value| value["repositoryId"] = json!("repository")),
            false,
        ),
        (with(&context, &|value| value["repositoryId"] = json!(null)), false),
        (
            with(&context, &|value| {
                value["repositoryId"] = json!(format!("repo-{}", "A".repeat(64)))
            }),
            false,
        ),
        (
            with(&context, &|value| {
                value["repositoryId"] = json!(format!("repo-{}", "a".repeat(63)))
            }),
            false,
        ),
        (
            with(&context, &|value| {
                value["repositoryId"] = json!(format!("repo-{}", "a".repeat(65)))
            }),
            false,
        ),
        (
            with(&context, &|value| {
                value["repositoryId"] = json!(format!("repo-{}\n", "a".repeat(64)))
            }),
            false,
        ),
        (without(&context, "repositoryId"), false),
        (with(&context, &|value| value["target"] = json!("tag")), false),
        (with(&context, &|value| value["target"] = json!("Repository")), false),
        (with(&context, &|value| value["target"] = json!(null)), false),
        (without(&context, "target"), false),
        (with(&context, &|value| value["value"] = json!("v".repeat(4097))), false),
        (
            with(&context, &|value| value["value"] = json!("😀".repeat(4097))),
            false,
        ),
        (with(&context, &|value| value["value"] = json!("a\u{0}b")), false),
        (with(&context, &|value| value["value"] = json!(null)), false),
        (with(&context, &|value| value["value"] = json!(1)), false),
        (without(&context, "value"), false),
        (json!(null), false),
        (json!([]), false),
    ];
    let mut requests: Vec<(Value, bool)> = vec![
        (request.clone(), true),
        (
            with(&request, &|value| value["inputs"] = json!(vec!["i".repeat(4096); 8])),
            true,
        ),
        (
            with(&request, &|value| {
                value["inputs"] = json!(["", " ", "-rf", "$(id)", "a\nb"])
            }),
            true,
        ),
        (
            with(&request, &|value| value["commandId"] = json!(id.to_uppercase())),
            true,
        ),
        (with(&request, &|value| value["commandId"] = json!("command")), false),
        (with(&request, &|value| value["commandId"] = json!(null)), false),
        (
            with(&request, &|value| value["commandId"] = json!(format!("{id}\n"))),
            false,
        ),
        (
            with(&request, &|value| {
                value["commandId"] = json!("123e4567-e89b-02d3-a456-426614174000")
            }),
            false,
        ),
        (without(&request, "commandId"), false),
        (with(&request, &|value| value["script"] = json!("git push")), false),
        (without(&request, "context"), false),
        (without(&request, "inputs"), false),
        (with(&request, &|value| value["inputs"] = json!(null)), false),
        (with(&request, &|value| value["inputs"] = json!(vec![""; 9])), false),
        (
            with(&request, &|value| value["inputs"] = json!(["i".repeat(4097)])),
            false,
        ),
        (with(&request, &|value| value["inputs"] = json!(["a\u{0}b"])), false),
        (with(&request, &|value| value["inputs"] = json!([1])), false),
        (with(&request, &|value| value["inputs"] = json!([null])), false),
        (with(&request, &|value| value["inputs"] = json!("text")), false),
    ];
    for (context, verdict) in &contexts {
        assert_eq!(accepted::<CustomContext>(context), *verdict, "{context}");
        // A request is as good as its context.
        requests.push((with(&request, &|value| value["context"] = context.clone()), *verdict));
    }
    for (request, verdict) in &requests {
        assert_eq!(accepted::<CustomPreviewRequest>(request), *verdict, "{request}");
    }

    let previews: Vec<(Value, bool)> = vec![
        (preview.clone(), true),
        (with(&preview, &|value| value["waitForExit"] = json!(false)), true),
        (with(&preview, &|value| value["showOutput"] = json!("on-error")), true),
        (with(&preview, &|value| value["showOutput"] = json!("always")), true),
        (with(&preview, &|value| value["name"] = json!("")), true),
        (with(&preview, &|value| value["name"] = json!("n".repeat(100))), true),
        (with(&preview, &|value| value["cwd"] = json!("c".repeat(32_768))), true),
        (with(&preview, &|value| value["variables"] = json!({})), true),
        (
            with(&preview, &|value| {
                value["variables"]["input:1"] = json!("v".repeat(32_768))
            }),
            true,
        ),
        (
            with(&preview, &|value| value["variables"]["n".repeat(100)] = json!("")),
            true,
        ),
        (
            with(
                &preview,
                &|value| {
                    value["action"] =
                        json!({ "kind": "process", "executable": "x", "args": vec!["a".repeat(4096); 64] })
                },
            ),
            true,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "url", "url": "u".repeat(8192) })
            }),
            true,
        ),
        (with(&preview, &|value| value["waitForExit"] = json!(null)), false),
        (with(&preview, &|value| value["showOutput"] = json!(null)), false),
        (with(&preview, &|value| value["showOutput"] = json!("never")), false),
        (with(&preview, &|value| value["token"] = json!("token")), false),
        (with(&preview, &|value| value["name"] = json!("n".repeat(101))), false),
        (with(&preview, &|value| value["name"] = json!("a\u{0}")), false),
        (with(&preview, &|value| value["cwd"] = json!("c".repeat(32_769))), false),
        (with(&preview, &|value| value["cwd"] = json!("a\u{0}b")), false),
        (
            with(&preview, &|value| {
                value["variables"]["input:1"] = json!("v".repeat(32_769))
            }),
            false,
        ),
        (
            with(&preview, &|value| value["variables"]["input:1"] = json!("a\u{0}b")),
            false,
        ),
        (with(&preview, &|value| value["variables"]["input:1"] = json!(1)), false),
        (
            with(&preview, &|value| value["variables"]["n".repeat(101)] = json!("")),
            false,
        ),
        (with(&preview, &|value| value["variables"] = json!([])), false),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "bash", "script": "" })
            }),
            false,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "bash", "script": "s".repeat(16_385) })
            }),
            false,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "process", "executable": "", "args": [] })
            }),
            false,
        ),
        (
            with(
                &preview,
                &|value| value["action"] = json!({ "kind": "process", "executable": "x", "args": ["a".repeat(4097)] }),
            ),
            false,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "process", "executable": "x", "args": vec![""; 65] })
            }),
            false,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "process", "executable": "x", "args": ["a\u{0}b"] })
            }),
            false,
        ),
        (
            with(&preview, &|value| {
                value["action"] = json!({ "kind": "url", "url": "u".repeat(8193) })
            }),
            false,
        ),
        (with(&preview, &|value| value["output"] = json!("")), false),
        (without(&preview, "variables"), false),
        (without(&preview, "token"), false),
        (without(&preview, "cwd"), false),
        (without(&preview, "action"), false),
        (without(&preview, "name"), false),
    ];
    for (preview, verdict) in &previews {
        assert_eq!(accepted::<CustomPreview>(preview), *verdict, "{preview}");
    }

    let parsed: CustomPreviewRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(sample("customPreviewRequestSchema", &parsed), request);
    assert_eq!(sample("customContextSchema", &parsed.context), request["context"]);
}

/// The contract measures a text in Unicode code points: its `z.string().max(n)` counts a surrogate
/// pair once. A text of characters outside the Basic Multilingual Plane is as long as the number of
/// its characters, not twice that.
#[test]
fn a_text_limit_counts_code_points() {
    let id = "123e4567-e89b-42d3-a456-426614174000";
    let context =
        |value: String| json!({ "repositoryId": format!("repo-{}", "a".repeat(64)), "target": "file", "value": value });
    let preview = |action: Value, name: String, value: String| json!({ "token": id, "name": "Emoji", "cwd": "/repository", "action": action, "variables": { name: value } });
    let script = json!({ "kind": "bash", "script": "true" });
    fn accepted<T: serde::de::DeserializeOwned + Validate>(value: &Value) -> bool {
        serde_json::from_value::<T>(value.clone()).is_ok_and(|parsed| parsed.validate().is_ok())
    }
    // Every one of these is accepted by the schema it is named for.
    let mut refused = Vec::new();
    for (limit, value) in [(2049, context("😀".repeat(2049))), (4096, context("😀".repeat(4096)))] {
        if !accepted::<CustomContext>(&value) {
            refused.push(format!("a target of {limit} characters"));
        }
        let request = json!({ "commandId": id, "context": value, "inputs": ["😀".repeat(limit)] });
        if !accepted::<CustomPreviewRequest>(&request) {
            refused.push(format!("an input of {limit} characters"));
        }
    }
    for (what, value) in [
        (
            "a value of 32768 characters",
            preview(script.clone(), "input:1".to_owned(), "😀".repeat(32_768)),
        ),
        (
            "a value name of 100 characters",
            preview(script.clone(), "😀".repeat(100), String::new()),
        ),
        (
            "a command name of 100 characters",
            json!({ "token": id, "name": "😀".repeat(100), "cwd": "/", "action": script, "variables": {} }),
        ),
        (
            "a program and an argument of 4096 characters",
            preview(
                json!({ "kind": "process", "executable": "😀".repeat(4096), "args": ["😀".repeat(4096)] }),
                "input:1".to_owned(),
                String::new(),
            ),
        ),
        (
            "a script of 16384 characters",
            preview(
                json!({ "kind": "bash", "script": "😀".repeat(16_384) }),
                "input:1".to_owned(),
                String::new(),
            ),
        ),
        (
            "a URL of 8192 characters",
            preview(
                json!({ "kind": "url", "url": "😀".repeat(8192) }),
                "input:1".to_owned(),
                String::new(),
            ),
        ),
    ] {
        if !accepted::<CustomPreview>(&value) {
            refused.push(what.to_owned());
        }
    }
    // One character more is refused by both measures.
    assert!(!accepted::<CustomContext>(&context("😀".repeat(4097))));
    assert_eq!(refused, Vec::<String>::new());
}

#[test]
fn values_keep_their_order_and_are_an_object_on_the_wire() {
    let mut values = CustomVariables::new();
    assert!(values.is_empty());
    values.set("repo:path", "/repository");
    values.set("sha", "");
    values.set("input:1", "one");
    values.set("sha", "abc");
    assert_eq!(values.len(), 3);
    assert_eq!(values.get("sha"), Some("abc"));
    assert!(values.contains("input:1") && !values.contains("input:2"));
    // A value set again keeps its place.
    assert_eq!(
        serde_json::to_string(&values).unwrap(),
        r#"{"repo:path":"/repository","sha":"abc","input:1":"one"}"#
    );
    let parsed: CustomVariables = serde_json::from_str(r#"{"b":"1","a":"2","b":"3"}"#).unwrap();
    assert_eq!(parsed.iter().collect::<Vec<_>>(), [("b", "3"), ("a", "2")]);
    assert_eq!(parsed, variables(&[("b", "3"), ("a", "2")]));
    assert!(serde_json::from_str::<CustomVariables>(r#"{"a":1}"#).is_err());
    assert!(serde_json::from_str::<CustomVariables>(r#"["a"]"#).is_err());
}

// ---------------------------------------------------------------------------------------------
// The lifetime of a preview.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_preview_lasts_five_minutes_and_a_window_holds_one() {
    let f = fixture().await;
    let summary = f.summary().await;
    let request = || f.request(&summary, &f.command, CustomTarget::Repository, "", &[]);
    let expired = stale("Preview expired. Review the command again.");

    let first = f.service.preview(1, &summary, request()).await.unwrap();
    let other = f.service.preview(2, &summary, request()).await.unwrap();
    assert_ne!(first.token, other.token);
    assert!(uuid::Uuid::parse_str(&first.token).is_ok());
    // A new preview replaces the window's earlier one and leaves other windows alone.
    let second = f.service.preview(1, &summary, request()).await.unwrap();
    assert_eq!(
        expected(f.service.repository_for(1, &first.token).unwrap_err()),
        expired
    );
    assert_eq!(f.service.repository_for(1, &second.token).unwrap(), summary.id);
    assert_eq!(f.service.repository_for(2, &other.token).unwrap(), summary.id);
    assert_eq!(
        expected(f.service.repository_for(1, "no such token").unwrap_err()),
        expired
    );

    f.advance(time::Duration::minutes(5));
    assert_eq!(f.service.repository_for(1, &second.token).unwrap(), summary.id);
    f.advance(time::Duration::milliseconds(1));
    assert_eq!(
        expected(f.service.repository_for(1, &second.token).unwrap_err()),
        expired
    );
    assert_eq!(
        expected(f.service.consume(1, &second.token, &summary).await.unwrap_err()),
        expired
    );
    assert_eq!(
        expected(f.service.consume(2, &other.token, &summary).await.unwrap_err()),
        expired
    );
    // A preview made now is good from now.
    let fresh = f.service.preview(1, &summary, request()).await.unwrap();
    assert_eq!(f.service.consume(1, &fresh.token, &summary).await.unwrap(), fresh);
}

// ---------------------------------------------------------------------------------------------
// The run.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn hands_a_url_to_the_caller_and_starts_nothing() {
    let f = fixture().await;
    let search = f
        .save(CustomDefinition {
            fields: vec![field(CustomFieldKind::Text, "Query", true)],
            ..definition(
                CustomTarget::Repository,
                url("HTTPS://Example.test/search?q=${input:1}&sha=${sha:abbr}"),
            )
        })
        .await;
    let preview = f
        .preview(&search, CustomTarget::Repository, "", &["a&b #1"])
        .await
        .unwrap();
    let head = f.repository.head().await;
    let address = format!("https://example.test/search?q=a%26b%20%231&sha={}", &head[..7]);
    assert_eq!(preview.action, url(&address));
    sample("customPreviewSchema", &preview);
    let reviewed = f.service.consume(1, &preview.token, &f.summary().await).await.unwrap();

    // The facade passes the desktop shell's "open in browser"; the service never opens anything.
    let shell = Arc::new(FakeShell::new());
    let opener = Arc::clone(&shell);
    let running = start_opening(&reviewed, TEST_TIMEOUT, move |address| async move {
        opener.open_external(&address).await
    });
    let (outcome, record) = running.finish().await;
    assert_eq!(
        outcome,
        OperationOutcome::succeeded("Opened in the system browser.", "")
    );
    assert_eq!(record.status, OperationStatus::Succeeded);
    assert_eq!(shell.opened_urls(), [address]);

    // What the caller's opener reports is the result.
    let refused = start_opening(&reviewed, TEST_TIMEOUT, |_| async {
        Err(Error::unavailable("No browser is available."))
    });
    let (result, record) = refused.result().await;
    assert_eq!(
        expected(result.unwrap_err()),
        BackendError::new(ErrorCode::Unavailable, "No browser is available.")
    );
    assert_eq!(record.status, OperationStatus::Failed);
    assert_eq!(record.message, "No browser is available.");

    // A run that was cancelled before it began opens nothing and starts nothing.
    let opened = Arc::new(Mutex::new(Vec::new()));
    for action in [
        reviewed.action.clone(),
        bash("touch started"),
        process("touch", &["started"]),
    ] {
        let sink = Arc::clone(&opened);
        let preview = CustomPreview {
            action,
            ..reviewed.clone()
        };
        let running = start_opening(&preview, TEST_TIMEOUT, move |address| async move {
            sink.lock().unwrap().push(address);
            Ok(())
        });
        running.cancel();
        let (outcome, record) = running.finish().await;
        assert_eq!(
            outcome,
            OperationOutcome::failed("Cancelled before execution.", "").reason(FailureReason::Cancelled)
        );
        assert_eq!(record.status, OperationStatus::Cancelled);
    }
    assert!(opened.lock().unwrap().is_empty());
    assert!(!f.repository.path.join("started").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_runs_in_the_repository_with_a_selected_environment_and_no_input() {
    let f = fixture().await;
    let head = f.repository.head().await;
    let path = text(&f.repository.path);
    let listing = f.save(definition(CustomTarget::Branch, process("env", &["-0"]))).await;
    let preview = f
        .preview(&listing, CustomTarget::Branch, "refs/heads/main", &[])
        .await
        .unwrap();
    let outcome = run(&preview).await;
    assert!(outcome.succeeded, "{}", outcome.message);
    let environment: Vec<(&str, &str)> = outcome
        .output
        .split_terminator('\0')
        .map(|entry| entry.split_once('=').expect("a name and a value"))
        .collect();
    let value = |name: &str| {
        environment
            .iter()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| *value)
    };
    assert_eq!(value("GW_REPO_PATH"), Some(path.as_str()));
    assert_eq!(value("GW_REPO_NAME"), Some("Café '$() ; repository"));
    assert_eq!(value("GW_GIT"), Some(f.repository.runner.executable().as_str()));
    assert_eq!(value("GW_SHA"), Some(head.as_str()));
    assert_eq!(value("GW_SHA_ABBR"), Some(&head[..7]));
    assert_eq!(value("GW_BRANCH"), Some("main"));
    assert_eq!(value("GIT_TERMINAL_PROMPT"), Some("0"));
    assert_eq!(value("PATH").map(std::ffi::OsString::from), std::env::var_os("PATH"));
    // Nothing else of this process reaches a command: no credentials, no Git redirection.
    for (name, _) in &environment {
        assert!(
            INHERITED_ENVIRONMENT.contains(name)
                || *name == "GIT_TERMINAL_PROMPT"
                || preview
                    .variables
                    .iter()
                    .any(|(variable, _)| command_environment_name(variable) == *name),
            "{name}"
        );
    }
    assert_eq!(
        environment.iter().filter(|(name, _)| name.starts_with("GW_")).count(),
        preview.variables.len()
    );

    // The working directory is the repository, for a script and for a program.
    let directory = preview_in(&f.repository.path, bash("printf '%s' \"$PWD\""), &[]);
    assert_eq!(run(&directory).await.output, path);
    let listed = preview_in(&f.repository.path, process("ls", &[]), &[]);
    assert_eq!(run(&listed).await.output, "value.txt\n");
    // Standard input is closed, so a program that reads it sees the end at once.
    let reader = preview_in(&f.repository.path, process("cat", &[]), &[]);
    assert_eq!(
        run(&reader).await,
        OperationOutcome::succeeded("Command completed.", "")
    );
    // A script does not read the user's profile or the caller's shell options.
    let options = preview_in(&f.repository.path, bash("printf '%s' \"$-\""), &[]);
    let flags = run(&options).await.output;
    assert!(flags.contains('p') && !flags.contains('i'), "{flags}");
}

#[cfg(unix)]
#[tokio::test]
async fn output_of_both_streams_is_kept_up_to_the_limit_and_cut_between_characters() {
    let f = fixture().await;
    let cwd = f.repository.path.clone();
    let script = |script: &str| preview_in(&cwd, bash(script), &[]);
    const LIMIT: &str = "Output limit reached (64 KiB). Changes already made are not rolled back.";

    // Exactly the limit is not over it.
    let full = run(&script("head -c 65536 /dev/zero | tr '\\0' x")).await;
    assert!(full.succeeded, "{}", full.message);
    assert_eq!(full.message, "Command completed.");
    assert_eq!(full.output, "x".repeat(65_536));
    // One byte more stops the command; what fits is kept.
    let over = run(&script("head -c 65537 /dev/zero | tr '\\0' x; sleep 20")).await;
    assert_eq!(over, OperationOutcome::failed(LIMIT, "x".repeat(65_536)));
    // A character that straddles the limit is dropped, not broken.
    let straddling = run(&script(
        "head -c 65535 /dev/zero | tr '\\0' x; printf 'é-tail'; sleep 20",
    ))
    .await;
    assert_eq!(straddling, OperationOutcome::failed(LIMIT, "x".repeat(65_535)));
    let wide = run(&script("head -c 65534 /dev/zero | tr '\\0' x; printf '😀'; sleep 20")).await;
    assert_eq!(wide, OperationOutcome::failed(LIMIT, "x".repeat(65_534)));
    let fitting = run(&script("head -c 65532 /dev/zero | tr '\\0' x; printf '😀'")).await;
    assert_eq!(
        fitting,
        OperationOutcome::succeeded("Command completed.", format!("{}😀", "x".repeat(65_532)))
    );
    // The two streams share the limit, in the order their output arrived.
    let both = run(&script(
        "head -c 40000 /dev/zero | tr '\\0' o; sleep 0.3; head -c 40000 /dev/zero | tr '\\0' e >&2; sleep 20",
    ))
    .await;
    assert_eq!(
        both,
        OperationOutcome::failed(LIMIT, format!("{}{}", "o".repeat(40_000), "e".repeat(25_536)))
    );
    // Standard error alone counts as well, and a failing status does not hide the reason.
    let errors = run(&script("head -c 70000 /dev/zero | tr '\\0' e >&2; exit 3")).await;
    assert_eq!(errors, OperationOutcome::failed(LIMIT, "e".repeat(65_536)));
    // Bytes that are not text are replaced, as the operation shows text only. A character that
    // arrives in two pieces is put together.
    let mixed = run(&script("printf 'a\\377b\\303'; sleep 0.2; printf '\\251c'")).await;
    assert_eq!(mixed.output, "a\u{fffd}béc");
    // The limit is on what the command wrote: a byte that is not text counts once, although the
    // character shown in its place is three bytes long.
    let latin = run(&script("head -c 30000 /dev/zero | LC_ALL=C tr '\\0' '\\377'")).await;
    assert_eq!(
        latin,
        OperationOutcome::succeeded("Command completed.", "\u{fffd}".repeat(30_000))
    );
    let binary = run(&script("head -c 70000 /dev/zero | LC_ALL=C tr '\\0' '\\377'; sleep 20")).await;
    assert_eq!(binary, OperationOutcome::failed(LIMIT, "\u{fffd}".repeat(65_536)));
    // A replacement character the command wrote itself is the three bytes it is: 21,845 of them
    // fit, and the first byte of the next is not a character.
    let replacements = run(&script("yes '\u{fffd}' | tr -d '\\n' | head -c 90000; sleep 20")).await;
    assert_eq!(replacements, OperationOutcome::failed(LIMIT, "\u{fffd}".repeat(21_845)));
    // An incomplete character at the very end of the output is not text and is left out.
    let incomplete = run(&script("printf 'abc\\303'")).await;
    assert_eq!(incomplete, OperationOutcome::succeeded("Command completed.", "abc"));
    // A command that prints too much and exits at once is reported like one that had to be stopped.
    let brief = run(&script("head -c 65537 /dev/zero | tr '\\0' x")).await;
    assert_eq!(brief, OperationOutcome::failed(LIMIT, "x".repeat(65_536)));
}

#[cfg(unix)]
#[tokio::test]
async fn every_way_a_command_ends_is_reported_with_its_output() {
    let f = fixture().await;
    let cwd = f.repository.path.clone();
    let script = |script: &str| preview_in(&cwd, bash(script), &[]);

    assert_eq!(
        run(&script("printf out; printf err >&2")).await.message,
        "Command completed."
    );
    assert_eq!(
        run(&script("printf partial; exit 255")).await,
        OperationOutcome::failed("Command exited with status 255.", "partial")
    );
    // A command that was ended by a signal has no status.
    assert_eq!(
        run(&script("printf before; kill -KILL $$")).await,
        OperationOutcome::failed("Command exited with status unknown.", "before")
    );
    // A program that exists but cannot run here, a directory, a missing working directory.
    for (cwd, action) in [
        (cwd.clone(), process("/", &[])),
        (cwd.clone(), process("definitely-not-a-program-of-this-system", &[])),
        (cwd.join("missing"), process("true", &[])),
        (cwd.join("missing"), bash("true")),
        (cwd.clone(), process("true", &["a\u{0}b"])),
    ] {
        assert_eq!(
            run(&preview_in(&cwd, action, &[])).await,
            OperationOutcome::failed("The configured program could not be started.", "")
        );
    }
    // A failed command may have changed the repository before it failed; the outcome says only
    // how it ended.
    let failing = run(&script("printf changed > made-by-command.txt; exit 1")).await;
    assert_eq!(failing, OperationOutcome::failed("Command exited with status 1.", ""));
    assert_eq!(f.repository.read("made-by-command.txt"), "changed");
    let timed_out = start(
        &script("printf changed > made-before-timeout.txt; printf 'waiting\\n'; sleep 20"),
        Duration::from_millis(500),
    )
    .finish()
    .await
    .0;
    assert_eq!(
        timed_out,
        OperationOutcome::failed(
            "Command timed out. Changes already made are not rolled back.",
            "waiting\n"
        )
    );
    assert_eq!(f.repository.read("made-before-timeout.txt"), "changed");
}

/// What a script prints while it is being stopped, such as its own cleanup message, belongs to the
/// outcome: output is read until the command has ended.
#[cfg(unix)]
#[tokio::test]
async fn what_a_command_prints_while_it_stops_is_kept() {
    let root = temporary_directory("git-workbench-stopping-");
    let preview = preview_in(
        root.path(),
        bash("trap 'printf \"cleaning up\\n\"; exit 0' TERM\nprintf 'ready\\n'\nwhile :; do sleep 0.05; done"),
        &[],
    );
    let running = start(&preview, TEST_TIMEOUT);
    let registry = running.registry.clone();
    let id = running.operation.id.clone();
    eventually(|| registry.get(&id).filter(|operation| operation.output == "ready\n")).await;
    running.cancel();
    let (outcome, _) = running.finish().await;
    assert_eq!(outcome.message, "Cancelled. Changes already made are not rolled back.");
    // Not the end of the output: the signal also ends the `sleep`, and bash may report that after it.
    assert!(outcome.output.contains("cleaning up\n"), "{:?}", outcome.output);
}

/// A process the command left in the background does not outlive the operation: the command's
/// process group is ended once the command has exited.
#[cfg(unix)]
#[tokio::test]
async fn a_process_left_in_the_background_ends_with_the_command() {
    let root = temporary_directory("git-workbench-background-");
    let preview = preview_in(
        root.path(),
        bash("sleep 30 </dev/null >/dev/null 2>&1 & printf '%s' \"$!\""),
        &[],
    );
    let outcome = run(&preview).await;
    assert!(outcome.succeeded, "{}", outcome.message);
    let pid: i32 = outcome.output.parse().unwrap();
    let mut ended = false;
    for _ in 0..200 {
        ended = matches!(process_state(pid).as_str(), "Z" | "gone");
        if ended {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if let Some(process) = rustix::process::Pid::from_raw(pid) {
        let _ = rustix::process::kill_process(process, rustix::process::Signal::KILL);
    }
    assert!(ended, "the background process is still running");
}

// ---------------------------------------------------------------------------------------------
// Which program a name starts, and commands that are not waited for.
// ---------------------------------------------------------------------------------------------

/// The lookup of the operating system follows an empty or a relative entry of the search path into
/// the working directory, where the repository can put a program of any name.
#[cfg(unix)]
#[tokio::test]
async fn a_bare_program_name_starts_a_program_of_the_search_path_and_never_one_of_the_repository() {
    const NOT_STARTED: &str = "The configured program could not be started.";
    let f = fixture().await;
    let repository = f.repository.path.clone();
    let installed = f.tools().join("installed programs");
    std::fs::create_dir(&installed).unwrap();
    std::fs::create_dir(repository.join("bin")).unwrap();
    // Every program here is the shell under another name: a link, so that nothing has to be written
    // and executed at once.
    let plant = |directory: &Path, name: &str| std::os::unix::fs::symlink("/bin/sh", directory.join(name)).unwrap();
    plant(&repository, "gw-planted");
    plant(&repository.join("bin"), "gw-nested");
    plant(&repository, "gw-both");
    plant(&installed, "gw-both");
    plant(&installed, "gw-installed");
    let name_it_runs_under = ["-c", "printf '%s' \"$0\""];

    for search_path in [
        format!(".:{}", text(&installed)),
        format!(":bin:{}", text(&installed)),
        format!("{}::.:bin", text(&installed)),
    ] {
        let inherited = vec![("PATH".to_owned(), OsString::from(&search_path))];
        let ran = |action: CustomAction| {
            let preview = preview_in(&repository, action, &[]);
            let inherited = inherited.clone();
            async move { start_in(&preview, inherited).finish().await.0 }
        };
        // A program only the repository has is not started under its bare name, wherever the
        // search path points.
        for planted in ["gw-planted", "gw-nested"] {
            assert_eq!(
                ran(process(planted, &["-c", "printf ran > planted-ran"])).await,
                OperationOutcome::failed(NOT_STARTED, ""),
                "{planted} with {search_path}"
            );
        }
        assert!(!repository.join("planted-ran").exists());
        // A name both have means the installed program, started under the name it was asked for
        // by and not as the file that name links to.
        assert_eq!(
            ran(process("gw-both", &name_it_runs_under)).await,
            OperationOutcome::succeeded("Command completed.", text(&installed.join("gw-both"))),
            "{search_path}"
        );
        assert_eq!(
            ran(process("gw-installed", &name_it_runs_under)).await.output,
            text(&installed.join("gw-installed"))
        );
        // A definition that names the repository's program by its path gets that program.
        assert_eq!(
            ran(process("./gw-planted", &name_it_runs_under)).await,
            OperationOutcome::succeeded("Command completed.", "./gw-planted")
        );
        assert_eq!(
            ran(process("bin/gw-nested", &name_it_runs_under)).await.output,
            "bin/gw-nested"
        );
        // Not being waited for changes nothing about which program it is.
        let detached = CustomPreview {
            wait_for_exit: Some(false),
            ..preview_in(
                &repository,
                process("gw-planted", &["-c", "printf ran > planted-ran"]),
                &[],
            )
        };
        assert_eq!(
            start_in(&detached, inherited.clone()).finish().await.0,
            OperationOutcome::failed(NOT_STARTED, "")
        );
    }
    // Neither does a script find it, nor a program the script starts: they see the installed programs
    // only. Without a single absolute entry they still find those of the system.
    for (search_path, kept) in [
        (format!(".:{}", text(&installed)), text(&installed)),
        (format!("{}::bin", text(&installed)), text(&installed)),
        (".:bin".to_owned(), "/usr/bin:/bin".to_owned()),
        (String::new(), "/usr/bin:/bin".to_owned()),
    ] {
        let inherited = vec![("PATH".to_owned(), OsString::from(&search_path))];
        for planted in ["gw-planted", "gw-nested"] {
            let script = format!("printf '%s:' \"$PATH\"; {planted} -c 'printf ran > planted-ran' 2>/dev/null");
            let preview = preview_in(&repository, bash(&script), &[]);
            let outcome = start_in(&preview, inherited.clone()).finish().await.0;
            assert_eq!(
                outcome,
                OperationOutcome::failed("Command exited with status 127.", format!("{kept}:")),
                "{planted} with {search_path:?}"
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!repository.join("planted-ran").exists());
}

/// Records its process ID, group and streams, waits to be released, then leaves a mark and exits.
/// It gives up by itself after half a minute, should nobody release it.
#[cfg(unix)]
const LEFT_ALONE: &str = "printf 'this goes nowhere\\n'; printf 'nor does this\\n' >&2
readlink /proc/$$/fd/0 /proc/$$/fd/1 /proc/$$/fd/2 > \"$GW_INPUT_1/streams\" 2>/dev/null
printf '%s' \"$$\" > \"$GW_INPUT_1/pid.new\" && mv \"$GW_INPUT_1/pid.new\" \"$GW_INPUT_1/pid\"
attempts=0
while [ ! -e \"$GW_INPUT_1/release\" ] && [ \"$attempts\" -lt 600 ]; do sleep 0.05; attempts=$((attempts + 1)); done
printf finished > \"$GW_INPUT_1/done\"
";

#[cfg(unix)]
fn left_alone(directory: &Path) -> CustomPreview {
    let path = text(directory);
    CustomPreview {
        wait_for_exit: Some(false),
        ..preview_in(directory, bash(LEFT_ALONE), &[("input:1", path.as_str())])
    }
}

/// Whether a process still runs. One that has exited and waits to be collected does not.
#[cfg(unix)]
fn is_running(pid: i32) -> bool {
    !matches!(process_state(pid).as_str(), "Z" | "gone")
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_that_is_not_waited_for_is_started_on_its_own() {
    let root = temporary_directory("git-workbench-started-");
    let directory = root.path();
    // The time limit of the run is not the command's: it is far shorter than the command's life.
    let running = start(&left_alone(directory), Duration::from_millis(200));
    let registry = running.registry.clone();
    let published = Arc::clone(&running.published);
    let (outcome, record) = running.finish().await;
    assert_eq!(outcome, OperationOutcome::succeeded("Started.", ""));
    assert_eq!(record.status, OperationStatus::Succeeded);
    assert_eq!(record.output, "");

    // The run is over and the command is not.
    let pid: i32 = eventually(|| std::fs::read_to_string(directory.join("pid")).ok()?.parse().ok()).await;
    let ended = Ended(Some(pid));
    assert!(!directory.join("done").exists());
    // It leads a process group of its own, so a signal to the application's group passes it by.
    let process = rustix::process::Pid::from_raw(pid).unwrap();
    assert_eq!(rustix::process::getpgid(Some(process)).unwrap(), process);
    assert_ne!(rustix::process::getpgid(None).unwrap(), process);
    // It has no input, and what it prints goes nowhere.
    #[cfg(target_os = "linux")]
    assert_eq!(
        std::fs::read_to_string(directory.join("streams")).unwrap(),
        "/dev/null\n/dev/null\n/dev/null\n"
    );
    assert!(published
        .lock()
        .unwrap()
        .iter()
        .all(|operation| operation.output.is_empty()));

    // Neither the end of the operation, a late cancellation, the window closing nor the registry
    // going away reaches it, and no timer does.
    registry.cancel(1, &record.id);
    registry.dispose_owner(1);
    registry.dispose();
    drop(registry);
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(is_running(pid));
    assert!(!directory.join("done").exists());

    // Released, it finishes its work, and it is not left behind as a zombie.
    std::fs::write(directory.join("release"), "").unwrap();
    eventually(|| (std::fs::read_to_string(directory.join("done")).ok()? == "finished").then_some(())).await;
    eventually(|| (process_state(pid) == "gone").then_some(())).await;
    ended.forget();
}

/// The application ending is, to a command, the runtime that started it going away.
#[cfg(unix)]
#[test]
fn a_command_that_is_not_waited_for_outlives_the_runtime_that_started_it() {
    let root = temporary_directory("git-workbench-outlives-");
    let directory = root.path();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let preview = left_alone(directory);
    let (outcome, pid) = runtime.block_on(async {
        let outcome = run(&preview).await;
        let pid: i32 = eventually(|| std::fs::read_to_string(directory.join("pid")).ok()?.parse().ok()).await;
        (outcome, pid)
    });
    let ended = Ended(Some(pid));
    assert_eq!(outcome, OperationOutcome::succeeded("Started.", ""));
    drop(runtime);

    std::thread::sleep(Duration::from_millis(500));
    assert!(is_running(pid));
    assert!(!directory.join("done").exists());
    std::fs::write(directory.join("release"), "").unwrap();
    let mut finished = false;
    for _ in 0..1500 {
        finished = std::fs::read_to_string(directory.join("done")).is_ok_and(|mark| mark == "finished");
        if finished && !is_running(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(finished, "the command did not finish its work");
    assert!(!is_running(pid));
    // The runtime that would have collected it is gone, as an application's is when it ends. Here
    // the test process is still its parent: a runtime of another test collects it, or the end of
    // the test process does.
    ended.forget();
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_that_is_not_waited_for_and_cannot_start_says_so() {
    const NOT_STARTED: &str = "The configured program could not be started.";
    let root = temporary_directory("git-workbench-not-started-");
    let detached = |cwd: &Path, action: CustomAction| CustomPreview {
        wait_for_exit: Some(false),
        ..preview_in(cwd, action, &[])
    };
    for preview in [
        detached(root.path(), process("/no/such/executable", &[])),
        detached(root.path(), process("definitely-not-a-program-of-this-system", &[])),
        detached(root.path(), process("/", &[])),
        detached(&root.path().join("missing"), process("true", &[])),
        detached(&root.path().join("missing"), bash("true")),
        detached(root.path(), process("true", &["a\u{0}b"])),
    ] {
        assert_eq!(
            run(&preview).await,
            OperationOutcome::failed(NOT_STARTED, ""),
            "{:?}",
            preview.action
        );
    }

    // A run that was cancelled before it began starts nothing.
    let marker = root.path().join("started");
    let cancelled = start(
        &detached(root.path(), process("touch", &[&text(&marker)])),
        TEST_TIMEOUT,
    );
    cancelled.cancel();
    assert_eq!(
        cancelled.finish().await.0,
        OperationOutcome::failed("Cancelled before execution.", "").reason(FailureReason::Cancelled)
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!marker.exists());

    // A URL is opened by the caller either way.
    let opened = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&opened);
    let address = detached(root.path(), url("https://example.test/"));
    let running = start_opening(&address, TEST_TIMEOUT, move |address| async move {
        sink.lock().unwrap().push(address);
        Ok(())
    });
    assert_eq!(
        running.finish().await.0,
        OperationOutcome::succeeded("Opened in the system browser.", "")
    );
    assert_eq!(*opened.lock().unwrap(), ["https://example.test/"]);

    // A program that starts and fails at once was started all the same: its end is its own.
    assert_eq!(
        run(&detached(root.path(), bash("exit 7"))).await,
        OperationOutcome::succeeded("Started.", "")
    );
}
