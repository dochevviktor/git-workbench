//! Previews and runs the commands a user defined.
//!
//! A command is a Bash script, a program with arguments or a URL, offered on a repository, a commit,
//! a branch, a file or a submodule. Running one takes two requests. The preview resolves the
//! selected target and the form inputs into named values and returns exactly what would run, under
//! a token that one window can spend once within five minutes. The run spends the token and refuses
//! when the definition, the target or `HEAD` is no longer what was reviewed.
//!
//! A value never becomes syntax. A Bash script is not interpolated: it reads the values from `GW_*`
//! environment variables. A program is started without a shell and receives each expanded argument
//! as one element of its argument vector. A URL receives each value percent-encoded as one
//! component.
//!
//! What a program makes of an argument is the definition's business, with one exception. A name
//! the repository chose (its folder, a path, a file name, a branch) that begins with `-` would be an
//! option to a program that is not told otherwise, so no script and no program is previewed for such
//! a name. What the user typed into the form is passed as it was typed, a leading `-` included.
//! Which program a bare name starts is not left to the repository either: it is looked up in the
//! absolute directories of the search path only, and those are all a script gets to see of it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::clock::{system_clock, Clock};
use crate::dto::{FailureReason, RepositorySummary};
use crate::error::{Error, Result};
use crate::git::{RunOptions, SharedRunner};
use crate::git_args;
use crate::ipc::strict::optional;
use crate::ipc::validate::{check, is_repository_id, is_uuid, max_items, max_len, Validate, Validation};
use crate::operations::{OperationHandle, OperationOutcome, OwnerId};
use crate::process::{
    find_bash, find_program_in, isolate, program_invocation, selected_environment, supervise, ChunkCallback,
    CombinedLimit, ProgramInvocation, ProgramOutput, Stopped, Supervised,
};
use crate::stores::custom_commands::{
    CustomAction, CustomCommandStore, CustomField, CustomFieldKind, CustomSelection, CustomShowOutput, CustomTarget,
};
use crate::stores::support::{basename, is_text, resolve_path, trim};
use crate::text::truncate_utf16;

#[cfg(test)]
mod tests;

/// How long a preview can be run after it was shown.
const PREVIEW_LIFETIME: time::Duration = time::Duration::minutes(5);

/// The longest a command may run unless the caller says otherwise.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// The output a command may write, standard output and standard error together, in bytes. The
/// output up to it is kept.
const OUTPUT_LIMIT: usize = 64 * 1024;

/// How long a command that is being stopped has to exit before it is killed.
const COMMAND_GRACE: Duration = Duration::from_millis(300);

/// What every message about a command that was stopped ends with: stopping undoes nothing.
const NOT_ROLLED_BACK: &str = "Changes already made are not rolled back.";

/// The value with the name of the repository's folder.
const REPOSITORY_NAME: &str = "repo:name";

/// The values whose text a repository chooses: the name of its folder, which a clone takes from the
/// address and a submodule from its parent, a path in it, the name of a file, a branch.
const REPOSITORY_CHOSEN: [&str; 5] = [REPOSITORY_NAME, "file", "file:name", "submodule", "branch"];

/// The most of a refused value that a message quotes, in UTF-16 code units.
const QUOTED_VALUE_LENGTH: usize = 80;

/// The variables of this process a command inherits. Everything else it sees is a `GW_*` value.
const INHERITED_ENVIRONMENT: [&str; 21] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "SSH_AUTH_SOCK",
    "DISPLAY",
    // Without it a program cannot use a display that asks for the cookie in another file.
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_CONFIG_HOME",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_HOME",
    "XDG_DATA_DIRS",
    "PULSE_SERVER",
    "DBUS_SESSION_BUS_ADDRESS",
];

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid_request(message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The named values of one command run, in the order they were established.
///
/// The order is part of the preview: the renderer lists the values as it receives them. Setting a
/// name again replaces its value and keeps its place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomVariables(Vec<(String, String)>);

impl CustomVariables {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let (name, value) = (name.into(), value.into());
        match self.0.iter_mut().find(|(existing, _)| *existing == name) {
            Some(entry) => entry.1 = value,
            None => self.0.push((name, value)),
        }
    }

    /// The names and values, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<N: Into<String>, V: Into<String>> FromIterator<(N, V)> for CustomVariables {
    fn from_iter<I: IntoIterator<Item = (N, V)>>(pairs: I) -> Self {
        let mut variables = Self::default();
        for (name, value) in pairs {
            variables.set(name, value);
        }
        variables
    }
}

impl Serialize for CustomVariables {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for CustomVariables {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Entries;

        impl<'de> Visitor<'de> for Entries {
            type Value = CustomVariables;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of text values")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> std::result::Result<Self::Value, A::Error> {
                let mut variables = CustomVariables::default();
                while let Some((name, value)) = entries.next_entry::<String, String>()? {
                    variables.set(name, value);
                }
                Ok(variables)
            }
        }

