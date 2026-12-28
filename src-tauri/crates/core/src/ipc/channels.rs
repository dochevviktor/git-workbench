//! The stable channel names of the IPC contract.
//!
//! Generated once from `src/common/ipc/contracts.ts` and kept in step with it by the contract test
//! `tests/unit/ipc-channels.test.ts`: a name that exists on only one side fails that test.

// Requests.
pub const SETTINGS_GET_PRODUCTIVITY: &str = "settings:get-productivity";
pub const SETTINGS_SET_PRODUCTIVITY: &str = "settings:set-productivity";
pub const WORKSPACE_LIST: &str = "workspace:list";
pub const WORKSPACE_EDIT: &str = "workspace:edit";
pub const WORKSPACE_OPEN: &str = "workspace:open";
pub const AI_GET_SETTINGS: &str = "ai:get-settings";
pub const AI_LIST_MODELS: &str = "ai:list-models";
pub const AI_CONFIGURE: &str = "ai:configure";
pub const AI_DISABLE: &str = "ai:disable";
pub const AI_PREVIEW: &str = "ai:preview";
pub const AI_SEND: &str = "ai:send";
pub const AI_CANCEL: &str = "ai:cancel";
pub const REPOSITORY_GET_STATISTICS: &str = "repository:get-statistics";
pub const REPOSITORY_CANCEL_STATISTICS: &str = "repository:cancel-statistics";
pub const SETTINGS_GET_GIT_INSTANCE: &str = "settings:get-git-instance";
pub const SETTINGS_SAVE_GIT_INSTANCE: &str = "settings:save-git-instance";
pub const SETTINGS_PICK_GIT_INSTANCE: &str = "settings:pick-git-instance";
pub const SETTINGS_GET_GIT: &str = "settings:get-git";
pub const SETTINGS_SAVE_GIT: &str = "settings:save-git";
pub const SETTINGS_OPEN_ISSUE: &str = "settings:open-issue";
pub const CUSTOM_COMMANDS_LIST: &str = "custom-commands:list";
pub const EXTERNAL_TOOLS_LIST: &str = "external-tools:list";
pub const EXTERNAL_TOOLS_SAVE: &str = "external-tools:save";
pub const EXTERNAL_TOOLS_REMOVE: &str = "external-tools:remove";
pub const EXTERNAL_TOOLS_PICK_EXECUTABLE: &str = "external-tools:pick-executable";
pub const EXTERNAL_TOOLS_RUN: &str = "external-tools:run";
pub const CUSTOM_COMMANDS_SAVE: &str = "custom-commands:save";
pub const CUSTOM_COMMANDS_REMOVE: &str = "custom-commands:remove";
pub const CUSTOM_COMMANDS_IMPORT: &str = "custom-commands:import";
pub const CUSTOM_COMMANDS_EXPORT: &str = "custom-commands:export";
pub const CUSTOM_COMMANDS_PICK_INPUT_FILE: &str = "custom-commands:pick-input-file";
pub const CUSTOM_COMMANDS_PREVIEW: &str = "custom-commands:preview";
pub const CUSTOM_COMMANDS_RUN: &str = "custom-commands:run";
pub const HOSTING_LIST_ACCOUNTS: &str = "hosting:list-accounts";
pub const HOSTING_GET_NOTIFICATIONS: &str = "hosting:get-notifications";
pub const HOSTING_SET_NOTIFICATIONS: &str = "hosting:set-notifications";
pub const HOSTING_REFRESH_NOTIFICATIONS: &str = "hosting:refresh-notifications";
pub const HOSTING_OPEN_NOTIFICATION: &str = "hosting:open-notification";
pub const HOSTING_MANAGE_CREDENTIAL: &str = "hosting:manage-credential";
pub const HOSTING_LIST_ACTIVITY: &str = "hosting:list-activity";
pub const HOSTING_OPEN_ACTIVITY: &str = "hosting:open-activity";
pub const HOSTING_CONNECT_ACCOUNT: &str = "hosting:connect-account";
pub const HOSTING_DISCONNECT_ACCOUNT: &str = "hosting:disconnect-account";
pub const HOSTING_BEGIN_OAUTH: &str = "hosting:begin-oauth";
pub const HOSTING_POLL_OAUTH: &str = "hosting:poll-oauth";
pub const HOSTING_USE_FOR_GIT: &str = "hosting:use-for-git";
pub const HOSTING_OPEN_TOKEN_SETTINGS: &str = "hosting:open-token-settings";
pub const HOSTING_LIST_REPOSITORIES: &str = "hosting:list-repositories";
pub const HOSTING_GET_CLONE_TARGET: &str = "hosting:get-clone-target";
pub const HOSTING_OPEN_REPOSITORY: &str = "hosting:open-repository";
pub const HOSTING_CANCEL_REQUESTS: &str = "hosting:cancel-requests";
pub const APP_GET_INFO: &str = "app:get-info";
pub const WINDOW_GET_STATE: &str = "window:get-state";
pub const WINDOW_COMMAND: &str = "window:command";
pub const EDIT_COMMAND: &str = "edit:command";
pub const CLIPBOARD_WRITE_TEXT: &str = "clipboard:write-text";
pub const GIT_GET_INFO: &str = "git:get-info";
pub const REPOSITORY_SET_TRUST: &str = "repository:set-trust";
pub const REPOSITORY_OPEN_COMMIT_DETAILS: &str = "repository:open-commit-details";
pub const REPOSITORY_GET_COMMIT_DETAILS_CONTEXT: &str = "repository:get-commit-details-context";
pub const REPOSITORY_PICK_DIRECTORY: &str = "repository:pick-directory";
pub const REPOSITORY_LIST_RECENT: &str = "repository:list-recent";
pub const REPOSITORY_LIST_OPEN: &str = "repository:list-open";
pub const REPOSITORY_OPEN: &str = "repository:open";
pub const REPOSITORY_INITIALIZE: &str = "repository:initialize";
pub const REPOSITORY_CLONE: &str = "repository:clone";
pub const REPOSITORY_TEST_CONNECTION: &str = "repository:test-connection";
pub const REPOSITORY_GET_AUTOMATIC_FETCH: &str = "repository:get-automatic-fetch";
pub const REPOSITORY_SET_AUTOMATIC_FETCH: &str = "repository:set-automatic-fetch";
pub const REPOSITORY_CLOSE: &str = "repository:close";
pub const REPOSITORY_GET_TAB_PREFERENCES: &str = "repository:get-tab-preferences";
pub const REPOSITORY_SET_TAB_ORIENTATION: &str = "repository:set-tab-orientation";
pub const REPOSITORY_SELECT_TAB: &str = "repository:select-tab";
pub const REPOSITORY_SET_LIST_VISIBLE: &str = "repository:set-list-visible";
pub const REPOSITORY_REORDER_TABS: &str = "repository:reorder-tabs";
pub const REPOSITORY_REMOVE_RECENT: &str = "repository:remove-recent";
pub const REPOSITORY_MANAGER_LIST: &str = "repository-manager:list";
pub const REPOSITORY_MANAGER_START_SCAN: &str = "repository-manager:start-scan";
pub const REPOSITORY_MANAGER_GET_SCAN: &str = "repository-manager:get-scan";
pub const REPOSITORY_MANAGER_CANCEL_SCAN: &str = "repository-manager:cancel-scan";
pub const REPOSITORY_MANAGER_EDIT: &str = "repository-manager:edit";
pub const REPOSITORY_MANAGER_OVERVIEW: &str = "repository-manager:overview";
pub const REPOSITORY_GET_WORKSPACE_RECOVERY: &str = "repository:get-workspace-recovery";
pub const REPOSITORY_RECOVER_TAB: &str = "repository:recover-tab";
pub const REPOSITORY_REVEAL_WORKSPACE_STORAGE: &str = "repository:reveal-workspace-storage";
pub const REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY: &str = "repository-manager:add-source-directory";
pub const REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY: &str = "repository-manager:remove-source-directory";
pub const REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY: &str = "repository-manager:rescan-source-directory";
pub const REPOSITORY_GET_HISTORY: &str = "repository:get-history";
pub const REPOSITORY_GET_COMMIT_CHANGES: &str = "repository:get-commit-changes";
pub const REPOSITORY_GET_DIFF: &str = "repository:get-diff";
pub const REPOSITORY_PREVIEW_DISCARD: &str = "repository:preview-discard";
pub const REPOSITORY_CANCEL_DIFF: &str = "repository:cancel-diff";
pub const REPOSITORY_GET_WORKING_CHANGES: &str = "repository:get-working-changes";
pub const REPOSITORY_GET_CONFLICTS: &str = "repository:get-conflicts";
pub const REPOSITORY_RESOLVE_CONFLICT: &str = "repository:resolve-conflict";
pub const REPOSITORY_START_CONFLICT_RESOLUTION: &str = "repository:start-conflict-resolution";
pub const REPOSITORY_APPLY_WORKING_CHANGE: &str = "repository:apply-working-change";
pub const REPOSITORY_GET_COMMIT_CONTEXT: &str = "repository:get-commit-context";
pub const REPOSITORY_COMMIT: &str = "repository:commit";
pub const REPOSITORY_GET_AMEND_CHANGES: &str = "repository:get-amend-changes";
pub const REPOSITORY_GET_REFERENCE_CONTEXT: &str = "repository:get-reference-context";
pub const REPOSITORY_APPLY_REFERENCE_ACTION: &str = "repository:apply-reference-action";
pub const REPOSITORY_GET_WORKTREES: &str = "repository:get-worktrees";
pub const REPOSITORY_START_WORKTREE_OPERATION: &str = "repository:start-worktree-operation";
pub const REPOSITORY_GET_SUBMODULES: &str = "repository:get-submodules";
pub const REPOSITORY_GET_SUBMODULE_COMPARISON: &str = "repository:get-submodule-comparison";
pub const REPOSITORY_START_SUBMODULE_OPERATION: &str = "repository:start-submodule-operation";
pub const REPOSITORY_GET_BISECT: &str = "repository:get-bisect";
pub const REPOSITORY_GET_SIGNING_SETTINGS: &str = "repository:get-signing-settings";
pub const REPOSITORY_SET_SIGNING_KEY: &str = "repository:set-signing-key";
pub const REPOSITORY_VERIFY_SIGNATURE: &str = "repository:verify-signature";
pub const REPOSITORY_START_BISECT_OPERATION: &str = "repository:start-bisect-operation";
pub const REPOSITORY_GET_LEAN: &str = "repository:get-lean";
pub const REPOSITORY_START_LEAN: &str = "repository:start-lean";
pub const REPOSITORY_GET_GIT_FLOW: &str = "repository:get-git-flow";
pub const REPOSITORY_START_GIT_FLOW_OPERATION: &str = "repository:start-git-flow-operation";
pub const REPOSITORY_OPEN_SUBMODULE: &str = "repository:open-submodule";
pub const REPOSITORY_START_MERGE_REBASE: &str = "repository:start-merge-rebase";
pub const REPOSITORY_GET_MERGE_REBASE_PREVIEW: &str = "repository:get-merge-rebase-preview";
pub const REPOSITORY_GET_HISTORY_OPERATION_PREVIEW: &str = "repository:get-history-operation-preview";
pub const REPOSITORY_START_HISTORY_OPERATION: &str = "repository:start-history-operation";
pub const REPOSITORY_GET_INTERACTIVE_REBASE_PLAN: &str = "repository:get-interactive-rebase-plan";
pub const REPOSITORY_START_INTERACTIVE_REBASE: &str = "repository:start-interactive-rebase";
pub const REPOSITORY_LIST_REMOTES: &str = "repository:list-remotes";
pub const REPOSITORY_APPLY_REMOTE_ACTION: &str = "repository:apply-remote-action";
pub const REPOSITORY_START_NETWORK_OPERATION: &str = "repository:start-network-operation";
pub const REPOSITORY_PREVIEW_PUSH: &str = "repository:preview-push";
pub const REPOSITORY_LIST_OPERATIONS: &str = "repository:list-operations";
pub const REPOSITORY_CANCEL_OPERATION: &str = "repository:cancel-operation";
pub const REPOSITORY_PREVIEW_LOCAL_CHANGES: &str = "repository:preview-local-changes";
pub const REPOSITORY_GET_RECOVERY: &str = "repository:get-recovery";
pub const REPOSITORY_LIST_STASHES: &str = "repository:list-stashes";
pub const REPOSITORY_GET_STASH_DETAILS: &str = "repository:get-stash-details";
pub const REPOSITORY_START_STASH_OPERATION: &str = "repository:start-stash-operation";
pub const REPOSITORY_SAVE_PATCH: &str = "repository:save-patch";
pub const REPOSITORY_COPY_PATCH: &str = "repository:copy-patch";
pub const REPOSITORY_PREVIEW_PATCH: &str = "repository:preview-patch";
pub const REPOSITORY_APPLY_PATCH: &str = "repository:apply-patch";
pub const REPOSITORY_RELEASE_PATCH: &str = "repository:release-patch";
pub const REPOSITORY_RECOVER: &str = "repository:recover";
pub const REPOSITORY_OPEN_PULL_REQUEST: &str = "repository:open-pull-request";
pub const REPOSITORY_GET_REVISION_TREE: &str = "repository:get-revision-tree";
pub const REPOSITORY_GET_REVISION_BLOB: &str = "repository:get-revision-blob";
pub const REPOSITORY_GET_LFS_FILE: &str = "repository:get-lfs-file";
pub const REPOSITORY_GET_LFS_CONTEXT: &str = "repository:get-lfs-context";
pub const REPOSITORY_START_LFS_OPERATION: &str = "repository:start-lfs-operation";
pub const REPOSITORY_START_LFS_INITIALIZATION: &str = "repository:start-lfs-initialization";
pub const REPOSITORY_SAVE_LFS_PAYLOAD: &str = "repository:save-lfs-payload";
pub const REPOSITORY_OPEN_FILE_HISTORY: &str = "repository:open-file-history";
pub const REPOSITORY_GET_FILE_HISTORY_CONTEXT: &str = "repository:get-file-history-context";
pub const REPOSITORY_GET_FILE_HISTORY: &str = "repository:get-file-history";
pub const REPOSITORY_CANCEL_INVESTIGATION: &str = "repository:cancel-investigation";
pub const REPOSITORY_SAVE_REVISION_FILE: &str = "repository:save-revision-file";
pub const REPOSITORY_OPEN_BLAME: &str = "repository:open-blame";
pub const REPOSITORY_GET_BLAME_CONTEXT: &str = "repository:get-blame-context";
pub const REPOSITORY_GET_BLAME: &str = "repository:get-blame";
pub const REPOSITORY_OPEN_IN_FILE_MANAGER: &str = "repository:open-in-file-manager";

