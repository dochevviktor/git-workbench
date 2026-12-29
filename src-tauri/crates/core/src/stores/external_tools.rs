//! Profile-owned external tools: editors, diff and merge tools and terminals, and how their
//! arguments are filled in.
//!
//! The document is read again inside every change, changes run one at a time, and a failure leaves
//! the file as it was: a document that cannot be read is never replaced or moved.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::custom_commands::{read_command_file, MAX_COMMAND_FILE_BYTES};
use super::support::{integral_numbers, is_absolute_path, is_text, replace_through_new_file, trim, trimmed_name};
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{check, is_uuid, max_items, Validate, Validation};

/// The most external tools a profile holds.
const MAX_TOOLS: usize = 32;

/// A `$NAME` variable in a tool argument.
static VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$([A-Z][A-Z0-9_]*)").expect("the variable pattern is valid"));

/// `externalToolKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalToolKind {
    Editor,
    Diff,
    Merge,
    Terminal,
}

impl ExternalToolKind {
    /// The variables the arguments of a tool of this kind may use.
    pub fn variables(self) -> &'static [&'static str] {
        match self {
            ExternalToolKind::Editor => &["LOCAL", "LINE", "REPO"],
            ExternalToolKind::Diff => &["LOCAL", "REMOTE", "REPO"],
            ExternalToolKind::Merge => &["BASE", "LOCAL", "REMOTE", "MERGED", "REPO"],
            ExternalToolKind::Terminal => &["REPO"],
        }
    }
}

/// Replaces every `$NAME` in the arguments of a tool by its value, in one pass: a value is used
/// as it is, whatever it contains, and each argument stays one argument.
///
/// A variable the kind does not offer, or one `values` has no value for, is refused rather than
/// passed on or dropped.
pub fn expand_tool_arguments(kind: ExternalToolKind, args: &[String], values: &[(&str, &str)]) -> Result<Vec<String>> {
    args.iter()
        .map(|arg| {
            let mut expanded = String::with_capacity(arg.len());
            let mut copied = 0;
            for found in VARIABLE.captures_iter(arg) {
                let (Some(whole), Some(key)) = (found.get(0), found.get(1)) else {
                    continue;
                };
                let value = values
                    .iter()
                    .find(|(name, _)| *name == key.as_str())
                    .filter(|_| kind.variables().contains(&key.as_str()));
                let Some((_, value)) = value else {
                    return Err(Error::invalid_request(format!(
                        "Unavailable tool variable: ${}",
                        key.as_str()
                    )));
                };
                expanded.push_str(&arg[copied..whole.start()]);
                expanded.push_str(value);
                copied = whole.end();
            }
            expanded.push_str(&arg[copied..]);
            Ok(expanded)
        })
        .collect()
}

/// The checks a definition and a saved tool share. The name limit applies to the name as written;
/// what is kept is the trimmed name, which must not be empty.
fn validate_definition(name: &str, executable: &str, args: &[String]) -> Validation {
    check(is_text(name, 100) && !trim(name).is_empty(), "tool name")?;
    check(!executable.is_empty() && is_text(executable, 4096), "tool executable")?;
    max_items(args, 64, "tool arguments")?;
    check(args.iter().all(|arg| is_text(arg, 4096)), "tool argument")
}

/// `externalToolDefinitionSchema`: a tool as the user defines it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalToolDefinition {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub is_default: Option<bool>,
    pub kind: ExternalToolKind,
    #[serde(deserialize_with = "trimmed_name")]
    pub name: String,
    pub executable: String,
    pub args: Vec<String>,
}

impl Validate for ExternalToolDefinition {
    fn validate(&self) -> Validation {
        validate_definition(&self.name, &self.executable, &self.args)
    }
}

/// `externalToolSchema`: a saved tool. `revision` changes whenever the tool is saved or stops
/// being the default of its kind, so a selection made against an older state is recognised as stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalTool {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict::optional"
    )]
    pub is_default: Option<bool>,
    pub kind: ExternalToolKind,
    #[serde(deserialize_with = "trimmed_name")]
    pub name: String,
    pub executable: String,
    pub args: Vec<String>,
    pub id: String,
    pub revision: String,
}