        deserializer.deserialize_map(Entries)
    }
}

/// `customContextSchema`: the object a command is asked to run on. `value` is a commit ID, a full
/// branch reference name or a repository-relative path, and empty for the repository itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomContext {
    pub repository_id: String,
    pub target: CustomTarget,
    pub value: String,
}

impl Validate for CustomContext {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.repository_id), "repository id")?;
        check(is_text(&self.value, 4096), "command target value")
    }
}

/// `customPreviewRequestSchema`: a saved command, its target and one input per form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomPreviewRequest {
    pub command_id: String,
    pub context: CustomContext,
    pub inputs: Vec<String>,
}

impl Validate for CustomPreviewRequest {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.command_id), "command id")?;
        self.context.validate()?;
        max_items(&self.inputs, 8, "command inputs")?;
        check(self.inputs.iter().all(|input| is_text(input, 4096)), "command input")
    }
}

/// `customPreviewSchema`: exactly what a run of `token` starts, and with which values.
///
/// `wait_for_exit` and `show_output` are the definition's options. `show_output` is for the window
/// alone, which decides whether to show the output. `wait_for_exit: Some(false)` also changes the
/// run: the script or program is started on its own and not followed, see
/// [`run_custom_command_within`]. Absent or `true`, the run is supervised to its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomPreview {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "optional")]
    pub wait_for_exit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "optional")]
    pub show_output: Option<CustomShowOutput>,
    pub token: String,
    pub name: String,
    pub cwd: String,
    pub action: CustomAction,
    pub variables: CustomVariables,
}

impl Validate for CustomPreview {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.token), "preview token")?;
        check(is_text(&self.name, 100), "command name")?;
        check(is_text(&self.cwd, 32_768), "command directory")?;
        self.action.validate()?;
        check(
            self.variables
                .iter()
                .all(|(name, value)| max_len(name, 100, "command variable").is_ok() && is_text(value, 32_768)),
            "command variable",
        )
    }
}

/// `customRunSchema`: the preview to run. Nothing else can be said about a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRun {
    pub token: String,
}

impl Validate for CustomRun {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.token), "preview token")
    }
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}").expect("a valid built-in pattern"));

/// `encodeURIComponent`: every byte of the UTF-8 form becomes `%XX`, except letters, digits and
/// `- _ . ! ~ * ' ( )`.
fn encode_uri_component(value: &str, encoded: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
}

/// Replaces every `${name}` by its value, in one pass: a value is never read again for
/// placeholders. A name without a value is an error rather than an empty text.
fn expand(template: &str, variables: &CustomVariables, component: bool) -> Result<String> {
    let mut expanded = String::with_capacity(template.len());
    let mut copied = 0;
    for placeholder in PLACEHOLDER.captures_iter(template) {
        let (Some(whole), Some(name)) = (placeholder.get(0), placeholder.get(1)) else {
            continue;
        };
        let Some(value) = variables.get(name.as_str()) else {
            return Err(invalid(format!("Unavailable variable: {}", name.as_str())));
        };
        expanded.push_str(&template[copied..whole.start()]);
        if component {
            encode_uri_component(value, &mut expanded);
        } else {
            expanded.push_str(value);
        }
        copied = whole.end();
    }
    expanded.push_str(&template[copied..]);
    Ok(expanded)
}

/// The names the `${name}` placeholders of `template` refer to.
fn placeholders(template: &str) -> impl Iterator<Item = &str> {
    PLACEHOLDER
        .captures_iter(template)
        .filter_map(|placeholder| placeholder.get(1))
        .map(|name| name.as_str())
}

/// Refuses a value that begins with `-`, which a program could read as an option.
///
/// Nothing makes a program take its arguments for operands: a definition has to write `--` for
/// that, and not every program knows it. [`CustomCommandService::preview`] applies this to the
/// names a repository chose. A caller that builds a preview itself applies it to the values of
/// that kind it puts into the arguments.
pub fn refuse_option_like(value: &str) -> Result<()> {
    if !value.starts_with('-') {
        return Ok(());
    }
    let shown = truncate_utf16(value, QUOTED_VALUE_LENGTH);
    let cut = if shown.len() < value.len() { "…" } else { "" };
    Err(invalid(format!(
        "'{shown}{cut}' begins with a dash, so a command could read it as an option. Custom commands are not run on such a name."
    )))
}

/// Refuses the action when a name the repository chose, and the action receives, begins with `-`.
///
/// A script receives every value, in its environment; the name of the folder, which it receives
/// whatever it runs on, counts when the script mentions it. A program receives the values its
/// definition refers to. A URL is not a command line: its values are encoded and stay where they
/// were put.
fn refuse_option_like_names(action: &CustomAction, variables: &CustomVariables) -> Result<()> {
    for name in REPOSITORY_CHOSEN {
        let Some(value) = variables.get(name) else {
            continue;
        };
        let received = match action {
            CustomAction::Bash { script } => {
                name != REPOSITORY_NAME || script.contains(&command_environment_name(REPOSITORY_NAME))
            }
            CustomAction::Process { executable, args } => std::iter::once(executable)
                .chain(args)
                .any(|template| placeholders(template).any(|used| used == name)),
            CustomAction::Url { .. } => false,
        };
        if received {
            refuse_option_like(value)?;
        }
    }
    Ok(())
}

