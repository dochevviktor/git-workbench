//! Named workspaces: the list of tab sets a user can switch between, and the tab colours of each.
//!
//! Named workspaces refer to profile-owned tab files; no repository-supplied configuration is loaded.
//! Every edit names the revision it was made against, so two windows cannot overwrite each other.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::support::{integral_numbers, is_uuid, trim, trimmed, MAX_SAFE_INTEGER};
use crate::error::{Error, Result};
use crate::ipc::validate::{check, is_repository_id, items_between, len_between, Validate, Validation};
use crate::storage::JsonFile;
use crate::text::utf16_len;

/// The workspace every profile has and that cannot be removed.
pub const DEFAULT_WORKSPACE_ID: &str = "default";

/// `workspaceIdSchema`: `default` or a UUID.
pub fn is_workspace_id(value: &str) -> bool {
    value == DEFAULT_WORKSPACE_ID || is_uuid(value)
}

/// `workspaceNameSchema`: after trimming, 1 to 60 UTF-16 code units and no control character.
pub fn is_workspace_name(value: &str) -> bool {
    let name = trim(value);
    (1..=60).contains(&utf16_len(name)) && !name.chars().any(char::is_control)
}

/// `workspaceColorSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceColor {
    None,
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

/// The colour of each coloured tab, keyed by repository ID, in the order the colours were given.
/// It is written as a JSON object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabColors(Vec<(String, WorkspaceColor)>);

impl TabColors {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, repository_id: &str) -> Option<WorkspaceColor> {
        self.0
            .iter()
            .find(|(id, _)| id == repository_id)
            .map(|(_, color)| *color)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, WorkspaceColor)> {
        self.0.iter().map(|(id, color)| (id.as_str(), *color))
    }

    /// Sets the colour of a tab. A tab that already has one keeps its place.
    pub fn set(&mut self, repository_id: &str, color: WorkspaceColor) {
        match self.0.iter_mut().find(|(id, _)| id == repository_id) {
            Some(entry) => entry.1 = color,
            None => self.0.push((repository_id.to_owned(), color)),
        }
    }

    pub fn remove(&mut self, repository_id: &str) -> Option<WorkspaceColor> {
        let index = self.0.iter().position(|(id, _)| id == repository_id)?;
        Some(self.0.remove(index).1)
    }
}

impl Serialize for TabColors {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (id, color) in &self.0 {
            map.serialize_entry(id, color)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for TabColors {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Colors;

        impl<'de> Visitor<'de> for Colors {
            type Value = TabColors;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of tab colours")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> std::result::Result<TabColors, A::Error> {
                let mut colors = TabColors::new();
                while let Some((id, color)) = entries.next_entry::<String, WorkspaceColor>()? {
                    colors.set(&id, color);
                }
                Ok(colors)
            }
        }

        deserializer.deserialize_map(Colors)
    }
}

impl Validate for TabColors {
    fn validate(&self) -> Validation {
        check(self.0.len() <= 1000, "workspace tab colours")?;
        check(
            self.0.iter().all(|(id, _)| is_repository_id(id)),
            "workspace tab colour key",
        )
    }
}

/// `workspaceSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Workspace {
    pub id: String,
    #[serde(deserialize_with = "trimmed")]
    pub name: String,
    pub tab_colors: TabColors,
}

impl Validate for Workspace {
    fn validate(&self) -> Validation {
        check(is_workspace_id(&self.id), "workspace id")?;
        check(is_workspace_name(&self.name), "workspace name")?;
        self.tab_colors.validate()
    }
}

/// The saved document: the workspaces, the one that was active last, and the revision edits are
/// checked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedWorkspaces {
    pub version: u32,
    pub revision: u64,
    pub last_active_id: String,
    pub entries: Vec<Workspace>,
}

impl Validate for SavedWorkspaces {
    fn validate(&self) -> Validation {
        check(self.version == 1, "workspaces version")?;
        check(self.revision <= MAX_SAFE_INTEGER, "workspaces revision")?;
        check(is_workspace_id(&self.last_active_id), "last active workspace")?;
        items_between(&self.entries, 1, 20, "workspaces")?;
        self.entries.validate()?;
        let ids: HashSet<&str> = self.entries.iter().map(|entry| entry.id.as_str()).collect();
        check(
            ids.len() == self.entries.len()
                && ids.contains(DEFAULT_WORKSPACE_ID)
                && ids.contains(self.last_active_id.as_str()),
            "workspace identities",
        )
    }
}

