//! Versioned, atomic persistence for a workspace's open-tab order and tab preferences.
//!
//! The document is read once and kept in memory. Every change is saved and then becomes that state,
//! one change at a time: a change that could not be saved changes nothing. A read waits for the
//! changes requested before it. A document that
//! cannot be understood is set aside as `<name>.corrupt-<milliseconds>-<uuid>` and the workspace starts
//! empty, and a version 1 document is rewritten as version 2 when it is first read, if possible.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use super::support::{
    basename, integral_numbers, is_absolute_path, quarantine_document, read_text_lossy, replace_document,
};
use crate::error::{Error, Result};
use crate::ipc::strict;
use crate::ipc::validate::{check, is_repository_id, is_repository_path, len_between, max_items, Validate, Validation};

/// The most tabs a workspace keeps, open or recently closed.
const MAX_SAVED_TABS: usize = 20;

/// `repositoryTabOrientationSchema`. The orientation mirrors repository-list visibility: the list
/// is shown exactly when the orientation is vertical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositoryTabOrientation {
    Vertical,
    Horizontal,
}

/// One saved tab: the repository's identity and its absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryTabRecord {
    pub id: String,
    pub path: String,
}

impl Validate for RepositoryTabRecord {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository tab id")?;
        check(is_repository_path(&self.path), "repository tab path")?;
        check(
            is_absolute_path(&self.path),
            "A persisted repository tab must use an absolute path.",
        )
    }
}

/// `repositoryClosedTabSchema`: a recently closed tab with the name it is offered under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryClosedTab {
    pub id: String,
    pub path: String,
    pub name: String,
}

impl Validate for RepositoryClosedTab {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "closed tab id")?;
        check(is_repository_path(&self.path), "closed tab path")?;
        len_between(&self.name, 1, 512, "closed tab name")
    }
}

/// `repositoryTabPreferencesSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryTabPreferences {
    /// Legacy orientation mirrors repository-list visibility; horizontal tabs always remain visible.
    pub tab_orientation: RepositoryTabOrientation,
    #[serde(deserialize_with = "strict::nullable")]
    pub active_repository_id: Option<String>,
    #[serde(default)]
    pub repository_list_visible: bool,
    #[serde(default)]
    pub recently_closed: Vec<RepositoryClosedTab>,
}

impl Validate for RepositoryTabPreferences {
    fn validate(&self) -> Validation {
        check(
            self.active_repository_id.as_deref().is_none_or(is_repository_id),
            "active repository id",
        )?;
        max_items(&self.recently_closed, MAX_SAVED_TABS, "recently closed tabs")?;
        self.recently_closed.validate()
    }
}

/// The current document.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TabFile {
    version: u32,
    repository_list_visible: bool,
    #[serde(deserialize_with = "strict::nullable")]
    active_repository_id: Option<String>,
    tabs: Vec<RepositoryTabRecord>,
    recently_closed: Vec<RepositoryTabRecord>,
}

impl Validate for TabFile {
    fn validate(&self) -> Validation {
        check(self.version == 2, "tab file version")?;
        check(
            self.active_repository_id.as_deref().is_none_or(is_repository_id),
            "active repository id",
        )?;
        max_items(&self.tabs, MAX_SAVED_TABS, "tabs")?;
        self.tabs.validate()?;
        max_items(&self.recently_closed, MAX_SAVED_TABS, "recently closed tabs")?;
        self.recently_closed.validate()
    }
}

/// The version 1 document: tabs were either horizontal or a vertical list, and closed tabs were
/// not remembered.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyTabFile {
    version: u32,
    tab_orientation: RepositoryTabOrientation,
    #[serde(deserialize_with = "strict::nullable")]
    active_repository_id: Option<String>,
    tabs: Vec<RepositoryTabRecord>,
}

impl Validate for LegacyTabFile {
    fn validate(&self) -> Validation {
        check(self.version == 1, "tab file version")?;
        check(
            self.active_repository_id.as_deref().is_none_or(is_repository_id),
            "active repository id",
        )?;
        max_items(&self.tabs, MAX_SAVED_TABS, "tabs")?;
        self.tabs.validate()
    }
}

fn parse<T: serde::de::DeserializeOwned + Validate>(value: &Value) -> Option<T> {
    serde_json::from_value::<T>(value.clone())
        .ok()
        .filter(|document| document.validate().is_ok())
}

