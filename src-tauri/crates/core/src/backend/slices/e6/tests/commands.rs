//! The custom-command channels, with the cases of `custom-commands.test.ts` that preview or run a
//! command, and the process assertions of `p01-infrastructure.test.ts` 316.

use super::*;
use crate::backend::MutationTrust;

fn definition(script: &str) -> Value {
    json!({
        "name": "Read-only status", "target": "repository", "fields": [],
        "action": { "kind": "bash", "script": script },
    })
}

const STATUS: &str = "git status --short --branch\ngit rev-parse --short HEAD";

impl Fixture {
    /// Saves a new command and answers it.
    async fn command(&self, definition: Value) -> Value {
        let saved = self
            .ask(
                CUSTOM_COMMANDS_SAVE,
                json!({ "definition": definition, "enabled": true }),
            )
            .await;
        saved.as_array().unwrap().last().unwrap().clone()
    }

    async fn preview_in(
        &self,
        owner: OwnerId,
        id: &str,
        command: &Value,
        inputs: &[&str],
    ) -> Result<Value, BackendError> {
        let context = json!({ "repositoryId": id, "target": "repository", "value": "" });
        let request = json!({ "commandId": command["id"], "context": context, "inputs": inputs });
        self.call(owner, CUSTOM_COMMANDS_PREVIEW, request).await
    }

    async fn preview(&self, command: &Value, inputs: &[&str]) -> Result<Value, BackendError> {
        self.preview_in(1, &self.id, command, inputs).await
    }

    async fn run_in(&self, owner: OwnerId, preview: &Value) -> Result<RepositoryOperation, BackendError> {
        let request = json!({ "token": preview["token"] });
        self.app.call(owner, CUSTOM_COMMANDS_RUN, request).await
    }

    /// Runs a reviewed command to its end.
    async fn run(&self, preview: &Value) -> RepositoryOperation {
        let accepted = self.run_in(1, preview).await.expect("the command is accepted");
        self.finish(&accepted).await
    }
}

#[tokio::test]
async fn validates_branch_and_file_inputs_and_rejects_a_moved_input_branch_after_review() {
    let f = Fixture::new().await;
    let mut form = definition(STATUS);
    form["fields"] = json!([
        { "kind": "branch", "label": "Branch", "required": true, "initial": "" },
        { "kind": "file", "label": "File", "required": true, "initial": "" },
    ]);
    let command = f.command(form).await;
    let preview = f.preview(&command, &["refs/heads/main", "file.txt"]).await.unwrap();
    assert_eq!(
        preview["variables"]["input:2"],
        text(&f.repository.path.join("file.txt"))
    );
    refused(
        f.preview(&command, &["", "file.txt"]).await,
        ErrorCode::InvalidRequest,
        "required",
    );
    refused(
        f.preview(&command, &["refs/heads/main", "missing"]).await,
        ErrorCode::InvalidRequest,
        "existing file",
    );
    f.repository.git(&["branch", "input"]).await;
    let prepared = f.preview(&command, &["refs/heads/input", "file.txt"]).await.unwrap();
    f.repository.git(&["commit", "--allow-empty", "-qm", "next"]).await;
    f.repository.git(&["branch", "-f", "input", "HEAD"]).await;
    assert_eq!(f.run(&prepared).await.status, OperationStatus::Failed);
}

#[tokio::test]
async fn serializes_linked_worktrees_and_cancels_queued_work_when_its_owner_closes() {
    let f = Fixture::new().await;
    let linked = f.repository.sibling("linked");
    f.repository
        .git(&["worktree", "add", "-q", "-b", "linked", &text(&linked)])
        .await;
    let second = f.app.open_path(2, &linked).await;
    let command = f
        .command(definition("printf \"started\\n\"; sleep 0.5; printf finished"))
        .await;
    let a = f.preview(&command, &[]).await.unwrap();
    let b = f.preview_in(2, &second.id, &command, &[]).await.unwrap();
    let first = f.run_in(1, &a).await.unwrap();
    let next = f.run_in(2, &b).await.unwrap();
    f.eventually("the first command starts", || f.output(1, &first) == "started\n")
        .await;
    assert_eq!(f.output(2, &next), "");
    f.app.backend.dispose_window(2);
    assert_eq!(f.finish(&first).await.output, "started\nfinished");
    assert!(f.app.backend.list_operations(2).is_empty());
    refused(f.run_in(2, &b).await, ErrorCode::StaleSnapshot, "expired");
}

