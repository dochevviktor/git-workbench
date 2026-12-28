//! What a read-only inspector window may ask for.
//!
//! Inspector windows load the same renderer bundle as a main window, so they know the same channel
//! names. The backend additionally restricts each one to committed-content reads and its own window
//! controls: no working-tree access, no mutation, no further capabilities.

use serde_json::Value;

use super::channels;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InspectorKind {
    CommitDetails,
    FileHistory,
    Blame,
}

const READ_CHANNELS: [&str; 16] = [
    channels::APP_GET_INFO,
    channels::WINDOW_GET_STATE,
    channels::EDIT_COMMAND,
    channels::CLIPBOARD_WRITE_TEXT,
    channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
    channels::REPOSITORY_GET_HISTORY,
    channels::REPOSITORY_GET_COMMIT_CHANGES,
    channels::REPOSITORY_VERIFY_SIGNATURE,
    channels::REPOSITORY_GET_REVISION_TREE,
    channels::REPOSITORY_GET_REVISION_BLOB,
    channels::REPOSITORY_GET_LFS_FILE,
    channels::REPOSITORY_CANCEL_DIFF,
    channels::REPOSITORY_CANCEL_INVESTIGATION,
    channels::REPOSITORY_SAVE_REVISION_FILE,
    channels::REPOSITORY_CANCEL_OPERATION,
    channels::REPOSITORY_LIST_OPERATIONS,
];

const WINDOW_ACTIONS: [&str; 7] = [
    "close",
    "minimize",
    "toggle-maximize",
    "toggle-full-screen",
    "zoom-in",
    "zoom-out",
    "reset-zoom",
];