/// `workspaceEditSchema`: one change to the list, made against `revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceEdit {
    Create {
        revision: u64,
        #[serde(deserialize_with = "trimmed")]
        name: String,
    },
    Rename {
        revision: u64,
        id: String,
        #[serde(deserialize_with = "trimmed")]
        name: String,
    },
    Remove {
        revision: u64,
        id: String,
    },
    /// Colours a tab of the workspace the requesting window shows; `none` clears the colour.
    Color {
        revision: u64,
        repository_id: String,
        color: WorkspaceColor,
    },
}

impl WorkspaceEdit {
    pub fn revision(&self) -> u64 {
        match self {
            WorkspaceEdit::Create { revision, .. }
            | WorkspaceEdit::Rename { revision, .. }
            | WorkspaceEdit::Remove { revision, .. }
            | WorkspaceEdit::Color { revision, .. } => *revision,
        }
    }
}

impl Validate for WorkspaceEdit {
    fn validate(&self) -> Validation {
        check(self.revision() <= MAX_SAFE_INTEGER, "workspace revision")?;
        match self {
            WorkspaceEdit::Create { name, .. } => check(is_workspace_name(name), "workspace name"),
            WorkspaceEdit::Rename { id, name, .. } => {
                check(is_workspace_id(id), "workspace id")?;
                check(is_workspace_name(name), "workspace name")
            }
            WorkspaceEdit::Remove { id, .. } => check(is_workspace_id(id), "workspace id"),
            WorkspaceEdit::Color { repository_id, .. } => len_between(repository_id, 1, 128, "repository id"),
        }
    }
}

/// `workspaceOpenSchema`: the workspace a window should show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceOpen {
    pub id: String,
    pub new_window: bool,
}

impl Validate for WorkspaceOpen {
    fn validate(&self) -> Validation {
        check(is_workspace_id(&self.id), "workspace id")
    }
}

pub struct NamedWorkspaces {
    file: JsonFile<SavedWorkspaces>,
}

