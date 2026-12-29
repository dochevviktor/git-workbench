//! Locally installed command-line agents, run as child processes.
//!
//! Fixed adapters only. What the user approved reaches the agent on standard input, never as shell
//! source or as process arguments. Each request runs in a private, empty directory outside any
//! checkout, with a selected environment, every tool and configuration source of the agent turned
//! off, and bounded output and lifetime. What the agent prints besides its answer is withheld: it
//! may contain credentials.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::openai_provider::{optional_string, trim_ecmascript, AiResult};
use crate::error::{Error, Result};
use crate::git::redact_url_credentials;
use crate::process::{
    find_program, program_invocation, selected_environment_from, supervise, CombinedLimit, Stopped, Supervised,
};

/// Longest an agent may run.
pub const AGENT_TIMEOUT: Duration = Duration::from_secs(120);

/// Most bytes an agent may write to standard output and standard error together.
pub const AGENT_OUTPUT_LIMIT: usize = 512 * 1024;

/// How long a stopped agent has to exit before it is killed. Nothing of its work is kept, and the
/// user waits for it when quitting.
const AGENT_STOP_GRACE: Duration = Duration::from_millis(300);

/// Who generates the text (`aiProviderSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProviderId {
    #[default]
    OpenAi,
    Claude,
    Codex,
    Cursor,
    Ollama,
}

impl AiProviderId {
    /// The provider as the user reads it (`aiProviderNames`).
    pub fn name(self) -> &'static str {
        match self {
            AiProviderId::OpenAi => "OpenAI",
            AiProviderId::Claude => "Claude Code",
            AiProviderId::Codex => "Codex",
            AiProviderId::Cursor => "Cursor",
            AiProviderId::Ollama => "Ollama",
        }
    }

    /// The command-line agent behind this provider, when it is one.
    pub fn agent(self) -> Option<Agent> {
        match self {
            AiProviderId::Claude => Some(Agent::Claude),
            AiProviderId::Codex => Some(Agent::Codex),
            AiProviderId::Cursor => Some(Agent::Cursor),
            AiProviderId::OpenAi | AiProviderId::Ollama => None,
        }
    }
}

/// The providers that run a locally installed command-line agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agent {
    Claude,
    Codex,
    Cursor,
}

impl Agent {
    pub fn provider(self) -> AiProviderId {
        match self {
            Agent::Claude => AiProviderId::Claude,
            Agent::Codex => AiProviderId::Codex,
            Agent::Cursor => AiProviderId::Cursor,
        }
    }

    /// The agent as the user reads it.
    pub fn name(self) -> &'static str {
        self.provider().name()
    }
}

impl From<Agent> for AiProviderId {
    fn from(agent: Agent) -> Self {
        agent.provider()
    }
}

/// Checks that `path` names a program an adapter can start, and returns its canonical path.
///
/// The path must be absolute and lead to a regular, executable file. On Windows it must be a
/// native executable or a Node CLI: a batch or PowerShell launcher is refused, because starting
/// one means handing text to a command shell. The result is always valid Unicode, so it can be
/// stored in settings and sent across IPC unchanged.
pub async fn validate_ai_executable(path: impl AsRef<Path>) -> Result<String> {
    match canonical_executable(path.as_ref()).await {
        Some(canonical) => Ok(canonical),
        None => Err(Error::unavailable(
            "Select an installed executable agent program. On Windows, select its native .exe or Node CLI, not a .cmd or PowerShell launcher.",
        )),
    }
}

async fn canonical_executable(path: &Path) -> Option<String> {
    // Rooted, with or without a drive letter: a name is never searched for on `PATH`, and a
    // relative path is never resolved against the working directory.
    if !path.has_root() {
        return None;
    }
    let canonical = find_program(path.to_str()?).await?;
    let canonical = canonical.to_str()?.to_owned();
    program_invocation(&canonical, &[]).await.ok()?;
    Some(canonical)
}

