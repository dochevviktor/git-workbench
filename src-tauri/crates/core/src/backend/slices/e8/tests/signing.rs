//! The signing channels, with the commit, reference and operation channels of other slices.
//! These cases skip themselves when GnuPG is absent.

use super::*;
use crate::repositories::signing::fixture::SigningFixture;

struct Signed {
    app: TestBackend,
    f: SigningFixture,
    id: String,
}

impl Signed {
    async fn new() -> Option<Self> {
        let f = SigningFixture::create().await?;
        let app = TestBackend::builder().runner(f.runner.clone()).build();
        let id = app.open_path(1, &f.cwd).await.id;
        app.trust(1, &id).await;
        Some(Self { app, f, id })
    }

    async fn rev(&self, name: &str) -> String {
        self.f.run(&["rev-parse", name]).await
    }

    async fn commit_request(&self, subject: &str, amend: bool, signing: &str) -> Value {
        let context = call(&self.app, REPOSITORY_GET_COMMIT_CONTEXT, json!({ "id": self.id })).await;
        json!({
            "id": self.id,
            "subject": subject,
            "body": "",
            "amend": amend,
            "snapshot": context.expect("the commit context")["snapshot"],
            "skipHooks": false,
            "signing": signing,
        })
    }

    async fn commit(&self, subject: &str, amend: bool, signing: &str) -> RepositoryOperation {
        let request = self.commit_request(subject, amend, signing).await;
        operation(&self.app, REPOSITORY_COMMIT, request).await
    }

    async fn tag(&self, name: &str, signing: &str) -> RepositoryOperation {
        let context = call(&self.app, REPOSITORY_GET_REFERENCE_CONTEXT, json!({ "id": self.id })).await;
        let action = json!({
            "kind": "create-tag",
            "name": name,
            "startPoint": { "kind": "commit", "commitId": self.rev("HEAD").await },
            "message": "",
            "signing": signing,
        });
        let snapshot = &context.expect("the references")["snapshot"];
        let request = json!({ "id": self.id, "action": action, "snapshot": snapshot });
        operation(&self.app, REPOSITORY_APPLY_REFERENCE_ACTION, request).await
    }

    async fn verify(&self, object_id: &str, kind: &str) -> Answer {
        let request = json!({ "id": self.id, "objectId": object_id, "kind": kind });
        call(&self.app, REPOSITORY_VERIFY_SIGNATURE, request).await
    }

    async fn status(&self, name: &str, kind: &str) -> Value {
        let object_id = self.rev(name).await;
        self.verify(&object_id, kind).await.expect("a verification")["status"].clone()
    }
}

#[tokio::test]
async fn signs_and_amends_commits_verifies_exact_tag_objects_and_detects_tampering() {
    let Some(s) = Signed::new().await else {
        return;
    };
    let valid = json!({ "status": "valid", "fingerprint": s.f.fingerprint });
    assert_eq!(s.status("HEAD", "commit").await, "unsigned");
    std::fs::write(s.f.cwd.join("file.txt"), "signed content\n").expect("a file");
    s.f.run(&["add", "."]).await;
    let committed = s.commit("Signed commit", false, "gpg").await;
    succeeded(&committed);
    assert_eq!(result_of(&committed)["output"], "");
    let signed = s.rev("HEAD").await;
    assert_eq!(s.verify(&signed, "commit").await.expect("a verification"), valid);
    let amended = s.commit("Signed amend", true, "gpg").await;
    succeeded(&amended);
    assert_eq!(result_of(&amended)["amended"], true);
    assert_eq!(s.status("HEAD", "commit").await, "valid");

    let tagged = s.tag("signed-tag", "gpg").await;
    succeeded(&tagged);
    assert_eq!(
        (&result_of(&tagged)["status"], &result_of(&tagged)["output"]),
        (&json!("applied"), &json!(""))
    );
    let tag = s.rev("refs/tags/signed-tag").await;
    assert_eq!(s.verify(&tag, "tag").await.expect("a verification"), valid);
    let head = s.rev("HEAD").await;
    refused(
        s.verify(&head, "tag").await,
        ErrorCode::StaleSnapshot,
        "The selected object has a different type. Refresh and try again.",
    );

    let raw = s.f.try_run(&["cat-file", "commit", &signed], None).await;
    let altered = raw
        .expect("the commit")
        .text()
        .replace("Signed commit", "Altered commit");
    let written =
        s.f.try_run(
            &["hash-object", "-w", "-t", "commit", "--stdin"],
            Some(altered.into_bytes()),
        )
        .await;
    let corrupt = written.expect("an object").text().trim().to_owned();
    assert_eq!(
        s.verify(&corrupt, "commit").await.expect("a verification")["status"],
        "invalid"
    );
}

