//! The repository manager's saved configuration: source directories, logical folders and the
//! display name and folder of each listed repository.
//!
//! Logical folders and display names never rename or write a repository on disk.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::support::{integral_numbers, is_absolute_path, path_key, trim, trimmed};
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{
    check, is_manager_repository_id, is_repository_id, is_repository_path, is_source_directory_id, is_uuid, max_items,
    max_len, Validate, Validation,
};
use crate::storage::JsonFile;
use crate::text::contract_len;

/// The most folders a configuration holds.
const MAX_GROUPS: usize = 200;
/// The most repositories a configuration lists.
const MAX_REPOSITORIES: usize = 5_000;

/// A saved path: 1 to 32,768 code points, absolute, no NUL.
fn is_saved_path(path: &str) -> bool {
    is_repository_path(path) && is_absolute_path(path)
}

/// A folder name: after trimming, 1 to 100 code points.
fn is_group_name(name: &str) -> bool {
    (1..=100).contains(&contract_len(trim(name)))
}

/// A directory that is scanned for repositories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDirectoryRecord {
    pub id: String,
    pub path: String,
}

impl Validate for SourceDirectoryRecord {
    fn validate(&self) -> Validation {
        check(is_source_directory_id(&self.id), "source directory id")?;
        check(is_saved_path(&self.path), "source directory path")
    }
}

/// `repositoryGroupSchema`: a logical folder. `parent_id` is `None` at the top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryGroup {
    pub id: String,
    #[serde(deserialize_with = "trimmed")]
    pub name: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub parent_id: Option<String>,
}

impl Validate for RepositoryGroup {
    fn validate(&self) -> Validation {
        check(is_uuid(&self.id), "folder id")?;
        check(is_group_name(&self.name), "folder name")?;
        check(self.parent_id.as_deref().is_none_or(is_uuid), "folder parent")
    }
}

/// A listed repository. An empty `name` means the directory name is shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedRepository {
    pub path: String,
    pub name: String,
    #[serde(deserialize_with = "strict::nullable")]
    pub group_id: Option<String>,
}

impl Validate for ManagedRepository {
    fn validate(&self) -> Validation {
        check(is_saved_path(&self.path), "listed repository path")?;
        max_len(&self.name, 512, "listed repository name")?;
        check(self.group_id.as_deref().is_none_or(is_uuid), "listed repository folder")
    }
}

/// The saved document, version 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryManagerConfiguration {
    pub version: u32,
    pub source_directories: Vec<SourceDirectoryRecord>,
    #[serde(deserialize_with = "strict::nullable")]
    pub default_source_id: Option<String>,
    pub groups: Vec<RepositoryGroup>,
    pub repositories: Vec<ManagedRepository>,
}

impl RepositoryManagerConfiguration {
    fn empty() -> Self {
        Self {
            version: 2,
            source_directories: Vec::new(),
            default_source_id: None,
            groups: Vec::new(),
            repositories: Vec::new(),
        }
    }

    fn has_group(&self, id: &str) -> bool {
        self.groups.iter().any(|group| group.id == id)
    }
}

impl Validate for RepositoryManagerConfiguration {
    fn validate(&self) -> Validation {
        check(self.version == 2, "repository manager version")?;
        max_items(&self.source_directories, 20, "source directories")?;
        self.source_directories.validate()?;
        check(
            self.default_source_id.as_deref().is_none_or(is_source_directory_id),
            "default source directory",
        )?;
        max_items(&self.groups, MAX_GROUPS, "folders")?;
        self.groups.validate()?;
        max_items(&self.repositories, MAX_REPOSITORIES, "listed repositories")?;
        self.repositories.validate()?;

        const HIERARCHY: &str = "Invalid repository folder hierarchy.";
        let groups: HashMap<&str, &RepositoryGroup> =
            self.groups.iter().map(|group| (group.id.as_str(), group)).collect();
        check(groups.len() == self.groups.len(), HIERARCHY)?;
        // Every chain of parents ends at the top level without passing a folder twice.
        for group in &self.groups {
            let mut seen = HashSet::from([group.id.as_str()]);
            let mut parent = group.parent_id.as_deref();
            while let Some(id) = parent {
                check(seen.insert(id), HIERARCHY)?;
                parent = match groups.get(id) {
                    Some(next) => next.parent_id.as_deref(),
                    None => return Err(crate::ipc::validate::Invalid(HIERARCHY)),
                };
            }
        }
        check(
            self.repositories
                .iter()
                .all(|repository| repository.group_id.as_deref().is_none_or(|id| groups.contains_key(id))),
            HIERARCHY,
        )?;
        check(
            self.default_source_id
                .as_deref()
                .is_none_or(|id| self.source_directories.iter().any(|source| source.id == id)),
            HIERARCHY,
        )
    }
}

