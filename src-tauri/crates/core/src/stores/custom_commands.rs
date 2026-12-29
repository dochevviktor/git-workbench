//! Profile-owned custom command definitions.
//!
//! The document is read again inside every change, changes run one at a time, and a failure leaves
//! the file as it was: a document that cannot be read is never replaced or moved.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use super::support::{integral_numbers, is_text, replace_through_new_file, trim, trimmed_name};
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{check, is_uuid, items_between, max_items, Validate, Validation};

/// The largest command or tool document that is read or written, in bytes.
pub const MAX_COMMAND_FILE_BYTES: usize = 2 * 1024 * 1024;
/// The most custom commands a profile holds.
const MAX_COMMANDS: usize = 100;
const TOO_MANY_COMMANDS: &str = "At most 100 custom commands can be saved.";
/// The `format` of a shared definitions file.
const SHARED_FORMAT: &str = "git-workbench-custom-commands";

/// Reads a JSON document of at most 2 MiB from a regular file.
///
/// A missing file is reported as such ([`Error::is_not_found`]); anything that is not a regular
/// file, is larger than the limit or is not JSON is a failure of another kind.
pub async fn read_command_file(path: &Path) -> Result<Value> {
    let file = tokio::fs::File::open(path).await?;
    let info = file.metadata().await?;
    if !info.is_file() || info.len() > MAX_COMMAND_FILE_BYTES as u64 {
        return Err(Error::internal("size"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_COMMAND_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_COMMAND_FILE_BYTES {
        return Err(Error::internal("size"));
    }
    Ok(serde_json::from_str(&String::from_utf8_lossy(&bytes))?)
}

/// A text of 1 to `max` code points without NUL.
fn is_filled_text(value: &str, max: usize) -> bool {
    !value.is_empty() && is_text(value, max)
}

/// `customTargetSchema`: what a command is offered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CustomTarget {
    Repository,
    Commit,
    Branch,
    File,
    Submodule,
}

/// `customActionSchema`: what a command runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum CustomAction {
    Bash { script: String },
    Process { executable: String, args: Vec<String> },
    Url { url: String },
}

impl Validate for CustomAction {
    fn validate(&self) -> Validation {
        match self {
            CustomAction::Bash { script } => check(is_filled_text(script, 16_384), "command script"),
            CustomAction::Process { executable, args } => {
                check(is_filled_text(executable, 4096), "command executable")?;
                max_items(args, 64, "command arguments")?;
                check(args.iter().all(|arg| is_text(arg, 4096)), "command argument")
            }
            CustomAction::Url { url } => check(is_filled_text(url, 8192), "command URL"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CustomFieldKind {
    Text,
    Branch,
    File,
}

/// `customFieldSchema`: one input the user is asked for before the command runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomField {
    pub label: String,
    pub kind: CustomFieldKind,
    pub required: bool,
    pub initial: String,
}

impl Validate for CustomField {
    fn validate(&self) -> Validation {
        check(is_filled_text(&self.label, 100), "command field label")?;
        check(is_text(&self.initial, 4096), "command field initial value")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CustomShowOutput {
    Always,
    OnError,
}

/// The checks a definition and a saved command share. The name limit applies to the name as
/// written; what is kept is the trimmed name, which must not be empty.
fn validate_definition(name: &str, action: &CustomAction, fields: &[CustomField]) -> Validation {
    check(is_text(name, 100) && !trim(name).is_empty(), "command name")?;
    action.validate()?;
    max_items(fields, 8, "command fields")?;
    fields.iter().try_for_each(Validate::validate)
}

/// `customDefinitionSchema`: a command as the user defines or shares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomDefinition {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub wait_for_exit: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub show_output: Option<CustomShowOutput>,
    #[serde(deserialize_with = "trimmed_name")]
    pub name: String,
    pub target: CustomTarget,
    pub action: CustomAction,
    pub fields: Vec<CustomField>,
}

impl Validate for CustomDefinition {
    fn validate(&self) -> Validation {
        validate_definition(&self.name, &self.action, &self.fields)
    }
}

/// `customCommandSchema`: a saved command. `revision` changes with every save, so an edit or a
/// run that was prepared against an older definition is recognised as stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomCommand {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub wait_for_exit: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub show_output: Option<CustomShowOutput>,
    #[serde(deserialize_with = "trimmed_name")]
    pub name: String,
    pub target: CustomTarget,
    pub action: CustomAction,
    pub fields: Vec<CustomField>,
    pub id: String,
    pub enabled: bool,
    pub revision: String,
}

impl CustomCommand {
    fn new(definition: CustomDefinition, id: String, enabled: bool) -> Self {
        Self {
            wait_for_exit: definition.wait_for_exit,
            show_output: definition.show_output,
            name: trim(&definition.name).to_owned(),
            target: definition.target,
            action: definition.action,
            fields: definition.fields,
            id,
            enabled,
            revision: new_identifier(),
        }
    }
}

impl Validate for CustomCommand {
    fn validate(&self) -> Validation {
        validate_definition(&self.name, &self.action, &self.fields)?;
        check(is_uuid(&self.id), "command id")?;
        check(is_uuid(&self.revision), "command revision")
    }
}

/// `customSaveSchema`: a new command, or with `id` and `revision` an edit of a saved one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomSave {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub revision: Option<String>,
    pub definition: CustomDefinition,
    pub enabled: bool,
}

impl Validate for CustomSave {
    fn validate(&self) -> Validation {
        check(self.id.as_deref().is_none_or(is_uuid), "command id")?;
        check(self.revision.as_deref().is_none_or(is_uuid), "command revision")?;
        self.definition.validate()
    }
}

/// `customSelectionSchema`: a saved command as the caller last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomSelection {
    pub id: String,
    pub revision: String,
}

impl Validate for CustomSelection {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.id), "command id")?;
        check(is_uuid(&self.revision), "command revision")
    }
}

