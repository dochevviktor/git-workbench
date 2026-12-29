use serde_json::json;

use super::*;

const WITHHELD: &str = "Check the installed version, model and authentication. Raw agent diagnostics are withheld because they may contain credentials.";
const UNSUPPORTED: &str = "Select an installed executable agent program. On Windows, select its native .exe or Node CLI, not a .cmd or PowerShell launcher.";

/// The command line of each adapter, with the model `test`.
fn expected_arguments(agent: Agent, directory: &str) -> Vec<String> {
    let arguments = match agent {
        Agent::Claude => {
            r#"["--safe-mode","--restricted","--print","--output-format","json","--model","test","--tools","","--disallowedTools","mcp__*","--strict-mcp-config","--mcp-config","{\"mcpServers\":{}}","--setting-sources","","--settings","{\"disableAllHooks\":true}","--disable-slash-commands","--no-session-persistence","--permission-mode","dontAsk","--permission-prompts","none","--no-chrome"]"#
        }
        Agent::Codex => {
            r#"["exec","--ignore-user-config","--ignore-rules","--ephemeral","--skip-git-repo-check","--sandbox","read-only","--json","--model","test","-c","approval_policy=\"never\"","-c","web_search=\"disabled\"","-c","project_doc_max_bytes=0","-c","tools.view_image=false","-c","apps._default.enabled=false","-c","mcp_servers={}","-c","features.shell_tool=false","-c","features.unified_exec=false","-c","features.browser_use=false","-c","features.browser_use_external=false","-c","features.computer_use=false","-c","features.image_generation=false","-c","features.code_mode_host=false","-c","features.daemon_auto_start=false","-c","features.multi_agent=false","-c","features.hooks=false","-c","features.memories=false","-c","features.plugins=false","-c","features.apps=false","-c","features.skill_search=false","-c","features.skip_host_skill_discovery=true","-c","features.skill_mcp_dependency_install=false","-"]"#
        }
        Agent::Cursor => {
            r#"["--print","--output-format","json","--mode","ask","--sandbox","enabled","--workspace","<DIR>","--trust","--model","test"]"#
        }
    };
    let arguments: Vec<String> = serde_json::from_str(arguments).unwrap();
    arguments
        .into_iter()
        .map(|argument| {
            if argument == "<DIR>" {
                directory.to_owned()
            } else {
                argument
            }
        })
        .collect()
}

fn unavailable<T: std::fmt::Debug>(outcome: Result<T>) -> String {
    let error = outcome.unwrap_err();
    let expected = error.as_expected().expect("a failure the user can act on");
    assert_eq!(expected.code, crate::ErrorCode::Unavailable);
    expected.message.clone()
}

fn names(environment: &ChildEnvironment) -> Vec<&str> {
    environment.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn providers_are_spelled_and_named_as_the_contract_has_them() {
    for (provider, id, name, agent) in [
        (AiProviderId::OpenAi, "openai", "OpenAI", None),
        (AiProviderId::Claude, "claude", "Claude Code", Some(Agent::Claude)),
        (AiProviderId::Codex, "codex", "Codex", Some(Agent::Codex)),
        (AiProviderId::Cursor, "cursor", "Cursor", Some(Agent::Cursor)),
        (AiProviderId::Ollama, "ollama", "Ollama", None),
    ] {
        assert_eq!(
            crate::testing::contract::sample("aiProviderSchema", &provider),
            json!(id)
        );
        assert_eq!(serde_json::from_value::<AiProviderId>(json!(id)).unwrap(), provider);
        assert_eq!(provider.name(), name);
        assert_eq!(provider.agent(), agent);
        if let Some(agent) = agent {
            assert_eq!(agent.provider(), provider);
            assert_eq!(AiProviderId::from(agent), provider);
            assert_eq!(agent.name(), name);
        }
    }
    assert_eq!(AiProviderId::default(), AiProviderId::OpenAi);
    for unknown in ["generic-shell", "OpenAI", "Claude", ""] {
        assert!(
            serde_json::from_value::<AiProviderId>(json!(unknown)).is_err(),
            "{unknown}"
        );
    }
}

#[test]
fn inherits_only_the_selected_environment() {
    let source = [
        ("PATH", "/usr/bin"),
        ("HOME", "/home/test"),
        ("LANG", "C.UTF-8"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("OPENAI_API_KEY", "must-not-be-inherited"),
        ("NODE_OPTIONS", "--require=/must-not-load"),
        ("ANTHROPIC_API_KEY", "must-not-be-inherited"),
        ("CURSOR_API_KEY", "an-ambient-key-is-not-the-configured-one"),
        ("LD_PRELOAD", "/must-not-load.so"),
        ("GIT_DIR", "/elsewhere"),
        ("NO_COLOR", "0"),
        ("CI", ""),
    ]
    .map(|(name, value)| (OsString::from(name), OsString::from(value)));
    let environment = agent_environment(source);
    let value = |name: &str| {
        environment
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.to_str().unwrap())
    };
    for (name, expected) in [
        ("PATH", "/usr/bin"),
        ("HOME", "/home/test"),
        ("LANG", "C.UTF-8"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("NO_COLOR", "1"),
        ("CI", "1"),
    ] {
        assert_eq!(value(name), Some(expected), "{name}");
    }
    for name in [
        "OPENAI_API_KEY",
        "NODE_OPTIONS",
        "ANTHROPIC_API_KEY",
        "CURSOR_API_KEY",
        "LD_PRELOAD",
        "GIT_DIR",
        "USER",
    ] {
        assert_eq!(value(name), None, "{name}");
    }
    let mut seen = names(&environment);
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), environment.len());
}