/// The version 1 document, which held only the source directories.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyConfiguration {
    version: u32,
    source_directories: Vec<SourceDirectoryRecord>,
}

fn migrate(value: Value) -> Value {
    let value = integral_numbers(value);
    let legacy = serde_json::from_value::<LegacyConfiguration>(value.clone())
        .ok()
        .filter(|legacy| {
            legacy.version == 1 && legacy.source_directories.len() <= 20 && legacy.source_directories.validate().is_ok()
        });
    match legacy {
        Some(legacy) => serde_json::to_value(RepositoryManagerConfiguration {
            source_directories: legacy.source_directories,
            ..RepositoryManagerConfiguration::empty()
        })
        .unwrap_or(value),
        None => value,
    }
}

/// `repositoryManagerLocationSchema`: how the renderer names a repository in the manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RepositoryManagerLocation {
    Recent { id: String },
    ManagerRepository { id: String },
}

impl Validate for RepositoryManagerLocation {
    fn validate(&self) -> Validation {
        match self {
            RepositoryManagerLocation::Recent { id } => check(is_repository_id(id), "recent repository id"),
            RepositoryManagerLocation::ManagerRepository { id } => {
                check(is_manager_repository_id(id), "manager repository id")
            }
        }
    }
}

/// `repositoryManagerActionSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RepositoryManagerAction {
    /// Handled by the repository service, which resolves the path first; the store refuses it.
    AddSource {
        path: String,
    },
    AddGroup {
        #[serde(deserialize_with = "trimmed")]
        name: String,
        #[serde(deserialize_with = "strict::nullable")]
        parent_id: Option<String>,
    },
    RenameGroup {
        id: String,
        #[serde(deserialize_with = "trimmed")]
        name: String,
    },
    MoveGroup {
        id: String,
        #[serde(deserialize_with = "strict::nullable")]
        parent_id: Option<String>,
    },
    RemoveGroup {
        id: String,
    },
    /// Sets the display name and folder of one repository. The repository service turns
    /// `location` into the path it passes to [`RepositoryManagerStore::edit`].
    EditRepository {
        location: RepositoryManagerLocation,
        #[serde(deserialize_with = "trimmed")]
        name: String,
        #[serde(deserialize_with = "strict::nullable")]
        group_id: Option<String>,
    },
    SetDefaultSource {
        #[serde(deserialize_with = "strict::nullable")]
        id: Option<String>,
    },
}

impl Validate for RepositoryManagerAction {
    fn validate(&self) -> Validation {
        let group = |id: &Option<String>| check(id.as_deref().is_none_or(is_uuid), "folder id");
        match self {
            RepositoryManagerAction::AddSource { path } => check(is_repository_path(path), "source directory path"),
            RepositoryManagerAction::AddGroup { name, parent_id } => {
                check(is_group_name(name), "folder name")?;
                group(parent_id)
            }
            RepositoryManagerAction::RenameGroup { id, name } => {
                check(is_uuid(id), "folder id")?;
                check(is_group_name(name), "folder name")
            }
            RepositoryManagerAction::MoveGroup { id, parent_id } => {
                check(is_uuid(id), "folder id")?;
                group(parent_id)
            }
            RepositoryManagerAction::RemoveGroup { id } => check(is_uuid(id), "folder id"),
            RepositoryManagerAction::EditRepository {
                location,
                name,
                group_id,
            } => {
                location.validate()?;
                max_len(trim(name), 512, "repository name")?;
                group(group_id)
            }
            RepositoryManagerAction::SetDefaultSource { id } => {
                check(id.as_deref().is_none_or(is_source_directory_id), "source directory id")
            }
        }
    }
}

pub struct RepositoryManagerStoreOptions {
    pub file_path: PathBuf,
    /// How many source directories may be added. 10 when `None`.
    pub max_source_directories: Option<usize>,
}

pub struct RepositoryManagerStore {
    file: JsonFile<RepositoryManagerConfiguration>,
    max_source_directories: usize,
}

fn same_path(left: &str, right: &str) -> bool {
    path_key(left) == path_key(right)
}

/// A folder the request names must still be listed. A request without a folder passes.
fn require_group(value: &RepositoryManagerConfiguration, id: Option<&str>) -> Result<()> {
    match id {
        Some(id) if !id.is_empty() && !value.has_group(id) => {
            Err(Error::invalid_request("That folder is no longer listed."))
        }
        _ => Ok(()),
    }
}