/// Generates text with a command-line agent.
///
/// `executable` is a path [`validate_ai_executable`] returned; it is checked again before every
/// run. `key` is the explicitly configured credential (Cursor only), empty when there is none.
/// A failure is an expected `UNAVAILABLE` error with a fixed message.
#[async_trait]
pub trait AgentGenerate: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn generate(
        &self,
        agent: Agent,
        executable: &str,
        key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String>;
}

/// Fixed adapters only. User input is stdin, never shell source or arbitrary process arguments.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgentProvider;

impl AgentProvider {
    pub fn new() -> Self {
        Self
    }
}

/// The variables an agent inherits. Everything else in this process's environment, provider
/// credentials and runtime options included, stays out of the child.
const INHERITED_ENVIRONMENT: [&str; 10] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

const CODEX_OVERRIDES: [&str; 22] = [
    "approval_policy=\"never\"",
    "web_search=\"disabled\"",
    "project_doc_max_bytes=0",
    "tools.view_image=false",
    "apps._default.enabled=false",
    "mcp_servers={}",
    "features.shell_tool=false",
    "features.unified_exec=false",
    "features.browser_use=false",
    "features.browser_use_external=false",
    "features.computer_use=false",
    "features.image_generation=false",
    "features.code_mode_host=false",
    "features.daemon_auto_start=false",
    "features.multi_agent=false",
    "features.hooks=false",
    "features.memories=false",
    "features.plugins=false",
    "features.apps=false",
    "features.skill_search=false",
    "features.skip_host_skill_discovery=true",
    "features.skill_mcp_dependency_install=false",
];

const CURSOR_SETTINGS: &str = r#"{"permissions":{"allow":[],"deny":["Shell(*)","Read(**)","Read(/**)","Write(**)","Write(/**)","WebFetch(*)","Mcp(*:*)"]}}"#;

type ChildEnvironment = Vec<(String, OsString)>;

fn set(environment: &mut ChildEnvironment, name: &str, value: impl Into<OsString>) {
    let value = value.into();
    match environment.iter_mut().find(|(existing, _)| existing == name) {
        Some(entry) => entry.1 = value,
        None => environment.push((name.to_owned(), value)),
    }
}

/// The environment every agent starts with, selected from `source`.
fn agent_environment(source: impl IntoIterator<Item = (OsString, OsString)>) -> ChildEnvironment {
    let mut environment = selected_environment_from(&INHERITED_ENVIRONMENT, source);
    set(&mut environment, "NO_COLOR", "1");
    set(&mut environment, "CI", "1");
    environment
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

async fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(contents.as_bytes()).await?;
    file.flush().await
}