#[tokio::test]
async fn matches_the_captured_create_run_output_remove_route_without_changing_git_state() {
    let f = Fixture::new().await;
    let command = f.command(definition(STATUS)).await;
    assert_eq!(f.settings_events(), 1);
    let before = f.repository.git(&["show-ref"]).await;
    let tree = f.repository.git(&["write-tree"]).await;
    let preview = f.preview(&command, &[]).await.unwrap();
    assert_eq!(preview["cwd"], text(&f.repository.path));
    let accepted = f.run_in(1, &preview).await.unwrap();
    assert_eq!(
        (accepted.title.as_str(), accepted.command.as_str()),
        ("Custom command", "")
    );
    let result = f.finish(&accepted).await;
    assert_eq!(result.status, OperationStatus::Succeeded, "{result:?}");
    assert_eq!(serde_json::to_value(&result).unwrap()["kind"], "custom-command");
    assert_eq!(result.command, "Read-only status");
    assert!(result.output.contains("## main"));
    let head = f.repository.git(&["rev-parse", "--short", "HEAD"]).await;
    assert!(result.output.contains(head.trim()));
    assert_eq!(f.repository.git(&["show-ref"]).await, before);
    assert_eq!(f.repository.git(&["write-tree"]).await, tree);
    assert_eq!(f.repository.git(&["status", "--porcelain"]).await, "");
    refused(f.run_in(1, &preview).await, ErrorCode::StaleSnapshot, "Preview expired");
    let left = f.ask(CUSTOM_COMMANDS_REMOVE, selection(&command)).await;
    assert_eq!(left, json!([]));
    assert_eq!(f.ask(CUSTOM_COMMANDS_LIST, Value::Null).await, json!([]));
    assert_eq!(f.settings_events(), 2);
}