fn group_mut<'a>(value: &'a mut RepositoryManagerConfiguration, id: &str) -> Result<&'a mut RepositoryGroup> {
    value
        .groups
        .iter_mut()
        .find(|group| group.id == id)
        .ok_or_else(|| Error::internal("The folder is not listed."))
}

impl RepositoryManagerStore {
    pub fn new(options: RepositoryManagerStoreOptions) -> Self {
        let file = JsonFile::new(options.file_path, RepositoryManagerConfiguration::empty)
            .with_migration(migrate)
            .with_validation(|value: &RepositoryManagerConfiguration| {
                value.validate().map_err(|invalid| invalid.0.to_owned())
            });
        Self {
            file,
            max_source_directories: options.max_source_directories.unwrap_or(10),
        }
    }

    /// Saves a change. Folder names are stored the way the schema hands them on: trimmed.
    async fn update<R>(&self, change: impl FnOnce(&mut RepositoryManagerConfiguration) -> Result<R>) -> Result<R> {
        self.file
            .update(|value| {
                let outcome = change(value)?;
                for group in &mut value.groups {
                    if trim(&group.name).len() != group.name.len() {
                        group.name = trim(&group.name).to_owned();
                    }
                }
                Ok(outcome)
            })
            .await
    }

    pub async fn configuration(&self) -> Result<RepositoryManagerConfiguration> {
        self.file.read().await
    }

    pub async fn list(&self) -> Result<Vec<SourceDirectoryRecord>> {
        Ok(self.file.read().await?.source_directories)
    }

    /// Adds a source directory in front of the others. A path that is already listed is left as
    /// it is, and the first directory added becomes the default.
    pub async fn add(&self, entry: SourceDirectoryRecord) -> Result<()> {
        let limit = self.max_source_directories;
        self.update(move |value| {
            if value
                .source_directories
                .iter()
                .any(|source| same_path(&source.path, &entry.path))
            {
                return Ok(());
            }
            if value.source_directories.len() >= limit {
                return Err(Error::operation_failed(
                    "Remove a source directory before adding another.",
                ));
            }
            if value.default_source_id.is_none() {
                value.default_source_id = Some(entry.id.clone());
            }
            value.source_directories.insert(0, entry);
            Ok(())
        })
        .await
    }

    /// Returns whether a source directory was listed under `id`. When the default is removed the
    /// first remaining directory takes its place.
    pub async fn remove(&self, id: &str) -> Result<bool> {
        self.update(|value| {
            let removed = value.source_directories.iter().any(|entry| entry.id == id);
            value.source_directories.retain(|entry| entry.id != id);
            if value.default_source_id.as_deref() == Some(id) {
                value.default_source_id = value.source_directories.first().map(|entry| entry.id.clone());
            }
            Ok(removed)
        })
        .await
    }

    /// Lists a repository that was opened, unless it is listed already or the list is full.
    pub async fn remember(&self, path: &str) -> Result<()> {
        let current = self.file.read().await?;
        if current.repositories.iter().any(|entry| same_path(&entry.path, path)) {
            return Ok(());
        }
        self.update(|value| {
            if value.repositories.iter().any(|entry| same_path(&entry.path, path)) {
                return Ok(());
            }
            if value.repositories.len() < MAX_REPOSITORIES {
                value.repositories.push(ManagedRepository {
                    path: path.to_owned(),
                    name: String::new(),
                    group_id: None,
                });
            }
            Ok(())
        })
        .await
    }

    /// Moves the display name and folder of the repository saved at `old_path` to `path`.
    pub async fn relocate(&self, old_path: &str, path: &str) -> Result<()> {
        self.update(|value| {
            let old = value.repositories.iter().find(|entry| entry.path == old_path).cloned();
            value
                .repositories
                .retain(|entry| entry.path != old_path && entry.path != path);
            value.repositories.push(match old {
                Some(old) => ManagedRepository {
                    path: path.to_owned(),
                    ..old
                },
                None => ManagedRepository {
                    path: path.to_owned(),
                    name: String::new(),
                    group_id: None,
                },
            });
            Ok(())
        })
        .await
    }

