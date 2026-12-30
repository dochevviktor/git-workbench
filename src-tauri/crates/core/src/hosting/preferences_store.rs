//! Public hosting preferences: which accounts poll for notifications, recent activity searches, and
//! the servers below a path of a host that an account has been connected to.
//!
//! Public preferences only. Account credentials remain in the separate encrypted store. The file
//! is read once; if it cannot be understood it is reported on every use and never overwritten.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::ipc::validate::{check, max_items, max_len, Validate, Validation};

use super::account_store::write_private_file;
use super::github_provider::is_hosting_server_url;
use super::http::json_integer;

/// Largest preferences file that is read.
const PREFERENCES_LIMIT: u64 = 512 * 1024;

/// Most accounts with notifications enabled, and most remembered search lists.
const MAX_NOTIFICATIONS: usize = 20;
const MAX_SEARCH_LISTS: usize = 40;
/// Most texts remembered for one search list.
const MAX_SEARCHES: usize = 10;
/// Most servers below a path that are remembered; the oldest is forgotten first.
const MAX_SERVERS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecentSearches {
    key: String,
    values: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Preferences {
    /// Identifiers of the accounts that poll for notifications.
    notifications: Vec<String>,
    /// Most recently used list first.
    searches: Vec<RecentSearches>,
    /// Addresses of servers below a path, oldest first.
    servers: Vec<String>,
}

#[derive(Serialize)]
struct PreferencesFile<'a> {
    version: u8,
    notifications: &'a [String],
    searches: &'a [RecentSearches],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    servers: &'a [String],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadPreferencesFile {
    version: Value,
    notifications: Vec<String>,
    searches: Vec<RecentSearches>,
    #[serde(default)]
    servers: Vec<String>,
}

impl Validate for Preferences {
    fn validate(&self) -> Validation {
        max_items(&self.notifications, MAX_NOTIFICATIONS, "too many notification accounts")?;
        for id in &self.notifications {
            max_len(id, 100, "notification account")?;
        }
        max_items(&self.searches, MAX_SEARCH_LISTS, "too many search lists")?;
        for entry in &self.searches {
            max_len(&entry.key, 350, "search key")?;
            max_items(&entry.values, MAX_SEARCHES, "too many searches")?;
            for value in &entry.values {
                max_len(value, 200, "search text")?;
            }
        }
        max_items(&self.servers, MAX_SERVERS, "too many servers")?;
        check(
            self.servers.iter().all(|server| is_hosting_server_url(server)),
            "server URL",
        )
    }
}

fn parse_preferences(bytes: &[u8]) -> Option<Preferences> {
    // Through a generic value first: the last of two equal keys wins, as it does for the writer.
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()?;
    let file: ReadPreferencesFile = serde_json::from_value(value).ok()?;
    let preferences = Preferences {
        notifications: file.notifications,
        searches: file.searches,
        servers: file.servers,
    };
    (json_integer(&file.version) == Some(1) && preferences.validate().is_ok()).then_some(preferences)
}

/// Reads the preferences file. `Ok(None)` when there is none yet; `Err` when one exists and is not
/// a sound preferences file.
fn read_preferences(path: &Path) -> std::result::Result<Option<Preferences>, ()> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    match file.metadata() {
        Ok(metadata) if metadata.len() <= PREFERENCES_LIMIT => {}
        _ => return Err(()),
    }
    let mut contents = Vec::new();
    // Bounded even if the file grows between the size check and the read.
    match file.take(PREFERENCES_LIMIT + 1).read_to_end(&mut contents) {
        Ok(read) if read as u64 <= PREFERENCES_LIMIT => parse_preferences(&contents).map(Some).ok_or(()),
        _ => Err(()),
    }
}

/// Persistent public hosting preferences. Without a path they live in memory only.
pub struct HostingPreferencesStore {
    path: Option<PathBuf>,
    state: Arc<Mutex<Preferences>>,
    /// Whether the one attempt to read the file succeeded.
    loaded: tokio::sync::OnceCell<bool>,
    /// Serializes changes, each of which starts from the outcome of the one before.
    writes: Arc<tokio::sync::Mutex<()>>,
}