impl Validate for ExternalTool {
    fn validate(&self) -> Validation {
        validate_definition(&self.name, &self.executable, &self.args)?;
        check(is_uuid(&self.id), "tool id")?;
        check(is_uuid(&self.revision), "tool revision")
    }
}

/// `externalToolSaveSchema`: a new tool, or with `id` and `revision` an edit of a saved one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalToolSave {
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
    pub definition: ExternalToolDefinition,
}

impl Validate for ExternalToolSave {
    fn validate(&self) -> Validation {
        check(self.id.as_deref().is_none_or(is_uuid), "tool id")?;
        check(self.revision.as_deref().is_none_or(is_uuid), "tool revision")?;
        self.definition.validate()
    }
}

/// `externalToolSelectionSchema`: a saved tool as the caller last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalToolSelection {
    pub id: String,
    pub revision: String,
}

impl Validate for ExternalToolSelection {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.id), "tool id")?;
        check(is_uuid(&self.revision), "tool revision")
    }
}

/// `externalToolsSchema`: at most 32 valid tools.
fn validate_tools(tools: &[ExternalTool]) -> Validation {
    max_items(tools, MAX_TOOLS, "external tools")?;
    tools.iter().try_for_each(Validate::validate)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreFile {
    version: u32,
    tools: Vec<ExternalTool>,
}

#[derive(Serialize)]
struct StoreDocument<'a> {
    version: u32,
    tools: &'a [ExternalTool],
}

fn new_identifier() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub struct ExternalToolStore {
    path: PathBuf,
    /// Held for the whole of a change, so changes run in the order they were requested.
    queue: Mutex<()>,
}