    /// Applies one manager action. `path` is the resolved repository of an `edit-repository`
    /// action.
    pub async fn edit(&self, action: RepositoryManagerAction, path: Option<&str>) -> Result<()> {
        self.update(|value| {
            match action {
                RepositoryManagerAction::AddSource { .. } => {
                    return Err(Error::invalid_request(
                        "Source paths must be resolved by the repository service.",
                    ));
                }
                RepositoryManagerAction::AddGroup { name, parent_id } => {
                    require_group(value, parent_id.as_deref())?;
                    if value.groups.len() >= MAX_GROUPS {
                        return Err(Error::operation_failed("The folder limit has been reached."));
                    }
                    value.groups.push(RepositoryGroup {
                        id: uuid::Uuid::new_v4().to_string(),
                        name,
                        parent_id,
                    });
                }
                RepositoryManagerAction::RenameGroup { id, name } => {
                    require_group(value, Some(&id))?;
                    group_mut(value, &id)?.name = name;
                }
                RepositoryManagerAction::MoveGroup { id, parent_id } => {
                    require_group(value, Some(&id))?;
                    require_group(value, parent_id.as_deref())?;
                    let mut parent = parent_id.clone().filter(|parent| !parent.is_empty());
                    // A saved hierarchy has no cycles, so the walk ends within one step per folder.
                    let mut steps = 0;
                    while let Some(current) = parent {
                        if current == id {
                            return Err(Error::invalid_request("A folder cannot contain itself."));
                        }
                        steps += 1;
                        if steps > value.groups.len() {
                            return Err(Error::internal("The folder hierarchy has a cycle."));
                        }
                        parent = group_mut(value, &current)?
                            .parent_id
                            .clone()
                            .filter(|parent| !parent.is_empty());
                    }
                    group_mut(value, &id)?.parent_id = parent_id;
                }
                RepositoryManagerAction::RemoveGroup { id } => {
                    require_group(value, Some(&id))?;
                    let parent = group_mut(value, &id)?.parent_id.clone();
                    value.groups.retain(|group| group.id != id);
                    // What the folder held moves up to the folder that held it.
                    for group in &mut value.groups {
                        if group.parent_id.as_deref() == Some(id.as_str()) {
                            group.parent_id = parent.clone();
                        }
                    }
                    for repository in &mut value.repositories {
                        if repository.group_id.as_deref() == Some(id.as_str()) {
                            repository.group_id = parent.clone();
                        }
                    }
                }
                RepositoryManagerAction::EditRepository { name, group_id, .. } => {
                    require_group(value, group_id.as_deref())?;
                    let Some(path) = path.filter(|path| !path.is_empty()) else {
                        return Err(Error::invalid_request("Select a listed repository."));
                    };
                    match value.repositories.iter_mut().find(|entry| same_path(&entry.path, path)) {
                        Some(entry) => {
                            entry.name = name;
                            entry.group_id = group_id;
                        }
                        None => value.repositories.push(ManagedRepository {
                            path: path.to_owned(),
                            name,
                            group_id,
                        }),
                    }
                }
                RepositoryManagerAction::SetDefaultSource { id } => {
                    if let Some(id) = id.as_deref().filter(|id| !id.is_empty()) {
                        if !value.source_directories.iter().any(|source| source.id == id) {
                            return Err(Error::invalid_request("That source directory is no longer listed."));
                        }
                    }
                    value.default_source_id = id;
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
    use crate::{BackendError, ErrorCode};

    fn source(character: char, path: &str) -> SourceDirectoryRecord {
        SourceDirectoryRecord {
            id: format!("source-{}", character.to_string().repeat(64)),
            path: path.to_owned(),
        }
    }

    fn store(path: impl Into<PathBuf>) -> RepositoryManagerStore {
        RepositoryManagerStore::new(RepositoryManagerStoreOptions {
            file_path: path.into(),
            max_source_directories: None,
        })
    }

    fn names_in(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn add_group(name: &str, parent: Option<&str>) -> RepositoryManagerAction {
        RepositoryManagerAction::AddGroup {
            name: name.into(),
            parent_id: parent.map(str::to_owned),
        }
    }

    fn edit_repository(name: &str, group: Option<&str>) -> RepositoryManagerAction {
        RepositoryManagerAction::EditRepository {
            location: RepositoryManagerLocation::Recent {
                id: format!("repo-{}", "a".repeat(64)),
            },
            name: name.into(),
            group_id: group.map(str::to_owned),
        }
    }

    fn expected(error: Error) -> BackendError {
        error.as_expected().cloned().expect("an expected failure")
    }

    #[tokio::test]
    async fn migrates_source_settings() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("manager.json");
        let source = source('a', &root.path().to_string_lossy());
        std::fs::write(
            &path,
            json!({ "version": 1, "sourceDirectories": [source] }).to_string(),
        )
        .unwrap();
        let manager = store(&path);
        assert_eq!(manager.list().await.unwrap(), std::slice::from_ref(&source));
        manager.edit(add_group("Work", None), None).await.unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], json!(2));
        assert_eq!(saved["sourceDirectories"], json!([source]));
        // The older document did not choose a default, and the migration does not choose one.
        assert_eq!(saved["defaultSourceId"], Value::Null);
        assert_eq!(saved["groups"][0]["name"], json!("Work"));
        assert_eq!(names_in(root.path()), ["manager.json"]);
    }

    #[tokio::test]
    async fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("manager.json");
        let manager = store(&path);
        assert_eq!(
            manager.configuration().await.unwrap(),
            RepositoryManagerConfiguration::empty()
        );
        manager.add(source('a', "/src")).await.unwrap();
        manager.edit(add_group("Work", None), None).await.unwrap();
        manager.remember("/src/repo").await.unwrap();
        let group = manager.configuration().await.unwrap().groups[0].id.clone();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                concat!(
                    "{{\n  \"version\": 2,\n  \"sourceDirectories\": [\n    {{\n      \"id\": \"{source}\",\n",
                    "      \"path\": \"/src\"\n    }}\n  ],\n  \"defaultSourceId\": \"{source}\",\n  \"groups\": [\n",
                    "    {{\n      \"id\": \"{group}\",\n      \"name\": \"Work\",\n      \"parentId\": null\n    }}\n  ],\n",
                    "  \"repositories\": [\n    {{\n      \"path\": \"/src/repo\",\n      \"name\": \"\",\n",
                    "      \"groupId\": null\n    }}\n  ]\n}}\n"
                ),
                source = source('a', "/src").id,
                group = group
            )
        );
    }