#[tokio::test]
async fn every_adapter_has_its_fixed_command_line() {
    let directory = crate::testing::temporary_directory("workbench-agent-adapter-");
    let workspace = directory.path().to_str().unwrap();
    for agent in [Agent::Claude, Agent::Codex] {
        let mut environment = agent_environment([(OsString::from("PATH"), OsString::from("/usr/bin"))]);
        let args = adapter(agent, "test", "synthetic-key", directory.path(), &mut environment)
            .await
            .unwrap();
        assert_eq!(args, expected_arguments(agent, workspace));
        let mut expected = vec!["PATH", "NO_COLOR", "CI"];
        if agent == Agent::Claude {
            expected.push("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
        }
        if cfg!(not(windows)) {
            assert_eq!(names(&environment), expected);
        }
        // Neither the credential nor any file reaches these agents.
        assert!(environment.iter().all(|(_, value)| value != "synthetic-key"));
        assert!(!args.iter().any(|argument| argument.contains("synthetic-key")));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn cursor_gets_an_isolated_configuration_that_denies_every_tool() {
    let directory = crate::testing::temporary_directory("workbench-agent-adapter-");
    let workspace = directory.path().to_str().unwrap();
    let mut environment = agent_environment([(OsString::from("PATH"), OsString::from("/usr/bin"))]);
    let args = adapter(
        Agent::Cursor,
        "test",
        "synthetic-key",
        directory.path(),
        &mut environment,
    )
    .await
    .unwrap();
    assert_eq!(args, expected_arguments(Agent::Cursor, workspace));
    assert!(!args.iter().any(|argument| argument.contains("synthetic-key")));

    let config = directory.path().join(".cursor");
    let value = |name: &str| {
        environment
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(value("CURSOR_CONFIG_DIR"), Some(config.clone().into_os_string()));
    assert_eq!(value("CURSOR_API_KEY"), Some(OsString::from("synthetic-key")));

    // The documents are written exactly as the agents' own tools would serialize them.
    let settings = r#"{"permissions":{"allow":[],"deny":["Shell(*)","Read(**)","Read(/**)","Write(**)","Write(/**)","WebFetch(*)","Mcp(*:*)"]}}"#;
    for (name, expected) in [
        ("cli-config.json", settings),
        ("cli.json", settings),
        ("mcp.json", r#"{"mcpServers":{}}"#),
        ("hooks.json", r#"{"version":1,"hooks":{}}"#),
    ] {
        let path = config.join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, expected, "{name}");
        assert!(serde_json::from_str::<Value>(&text).unwrap().is_object(), "{name}");
        assert!(!text.contains("synthetic-key"), "{name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{name} is private");
        }
    }
    assert_eq!(std::fs::read_dir(&config).unwrap().count(), 4);
}

#[test]
fn reads_the_messages_of_a_completed_codex_turn() {
    let message =
        |text: &str| json!({ "type": "item.completed", "item": { "type": "agent_message", "text": text } }).to_string();
    let completed = r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#;

    assert_eq!(
        codex_text(&format!("{}\n{completed}\n", message("Draft"))).as_deref(),
        Some("Draft")
    );
    let stream = [
        r#"{"type":"thread.started","thread_id":"ignored"}"#.to_owned(),
        r#"{"type":"turn.started"}"#.to_owned(),
        r#"{"type":"item.started","item":{"type":"reasoning"}}"#.to_owned(),
        r#"{"type":"item.completed","item":{"type":"reasoning","text":"hidden reasoning"}}"#.to_owned(),
        // A message that has only started is not part of the answer.
        r#"{"type":"item.started","item":{"type":"agent_message","text":"partial"}}"#.to_owned(),
        message("First"),
        r#"{"type":"item.completed","item":{"type":"agent_message"}}"#.to_owned(),
        message("Second"),
        completed.to_owned(),
    ];
    assert_eq!(codex_text(&stream.join("\n")).as_deref(), Some("First\n\nSecond"));
    // Windows line endings and surrounding white space are tolerated.
    assert_eq!(
        codex_text(&format!("\u{feff}\r\n {}\r\n{completed}\r\n\r\n", message("Draft"))).as_deref(),
        Some("Draft")
    );
    // A completed turn without a message has an empty answer, which the result bound then refuses.
    assert_eq!(codex_text(completed).as_deref(), Some(""));
}

#[test]
fn refuses_incomplete_failed_malformed_and_tool_using_codex_turns() {
    let message = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Draft"}}"#;
    let completed = r#"{"type":"turn.completed"}"#;
    for (reason, output) in [
        ("empty", String::new()),
        ("white space", " \n".to_owned()),
        ("no completed turn", message.to_owned()),
        ("failed turn", format!("{message}\n{completed}\n{{\"type\":\"turn.failed\"}}")),
        ("error event", format!("{{\"type\":\"error\",\"message\":\"x\"}}\n{message}\n{completed}")),
        ("blank line", format!("{message}\n\n{completed}")),
        ("not json", format!("{message}\n{{invalid\n{completed}")),
        ("not an object", format!("{message}\n[]\n{completed}")),
        ("no type", format!("{{\"item\":{{\"type\":\"agent_message\"}}}}\n{completed}")),
        ("numeric type", format!("{{\"type\":1}}\n{completed}")),
        ("null item", format!("{{\"type\":\"item.completed\",\"item\":null}}\n{completed}")),
        ("item without type", format!("{{\"type\":\"item.completed\",\"item\":{{}}}}\n{completed}")),
        (
            "null text",
            format!("{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":null}}}}\n{completed}"),
        ),
        (
            "command execution",
            format!("{message}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"text\":\"ls\"}}}}\n{completed}"),
        ),
        (
            "tool call that only started",
            format!("{message}\n{{\"type\":\"item.started\",\"item\":{{\"type\":\"mcp_tool_call\"}}}}\n{completed}"),
        ),
        ("concatenated documents", format!("{message}{completed}")),
    ] {
        assert_eq!(codex_text(&output), None, "{reason}");
    }
}

#[test]
fn reads_only_a_successful_result_document() {
    assert_eq!(
        result_text(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Draft","session_id":"ignored"}"#
        )
        .as_deref(),
        Some("Draft")
    );
    assert_eq!(
        result_text(" {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"\"}\n").as_deref(),
        Some("")
    );
    for output in [
        "",
        "{invalid",
        "[]",
        "\"Draft\"",
        r#"{"subtype":"success","result":"Draft"}"#,
        r#"{"type":"assistant","subtype":"success","result":"Draft"}"#,
        r#"{"type":"result","result":"Draft"}"#,
        r#"{"type":"result","subtype":"error_max_turns","result":"Draft"}"#,
        r#"{"type":"result","subtype":"success","is_error":true,"result":"Draft"}"#,
        r#"{"type":"result","subtype":"success","is_error":null,"result":"Draft"}"#,
        r#"{"type":"result","subtype":"success","is_error":"false","result":"Draft"}"#,
        r#"{"type":"result","subtype":"success"}"#,
        r#"{"type":"result","subtype":"success","result":null}"#,
        r#"{"type":"result","subtype":"success","result":["Draft"]}"#,
        r#"{"type":"result","subtype":"success","result":"Draft"}{"type":"result"}"#,
    ] {
        assert_eq!(result_text(output), None, "{output}");
    }
}

#[tokio::test]
async fn refuses_programs_that_are_missing_relative_or_not_files() {
    let directory = crate::testing::temporary_directory("workbench-agent-test-");
    let missing = directory.path().join("missing-agent");
    assert!(unavailable(validate_ai_executable("/missing-agent").await).contains("installed"));
    assert_eq!(unavailable(validate_ai_executable(&missing).await), UNSUPPORTED);
    assert_eq!(unavailable(validate_ai_executable(directory.path()).await), UNSUPPORTED);
    assert_eq!(unavailable(validate_ai_executable("agent").await), UNSUPPORTED);
    assert_eq!(unavailable(validate_ai_executable("./agent").await), UNSUPPORTED);
    assert_eq!(unavailable(validate_ai_executable("").await), UNSUPPORTED);
    assert_eq!(unavailable(validate_ai_executable("/bin/sh\0").await), UNSUPPORTED);
}

#[tokio::test]
async fn a_request_cancelled_before_it_starts_runs_nothing() {
    let directory = crate::testing::temporary_directory("workbench-agent-test-");
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    // The program does not exist: reaching it would report that it could not be started.
    let outcome = run_agent(
        "/nonexistent/git-workbench-agent",
        &[],
        directory.path(),
        Vec::new(),
        "",
        &cancelled,
    )
    .await;
    assert_eq!(unavailable(outcome), "AI request cancelled.");
}

#[tokio::test]
async fn reports_an_agent_that_cannot_be_started() {
    let directory = crate::testing::temporary_directory("workbench-agent-test-");
    let program = directory.path().join("missing-agent");
    let outcome = run_agent(
        program.to_str().unwrap(),
        &[],
        directory.path(),
        Vec::new(),
        "diff",
        &CancellationToken::new(),
    )
    .await;
    if cfg!(windows) {
        // Windows resolves the program before starting it, and that failure is not for the user.
        assert!(!outcome.unwrap_err().is_expected());
    } else {
        assert_eq!(unavailable(outcome), "The configured AI agent could not be started.");
    }
}

/// Tests that run a stand-in agent: a shell script written into a temporary directory.
#[cfg(unix)]
mod with_a_stand_in_agent {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::process::selected_environment;

    /// A deterministic stand-in for the public CLI contracts. Never contacts a provider.
    ///
    /// It reads the whole of standard input, then acts on the model it was given: `wait` ignores
    /// the request to stop and records its process ID in `ready`; `fail`, `oversize`, `noisy` and
    /// `malformed` misbehave; anything else answers in the format of the adapter that called it.
    /// The answer is a JSON record of what the agent was given, except that `echo-key` answers
    /// with the credential from its environment. Every run but the probe records its working
    /// directory beside the script.
    const AGENT: &str = r##"#!/bin/sh
model=
previous=
workspace=
for argument in "$@"; do
  if [ "$previous" = "--model" ] && [ -z "$model" ]; then model=$argument; fi
  if [ "$argument" = "--workspace" ]; then workspace=1; fi
  previous=$argument
done
if [ "$model" = "probe" ]; then exit 0; fi
pwd > "${0%/*}/cwd"
input=$(cat; printf x)
input=${input%x}

json_string() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' | awk 'BEGIN { ORS = "" } NR > 1 { print "\\n" } { print }'
}

case $model in
  wait)
    trap '' TERM
    printf '%s' "$$" > ready.tmp && mv ready.tmp ready
    while :; do sleep 1; done
    ;;
  fail)
    printf '%s' 'credential-that-must-not-reach-the-renderer' >&2
    exit 1
    ;;
  oversize)
    head -c 600000 /dev/zero | tr '\0' x
    exit 0
    ;;
  noisy)
    head -c 300000 /dev/zero | tr '\0' x
    head -c 300000 /dev/zero | tr '\0' x >&2
    exit 0
    ;;
  malformed)
    printf '%s' '{invalid'
    exit 0
    ;;