impl ExternalToolStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            queue: Mutex::new(()),
        }
    }

    /// The saved tools; none when the document does not exist yet.
    pub async fn list(&self) -> Result<Vec<ExternalTool>> {
        match self.read().await {
            Err(error) if error.is_not_found() => Ok(Vec::new()),
            Err(_) => Err(Error::unavailable(
                "External tool settings could not be read. The existing file has been preserved.",
            )),
            tools => tools,
        }
    }

    async fn read(&self) -> Result<Vec<ExternalTool>> {
        let value = integral_numbers(read_command_file(&self.path).await?);
        let document: StoreFile = serde_json::from_value(value)?;
        check(document.version == 1, "external tools version")
            .and_then(|()| validate_tools(&document.tools))
            .map_err(|invalid| Error::internal(invalid.0))?;
        Ok(document.tools)
    }

    /// The tool with the selected identity and revision. A tool that was saved again, removed or
    /// replaced as the default since the caller saw it is a stale selection.
    pub fn matching<'a>(
        &self,
        tools: &'a [ExternalTool],
        selection: &ExternalToolSelection,
    ) -> Result<&'a ExternalTool> {
        tools
            .iter()
            .find(|tool| tool.id == selection.id && tool.revision == selection.revision)
            .ok_or_else(|| Error::stale_snapshot("Tool settings changed. Reopen External Tools and review them."))
    }

    async fn update(
        &self,
        change: impl FnOnce(Vec<ExternalTool>) -> Result<Vec<ExternalTool>>,
    ) -> Result<Vec<ExternalTool>> {
        let _turn = self.queue.lock().await;
        let mut tools = change(self.list().await?)?;
        validate_tools(&tools).map_err(|invalid| Error::internal(invalid.0))?;
        for tool in &mut tools {
            if trim(&tool.name).len() != tool.name.len() {
                tool.name = trim(&tool.name).to_owned();
            }
        }
        let content = serde_json::to_string_pretty(&StoreDocument {
            version: 1,
            tools: &tools,
        })?;
        if content.len() > MAX_COMMAND_FILE_BYTES {
            return Err(Error::invalid_request("External tool settings cannot exceed 2 MiB."));
        }
        replace_through_new_file(&self.path, &content)
            .await
            .map_err(|_| Error::unavailable("External tool settings could not be saved."))?;
        Ok(tools)
    }

    /// Saves a new tool, or replaces the one `id` and `revision` select. The saved tool gets a new
    /// revision, and when it is a default the previous default of its kind stops being one.
    /// Returns all tools.
    ///
    /// The executable must be an absolute path and the arguments may only use the variables of
    /// the tool's kind; both are checked before the document is touched.
    pub async fn save(&self, request: ExternalToolSave) -> Result<Vec<ExternalTool>> {
        request.validate().map_err(|invalid| Error::internal(invalid.0))?;
        let ExternalToolSave {
            id,
            revision,
            definition,
        } = request;
        if !is_absolute_path(&definition.executable) {
            return Err(Error::invalid_request("Select an absolute executable path."));
        }
        let own_names: Vec<(&str, &str)> = definition.kind.variables().iter().map(|key| (*key, *key)).collect();
        expand_tool_arguments(definition.kind, &definition.args, &own_names)?;
        self.update(move |mut tools| {
            let saved = match &id {
                Some(id) => {
                    let selection = ExternalToolSelection {
                        id: id.clone(),
                        revision: revision.unwrap_or_default(),
                    };
                    self.matching(&tools, &selection)?;
                    selection.id
                }
                None => {
                    if tools.len() >= MAX_TOOLS {
                        return Err(Error::invalid_request("At most 32 external tools can be saved."));
                    }
                    new_identifier()
                }
            };
            let saved = ExternalTool {
                is_default: definition.is_default,
                kind: definition.kind,
                name: trim(&definition.name).to_owned(),
                executable: definition.executable,
                args: definition.args,
                id: saved,
                revision: new_identifier(),
            };
            if saved.is_default == Some(true) {
                for tool in &mut tools {
                    if tool.kind == saved.kind && tool.is_default == Some(true) {
                        tool.is_default = Some(false);
                        tool.revision = new_identifier();
                    }
                }
            }
            match id {
                Some(id) => {
                    for tool in &mut tools {
                        if tool.id == id {
                            *tool = saved.clone();
                        }
                    }
                }
                None => tools.push(saved),
            }
            Ok(tools)
        })
        .await
    }

    /// Removes the selected tool. Returns the remaining tools.
    pub async fn remove(&self, selection: &ExternalToolSelection) -> Result<Vec<ExternalTool>> {
        self.update(|mut tools| {
            self.matching(&tools, selection)?;
            tools.retain(|tool| tool.id != selection.id);
            Ok(tools)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::testing::contract::sample;
    use crate::{BackendError, ErrorCode};

    /// An absolute path on the running platform. Nothing here starts it.
    fn executable(name: &str) -> String {
        if cfg!(windows) {
            format!("C:\\tools\\{name}.exe")
        } else {
            format!("/usr/bin/{name}")
        }
    }

    fn definition(kind: ExternalToolKind, name: &str, args: &[&str]) -> ExternalToolDefinition {
        ExternalToolDefinition {
            is_default: None,
            kind,
            name: name.into(),
            executable: executable("tool"),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        }
    }

    fn new_tool(definition: ExternalToolDefinition) -> ExternalToolSave {
        ExternalToolSave {
            id: None,
            revision: None,
            definition,
        }
    }

    fn selection(tool: &ExternalTool) -> ExternalToolSelection {
        ExternalToolSelection {
            id: tool.id.clone(),
            revision: tool.revision.clone(),
        }
    }

    fn expected(error: Error) -> BackendError {
        error.as_expected().cloned().expect("an expected failure")
    }

    fn names_in(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    const UNREADABLE: &str = "External tool settings could not be read. The existing file has been preserved.";
    const STALE: &str = "Tool settings changed. Reopen External Tools and review them.";

    #[tokio::test]
    async fn a_blocked_location_refuses_the_save_and_keeps_the_blocking_file() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("not-a-directory");
        std::fs::write(&blocked, "keep").unwrap();
        let refused = ExternalToolStore::new(blocked.join("tools"))
            .save(new_tool(definition(ExternalToolKind::Terminal, "Terminal", &[])))
            .await
            .unwrap_err();
        assert!(refused.is_expected());
        assert_eq!(std::fs::read_to_string(&blocked).unwrap(), "keep");
        assert_eq!(names_in(root.path()), ["not-a-directory"]);
    }

    #[tokio::test]
    async fn persists_settings_checks_stale_edits_and_removal_and_refuses_corrupt_stores() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile").join("recent.json.external-tools");
        let store = ExternalToolStore::new(&path);
        let viewer = definition(ExternalToolKind::Diff, "Viewer", &["$LOCAL"]);
        let tool = store.save(new_tool(viewer.clone())).await.unwrap().remove(0);
        let reopened = ExternalToolStore::new(&path);
        assert_eq!(reopened.list().await.unwrap(), std::slice::from_ref(&tool));
        let renamed = reopened
            .save(ExternalToolSave {
                id: Some(tool.id.clone()),
                revision: Some(tool.revision.clone()),
                definition: ExternalToolDefinition {
                    name: "Renamed".into(),
                    ..viewer.clone()
                },
            })
            .await
            .unwrap();
        assert_eq!(
            (renamed[0].id.as_str(), renamed[0].name.as_str()),
            (tool.id.as_str(), "Renamed")
        );
        assert_ne!(renamed[0].revision, tool.revision);
        let stale = store.remove(&selection(&tool)).await.unwrap_err();
        assert_eq!(expected(stale), BackendError::new(ErrorCode::StaleSnapshot, STALE));
        // An edit without the revision it was made against is stale too.
        let unversioned = store
            .save(ExternalToolSave {
                id: Some(tool.id.clone()),
                revision: None,
                definition: viewer.clone(),
            })
            .await
            .unwrap_err();
        assert_eq!(expected(unversioned).code, ErrorCode::StaleSnapshot);

        let unknown = store
            .save(new_tool(definition(ExternalToolKind::Diff, "Viewer", &["$UNKNOWN"])))
            .await
            .unwrap_err();
        assert_eq!(
            expected(unknown),
            BackendError::new(ErrorCode::InvalidRequest, "Unavailable tool variable: $UNKNOWN")
        );
        // A variable of another kind is as unavailable as an unknown one.
        let foreign = store
            .save(new_tool(definition(
                ExternalToolKind::Terminal,
                "Terminal",
                &["--at=$LOCAL"],
            )))
            .await
            .unwrap_err();
        assert_eq!(expected(foreign).message, "Unavailable tool variable: $LOCAL");
        let relative = store
            .save(new_tool(ExternalToolDefinition {
                executable: "tool".into(),
                ..viewer.clone()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            expected(relative),
            BackendError::new(ErrorCode::InvalidRequest, "Select an absolute executable path.")
        );
        assert_eq!(store.list().await.unwrap(), renamed);

        let store_path = root.path().join("corrupt");
        std::fs::write(&store_path, "bad").unwrap();
        let corrupt = ExternalToolStore::new(&store_path);
        let refused = corrupt.save(new_tool(viewer)).await.unwrap_err();
        assert_eq!(expected(refused), BackendError::new(ErrorCode::Unavailable, UNREADABLE));
        assert_eq!(std::fs::read_to_string(&store_path).unwrap(), "bad");

        assert_eq!(store.remove(&selection(&renamed[0])).await.unwrap(), Vec::new());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"version\": 1,\n  \"tools\": []\n}"
        );
        assert_eq!(names_in(root.path()), ["corrupt", "profile"]);
    }

    #[test]
    fn arguments_are_expanded_literally_in_one_pass() {
        for value in ["a b'$(touch nope)", "line\nbreak", "日本語", "$LOCAL", "--option"] {
            assert_eq!(
                expand_tool_arguments(
                    ExternalToolKind::Diff,
                    &strings(&["$LOCAL", "prefix=$REMOTE"]),
                    &[("LOCAL", value), ("REMOTE", value)],
                )
                .unwrap(),
                [value.to_owned(), format!("prefix={value}")]
            );
        }
        let fragments = [
            " ",
            "'",
            "\"",
            "\n",
            "$HOME",
            "$(false)",
            "`false`",
            "${input:1}",
            "Café 日本",
            "\\",
            ";",
            "--option",
        ];
        for index in 0..240 {
            let value = format!(
                "{}{}-{index}",
                fragments[index % fragments.len()],
                fragments[(index * 7 + 3) % fragments.len()]
            );
            assert_eq!(
                expand_tool_arguments(
                    ExternalToolKind::Editor,
                    &strings(&["$LOCAL", "--line=$LINE"]),
                    &[("LOCAL", &value), ("LINE", "4")],
                )
                .unwrap(),
                [value.clone(), "--line=4".to_owned()]
            );
        }

        let expand = |kind, args: &[&str], values: &[(&str, &str)]| expand_tool_arguments(kind, &strings(args), values);
        let merge = [
            ("BASE", "b"),
            ("LOCAL", "l"),
            ("REMOTE", "r"),
            ("MERGED", "m"),
            ("REPO", "/repo"),
        ];
        assert_eq!(
            expand(
                ExternalToolKind::Merge,
                &["$BASE$LOCAL", "$REMOTE-$MERGED", "$REPO/x", "", "plain"],
                &merge
            )
            .unwrap(),
            ["bl", "r-m", "/repo/x", "", "plain"]
        );
        // A name runs as far as capitals, digits and underscores go, so `$LOCAL_2` is not `$LOCAL`.
        for (argument, key) in [
            ("$LOCAL_2", "LOCAL_2"),
            ("$LOCALx$Q", "Q"),
            ("$REPOSITORY", "REPOSITORY"),
        ] {
            let error = expand(ExternalToolKind::Merge, &[argument], &merge).unwrap_err();
            assert_eq!(
                expected(error),
                BackendError::new(ErrorCode::InvalidRequest, format!("Unavailable tool variable: ${key}"))
            );
        }
        // What is not a variable stays as it is written.
        assert_eq!(
            expand(
                ExternalToolKind::Merge,
                &[
                    "$",
                    "$$",
                    "$local",
                    "$1",
                    "${LOCAL}",
                    "$_X",
                    "$LOCALx",
                    "$LOCAL.txt",
                    "é$LOCALé"
                ],
                &merge
            )
            .unwrap(),
            ["$", "$$", "$local", "$1", "${LOCAL}", "$_X", "lx", "l.txt", "élé"]
        );
        // A variable of the kind that has no value here is unavailable, and so is a value for a
        // variable of another kind.
        let missing = expand(ExternalToolKind::Editor, &["$LOCAL", "$LINE"], &[("LOCAL", "l")]).unwrap_err();
        assert_eq!(expected(missing).message, "Unavailable tool variable: $LINE");
        let foreign = expand(
            ExternalToolKind::Terminal,
            &["$REPO", "$LINE"],
            &[("REPO", "/r"), ("LINE", "1")],
        );
        assert_eq!(
            expected(foreign.unwrap_err()).message,
            "Unavailable tool variable: $LINE"
        );
        assert_eq!(
            expand(ExternalToolKind::Terminal, &[], &[]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn persists_tool_defaults() {
        let root = tempfile::tempdir().unwrap();
        let tools = ExternalToolStore::new(root.path().join("tools"));
        let default = |name: &str| ExternalToolDefinition {
            is_default: Some(true),
            ..definition(ExternalToolKind::Diff, name, &["$REMOTE", "$LOCAL"])
        };
        let first = tools.save(new_tool(default("First"))).await.unwrap().remove(0);
        let next = tools.save(new_tool(default("Second"))).await.unwrap();
        assert_eq!(
            next.iter().map(|tool| tool.is_default).collect::<Vec<_>>(),
            [Some(false), Some(true)]
        );
        let stale = tools.matching(&next, &selection(&first)).unwrap_err();
        assert_eq!(expected(stale), BackendError::new(ErrorCode::StaleSnapshot, STALE));
        assert_eq!(tools.matching(&next, &selection(&next[1])).unwrap(), &next[1]);

        // A default of another kind is left alone, and so is a tool that is not a default.
        let editor = tools
            .save(new_tool(ExternalToolDefinition {
                is_default: Some(true),
                ..definition(ExternalToolKind::Editor, "Editor", &["$LOCAL"])
            }))
            .await
            .unwrap();
        assert_eq!(editor[..2], next[..]);
        // Saving the default again keeps it the only default of its kind.
        let again = tools
            .save(ExternalToolSave {
                id: Some(next[1].id.clone()),
                revision: Some(next[1].revision.clone()),
                definition: default("Second"),
            })
            .await
            .unwrap();
        assert_eq!(again[0], next[0]);
        assert_eq!(again[1].is_default, Some(true));
        assert_ne!(again[1].revision, next[1].revision);
        // Making the first tool the default again takes the default from the second.
        let swapped = tools
            .save(ExternalToolSave {
                id: Some(first.id.clone()),
                revision: Some(next[0].revision.clone()),
                definition: default("First"),
            })
            .await
            .unwrap();
        assert_eq!(
            swapped.iter().map(|tool| tool.is_default).collect::<Vec<_>>(),
            [Some(true), Some(false), Some(true)]
        );
        assert_ne!(swapped[1].revision, again[1].revision);
        assert_eq!(swapped[2], editor[2]);
    }

    #[tokio::test]
    async fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("tools.json");
        let store = ExternalToolStore::new(&path);
        assert_eq!(store.list().await.unwrap(), Vec::new());
        assert!(!root.path().join("settings").exists());
        let tool = |kind, name: &str, file: &str, args: &[&str], is_default| ExternalToolDefinition {
            is_default,
            executable: executable(file),
            ..definition(kind, name, args)
        };
        store
            .save(new_tool(tool(
                ExternalToolKind::Diff,
                " First ",
                "x",
                &["$LOCAL"],
                Some(true),
            )))
            .await
            .unwrap();
        store
            .save(new_tool(tool(ExternalToolKind::Diff, "Second", "y", &[], Some(true))))
            .await
            .unwrap();
        let tools = store
            .save(new_tool(tool(ExternalToolKind::Terminal, "Third", "z", &[], None)))
            .await
            .unwrap();
        let path_text = |file: &str| serde_json::to_string(&executable(file)).unwrap();
        let expected = [
            "{".to_owned(),
            "  \"version\": 1,".to_owned(),
            "  \"tools\": [".to_owned(),
            "    {".to_owned(),
            "      \"isDefault\": false,".to_owned(),
            "      \"kind\": \"diff\",".to_owned(),
            "      \"name\": \"First\",".to_owned(),
            format!("      \"executable\": {},", path_text("x")),
            "      \"args\": [".to_owned(),
            "        \"$LOCAL\"".to_owned(),
            "      ],".to_owned(),
            format!("      \"id\": \"{}\",", tools[0].id),
            format!("      \"revision\": \"{}\"", tools[0].revision),
            "    },".to_owned(),
            "    {".to_owned(),
            "      \"isDefault\": true,".to_owned(),
            "      \"kind\": \"diff\",".to_owned(),
            "      \"name\": \"Second\",".to_owned(),
            format!("      \"executable\": {},", path_text("y")),
            "      \"args\": [],".to_owned(),
            format!("      \"id\": \"{}\",", tools[1].id),
            format!("      \"revision\": \"{}\"", tools[1].revision),
            "    },".to_owned(),
            "    {".to_owned(),
            "      \"kind\": \"terminal\",".to_owned(),
            "      \"name\": \"Third\",".to_owned(),
            format!("      \"executable\": {},", path_text("z")),
            "      \"args\": [],".to_owned(),
            format!("      \"id\": \"{}\",", tools[2].id),
            format!("      \"revision\": \"{}\"", tools[2].revision),
            "    }".to_owned(),
            "  ]".to_owned(),
            "}".to_owned(),
        ]
        .join("\n");
        // No newline follows the document.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(names_in(path.parent().unwrap()), ["tools.json"]);
        sample("externalToolsSchema", &tools);
        for tool in &tools {
            assert!(tool.validate().is_ok());
            sample("externalToolSchema", tool);
            sample("externalToolKindSchema", &tool.kind);
            sample("externalToolSelectionSchema", &selection(tool));
        }
        for kind in [ExternalToolKind::Editor, ExternalToolKind::Merge] {
            sample("externalToolKindSchema", &kind);
        }
        let merge = tool(
            ExternalToolKind::Merge,
            "Merge",
            "merge",
            &["$BASE", "$LOCAL", "$REMOTE", "$MERGED"],
            Some(false),
        );
        sample("externalToolDefinitionSchema", &merge);
        sample("externalToolSaveSchema", &new_tool(merge.clone()));
        sample(
            "externalToolSaveSchema",
            &ExternalToolSave {
                id: Some(tools[0].id.clone()),
                revision: Some(tools[0].revision.clone()),
                definition: merge,
            },
        );
    }

    #[tokio::test]
    async fn tools_and_documents_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let store = ExternalToolStore::new(root.path().join("tools"));
        for index in 0..32 {
            let name = format!("Tool {index}");
            store
                .save(new_tool(definition(ExternalToolKind::Editor, &name, &[])))
                .await
                .unwrap();
        }
        let full = store
            .save(new_tool(definition(ExternalToolKind::Editor, "One more", &[])))
            .await
            .unwrap_err();
        assert_eq!(
            expected(full),
            BackendError::new(ErrorCode::InvalidRequest, "At most 32 external tools can be saved.")
        );
        // A full list can still be edited.
        let tools = store.list().await.unwrap();
        assert_eq!(tools.len(), 32);
        let edited = store
            .save(ExternalToolSave {
                id: Some(tools[31].id.clone()),
                revision: Some(tools[31].revision.clone()),
                definition: definition(ExternalToolKind::Editor, "Edited", &[]),
            })
            .await
            .unwrap();
        assert_eq!(edited[31].name, "Edited");

        // Four tools with the most and the longest arguments in two-byte characters exceed the
        // document limit.
        let large = ExternalToolStore::new(root.path().join("large"));
        let argument = "é".repeat(4096);
        let arguments: Vec<&str> = std::iter::repeat_n(argument.as_str(), 64).collect();
        for index in 0..3 {
            let name = format!("Large {index}");
            large
                .save(new_tool(definition(ExternalToolKind::Editor, &name, &arguments)))
                .await
                .unwrap();
        }
        let size = std::fs::metadata(root.path().join("large")).unwrap().len();
        let oversized = large
            .save(new_tool(definition(ExternalToolKind::Editor, "Large 3", &arguments)))
            .await
            .unwrap_err();
        assert_eq!(
            expected(oversized),
            BackendError::new(ErrorCode::InvalidRequest, "External tool settings cannot exceed 2 MiB.")
        );
        assert_eq!(std::fs::metadata(root.path().join("large")).unwrap().len(), size);
        assert_eq!(names_in(root.path()), ["large", "tools"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_document_that_cannot_be_written_is_reported_and_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        // The document's own name fits, the name of its temporary sibling does not.
        let store = ExternalToolStore::new(root.path().join("t".repeat(230)));
        let refused = store
            .save(new_tool(definition(ExternalToolKind::Terminal, "Terminal", &[])))
            .await
            .unwrap_err();
        assert_eq!(
            expected(refused),
            BackendError::new(ErrorCode::Unavailable, "External tool settings could not be saved.")
        );
        assert_eq!(names_in(root.path()), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simultaneous_saves_are_serialized() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tools");
        let store = std::sync::Arc::new(ExternalToolStore::new(&path));
        let writers: Vec<_> = (0..12)
            .map(|index| {
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move {
                    let name = format!("Tool {index}");
                    store
                        .save(new_tool(ExternalToolDefinition {
                            is_default: Some(true),
                            ..definition(ExternalToolKind::Merge, &name, &["$MERGED"])
                        }))
                        .await
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        let tools = ExternalToolStore::new(&path).list().await.unwrap();
        assert_eq!(tools.len(), 12);
        assert_eq!(tools.iter().filter(|tool| tool.is_default == Some(true)).count(), 1);
        assert_eq!(names_in(root.path()), ["tools"]);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let tool = json!({
            "kind": "editor",
            "name": "Editor",
            "executable": "editor",
            "args": ["$LOCAL"],
            "id": id,
            "revision": id
        });
        let document = |tools: Value| json!({ "version": 1, "tools": tools }).to_string();
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = tool.clone();
            change(&mut value);
            document(json!([value]))
        };
        let accepted = [
            document(json!([])),
            document(json!(vec![tool.clone(); 32])),
            r#"{"version":1.0,"tools":[]}"#.to_owned(),
            with(&|value| value["isDefault"] = json!(false)),
            // What is read is not held to what a save requires: a relative executable and a
            // variable of another kind are kept as they are.
            with(&|value| value["args"] = json!(["$UNKNOWN"])),
            with(&|value| value["name"] = json!(format!(" {} ", "n".repeat(98)))),
            with(&|value| value["executable"] = json!("e".repeat(4096))),
            with(&|value| value["args"] = json!(vec!["a".repeat(4096); 64])),
            with(&|value| value["kind"] = json!("merge")),
        ];
        for text in accepted {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("tools");
            std::fs::write(&path, &text).unwrap();
            assert!(ExternalToolStore::new(&path).list().await.is_ok(), "{text}");
        }
        let rejected = [
            String::new(),
            "null".to_owned(),
            json!({ "version": 2, "tools": [] }).to_string(),
            json!({ "version": 1 }).to_string(),
            json!({ "version": 1, "tools": [], "extra": 1 }).to_string(),
            document(json!(vec![tool.clone(); 33])),
            with(&|value| value["extra"] = json!(1)),
            with(&|value| value["isDefault"] = json!(null)),
            with(&|value| value["isDefault"] = json!("yes")),
            with(&|value| value["kind"] = json!("browser")),
            with(&|value| value["name"] = json!(" ")),
            with(&|value| value["name"] = json!(format!(" {} ", "n".repeat(99)))),
            with(&|value| value["name"] = json!("a\u{0}")),
            with(&|value| value["executable"] = json!("")),
            with(&|value| value["executable"] = json!("e".repeat(4097))),
            with(&|value| value["executable"] = json!("e\u{0}")),
            with(&|value| value["args"] = json!(vec![""; 65])),
            with(&|value| value["args"] = json!(["a".repeat(4097)])),
            with(&|value| value["args"] = json!("$LOCAL")),
            with(&|value| value["id"] = json!("tool")),
            with(&|value| value["revision"] = json!("123e4567-e89b-42d3-7456-426614174000")),
            with(&|value| {
                value.as_object_mut().unwrap().remove("args");
            }),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("tools");
            std::fs::write(&path, &text).unwrap();
            let store = ExternalToolStore::new(&path);
            assert_eq!(expected(store.list().await.unwrap_err()).message, UNREADABLE, "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(names_in(root.path()), ["tools"]);
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tools");
        std::fs::write(&path, with(&|value| value["name"] = json!("  Editor\u{a0}"))).unwrap();
        assert_eq!(ExternalToolStore::new(&path).list().await.unwrap()[0].name, "Editor");
    }

    #[tokio::test]
    async fn requests_are_checked_before_anything_is_saved() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tools");
        let store = ExternalToolStore::new(&path);
        for invalid in [
            definition(ExternalToolKind::Editor, "  ", &[]),
            definition(ExternalToolKind::Editor, &format!("{}  ", "n".repeat(99)), &[]),
            ExternalToolDefinition {
                executable: String::new(),
                ..definition(ExternalToolKind::Editor, "Editor", &[])
            },
        ] {
            assert!(invalid.validate().is_err());
            assert!(!store.save(new_tool(invalid)).await.unwrap_err().is_expected());
        }
        let unidentified = ExternalToolSave {
            id: Some("tool".into()),
            ..new_tool(definition(ExternalToolKind::Editor, "Editor", &[]))
        };
        assert!(!store.save(unidentified).await.unwrap_err().is_expected());
        assert!(!path.exists());

        let parse = |value: Value| {
            serde_json::from_value::<ExternalToolSave>(value)
                .ok()
                .filter(|request| request.validate().is_ok())
        };
        let editor = definition(ExternalToolKind::Editor, "Editor", &["$LOCAL"]);
        let request = json!({ "definition": editor });
        assert_eq!(parse(request.clone()), Some(new_tool(editor.clone())));
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = request.clone();
            change(&mut value);
            value
        };
        assert_eq!(
            parse(with(&|value| value["definition"]["name"] = json!("\tEditor "))),
            Some(new_tool(editor))
        );
        for invalid in [
            with(&|value| value["id"] = json!(null)),
            with(&|value| value["id"] = json!("tool")),
            with(&|value| value["enabled"] = json!(true)),
            with(&|value| value["definition"]["isDefault"] = json!(null)),
            with(&|value| value["definition"]["id"] = json!("123e4567-e89b-42d3-a456-426614174000")),
            json!({}),
        ] {
            assert_eq!(parse(invalid.clone()), None, "{invalid}");
        }
    }
}