#[tokio::test]
async fn round_trips_shared_definitions_through_the_dialogs_and_imports_them_disabled() {
    let f = Fixture::new().await;
    let command = f.command(definition(STATUS)).await;
    let shared = f.repository.sibling("shared.json");
    // Dismissed dialogs write and read nothing.
    assert_eq!(f.ask(CUSTOM_COMMANDS_EXPORT, selection(&command)).await, Value::Null);
    assert_eq!(f.ask(CUSTOM_COMMANDS_IMPORT, Value::Null).await, Value::Null);
    f.app.shell.reply_save(Some(shared.clone()));
    f.ask(CUSTOM_COMMANDS_EXPORT, selection(&command)).await;
    let (_, dialog) = f.app.shell.save_dialogs().pop().unwrap();
    assert_eq!(dialog.title.as_deref(), Some("Export custom command"));
    assert_eq!(dialog.default_path.as_deref(), Some(Path::new("custom-command.json")));
    assert_eq!(dialog.filters[0].extensions, ["json"]);
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&shared).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    f.app
        .shell
        .reply_save(Some(f.repository.sibling("absent").join("shared.json")));
    refused(
        f.call(1, CUSTOM_COMMANDS_EXPORT, selection(&command)).await,
        ErrorCode::Unavailable,
        "The custom command could not be exported.",
    );

    // A second export replaces the file, and never what a link leads to.
    std::fs::write(&shared, "an earlier export").unwrap();
    std::os::unix::fs::symlink(&shared, f.repository.sibling("link.json")).unwrap();
    f.app.shell.reply_save(Some(f.repository.sibling("link.json")));
    refused(
        f.call(1, CUSTOM_COMMANDS_EXPORT, selection(&command)).await,
        ErrorCode::InvalidRequest,
        "Choose a regular destination file without links.",
    );
    assert_eq!(std::fs::read_to_string(&shared).unwrap(), "an earlier export");
    let mut earlier = std::fs::File::open(&shared).unwrap();
    f.app.shell.reply_save(Some(shared.clone()));
    f.ask(CUSTOM_COMMANDS_EXPORT, selection(&command)).await;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut earlier, &mut content).unwrap();
    assert_eq!(content, "an earlier export", "the earlier file was written to");

    f.app.shell.reply_open(vec![shared.clone()]);
    let imported = f.ask(CUSTOM_COMMANDS_IMPORT, Value::Null).await;
    assert_eq!(imported.as_array().unwrap().len(), 2);
    assert_eq!(imported[1]["enabled"], false);
    assert_eq!(f.settings_events(), 2);
    refused(f.preview(&imported[1], &[]).await, ErrorCode::InvalidRequest, "enable");
    let edit = json!({
        "id": command["id"], "revision": command["revision"],
        "definition": definition(STATUS), "enabled": false,
    });
    f.ask(CUSTOM_COMMANDS_SAVE, edit).await;
    refused(
        f.call(1, CUSTOM_COMMANDS_REMOVE, selection(&command)).await,
        ErrorCode::StaleSnapshot,
        "changed",
    );
    std::fs::write(&shared, "{broken").unwrap();
    f.app.shell.reply_open(vec![shared]);
    refused(
        f.call(1, CUSTOM_COMMANDS_IMPORT, Value::Null).await,
        ErrorCode::InvalidRequest,
        "not a readable custom commands JSON file (maximum 2 MiB).",
    );
    let list = f.ask(CUSTOM_COMMANDS_LIST, Value::Null).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn binds_previews_to_owner_definition_revision_target_and_repository_head() {
    let f = Fixture::new().await;
    let command = f.command(definition(STATUS)).await;
    let preview = f.preview(&command, &[]).await.unwrap();
    refused(f.run_in(2, &preview).await, ErrorCode::StaleSnapshot, "expired");
    f.repository.git(&["commit", "--allow-empty", "-qm", "Moved"]).await;
    assert!(f.run(&preview).await.message.contains("changed"));
    let next = f.preview(&command, &[]).await.unwrap();
    let edit = json!({
        "id": command["id"], "revision": command["revision"],
        "definition": definition(STATUS), "enabled": false,
    });
    f.ask(CUSTOM_COMMANDS_SAVE, edit).await;
    assert!(f.run(&next).await.message.contains("changed"));

    let command = f.command(definition(STATUS)).await;
    let context = json!({ "repositoryId": f.id, "target": "commit", "value": f.repository.head().await });
    let request = json!({ "commandId": command["id"], "context": context, "inputs": [] });
    refused(
        f.call(1, CUSTOM_COMMANDS_PREVIEW, request).await,
        ErrorCode::InvalidRequest,
        "target",
    );
}

/// The first request of a window restores its tabs, which is not the end of the window.
#[tokio::test]
async fn a_preview_can_be_the_first_request_of_a_window() {
    let f = Fixture::new().await;
    let command = f.command(definition(STATUS)).await;
    f.app.backend.dispose_window(1);
    let preview = f.preview(&command, &[]).await.unwrap();
    assert_eq!(f.run(&preview).await.status, OperationStatus::Succeeded);
}

#[tokio::test]
async fn opens_a_url_through_the_shell_and_picks_an_input_file() {
    let f = Fixture::new().await;
    let mut link = definition("");
    link["action"] = json!({ "kind": "url", "url": "https://example.test/?q=${git}&n=${repo:name}" });
    let command = f.command(link).await;
    let preview = f.preview(&command, &[]).await.unwrap();
    assert_eq!(f.run(&preview).await.message, "Opened in the system browser.");
    assert_eq!(f.app.shell.opened_urls(), [preview["action"]["url"].as_str().unwrap()]);

    assert_eq!(f.ask(CUSTOM_COMMANDS_PICK_INPUT_FILE, Value::Null).await, Value::Null);
    f.app.shell.reply_open(vec!["/fixture/input".into()]);
    assert_eq!(
        f.ask(CUSTOM_COMMANDS_PICK_INPUT_FILE, Value::Null).await,
        "/fixture/input"
    );
    let (_, dialog) = f.app.shell.open_dialogs().pop().unwrap();
    assert_eq!(dialog.title.as_deref(), Some("Select command input file"));
}

/// Writes its process ID, ignores SIGTERM and waits to be killed.
const WAIT: &str = "trap '' TERM; echo $$ > \"$1\"; while :; do sleep 1; done";