pub struct RepositoryTabStoreOptions {
    pub file_path: PathBuf,
    /// How many tabs may be open, between 1 and 20. 20 when `None`.
    pub max_tabs: Option<usize>,
}

#[derive(Clone, Default)]
struct State {
    loaded: bool,
    tabs: Vec<RepositoryTabRecord>,
    vertical: bool,
    active_repository_id: Option<String>,
    recently_closed: Vec<RepositoryTabRecord>,
}

impl State {
    fn set_defaults(&mut self) {
        *self = State {
            loaded: true,
            ..State::default()
        };
    }

    fn orientation(&self) -> RepositoryTabOrientation {
        if self.vertical {
            RepositoryTabOrientation::Vertical
        } else {
            RepositoryTabOrientation::Horizontal
        }
    }
}

pub struct RepositoryTabStore {
    file_path: PathBuf,
    max_tabs: usize,
    /// Held for the whole of every read and change, so they run in the order they were requested.
    state: Mutex<State>,
}

impl RepositoryTabStore {
    pub fn new(options: RepositoryTabStoreOptions) -> Self {
        Self {
            file_path: options.file_path,
            max_tabs: options.max_tabs.unwrap_or(MAX_SAVED_TABS).clamp(1, MAX_SAVED_TABS),
            state: Mutex::new(State::default()),
        }
    }

    /// The open tabs in their saved order.
    pub async fn list_tabs(&self) -> Result<Vec<RepositoryTabRecord>> {
        let mut state = self.state.lock().await;
        self.load(&mut state).await?;
        Ok(state.tabs.clone())
    }

    pub async fn get_preferences(&self) -> Result<RepositoryTabPreferences> {
        let mut state = self.state.lock().await;
        self.load(&mut state).await?;
        Ok(RepositoryTabPreferences {
            tab_orientation: state.orientation(),
            active_repository_id: state.active_repository_id.clone(),
            repository_list_visible: state.vertical,
            recently_closed: state
                .recently_closed
                .iter()
                .map(|tab| {
                    let name = basename(&tab.path);
                    RepositoryClosedTab {
                        id: tab.id.clone(),
                        path: tab.path.clone(),
                        name: if name.is_empty() {
                            tab.path.clone()
                        } else {
                            name.to_owned()
                        },
                    }
                })
                .collect(),
        })
    }

    /// Appends a tab, or updates the saved path of one that is already open. Either way the
    /// repository leaves the recently closed list.
    pub async fn add_tab(&self, tab: RepositoryTabRecord) -> Result<()> {
        self.change(|state| {
            state.recently_closed.retain(|candidate| candidate.id != tab.id);
            match state.tabs.iter().position(|candidate| candidate.id == tab.id) {
                Some(index) => state.tabs[index] = tab,
                None => {
                    if state.tabs.len() >= self.max_tabs {
                        return Err(Error::operation_failed(
                            "Close or remove a saved repository tab before opening another.",
                        ));
                    }
                    state.tabs.push(tab);
                }
            }
            Ok(true)
        })
        .await
    }

    /// Closes a tab and remembers it as the most recently closed one. When it was active, `next`
    /// becomes active, saved together with the rest.
    pub async fn remove_tab(&self, id: &str, next: Option<&str>) -> Result<()> {
        self.change(|state| {
            let closed = state.tabs.iter().find(|tab| tab.id == id).cloned();
            let was_open = closed.is_some();
            if let Some(closed) = closed {
                state.recently_closed.retain(|tab| tab.id != id);
                state.recently_closed.insert(0, closed);
                state.recently_closed.truncate(MAX_SAVED_TABS);
            }
            let active_changed = state.active_repository_id.as_deref() == Some(id);
            if !was_open && !active_changed {
                return Ok(false);
            }
            state.tabs.retain(|tab| tab.id != id);
            if active_changed {
                state.active_repository_id = next.map(str::to_owned);
            }
            Ok(true)
        })
        .await
    }

    pub async fn set_active_repository_id(&self, id: Option<&str>) -> Result<()> {
        self.change(|state| {
            if state.active_repository_id.as_deref() == id {
                return Ok(false);
            }
            state.active_repository_id = id.map(str::to_owned);
            Ok(true)
        })
        .await
    }

