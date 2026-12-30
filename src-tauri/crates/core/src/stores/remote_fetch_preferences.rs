//! Durable, user-owned automatic-fetch opt-outs. Git's remote configuration remains untouched.
//!
//! The document lists, per repository, the remotes that are not fetched in the background, and
//! whether background fetching is enabled at all. Changes are saved one at a time and then become
//! the state in memory: a change that could not be saved changes nothing. A document that cannot be understood is set aside as
//! `<name>.corrupt-<milliseconds>-<uuid>` and nothing is opted out, so every remote stays enabled.
//!
//! The document is bounded. What is recorded beyond that takes the place of the repository that has
//! not been asked about for the longest time.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};

use super::support::{integral_numbers, quarantine_document, read_text_lossy, replace_document};
use crate::error::{Error, Result};
use crate::ipc::validate::{check, is_remote_name, is_repository_id, Validate, Validation};

const MAXIMUM_REPOSITORIES: usize = 1_000;
/// As many as the list of remotes names.
const MAXIMUM_REMOTES_PER_REPOSITORY: usize = 1_000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreferenceEntry {
    repository_id: String,
    remotes: Vec<String>,
}

impl Validate for PreferenceEntry {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.repository_id), "repository id")?;
        check(self.remotes.iter().all(|remote| is_remote_name(remote)), "remote name")
    }
}

fn enabled_by_default() -> bool {
    true
}

/// Version 1 had no `enabled` flag; it reads as enabled. Version 2 is what is written.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferenceFile {
    version: u32,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    entries: Vec<PreferenceEntry>,
}

impl Validate for PreferenceFile {
    fn validate(&self) -> Validation {
        check(self.version == 1 || self.version == 2, "fetch preference version")?;
        self.entries.validate()
    }
}

#[derive(Clone)]
struct State {
    /// The opted-out remotes of each repository, the one used last at the end. `None` until the
    /// document has been read.
    entries: Option<Vec<(String, Vec<String>)>>,
    enabled: bool,
}

impl State {
    fn entries(&mut self) -> &mut Vec<(String, Vec<String>)> {
        self.entries.get_or_insert_with(Vec::new)
    }

    fn remotes(&self, repository_id: &str) -> Option<&Vec<String>> {
        self.entries
            .as_ref()?
            .iter()
            .find(|(id, _)| id == repository_id)
            .map(|(_, remotes)| remotes)
    }

    /// Notes that the repository is in use, so that others make room before it.
    fn touch(&mut self, repository_id: &str) {
        let entries = self.entries();
        if let Some(index) = entries.iter().position(|(id, _)| id == repository_id) {
            entries[index..].rotate_left(1);
        }
    }

    /// Drops what the document has no room for, the oldest first. An older version wrote documents
    /// that are too long, so this also follows a read.
    fn trim(&mut self) {
        let entries = self.entries();
        entries.drain(..entries.len().saturating_sub(MAXIMUM_REPOSITORIES));
        for (_, remotes) in entries {
            remotes.drain(..remotes.len().saturating_sub(MAXIMUM_REMOTES_PER_REPOSITORY));
        }
    }

    fn remotes_mut(&mut self, repository_id: &str) -> Option<&mut Vec<String>> {
        self.entries()
            .iter_mut()
            .find(|(id, _)| id == repository_id)
            .map(|(_, remotes)| remotes)
    }

    fn delete(&mut self, repository_id: &str) -> bool {
        let entries = self.entries();
        let before = entries.len();
        entries.retain(|(id, _)| id != repository_id);
        entries.len() != before
    }

    fn document(&mut self) -> Result<String> {
        self.trim();
        let document = PreferenceFile {
            version: 2,
            enabled: self.enabled,
            entries: self
                .entries
                .iter()
                .flatten()
                .map(|(repository_id, remotes)| PreferenceEntry {
                    repository_id: repository_id.clone(),
                    remotes: remotes.clone(),
                })
                .collect(),
        };
        let mut content =
            serde_json::to_string_pretty(&document).map_err(|error| Error::internal(error.to_string()))?;
        content.push('\n');
        Ok(content)
    }
}

pub struct RemoteFetchPreferenceStore {
    file_path: PathBuf,
    /// Serializes changes: each is applied and saved before the next one starts.
    queue: Mutex<()>,
    /// The state in memory. It is not held while a change is being saved, so a question about a
    /// remote does not wait for the disk.
    state: Mutex<State>,
}