/// The arguments of one adapter. Cursor also gets its configuration written into `directory`,
/// and both it and Claude Code get their additions to `environment`.
async fn adapter(
    agent: Agent,
    model: &str,
    key: &str,
    directory: &Path,
    environment: &mut ChildEnvironment,
) -> Result<Vec<String>> {
    match agent {
        Agent::Claude => {
            set(environment, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            Ok(strings(&[
                "--safe-mode",
                "--restricted",
                "--print",
                "--output-format",
                "json",
                "--model",
                model,
                "--tools",
                "",
                "--disallowedTools",
                "mcp__*",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--setting-sources",
                "",
                "--settings",
                r#"{"disableAllHooks":true}"#,
                "--disable-slash-commands",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
                "--permission-prompts",
                "none",
                "--no-chrome",
            ]))
        }
        Agent::Codex => {
            let mut args = strings(&[
                "exec",
                "--ignore-user-config",
                "--ignore-rules",
                "--ephemeral",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--json",
                "--model",
                model,
            ]);
            for setting in CODEX_OVERRIDES {
                args.push("-c".to_owned());
                args.push(setting.to_owned());
            }
            args.push("-".to_owned());
            Ok(args)
        }
        Agent::Cursor => {
            let workspace = directory
                .to_str()
                .ok_or_else(|| Error::internal("The agent workspace path is not valid Unicode."))?;
            let config = directory.join(".cursor");
            tokio::fs::create_dir(&config).await?;
            // Isolate the CLI configuration as well as its workspace. Native Cursor authentication is
            // deliberately not copied; its explicitly selected API key lives only in the child environment.
            set(environment, "CURSOR_CONFIG_DIR", config.clone().into_os_string());
            set(environment, "CURSOR_API_KEY", key);
            write_private(&config.join("cli-config.json"), CURSOR_SETTINGS).await?;
            write_private(&config.join("cli.json"), CURSOR_SETTINGS).await?;
            write_private(&config.join("mcp.json"), r#"{"mcpServers":{}}"#).await?;
            write_private(&config.join("hooks.json"), r#"{"version":1,"hooks":{}}"#).await?;
            Ok(strings(&[
                "--print",
                "--output-format",
                "json",
                "--mode",
                "ask",
                "--sandbox",
                "enabled",
                "--workspace",
                workspace,
                "--trust",
                "--model",
                model,
            ]))
        }
    }
}

struct CodexItem {
    kind: String,
    text: Option<String>,
}

struct CodexEvent {
    kind: String,
    item: Option<CodexItem>,
}

fn codex_event(line: &str) -> Option<CodexEvent> {
    let value: Value = serde_json::from_str(line).ok()?;
    let event = value.as_object()?;
    let kind = event.get("type")?.as_str()?.to_owned();
    let item = match event.get("item") {
        None => None,
        Some(item) => {
            let item = item.as_object()?;
            Some(CodexItem {
                kind: item.get("type")?.as_str()?.to_owned(),
                text: optional_string(item, "text")?.map(str::to_owned),
            })
        }
    };
    Some(CodexEvent { kind, item })
}

/// The messages of a completed Codex turn, one per line. `None` when the event stream is
/// malformed, the turn did not complete, or the agent used anything but messages and reasoning.
fn codex_text(output: &str) -> Option<String> {
    let events = trim_ecmascript(output)
        .split('\n')
        .map(codex_event)
        .collect::<Option<Vec<_>>>()?;
    let completed = events.iter().any(|event| event.kind == "turn.completed");
    let failed = events
        .iter()
        .any(|event| event.kind == "turn.failed" || event.kind == "error");
    if !completed || failed {
        return None;
    }
    let used_a_tool = events
        .iter()
        .filter_map(|event| event.item.as_ref())
        .any(|item| item.kind != "agent_message" && item.kind != "reasoning");
    if used_a_tool {
        return None;
    }
    let messages: Vec<&str> = events
        .iter()
        .filter(|event| event.kind == "item.completed")
        .filter_map(|event| event.item.as_ref())
        .filter(|item| item.kind == "agent_message")
        .map(|item| item.text.as_deref().unwrap_or_default())
        .collect();
    Some(messages.join("\n"))
}

/// The answer in the result document Claude Code and Cursor print. `None` for anything but a
/// successful result.
fn result_text(output: &str) -> Option<String> {
    let value: Value = serde_json::from_str(output).ok()?;
    let result = value.as_object()?;
    if result.get("type")?.as_str()? != "result" || result.get("subtype")?.as_str()? != "success" {
        return None;
    }
    if result
        .get("is_error")
        .is_some_and(|is_error| is_error != &Value::Bool(false))
    {
        return None;
    }
    Some(result.get("result")?.as_str()?.to_owned())
}

/// A new directory only this user can enter, in the system's temporary directory.
async fn private_directory() -> Result<tempfile::TempDir> {
    let created = tokio::task::spawn_blocking(|| {
        let mut builder = tempfile::Builder::new();
        builder.prefix("git-workbench-ai-");
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        builder.tempdir()
    })
    .await;
    match created {
        Ok(directory) => Ok(directory?),
        Err(_) => Err(Error::internal("The agent workspace could not be created.")),
    }
}

/// Removes the request's directory. One that is already gone counts as removed.
async fn remove(directory: tempfile::TempDir) -> Result<()> {
    match tokio::task::spawn_blocking(move || directory.close()).await {
        Ok(Err(error)) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        Ok(_) => Ok(()),
        Err(_) => Err(Error::internal("The agent workspace could not be removed.")),
    }
}

#[async_trait]
impl AgentGenerate for AgentProvider {
    async fn generate(
        &self,
        agent: Agent,
        executable: &str,
        key: &str,
        model: &str,
        instructions: &str,
        material: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        validate_ai_executable(executable).await?;
        // Dropping the request, not only finishing it, removes the directory.
        let directory = private_directory().await?;
        let outcome = async {
            let mut environment = agent_environment(std::env::vars_os());
            let args = adapter(agent, model, key, directory.path(), &mut environment).await?;
            let output = run_agent(
                executable,
                &args,
                directory.path(),
                environment,
                &format!("{instructions}\n\n{material}"),
                cancel,
            )
            .await?;
            let text = match agent {
                Agent::Codex => codex_text(&output),
                Agent::Claude | Agent::Cursor => result_text(&output),
            };
            let mut text = text.ok_or_else(|| Error::internal("The agent result is incomplete or unsupported."))?;
            if !key.is_empty() {
                text = text.replace(key, "[redacted]");
            }
            Ok::<_, Error>(AiResult::new(trim_ecmascript(&redact_url_credentials(&text)))?.text)
        }
        .await;
        // A directory that cannot be removed fails the request, whatever the agent answered.
        remove(directory).await?;
        outcome.map_err(|error| {
            if error.is_expected() {
                error
            } else {
                Error::unavailable(format!(
                    "{} could not complete the request. Check the installed version, model and authentication. Raw agent diagnostics are withheld because they may contain credentials.",
                    agent.name()
                ))
            }
        })
    }
}

/// Private, bounded IO; cancellation drains the active process tree before settling the request.
///
/// Runs `executable` with exactly `args` and `env` in `cwd`, writes `input` to its standard input
/// and returns its standard output. Standard error is read and counted, never returned. Every
/// outcome but a clean exit is an expected `UNAVAILABLE` error; only a program that cannot be
/// started as it is (Windows: a batch or PowerShell script) is an internal one.
pub async fn run_agent(
    executable: &str,
    args: &[String],
    cwd: &Path,
    env: Vec<(String, OsString)>,
    input: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    run_agent_within(AGENT_TIMEOUT, executable, args, cwd, env, input, cancel).await
}

async fn run_agent_within(
    timeout: Duration,
    executable: &str,
    args: &[String],
    cwd: &Path,
    env: ChildEnvironment,
    input: &str,
    cancel: &CancellationToken,
) -> Result<String> {
    if cancel.is_cancelled() {
        return Err(Error::unavailable("AI request cancelled."));
    }
    let invocation = program_invocation(executable, args)
        .await
        .map_err(|error| Error::internal(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(Error::unavailable("AI request cancelled."));
    }
    let output = supervise(Supervised {
        program: invocation.executable,
        args: invocation.args,
        cwd: cwd.to_owned(),
        env,
        stdin: Some(input.as_bytes().to_vec()),
        timeout,
        stdout_limit: AGENT_OUTPUT_LIMIT,
        stderr_limit: AGENT_OUTPUT_LIMIT,
        discard_stdout: false,
        cancel: Some(cancel.clone()),
        on_stdout: None,
        on_stderr: None,
        grace: AGENT_STOP_GRACE,
        combined_limit: Some(CombinedLimit::Stop(AGENT_OUTPUT_LIMIT)),
        read_while_stopping: false,
        end_group_after_exit: true,
        drop_incomplete_text: false,
    })
    .await
    .map_err(|stopped| {
        Error::unavailable(match stopped {
            Stopped::Spawn => "The configured AI agent could not be started.",
            Stopped::Timeout => "The AI agent timed out.",
            Stopped::Cancelled => "The AI request was cancelled.",
            Stopped::OutputLimit(_) => "The AI agent exceeded its output limit.",
        })
    })?;
    if output.exit_code != Some(0) {
        return Err(Error::unavailable(
            "The AI agent failed. Check its version, model and login in your terminal, then retry.",
        ));
    }
    // An agent that failed says more with its exit status than with the input it left. One that
    // reports success answered without having seen all of the request.
    if output.input_refused {
        return Err(Error::unavailable("The AI agent stopped accepting input."));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests;