#[tokio::test]
async fn reports_unavailable_signing_keys_without_changing_head_or_index_or_disclosing_signer_output() {
    let Some(s) = Signed::new().await else {
        return;
    };
    s.f.run(&["config", "user.signingkey", &"0".repeat(40)]).await;
    std::fs::write(s.f.cwd.join("file"), "staged").expect("a file");
    s.f.run(&["add", "."]).await;
    let (head, tree) = (s.rev("HEAD").await, s.f.run(&["write-tree"]).await);
    let failed = s.commit("Failure", false, "gpg").await;
    assert_eq!(failed.status, OperationStatus::Failed);
    let value = result_of(&failed);
    assert_eq!(
        (
            &value["status"],
            &value["reason"],
            &value["output"],
            &value["canSkipHooks"]
        ),
        (&json!("failed"), &json!("signing"), &json!(""), &json!(false))
    );
    assert_eq!((s.rev("HEAD").await, s.f.run(&["write-tree"]).await), (head, tree));

    let blocked = s.tag("unavailable-key", "gpg").await;
    let value = result_of(&blocked);
    assert_eq!(
        (&value["status"], &value["output"], &value["canForce"]),
        (&json!("blocked"), &json!(""), &json!(false))
    );
    assert_eq!(s.f.run(&["tag", "--list"]).await, "");
    s.f.run(&["config", "tag.gpgsign", "true"]).await;
    succeeded(&s.tag("unavailable-key", "unsigned").await);
    assert_eq!(s.status("refs/tags/unavailable-key", "tag").await, "unsigned");
    s.f.run(&["config", "commit.gpgsign", "true"]).await;
    succeeded(&s.commit("Failure", false, "unsigned").await);
    assert_eq!(s.status("HEAD", "commit").await, "unsigned");
}

#[cfg(unix)]
#[tokio::test]
async fn cancels_a_running_signing_process_while_preserving_staged_work() {
    use std::os::unix::fs::PermissionsExt;

    let Some(s) = Signed::new().await else {
        return;
    };
    let program = s.f.root().join("waiting-signer.sh");
    let marker = s.f.root().join("started");
    let script = format!(
        "#!/bin/sh\nprintf 'PRIVATE-PASSPHRASE' >&2\nprintf started > '{}'\nsleep 120\n",
        marker.display()
    );
    std::fs::write(&program, script).expect("a signer");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).expect("an executable signer");
    s.f.run(&["config", "gpg.program", &program.to_string_lossy()]).await;
    std::fs::write(s.f.cwd.join("file"), "staged").expect("a file");
    s.f.run(&["add", "."]).await;
    let head = s.rev("HEAD").await;
    let request = s.commit_request("Cancelled", false, "gpg").await;
    let accepted: RepositoryOperation = s.app.call(1, REPOSITORY_COMMIT, request).await.expect("an operation");
    let started = || std::fs::read_to_string(&marker).ok().filter(|text| text == "started");
    s.app.eventually(started).await.expect("a running signer");
    call(
        &s.app,
        REPOSITORY_CANCEL_OPERATION,
        json!({ "operationId": accepted.id }),
    )
    .await
    .expect("a cancelled operation");
    let ended = s.app.finished(1, &accepted.id).await;
    assert_eq!(ended.status, OperationStatus::Cancelled);
    assert!(!format!("{ended:?}").contains("PRIVATE-PASSPHRASE"));
    assert_eq!(s.rev("HEAD").await, head);
    assert_eq!(s.f.run(&["diff", "--cached", "--name-only"]).await, "file");
}

#[tokio::test]
async fn preserves_config_inheritance_and_linked_worktree_scope_and_rejects_stale_settings() {
    let Some(s) = Signed::new().await else {
        return;
    };
    let settings = |id: String| {
        let app = &s.app;
        async move {
            call(app, REPOSITORY_GET_SIGNING_SETTINGS, json!({ "id": id }))
                .await
                .expect("the signing settings")
        }
    };
    let set = |id: String, key: Value, snapshot: Value| {
        let request = json!({ "id": id, "key": key, "snapshot": snapshot });
        call(&s.app, REPOSITORY_SET_SIGNING_KEY, request)
    };
    let inherited = "A".repeat(40);
    let global = s.f.root().join("global-config");
    let environment_config =
        s.f.environment
            .get("GIT_CONFIG_GLOBAL")
            .expect("an isolated configuration");
    assert_eq!(std::path::Path::new(environment_config), global);
    s.f.run(&["config", "--global", "user.signingkey", &inherited]).await;
    let opened = settings(s.id.clone()).await;
    s.f.run(&["config", "user.signingkey", &"B".repeat(40)]).await;
    refused(
        set(s.id.clone(), Value::Null, opened["snapshot"].clone()).await,
        ErrorCode::StaleSnapshot,
        "Signing settings changed. Reopen settings before saving.",
    );
    let opened = settings(s.id.clone()).await;
    let saved = set(s.id.clone(), Value::Null, opened["snapshot"].clone()).await;
    let saved = saved.expect("saved settings");
    assert_eq!((&saved["key"], &saved["localKey"]), (&json!(inherited), &Value::Null));

    let linked = s.f.root().join("linked");
    s.f.run(&["worktree", "add", "-b", "linked", &linked.to_string_lossy()])
        .await;
    let linked_id = s.app.open_path(1, &linked).await.id;
    s.app.trust(1, &linked_id).await;
    let opened = settings(linked_id.clone()).await;
    set(linked_id, json!(s.f.fingerprint), opened["snapshot"].clone())
        .await
        .expect("saved settings");
    assert_eq!(
        s.f.run(&["config", "--local", "user.signingkey"]).await,
        s.f.fingerprint
    );
    assert_eq!(s.f.run(&["config", "--global", "user.signingkey"]).await, inherited);
}
