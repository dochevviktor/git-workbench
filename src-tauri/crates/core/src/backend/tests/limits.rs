//! The contract's length limits, reached through the channels.

use serde_json::{json, Value};

use crate::backend::testing::TestBackend;
use crate::ipc::{channels, Envelope};

/// Outside the basic plane: one character for the contract, two units in UTF-16.
const WIDE: &str = "😀";

fn session() -> String {
    format!("repo-{}", "a".repeat(64))
}

fn git_flow(feature: &str, tag: &str) -> Value {
    json!({ "id": session(), "action": {
        "kind": "initialize",
        "config": {
            "productionBranch": "main",
            "developBranch": "develop",
            "featurePrefix": feature,
            "releasePrefix": "release/",
            "hotfixPrefix": "hotfix/",
            "tagPrefix": tag,
        },
        "snapshot": "b".repeat(64),
    }})
}

/// A request with a text as long as the contract allows arrives, whatever characters it has, and
/// one with a character more does not. The renderer's schema counts code points; a check here in
/// other units would refuse what the window had just accepted.
#[tokio::test]
async fn a_text_at_the_limit_of_the_contract_is_accepted_in_any_script() {
    type Case = (&'static str, &'static str, usize, fn(String) -> Value);
    // The channel, the field, the characters that are left beside fixed ones, and the request.
    let cases: [Case; 13] = [
        (
            channels::WORKSPACE_EDIT,
            "name",
            60,
            |text| json!({ "kind": "create", "revision": 0, "name": text }),
        ),
        (
            channels::REPOSITORY_MANAGER_EDIT,
            "folder name",
            100,
            |text| json!({ "kind": "add-group", "name": text, "parentId": null }),
        ),
        (
            channels::AI_CONFIGURE,
            "commit prompt",
            3000,
            |text| json!({ "provider": "ollama", "model": "test", "commitPrompt": text }),
        ),
        (
            channels::AI_CONFIGURE,
            "review prompt",
            3000,
            |text| json!({ "provider": "ollama", "model": "test", "reviewPrompt": text }),
        ),
        (channels::AI_PREVIEW, "revision", 1024 - 11, |text| {
            let base = format!("refs/heads/{text}");
            json!({ "id": session(), "target": { "kind": "range", "base": base, "head": "c".repeat(40), "mergeBase": true } })
        }),
        (channels::HOSTING_LIST_ACTIVITY, "text", 200, |text| {
            json!({
                "kind": "issues", "accountId": "account", "repositoryId": "repository", "page": 1,
                "state": "open", "author": "", "assignee": "", "text": text,
            })
        }),
        (
            channels::REPOSITORY_START_GIT_FLOW_OPERATION,
            "feature prefix",
            128 - 1,
            |text| git_flow(&format!("{text}/"), "v"),
        ),
        (
            channels::REPOSITORY_START_GIT_FLOW_OPERATION,
            "tag prefix",
            128,
            |text| git_flow("feature/", &text),
        ),
        (
            channels::REPOSITORY_APPLY_REMOTE_ACTION,
            "address",
            32_768,
            |text| json!({ "id": session(), "action": { "kind": "add", "name": "origin", "url": text } }),
        ),
        (channels::REPOSITORY_GET_DIFF, "path", 32_768, |text| {
            let target = json!({ "kind": "working", "area": "unstaged", "path": text, "previousPath": null });
            json!({ "id": session(), "target": target, "whitespace": "normal", "options": {} })
        }),
        (
            channels::REPOSITORY_START_WORKTREE_OPERATION,
            "source",
            32_768 - 11,
            |text| {
                let source = format!("refs/heads/{text}");
                json!({
                    "id": session(),
                    "action": { "kind": "create", "path": "/tmp/worktree", "sourceFullName": source },
                    "snapshot": "b".repeat(64),
                })
            },
        ),
        (
            channels::REPOSITORY_START_NETWORK_OPERATION,
            "branch",
            32_768 - 11,
            |text| {
                let branch = format!("refs/heads/{text}");
                let request = json!({ "kind": "fast-forward", "fullName": branch, "snapshot": "b".repeat(64) });
                json!({ "id": session(), "request": request })
            },
        ),
        (channels::REPOSITORY_COMMIT, "subject", 16_384, |text| {
            json!({
                "id": session(), "subject": text, "body": "", "amend": false,
                "snapshot": "b".repeat(64), "skipHooks": false,
            })
        }),
    ];
    let app = TestBackend::new();
    for (channel, field, limit, request) in cases {
        for character in ["x", WIDE] {
            let arrives = |length: usize| {
                let payload = request(character.repeat(length));
                async {
                    // What the handler makes of a repository that is not open is not the matter here.
                    match app.dispatch(1, channel, payload).await {
                        Envelope::Success { .. } => true,
                        Envelope::Failure { error, .. } => error.message != "The request was not valid.",
                    }
                }
            };
            assert!(arrives(limit).await, "{channel}: {limit} {character} in {field}");
            assert!(
                !arrives(limit + 1).await,
                "{channel}: more than {limit} {character} in {field}"
            );
        }
    }
}