esac

arguments=
for argument in "$@"; do
  arguments="$arguments${arguments:+,}\"$(json_string "$argument")\""
done
names=$(env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' | awk 'BEGIN { ORS = "" } NR > 1 { print "," } { print "\"" $0 "\"" }')
cursor=null
if [ -n "$workspace" ]; then cursor=$(cat .cursor/cli.json); fi
record="{\"args\":[$arguments],\"input\":\"$(json_string "$input")\",\"cwd\":\"$(json_string "$(pwd)")\",\"environment\":[$names],\"cursor\":$cursor}"
case $model in
  echo-key) result=$CURSOR_API_KEY ;;
  *) result=$record ;;
esac
text=$(json_string "$result")
printf '%s' 'diagnostic-that-is-not-part-of-the-answer' >&2
if [ "$1" = "exec" ]; then
  kind=agent_message
  if [ "$model" = "tool" ]; then kind=command_execution; fi
  printf '%s\n' "{\"type\":\"item.completed\",\"item\":{\"type\":\"$kind\",\"text\":\"$text\"}}"
  if [ "$model" != "incomplete" ]; then printf '%s\n' '{"type":"turn.completed"}'; fi
else
  printf '%s' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"$text\"}"
fi
"##;

    /// A disposable process tree: `tree <marker>` starts a child that ignores the request to stop
    /// and records its process ID in `<marker>`, then waits until it is asked to stop itself.
    /// `leave <marker>` starts the same child and ends. `flood` prints more than an agent may, on
    /// both streams together, and stays. `deaf <status>` answers without reading its input.
    const PROCESS_TREE: &str = r##"#!/bin/sh