impl NamedWorkspaces {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let file = JsonFile::new(path, || SavedWorkspaces {
            version: 1,
            revision: 0,
            last_active_id: DEFAULT_WORKSPACE_ID.to_owned(),
            entries: vec![Workspace {
                id: DEFAULT_WORKSPACE_ID.to_owned(),
                name: "Work".to_owned(),
                tab_colors: TabColors::new(),
            }],
        })
        .with_migration(integral_numbers)
        .with_validation(|value: &SavedWorkspaces| value.validate().map_err(|invalid| invalid.0.to_owned()));
        Self { file }
    }

    pub async fn read(&self) -> Result<SavedWorkspaces> {
        self.file.read().await
    }

    /// Records the workspace shown last, so the next start opens it.
    pub async fn activate(&self, id: &str) -> Result<()> {
        self.file
            .update(|value| {
                if !value.entries.iter().any(|entry| entry.id == id) {
                    return Err(Error::invalid_request("That workspace no longer exists."));
                }
                value.last_active_id = id.to_owned();
                Ok(())
            })
            .await
    }

    /// Applies one edit. `active_id` is the workspace of the requesting window and `open_ids` the
    /// workspaces any window currently shows: an open workspace is never removed.
    pub async fn edit(&self, request: WorkspaceEdit, active_id: &str, open_ids: &HashSet<String>) -> Result<()> {
        self.file
            .update(|value| {
                if request.revision() != value.revision {
                    return Err(Error::operation_failed("Workspaces changed. Reload and try again."));
                }
                if let WorkspaceEdit::Create { name, .. } | WorkspaceEdit::Rename { name, .. } = &request {
                    let renamed = match &request {
                        WorkspaceEdit::Rename { id, .. } => Some(id),
                        _ => None,
                    };
                    let wanted = name.to_lowercase();
                    if value
                        .entries
                        .iter()
                        .any(|entry| entry.name.to_lowercase() == wanted && renamed != Some(&entry.id))
                    {
                        return Err(Error::invalid_request("A workspace already has that name."));
                    }
                }
                match request {
                    WorkspaceEdit::Create { name, .. } => {
                        if value.entries.len() >= 20 {
                            return Err(Error::operation_failed("At most 20 workspaces can be saved."));
                        }
                        value.entries.push(Workspace {
                            id: uuid::Uuid::new_v4().to_string(),
                            name,
                            tab_colors: TabColors::new(),
                        });
                    }
                    WorkspaceEdit::Color {
                        repository_id, color, ..
                    } => {
                        let entry = value
                            .entries
                            .iter_mut()
                            .find(|entry| entry.id == active_id)
                            .ok_or_else(|| Error::internal("The active workspace is not saved."))?;
                        if color == WorkspaceColor::None {
                            entry.tab_colors.remove(&repository_id);
                        } else {
                            entry.tab_colors.set(&repository_id, color);
                        }
                    }
                    WorkspaceEdit::Rename { id, name, .. } => {
                        let entry = value
                            .entries
                            .iter_mut()
                            .find(|entry| entry.id == id)
                            .ok_or_else(|| Error::invalid_request("That workspace no longer exists."))?;
                        entry.name = name;
                    }
                    WorkspaceEdit::Remove { id, .. } => {
                        if !value.entries.iter().any(|entry| entry.id == id) {
                            return Err(Error::invalid_request("That workspace no longer exists."));
                        }
                        if id == DEFAULT_WORKSPACE_ID || open_ids.contains(&id) {
                            return Err(Error::operation_failed(
                                "Close the workspace window before removing it. The original workspace is retained.",
                            ));
                        }
                        value.entries.retain(|entry| entry.id != id);
                        if value.last_active_id == id {
                            value.last_active_id = DEFAULT_WORKSPACE_ID.to_owned();
                        }
                    }
                }
                value.revision = value.revision.saturating_add(1);
                // The document stores names the way the schema hands them on: trimmed.
                for entry in &mut value.entries {
                    if trim(&entry.name).len() != entry.name.len() {
                        entry.name = trim(&entry.name).to_owned();
                    }
                }
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::contract::sample;

    fn repository_id(character: char) -> String {
        format!("repo-{}", character.to_string().repeat(64))
    }

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    fn names_in(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn retains_corrupt_workspace_metadata_and_preserves_the_previous_save_after_a_failed_write() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("names");
        std::fs::write(&file, "{broken").unwrap();
        let store = NamedWorkspaces::new(&file);
        assert_eq!(store.read().await.unwrap().entries[0].name, "Work");
        let backup = names_in(root.path())
            .into_iter()
            .find(|name| name.starts_with("names.corrupt-"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(root.path().join(backup)).unwrap(), "{broken");
        std::fs::create_dir(&file).unwrap();
        let failed = store
            .edit(
                WorkspaceEdit::Create {
                    revision: 0,
                    name: "Cannot write".into(),
                },
                DEFAULT_WORKSPACE_ID,
                &none(),
            )
            .await;
        assert!(failed.is_err());
        assert_eq!(store.read().await.unwrap().entries.len(), 1);
    }

    #[tokio::test]
    async fn rejects_stale_edits_duplicate_names_and_open_removal() {
        let root = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::new(root.path().join("names"));
        let create = |name: &str, revision| WorkspaceEdit::Create {
            revision,
            name: name.into(),
        };
        store
            .edit(create("Review", 0), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        let named = store.read().await.unwrap();
        assert_eq!(named.revision, 1);
        let stale = store
            .edit(create("Stale", 0), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap_err();
        assert_eq!(
            stale.as_expected().unwrap(),
            &crate::BackendError::new(
                crate::ErrorCode::OperationFailed,
                "Workspaces changed. Reload and try again."
            )
        );
        let duplicate = store
            .edit(create("review", named.revision), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap_err();
        assert_eq!(
            duplicate.as_expected().unwrap(),
            &crate::BackendError::new(crate::ErrorCode::InvalidRequest, "A workspace already has that name.")
        );
        let id = named.entries[1].id.clone();
        assert!(is_uuid(&id));
        let remove = WorkspaceEdit::Remove {
            id: id.clone(),
            revision: named.revision,
        };
        let open = store
            .edit(remove.clone(), DEFAULT_WORKSPACE_ID, &HashSet::from([id.clone()]))
            .await
            .unwrap_err();
        assert_eq!(
            open.as_expected().unwrap(),
            &crate::BackendError::new(
                crate::ErrorCode::OperationFailed,
                "Close the workspace window before removing it. The original workspace is retained."
            )
        );
        store.activate(&id).await.unwrap();
        assert_eq!(store.read().await.unwrap().last_active_id, id);
        // Activation is not an edit: the revision the windows hold stays valid.
        store.edit(remove, DEFAULT_WORKSPACE_ID, &none()).await.unwrap();
        let after = store.read().await.unwrap();
        assert_eq!((after.revision, after.entries.len()), (2, 1));
        assert_eq!(after.last_active_id, DEFAULT_WORKSPACE_ID);
        let gone = store.activate(&id).await.unwrap_err();
        assert_eq!(
            gone.as_expected().unwrap(),
            &crate::BackendError::new(crate::ErrorCode::InvalidRequest, "That workspace no longer exists.")
        );
    }

    #[tokio::test]
    async fn the_default_workspace_stays_and_a_rename_may_keep_its_own_name() {
        let root = tempfile::tempdir().unwrap();
        let store = NamedWorkspaces::new(root.path().join("names"));
        let default_removal = store
            .edit(
                WorkspaceEdit::Remove {
                    revision: 0,
                    id: DEFAULT_WORKSPACE_ID.into(),
                },
                DEFAULT_WORKSPACE_ID,
                &none(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            default_removal.as_expected().unwrap().code,
            crate::ErrorCode::OperationFailed
        );
        let missing = uuid::Uuid::new_v4().to_string();
        for request in [
            WorkspaceEdit::Remove {
                revision: 0,
                id: missing.clone(),
            },
            WorkspaceEdit::Rename {
                revision: 0,
                id: missing,
                name: "Other".into(),
            },
        ] {
            let error = store.edit(request, DEFAULT_WORKSPACE_ID, &none()).await.unwrap_err();
            assert_eq!(
                error.as_expected().unwrap(),
                &crate::BackendError::new(crate::ErrorCode::InvalidRequest, "That workspace no longer exists.")
            );
        }
        let rename = |name: &str, revision| WorkspaceEdit::Rename {
            revision,
            id: DEFAULT_WORKSPACE_ID.into(),
            name: name.into(),
        };
        store
            .edit(rename("WORK", 0), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        // A name given with surrounding white space is saved without it.
        store
            .edit(rename("\u{feff} Daily \n", 1), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        let saved = store.read().await.unwrap();
        assert_eq!((saved.revision, saved.entries[0].name.as_str()), (2, "Daily"));
        // A name the schema refuses is an internal failure and changes nothing.
        for name in ["", "   ", "a\tb", &"n".repeat(61)] {
            let error = store
                .edit(rename(name, 2), DEFAULT_WORKSPACE_ID, &none())
                .await
                .unwrap_err();
            assert!(!error.is_expected(), "{name:?}");
        }
        assert_eq!(store.read().await.unwrap(), saved);
        for index in 0..19 {
            store
                .edit(
                    WorkspaceEdit::Create {
                        revision: 2 + index,
                        name: format!("Workspace {index}"),
                    },
                    DEFAULT_WORKSPACE_ID,
                    &none(),
                )
                .await
                .unwrap();
        }
        let full = store
            .edit(
                WorkspaceEdit::Create {
                    revision: 21,
                    name: "One more".into(),
                },
                DEFAULT_WORKSPACE_ID,
                &none(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            full.as_expected().unwrap(),
            &crate::BackendError::new(crate::ErrorCode::OperationFailed, "At most 20 workspaces can be saved.")
        );
    }

    #[tokio::test]
    async fn tab_colours_belong_to_the_active_workspace_and_persist_in_order() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("names.json");
        let store = NamedWorkspaces::new(&path);
        store
            .edit(
                WorkspaceEdit::Create {
                    revision: 0,
                    name: "Home".into(),
                },
                DEFAULT_WORKSPACE_ID,
                &none(),
            )
            .await
            .unwrap();
        let home = store.read().await.unwrap().entries[1].id.clone();
        let color = |repository: char, color, revision| WorkspaceEdit::Color {
            revision,
            repository_id: repository_id(repository),
            color,
        };
        store
            .edit(color('b', WorkspaceColor::Blue, 1), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        store
            .edit(color('a', WorkspaceColor::Red, 2), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        store
            .edit(color('a', WorkspaceColor::Green, 3), &home, &none())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                concat!(
                    "{{\n  \"version\": 1,\n  \"revision\": 4,\n  \"lastActiveId\": \"default\",\n  \"entries\": [\n",
                    "    {{\n      \"id\": \"default\",\n      \"name\": \"Work\",\n      \"tabColors\": {{\n",
                    "        \"{b}\": \"blue\",\n        \"{a}\": \"red\"\n      }}\n    }},\n",
                    "    {{\n      \"id\": \"{home}\",\n      \"name\": \"Home\",\n      \"tabColors\": {{\n",
                    "        \"{a}\": \"green\"\n      }}\n    }}\n  ]\n}}\n"
                ),
                a = repository_id('a'),
                b = repository_id('b'),
                home = home
            )
        );
        // Recolouring keeps the position; `none` removes the entry, present or not.
        store
            .edit(color('b', WorkspaceColor::Purple, 4), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap();
        store
            .edit(color('a', WorkspaceColor::None, 5), &home, &none())
            .await
            .unwrap();
        store
            .edit(color('c', WorkspaceColor::None, 6), &home, &none())
            .await
            .unwrap();
        let saved = NamedWorkspaces::new(&path).read().await.unwrap();
        assert_eq!(saved.revision, 7);
        assert_eq!(
            saved.entries[0].tab_colors.get(&repository_id('b')),
            Some(WorkspaceColor::Purple)
        );
        assert_eq!(saved.entries[0].tab_colors.len(), 2);
        assert!(saved.entries[1].tab_colors.is_empty());
        for entry in &saved.entries {
            sample("workspaceSchema", entry);
        }
        // A key that is not a repository ID cannot be saved, and an unknown active workspace is a
        // broken invariant rather than a request error.
        let invalid = WorkspaceEdit::Color {
            revision: 7,
            repository_id: "not-a-repository".into(),
            color: WorkspaceColor::Red,
        };
        assert!(!store
            .edit(invalid.clone(), DEFAULT_WORKSPACE_ID, &none())
            .await
            .unwrap_err()
            .is_expected());
        assert!(!store.edit(invalid, "absent", &none()).await.unwrap_err().is_expected());
        assert_eq!(store.read().await.unwrap().revision, 7);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let valid = json!({
            "version": 1,
            "revision": 3,
            "lastActiveId": id,
            "entries": [
                { "id": "default", "name": "  Work\n", "tabColors": { repository_id('b'): "none", repository_id('a'): "red" } },
                { "id": id, "name": "Home", "tabColors": {} }
            ]
        });
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut value = valid.clone();
            change(&mut value);
            value.to_string()
        };
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("names");
        std::fs::write(&path, valid.to_string()).unwrap();
        let saved = NamedWorkspaces::new(&path).read().await.unwrap();
        assert_eq!(saved.entries[0].name, "Work");
        assert_eq!(
            saved.entries[0].tab_colors.get(&repository_id('b')),
            Some(WorkspaceColor::None)
        );
        assert_eq!((saved.revision, saved.last_active_id.as_str()), (3, id));
        assert_eq!(names_in(root.path()), ["names"]);

        let accepted = [
            with(&|value| value["revision"] = json!(9_007_199_254_740_991_u64)),
            r#"{"version":1.0,"revision":2e0,"lastActiveId":"default","entries":[{"id":"default","name":"Work","tabColors":{}}]}"#.to_owned(),
            with(&|value| value["entries"][1]["name"] = json!(format!(" {} ", "n".repeat(60)))),
            with(&|value| value["entries"][1]["id"] = json!(id.to_uppercase())).replace(&format!("\"lastActiveId\":\"{id}\""), "\"lastActiveId\":\"default\""),
        ];
        let rejected = [
            with(&|value| value["version"] = json!(2)),
            with(&|value| value["revision"] = json!(-1)),
            with(&|value| value["revision"] = json!(1.5)),
            with(&|value| value["revision"] = json!(9_007_199_254_740_992_u64)),
            with(&|value| value["lastActiveId"] = json!("123e4567-e89b-42d3-a456-426614174001")),
            with(&|value| value["lastActiveId"] = json!("../other")),
            with(&|value| value["entries"] = json!([])),
            with(&|value| value["entries"][0]["id"] = json!(id)),
            with(&|value| value["entries"][1]["id"] = json!("00000000-0000-0000-0000-000000000001")),
            with(&|value| value["entries"][1]["name"] = json!("   ")),
            with(&|value| value["entries"][1]["name"] = json!("a\u{7}b")),
            with(&|value| value["entries"][1]["name"] = json!("n".repeat(61))),
            with(&|value| value["entries"][1]["tabColors"] = json!({ "repo-1": "red" })),
            with(&|value| value["entries"][1]["tabColors"] = json!({ repository_id('a'): "pink" })),
            with(&|value| value["entries"][1]["tabColors"] = json!([])),
            with(&|value| value["entries"][1]["open"] = json!(true)),
            with(&|value| {
                value.as_object_mut().unwrap().remove("revision");
            }),
        ];
        for (texts, expected) in [(&accepted[..], true), (&rejected[..], false)] {
            for text in texts {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("names");
                std::fs::write(&path, text).unwrap();
                let saved = NamedWorkspaces::new(&path).read().await.unwrap();
                let kept = names_in(root.path());
                if expected {
                    assert_eq!(kept, ["names"], "{text}");
                } else {
                    assert_eq!(kept.len(), 1, "{text}");
                    assert!(kept[0].starts_with("names.corrupt-"), "{text}");
                    assert_eq!(saved.entries.len(), 1, "{text}");
                }
            }
        }
        let many: serde_json::Map<String, serde_json::Value> = (0..1001)
            .map(|index| (format!("repo-{index:064x}"), json!("blue")))
            .collect();
        let colors: TabColors = serde_json::from_value(json!(many)).unwrap();
        assert!(colors.validate().is_err());
    }

    #[test]
    fn requests_follow_the_contract() {
        let id = uuid::Uuid::new_v4().to_string();
        let requests = [
            json!({ "kind": "create", "revision": 0, "name": "Home" }),
            json!({ "kind": "rename", "revision": 1, "id": id, "name": "Review" }),
            json!({ "kind": "remove", "revision": 2, "id": id }),
            json!({ "kind": "color", "revision": 3, "repositoryId": repository_id('a'), "color": "none" }),
        ];
        for request in requests {
            let edit: WorkspaceEdit = serde_json::from_value(request.clone()).unwrap();
            assert!(edit.validate().is_ok(), "{request}");
            assert_eq!(sample("workspaceEditSchema", &edit), request);
        }
        let trimmed: WorkspaceEdit =
            serde_json::from_value(json!({ "kind": "create", "revision": 0, "name": "  Home  " })).unwrap();
        assert_eq!(
            trimmed,
            WorkspaceEdit::Create {
                revision: 0,
                name: "Home".into()
            }
        );
        for invalid in [
            json!({ "kind": "create", "revision": 0, "name": "Home", "id": id }),
            json!({ "kind": "create", "revision": -1, "name": "Home" }),
            json!({ "kind": "create", "revision": 0 }),
            json!({ "kind": "color", "revision": 0, "repositoryId": "x", "color": "pink" }),
            json!({ "kind": "open", "revision": 0 }),
        ] {
            assert!(
                serde_json::from_value::<WorkspaceEdit>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
        for invalid in [
            json!({ "kind": "create", "revision": 0, "name": "" }),
            json!({ "kind": "create", "revision": 0, "name": " \t " }),
            json!({ "kind": "rename", "revision": 0, "id": "../arbitrary", "name": "x" }),
            json!({ "kind": "remove", "revision": 0, "id": "" }),
            json!({ "kind": "color", "revision": 0, "repositoryId": "", "color": "red" }),
            json!({ "kind": "color", "revision": 0, "repositoryId": "r".repeat(129), "color": "red" }),
        ] {
            let edit: WorkspaceEdit = serde_json::from_value(invalid.clone()).unwrap();
            assert!(edit.validate().is_err(), "{invalid}");
        }
        let open: WorkspaceOpen = serde_json::from_value(json!({ "id": "default", "newWindow": true })).unwrap();
        assert!(open.validate().is_ok());
        sample("workspaceOpenSchema", &open);
        let arbitrary: WorkspaceOpen =
            serde_json::from_value(json!({ "id": "../arbitrary", "newWindow": true })).unwrap();
        assert!(arbitrary.validate().is_err());
        for color in [
            WorkspaceColor::None,
            WorkspaceColor::Red,
            WorkspaceColor::Orange,
            WorkspaceColor::Yellow,
            WorkspaceColor::Green,
            WorkspaceColor::Blue,
            WorkspaceColor::Purple,
        ] {
            sample("workspaceColorSchema", &color);
        }
    }
}
