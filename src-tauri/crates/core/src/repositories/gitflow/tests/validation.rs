//! What a request payload may contain.

use super::*;

fn request(action: Value) -> Value {
    json!({ "id": format!("repo-{}", "a".repeat(64)), "action": action })
}

fn accepts(value: &Value) -> bool {
    serde_json::from_value::<RepositoryGitFlowActionRequest>(value.clone())
        .is_ok_and(|request| request.validate().is_ok())
}

fn with_snapshot(action: Value) -> Value {
    with(action, json!({ "snapshot": "c".repeat(64) }))
}

#[test]
fn accepts_every_action_of_the_contract() {
    for action in [
        json!({ "kind": "continue" }),
        json!({ "kind": "stop" }),
        json!({ "kind": "initialize", "config": configuration(None) }),
        json!({ "kind": "initialize", "config": configuration(Some("")) }),
        start(Feature, "one"),
        start(Release, &"n".repeat(255)),
        with(finish(Hotfix, "one"), json!({ "tagMessage": "m".repeat(65_536) })),
    ] {
        let value = request(with_snapshot(action));
        assert!(accepts(&value), "{value}");
        let parsed: RepositoryGitFlowActionRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(sample("repositoryGitFlowActionRequestSchema", &parsed), value);
    }
}

#[test]
fn refuses_what_the_contract_does_not_carry() {
    let snapshot = "c".repeat(64);
    let config = |change: Value| json!({ "kind": "initialize", "config": with(configuration(None), change) });
    let mut refused = vec![
        json!({ "kind": "continue", "snapshot": snapshot, "command": "merge anything" }),
        json!({ "kind": "stop", "snapshot": "c" }),
        json!({ "kind": "stop" }),
        json!({ "kind": "publish", "snapshot": snapshot }),
    ];
    refused.extend(
        [
            json!({ "kind": "start", "type": "bugfix", "name": "one" }),
            start(Feature, ""),
            start(Feature, "-f"),
            start(Feature, "a\u{7}b"),
            start(Feature, &"n".repeat(256)),
            finish(Release, "--delete"),
            with(finish(Release, "one"), json!({ "tagMessage": "m".repeat(65_537) })),
            with(finish(Release, "one"), json!({ "keepBranch": "yes" })),
            with(finish(Release, "one"), json!({ "force": true })),
            config(json!({ "productionBranch": "-f" })),
            config(json!({ "featurePrefix": "feature" })),
            config(json!({ "featurePrefix": "-f/" })),
            config(json!({ "tagPrefix": "v".repeat(129) })),
            config(json!({ "tagPrefix": null })),
            config(json!({ "extra": true })),
        ]
        .map(with_snapshot),
    );
    for action in refused {
        assert!(!accepts(&request(action.clone())), "{action}");
    }
    let mut foreign = request(with_snapshot(json!({ "kind": "stop" })));
    foreign["id"] = json!("HEAD");
    assert!(!accepts(&foreign));
}

#[test]
fn enumerations_are_spelled_as_in_the_contract() {
    use RepositoryGitFlowActionKind as Kind;
    for (kind, text) in [
        (Kind::Initialize, "initialize"),
        (Kind::Start, "start"),
        (Kind::Finish, "finish"),
        (Kind::Continue, "continue"),
        (Kind::Stop, "stop"),
    ] {
        assert_eq!(sample("repositoryGitFlowActionKindSchema", &kind), text);
    }
    for (reason, text) in [
        (Reason::AlreadyConfigured, "already-configured"),
        (Reason::InvalidConfig, "invalid-config"),
        (Reason::Unconfigured, "unconfigured"),
        (Reason::Dirty, "dirty"),
        (Reason::PendingOperation, "pending-operation"),
        (Reason::Detached, "detached"),
        (Reason::MissingBase, "missing-base"),
        (Reason::BranchExists, "branch-exists"),
        (Reason::BranchNotFound, "branch-not-found"),
        (Reason::NotCurrent, "not-current"),
        (Reason::TagExists, "tag-exists"),
        (Reason::ActiveHotfix, "active-hotfix"),
        (Reason::Conflict, "conflict"),
        (Reason::Identity, "identity"),
        (Reason::InvalidName, "invalid-name"),
        (Reason::Other, "other"),
    ] {
        assert_eq!(sample("repositoryGitFlowFailureReasonSchema", &reason), text);
    }
}