    #[tokio::test]
    async fn source_directories_are_bounded_unique_and_keep_a_default() {
        let root = tempfile::tempdir().unwrap();
        let manager = RepositoryManagerStore::new(RepositoryManagerStoreOptions {
            file_path: root.path().join("manager.json"),
            max_source_directories: Some(2),
        });
        manager.add(source('a', "/one")).await.unwrap();
        manager.add(source('b', "/two")).await.unwrap();
        // A listed path is kept as it is, whatever identity the request carries.
        manager.add(source('c', "/one")).await.unwrap();
        let full = manager.add(source('c', "/three")).await.unwrap_err();
        assert_eq!(
            expected(full),
            BackendError::new(
                ErrorCode::OperationFailed,
                "Remove a source directory before adding another."
            )
        );
        let saved = manager.configuration().await.unwrap();
        assert_eq!(saved.source_directories, [source('b', "/two"), source('a', "/one")]);
        assert_eq!(saved.default_source_id, Some(source('a', "/one").id));

        let stale = manager
            .edit(
                RepositoryManagerAction::SetDefaultSource {
                    id: Some(source('c', "/x").id),
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            expected(stale),
            BackendError::new(ErrorCode::InvalidRequest, "That source directory is no longer listed.")
        );
        manager
            .edit(RepositoryManagerAction::SetDefaultSource { id: None }, None)
            .await
            .unwrap();
        assert_eq!(manager.configuration().await.unwrap().default_source_id, None);
        manager
            .edit(
                RepositoryManagerAction::SetDefaultSource {
                    id: Some(source('a', "/one").id),
                },
                None,
            )
            .await
            .unwrap();
        assert!(!manager.remove(&source('c', "/x").id).await.unwrap());
        assert!(manager.remove(&source('a', "/one").id).await.unwrap());
        let saved = manager.configuration().await.unwrap();
        assert_eq!(saved.default_source_id, Some(source('b', "/two").id));
        assert!(manager.remove(&source('b', "/two").id).await.unwrap());
        assert_eq!(manager.configuration().await.unwrap().default_source_id, None);
        assert_eq!(manager.list().await.unwrap(), Vec::new());
        let refused = manager
            .edit(RepositoryManagerAction::AddSource { path: "/four".into() }, None)
            .await
            .unwrap_err();
        assert_eq!(
            expected(refused),
            BackendError::new(
                ErrorCode::InvalidRequest,
                "Source paths must be resolved by the repository service."
            )
        );
    }

    #[tokio::test]
    async fn persists_logical_folders_and_aliases_and_keeps_the_hierarchy_acyclic() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("manager.json");
        let manager = store(&path);
        manager.edit(add_group("Work", None), None).await.unwrap();
        let group = manager.configuration().await.unwrap().groups[0].clone();
        manager
            .edit(add_group("  Clients\n", Some(&group.id)), None)
            .await
            .unwrap();
        let child = manager.configuration().await.unwrap().groups[1].clone();
        assert_eq!(
            (child.name.as_str(), child.parent_id.as_deref()),
            ("Clients", Some(group.id.as_str()))
        );
        manager.remember("/repositories/project").await.unwrap();
        manager
            .edit(
                edit_repository("Workbench", Some(&child.id)),
                Some("/repositories/project"),
            )
            .await
            .unwrap();
        manager
            .edit(edit_repository("Other", None), Some("/repositories/other"))
            .await
            .unwrap();
        let cycle = manager
            .edit(
                RepositoryManagerAction::MoveGroup {
                    id: group.id.clone(),
                    parent_id: Some(child.id.clone()),
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            expected(cycle),
            BackendError::new(ErrorCode::InvalidRequest, "A folder cannot contain itself.")
        );
        let itself = manager
            .edit(
                RepositoryManagerAction::MoveGroup {
                    id: group.id.clone(),
                    parent_id: Some(group.id.clone()),
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(expected(itself).code, ErrorCode::InvalidRequest);
        manager
            .edit(
                RepositoryManagerAction::RenameGroup {
                    id: child.id.clone(),
                    name: "Projects".into(),
                },
                None,
            )
            .await
            .unwrap();
        let unlisted = uuid::Uuid::new_v4().to_string();
        for action in [
            add_group("Lost", Some(&unlisted)),
            RepositoryManagerAction::RenameGroup {
                id: unlisted.clone(),
                name: "Lost".into(),
            },
            RepositoryManagerAction::MoveGroup {
                id: unlisted.clone(),
                parent_id: None,
            },
            RepositoryManagerAction::MoveGroup {
                id: child.id.clone(),
                parent_id: Some(unlisted.clone()),
            },
            RepositoryManagerAction::RemoveGroup { id: unlisted.clone() },
            edit_repository("Lost", Some(&unlisted)),
        ] {
            let error = manager.edit(action, Some("/repositories/project")).await.unwrap_err();
            assert_eq!(
                expected(error),
                BackendError::new(ErrorCode::InvalidRequest, "That folder is no longer listed.")
            );
        }
        for path in [None, Some("")] {
            let unresolved = manager.edit(edit_repository("Name", None), path).await.unwrap_err();
            assert_eq!(
                expected(unresolved),
                BackendError::new(ErrorCode::InvalidRequest, "Select a listed repository.")
            );
        }

        let restored = store(&path);
        let saved = restored.configuration().await.unwrap();
        assert_eq!(saved.groups[1].name, "Projects");
        assert_eq!(
            saved.repositories,
            [
                ManagedRepository {
                    path: "/repositories/project".into(),
                    name: "Workbench".into(),
                    group_id: Some(child.id.clone())
                },
                ManagedRepository {
                    path: "/repositories/other".into(),
                    name: "Other".into(),
                    group_id: None
                },
            ]
        );
        for group in &saved.groups {
            sample("repositoryGroupSchema", group);
        }
        // A third level, so removing the middle folder has both folders and repositories to move up.
        restored
            .edit(add_group("Archive", Some(&child.id)), None)
            .await
            .unwrap();
        restored
            .edit(RepositoryManagerAction::RemoveGroup { id: child.id.clone() }, None)
            .await
            .unwrap();
        let saved = restored.configuration().await.unwrap();
        assert_eq!(saved.groups.len(), 2);
        assert_eq!(saved.groups[1].parent_id.as_deref(), Some(group.id.as_str()));
        assert_eq!(saved.repositories[0].group_id.as_deref(), Some(group.id.as_str()));
        restored
            .edit(
                RepositoryManagerAction::MoveGroup {
                    id: saved.groups[1].id.clone(),
                    parent_id: None,
                },
                None,
            )
            .await
            .unwrap();
        restored
            .edit(RepositoryManagerAction::RemoveGroup { id: group.id.clone() }, None)
            .await
            .unwrap();
        let saved = restored.configuration().await.unwrap();
        assert_eq!(saved.groups.len(), 1);
        assert_eq!(
            (
                saved.groups[0].parent_id.as_ref(),
                saved.repositories[0].group_id.as_ref()
            ),
            (None, None)
        );
    }

    #[tokio::test]
    async fn remembers_each_repository_once_and_relocates_the_exact_saved_entry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("manager.json");
        let manager = store(&path);
        manager.remember("/a").await.unwrap();
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        // A listed repository is not written again.
        manager.remember("/a").await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);
        manager.remember("/b").await.unwrap();
        manager.edit(add_group("Work", None), None).await.unwrap();
        let group = manager.configuration().await.unwrap().groups[0].id.clone();
        manager
            .edit(edit_repository("Alias", Some(&group)), Some("/a"))
            .await
            .unwrap();
        // The alias and folder follow the repository, and an entry at the new path is replaced.
        manager.relocate("/a", "/b").await.unwrap();
        assert_eq!(
            manager.configuration().await.unwrap().repositories,
            [ManagedRepository {
                path: "/b".into(),
                name: "Alias".into(),
                group_id: Some(group)
            }]
        );
        manager.relocate("/unknown", "/c").await.unwrap();
        let repositories = manager.configuration().await.unwrap().repositories;
        assert_eq!(repositories.len(), 2);
        assert_eq!(
            repositories[1],
            ManagedRepository {
                path: "/c".into(),
                name: String::new(),
                group_id: None
            }
        );
        // Relative paths cannot be saved.
        assert!(!manager.remember("relative").await.unwrap_err().is_expected());
        assert_eq!(manager.configuration().await.unwrap().repositories.len(), 2);
    }

    #[tokio::test]
    async fn folders_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("manager.json");
        let groups: Vec<_> = (0..200)
            .map(|index| json!({ "id": uuid::Uuid::new_v4().to_string(), "name": format!("Folder {index}"), "parentId": null }))
            .collect();
        std::fs::write(
            &path,
            json!({ "version": 2, "sourceDirectories": [], "defaultSourceId": null, "groups": groups, "repositories": [] })
                .to_string(),
        )
        .unwrap();
        let manager = store(&path);
        let full = manager.edit(add_group("One more", None), None).await.unwrap_err();
        assert_eq!(
            expected(full),
            BackendError::new(ErrorCode::OperationFailed, "The folder limit has been reached.")
        );
        assert_eq!(manager.configuration().await.unwrap().groups.len(), 200);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let one = "123e4567-e89b-42d3-a456-426614174001";
        let two = "123e4567-e89b-42d3-a456-426614174002";
        let source = source('a', "/src");
        let valid = json!({
            "version": 2,
            "sourceDirectories": [source],
            "defaultSourceId": source.id,
            "groups": [
                { "id": one, "name": " Work ", "parentId": null },
                { "id": two, "name": "Clients", "parentId": one }
            ],
            "repositories": [{ "path": "/src/repo", "name": "", "groupId": two }]
        });
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = valid.clone();
            change(&mut value);
            value.to_string()
        };
        let legacy = |sources: Value| json!({ "version": 1, "sourceDirectories": sources }).to_string();
        let accepted = [
            valid.to_string(),
            with(&|value| value["version"] = json!(2.0)),
            with(&|value| value["repositories"][0]["name"] = json!(" padded ")),
            with(&|value| value["repositories"][0]["name"] = json!("n".repeat(512))),
            with(&|value| value["groups"][0]["name"] = json!(format!(" {} ", "n".repeat(100)))),
            legacy(json!([])),
            legacy(json!([source])),
            r#"{"version":1.0,"sourceDirectories":[]}"#.to_owned(),
        ];
        let twenty_one: Vec<_> = (0..21)
            .map(|index| json!({ "id": format!("source-{index:064x}"), "path": format!("/s/{index}") }))
            .collect();
        let rejected = [
            "{broken".to_owned(),
            with(&|value| value["version"] = json!(1)),
            with(&|value| value["version"] = json!(3)),
            with(&|value| value["extra"] = json!(true)),
            with(&|value| value["sourceDirectories"][0]["path"] = json!("relative")),
            with(&|value| value["sourceDirectories"][0]["id"] = json!("source-1")),
            with(&|value| value["sourceDirectories"] = json!(twenty_one)),
            with(&|value| value["defaultSourceId"] = json!(format!("source-{}", "b".repeat(64)))),
            with(&|value| {
                value.as_object_mut().unwrap().remove("defaultSourceId");
            }),
            with(&|value| value["groups"][1]["id"] = json!(one)),
            with(&|value| value["groups"][0]["parentId"] = json!(two)),
            with(&|value| value["groups"][0]["parentId"] = json!(one)),
            with(&|value| value["groups"][0]["parentId"] = json!("123e4567-e89b-42d3-a456-426614174003")),
            with(&|value| value["groups"][0]["name"] = json!("   ")),
            with(&|value| value["groups"][0]["name"] = json!("n".repeat(101))),
            with(&|value| value["groups"][0]["id"] = json!("folder")),
            with(&|value| {
                value["groups"][0].as_object_mut().unwrap().remove("parentId");
            }),
            with(&|value| value["repositories"][0]["groupId"] = json!("123e4567-e89b-42d3-a456-426614174003")),
            with(&|value| value["repositories"][0]["name"] = json!("n".repeat(513))),
            with(&|value| value["repositories"][0]["path"] = json!("")),
            with(&|value| {
                value["repositories"][0].as_object_mut().unwrap().remove("groupId");
            }),
            // An older document that is not exactly the older shape is not migrated.
            legacy(json!(twenty_one)),
            legacy(json!([{ "id": "source-1", "path": "/src" }])),
            json!({ "version": 1, "sourceDirectories": [], "groups": [] }).to_string(),
        ];
        for (texts, expected) in [(&accepted[..], true), (&rejected[..], false)] {
            for text in texts {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("manager.json");
                std::fs::write(&path, text).unwrap();
                let saved = store(&path).configuration().await.unwrap();
                let kept = names_in(root.path());
                if expected {
                    assert_eq!(kept, ["manager.json"], "{text}");
                } else {
                    assert_eq!(kept.len(), 1, "{text}");
                    assert!(kept[0].starts_with("manager.json.corrupt-"), "{text}");
                    assert_eq!(saved, RepositoryManagerConfiguration::empty(), "{text}");
                }
            }
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("manager.json");
        std::fs::write(&path, valid.to_string()).unwrap();
        assert_eq!(store(&path).configuration().await.unwrap().groups[0].name, "Work");
    }