async fn serializes_with_its_parent(submodule: bool) {
    let f = Fixture::new().await;
    let other = TempRepo::with_commit().await;
    let child = if submodule {
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &text(&other.path),
            "child",
        ];
        f.repository.git(&add).await;
        f.repository.path.join("child")
    } else {
        let linked = f.repository.sibling("linked");
        f.repository
            .git(&["worktree", "add", "-q", "-b", "linked", &text(&linked)])
            .await;
        linked
    };
    let linked = f.app.open_path(2, &child).await;
    if submodule {
        f.app.trust(2, &linked.id).await;
    }
    let independent = f.app.open_trusted(3, &other).await;
    let process = |args: Value| {
        let action = json!({ "kind": "process", "executable": "/bin/sh", "args": args });
        json!({ "name": "P01 fixture", "target": "repository", "fields": [], "action": action })
    };
    let marker = f.repository.sibling("active");
    let queued_marker = f.repository.sibling("queued");
    let waiting = |marker: &Path| process(json!(["-c", WAIT, "sh", text(marker)]));
    let (one, two, three) = (
        f.command(waiting(&marker)).await,
        f.command(waiting(&queued_marker)).await,
        f.command(process(json!(["-c", "printf independent"]))).await,
    );
    let a = f.preview(&one, &[]).await.unwrap();
    let b = f.preview_in(2, &linked.id, &two, &[]).await.unwrap();
    let c = f.preview_in(3, &independent.id, &three, &[]).await.unwrap();

    let active = f.run_in(1, &a).await.unwrap();
    let pid = || std::fs::read_to_string(&marker).unwrap_or_default().trim().to_owned();
    f.eventually("the first command runs", || !pid().is_empty()).await;
    let pid = pid();
    let queued = f.run_in(2, &b).await.unwrap();
    f.call(2, REPOSITORY_CANCEL_OPERATION, json!({ "operationId": queued.id }))
        .await
        .unwrap();
    assert_eq!(f.app.finished(2, &queued.id).await.status, OperationStatus::Cancelled);
    assert!(!queued_marker.exists());
    let concurrent = f.run_in(3, &c).await.unwrap();
    assert_eq!(
        f.app.finished(3, &concurrent.id).await.status,
        OperationStatus::Succeeded
    );
    assert_eq!(f.find(1, &active).unwrap().status, OperationStatus::Running);

    let Fixture { app, repository, .. } = f;
    let _profile = app.shutdown().await;
    #[cfg(target_os = "linux")]
    assert!(["Z", "gone"].contains(&process_state(&pid).as_str()));
    assert!(!queued_marker.exists());
    drop(repository);
}

#[tokio::test]
async fn serializes_a_linked_worktree_with_its_parent_and_shutdown_ends_the_running_process() {
    serializes_with_its_parent(false).await;
}

#[tokio::test]
async fn serializes_a_submodule_with_its_parent_and_shutdown_ends_the_running_process() {
    serializes_with_its_parent(true).await;
}

// The facade's half of `waitForExit: false`: the queue is held only for the start.
#[tokio::test]
async fn a_command_that_is_not_waited_for_releases_the_repository_at_once() {
    let f = Fixture::new().await;
    let release = f.repository.sibling("release");
    let ended = f.repository.sibling("ended");
    let script = format!(
        "n=0; while [ ! -e '{}' ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done; : > '{}'",
        text(&release),
        text(&ended)
    );
    let mut detached = definition(&script);
    detached["waitForExit"] = json!(false);
    let command = f.command(detached).await;
    let preview = f.preview(&command, &[]).await.unwrap();
    let result = f.run(&preview).await;
    assert_eq!(
        (result.status, result.message.as_str()),
        (OperationStatus::Succeeded, "Started.")
    );
    let session = f.app.backend.operation_session(1, &f.id).unwrap();
    f.app
        .backend
        .with_repository_mutation(session.mutation_key(), MutationTrust::Required, || async { Ok(()) })
        .await
        .unwrap();
    assert!(!ended.exists());
    std::fs::write(&release, "").unwrap();
    f.eventually("the command ends on its own", || ended.exists()).await;
}