impl RemoteFetchPreferenceStore {
    pub fn new(file_path: impl Into<PathBuf>) -> Self {
        Self {
            file_path: file_path.into(),
            queue: Mutex::new(()),
            state: Mutex::new(State {
                entries: None,
                enabled: true,
            }),
        }
    }

    /// Whether background fetching is enabled at all. Waits for the changes requested before it.
    pub async fn is_globally_enabled(&self) -> Result<bool> {
        drop(self.queue.lock().await);
        Ok(self.loaded().await?.enabled)
    }

    pub async fn set_globally_enabled(&self, enabled: bool) -> Result<()> {
        self.change(|state| {
            state.enabled = enabled;
            true
        })
        .await
    }

    /// Whether `remote` of the repository is opted out of background fetching.
    pub async fn is_disabled(&self, repository_id: &str, remote: &str) -> Result<bool> {
        let state = self.loaded().await?;
        Ok(state
            .remotes(repository_id)
            .is_some_and(|remotes| remotes.iter().any(|name| name == remote)))
    }

    pub async fn disabled_remotes(&self, repository_id: &str) -> Result<Vec<String>> {
        let mut state = self.loaded().await?;
        state.touch(repository_id);
        Ok(state.remotes(repository_id).cloned().unwrap_or_default())
    }

    pub async fn set_enabled(&self, repository_id: &str, remote: &str, enabled: bool) -> Result<()> {
        self.change(|state| {
            match state.remotes_mut(repository_id) {
                Some(remotes) => {
                    if enabled {
                        remotes.retain(|name| name != remote);
                    } else if !remotes.iter().any(|name| name == remote) {
                        remotes.push(remote.to_owned());
                    }
                    if remotes.is_empty() {
                        state.delete(repository_id);
                    }
                }
                None if !enabled => state
                    .entries()
                    .push((repository_id.to_owned(), vec![remote.to_owned()])),
                None => {}
            }
            true
        })
        .await
    }

    /// Carries an opt-out over to the remote's new name.
    pub async fn rename(&self, repository_id: &str, previous_remote: &str, next_remote: &str) -> Result<()> {
        self.change(|state| {
            let Some(remotes) = state.remotes_mut(repository_id) else {
                return false;
            };
            let Some(index) = remotes.iter().position(|name| name == previous_remote) else {
                return false;
            };
            remotes.remove(index);
            if !remotes.iter().any(|name| name == next_remote) {
                remotes.push(next_remote.to_owned());
            }
            true
        })
        .await
    }

    /// Forgets the opt-out of a remote that was removed.
    pub async fn remove(&self, repository_id: &str, remote: &str) -> Result<()> {
        self.change(|state| {
            let Some(remotes) = state.remotes_mut(repository_id) else {
                return false;
            };
            let Some(index) = remotes.iter().position(|name| name == remote) else {
                return false;
            };
            remotes.remove(index);
            if remotes.is_empty() {
                state.delete(repository_id);
            }
            true
        })
        .await
    }

    pub async fn clear_repository(&self, repository_id: &str) -> Result<()> {
        self.change(|state| state.delete(repository_id)).await
    }

    /// Applies a change to a copy of the state, which becomes the state once it is saved. The change
    /// answers whether there is anything to save.
    async fn change(&self, change: impl FnOnce(&mut State) -> bool) -> Result<()> {
        let _turn = self.queue.lock().await;
        let mut next = self.loaded().await?.clone();
        if change(&mut next) {
            let document = next.document()?;
            self.save(&document).await?;
            *self.state.lock().await = next;
        }
        Ok(())
    }

