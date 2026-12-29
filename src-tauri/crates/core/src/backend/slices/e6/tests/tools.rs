//! The external-tool channels, with the cases of `external-tools.test.ts` that start a tool. The
//! tools are `/bin/sh` scripts, which use positional and lower-case variables only: every `$NAME`
//! of a tool argument is a placeholder.

use super::*;

/// Prints the name of the file it is given, then waits to be stopped.
const HOLD: &str = "printf '%s\\n' \"$1\"; while :; do sleep 1; done";

/// A tool that runs `script`; `arguments` become `$1`, `$2`, ...
fn tool(kind: &str, script: &str, arguments: &[&str]) -> Value {
    let mut args = vec!["-c", script, "sh"];
    args.extend(arguments);
    json!({ "kind": kind, "name": "Test tool", "executable": "/bin/sh", "args": args })
}

/// Three commits that each rewrite `path`.
struct History {
    f: Fixture,
    path: &'static str,
    base: String,
    middle: String,
}

impl History {
    async fn new(path: &'static str) -> Self {
        let repository = TempRepo::init().await;
        repository.git(&["config", "core.autocrlf", "false"]).await;
        let base = repository.commit_file(path, "base\r\n", "Base").await;
        let middle = repository.commit_file(path, "middle\r\n", "Middle").await;
        repository.commit_file(path, "latest\r\n", "Latest").await;
        let f = Fixture::over(repository).await;
        Self { f, path, base, middle }
    }

    fn revision(&self) -> Value {
        json!({ "kind": "revision", "commitId": self.middle, "path": self.path, "line": 1 })
    }

    fn working(&self) -> Value {
        json!({ "kind": "working", "area": "unstaged", "path": self.path, "line": 1 })
    }

    async fn save(&self, definition: Value) -> Value {
        let saved = self
            .f
            .ask(EXTERNAL_TOOLS_SAVE, json!({ "definition": definition }))
            .await;
        saved.as_array().unwrap().last().unwrap().clone()
    }

    fn request(&self, tool: &Value, target: Value) -> Value {
        json!({ "repositoryId": self.f.id, "tool": selection(tool), "target": target })
    }

    async fn start(&self, tool: &Value, target: Value) -> RepositoryOperation {
        self.f.start(EXTERNAL_TOOLS_RUN, self.request(tool, target)).await
    }

    async fn execute(&self, definition: Value, target: Value) -> RepositoryOperation {
        let tool = self.save(definition).await;
        let accepted = self.start(&tool, target).await;
        self.f.finish(&accepted).await
    }

    /// Waits until the tool has printed the path of the file it was given.
    async fn materialized(&self, operation: &RepositoryOperation) -> String {
        self.f
            .eventually("the tool prints its file", || {
                self.f.output(1, operation).trim_end().ends_with(self.path)
            })
            .await;
        let path = self.f.output(1, operation).trim_end().to_owned();
        assert!(path.contains("git-workbench-tool-"), "{path}");
        assert!(Path::new(&path).exists());
        path
    }
}

#[tokio::test]
async fn cancels_on_owner_close_and_releases_temporary_files_across_repeated_launches() {
    let h = History::new("value.txt").await;
    let tool = h.save(tool("editor", HOLD, &["$LOCAL"])).await;
    for count in 0..3 {
        if count > 0 {
            h.f.app.open(1, &h.f.repository).await;
        }
        let running = h.start(&tool, h.revision()).await;
        let path = h.materialized(&running).await;
        h.f.app.backend.dispose_window(1);
        h.f.eventually("the temporary file is removed", || !Path::new(&path).exists())
            .await;
    }
}

#[tokio::test]
async fn hands_off_exact_historical_versions_without_changing_git_or_checkout() {
    let h = History::new("value.txt").await;
    let before = h.f.repository.git(&["show-ref"]).await;
    let index = h.f.repository.git(&["write-tree"]).await;
    let reader = tool("diff", "cat \"$1\" \"$2\"", &["$REMOTE", "$LOCAL"]);
    let result = h.execute(reader, h.revision()).await;
    assert_eq!(result.status, OperationStatus::Succeeded, "{result:?}");
    assert_eq!(result.output, "base\r\nmiddle\r\n");
    assert_eq!(result.title, "External tool");
    assert_eq!(serde_json::to_value(&result).unwrap()["kind"], "external-tool");
    assert_eq!(h.f.repository.read(h.path), "latest\r\n");
    assert_eq!(h.f.repository.git(&["show-ref"]).await, before);
    assert_eq!(h.f.repository.git(&["write-tree"]).await, index);
    assert_eq!(h.f.repository.git(&["status", "--porcelain"]).await, "");

    let terminal = tool("terminal", "pwd", &[]);
    let terminal = h.execute(terminal, json!({ "kind": "repository" })).await;
    assert_eq!(terminal.output.trim(), text(&h.f.repository.path));
}