/// The action with its `${name}` placeholders replaced by `variables`.
///
/// A program's executable and each of its arguments are expanded on their own, so a value can
/// neither add an argument nor split one. A URL is expanded with every value percent-encoded, must
/// then be an `http:` or `https:` URL without credentials, and is returned in its normalized form.
pub fn expand_command(action: &CustomAction, variables: &CustomVariables) -> Result<CustomAction> {
    match action {
        // Bash reads environment variables, never interpolated source code. Values cannot become
        // shell syntax.
        CustomAction::Bash { .. } => Ok(action.clone()),
        CustomAction::Process { executable, args } => Ok(CustomAction::Process {
            executable: expand(executable, variables, false)?,
            args: args
                .iter()
                .map(|argument| expand(argument, variables, false))
                .collect::<Result<_>>()?,
        }),
        CustomAction::Url { url } => {
            let expanded = expand(url, variables, true)?;
            let parsed = url::Url::parse(&expanded).map_err(|_| invalid("Enter a valid HTTP or HTTPS URL."))?;
            if !matches!(parsed.scheme(), "https" | "http")
                || !parsed.username().is_empty()
                || parsed.password().is_some_and(|password| !password.is_empty())
            {
                return Err(invalid("Only HTTP and HTTPS URLs without credentials are supported."));
            }
            Ok(CustomAction::Url { url: parsed.into() })
        }
    }
}

/// The environment variable a Bash script reads the value `name` from: `repo:path` is
/// `GW_REPO_PATH`.
pub fn command_environment_name(name: &str) -> String {
    format!("GW_{}", name.replace(':', "_").to_uppercase())
}