    #[test]
    fn validates_named_manager_mutations_and_prevents_path_or_command_injection_fields() {
        let parse = |value: Value| {
            serde_json::from_value::<RepositoryManagerAction>(value)
                .ok()
                .filter(|action| action.validate().is_ok())
        };
        assert!(parse(json!({ "kind": "remove-group", "id": "../../etc" })).is_none());
        assert!(
            parse(json!({ "kind": "add-group", "name": "Work", "parentId": null, "command": "git init" })).is_none()
        );

        let group = uuid::Uuid::new_v4().to_string();
        let source = source('a', "/src").id;
        let requests = [
            json!({ "kind": "add-source", "path": "/src" }),
            json!({ "kind": "add-group", "name": "Work", "parentId": null }),
            json!({ "kind": "add-group", "name": "Clients", "parentId": group }),
            json!({ "kind": "rename-group", "id": group, "name": "Projects" }),
            json!({ "kind": "move-group", "id": group, "parentId": null }),
            json!({ "kind": "remove-group", "id": group }),
            json!({
                "kind": "edit-repository",
                "location": { "kind": "recent", "id": format!("repo-{}", "a".repeat(64)) },
                "name": "",
                "groupId": null
            }),
            json!({
                "kind": "edit-repository",
                "location": { "kind": "manager-repository", "id": format!("manager-repo-{}", "b".repeat(64)) },
                "name": "Workbench",
                "groupId": group
            }),
            json!({ "kind": "set-default-source", "id": source }),
            json!({ "kind": "set-default-source", "id": null }),
        ];
        for request in requests {
            let action = parse(request.clone()).unwrap_or_else(|| panic!("{request}"));
            assert_eq!(sample("repositoryManagerActionSchema", &action), request);
            if let RepositoryManagerAction::EditRepository { location, .. } = &action {
                sample("repositoryManagerLocationSchema", location);
            }
        }
        assert_eq!(
            parse(json!({ "kind": "add-group", "name": "  Work\t", "parentId": null })),
            Some(add_group("Work", None))
        );
        for invalid in [
            json!({ "kind": "add-source", "path": "" }),
            json!({ "kind": "add-group", "name": "  ", "parentId": null }),
            json!({ "kind": "add-group", "name": "n".repeat(101), "parentId": null }),
            json!({ "kind": "add-group", "name": "Work" }),
            json!({ "kind": "add-group", "name": "Work", "parentId": "folder" }),
            json!({ "kind": "move-group", "id": group }),
            json!({ "kind": "rename-group", "id": group, "name": "" }),
            json!({ "kind": "edit-repository", "location": { "kind": "open", "id": "x" }, "name": "", "groupId": null }),
            json!({ "kind": "edit-repository", "location": { "kind": "recent", "id": "x" }, "name": "", "groupId": null }),
            json!({ "kind": "edit-repository", "location": { "kind": "recent", "id": format!("repo-{}", "a".repeat(64)) }, "name": "n".repeat(513), "groupId": null }),
            json!({ "kind": "set-default-source", "id": "source" }),
            json!({ "kind": "set-default-source" }),
            json!({ "kind": "scan" }),
        ] {
            assert!(parse(invalid.clone()).is_none(), "{invalid}");
        }
    }
}