#[tokio::test]
async fn returns_merge_output_for_explicit_review_and_preserves_the_conflict_snapshot_guard() {
    let h = History::new("conflict.txt").await;
    let repository = &h.f.repository;
    repository.git(&["checkout", "-qb", "side", &h.base]).await;
    repository.commit_file(h.path, "side\r\n", "Side").await;
    repository.git(&["checkout", "-q", "main"]).await;
    assert!(repository.try_git(&["merge", "side"]).await.is_err());
    let state =
        h.f.ask(REPOSITORY_GET_CONFLICTS, json!({ "id": h.f.id, "path": h.path }))
            .await;
    let before = std::fs::read(repository.path.join(h.path)).unwrap();
    let index = repository.git(&["ls-files", "-u"]).await;
    let merger = || tool("merge", "printf 'reviewed\\r\\n' > \"$1\"", &["$MERGED"]);
    let target = json!({ "kind": "conflict", "path": h.path, "snapshot": state["snapshot"] });
    let result = h.execute(merger(), target.clone()).await;
    assert_eq!(result.status, OperationStatus::Succeeded, "{result:?}");
    let draft = result.result.expect("the merge output");
    assert_eq!(draft.kind, "external-merge");
    assert_eq!(
        draft.value,
        json!({
            "path": h.path, "snapshot": state["snapshot"], "content": "reviewed\r\n",
            "keptPath": draft.value["keptPath"],
        })
    );
    assert_eq!(std::fs::read(repository.path.join(h.path)).unwrap(), before);
    assert_eq!(repository.git(&["ls-files", "-u"]).await, index);

    repository.write(h.path, "external edit\n");
    assert_eq!(h.execute(merger(), target).await.status, OperationStatus::Failed);
    let resolve = json!({
        "id": h.f.id, "path": h.path, "snapshot": state["snapshot"], "content": "reviewed\r\n",
    });
    let refusal = h.f.call(1, REPOSITORY_RESOLVE_CONFLICT, resolve).await.unwrap_err();
    assert!(refusal.message.contains("changed"), "{refusal:?}");
}

#[tokio::test]
async fn persists_settings_checks_stale_edits_and_removal_and_refuses_a_window_without_the_repository() {
    let h = History::new("value.txt").await;
    let definition = tool("diff", "true", &["$LOCAL"]);
    let saved = h.save(definition.clone()).await;
    assert_eq!(h.f.settings_events(), 1);
    assert_eq!(h.f.ask(EXTERNAL_TOOLS_LIST, Value::Null).await, json!([saved]));
    let mut edit = selection(&saved);
    edit["definition"] = definition;
    edit["definition"]["name"] = json!("Renamed");
    let edited = h.f.ask(EXTERNAL_TOOLS_SAVE, edit).await;
    refused(
        h.f.call(1, EXTERNAL_TOOLS_REMOVE, selection(&saved)).await,
        ErrorCode::StaleSnapshot,
        "changed",
    );
    let accepted = h.start(&saved, h.revision()).await;
    assert_eq!(h.f.finish(&accepted).await.status, OperationStatus::Failed);
    let request = h.request(&edited[0], json!({ "kind": "repository" }));
    refused(
        h.f.call(2, EXTERNAL_TOOLS_RUN, request).await,
        ErrorCode::RepositoryNotOpen,
        NOT_OPEN,
    );
    let left = h.f.ask(EXTERNAL_TOOLS_REMOVE, selection(&edited[0])).await;
    assert_eq!(left, json!([]));
    assert_eq!(h.f.settings_events(), 3);

    assert_eq!(h.f.ask(EXTERNAL_TOOLS_PICK_EXECUTABLE, Value::Null).await, Value::Null);
    h.f.app.shell.reply_open(vec!["/usr/bin/tool".into()]);
    assert_eq!(
        h.f.ask(EXTERNAL_TOOLS_PICK_EXECUTABLE, Value::Null).await,
        "/usr/bin/tool"
    );
    let (_, dialog) = h.f.app.shell.open_dialogs().pop().unwrap();
    assert_eq!(dialog.title.as_deref(), Some("Select external tool executable"));
}