/// 40 to 64 lower-case hexadecimal digits: a full SHA-1 or SHA-256 object ID as Git prints it.
fn is_commit_id(value: &str) -> bool {
    (40..=64).contains(&value.len()) && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The name of a local or remote-tracking branch without its `refs/heads/` or `refs/remotes/`.
fn branch_name(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
}

/// Identifies what a preview was made for: the repository, its `HEAD` and every resolved value.
fn fingerprint(summary: &RepositorySummary, variables: &CustomVariables) -> Result<String> {
    let reviewed = serde_json::to_vec(&(&summary.id, &summary.git_dir, &summary.head, variables))?;
    Ok(hex::encode(Sha256::digest(reviewed)))
}

/// A preview that was shown and has not been run.
struct Prepared {
    owner: OwnerId,
    request: CustomPreviewRequest,
    /// The revision of the definition that was previewed.
    revision: String,
    fingerprint: String,
    preview: CustomPreview,
    expires: OffsetDateTime,
}

/// Resolves what a command runs on and holds the previews that may still be run.
///
/// A window has at most one preview: making another discards the one before it.
pub struct CustomCommandService {
    store: Arc<CustomCommandStore>,
    git: SharedRunner,
    clock: Clock,
    previews: Mutex<HashMap<String, Prepared>>,
}

impl CustomCommandService {
    pub fn new(store: Arc<CustomCommandStore>, git: SharedRunner) -> Self {
        Self::with_clock(store, git, system_clock())
    }

    /// Like [`CustomCommandService::new`], with the clock previews expire by.
    pub fn with_clock(store: Arc<CustomCommandStore>, git: SharedRunner, clock: Clock) -> Self {
        Self {
            store,
            git,
            clock,
            previews: Mutex::new(HashMap::new()),
        }
    }

    /// The saved definitions.
    pub fn store(&self) -> &Arc<CustomCommandStore> {
        &self.store
    }

    /// Forgets the previews of a window, so nothing it reviewed can run after it closed.
    pub fn dispose_owner(&self, owner: OwnerId) {
        lock(&self.previews).retain(|_, item| item.owner != owner);
    }

    async fn read(&self, summary: &RepositorySummary, args: Vec<String>) -> Result<String> {
        let options = RunOptions::new(&summary.path)
            .timeout_ms(10_000)
            .max_output_bytes(1024 * 1024);
        let result = self.git.run(&args, options).await?;
        Ok(trim(&result.text()).to_owned())
    }

    /// The records `git ls-files -z` prints for `path` under `selection`.
    async fn listed(&self, summary: &RepositorySummary, selection: &[&str], path: &str) -> Result<Vec<Vec<u8>>> {
        let mut args = git_args!["--literal-pathspecs", "ls-files"];
        args.extend(selection.iter().map(|option| (*option).to_owned()));
        args.extend(git_args!["-z", "--", path]);
        let entries = self
            .git
            .run(&args, RunOptions::new(&summary.path).max_output_bytes(1024 * 1024))
            .await?;
        Ok(entries
            .stdout
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    /// Whether `path` is an entry of the index (a gitlink, when a submodule is asked for) or, for a
    /// file, an untracked file that is not ignored.
    ///
    /// The index and the untracked files are listed apart. In one listing an index entry and an
    /// untracked path can only be told apart by their text, and a file name may contain whatever
    /// an index entry is made of. A record is compared whole: the path of an index entry is
    /// everything after its first tab, an untracked file is its record.
    async fn is_listed(&self, summary: &RepositorySummary, path: &str, submodule: bool) -> Result<bool> {
        let staged = self.listed(summary, &["--stage"], path).await?;
        let tracked = staged.iter().any(|record| {
            // `<mode> <object> <stage>`, a tab, the path.
            let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                return false;
            };
            &record[tab + 1..] == path.as_bytes() && (!submodule || record.starts_with(b"160000 "))
        });
        if tracked || submodule {
            return Ok(tracked);
        }
        let untracked = self.listed(summary, &["--others", "--exclude-standard"], path).await?;
        Ok(untracked.iter().any(|record| record == path.as_bytes()))
    }

    /// The values a command can refer to for `context`, checked against the repository as it is now.
    ///
    /// Every command gets `repo:path`, `repo:name` and `git`, and `sha` with `sha:abbr` when there
    /// is a commit to name: the selected one, the selected branch's, otherwise `HEAD`. A branch adds
    /// `branch`; a file or submodule adds `file`, `file:name` and for a submodule `submodule`.
    pub async fn context(&self, summary: &RepositorySummary, context: &CustomContext) -> Result<CustomVariables> {
        let mut variables = CustomVariables::new();
        variables.set("repo:path", summary.path.as_str());
        variables.set("repo:name", summary.name.as_str());
        variables.set("git", self.git.executable());
        match context.target {
            CustomTarget::Commit => {
                if !is_commit_id(&context.value) {
                    return Err(invalid("Select a commit."));
                }
                let commit = format!("{}^{{commit}}", context.value);
                let sha = self.read(summary, git_args!["rev-parse", "--verify", commit]).await?;
                variables.set("sha", sha);
            }
            CustomTarget::Branch => {
                let Some(branch) = branch_name(&context.value) else {
                    return Err(invalid("Select a branch."));
                };
                self.read(summary, git_args!["check-ref-format", context.value.as_str()])
                    .await?;
                let commit = format!("{}^{{commit}}", context.value);
                let sha = self.read(summary, git_args!["rev-parse", "--verify", commit]).await?;
                variables.set("sha", sha);
                variables.set("branch", branch);
            }
            CustomTarget::File | CustomTarget::Submodule => {
                let path = context.value.as_str();
                if path.is_empty() || path.starts_with('/') || path.split('/').any(|part| part == ".." || part == ".") {
                    return Err(invalid("Select a repository-relative path."));
                }
                // File commands intentionally refer to the working path, never an implied historical blob.
                if summary.worktree_path.as_deref().is_none_or(str::is_empty) {
                    return Err(invalid("This target requires a working tree."));
                }
                let submodule = context.target == CustomTarget::Submodule;
                if !self.is_listed(summary, path, submodule).await? {
                    return Err(invalid("That path is no longer available in this repository."));
                }
                variables.set("file", path);
                variables.set("file:name", basename(path));
                if submodule {
                    variables.set("submodule", path);
                }
            }
            CustomTarget::Repository => {
                if !context.value.is_empty() {
                    return Err(invalid("Repository commands do not take a selected object."));
                }
            }
        }
        if variables.get("sha").is_none_or(str::is_empty) {
            if let Some(commit) = summary.head.commit.as_deref().filter(|commit| !commit.is_empty()) {
                variables.set("sha", commit);
            }
        }
        if let Some(sha) = variables.get("sha").filter(|sha| !sha.is_empty()) {
            let abbreviated = truncate_utf16(sha, 7).to_owned();
            variables.set("sha:abbr", abbreviated);
        }
        Ok(variables)
    }

    /// Resolves the request into what would run and remembers it for this window under a new token.
    ///
    /// A script or a program is refused for a path, a file name or a branch that begins with `-`,
    /// see [`refuse_option_like`]. The window's earlier preview is discarded only once the new one
    /// exists.
    pub async fn preview(
        &self,
        owner: OwnerId,
        summary: &RepositorySummary,
        request: CustomPreviewRequest,
    ) -> Result<CustomPreview> {
        let commands = self.store.list().await?;
        let Some(command) = commands
            .iter()
            .find(|item| item.id == request.command_id)
            .filter(|item| item.enabled)
        else {
            return Err(invalid("Select and enable this custom command before running it."));
        };
        if command.target != request.context.target {
            return Err(invalid("This command does not apply to the selected target."));
        }
        if request.inputs.len() != command.fields.len() {
            return Err(invalid("Complete the command input form."));
        }
        let mut variables = self.context(summary, &request.context).await?;
        self.input_variables(summary, &command.fields, &request.inputs, &mut variables)
            .await?;
        refuse_option_like_names(&command.action, &variables)?;
        let action = expand_command(&command.action, &variables)?;
        let token = uuid::Uuid::new_v4().to_string();
        let fingerprint = fingerprint(summary, &variables)?;
        let preview = CustomPreview {
            wait_for_exit: command.wait_for_exit,
            show_output: command.show_output,
            token: token.clone(),
            name: command.name.clone(),
            cwd: summary.path.clone(),
            action,
            variables,
        };
        if preview.validate().is_err() {
            return Err(invalid(
                "Expanded command exceeds the supported size. Shorten its arguments or inputs.",
            ));
        }
        let prepared = Prepared {
            owner,
            request,
            revision: command.revision.clone(),
            fingerprint,
            preview: preview.clone(),
            expires: (self.clock)() + PREVIEW_LIFETIME,
        };
        let mut previews = lock(&self.previews);
        previews.retain(|_, item| item.owner != owner);
        previews.insert(token, prepared);
        Ok(preview)
    }

    /// Adds `input:N` for every form field, and `input:N:sha` for a branch that was chosen.
    async fn input_variables(
        &self,
        summary: &RepositorySummary,
        fields: &[CustomField],
        inputs: &[String],
        variables: &mut CustomVariables,
    ) -> Result<()> {
        for (index, field) in fields.iter().enumerate() {
            let mut value = inputs
                .get(index)
                .cloned()
                .ok_or_else(|| Error::internal("A command input is missing."))?;
            let position = index + 1;
            if field.required && trim(&value).is_empty() {
                return Err(invalid(format!("{} is required.", field.label)));
            }
            if field.kind == CustomFieldKind::Branch && !value.is_empty() {
                if branch_name(&value).is_none() {
                    return Err(invalid("Choose an existing branch."));
                }
                self.git
                    .run(
                        &git_args!["check-ref-format", value.as_str()],
                        RunOptions::new(&summary.path),
                    )
                    .await?;
                let commit = self
                    .git
                    .run(
                        &git_args!["rev-parse", "--verify", format!("{value}^{{commit}}")],
                        RunOptions::new(&summary.path),
                    )
                    .await?;
                variables.set(format!("input:{position}:sha"), trim(&commit.text()));
            }
            if field.kind == CustomFieldKind::File && !value.is_empty() {
                value = resolve_path(&summary.path, &value);
                match tokio::fs::metadata(&value).await {
                    Ok(info) if info.is_file() => {}
                    // Something else is there, or nothing is: a name or a directory on the way
                    // to it does not exist.
                    Ok(_) => return Err(invalid(format!("{} must refer to an existing file.", field.label))),
                    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                        return Err(invalid(format!("{} must refer to an existing file.", field.label)));
                    }
                    // Whether a file is there could not be found out.
                    Err(_) => return Err(invalid(format!("{} could not be read.", field.label))),
                }
            }
            variables.set(format!("input:{position}"), value);
        }
        Ok(())
    }

    fn expired() -> Error {
        Error::stale_snapshot("Preview expired. Review the command again.")
    }

    /// The repository a preview was made for, while this window may still run it.
    pub fn repository_for(&self, owner: OwnerId, token: &str) -> Result<String> {
        match lock(&self.previews).get(token) {
            Some(item) if item.owner == owner && item.expires >= (self.clock)() => {
                Ok(item.request.context.repository_id.clone())
            }
            _ => Err(Self::expired()),
        }
    }

    /// Spends the token and returns what was reviewed, provided it still describes the repository.
    ///
    /// The token is gone whatever the result. The definition must be the reviewed revision, and the
    /// target and the inputs are resolved again: a branch that moved, a file that vanished or a
    /// different `HEAD` makes the preview stale.
    pub async fn consume(&self, owner: OwnerId, token: &str, summary: &RepositorySummary) -> Result<CustomPreview> {
        let item = {
            let mut previews = lock(&self.previews);
            let usable = previews
                .get(token)
                .is_some_and(|item| item.owner == owner && item.expires >= (self.clock)());
            if !usable {
                return Err(Self::expired());
            }
            previews.remove(token).ok_or_else(Self::expired)?
        };
        let commands = self.store.list().await?;
        let command = self.store.matching(
            &commands,
            &CustomSelection {
                id: item.request.command_id.clone(),
                revision: item.revision.clone(),
            },
        )?;
        if !command.enabled {
            return Err(invalid("This command is disabled."));
        }
        let mut variables = self.context(summary, &item.request.context).await?;
        self.input_variables(summary, &command.fields, &item.request.inputs, &mut variables)
            .await?;
        if fingerprint(summary, &variables)? != item.fingerprint {
            return Err(Error::stale_snapshot(
                "The repository target changed. Review the command again.",
            ));
        }
        Ok(item.preview)
    }
}

/// The exit status as the operation's message shows it. Windows statuses are unsigned.
pub(crate) fn shown_status(code: Option<i32>) -> String {
    match code {
        Some(code) if cfg!(windows) => (code as u32).to_string(),
        Some(code) => code.to_string(),
        None => "unknown".to_owned(),
    }
}

fn set_environment(environment: &mut Vec<(String, OsString)>, name: String, value: OsString) {
    match environment.iter_mut().find(|(existing, _)| *existing == name) {
        Some(entry) => entry.1 = value,
        None => environment.push((name, value)),
    }
}

/// Leaves only the absolute directories in `PATH`.
///
/// An empty or a relative entry means the working directory, which is the repository: a script, or a
/// program that starts others, would find a file the repository brought along in place of the program
/// it asked for.
fn keep_absolute_search_path(environment: &mut [(String, OsString)]) {
    let Some((_, path)) = environment.iter_mut().find(|(name, _)| name == "PATH") else {
        return;
    };
    if std::env::split_paths(path.as_os_str()).all(|directory| directory.is_absolute()) {
        return;
    }
    let absolute = std::env::split_paths(path.as_os_str()).filter(|directory| directory.is_absolute());
    let kept = std::env::join_paths(absolute).unwrap_or_default();
    // An empty search path means the working directory as well.
    *path = if kept.is_empty() && cfg!(unix) {
        "/usr/bin:/bin".into()
    } else {
        kept
    };
}

/// The program a name without a directory stands for: the first of that name in the absolute
/// directories of `search_path`, like [`crate::process::find_program_in`].
///
/// The operating system's own lookup also follows an empty or a relative entry of the search path
/// into the working directory, which is the repository: a file the repository brought along would
/// be started in place of the program that was meant. The directory entry that was found is what
/// is started, not the file it may link to: a program installed under several names, such as
/// `xzcat` beside `xz`, does what the name it is started under says.
async fn program_on_search_path(name: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    for directory in std::env::split_paths(search_path?).filter(|directory| directory.is_absolute()) {
        let entry = directory.join(name);
        // A directory whose name is not text cannot be asked about; the next one may have it.
        let Some(path) = entry.to_str() else {
            continue;
        };
        if find_program_in(path, None).await.is_some() {
            return Some(entry);
        }
    }
    None
}

/// Whether [`run_interactive_program`] finds a program under this bare name.
pub(crate) async fn is_on_search_path(name: &str) -> bool {
    let mut environment = selected_environment(&["PATH"]);
    keep_absolute_search_path(&mut environment);
    let search_path = environment.first().map(|(_, value)| value.as_os_str());
    program_on_search_path(name, search_path).await.is_some()
}

/// Starts a program on its own and does not follow it.
///
/// The program leads its own process group, reads no input and has its output discarded. Nothing
/// ties it to the operation: no time limit, and no stop when the operation is cancelled, its window
/// closes or the application ends. A task of the runtime waits for its exit, so that it does not
/// stay behind as a zombie while the application runs; a program that outlives the application is
/// adopted and reaped by the system.
fn start_detached(
    invocation: &ProgramInvocation,
    cwd: &Path,
    environment: Vec<(String, OsString)>,
) -> std::io::Result<()> {
    let mut command = tokio::process::Command::new(&invocation.executable);
    command
        .args(&invocation.args)
        .current_dir(cwd)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    isolate(&mut command);
    let mut child = command.spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

/// The messages of a program that did not start.
const NOT_STARTED: &str = "The configured program could not be started.";
const NOT_STARTABLE: &str =
    "The configured program could not be started. Select a native executable or a Node CLI; scripts need an explicit interpreter.";

/// How to start `executable`, which without a directory is looked up in the `PATH` of
/// `environment`; or the message that says why it cannot be started.
async fn resolve_program(
    executable: &str,
    args: &[String],
    environment: &[(String, OsString)],
) -> std::result::Result<ProgramInvocation, &'static str> {
    let invocation = program_invocation(executable, args).await.map_err(|_| NOT_STARTABLE)?;
    // Windows has resolved the program already, in the same way.
    if cfg!(windows) || executable.contains('/') {
        return Ok(invocation);
    }
    let search_path = environment
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.as_os_str());
    match program_on_search_path(executable, search_path).await {
        Some(program) => Ok(ProgramInvocation {
            executable: program,
            ..invocation
        }),
        None => Err(NOT_STARTED),
    }
}