/// Whether an inspector of `kind` may invoke `channel` with `payload`.
pub fn can_invoke_inspector(kind: InspectorKind, channel: &str, payload: &Value) -> bool {
    use InspectorKind::{Blame, CommitDetails, FileHistory};
    if READ_CHANNELS.contains(&channel) {
        return match channel {
            channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT | channels::REPOSITORY_GET_LFS_FILE => {
                kind == CommitDetails
            }
            _ => true,
        };
    }
    if channel == channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT {
        return kind == FileHistory;
    }
    if channel == channels::REPOSITORY_GET_BLAME_CONTEXT {
        return kind == Blame;
    }
    let Some(fields) = payload.as_object() else {
        return false;
    };
    match channel {
        channels::SETTINGS_GET_GIT | channels::SETTINGS_OPEN_ISSUE => fields.get("id").is_some_and(Value::is_string),
        channels::REPOSITORY_OPEN_COMMIT_DETAILS => matches!(kind, FileHistory | Blame),
        channels::REPOSITORY_OPEN_BLAME => kind == FileHistory,
        channels::REPOSITORY_OPEN_FILE_HISTORY => kind == Blame,
        channels::REPOSITORY_GET_FILE_HISTORY => matches!(kind, FileHistory | Blame),
        channels::REPOSITORY_GET_BLAME => kind == Blame,
        channels::REPOSITORY_SAVE_LFS_PAYLOAD => kind == CommitDetails,
        channels::WINDOW_COMMAND => fields
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| WINDOW_ACTIONS.contains(&action)),
        channels::REPOSITORY_GET_DIFF => fields
            .get("target")
            .and_then(Value::as_object)
            .and_then(|target| target.get("kind"))
            .and_then(Value::as_str)
            .is_some_and(|target| target == "commit"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const KINDS: [InspectorKind; 3] = [
        InspectorKind::CommitDetails,
        InspectorKind::FileHistory,
        InspectorKind::Blame,
    ];

    #[test]
    fn every_inspector_may_read_committed_content_and_control_its_window() {
        for kind in KINDS {
            assert!(can_invoke_inspector(kind, channels::REPOSITORY_GET_HISTORY, &json!({})));
            assert!(can_invoke_inspector(kind, channels::APP_GET_INFO, &Value::Null));
            assert!(can_invoke_inspector(
                kind,
                channels::WINDOW_COMMAND,
                &json!({ "action": "close" })
            ));
            assert!(!can_invoke_inspector(
                kind,
                channels::WINDOW_COMMAND,
                &json!({ "action": "quit" })
            ));
            assert!(!can_invoke_inspector(
                kind,
                channels::WINDOW_COMMAND,
                &json!({ "action": "reload" })
            ));
            assert!(!can_invoke_inspector(kind, channels::WINDOW_COMMAND, &Value::Null));
            assert!(can_invoke_inspector(
                kind,
                channels::REPOSITORY_GET_DIFF,
                &json!({ "target": { "kind": "commit" } })
            ));
        }
    }

    #[test]
    fn no_inspector_reaches_the_working_tree_or_a_mutation() {
        for kind in KINDS {
            for target in ["working", "amend", "stash"] {
                assert!(!can_invoke_inspector(
                    kind,
                    channels::REPOSITORY_GET_DIFF,
                    &json!({ "target": { "kind": target } })
                ));
            }
            for channel in [
                "repository:commit",
                "repository:get-working-changes",
                "repository:apply-working-change",
                "repository:apply-reference-action",
                "repository:start-network-operation",
                "repository:set-trust",
                "repository:open",
                "settings:save-git",
                "hosting:list-accounts",
                "ai:send",
                "custom-commands:run",
                "external-tools:run",
                "workspace:open",
                "repository:not-a-channel",
            ] {
                assert!(
                    !can_invoke_inspector(kind, channel, &json!({ "id": "x" })),
                    "{channel} must be denied"
                );
            }
        }
    }

    #[test]
    fn each_kind_has_its_own_context_and_handoffs() {
        use InspectorKind::{Blame, CommitDetails, FileHistory};
        let payload = json!({ "id": "x" });
        assert!(can_invoke_inspector(
            CommitDetails,
            channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
            &Value::Null
        ));
        assert!(!can_invoke_inspector(
            Blame,
            channels::REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
            &Value::Null
        ));
        assert!(can_invoke_inspector(
            FileHistory,
            channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT,
            &Value::Null
        ));
        assert!(!can_invoke_inspector(
            CommitDetails,
            channels::REPOSITORY_GET_FILE_HISTORY_CONTEXT,
            &Value::Null
        ));
        assert!(can_invoke_inspector(
            Blame,
            channels::REPOSITORY_GET_BLAME_CONTEXT,
            &Value::Null
        ));
        assert!(can_invoke_inspector(
            CommitDetails,
            channels::REPOSITORY_GET_LFS_FILE,
            &payload
        ));
        assert!(!can_invoke_inspector(
            FileHistory,
            channels::REPOSITORY_GET_LFS_FILE,
            &payload
        ));
        assert!(can_invoke_inspector(
            FileHistory,
            channels::REPOSITORY_OPEN_COMMIT_DETAILS,
            &payload
        ));
        assert!(!can_invoke_inspector(
            CommitDetails,
            channels::REPOSITORY_OPEN_COMMIT_DETAILS,
            &payload
        ));
        assert!(can_invoke_inspector(
            FileHistory,
            channels::REPOSITORY_OPEN_BLAME,
            &payload
        ));
        assert!(!can_invoke_inspector(Blame, channels::REPOSITORY_OPEN_BLAME, &payload));
        assert!(can_invoke_inspector(
            Blame,
            channels::REPOSITORY_OPEN_FILE_HISTORY,
            &payload
        ));
        assert!(can_invoke_inspector(Blame, channels::REPOSITORY_GET_BLAME, &payload));
        assert!(!can_invoke_inspector(
            FileHistory,
            channels::REPOSITORY_GET_BLAME,
            &payload
        ));
        assert!(can_invoke_inspector(
            CommitDetails,
            channels::REPOSITORY_SAVE_LFS_PAYLOAD,
            &payload
        ));
        assert!(can_invoke_inspector(Blame, channels::SETTINGS_GET_GIT, &payload));
        assert!(!can_invoke_inspector(
            Blame,
            channels::SETTINGS_GET_GIT,
            &json!({ "id": null })
        ));
    }
}