// Also what the tool service leaves to the facade: while a tool is open the repository is free for
// other changes, other operations and another tool.
#[tokio::test]
async fn cancels_running_tools_keeps_the_repository_free_and_reports_how_a_tool_ended() {
    let h = History::new("value.txt").await;
    let saved = h.save(tool("editor", HOLD, &["$LOCAL"])).await;
    let accepted = h.start(&saved, h.revision()).await;
    let path = h.materialized(&accepted).await;
    let second = h.start(&saved, h.revision()).await;
    let other = h.materialized(&second).await;
    assert_ne!(path, other);

    // A change of the repository runs at once.
    let session = h.f.app.backend.cached_session(1, &h.f.id).unwrap();
    let change = h.f.app.backend.with_repository_mutation(
        session.mutation_key(),
        crate::backend::MutationTrust::Required,
        || async { Ok(Path::new(&path).exists()) },
    );
    let changed = tokio::time::timeout(std::time::Duration::from_secs(10), change).await;
    assert!(
        changed.expect("the change does not wait").unwrap(),
        "the tool is still open"
    );
    // So does another operation, and nothing counts the repository as busy.
    let command = json!({
        "name": "Beside", "target": "repository", "fields": [],
        "action": { "kind": "bash", "script": "echo beside" },
    });
    let commands =
        h.f.ask(CUSTOM_COMMANDS_SAVE, json!({ "definition": command, "enabled": true }))
            .await;
    let context = json!({ "repositoryId": h.f.id, "target": "repository", "value": "" });
    let preview =
        h.f.ask(
            CUSTOM_COMMANDS_PREVIEW,
            json!({ "commandId": commands[0]["id"], "context": context, "inputs": [] }),
        )
        .await;
    let beside =
        h.f.start(CUSTOM_COMMANDS_RUN, json!({ "token": preview["token"] }))
            .await;
    assert_eq!(h.f.finish(&beside).await.output, "beside\n");
    assert!(h.f.app.backend.operation_session(1, &h.f.id).is_ok());

    // Both tools are listed as running and one can be cancelled alone.
    for operation in [&accepted, &second] {
        assert_eq!(h.f.find(1, operation).unwrap().status, OperationStatus::Running);
    }
    h.f.ask(REPOSITORY_CANCEL_OPERATION, json!({ "operationId": accepted.id }))
        .await;
    let result = h.f.finish(&accepted).await;
    assert_eq!(result.status, OperationStatus::Cancelled);
    assert!(!Path::new(&path).exists());
    assert_eq!(h.f.find(1, &second).unwrap().status, OperationStatus::Running);
    assert!(Path::new(&other).exists());

    let failed = h.execute(tool("editor", "exit 7", &[]), h.working()).await;
    assert!(failed.message.contains('7'), "{failed:?}");
    let script = "head -c 70000 /dev/zero | tr '\\0' x";
    let large = h.execute(tool("editor", script, &[]), h.working()).await;
    assert_eq!(large.status, OperationStatus::Succeeded);
}

#[tokio::test]
async fn the_files_of_a_tool_that_ended_stay_until_the_window_or_the_application_closes() {
    let h = History::new("value.txt").await;
    let saved = h.save(tool("editor", "printf %s \"$1\"", &["$LOCAL"])).await;
    let mut paths = Vec::new();
    for _ in 0..2 {
        let accepted = h.start(&saved, h.revision()).await;
        let ended = h.f.finish(&accepted).await;
        assert_eq!(ended.status, OperationStatus::Succeeded, "{ended:?}");
        assert_eq!(std::fs::read_to_string(&ended.output).unwrap(), "middle\r\n");
        paths.push(ended.output);
        h.f.app.backend.document_loading(1);
    }
    assert!(paths.iter().all(|path| Path::new(path).exists()));
    h.f.app.backend.dispose_window(1);
    h.f.eventually("the files go with the window", || {
        paths.iter().all(|path| !Path::new(path).exists())
    })
    .await;

    h.f.app.open_trusted(2, &h.f.repository).await;
    let request = h.request(&saved, h.revision());
    let accepted: RepositoryOperation =
        serde_json::from_value(h.f.call(2, EXTERNAL_TOOLS_RUN, request).await.unwrap()).unwrap();
    let ended = h.f.app.finished(2, &accepted.id).await;
    assert!(Path::new(&ended.output).exists());
    h.f.app.backend.drain().await;
    assert!(!Path::new(&ended.output).exists());
}

#[tokio::test]
async fn a_tool_is_not_started_for_a_repository_that_is_not_trusted() {
    let h = History::new("value.txt").await;
    let marker = h.f.repository.sibling("started");
    let saved = h.save(tool("terminal", "echo x > \"$1\"", &[&text(&marker)])).await;
    h.f.app.backend.set_trust(1, &h.f.id, false).await.unwrap();
    let accepted = h.start(&saved, json!({ "kind": "repository" })).await;
    let refusal = h.f.finish(&accepted).await;
    assert_eq!(refusal.status, OperationStatus::Failed);
    assert!(refusal.message.contains("Trust this repository"), "{refusal:?}");
    assert!(!marker.exists());
}