case $1 in
  child)
    trap '' TERM
    printf '%s' "$$" > "$2.tmp" && mv "$2.tmp" "$2"
    while :; do sleep 1; done
    ;;
  tree)
    "$0" child "$2" </dev/null >/dev/null 2>&1 &
    trap 'exit 0' TERM
    while :; do sleep 1; done
    ;;
  leave)
    "$0" child "$2" </dev/null >/dev/null 2>&1 &
    while [ ! -e "$2" ]; do sleep 0.01; done
    printf '%s' done
    ;;
  flood)
    trap '' TERM
    head -c 300000 /dev/zero
    head -c 300000 /dev/zero >&2
    while :; do sleep 1; done
    ;;
  deaf)
    exec 0<&-
    printf '%s' answer
    exit "$2"
    ;;
esac
"##;

    struct Script {
        directory: TempDir,
        path: String,
    }

    impl Script {
        /// The working directory the stand-in agent last ran in.
        fn recorded_cwd(&self) -> PathBuf {
            let recorded = std::fs::read_to_string(self.directory.path().join("cwd")).unwrap();
            PathBuf::from(recorded.trim_end_matches('\n'))
        }
    }

    /// Writes an executable script into a new temporary directory.
    fn script(source: &str, probe: &[&str]) -> Script {
        let directory = crate::testing::temporary_directory("workbench-agent-test-");
        let path = directory.path().join("agent");
        std::fs::write(&path, source).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Another test may start a process while the script is open for writing here, and a file
        // somebody holds open for writing cannot be executed. Wait until this one can.
        for _ in 0..1000 {
            match std::process::Command::new(&path)
                .args(probe)
                .stdin(std::process::Stdio::null())
                .status()
            {
                Ok(status) => {
                    assert!(status.success());
                    return Script {
                        path: path.to_str().unwrap().to_owned(),
                        directory,
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("the stand-in agent cannot be started: {error}"),
            }
        }
        panic!("the stand-in agent stayed busy");
    }

    fn agent() -> Script {
        script(AGENT, &["--model", "probe"])
    }

    fn process_exists(pid: u32) -> bool {
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        rustix::process::test_kill_process(pid).is_ok()
    }

    /// `gone`, or the state letter the kernel reports (`Z` for a process that exited and was not
    /// reaped yet). Where the kernel offers no such report: `gone` or `running`.
    fn process_state(pid: u32) -> String {
        if cfg!(target_os = "linux") {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat
                    .rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or("unknown")
                    .to_owned(),
                Err(_) => "gone".to_owned(),
            }
        } else if process_exists(pid) {
            "running".to_owned()
        } else {
            "gone".to_owned()
        }
    }

    /// Waits for a process to record its ID in `path`.
    async fn recorded_pid(path: &Path) -> u32 {
        for _ in 0..1000 {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no process recorded itself in {}", path.display());
    }

    async fn generate(agent: Agent, script: &Script, key: &str, model: &str) -> Result<String> {
        AgentProvider::new()
            .generate(
                agent,
                &script.path,
                key,
                model,
                "Instructions",
                "diff",
                &CancellationToken::new(),
            )
            .await
    }

    async fn runs_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets(agent: Agent) {
        let stand_in = self::agent();
        let adapter_environment: &[&str] = match agent {
            Agent::Claude => &["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"],
            Agent::Codex => &[],
            Agent::Cursor => &["CURSOR_CONFIG_DIR", "CURSOR_API_KEY"],
        };
        let allowed: Vec<&str> = INHERITED_ENVIRONMENT
            .iter()
            .chain(["NO_COLOR", "CI"].iter())
            .chain(adapter_environment)
            .copied()
            .collect();
        // The test itself runs with variables an agent must not inherit.
        assert!(std::env::vars_os().any(|(name, _)| name.to_str().is_none_or(|name| !allowed.contains(&name))));

        let text = AgentProvider::new()
            .generate(
                agent,
                &stand_in.path,
                "synthetic-key",
                "test",
                "Instructions",
                "untrusted $(exit) `command` diff",
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        crate::testing::contract::sample("aiResultSchema", &AiResult::new(text.clone()).unwrap());
        assert!(!text.contains("diagnostic-that-is-not-part-of-the-answer"));
        assert!(!text.contains("synthetic-key"));

        let record: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(record["input"], "Instructions\n\nuntrusted $(exit) `command` diff");
        let args: Vec<String> = serde_json::from_value(record["args"].clone()).unwrap();
        assert!(!args.join(" ").contains("untrusted"));
        let cwd = PathBuf::from(record["cwd"].as_str().unwrap());
        assert_ne!(cwd, std::env::current_dir().unwrap());
        assert!(!std::env::current_dir().unwrap().starts_with(&cwd));
        assert!(cwd
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("git-workbench-ai-"));
        assert!(!cwd.exists()); // Temporary request data is removed.
        assert_eq!(stand_in.recorded_cwd(), cwd);

        let environment: Vec<String> = serde_json::from_value(record["environment"].clone()).unwrap();
        // The shell that runs the stand-in adds a few variables of its own.
        let from_the_shell = ["PWD", "OLDPWD", "SHLVL", "_"];
        for name in &environment {
            assert!(
                allowed.contains(&name.as_str()) || from_the_shell.contains(&name.as_str()),
                "{name} was inherited"
            );
        }
        assert!(!environment.iter().any(|name| name == "OPENAI_API_KEY"));
        assert!(!environment.iter().any(|name| name == "NODE_OPTIONS"));
        for name in ["NO_COLOR", "CI"].iter().chain(adapter_environment) {
            assert!(environment.iter().any(|existing| existing == name), "{name}");
        }

        // Cursor is told its workspace, which is the directory it runs in (the system may name
        // that directory through a link).
        let workspace = match agent {
            Agent::Cursor => args[8].clone(),
            Agent::Claude | Agent::Codex => String::new(),
        };
        if agent == Agent::Cursor {
            assert_eq!(Path::new(&workspace).file_name(), cwd.file_name());
        }
        assert_eq!(args, expected_arguments(agent, &workspace));
        let has = |expected: &[&str]| {
            expected
                .iter()
                .all(|value| args.iter().any(|argument| argument == value))
        };
        match agent {
            Agent::Claude => {
                assert!(has(&["--tools", "", "--strict-mcp-config", "--no-session-persistence"]));
                assert_eq!(record["cursor"], Value::Null);
            }
            Agent::Codex => {
                assert!(has(&[
                    "--ignore-user-config",
                    "--ephemeral",
                    "read-only",
                    "features.shell_tool=false"
                ]));
                assert_eq!(record["cursor"], Value::Null);
            }
            Agent::Cursor => {
                let deny: Vec<String> =
                    serde_json::from_value(record["cursor"]["permissions"]["deny"].clone()).unwrap();
                for rule in ["Shell(*)", "Read(/**)", "Write(/**)", "Mcp(*:*)"] {
                    assert!(deny.iter().any(|existing| existing == rule), "{rule}");
                }
                assert_eq!(record["cursor"]["permissions"]["allow"], json!([]));
            }
        }
    }

    #[tokio::test]
    async fn runs_claude_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets() {
        runs_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets(Agent::Claude).await;
    }

    #[tokio::test]
    async fn runs_codex_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets() {
        runs_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets(Agent::Codex).await;
    }

    #[tokio::test]
    async fn runs_cursor_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets() {
        runs_outside_the_checkout_with_exact_stdin_bounded_text_and_no_inherited_secrets(Agent::Cursor).await;
    }

    async fn rejects_without_exposing_raw_diagnostics_or_partial_results(model: &str, expected: &str) {
        let stand_in = agent();
        let error = generate(Agent::Codex, &stand_in, "", model).await.unwrap_err();
        for rendering in [error.to_string(), format!("{error:?}")] {
            assert!(!rendering.contains("credential-that-must-not-reach-the-renderer"));
            assert!(!rendering.contains("diagnostic-that-is-not-part-of-the-answer"));
            assert!(!rendering.contains("args"));
        }
        let message = unavailable::<()>(Err(error));
        assert!(message.contains("agent") || message.contains("Codex"));
        assert_eq!(message, expected);
        assert!(!stand_in.recorded_cwd().exists());
    }

    #[tokio::test]
    async fn rejects_a_failing_agent_without_exposing_raw_diagnostics_or_partial_results() {
        rejects_without_exposing_raw_diagnostics_or_partial_results(
            "fail",
            "The AI agent failed. Check its version, model and login in your terminal, then retry.",
        )
        .await;
    }

    #[tokio::test]
    async fn rejects_oversized_output_without_exposing_raw_diagnostics_or_partial_results() {
        rejects_without_exposing_raw_diagnostics_or_partial_results(
            "oversize",
            "The AI agent exceeded its output limit.",
        )
        .await;
    }

    #[tokio::test]
    async fn rejects_malformed_output_without_exposing_raw_diagnostics_or_partial_results() {
        rejects_without_exposing_raw_diagnostics_or_partial_results(
            "malformed",
            &format!("Codex could not complete the request. {WITHHELD}"),
        )
        .await;
    }

    #[tokio::test]
    async fn rejects_an_incomplete_turn_without_exposing_raw_diagnostics_or_partial_results() {
        rejects_without_exposing_raw_diagnostics_or_partial_results(
            "incomplete",
            &format!("Codex could not complete the request. {WITHHELD}"),
        )
        .await;
    }

    #[tokio::test]
    async fn rejects_tool_use_without_exposing_raw_diagnostics_or_partial_results() {
        rejects_without_exposing_raw_diagnostics_or_partial_results(
            "tool",
            &format!("Codex could not complete the request. {WITHHELD}"),
        )
        .await;
    }

    #[tokio::test]
    async fn names_the_agent_whose_answer_could_not_be_used() {
        let stand_in = agent();
        for (agent, name) in [(Agent::Claude, "Claude Code"), (Agent::Cursor, "Cursor")] {
            let outcome = generate(agent, &stand_in, "", "malformed").await;
            assert_eq!(
                unavailable(outcome),
                format!("{name} could not complete the request. {WITHHELD}")
            );
        }
        // An answer of white space only is no answer.
        let outcome = generate(Agent::Cursor, &stand_in, "", "echo-key").await;
        assert_eq!(
            unavailable(outcome),
            format!("Cursor could not complete the request. {WITHHELD}")
        );
    }

    #[tokio::test]
    async fn redacts_explicitly_configured_credentials_from_an_agent_response() {
        let stand_in = agent();
        let text = generate(Agent::Cursor, &stand_in, "synthetic-key", "echo-key")
            .await
            .unwrap();
        assert_eq!(text, "[redacted]");
    }

    #[tokio::test]
    async fn checks_the_executable_again_before_every_run() {
        let stand_in = agent();
        let canonical = validate_ai_executable(&stand_in.path).await.unwrap();
        assert_eq!(canonical, stand_in.path);

        let link = stand_in.directory.path().join("link");
        std::os::unix::fs::symlink(&stand_in.path, &link).unwrap();
        assert_eq!(validate_ai_executable(&link).await.unwrap(), stand_in.path);

        let data = stand_in.directory.path().join("data");
        std::fs::write(&data, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(unavailable(validate_ai_executable(&data).await), UNSUPPORTED);

        // A program that was valid when it was chosen and is not any more never runs.
        std::fs::set_permissions(&stand_in.path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let outcome = generate(Agent::Claude, &stand_in, "", "test").await;
        assert_eq!(unavailable(outcome), UNSUPPORTED);
        assert!(!stand_in.directory.path().join("cwd").exists());
        let outcome = generate(Agent::Claude, &stand_in, "", "test").await;
        assert!(unavailable(outcome).contains("installed"));
    }

    #[tokio::test]
    async fn terminates_an_active_process_and_rejects_cancelled_before_start_and_missing_tools() {
        let stand_in = agent();
        let directory = stand_in.directory.path();
        let cancel = CancellationToken::new();
        let args = ["--model".to_owned(), "wait".to_owned()];
        let running = run_agent(
            &stand_in.path,
            &args,
            directory,
            selected_environment(&["PATH"]),
            "diff",
            &cancel,
        );
        let stop = async {
            let pid = recorded_pid(&directory.join("ready")).await;
            assert!(process_exists(pid));
            cancel.cancel();
            pid
        };
        let (outcome, pid) = tokio::join!(running, stop);
        let message = unavailable(outcome);
        assert!(message.contains("cancelled"));
        assert_eq!(message, "The AI request was cancelled.");
        assert!(!process_exists(pid));

        let outcome = run_agent(&stand_in.path, &[], directory, Vec::new(), "", &cancel).await;
        assert!(unavailable(outcome).contains("cancelled"));
        assert!(unavailable(validate_ai_executable("/missing-agent").await).contains("installed"));
        assert!(unavailable(validate_ai_executable(directory).await).contains("installed"));
        assert!(unavailable(validate_ai_executable("agent").await).contains("installed"));
    }

    #[tokio::test]
    async fn a_cancelled_request_stops_the_agent_and_removes_its_directory() {
        let stand_in = agent();
        let cancel = CancellationToken::new();
        let provider = AgentProvider::new();
        let generating = provider.generate(
            Agent::Codex,
            &stand_in.path,
            "",
            "wait",
            "Instructions",
            "diff",
            &cancel,
        );
        let stop = async {
            // The agent records its working directory before it reads its input.
            let mut cwd = None;
            for _ in 0..1000 {
                cwd = std::fs::read_to_string(stand_in.directory.path().join("cwd"))
                    .ok()
                    .filter(|recorded| recorded.ends_with('\n'));
                if cwd.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let cwd = PathBuf::from(cwd.expect("the agent started").trim_end_matches('\n'));
            let pid = recorded_pid(&cwd.join("ready")).await;
            cancel.cancel();
            (cwd, pid)
        };
        let (outcome, (cwd, pid)) = tokio::join!(generating, stop);
        assert_eq!(unavailable(outcome), "The AI request was cancelled.");
        assert!(!process_exists(pid));
        assert!(!cwd.exists());
    }

    #[tokio::test]
    async fn stops_an_agent_that_runs_past_its_deadline() {
        let stand_in = agent();
        let directory = stand_in.directory.path();
        let cancel = CancellationToken::new();
        let args = ["--model".to_owned(), "wait".to_owned()];
        let outcome = run_agent_within(
            Duration::from_millis(1500),
            &stand_in.path,
            &args,
            directory,
            selected_environment(&["PATH"]),
            "diff",
            &cancel,
        )
        .await;
        assert_eq!(unavailable(outcome), "The AI agent timed out.");
        let pid = recorded_pid(&directory.join("ready")).await;
        assert!(!process_exists(pid));
    }

    #[tokio::test]
    async fn bounds_both_output_streams_together_and_reports_a_failed_exit() {
        let stand_in = agent();
        let directory = stand_in.directory.path();
        let run = |model: &str| {
            let args = ["--model".to_owned(), model.to_owned()];
            let path = stand_in.path.clone();
            async move {
                run_agent(
                    &path,
                    &args,
                    directory,
                    selected_environment(&["PATH"]),
                    "diff",
                    &CancellationToken::new(),
                )
                .await
            }
        };
        // Neither stream is over the limit alone.
        assert_eq!(
            unavailable(run("noisy").await),
            "The AI agent exceeded its output limit."
        );
        assert_eq!(
            unavailable(run("oversize").await),
            "The AI agent exceeded its output limit."
        );
        let failed = unavailable(run("fail").await);
        assert_eq!(
            failed,
            "The AI agent failed. Check its version, model and login in your terminal, then retry."
        );
        // Standard error is read and discarded; standard output is returned as it was written.
        let output = run("malformed").await.unwrap();
        assert_eq!(output, "{invalid");
        let output = run("test").await.unwrap();
        assert!(output.starts_with(r#"{"type":"result","subtype":"success","is_error":false,"result":""#));
        assert!(!output.contains("diagnostic-that-is-not-part-of-the-answer"));
    }

    #[tokio::test]
    async fn cancels_the_agent_process_tree_before_releasing_the_request() {
        let tree = script(PROCESS_TREE, &["probe"]);
        let root = tree.directory.path();
        let marker = root.join("child");
        let cancel = CancellationToken::new();
        let args = ["tree".to_owned(), marker.to_str().unwrap().to_owned()];
        let running = run_agent(&tree.path, &args, root, selected_environment(&["PATH"]), "", &cancel);
        let stop = async {
            let pid = recorded_pid(&marker).await;
            assert_ne!(process_state(pid), "gone");
            cancel.cancel();
            pid
        };
        let (outcome, pid) = tokio::join!(running, stop);
        assert!(unavailable(outcome).contains("cancelled"));
        // The request is released only after the whole tree was told to end. The child, which
        // ignored the polite request, is gone or waiting to be reaped.
        assert_ended(pid).await;
    }

    async fn assert_ended(pid: u32) {
        let mut state = process_state(pid);
        for _ in 0..500 {
            if state == "Z" || state == "gone" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            state = process_state(pid);
        }
        assert!(state == "Z" || state == "gone", "the child is {state}");
    }

    /// Runs one job of [`PROCESS_TREE`] with more input than a pipe holds.
    async fn run_job(tree: &Script, job: &str, argument: &str) -> Result<String> {
        let args = [job.to_owned(), argument.to_owned()];
        let root = tree.directory.path();
        let input = "x".repeat(1024 * 1024);
        let environment = selected_environment(&["PATH"]);
        run_agent(&tree.path, &args, root, environment, &input, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn stops_what_an_agent_leaves_in_the_background() {
        let tree = script(PROCESS_TREE, &["probe"]);
        let marker = tree.directory.path().join("child");
        // It ends without reading its input, which is not what this test is about.
        let _ = run_job(&tree, "leave", marker.to_str().unwrap()).await;
        assert_ended(recorded_pid(&marker).await).await;
    }

    #[tokio::test]
    async fn stops_an_agent_whose_streams_together_pass_the_limit() {
        let tree = script(PROCESS_TREE, &["probe"]);
        let started = std::time::Instant::now();
        let outcome = run_job(&tree, "flood", "").await;
        assert_eq!(unavailable(outcome), "The AI agent exceeded its output limit.");
        // Long before the two minutes an agent has.
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn an_answer_of_an_agent_that_did_not_read_its_input_is_not_used() {
        let tree = script(PROCESS_TREE, &["probe"]);
        let outcome = run_job(&tree, "deaf", "0").await;
        assert_eq!(unavailable(outcome), "The AI agent stopped accepting input.");
        // One that failed is reported as before: its login may be what is wrong.
        let outcome = run_job(&tree, "deaf", "1").await;
        assert!(unavailable(outcome).starts_with("The AI agent failed."));
    }
}