// Events.
pub const EVENT_HOSTING_NOTIFICATIONS_CHANGED: &str = "hosting:notifications-changed";
pub const EVENT_SETTINGS_CHANGED: &str = "settings:changed";
pub const EVENT_WORKSPACE_CHANGED: &str = "workspace:changed";
pub const EVENT_WINDOW_STATE_CHANGED: &str = "window:state-changed";
pub const EVENT_REPOSITORY_ACTIVATED: &str = "repository:activated";
pub const EVENT_REPOSITORY_INVALIDATED: &str = "repository:invalidated";
pub const EVENT_REPOSITORY_OPERATION_CHANGED: &str = "repository:operation-changed";

/// Every request channel, in contract order.
pub const REQUESTS: [&str; 158] = [
    SETTINGS_GET_PRODUCTIVITY,
    SETTINGS_SET_PRODUCTIVITY,
    WORKSPACE_LIST,
    WORKSPACE_EDIT,
    WORKSPACE_OPEN,
    AI_GET_SETTINGS,
    AI_LIST_MODELS,
    AI_CONFIGURE,
    AI_DISABLE,
    AI_PREVIEW,
    AI_SEND,
    AI_CANCEL,
    REPOSITORY_GET_STATISTICS,
    REPOSITORY_CANCEL_STATISTICS,
    SETTINGS_GET_GIT_INSTANCE,
    SETTINGS_SAVE_GIT_INSTANCE,
    SETTINGS_PICK_GIT_INSTANCE,
    SETTINGS_GET_GIT,
    SETTINGS_SAVE_GIT,
    SETTINGS_OPEN_ISSUE,
    CUSTOM_COMMANDS_LIST,
    EXTERNAL_TOOLS_LIST,
    EXTERNAL_TOOLS_SAVE,
    EXTERNAL_TOOLS_REMOVE,
    EXTERNAL_TOOLS_PICK_EXECUTABLE,
    EXTERNAL_TOOLS_RUN,
    CUSTOM_COMMANDS_SAVE,
    CUSTOM_COMMANDS_REMOVE,
    CUSTOM_COMMANDS_IMPORT,
    CUSTOM_COMMANDS_EXPORT,
    CUSTOM_COMMANDS_PICK_INPUT_FILE,
    CUSTOM_COMMANDS_PREVIEW,
    CUSTOM_COMMANDS_RUN,
    HOSTING_LIST_ACCOUNTS,
    HOSTING_GET_NOTIFICATIONS,
    HOSTING_SET_NOTIFICATIONS,
    HOSTING_REFRESH_NOTIFICATIONS,
    HOSTING_OPEN_NOTIFICATION,
    HOSTING_MANAGE_CREDENTIAL,
    HOSTING_LIST_ACTIVITY,
    HOSTING_OPEN_ACTIVITY,
    HOSTING_CONNECT_ACCOUNT,
    HOSTING_DISCONNECT_ACCOUNT,
    HOSTING_BEGIN_OAUTH,
    HOSTING_POLL_OAUTH,
    HOSTING_USE_FOR_GIT,
    HOSTING_OPEN_TOKEN_SETTINGS,
    HOSTING_LIST_REPOSITORIES,
    HOSTING_GET_CLONE_TARGET,
    HOSTING_OPEN_REPOSITORY,
    HOSTING_CANCEL_REQUESTS,
    APP_GET_INFO,
    WINDOW_GET_STATE,
    WINDOW_COMMAND,
    EDIT_COMMAND,
    CLIPBOARD_WRITE_TEXT,
    GIT_GET_INFO,
    REPOSITORY_SET_TRUST,
    REPOSITORY_OPEN_COMMIT_DETAILS,
    REPOSITORY_GET_COMMIT_DETAILS_CONTEXT,
    REPOSITORY_PICK_DIRECTORY,
    REPOSITORY_LIST_RECENT,
    REPOSITORY_LIST_OPEN,
    REPOSITORY_OPEN,
    REPOSITORY_INITIALIZE,
    REPOSITORY_CLONE,
    REPOSITORY_TEST_CONNECTION,
    REPOSITORY_GET_AUTOMATIC_FETCH,
    REPOSITORY_SET_AUTOMATIC_FETCH,
    REPOSITORY_CLOSE,
    REPOSITORY_GET_TAB_PREFERENCES,
    REPOSITORY_SET_TAB_ORIENTATION,
    REPOSITORY_SELECT_TAB,
    REPOSITORY_SET_LIST_VISIBLE,
    REPOSITORY_REORDER_TABS,
    REPOSITORY_REMOVE_RECENT,
    REPOSITORY_MANAGER_LIST,
    REPOSITORY_MANAGER_START_SCAN,
    REPOSITORY_MANAGER_GET_SCAN,
    REPOSITORY_MANAGER_CANCEL_SCAN,
    REPOSITORY_MANAGER_EDIT,
    REPOSITORY_MANAGER_OVERVIEW,
    REPOSITORY_GET_WORKSPACE_RECOVERY,
    REPOSITORY_RECOVER_TAB,
    REPOSITORY_REVEAL_WORKSPACE_STORAGE,
    REPOSITORY_MANAGER_ADD_SOURCE_DIRECTORY,
    REPOSITORY_MANAGER_REMOVE_SOURCE_DIRECTORY,
    REPOSITORY_MANAGER_RESCAN_SOURCE_DIRECTORY,
    REPOSITORY_GET_HISTORY,
    REPOSITORY_GET_COMMIT_CHANGES,
    REPOSITORY_GET_DIFF,
    REPOSITORY_PREVIEW_DISCARD,
    REPOSITORY_CANCEL_DIFF,
    REPOSITORY_GET_WORKING_CHANGES,
    REPOSITORY_GET_CONFLICTS,
    REPOSITORY_RESOLVE_CONFLICT,
    REPOSITORY_START_CONFLICT_RESOLUTION,
    REPOSITORY_APPLY_WORKING_CHANGE,
    REPOSITORY_GET_COMMIT_CONTEXT,
    REPOSITORY_COMMIT,
    REPOSITORY_GET_AMEND_CHANGES,
    REPOSITORY_GET_REFERENCE_CONTEXT,
    REPOSITORY_APPLY_REFERENCE_ACTION,
    REPOSITORY_GET_WORKTREES,
    REPOSITORY_START_WORKTREE_OPERATION,
    REPOSITORY_GET_SUBMODULES,
    REPOSITORY_GET_SUBMODULE_COMPARISON,
    REPOSITORY_START_SUBMODULE_OPERATION,
    REPOSITORY_GET_BISECT,
    REPOSITORY_GET_SIGNING_SETTINGS,
    REPOSITORY_SET_SIGNING_KEY,
    REPOSITORY_VERIFY_SIGNATURE,
    REPOSITORY_START_BISECT_OPERATION,
    REPOSITORY_GET_LEAN,
    REPOSITORY_START_LEAN,
    REPOSITORY_GET_GIT_FLOW,
    REPOSITORY_START_GIT_FLOW_OPERATION,
    REPOSITORY_OPEN_SUBMODULE,
    REPOSITORY_START_MERGE_REBASE,
    REPOSITORY_GET_MERGE_REBASE_PREVIEW,
    REPOSITORY_GET_HISTORY_OPERATION_PREVIEW,
    REPOSITORY_START_HISTORY_OPERATION,
    REPOSITORY_GET_INTERACTIVE_REBASE_PLAN,
    REPOSITORY_START_INTERACTIVE_REBASE,
    REPOSITORY_LIST_REMOTES,
    REPOSITORY_APPLY_REMOTE_ACTION,
    REPOSITORY_START_NETWORK_OPERATION,
    REPOSITORY_PREVIEW_PUSH,
    REPOSITORY_LIST_OPERATIONS,
    REPOSITORY_CANCEL_OPERATION,
    REPOSITORY_PREVIEW_LOCAL_CHANGES,
    REPOSITORY_GET_RECOVERY,
    REPOSITORY_LIST_STASHES,
    REPOSITORY_GET_STASH_DETAILS,
    REPOSITORY_START_STASH_OPERATION,
    REPOSITORY_SAVE_PATCH,
    REPOSITORY_COPY_PATCH,
    REPOSITORY_PREVIEW_PATCH,
    REPOSITORY_APPLY_PATCH,
    REPOSITORY_RELEASE_PATCH,
    REPOSITORY_RECOVER,
    REPOSITORY_OPEN_PULL_REQUEST,
    REPOSITORY_GET_REVISION_TREE,
    REPOSITORY_GET_REVISION_BLOB,
    REPOSITORY_GET_LFS_FILE,
    REPOSITORY_GET_LFS_CONTEXT,
    REPOSITORY_START_LFS_OPERATION,
    REPOSITORY_START_LFS_INITIALIZATION,
    REPOSITORY_SAVE_LFS_PAYLOAD,
    REPOSITORY_OPEN_FILE_HISTORY,
    REPOSITORY_GET_FILE_HISTORY_CONTEXT,
    REPOSITORY_GET_FILE_HISTORY,
    REPOSITORY_CANCEL_INVESTIGATION,
    REPOSITORY_SAVE_REVISION_FILE,
    REPOSITORY_OPEN_BLAME,
    REPOSITORY_GET_BLAME_CONTEXT,
    REPOSITORY_GET_BLAME,
    REPOSITORY_OPEN_IN_FILE_MANAGER,
];

/// Every event channel.
pub const EVENTS: [&str; 7] = [
    EVENT_HOSTING_NOTIFICATIONS_CHANGED,
    EVENT_SETTINGS_CHANGED,
    EVENT_WORKSPACE_CHANGED,
    EVENT_WINDOW_STATE_CHANGED,
    EVENT_REPOSITORY_ACTIVATED,
    EVENT_REPOSITORY_INVALIDATED,
    EVENT_REPOSITORY_OPERATION_CHANGED,
];