fn locked(state: &Mutex<Preferences>) -> MutexGuard<'_, Preferences> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HostingPreferencesStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            state: Arc::default(),
            loaded: tokio::sync::OnceCell::new(),
            writes: Arc::default(),
        }
    }

    /// Reads the file the first time anything is asked, and remembers the outcome: a file that
    /// could not be read stays unread, so it is never replaced by defaults.
    async fn load(&self) -> Result<()> {
        let loaded = self
            .loaded
            .get_or_init(|| async {
                let Some(path) = self.path.clone() else {
                    return true;
                };
                match tokio::task::spawn_blocking(move || read_preferences(&path)).await {
                    Ok(Ok(Some(preferences))) => {
                        *locked(&self.state) = preferences;
                        true
                    }
                    Ok(Ok(None)) => true,
                    _ => false,
                }
            })
            .await;
        if *loaded {
            Ok(())
        } else {
            Err(Error::unavailable(
                "Hosting preferences could not be read. The original file was left unchanged.",
            ))
        }
    }

    /// Whether the account polls for notifications.
    pub async fn enabled(&self, id: &str) -> Result<bool> {
        self.load().await?;
        Ok(locked(&self.state).notifications.iter().any(|value| value == id))
    }

    /// The remembered search texts of one list, most recent first.
    pub async fn recent(&self, key: &str) -> Result<Vec<String>> {
        self.load().await?;
        Ok(locked(&self.state)
            .searches
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.values.clone())
            .unwrap_or_default())
    }

    /// The remembered servers below a path, oldest first.
    pub async fn servers(&self) -> Result<Vec<String>> {
        self.load().await?;
        Ok(locked(&self.state).servers.clone())
    }

    /// Remembers a server below a path. It outlives the accounts on it.
    pub async fn add_server(&self, server: &str) -> Result<()> {
        let server = server.to_owned();
        self.update(move |state| {
            state.servers.retain(|known| *known != server);
            state.servers.push(server);
            let excess = state.servers.len().saturating_sub(MAX_SERVERS);
            state.servers.drain(..excess);
        })
        .await
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let id = id.to_owned();
        self.update(move |state| {
            state.notifications.retain(|value| *value != id);
            if enabled {
                state.notifications.push(id);
            }
        })
        .await
    }

    /// Puts `text` at the head of the list named `key` and that list at the head of all lists.
    pub async fn remember(&self, key: &str, text: &str) -> Result<()> {
        let (key, text) = (key.to_owned(), text.to_owned());
        self.update(move |state| {
            let mut values = vec![text.clone()];
            if let Some(position) = state.searches.iter().position(|entry| entry.key == key) {
                values.extend(
                    state.searches[position]
                        .values
                        .iter()
                        .filter(|value| **value != text)
                        .cloned(),
                );
            }
            values.truncate(MAX_SEARCHES);
            state.searches.retain(|entry| entry.key != key);
            state.searches.insert(0, RecentSearches { key, values });
            state.searches.truncate(MAX_SEARCH_LISTS);
        })
        .await
    }

    /// Forgets everything about an account: its notification preference and its search lists.
    pub async fn remove(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.update(move |state| {
            let prefix = format!("{id}/");
            state.notifications.retain(|value| *value != id);
            state.searches.retain(|entry| !entry.key.starts_with(&prefix));
        })
        .await
    }

    /// Applies one change after every earlier one has finished. The new state replaces the old one
    /// only once it is on disk; a change that would break the bounds of the file, or that cannot
    /// be written, changes nothing.
    async fn update(&self, change: impl FnOnce(&mut Preferences) + Send + 'static) -> Result<()> {
        let turn = self.writes.clone().lock_owned().await;
        self.load().await?;
        let state = self.state.clone();
        let path = self.path.clone();
        // On a thread of its own, holding the turn: a caller that stops waiting cannot leave the
        // file and the state disagreeing, or let the next change start from a stale state.
        let work = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            let mut next = locked(&state).clone();
            change(&mut next);
            if next.validate().is_err() {
                return Err(Error::internal("The hosting preferences are out of bounds."));
            }
            if let Some(path) = path {
                let file = PreferencesFile {
                    version: 1,
                    notifications: &next.notifications,
                    searches: &next.searches,
                    servers: &next.servers,
                };
                let saved = serde_json::to_vec(&file)
                    .map_err(std::io::Error::other)
                    .and_then(|data| write_private_file(&path, &data));
                if saved.is_err() {
                    return Err(Error::unavailable("Hosting preferences could not be saved."));
                }
            }
            *locked(&state) = next;
            Ok(())
        });
        work.await
            .map_err(|_| Error::unavailable("Hosting preferences could not be saved."))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::testing::temporary_directory;

    const UNREADABLE: &str = "Hosting preferences could not be read. The original file was left unchanged.";

    fn failure(error: &Error) -> (ErrorCode, String) {
        let expected = error
            .as_expected()
            .unwrap_or_else(|| panic!("an expected error, not {error:?}"));
        (expected.code, expected.message.clone())
    }

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[tokio::test]
    async fn leaves_damaged_preference_data_untouched_and_refuses_to_overwrite_it() {
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("preferences.json");
        std::fs::write(&path, "{corrupt original").unwrap();
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        let unreadable = (ErrorCode::Unavailable, UNREADABLE.to_owned());
        assert_eq!(failure(&prefs.enabled("github-42").await.unwrap_err()), unreadable);
        assert_eq!(
            failure(&prefs.set_enabled("github-42", true).await.unwrap_err()),
            unreadable
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{corrupt original");
        // The outcome of the one read is kept: repairing the file does not bring the store back,
        // and nothing it is asked to do touches the file.
        std::fs::write(&path, r#"{"version":1,"notifications":["github-42"],"searches":[]}"#).unwrap();
        assert_eq!(failure(&prefs.recent("key").await.unwrap_err()), unreadable);
        assert_eq!(failure(&prefs.remember("key", "text").await.unwrap_err()), unreadable);
        assert_eq!(failure(&prefs.remove("github-42").await.unwrap_err()), unreadable);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"version":1,"notifications":["github-42"],"searches":[]}"#
        );
        assert!(HostingPreferencesStore::new(Some(path))
            .enabled("github-42")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn refuses_every_file_that_is_not_exactly_a_preferences_file() {
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("preferences.json");
        let long = |length: usize| "s".repeat(length);
        let damaged = [
            String::new(),
            "null".to_owned(),
            "[]".to_owned(),
            r#"{"version":2,"notifications":[],"searches":[]}"#.to_owned(),
            r#"{"version":"1","notifications":[],"searches":[]}"#.to_owned(),
            r#"{"notifications":[],"searches":[]}"#.to_owned(),
            r#"{"version":1,"searches":[]}"#.to_owned(),
            r#"{"version":1,"notifications":[]}"#.to_owned(),
            r#"{"version":1,"notifications":[],"searches":[],"token":"x"}"#.to_owned(),
            r#"{"version":1,"notifications":[7],"searches":[]}"#.to_owned(),
            r#"{"version":1,"notifications":[],"searches":[],"servers":["http://git.example/lab"]}"#.to_owned(),
            r#"{"version":1,"notifications":null,"searches":[]}"#.to_owned(),
            r#"{"version":1,"notifications":[],"searches":[{"key":"k"}]}"#.to_owned(),
            r#"{"version":1,"notifications":[],"searches":[{"key":"k","values":[],"extra":1}]}"#.to_owned(),
            r#"{"version":1,"notifications":[],"searches":[{"key":"k","values":[null]}]}"#.to_owned(),
            format!(r#"{{"version":1,"notifications":["{}"],"searches":[]}}"#, long(101)),
            format!(
                r#"{{"version":1,"notifications":[{}],"searches":[]}}"#,
                [r#""a""#; 21].join(",")
            ),
            format!(
                r#"{{"version":1,"notifications":[],"searches":[{{"key":"{}","values":[]}}]}}"#,
                long(351)
            ),
            format!(
                r#"{{"version":1,"notifications":[],"searches":[{{"key":"k","values":["{}"]}}]}}"#,
                long(201)
            ),
            format!(
                r#"{{"version":1,"notifications":[],"searches":[{{"key":"k","values":[{}]}}]}}"#,
                [r#""a""#; 11].join(",")
            ),
            format!(
                r#"{{"version":1,"notifications":[],"searches":[{}]}}"#,
                [r#"{"key":"k","values":[]}"#; 41].join(",")
            ),
            format!(
                r#"{{"version":1,"notifications":[],"searches":[]}}{}"#,
                " ".repeat(512 * 1024)
            ),
        ];
        for contents in damaged {
            std::fs::write(&path, &contents).unwrap();
            let prefs = HostingPreferencesStore::new(Some(path.clone()));
            let error = prefs.enabled("a").await.unwrap_err();
            assert_eq!(
                failure(&error).1,
                UNREADABLE,
                "{}",
                &contents[..contents.len().min(120)]
            );
            assert!(prefs.set_enabled("a", true).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), contents.as_bytes());
        }
        // The bounds themselves are accepted, and a whole version number however JSON spells it.
        let widest = format!(
            r#"{{"version":1.0,"notifications":["{}"],"searches":[{{"key":"{}","values":["{}"]}}]}}"#,
            long(100),
            long(350),
            "é".repeat(200)
        );
        std::fs::write(&path, &widest).unwrap();
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        assert!(prefs.enabled(&long(100)).await.unwrap());
        assert_eq!(prefs.recent(&long(350)).await.unwrap(), ["é".repeat(200)]);
        // A directory in the file's place is not "no preferences yet".
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        assert_eq!(failure(&prefs.enabled("a").await.unwrap_err()).1, UNREADABLE);
    }

    #[tokio::test]
    async fn persists_bounded_searches_through_restart_and_scopes_them_by_key() {
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("state").join("preferences.json");
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        assert_eq!(prefs.recent("github-42/issues/12").await.unwrap(), Vec::<String>::new());
        for index in 0..12 {
            prefs
                .remember("github-42/issues/12", &format!("search {index}"))
                .await
                .unwrap();
        }
        let expected: Vec<String> = (0..10).map(|index| format!("search {}", 11 - index)).collect();
        assert_eq!(prefs.recent("github-42/issues/12").await.unwrap(), expected);
        // Another instance, as after a restart.
        let next = HostingPreferencesStore::new(Some(path.clone()));
        assert_eq!(next.recent("github-42/issues/12").await.unwrap(), expected);
        assert_eq!(
            next.recent("github-42/pull-requests/12").await.unwrap(),
            Vec::<String>::new()
        );
        // Using a text again moves it to the front without repeating it.
        next.remember("github-42/issues/12", "search 5").await.unwrap();
        let recent = next.recent("github-42/issues/12").await.unwrap();
        assert_eq!(recent.len(), 10);
        assert_eq!(&recent[..3], texts(&["search 5", "search 11", "search 10"]));
        assert_eq!(recent.iter().filter(|value| *value == "search 5").count(), 1);

        // Removing an account clears its lists and its notification preference, and no one else's.
        next.remember("github-4/issues/12", "other account").await.unwrap();
        next.set_enabled("github-42", true).await.unwrap();
        next.set_enabled("github-4", true).await.unwrap();
        next.remove("github-42").await.unwrap();
        let after = HostingPreferencesStore::new(Some(path.clone()));
        assert_eq!(after.recent("github-42/issues/12").await.unwrap(), Vec::<String>::new());
        assert_eq!(
            after.recent("github-4/issues/12").await.unwrap(),
            texts(&["other account"])
        );
        assert!(!after.enabled("github-42").await.unwrap());
        assert!(after.enabled("github-4").await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"version":1,"notifications":["github-4"],"searches":[{"key":"github-4/issues/12","values":["other account"]}]}"#
        );
    }

    #[tokio::test]
    async fn keeps_the_most_recent_forty_lists_and_an_ordered_set_of_enabled_accounts() {
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("preferences.json");
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        for index in 0..42 {
            prefs
                .remember(&format!("github-42/issues/{index}"), "text")
                .await
                .unwrap();
        }
        // The two lists used longest ago are gone.
        assert_eq!(prefs.recent("github-42/issues/0").await.unwrap(), Vec::<String>::new());
        assert_eq!(prefs.recent("github-42/issues/1").await.unwrap(), Vec::<String>::new());
        assert_eq!(prefs.recent("github-42/issues/2").await.unwrap(), texts(&["text"]));
        assert_eq!(prefs.recent("github-42/issues/41").await.unwrap(), texts(&["text"]));

        for id in ["a", "b", "a", "c"] {
            prefs.set_enabled(id, true).await.unwrap();
        }
        prefs.set_enabled("b", false).await.unwrap();
        prefs.set_enabled("missing", false).await.unwrap();
        assert!(prefs.enabled("a").await.unwrap() && prefs.enabled("c").await.unwrap());
        assert!(!prefs.enabled("b").await.unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(r#"{"version":1,"notifications":["a","c"],"searches":[{"key":"github-42/issues/41","#));

        // A change that would break the bounds of the file is refused and changes nothing.
        for index in 0..18 {
            prefs.set_enabled(&format!("account-{index}"), true).await.unwrap();
        }
        let before = std::fs::read_to_string(&path).unwrap();
        for refused in [
            prefs.set_enabled("the-twenty-first", true).await,
            prefs.remember(&"k".repeat(351), "text").await,
            prefs.remember("key", &"t".repeat(201)).await,
        ] {
            assert!(!refused.unwrap_err().is_expected());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(!prefs.enabled("the-twenty-first").await.unwrap());
        assert_eq!(prefs.recent("key").await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn without_a_path_preferences_last_for_the_session_only() {
        let prefs = HostingPreferencesStore::new(None);
        assert!(!prefs.enabled("github-42").await.unwrap());
        prefs.set_enabled("github-42", true).await.unwrap();
        prefs.remember("github-42/issues/12", "text").await.unwrap();
        assert!(prefs.enabled("github-42").await.unwrap());
        assert_eq!(prefs.recent("github-42/issues/12").await.unwrap(), texts(&["text"]));
        prefs.remove("github-42").await.unwrap();
        assert!(!prefs.enabled("github-42").await.unwrap());
        assert!(!HostingPreferencesStore::new(None).enabled("github-42").await.unwrap());
    }

    #[tokio::test]
    async fn a_change_that_cannot_be_written_is_reported_and_not_applied() {
        let directory = temporary_directory("gw-preferences-");
        let blocker = directory.path().join("blocker");
        std::fs::write(&blocker, "a file where a directory is needed").unwrap();
        // A path through a file is not "no preferences yet": the store refuses to start from defaults.
        // Windows says that it is not there.
        let prefs = HostingPreferencesStore::new(Some(blocker.join("missing").join("preferences.json")));
        if cfg!(not(windows)) {
            assert_eq!(failure(&prefs.enabled("a").await.unwrap_err()).1, UNREADABLE);
        }

        let path = directory.path().join("preferences.json");
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        prefs.set_enabled("github-42", true).await.unwrap();
        // The file's place is taken by a directory that cannot be replaced by a rename.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupied"), "x").unwrap();
        let error = prefs.set_enabled("github-43", true).await.unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::Unavailable,
                "Hosting preferences could not be saved.".to_owned()
            )
        );
        assert!(!prefs.enabled("github-43").await.unwrap());
        assert!(prefs.enabled("github-42").await.unwrap());
        // No temporary file is left behind.
        let names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|name| !name.ends_with(".tmp")), "{names:?}");
        // Once the obstacle is gone the next change is written from the state that was kept.
        std::fs::remove_dir_all(&path).unwrap();
        prefs.set_enabled("github-44", true).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"version":1,"notifications":["github-42","github-44"],"searches":[]}"#
        );
    }

    #[tokio::test]
    async fn concurrent_changes_are_applied_one_after_another() {
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("preferences.json");
        let prefs = Arc::new(HostingPreferencesStore::new(Some(path.clone())));
        let tasks: Vec<_> = (0..10)
            .map(|index| {
                let prefs = prefs.clone();
                tokio::spawn(async move { prefs.remember("key", &format!("text {index}")).await })
            })
            .collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let mut recent = prefs.recent("key").await.unwrap();
        assert_eq!(recent.len(), 10);
        // What is on disk is what the store holds.
        assert_eq!(
            HostingPreferencesStore::new(Some(path)).recent("key").await.unwrap(),
            recent
        );
        recent.sort();
        recent.dedup();
        assert_eq!(recent.len(), 10);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_preferences_file_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let directory = temporary_directory("gw-preferences-");
        let path = directory.path().join("state").join("preferences.json");
        let prefs = HostingPreferencesStore::new(Some(path.clone()));
        prefs.set_enabled("github-42", true).await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