/// What a followed program printed on both streams, in the order it arrived, and how it ended.
struct Followed {
    output: String,
    ended: std::result::Result<ProgramOutput, Stopped>,
}

/// Runs a program as the leader of its own process group until it ends or is stopped: when the
/// operation is cancelled, after `timeout`, or for what it prints, as `output` says. Its output
/// reaches the operation while it runs. What the program left running in its process group when it
/// ended on its own is ended with it if `end_group_after_exit` says so.
async fn follow(
    invocation: ProgramInvocation,
    cwd: &str,
    environment: Vec<(String, OsString)>,
    handle: &OperationHandle,
    timeout: Duration,
    output: CombinedLimit,
    end_group_after_exit: bool,
) -> Followed {
    let printed = Arc::new(Mutex::new(String::new()));
    let on_output: ChunkCallback = {
        let printed = Arc::clone(&printed);
        let handle = handle.clone();
        Arc::new(move |text: &str| {
            lock(&printed).push_str(text);
            handle.append_output(text);
        })
    };
    let ended = supervise(Supervised {
        program: invocation.executable,
        args: invocation.args,
        cwd: PathBuf::from(cwd),
        env: environment,
        stdin: None,
        timeout,
        // Neither stream can hold more than the two may hold together.
        stdout_limit: OUTPUT_LIMIT,
        stderr_limit: OUTPUT_LIMIT,
        discard_stdout: false,
        cancel: Some(handle.cancel.clone()),
        on_stdout: Some(Arc::clone(&on_output)),
        on_stderr: Some(on_output),
        grace: COMMAND_GRACE,
        combined_limit: Some(output),
        read_while_stopping: true,
        end_group_after_exit,
        drop_incomplete_text: true,
    })
    .await;
    let output = std::mem::take(&mut *lock(&printed));
    Followed { output, ended }
}