    /// Drops a repository from the open and the recently closed tabs. When it was active, the
    /// first remaining tab becomes active.
    pub async fn forget(&self, id: &str) -> Result<()> {
        self.change(|state| {
            state.tabs.retain(|tab| tab.id != id);
            state.recently_closed.retain(|tab| tab.id != id);
            if state.active_repository_id.as_deref() == Some(id) {
                state.active_repository_id = state.tabs.first().map(|tab| tab.id.clone());
            }
            Ok(true)
        })
        .await
    }

    /// Puts `replacement` in the place of the tab `id`, for a repository that was found again
    /// under another identity. A tab `replacement` already has elsewhere is dropped first.
    pub async fn replace(&self, id: &str, replacement: RepositoryTabRecord) -> Result<()> {
        self.change(|state| {
            state.tabs.retain(|tab| tab.id != replacement.id);
            for tab in &mut state.tabs {
                if tab.id == id {
                    *tab = replacement.clone();
                }
            }
            state
                .recently_closed
                .retain(|tab| tab.id != id && tab.id != replacement.id);
            if state.active_repository_id.as_deref() == Some(id) {
                state.active_repository_id = Some(replacement.id);
            }
            Ok(true)
        })
        .await
    }

    pub async fn set_tab_orientation(&self, tab_orientation: RepositoryTabOrientation) -> Result<()> {
        self.change(|state| {
            if state.orientation() == tab_orientation {
                return Ok(false);
            }
            state.vertical = tab_orientation == RepositoryTabOrientation::Vertical;
            Ok(true)
        })
        .await
    }

    /// Moves the named tabs to the front in the given order; tabs that are not named keep their
    /// order behind them. A repeated or unknown identity means the caller's view is stale.
    pub async fn reorder(&self, ids: &[String]) -> Result<()> {
        self.change(|state| {
            let unique: HashSet<&str> = ids.iter().map(String::as_str).collect();
            if unique.len() != ids.len() || ids.iter().any(|id| !state.tabs.iter().any(|tab| &tab.id == id)) {
                return Err(Error::internal("The tab order is stale. Refresh and try again."));
            }
            let mut reordered: Vec<RepositoryTabRecord> = ids
                .iter()
                .filter_map(|id| state.tabs.iter().find(|tab| &tab.id == id).cloned())
                .collect();
            reordered.extend(
                state
                    .tabs
                    .iter()
                    .filter(|tab| !unique.contains(tab.id.as_str()))
                    .cloned(),
            );
            state.tabs = reordered;
            Ok(true)
        })
        .await
    }

    /// Applies a change to a copy of the state, which becomes the state once it is saved. The change
    /// answers whether there is anything to save.
    async fn change(&self, change: impl FnOnce(&mut State) -> Result<bool>) -> Result<()> {
        let mut state = self.state.lock().await;
        self.load(&mut state).await?;
        let mut next = state.clone();
        if change(&mut next)? {
            self.save(&next).await?;
            *state = next;
        }
        Ok(())
    }