    /// The state, read from the document on first use. Callers that arrive while it is being read
    /// wait for that read.
    async fn loaded(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.state.lock().await;
        if state.entries.is_none() {
            match self.read_persisted(&mut state).await {
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    state.entries = Some(Vec::new());
                }
                Err(Error::Json(_)) => {
                    state.entries = Some(Vec::new());
                    quarantine_document(&self.file_path).await?;
                }
                outcome => outcome?,
            }
        }
        Ok(state)
    }

    async fn read_persisted(&self, state: &mut State) -> Result<()> {
        let content = read_text_lossy(&self.file_path).await?;
        let value = integral_numbers(serde_json::from_str::<Value>(&content)?);
        let parsed = serde_json::from_value::<PreferenceFile>(value)
            .ok()
            .filter(|document| document.validate().is_ok());
        match parsed {
            Some(document) => {
                state.enabled = document.enabled;
                // A repository listed twice keeps its first place and its last list of remotes,
                // and a remote is listed once.
                let mut entries: Vec<(String, Vec<String>)> = Vec::new();
                for entry in document.entries {
                    let mut remotes: Vec<String> = Vec::new();
                    for remote in entry.remotes {
                        if !remotes.contains(&remote) {
                            remotes.push(remote);
                        }
                    }
                    match entries.iter_mut().find(|(id, _)| *id == entry.repository_id) {
                        Some(known) => known.1 = remotes,
                        None => entries.push((entry.repository_id, remotes)),
                    }
                }
                state.entries = Some(entries);
                state.trim();
            }
            None => {
                state.entries = Some(Vec::new());
                quarantine_document(&self.file_path).await?;
            }
        }
        Ok(())
    }

    async fn save(&self, document: &str) -> Result<()> {
        replace_document(&self.file_path, document).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn repository_id(character: char) -> String {
        format!("repo-{}", character.to_string().repeat(64))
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
    async fn persists_remote_opt_outs_and_follows_a_remote_rename() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preferences.json");
        let repository = repository_id('b');
        let store = RemoteFetchPreferenceStore::new(&path);

        store.set_enabled(&repository, "origin", false).await.unwrap();
        store.set_enabled(&repository, "backup", true).await.unwrap();
        store.rename(&repository, "origin", "upstream").await.unwrap();

        let reopened = RemoteFetchPreferenceStore::new(&path);
        assert_eq!(reopened.disabled_remotes(&repository).await.unwrap(), ["upstream"]);
        reopened.set_enabled(&repository, "upstream", true).await.unwrap();
        assert_eq!(
            reopened.disabled_remotes(&repository).await.unwrap(),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn quarantines_malformed_persisted_state_without_enabling_a_remote() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("preferences.json");
        std::fs::write(&path, "{not-json").unwrap();

        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(!store.is_disabled(&repository_id('b'), "origin").await.unwrap());
        let names = names_in(root.path());
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("preferences.json.corrupt-"));
        assert_eq!(
            std::fs::read_to_string(root.path().join(&names[0])).unwrap(),
            "{not-json"
        );
    }

    #[tokio::test]
    async fn persists_global_fetch_preference_independently_of_per_remote_opt_outs() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        let id = repository_id('a');
        std::fs::write(
            &path,
            json!({ "version": 1, "entries": [{ "repositoryId": id, "remotes": ["private"] }] }).to_string(),
        )
        .unwrap();
        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(store.is_globally_enabled().await.unwrap());
        store.set_globally_enabled(false).await.unwrap();
        let restarted = RemoteFetchPreferenceStore::new(&path);
        assert!(!restarted.is_globally_enabled().await.unwrap());
        assert_eq!(restarted.disabled_remotes(&id).await.unwrap(), ["private"]);
        restarted.set_globally_enabled(true).await.unwrap();
        assert!(restarted.is_disabled(&id, "private").await.unwrap());
        assert!(!restarted.is_disabled(&id, "origin").await.unwrap());
    }

    #[tokio::test]
    async fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("fetch.json");
        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(store.is_globally_enabled().await.unwrap());
        assert!(!path.exists());
        store.set_enabled(&repository_id('a'), "origin", false).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                concat!(
                    "{{\n  \"version\": 2,\n  \"enabled\": true,\n  \"entries\": [\n    {{\n",
                    "      \"repositoryId\": \"{}\",\n      \"remotes\": [\n        \"origin\"\n      ]\n    }}\n  ]\n}}\n"
                ),
                repository_id('a')
            )
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Enabling a remote that was never opted out still writes the document, without an entry.
        let other = root.path().join("other.json");
        let store = RemoteFetchPreferenceStore::new(&other);
        store.set_enabled(&repository_id('a'), "origin", true).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            "{\n  \"version\": 2,\n  \"enabled\": true,\n  \"entries\": []\n}\n"
        );
    }

    #[tokio::test]
    async fn opt_outs_keep_their_order_and_empty_repositories_are_dropped() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        let (a, b) = (repository_id('a'), repository_id('b'));
        let store = RemoteFetchPreferenceStore::new(&path);
        for (repository, remote) in [
            (&a, "origin"),
            (&b, "origin"),
            (&a, "backup"),
            (&a, "origin"),
            (&a, "mirror"),
        ] {
            store.set_enabled(repository, remote, false).await.unwrap();
        }
        assert_eq!(
            store.disabled_remotes(&a).await.unwrap(),
            ["origin", "backup", "mirror"]
        );
        // A rename moves the opt-out to the end, or merges into an existing one.
        store.rename(&a, "origin", "upstream").await.unwrap();
        assert_eq!(
            store.disabled_remotes(&a).await.unwrap(),
            ["backup", "mirror", "upstream"]
        );
        store.rename(&a, "backup", "mirror").await.unwrap();
        assert_eq!(store.disabled_remotes(&a).await.unwrap(), ["mirror", "upstream"]);

        let saved = || std::fs::read_to_string(&path).unwrap();
        let before = saved();
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        // Nothing to carry over, forget or clear: the document is not written.
        store.rename(&a, "absent", "other").await.unwrap();
        store.rename(&repository_id('c'), "origin", "other").await.unwrap();
        store.remove(&a, "absent").await.unwrap();
        store.remove(&repository_id('c'), "origin").await.unwrap();
        store.clear_repository(&repository_id('c')).await.unwrap();
        assert_eq!(saved(), before);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);

        store.remove(&a, "mirror").await.unwrap();
        store.remove(&a, "upstream").await.unwrap();
        assert_eq!(store.disabled_remotes(&a).await.unwrap(), Vec::<String>::new());
        let document: Value = serde_json::from_str(&saved()).unwrap();
        assert_eq!(
            document["entries"],
            json!([{ "repositoryId": b, "remotes": ["origin"] }])
        );
        store.clear_repository(&b).await.unwrap();
        assert!(!RemoteFetchPreferenceStore::new(&path)
            .is_disabled(&b, "origin")
            .await
            .unwrap());
        assert_eq!(names_in(root.path()), ["fetch.json"]);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let (a, b) = (repository_id('a'), repository_id('b'));
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        std::fs::write(
            &path,
            json!({
                "version": 2.0,
                "enabled": false,
                "entries": [
                    { "repositoryId": a, "remotes": ["one"] },
                    { "repositoryId": b, "remotes": ["x", "y", "x"] },
                    { "repositoryId": a, "remotes": ["two", "three"] }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(!store.is_globally_enabled().await.unwrap());
        assert_eq!(store.disabled_remotes(&a).await.unwrap(), ["two", "three"]);
        assert_eq!(store.disabled_remotes(&b).await.unwrap(), ["x", "y"]);
        store.set_globally_enabled(false).await.unwrap();
        let document: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            document["entries"],
            json!([
                { "repositoryId": a, "remotes": ["two", "three"] },
                { "repositoryId": b, "remotes": ["x", "y"] }
            ])
        );

        let entry = |remotes: Value| json!({ "version": 2, "enabled": true, "entries": [{ "repositoryId": a, "remotes": remotes }] });
        let rejected = [
            "{not-json".to_owned(),
            "[]".to_owned(),
            json!({ "version": 3, "entries": [] }).to_string(),
            json!({ "version": 2, "enabled": null, "entries": [] }).to_string(),
            json!({ "version": 2, "enabled": "yes", "entries": [] }).to_string(),
            json!({ "version": 2, "enabled": true }).to_string(),
            json!({ "version": 2, "enabled": true, "entries": [], "extra": 1 }).to_string(),
            json!({ "version": 2, "entries": [{ "repositoryId": "repo-1", "remotes": [] }] }).to_string(),
            json!({ "version": 2, "entries": [{ "repositoryId": a, "remotes": [], "extra": 1 }] }).to_string(),
            entry(json!([""])).to_string(),
            entry(json!(["-option"])).to_string(),
            entry(json!(["my remote"])).to_string(),
            entry(json!(["bad\u{7f}name"])).to_string(),
            entry(json!(["n".repeat(256)])).to_string(),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("fetch.json");
            std::fs::write(&path, &text).unwrap();
            let store = RemoteFetchPreferenceStore::new(&path);
            assert_eq!(
                store.disabled_remotes(&a).await.unwrap(),
                Vec::<String>::new(),
                "{text}"
            );
            assert!(store.is_globally_enabled().await.unwrap(), "{text}");
            let kept = names_in(root.path());
            assert_eq!(kept.len(), 1, "{text}");
            assert!(kept[0].starts_with("fetch.json.corrupt-"), "{text}");
        }
        let accepted = [
            json!({ "version": 1, "entries": [] }).to_string(),
            json!({ "version": 2, "entries": [] }).to_string(),
            entry(json!([])).to_string(),
            entry(json!(["n".repeat(255), "origin/with.dots"])).to_string(),
        ];
        for text in accepted {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("fetch.json");
            std::fs::write(&path, &text).unwrap();
            let store = RemoteFetchPreferenceStore::new(&path);
            assert!(store.is_globally_enabled().await.unwrap(), "{text}");
            assert_eq!(names_in(root.path()), ["fetch.json"], "{text}");
        }
    }

    #[tokio::test]
    async fn an_opt_out_beyond_the_limit_replaces_the_one_unused_for_longest() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        let id = |index: usize| format!("repo-{index:064x}");
        // Longer than an older version could read again, and written by it all the same.
        let written: Vec<Value> = (0..=MAXIMUM_REPOSITORIES)
            .map(|index| json!({ "repositoryId": id(index), "remotes": ["origin"] }))
            .collect();
        std::fs::write(&path, json!({ "version": 2, "entries": written }).to_string()).unwrap();
        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(!store.is_disabled(&id(0), "origin").await.unwrap());
        assert_eq!(store.disabled_remotes(&id(1)).await.unwrap(), ["origin"]);
        store.set_enabled(&repository_id('a'), "origin", false).await.unwrap();

        let reopened = RemoteFetchPreferenceStore::new(&path);
        for (repository, disabled) in [(repository_id('a'), true), (id(1), true), (id(2), false), (id(3), true)] {
            assert_eq!(
                reopened.is_disabled(&repository, "origin").await.unwrap(),
                disabled,
                "{repository}"
            );
        }
        assert_eq!(names_in(root.path()), ["fetch.json"]);
    }

    #[tokio::test]
    async fn every_remote_of_a_long_list_can_be_opted_out() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        let store = RemoteFetchPreferenceStore::new(&path);
        let id = repository_id('a');
        for index in 0..=100 {
            store.set_enabled(&id, &format!("remote-{index}"), false).await.unwrap();
        }
        let reopened = RemoteFetchPreferenceStore::new(&path);
        assert!(reopened.is_disabled(&id, "remote-0").await.unwrap());
        assert!(reopened.is_disabled(&id, "remote-100").await.unwrap());
        assert_eq!(names_in(root.path()), ["fetch.json"]);
    }

    #[tokio::test]
    async fn an_unreadable_location_is_an_error_and_a_change_that_cannot_be_saved_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "keep").unwrap();
        let store = RemoteFetchPreferenceStore::new(&path);
        assert!(store.is_disabled(&repository_id('a'), "origin").await.is_err());
        assert!(store.is_globally_enabled().await.is_err());
        std::fs::remove_file(path.join("keep")).unwrap();
        std::fs::remove_dir(&path).unwrap();
        assert!(!store.is_disabled(&repository_id('a'), "origin").await.unwrap());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "keep").unwrap();
        assert!(store.set_enabled(&repository_id('a'), "origin", false).await.is_err());
        assert!(!store.is_disabled(&repository_id('a'), "origin").await.unwrap());
        assert!(store.set_globally_enabled(false).await.is_err());
        assert!(store.is_globally_enabled().await.unwrap());
        std::fs::remove_dir_all(&path).unwrap();
        store.set_enabled(&repository_id('a'), "origin", false).await.unwrap();
        assert!(store.is_disabled(&repository_id('a'), "origin").await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_changes_are_applied_one_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fetch.json");
        let store = std::sync::Arc::new(RemoteFetchPreferenceStore::new(&path));
        let writers: Vec<_> = (0..20)
            .map(|index| {
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move {
                    store
                        .set_enabled(&repository_id('a'), &format!("remote-{index}"), false)
                        .await
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        assert_eq!(store.disabled_remotes(&repository_id('a')).await.unwrap().len(), 20);
        assert_eq!(
            RemoteFetchPreferenceStore::new(&path)
                .disabled_remotes(&repository_id('a'))
                .await
                .unwrap()
                .len(),
            20
        );
        assert_eq!(names_in(root.path()), ["fetch.json"]);
    }
}