/// How a program a person works in ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveEnd {
    /// It never ran; the message says why.
    NotStarted(&'static str),
    /// It was stopped because the operation was cancelled, its window closed or the application ended.
    Cancelled,
    /// It ended on its own, with this status where the platform reports one.
    Exited(Option<i32>),
}

/// What a run of [`run_interactive_program`] printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractiveRun {
    pub end: InteractiveEnd,
    /// The first 64 KiB of what the program printed.
    pub output: String,
    /// Whether the program printed more than that.
    pub output_cut: bool,
}

/// Runs a program a person works in, such as an editor or a merge tool, until that person closes it.
///
/// It is started like a custom command, but it has no time limit and is not stopped for what it
/// prints: the first 64 KiB are kept and the rest is read and thrown away. Only cancelling the
/// operation, closing its window or ending the application stops it, with its whole process tree.
///
/// A program can end and leave the person a window: it handed its files to one that was open, or went
/// on in the background. What it left running is not touched, and when that still holds the output
/// of the program, the run goes on until it lets go of it.
///
/// `is_terminal` says that the person types commands in it. Git may then ask there for credentials;
/// everywhere else it has nobody to ask and must not wait for an answer.
pub async fn run_interactive_program(
    executable: &str,
    args: &[String],
    cwd: &str,
    is_terminal: bool,
    handle: &OperationHandle,
) -> InteractiveRun {
    let ended = |end| InteractiveRun {
        end,
        output: String::new(),
        output_cut: false,
    };
    let mut environment = selected_environment(&INHERITED_ENVIRONMENT);
    keep_absolute_search_path(&mut environment);
    let invocation = match resolve_program(executable, args, &environment).await {
        Ok(invocation) => invocation,
        Err(message) => return ended(InteractiveEnd::NotStarted(message)),
    };
    if !is_terminal {
        set_environment(&mut environment, "GIT_TERMINAL_PROMPT".to_owned(), "0".into());
    }
    if handle.is_cancelled() {
        return ended(InteractiveEnd::Cancelled);
    }
    let run = follow(
        invocation,
        cwd,
        environment,
        handle,
        // Longer than any session: the timer ends centuries from now.
        Duration::MAX,
        CombinedLimit::Discard(OUTPUT_LIMIT),
        false,
    )
    .await;
    let output_cut = run.ended.as_ref().is_ok_and(|program| program.output_cut);
    InteractiveRun {
        end: match run.ended {
            Ok(program) => InteractiveEnd::Exited(program.exit_code),
            Err(Stopped::Spawn) => InteractiveEnd::NotStarted(NOT_STARTED),
            Err(Stopped::Cancelled | Stopped::Timeout | Stopped::OutputLimit(_)) => InteractiveEnd::Cancelled,
        },
        output: run.output,
        output_cut,
    }
}