    async fn load(&self, state: &mut State) -> Result<()> {
        if state.loaded {
            return Ok(());
        }
        match self.read_persisted(state).await {
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                state.set_defaults();
                Ok(())
            }
            Err(Error::Json(_)) => {
                state.set_defaults();
                quarantine_document(&self.file_path).await?;
                Ok(())
            }
            outcome => outcome,
        }
    }

    async fn read_persisted(&self, state: &mut State) -> Result<()> {
        let content = read_text_lossy(&self.file_path).await?;
        let value = integral_numbers(serde_json::from_str::<Value>(&content)?);
        if let Some(current) = parse::<TabFile>(&value) {
            let tabs = self.deduplicate(current.tabs);
            // A repository listed twice keeps its first place and its last record, and an open tab
            // is not also recently closed.
            let mut closed: Vec<RepositoryTabRecord> = Vec::new();
            for tab in current.recently_closed {
                match closed.iter_mut().find(|known| known.id == tab.id) {
                    Some(known) => *known = tab,
                    None => closed.push(tab),
                }
            }
            closed.retain(|tab| !tabs.iter().any(|open| open.id == tab.id));
            closed.truncate(MAX_SAVED_TABS);
            *state = State {
                loaded: true,
                tabs,
                vertical: current.repository_list_visible,
                active_repository_id: current.active_repository_id,
                recently_closed: closed,
            };
        } else if let Some(legacy) = parse::<LegacyTabFile>(&value) {
            *state = State {
                loaded: true,
                tabs: self.deduplicate(legacy.tabs),
                vertical: legacy.tab_orientation == RepositoryTabOrientation::Vertical,
                active_repository_id: legacy.active_repository_id,
                recently_closed: Vec::new(),
            };
            // The tabs are read, and the older document is still there to be read again. Every later
            // change saves the whole state, and reports it when that fails.
            let _ = self.save(state).await;
        } else {
            state.set_defaults();
            quarantine_document(&self.file_path).await?;
        }
        Ok(())
    }

    async fn save(&self, state: &State) -> Result<()> {
        let document = TabFile {
            version: 2,
            repository_list_visible: state.vertical,
            active_repository_id: state.active_repository_id.clone(),
            tabs: state.tabs.clone(),
            recently_closed: state.recently_closed.clone(),
        };
        let mut content =
            serde_json::to_string_pretty(&document).map_err(|error| Error::internal(error.to_string()))?;
        content.push('\n');
        replace_document(&self.file_path, &content).await?;
        Ok(())
    }

    /// The first record of each repository, and of those the last `max_tabs`.
    fn deduplicate(&self, tabs: Vec<RepositoryTabRecord>) -> Vec<RepositoryTabRecord> {
        let mut seen = HashSet::new();
        let mut unique: Vec<RepositoryTabRecord> = tabs.into_iter().filter(|tab| seen.insert(tab.id.clone())).collect();
        let excess = unique.len().saturating_sub(self.max_tabs);
        unique.drain(..excess);
        unique
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::contract::sample;
    use crate::{BackendError, ErrorCode};

    fn tab(character: char, path: &str) -> RepositoryTabRecord {
        RepositoryTabRecord {
            id: format!("repo-{}", character.to_string().repeat(64)),
            path: path.to_owned(),
        }
    }

    fn store(path: impl Into<PathBuf>) -> RepositoryTabStore {
        RepositoryTabStore::new(RepositoryTabStoreOptions {
            file_path: path.into(),
            max_tabs: None,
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

    fn saved(path: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn migrates_exclusive_vertical_tabs_into_an_additive_list_without_losing_order_or_selection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let first = tab('1', &root.path().join("one").to_string_lossy());
        let second = tab('2', &root.path().join("two").to_string_lossy());
        std::fs::write(
            &path,
            json!({
                "version": 1,
                "tabOrientation": "vertical",
                "activeRepositoryId": first.id,
                "tabs": [first, second],
            })
            .to_string(),
        )
        .unwrap();
        let store_one = store(&path);
        let preferences = store_one.get_preferences().await.unwrap();
        assert!(preferences.repository_list_visible);
        assert_eq!(preferences.active_repository_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(store_one.list_tabs().await.unwrap(), [first.clone(), second.clone()]);
        let document = saved(&path);
        assert_eq!(document["version"], json!(2));
        assert_eq!(document["repositoryListVisible"], json!(true));
        store_one.reorder(&[second.id.clone(), first.id.clone()]).await.unwrap();
        store_one.remove_tab(&first.id, None).await.unwrap();
        let restarted = store(&path);
        assert_eq!(restarted.list_tabs().await.unwrap(), std::slice::from_ref(&second));
        assert_eq!(
            restarted.get_preferences().await.unwrap().recently_closed,
            [RepositoryClosedTab {
                id: first.id.clone(),
                path: first.path.clone(),
                name: "one".into()
            }]
        );
        restarted.add_tab(first.clone()).await.unwrap();
        assert_eq!(restarted.get_preferences().await.unwrap().recently_closed, []);
        assert_eq!(restarted.list_tabs().await.unwrap(), [second, first]);
    }

    /// A file that is missing while the migrated document is saved is not a missing document.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn keeps_the_tabs_of_an_older_document_that_cannot_be_rewritten() {
        use std::os::fd::AsRawFd;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let (first, second) = (tab('1', "/one"), tab('2', "/two"));
        let older = json!({
            "version": 1,
            "tabOrientation": "vertical",
            "activeRepositoryId": first.id,
            "tabs": [first, second],
        })
        .to_string();
        std::fs::write(&path, &older).unwrap();
        // An open file can be read here, but no file can be created next to it.
        let open = std::fs::File::open(&path).unwrap();
        let tabs = store(format!("/proc/self/fd/{}", open.as_raw_fd()));
        let error = tabs.save(&State::default()).await.unwrap_err();
        assert!(matches!(&error, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound));

        assert_eq!(tabs.list_tabs().await.unwrap(), [first.clone(), second]);
        let preferences = tabs.get_preferences().await.unwrap();
        assert_eq!(preferences.active_repository_id, Some(first.id));
        assert!(preferences.repository_list_visible);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), older);
    }

    #[tokio::test]
    async fn a_change_that_cannot_be_saved_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let tabs = store(&path);
        let (first, second) = (tab('1', "/one"), tab('2', "/two"));
        tabs.add_tab(first.clone()).await.unwrap();
        tabs.set_active_repository_id(Some(&first.id)).await.unwrap();
        let before = tabs.get_preferences().await.unwrap();
        // A directory with something in it cannot be replaced by the document.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(path.join("blocked")).unwrap();
        let replacement = tab('3', "/three");
        assert!(tabs.add_tab(second.clone()).await.is_err());
        assert!(tabs.replace(&first.id, replacement).await.is_err());
        assert!(tabs.set_active_repository_id(None).await.is_err());
        assert!(tabs
            .set_tab_orientation(RepositoryTabOrientation::Vertical)
            .await
            .is_err());
        assert!(tabs.remove_tab(&first.id, Some(&second.id)).await.is_err());
        assert!(tabs.forget(&first.id).await.is_err());
        assert_eq!(tabs.list_tabs().await.unwrap(), std::slice::from_ref(&first));
        assert_eq!(tabs.get_preferences().await.unwrap(), before);
        // The next change that works saves nothing of those.
        std::fs::remove_dir_all(&path).unwrap();
        tabs.add_tab(second.clone()).await.unwrap();
        assert_eq!(store(&path).list_tabs().await.unwrap(), [first, second]);
        assert_eq!(store(&path).get_preferences().await.unwrap(), before);
    }

    #[tokio::test]
    async fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("tabs.json");
        let tabs = store(&path);
        assert_eq!(tabs.list_tabs().await.unwrap(), Vec::new());
        let initial = tabs.get_preferences().await.unwrap();
        assert_eq!(
            sample("repositoryTabPreferencesSchema", &initial),
            json!({
                "tabOrientation": "horizontal",
                "activeRepositoryId": null,
                "repositoryListVisible": false,
                "recentlyClosed": []
            })
        );
        // Reading does not create the file.
        assert!(!path.exists());
        tabs.add_tab(tab('a', "/a/b")).await.unwrap();
        tabs.add_tab(tab('b', "/a/c")).await.unwrap();
        tabs.remove_tab(&tab('a', "").id, None).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                concat!(
                    "{{\n  \"version\": 2,\n  \"repositoryListVisible\": false,\n  \"activeRepositoryId\": null,\n",
                    "  \"tabs\": [\n    {{\n      \"id\": \"{b}\",\n      \"path\": \"/a/c\"\n    }}\n  ],\n",
                    "  \"recentlyClosed\": [\n    {{\n      \"id\": \"{a}\",\n      \"path\": \"/a/b\"\n    }}\n  ]\n}}\n"
                ),
                a = tab('a', "").id,
                b = tab('b', "").id
            )
        );
        assert_eq!(names_in(path.parent().unwrap()), ["tabs.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        tabs.set_active_repository_id(Some(&tab('b', "").id)).await.unwrap();
        tabs.set_tab_orientation(RepositoryTabOrientation::Vertical)
            .await
            .unwrap();
        let preferences = store(&path).get_preferences().await.unwrap();
        assert!(preferences.validate().is_ok());
        assert_eq!(
            sample("repositoryTabPreferencesSchema", &preferences),
            json!({
                "tabOrientation": "vertical",
                "activeRepositoryId": tab('b', "").id,
                "repositoryListVisible": true,
                "recentlyClosed": [{ "id": tab('a', "").id, "path": "/a/b", "name": "b" }]
            })
        );
        sample("repositoryClosedTabSchema", &preferences.recently_closed[0]);
        sample("repositoryTabOrientationSchema", &preferences.tab_orientation);
        sample("repositoryTabOrientationSchema", &initial.tab_orientation);
        assert_eq!(
            serde_json::from_value::<RepositoryTabPreferences>(json!({
                "tabOrientation": "horizontal",
                "activeRepositoryId": null
            }))
            .unwrap(),
            initial
        );
    }

    #[tokio::test]
    async fn refuses_foreign_and_stale_reorder_requests() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let tabs = store(&path);
        let (one, two, three) = (tab('1', "/one"), tab('2', "/two"), tab('3', "/three"));
        for record in [&one, &two, &three] {
            tabs.add_tab(record.clone()).await.unwrap();
        }
        tabs.reorder(&[three.id.clone(), one.id.clone(), two.id.clone()])
            .await
            .unwrap();
        assert_eq!(
            tabs.list_tabs().await.unwrap(),
            [three.clone(), one.clone(), two.clone()]
        );
        for stale in [
            vec![one.id.clone(), one.id.clone()],
            vec![one.id.clone(), tab('9', "").id],
        ] {
            let error = tabs.reorder(&stale).await.unwrap_err();
            assert!(!error.is_expected());
            assert_eq!(error.to_string(), "The tab order is stale. Refresh and try again.");
        }
        // A partial order moves the named tabs to the front and keeps the rest in place.
        tabs.reorder(std::slice::from_ref(&two.id)).await.unwrap();
        assert_eq!(
            tabs.list_tabs().await.unwrap(),
            [two.clone(), three.clone(), one.clone()]
        );
        tabs.reorder(&[]).await.unwrap();
        assert_eq!(store(&path).list_tabs().await.unwrap(), [two, three, one]);
    }

    #[tokio::test]
    async fn closing_forgetting_and_replacing_keep_the_selection_consistent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let tabs = store(&path);
        let (one, two, three) = (tab('1', "/r/one"), tab('2', "/r/two"), tab('3', "/"));
        for record in [&one, &two, &three] {
            tabs.add_tab(record.clone()).await.unwrap();
        }
        tabs.set_active_repository_id(Some(&two.id)).await.unwrap();
        // Closing the active tab leaves no selection; the caller chooses the next one.
        tabs.remove_tab(&two.id, None).await.unwrap();
        assert_eq!(tabs.get_preferences().await.unwrap().active_repository_id, None);
        tabs.remove_tab(&three.id, None).await.unwrap();
        tabs.remove_tab(&three.id, None).await.unwrap();
        let closed = tabs.get_preferences().await.unwrap().recently_closed;
        assert_eq!(
            closed
                .iter()
                .map(|tab| (tab.id.as_str(), tab.name.as_str()))
                .collect::<Vec<_>>(),
            // A path without a last component is offered under the path itself.
            [(three.id.as_str(), "/"), (two.id.as_str(), "two")]
        );
        for tab in &closed {
            assert!(tab.validate().is_ok());
            sample("repositoryClosedTabSchema", tab);
        }
        // An unknown repository that is nevertheless selected is deselected and saved.
        let ghost = tab('9', "/ghost");
        tabs.set_active_repository_id(Some(&ghost.id)).await.unwrap();
        tabs.remove_tab(&ghost.id, None).await.unwrap();
        assert_eq!(saved(&path)["activeRepositoryId"], Value::Null);

        tabs.add_tab(two.clone()).await.unwrap();
        tabs.set_active_repository_id(Some(&one.id)).await.unwrap();
        tabs.forget(&one.id).await.unwrap();
        let preferences = tabs.get_preferences().await.unwrap();
        assert_eq!(preferences.active_repository_id.as_deref(), Some(two.id.as_str()));
        tabs.forget(&three.id).await.unwrap();
        assert_eq!(tabs.get_preferences().await.unwrap().recently_closed, []);
        tabs.forget(&two.id).await.unwrap();
        assert_eq!(tabs.get_preferences().await.unwrap().active_repository_id, None);

        for record in [&one, &two, &three] {
            tabs.add_tab(record.clone()).await.unwrap();
        }
        // The next tab is chosen in the same save, and only for the tab that was active.
        tabs.set_active_repository_id(Some(&three.id)).await.unwrap();
        tabs.remove_tab(&three.id, Some(&two.id)).await.unwrap();
        assert_eq!(saved(&path)["activeRepositoryId"], two.id.as_str());
        tabs.set_active_repository_id(Some(&one.id)).await.unwrap();
        tabs.remove_tab(&three.id, Some(&two.id)).await.unwrap();
        assert_eq!(saved(&path)["activeRepositoryId"], one.id.as_str());
        // The moved repository takes the old tab's place and selection, under its new identity.
        let moved = tab('3', "/r/moved");
        tabs.replace(&one.id, moved.clone()).await.unwrap();
        assert_eq!(tabs.list_tabs().await.unwrap(), [moved.clone(), two.clone()]);
        let preferences = store(&path).get_preferences().await.unwrap();
        assert_eq!(preferences.active_repository_id.as_deref(), Some(moved.id.as_str()));
        assert_eq!(preferences.recently_closed, []);
        // An open tab that is added again only has its path updated.
        tabs.add_tab(tab('2', "/r/two-renamed")).await.unwrap();
        assert_eq!(tabs.list_tabs().await.unwrap()[1].path, "/r/two-renamed");
        // Replacing a tab by itself drops it: the filter for the replacement's identity runs first.
        tabs.replace(&two.id, tab('2', "/r/two")).await.unwrap();
        assert_eq!(tabs.list_tabs().await.unwrap(), [moved]);
    }

    #[tokio::test]
    async fn a_full_workspace_refuses_another_tab_and_remembers_twenty_closed_tabs() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let limited = RepositoryTabStore::new(RepositoryTabStoreOptions {
            file_path: path.clone(),
            max_tabs: Some(1),
        });
        limited.add_tab(tab('1', "/one")).await.unwrap();
        let full = limited.add_tab(tab('2', "/two")).await.unwrap_err();
        assert_eq!(
            full.as_expected().unwrap(),
            &BackendError::new(
                ErrorCode::OperationFailed,
                "Close or remove a saved repository tab before opening another."
            )
        );
        limited.add_tab(tab('1', "/one-moved")).await.unwrap();
        assert_eq!(limited.list_tabs().await.unwrap(), [tab('1', "/one-moved")]);
        for (requested, expected) in [(Some(0), 1), (Some(500), 20), (None, 20)] {
            let store = RepositoryTabStore::new(RepositoryTabStoreOptions {
                file_path: root.path().join("unused.json"),
                max_tabs: requested,
            });
            assert_eq!(store.max_tabs, expected);
        }

        let wide = store(root.path().join("wide.json"));
        let record = |index: usize| RepositoryTabRecord {
            id: format!("repo-{index:064x}"),
            path: format!("/r/{index}"),
        };
        for index in 0..20 {
            wide.add_tab(record(index)).await.unwrap();
        }
        assert!(wide.add_tab(record(20)).await.unwrap_err().is_expected());
        for index in 0..20 {
            wide.remove_tab(&record(index).id, None).await.unwrap();
        }
        wide.add_tab(record(20)).await.unwrap();
        wide.remove_tab(&record(20).id, None).await.unwrap();
        let closed = wide.get_preferences().await.unwrap().recently_closed;
        assert_eq!(closed.len(), 20);
        assert_eq!(
            (closed[0].id.as_str(), closed[19].id.as_str()),
            (record(20).id.as_str(), record(1).id.as_str())
        );
        sample("repositoryTabPreferencesSchema", &wide.get_preferences().await.unwrap());
    }

    #[tokio::test]
    async fn saved_documents_are_cleaned_when_they_are_read() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let (one, two, three) = (tab('1', "/one"), tab('2', "/two"), tab('3', "/three"));
        std::fs::write(
            &path,
            json!({
                "version": 2.0,
                "repositoryListVisible": true,
                "activeRepositoryId": three.id,
                "tabs": [one, two, tab('1', "/one-again"), three],
                "recentlyClosed": [tab('9', "/nine"), two, tab('8', "/eight"), tab('9', "/nine-again")]
            })
            .to_string(),
        )
        .unwrap();
        let limited = RepositoryTabStore::new(RepositoryTabStoreOptions {
            file_path: path.clone(),
            max_tabs: Some(2),
        });
        // The first record of a repeated tab wins and the last tabs are kept; a repeated closed tab
        // keeps its first place with its last record, and an open tab is not listed as closed.
        assert_eq!(limited.list_tabs().await.unwrap(), [two.clone(), three.clone()]);
        let preferences = limited.get_preferences().await.unwrap();
        assert_eq!(preferences.tab_orientation, RepositoryTabOrientation::Vertical);
        assert_eq!(preferences.active_repository_id.as_deref(), Some(three.id.as_str()));
        assert_eq!(
            preferences
                .recently_closed
                .iter()
                .map(|tab| tab.path.as_str())
                .collect::<Vec<_>>(),
            ["/nine-again", "/eight"]
        );
        // Reading a current document does not rewrite it.
        assert_eq!(saved(&path)["tabs"].as_array().unwrap().len(), 4);
        assert_eq!(names_in(root.path()), ["tabs.json"]);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let one = tab('1', "/one");
        let valid = json!({
            "version": 2,
            "repositoryListVisible": false,
            "activeRepositoryId": null,
            "tabs": [one],
            "recentlyClosed": []
        });
        let legacy = json!({ "version": 1, "tabOrientation": "horizontal", "activeRepositoryId": null, "tabs": [one] });
        let with = |base: &Value, change: &dyn Fn(&mut Value)| {
            let mut value = base.clone();
            change(&mut value);
            value.to_string()
        };
        let twenty_one: Vec<_> = (0..21)
            .map(|index| json!({ "id": format!("repo-{index:064x}"), "path": "/p" }))
            .collect();
        let rejected = [
            "{broken".to_owned(),
            String::new(),
            "null".to_owned(),
            "[]".to_owned(),
            "\u{feff}{}".to_owned(),
            with(&valid, &|value| value["version"] = json!(3)),
            with(&valid, &|value| value["extra"] = json!(1)),
            with(&valid, &|value| value["repositoryListVisible"] = json!("yes")),
            with(&valid, &|value| value["activeRepositoryId"] = json!("repo-1")),
            with(&valid, &|value| {
                value.as_object_mut().unwrap().remove("activeRepositoryId");
            }),
            with(&valid, &|value| {
                value.as_object_mut().unwrap().remove("recentlyClosed");
            }),
            with(&valid, &|value| value["tabs"][0]["path"] = json!("relative")),
            with(&valid, &|value| value["tabs"][0]["path"] = json!("")),
            with(&valid, &|value| value["tabs"][0]["path"] = json!("/a\u{0}")),
            with(&valid, &|value| value["tabs"][0]["name"] = json!("one")),
            with(&valid, &|value| value["tabs"] = json!(twenty_one)),
            with(&valid, &|value| value["recentlyClosed"] = json!(twenty_one)),
            with(&legacy, &|value| value["tabOrientation"] = json!("diagonal")),
            with(&legacy, &|value| value["recentlyClosed"] = json!([])),
            with(&legacy, &|value| value["version"] = json!(2)),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("tabs.json");
            std::fs::write(&path, &text).unwrap();
            let tabs = store(&path);
            assert_eq!(tabs.list_tabs().await.unwrap(), Vec::new(), "{text}");
            let kept = names_in(root.path());
            assert_eq!(kept.len(), 1, "{text}");
            assert!(kept[0].starts_with("tabs.json.corrupt-"), "{text}");
            assert_eq!(std::fs::read_to_string(root.path().join(&kept[0])).unwrap(), text);
            // The workspace then starts from an empty document.
            tabs.add_tab(one.clone()).await.unwrap();
            assert_eq!(store(&path).list_tabs().await.unwrap(), std::slice::from_ref(&one));
        }
        for text in [
            valid.to_string(),
            legacy.to_string(),
            with(&legacy, &|value| value["version"] = json!(1.0)),
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("tabs.json");
            std::fs::write(&path, &text).unwrap();
            assert_eq!(
                store(&path).list_tabs().await.unwrap(),
                std::slice::from_ref(&one),
                "{text}"
            );
            assert_eq!(names_in(root.path()), ["tabs.json"], "{text}");
            assert_eq!(saved(&path)["version"], json!(2));
        }
    }

    #[tokio::test]
    async fn an_unreadable_location_is_an_error_and_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        std::fs::create_dir(&path).unwrap();
        let tabs = store(&path);
        assert!(tabs.list_tabs().await.is_err());
        assert!(tabs.get_preferences().await.is_err());
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(tabs.list_tabs().await.unwrap(), Vec::new());
        // A failed save reports the failure, and nothing has changed.
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "keep").unwrap();
        assert!(tabs.add_tab(tab('1', "/one")).await.is_err());
        assert_eq!(tabs.list_tabs().await.unwrap(), Vec::new());
        assert!(names_in(root.path())
            .iter()
            .any(|name| name.starts_with("tabs.json.tmp-") && name.ends_with(".failed")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_changes_are_applied_one_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tabs.json");
        let tabs = std::sync::Arc::new(store(&path));
        let writers: Vec<_> = (0..20)
            .map(|index| {
                let tabs = std::sync::Arc::clone(&tabs);
                tokio::spawn(async move {
                    tabs.add_tab(RepositoryTabRecord {
                        id: format!("repo-{index:064x}"),
                        path: format!("/r/{index}"),
                    })
                    .await
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        assert_eq!(tabs.list_tabs().await.unwrap().len(), 20);
        assert_eq!(store(&path).list_tabs().await.unwrap().len(), 20);
        assert_eq!(names_in(root.path()), ["tabs.json"]);
    }
}