/// `customCommandsSchema`: at most 100 valid commands.
fn validate_commands(commands: &[CustomCommand]) -> Validation {
    max_items(commands, MAX_COMMANDS, "custom commands")?;
    commands.iter().try_for_each(Validate::validate)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreFile {
    version: u32,
    commands: Vec<CustomCommand>,
}

#[derive(Serialize)]
struct StoreDocument<'a> {
    version: u32,
    commands: &'a [CustomCommand],
}

/// `customSharedSchema`: the file definitions are exchanged in.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedFile {
    format: String,
    version: u32,
    commands: Vec<CustomDefinition>,
}

impl Validate for SharedFile {
    fn validate(&self) -> Validation {
        check(self.format == SHARED_FORMAT, "shared commands format")?;
        check(self.version == 1, "shared commands version")?;
        items_between(&self.commands, 1, MAX_COMMANDS, "shared commands")?;
        self.commands.validate()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SharedDefinition<'a> {
    name: &'a str,
    target: CustomTarget,
    action: &'a CustomAction,
    fields: &'a [CustomField],
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_for_exit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    show_output: Option<CustomShowOutput>,
}

#[derive(Serialize)]
struct SharedDocument<'a> {
    format: &'static str,
    version: u32,
    commands: [SharedDefinition<'a>; 1],
}

fn new_identifier() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub struct CustomCommandStore {
    path: PathBuf,
    /// Held for the whole of a change, so changes run in the order they were requested.
    queue: Mutex<()>,
}

impl CustomCommandStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            queue: Mutex::new(()),
        }
    }

    /// The saved commands; none when the document does not exist yet.
    pub async fn list(&self) -> Result<Vec<CustomCommand>> {
        match self.read().await {
            Err(error) if error.is_not_found() => Ok(Vec::new()),
            Err(_) => Err(Error::unavailable(
                "Custom command definitions could not be read. The existing file has been preserved.",
            )),
            commands => commands,
        }
    }

    async fn read(&self) -> Result<Vec<CustomCommand>> {
        let value = integral_numbers(read_command_file(&self.path).await?);
        let document: StoreFile = serde_json::from_value(value)?;
        check(document.version == 1, "custom commands version")
            .and_then(|()| validate_commands(&document.commands))
            .map_err(|invalid| Error::internal(invalid.0))?;
        Ok(document.commands)
    }

    async fn update(
        &self,
        change: impl FnOnce(Vec<CustomCommand>) -> Result<Vec<CustomCommand>>,
    ) -> Result<Vec<CustomCommand>> {
        let _turn = self.queue.lock().await;
        let mut commands = change(self.list().await?)?;
        validate_commands(&commands).map_err(|invalid| Error::internal(invalid.0))?;
        for command in &mut commands {
            if trim(&command.name).len() != command.name.len() {
                command.name = trim(&command.name).to_owned();
            }
        }
        let content = serde_json::to_string_pretty(&StoreDocument {
            version: 1,
            commands: &commands,
        })?;
        if content.len() > MAX_COMMAND_FILE_BYTES {
            return Err(Error::invalid_request("Saved custom commands cannot exceed 2 MiB."));
        }
        replace_through_new_file(&self.path, &content)
            .await
            .map_err(|_| Error::unavailable("Custom commands could not be saved."))?;
        Ok(commands)
    }

    /// Saves a new command, or replaces the one `id` and `revision` select. The saved command gets
    /// a new revision. Returns all commands.
    pub async fn save(&self, request: CustomSave) -> Result<Vec<CustomCommand>> {
        request.validate().map_err(|invalid| Error::internal(invalid.0))?;
        self.update(move |mut commands| {
            let CustomSave {
                id,
                revision,
                definition,
                enabled,
            } = request;
            match id {
                Some(id) => {
                    let selection = CustomSelection {
                        id,
                        revision: revision.unwrap_or_default(),
                    };
                    self.matching(&commands, &selection)?;
                    let saved = CustomCommand::new(definition, selection.id, enabled);
                    for command in &mut commands {
                        if command.id == saved.id {
                            *command = saved.clone();
                        }
                    }
                }
                None if commands.len() >= MAX_COMMANDS => return Err(Error::invalid_request(TOO_MANY_COMMANDS)),
                None => commands.push(CustomCommand::new(definition, new_identifier(), enabled)),
            }
            Ok(commands)
        })
        .await
    }

    /// Removes the selected command. Returns the remaining commands.
    pub async fn remove(&self, selection: &CustomSelection) -> Result<Vec<CustomCommand>> {
        self.update(|mut commands| {
            self.matching(&commands, selection)?;
            commands.retain(|command| command.id != selection.id);
            Ok(commands)
        })
        .await
    }

    /// Adds the definitions of a shared file as new, disabled commands. Returns all commands.
    pub async fn import(&self, data: &Value) -> Result<Vec<CustomCommand>> {
        let shared = serde_json::from_value::<SharedFile>(integral_numbers(data.clone()))
            .ok()
            .filter(|shared| shared.validate().is_ok())
            .ok_or_else(|| Error::invalid_request("Choose a valid Git Workbench custom commands file (version 1)."))?;
        self.update(move |mut commands| {
            if commands.len() + shared.commands.len() > MAX_COMMANDS {
                return Err(Error::invalid_request(TOO_MANY_COMMANDS));
            }
            commands.extend(
                shared
                    .commands
                    .into_iter()
                    .map(|definition| CustomCommand::new(definition, new_identifier(), false)),
            );
            Ok(commands)
        })
        .await
    }

    /// The selected command as the text of a shared file, without its identity and enabled state.
    pub async fn export(&self, selection: &CustomSelection) -> Result<String> {
        let commands = self.list().await?;
        let command = self.matching(&commands, selection)?;
        Ok(serde_json::to_string_pretty(&SharedDocument {
            format: SHARED_FORMAT,
            version: 1,
            commands: [SharedDefinition {
                name: &command.name,
                target: command.target,
                action: &command.action,
                fields: &command.fields,
                wait_for_exit: command.wait_for_exit,
                show_output: command.show_output,
            }],
        })?)
    }

    /// The command with the selected identity and revision. A command that was saved again or
    /// removed since the caller saw it is a stale selection.
    pub fn matching<'a>(
        &self,
        commands: &'a [CustomCommand],
        selection: &CustomSelection,
    ) -> Result<&'a CustomCommand> {
        commands
            .iter()
            .find(|command| command.id == selection.id && command.revision == selection.revision)
            .ok_or_else(|| Error::stale_snapshot("This custom command changed. Reload and review it again."))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::contract::sample;
    use crate::{BackendError, ErrorCode};

    fn definition() -> CustomDefinition {
        CustomDefinition {
            wait_for_exit: None,
            show_output: None,
            name: "Read-only status".into(),
            target: CustomTarget::Repository,
            action: CustomAction::Bash {
                script: "git status --short --branch\ngit rev-parse --short HEAD".into(),
            },
            fields: Vec::new(),
        }
    }

    fn new_command(definition: CustomDefinition, enabled: bool) -> CustomSave {
        CustomSave {
            id: None,
            revision: None,
            definition,
            enabled,
        }
    }

    fn selection(command: &CustomCommand) -> CustomSelection {
        CustomSelection {
            id: command.id.clone(),
            revision: command.revision.clone(),
        }
    }

    fn expected(error: Error) -> BackendError {
        error.as_expected().cloned().expect("an expected failure")
    }

    fn names_in(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    const UNREADABLE: &str = "Custom command definitions could not be read. The existing file has been preserved.";

    #[tokio::test]
    async fn round_trips_shared_definitions_disables_imports_persists_restart_and_rejects_stale_edits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile").join("recent.json.custom-commands");
        let store = CustomCommandStore::new(&path);
        let command = store.save(new_command(definition(), true)).await.unwrap().remove(0);
        let exported: Value = serde_json::from_str(&store.export(&selection(&command)).await.unwrap()).unwrap();
        sample("customSharedSchema", &exported);
        store.import(&exported).await.unwrap();
        let fresh = CustomCommandStore::new(&path);
        let list = fresh.list().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], command);
        assert!(!list[1].enabled);
        assert_ne!(list[1].id, command.id);
        sample("customCommandsSchema", &list);

        let edited = store
            .save(CustomSave {
                id: Some(command.id.clone()),
                revision: Some(command.revision.clone()),
                definition: definition(),
                enabled: false,
            })
            .await
            .unwrap();
        assert_eq!(edited[0].id, command.id);
        assert_ne!(edited[0].revision, command.revision);
        assert!(!edited[0].enabled);
        let stale = store.remove(&selection(&command)).await.unwrap_err();
        assert_eq!(
            expected(stale),
            BackendError::new(
                ErrorCode::StaleSnapshot,
                "This custom command changed. Reload and review it again."
            )
        );
        // An edit without the revision it was made against is stale too.
        let unversioned = store
            .save(CustomSave {
                id: Some(command.id.clone()),
                revision: None,
                definition: definition(),
                enabled: true,
            })
            .await
            .unwrap_err();
        assert_eq!(expected(unversioned).code, ErrorCode::StaleSnapshot);
        assert_eq!(
            expected(store.export(&selection(&command)).await.unwrap_err()).code,
            ErrorCode::StaleSnapshot
        );
        let mut foreign = serde_json::to_value(definition()).unwrap();
        foreign["executable"] = json!("bad");
        let invalid = store
            .import(&json!({ "version": 1, "commands": [foreign] }))
            .await
            .unwrap_err();
        assert_eq!(
            expected(invalid),
            BackendError::new(
                ErrorCode::InvalidRequest,
                "Choose a valid Git Workbench custom commands file (version 1)."
            )
        );
        assert_eq!(fresh.list().await.unwrap().len(), 2);
        let remaining = store.remove(&selection(&edited[0])).await.unwrap();
        assert_eq!(remaining, [list[1].clone()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preserves_corrupt_and_unwritable_storage_and_serializes_simultaneous_saves() {
        let root = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(CustomCommandStore::new(root.path().join("profile").join("commands")));
        store.save(new_command(definition(), true)).await.unwrap();
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move { store.save(new_command(definition(), false)).await })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        assert_eq!(store.list().await.unwrap().len(), 9);
        assert_eq!(names_in(&root.path().join("profile")), ["commands"]);

        let path = root.path().join("bad.json");
        std::fs::write(&path, "{broken").unwrap();
        let bad = CustomCommandStore::new(&path);
        let refused = bad.save(new_command(definition(), false)).await.unwrap_err();
        assert_eq!(expected(refused), BackendError::new(ErrorCode::Unavailable, UNREADABLE));
        assert_eq!(expected(bad.list().await.unwrap_err()).message, UNREADABLE);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
        let impossible = CustomCommandStore::new(path.join("nested.json"));
        assert!(impossible.save(new_command(definition(), true)).await.is_err());
        assert_eq!(names_in(root.path()), ["bad.json", "profile"]);
    }

    #[tokio::test]
    async fn persists_background_command_options_without_enabling_imported_definitions() {
        let root = tempfile::tempdir().unwrap();
        let commands = CustomCommandStore::new(root.path().join("commands"));
        let command = commands
            .save(new_command(
                CustomDefinition {
                    wait_for_exit: Some(false),
                    show_output: Some(CustomShowOutput::OnError),
                    name: "Background".into(),
                    target: CustomTarget::Repository,
                    action: CustomAction::Process {
                        executable: "/usr/bin/env".into(),
                        args: Vec::new(),
                    },
                    fields: Vec::new(),
                },
                true,
            ))
            .await
            .unwrap()
            .remove(0);
        let shared = commands.export(&selection(&command)).await.unwrap();
        let other = CustomCommandStore::new(root.path().join("imported"));
        let imported = other.import(&serde_json::from_str(&shared).unwrap()).await.unwrap();
        assert!(!imported[0].enabled);
        assert_eq!(imported[0].wait_for_exit, Some(false));
        assert_eq!(imported[0].show_output, Some(CustomShowOutput::OnError));
    }

    #[tokio::test]
    async fn the_document_and_the_shared_file_keep_their_formats() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("custom.json");
        let store = CustomCommandStore::new(&path);
        assert_eq!(store.list().await.unwrap(), Vec::new());
        assert!(!root.path().join("settings").exists());
        let padded = CustomDefinition {
            wait_for_exit: Some(false),
            show_output: Some(CustomShowOutput::OnError),
            name: "  Padded\t".into(),
            target: CustomTarget::Repository,
            action: CustomAction::Process {
                executable: "/bin/x".into(),
                args: vec!["a".into(), "b".into()],
            },
            fields: vec![CustomField {
                label: "Branch".into(),
                kind: CustomFieldKind::Branch,
                required: true,
                initial: String::new(),
            }],
        };
        store.save(new_command(padded, true)).await.unwrap();
        store
            .save(new_command(
                CustomDefinition {
                    name: "Bash".into(),
                    target: CustomTarget::Commit,
                    action: CustomAction::Bash { script: "echo".into() },
                    ..definition()
                },
                false,
            ))
            .await
            .unwrap();
        let commands = store
            .save(new_command(
                CustomDefinition {
                    name: "Url".into(),
                    target: CustomTarget::File,
                    action: CustomAction::Url {
                        url: "https://x".into(),
                    },
                    ..definition()
                },
                false,
            ))
            .await
            .unwrap();
        assert_eq!(commands[0].name, "Padded");
        let identity = |index: usize| format!("\"id\": \"{}\"", commands[index].id);
        let revision = |index: usize| format!("\"revision\": \"{}\"", commands[index].revision);
        let expected = [
            "{",
            "  \"version\": 1,",
            "  \"commands\": [",
            "    {",
            "      \"waitForExit\": false,",
            "      \"showOutput\": \"on-error\",",
            "      \"name\": \"Padded\",",
            "      \"target\": \"repository\",",
            "      \"action\": {",
            "        \"kind\": \"process\",",
            "        \"executable\": \"/bin/x\",",
            "        \"args\": [",
            "          \"a\",",
            "          \"b\"",
            "        ]",
            "      },",
            "      \"fields\": [",
            "        {",
            "          \"label\": \"Branch\",",
            "          \"kind\": \"branch\",",
            "          \"required\": true,",
            "          \"initial\": \"\"",
            "        }",
            "      ],",
            &format!("      {},", identity(0)),
            "      \"enabled\": true,",
            &format!("      {}", revision(0)),
            "    },",
            "    {",
            "      \"name\": \"Bash\",",
            "      \"target\": \"commit\",",
            "      \"action\": {",
            "        \"kind\": \"bash\",",
            "        \"script\": \"echo\"",
            "      },",
            "      \"fields\": [],",
            &format!("      {},", identity(1)),
            "      \"enabled\": false,",
            &format!("      {}", revision(1)),
            "    },",
            "    {",
            "      \"name\": \"Url\",",
            "      \"target\": \"file\",",
            "      \"action\": {",
            "        \"kind\": \"url\",",
            "        \"url\": \"https://x\"",
            "      },",
            "      \"fields\": [],",
            &format!("      {},", identity(2)),
            "      \"enabled\": false,",
            &format!("      {}", revision(2)),
            "    }",
            "  ]",
            "}",
        ]
        .join("\n");
        // No newline follows the document.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(names_in(path.parent().unwrap()), ["custom.json"]);
        assert_eq!(
            store.export(&selection(&commands[0])).await.unwrap(),
            [
                "{",
                "  \"format\": \"git-workbench-custom-commands\",",
                "  \"version\": 1,",
                "  \"commands\": [",
                "    {",
                "      \"name\": \"Padded\",",
                "      \"target\": \"repository\",",
                "      \"action\": {",
                "        \"kind\": \"process\",",
                "        \"executable\": \"/bin/x\",",
                "        \"args\": [",
                "          \"a\",",
                "          \"b\"",
                "        ]",
                "      },",
                "      \"fields\": [",
                "        {",
                "          \"label\": \"Branch\",",
                "          \"kind\": \"branch\",",
                "          \"required\": true,",
                "          \"initial\": \"\"",
                "        }",
                "      ],",
                "      \"waitForExit\": false,",
                "      \"showOutput\": \"on-error\"",
                "    }",
                "  ]",
                "}",
            ]
            .join("\n")
        );
        for command in &commands {
            assert!(command.validate().is_ok());
            sample("customCommandSchema", command);
            sample("customActionSchema", &command.action);
            sample("customTargetSchema", &command.target);
            sample("customSelectionSchema", &selection(command));
        }
        sample("customFieldSchema", &commands[0].fields[0]);
        sample("customCommandsSchema", &commands);
        sample("customDefinitionSchema", &definition());
        sample("customSaveSchema", &new_command(definition(), true));
        sample(
            "customSaveSchema",
            &CustomSave {
                id: Some(commands[0].id.clone()),
                revision: Some(commands[0].revision.clone()),
                definition: CustomDefinition {
                    wait_for_exit: Some(true),
                    show_output: Some(CustomShowOutput::Always),
                    ..definition()
                },
                enabled: false,
            },
        );
    }

    #[tokio::test]
    async fn commands_and_documents_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let store = CustomCommandStore::new(root.path().join("commands"));
        let shared = |count: usize, script: &str| {
            let definitions: Vec<Value> = (0..count)
                .map(|index| {
                    json!({
                        "name": format!("Command {index}"),
                        "target": "repository",
                        "action": { "kind": "bash", "script": script },
                        "fields": []
                    })
                })
                .collect();
            json!({ "format": SHARED_FORMAT, "version": 1, "commands": definitions })
        };
        assert_eq!(store.import(&shared(60, "echo")).await.unwrap().len(), 60);
        let too_many = store.import(&shared(41, "echo")).await.unwrap_err();
        assert_eq!(
            expected(too_many),
            BackendError::new(ErrorCode::InvalidRequest, "At most 100 custom commands can be saved.")
        );
        assert_eq!(store.import(&shared(40, "echo")).await.unwrap().len(), 100);
        // The hundred-and-first command is refused with the limit; the hundred can still be edited.
        let full = store.save(new_command(definition(), true)).await.unwrap_err();
        assert_eq!(
            expected(full),
            BackendError::new(ErrorCode::InvalidRequest, "At most 100 custom commands can be saved.")
        );
        let hundred = store.list().await.unwrap();
        assert_eq!(hundred.len(), 100);
        let edited = CustomSave {
            id: Some(hundred[99].id.clone()),
            revision: Some(hundred[99].revision.clone()),
            ..new_command(definition(), true)
        };
        assert_eq!(store.save(edited).await.unwrap().len(), 100);
        for count in [0, 101] {
            let invalid = store.import(&shared(count, "echo")).await.unwrap_err();
            assert_eq!(expected(invalid).code, ErrorCode::InvalidRequest);
        }

        // Sixty-four scripts of the longest length in two-byte characters exceed the document limit.
        let large = CustomCommandStore::new(root.path().join("large"));
        let script = "é".repeat(16_384);
        assert_eq!(large.import(&shared(63, &script)).await.unwrap().len(), 63);
        let size = std::fs::metadata(root.path().join("large")).unwrap().len();
        let oversized = large.import(&shared(1, &script)).await.unwrap_err();
        assert_eq!(
            expected(oversized),
            BackendError::new(ErrorCode::InvalidRequest, "Saved custom commands cannot exceed 2 MiB.")
        );
        assert_eq!(std::fs::metadata(root.path().join("large")).unwrap().len(), size);
        assert_eq!(names_in(root.path()), ["commands", "large"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_document_that_cannot_be_written_is_reported_and_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        // The document's own name fits, the name of its temporary sibling does not.
        let store = CustomCommandStore::new(root.path().join("c".repeat(230)));
        let refused = store.save(new_command(definition(), true)).await.unwrap_err();
        assert_eq!(
            expected(refused),
            BackendError::new(ErrorCode::Unavailable, "Custom commands could not be saved.")
        );
        assert_eq!(names_in(root.path()), Vec::<String>::new());
        // A failed change does not block the next one.
        assert_eq!(store.list().await.unwrap(), Vec::new());
    }

    #[tokio::test]
    async fn command_files_are_bounded_regular_json_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.json");
        assert!(read_command_file(&path).await.unwrap_err().is_not_found());
        let padded = |length: usize| format!("{}{}", "[1.0, \"é\"]", " ".repeat(length - "[1.0, \"é\"]".len()));
        std::fs::write(&path, padded(MAX_COMMAND_FILE_BYTES)).unwrap();
        assert_eq!(read_command_file(&path).await.unwrap(), json!([1.0, "é"]));
        std::fs::write(&path, padded(MAX_COMMAND_FILE_BYTES + 1)).unwrap();
        let oversized = read_command_file(&path).await.unwrap_err();
        assert!(!oversized.is_not_found() && !oversized.is_expected());
        assert!(matches!(
            read_command_file(root.path()).await.unwrap_err(),
            Error::Internal(_) | Error::Io(_)
        ));
        std::fs::write(&path, "\u{feff}{}").unwrap();
        assert!(matches!(read_command_file(&path).await.unwrap_err(), Error::Json(_)));
        std::fs::write(&path, b"[\"\xff\"]").unwrap();
        assert_eq!(read_command_file(&path).await.unwrap(), json!(["\u{fffd}"]));
        // A document over the limit is not read, and so not replaced either.
        std::fs::write(&path, padded(MAX_COMMAND_FILE_BYTES + 1)).unwrap();
        let store = CustomCommandStore::new(&path);
        assert_eq!(expected(store.list().await.unwrap_err()).message, UNREADABLE);
        assert!(store.save(new_command(definition(), true)).await.is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            MAX_COMMAND_FILE_BYTES as u64 + 1
        );
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let command = json!({
            "name": "Status",
            "target": "repository",
            "action": { "kind": "bash", "script": "git status" },
            "fields": [{ "label": "Branch", "kind": "branch", "required": false, "initial": "main" }],
            "id": id,
            "enabled": true,
            "revision": id
        });
        let document = |commands: Value| json!({ "version": 1, "commands": commands }).to_string();
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = command.clone();
            change(&mut value);
            document(json!([value]))
        };
        let hundred: Vec<Value> = (0..100).map(|_| command.clone()).collect();
        let hundred_and_one: Vec<Value> = (0..101).map(|_| command.clone()).collect();
        let accepted = [
            document(json!([])),
            document(json!([command])),
            document(json!(hundred)),
            r#"{"version":1.0,"commands":[]}"#.to_owned(),
            with(&|value| value["waitForExit"] = json!(true)),
            with(&|value| value["showOutput"] = json!("always")),
            with(&|value| value["name"] = json!(format!(" {} ", "n".repeat(98)))),
            with(&|value| value["action"] = json!({ "kind": "bash", "script": "s".repeat(16_384) })),
            with(&|value| value["action"] = json!({ "kind": "process", "executable": "x", "args": vec![""; 64] })),
            with(&|value| value["action"] = json!({ "kind": "url", "url": "u".repeat(8192) })),
            with(&|value| value["fields"] = json!(vec![command["fields"][0].clone(); 8])),
            with(&|value| value["fields"][0]["label"] = json!("l".repeat(100))),
            with(&|value| value["fields"][0]["initial"] = json!("")),
            with(&|value| value["target"] = json!("submodule")),
        ];
        for text in accepted {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("commands");
            std::fs::write(&path, &text).unwrap();
            assert!(CustomCommandStore::new(&path).list().await.is_ok(), "{text}");
        }
        let rejected = [
            String::new(),
            "null".to_owned(),
            "[]".to_owned(),
            json!({ "version": 2, "commands": [] }).to_string(),
            json!({ "version": 1 }).to_string(),
            json!({ "version": 1, "commands": [], "extra": 1 }).to_string(),
            document(json!(hundred_and_one)),
            with(&|value| value["extra"] = json!(1)),
            with(&|value| value["waitForExit"] = json!(null)),
            with(&|value| value["showOutput"] = json!("never")),
            with(&|value| value["name"] = json!("   ")),
            with(&|value| value["name"] = json!(format!(" {} ", "n".repeat(99)))),
            with(&|value| value["name"] = json!("a\u{0}b")),
            with(&|value| value["target"] = json!("tag")),
            with(&|value| value["action"] = json!({ "kind": "bash", "script": "" })),
            with(&|value| value["action"] = json!({ "kind": "bash", "script": "s".repeat(16_385) })),
            with(&|value| value["action"] = json!({ "kind": "bash", "script": "a\u{0}" })),
            with(&|value| value["action"] = json!({ "kind": "bash", "script": "x", "args": [] })),
            with(&|value| value["action"] = json!({ "kind": "process", "executable": "x" })),
            with(&|value| value["action"] = json!({ "kind": "process", "executable": "", "args": [] })),
            with(&|value| value["action"] = json!({ "kind": "process", "executable": "x", "args": vec![""; 65] })),
            with(&|value| {
                value["action"] = json!({ "kind": "process", "executable": "x", "args": ["a".repeat(4097)] })
            }),
            with(&|value| value["action"] = json!({ "kind": "url", "url": "u".repeat(8193) })),
            with(&|value| value["action"] = json!({ "kind": "script", "script": "x" })),
            with(&|value| value["action"] = json!("git status")),
            with(&|value| value["fields"] = json!(vec![command["fields"][0].clone(); 9])),
            with(&|value| value["fields"][0]["label"] = json!("")),
            with(&|value| value["fields"][0]["kind"] = json!("number")),
            with(&|value| value["fields"][0]["required"] = json!("yes")),
            with(&|value| value["fields"][0]["initial"] = json!("i".repeat(4097))),
            with(&|value| {
                value["fields"][0].as_object_mut().unwrap().remove("initial");
            }),
            with(&|value| value["id"] = json!("command")),
            with(&|value| value["revision"] = json!("123e4567-e89b-02d3-a456-426614174000")),
            with(&|value| {
                value.as_object_mut().unwrap().remove("enabled");
            }),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("commands");
            std::fs::write(&path, &text).unwrap();
            let store = CustomCommandStore::new(&path);
            assert_eq!(expected(store.list().await.unwrap_err()).message, UNREADABLE, "{text}");
            // The document stays where it is, under its own name.
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(names_in(root.path()), ["commands"]);
        }
        // What is read is what the schema hands on: the name without its surrounding white space.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("commands");
        std::fs::write(&path, with(&|value| value["name"] = json!("\u{feff} Status\n"))).unwrap();
        assert_eq!(CustomCommandStore::new(&path).list().await.unwrap()[0].name, "Status");
    }

    #[tokio::test]
    async fn requests_are_checked_before_anything_is_saved() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("commands");
        let store = CustomCommandStore::new(&path);
        for invalid in [
            CustomDefinition {
                name: "  ".into(),
                ..definition()
            },
            CustomDefinition {
                name: format!("{}   ", "n".repeat(100)),
                ..definition()
            },
            CustomDefinition {
                action: CustomAction::Url { url: String::new() },
                ..definition()
            },
        ] {
            assert!(invalid.validate().is_err());
            let refused = store.save(new_command(invalid, true)).await.unwrap_err();
            assert!(!refused.is_expected());
        }
        let unidentified = CustomSave {
            id: Some("command".into()),
            ..new_command(definition(), true)
        };
        assert!(!store.save(unidentified).await.unwrap_err().is_expected());
        assert!(!path.exists());

        let parse = |value: Value| {
            serde_json::from_value::<CustomSave>(value)
                .ok()
                .filter(|request| request.validate().is_ok())
        };
        let request = json!({ "definition": definition(), "enabled": true });
        assert_eq!(parse(request.clone()), Some(new_command(definition(), true)));
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = request.clone();
            change(&mut value);
            value
        };
        assert_eq!(
            parse(with(
                &|value| value["definition"]["name"] = json!("  Read-only status  ")
            )),
            Some(new_command(definition(), true))
        );
        for invalid in [
            with(&|value| value["id"] = json!(null)),
            with(&|value| value["revision"] = json!(null)),
            with(&|value| value["id"] = json!("command")),
            with(&|value| value["command"] = json!("git init")),
            with(&|value| value["definition"]["enabled"] = json!(true)),
            with(&|value| {
                value["definition"]["action"] = json!({ "kind": "process", "executable": "git", "args": ["a\u{0}b"] })
            }),
            with(&|value| {
                value.as_object_mut().unwrap().remove("enabled");
            }),
        ] {
            assert_eq!(parse(invalid.clone()), None, "{invalid}");
        }
        let selected =
            json!({ "id": "123e4567-e89b-42d3-a456-426614174000", "revision": "123e4567-e89b-42d3-a456-426614174000" });
        let selection: CustomSelection = serde_json::from_value(selected).unwrap();
        assert!(selection.validate().is_ok());
        assert!(CustomSelection {
            id: "x".into(),
            ..selection
        }
        .validate()
        .is_err());
    }
}