/// Runs a previewed command with the default time limit. See [`run_custom_command_within`].
pub async fn run_custom_command<Open, Opening>(
    preview: &CustomPreview,
    handle: &OperationHandle,
    open_url: Open,
) -> Result<OperationOutcome>
where
    Open: FnOnce(String) -> Opening,
    Opening: Future<Output = Result<()>>,
{
    run_custom_command_within(preview, handle, open_url, DEFAULT_COMMAND_TIMEOUT).await
}

/// Runs a previewed command and reports what became of it.
///
/// A URL is handed to `open_url` and nothing is started; its failure is the only error returned.
///
/// A script or a program runs in the repository as the leader of its own process group, without a
/// shell for a program and without standard input, with a small inherited environment plus one
/// `GW_*` variable per value. A program named without a directory is looked up in the absolute
/// directories of the inherited `PATH` and nowhere else.
///
/// Unless the preview says `wait_for_exit: Some(false)`, the command is followed to its end and its
/// output reaches the operation while it runs. It is stopped, with its whole process tree, when the
/// operation is cancelled, after `timeout`, or once it has printed more than 64 KiB, of which the
/// first 64 KiB are kept; what it prints while it is being stopped is kept as well. Whatever the
/// command left running in its process group is ended with it. Every such end, like a non-zero
/// exit status, is a failed outcome that says why; none of them undoes what the command had already
/// done.
///
/// With `wait_for_exit: Some(false)` the command is started on its own and the outcome is
/// `Started.` at once, or a failed outcome when it could not be started. Its output is discarded,
/// and neither `timeout`, the operation, its window nor the end of the application stops it.
pub async fn run_custom_command_within<Open, Opening>(
    preview: &CustomPreview,
    handle: &OperationHandle,
    open_url: Open,
    timeout: Duration,
) -> Result<OperationOutcome>
where
    Open: FnOnce(String) -> Opening,
    Opening: Future<Output = Result<()>>,
{
    let inherited = selected_environment(&INHERITED_ENVIRONMENT);
    run_in_environment(preview, handle, open_url, timeout, inherited).await
}

/// [`run_custom_command_within`] with the variables a command inherits given by the caller.
async fn run_in_environment<Open, Opening>(
    preview: &CustomPreview,
    handle: &OperationHandle,
    open_url: Open,
    timeout: Duration,
    mut inherited: Vec<(String, OsString)>,
) -> Result<OperationOutcome>
where
    Open: FnOnce(String) -> Opening,
    Opening: Future<Output = Result<()>>,
{
    keep_absolute_search_path(&mut inherited);
    if handle.is_cancelled() {
        return Ok(OperationOutcome::failed("Cancelled before execution.", "").reason(FailureReason::Cancelled));
    }
    let invocation = match &preview.action {
        CustomAction::Url { url } => {
            open_url(url.clone()).await?;
            return Ok(OperationOutcome::succeeded("Opened in the system browser.", ""));
        }
        CustomAction::Bash { script } => match find_bash().await {
            Some(bash) => ProgramInvocation {
                executable: bash,
                args: ["--noprofile", "--norc", "-p", "-c", script.as_str()]
                    .map(str::to_owned)
                    .to_vec(),
            },
            None => {
                return Ok(OperationOutcome::failed(
                    "Bash is unavailable. Install Git for Windows or choose a process command.",
                    "",
                ));
            }
        },
        CustomAction::Process { executable, args } => match resolve_program(executable, args, &inherited).await {
            Ok(invocation) => invocation,
            Err(message) => return Ok(OperationOutcome::failed(message, "")),
        },
    };
    let mut environment = inherited;
    for (name, value) in preview.variables.iter() {
        set_environment(&mut environment, command_environment_name(name), value.into());
    }
    set_environment(&mut environment, "GIT_TERMINAL_PROMPT".to_owned(), "0".into());
    if handle.is_cancelled() {
        return Ok(OperationOutcome::failed("Cancelled before execution.", "").reason(FailureReason::Cancelled));
    }
    if preview.wait_for_exit == Some(false) {
        return Ok(
            match start_detached(&invocation, Path::new(&preview.cwd), environment) {
                Ok(()) => OperationOutcome::succeeded("Started.", ""),
                Err(_) => OperationOutcome::failed(NOT_STARTED, ""),
            },
        );
    }

    let Followed { output, ended } = follow(
        invocation,
        &preview.cwd,
        environment,
        handle,
        timeout,
        CombinedLimit::Stop(OUTPUT_LIMIT),
        true,
    )
    .await;
    Ok(match ended {
        Err(Stopped::Spawn) => OperationOutcome::failed(NOT_STARTED, output),
        Err(Stopped::OutputLimit(_)) => {
            OperationOutcome::failed(format!("Output limit reached (64 KiB). {NOT_ROLLED_BACK}"), output)
        }
        Err(Stopped::Timeout) => OperationOutcome::failed(format!("Command timed out. {NOT_ROLLED_BACK}"), output),
        Err(Stopped::Cancelled) => {
            OperationOutcome::failed(format!("Cancelled. {NOT_ROLLED_BACK}"), output).reason(FailureReason::Cancelled)
        }
        Ok(program) => match program.exit_code {
            Some(0) => OperationOutcome::succeeded("Command completed.", output),
            code => OperationOutcome::failed(format!("Command exited with status {}.", shown_status(code)), output),
        },
    })
}
