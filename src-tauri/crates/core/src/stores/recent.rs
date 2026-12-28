//! The recently opened repositories, newest first.
//!
//! The list is a version 1 profile document of at most 50 records. A path appears once: opening a
//! repository again moves its record to the front.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::ipc::validate::{check, is_repository_id, len_between, max_items, Validate, Validation};
use crate::storage::JsonFile;

use super::support::{integral_numbers, is_absolute_path, path_key};

/// `z.string().datetime({ offset: true })`: a calendar date, a time with seconds and an optional
/// fraction, and `Z` or a numeric offset.
static OFFSET_DATETIME: LazyLock<Regex> = LazyLock::new(|| {
    let date = concat!(
        "(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29",
        "|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])",
        "|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)",
        "|(?:02)-(?:0[1-9]|1[0-9]|2[0-8])))",
    );
    let time = "(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\\.[0-9]+)?";
    let zone = "(?:Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])";
    Regex::new(&format!("^{date}T{time}{zone}$")).expect("the date-time pattern is valid")
});

/// Whether `value` is an ISO 8601 date-time with a zone, as the contract's `datetime({ offset: true })`
/// reads it.
pub fn is_offset_datetime(value: &str) -> bool {
    OFFSET_DATETIME.is_match(value)
}

/// One remembered repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecentRecord {
    pub id: String,
    pub name: String,
    pub path: String,
    /// When the repository was last opened, from [`crate::clock::iso_timestamp`].
    pub last_opened_at: String,
}

impl Validate for RecentRecord {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "recent repository id")?;
        len_between(&self.name, 1, 512, "recent repository name")?;
        len_between(&self.path, 1, 32_768, "recent repository path")?;
        check(
            is_absolute_path(&self.path) && !self.path.contains('\0'),
            "recent repository path",
        )?;
        check(is_offset_datetime(&self.last_opened_at), "recent repository time")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecentFile {
    version: u32,
    entries: Vec<RecentRecord>,
}

impl Validate for RecentFile {
    fn validate(&self) -> Validation {
        check(self.version == 1, "recent repositories version")?;
        max_items(&self.entries, 50, "recent repositories")?;
        self.entries.validate()
    }
}

pub struct RecentRepositoryStoreOptions {
    pub file_path: PathBuf,
    /// How many records are kept. 20 when `None`.
    pub max_entries: Option<usize>,
}

pub struct RecentRepositoryStore {
    file: JsonFile<RecentFile>,
    max_entries: usize,
}

impl RecentRepositoryStore {
    pub fn new(options: RecentRepositoryStoreOptions) -> Self {
        let file = JsonFile::new(options.file_path, || RecentFile {
            version: 1,
            entries: Vec::new(),
        })
        .with_migration(integral_numbers)
        .with_validation(|value: &RecentFile| value.validate().map_err(|invalid| invalid.0.to_owned()));
        Self {
            file,
            max_entries: options.max_entries.unwrap_or(20),
        }
    }

    pub async fn list(&self) -> Result<Vec<RecentRecord>> {
        Ok(self.file.read().await?.entries)
    }

    /// Puts `entry` first and drops any other record of the same path and whatever no longer fits.
    pub async fn add(&self, entry: RecentRecord) -> Result<()> {
        let max_entries = self.max_entries;
        self.file
            .update(move |value| {
                let key = path_key(&entry.path).into_owned();
                let previous = std::mem::take(&mut value.entries);
                value.entries.push(entry);
                value.entries.extend(
                    previous
                        .into_iter()
                        .filter(|candidate| path_key(&candidate.path) != key),
                );
                value.entries.truncate(max_entries);
                Ok(())
            })
            .await
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        self.file
            .update(|value| {
                value.entries.retain(|entry| entry.id != id);
                Ok(())
            })
            .await
    }
}

/// What is at a remembered path now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecentPathStatus {
    Available,
    Missing,
    NotDirectory,
}

/// Follows symbolic links. A path that cannot be examined at all counts as missing.
pub async fn recent_path_status(path: &str) -> RecentPathStatus {
    match tokio::fs::metadata(path).await {
        Ok(details) if details.is_dir() => RecentPathStatus::Available,
        Ok(_) => RecentPathStatus::NotDirectory,
        Err(_) => RecentPathStatus::Missing,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::clock::now_iso;

    fn repository_id(index: usize) -> String {
        format!("repo-{index:064x}")
    }

    fn record(index: usize, path: &str) -> RecentRecord {
        RecentRecord {
            id: repository_id(index),
            name: index.to_string(),
            path: path.to_owned(),
            last_opened_at: "2026-01-02T03:04:05.678Z".to_owned(),
        }
    }

    fn store(path: PathBuf) -> RecentRepositoryStore {
        RecentRepositoryStore::new(RecentRepositoryStoreOptions {
            file_path: path,
            max_entries: None,
        })
    }

    fn corrupt_copies(directory: &std::path::Path, name: &str) -> Vec<String> {
        let prefix = format!("{name}.corrupt-");
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|entry| entry.starts_with(&prefix))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_recent_writes_are_serialized() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent.json");
        let recents = Arc::new(store(path.clone()));
        let writers: Vec<_> = (0..10)
            .map(|index| {
                let recents = Arc::clone(&recents);
                let entry = RecentRecord {
                    id: repository_id(index),
                    path: root.path().join(index.to_string()).to_string_lossy().into_owned(),
                    name: index.to_string(),
                    last_opened_at: now_iso(),
                };
                tokio::spawn(async move { recents.add(entry).await })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        assert_eq!(recents.list().await.unwrap().len(), 10);
        assert_eq!(store(path).list().await.unwrap().len(), 10);
    }

    #[tokio::test]
    async fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings").join("recent.json");
        let recents = store(path.clone());
        assert_eq!(recents.list().await.unwrap(), Vec::new());
        assert!(!path.exists());
        recents.add(record(10, "/a/b")).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                concat!(
                    "{{\n  \"version\": 1,\n  \"entries\": [\n    {{\n      \"id\": \"{}\",\n",
                    "      \"name\": \"10\",\n      \"path\": \"/a/b\",\n",
                    "      \"lastOpenedAt\": \"2026-01-02T03:04:05.678Z\"\n    }}\n  ]\n}}\n"
                ),
                repository_id(10)
            )
        );
    }

    #[tokio::test]
    async fn a_reopened_path_moves_to_the_front_and_the_list_is_bounded() {
        let root = tempfile::tempdir().unwrap();
        let recents = RecentRepositoryStore::new(RecentRepositoryStoreOptions {
            file_path: root.path().join("recent.json"),
            max_entries: Some(3),
        });
        for index in 0..4 {
            recents
                .add(record(index, &format!("/repositories/{index}")))
                .await
                .unwrap();
        }
        let ids = |records: Vec<RecentRecord>| records.into_iter().map(|record| record.id).collect::<Vec<_>>();
        assert_eq!(
            ids(recents.list().await.unwrap()),
            [repository_id(3), repository_id(2), repository_id(1)]
        );
        // The same path under a new identity replaces the old record instead of adding one.
        recents.add(record(9, "/repositories/1")).await.unwrap();
        assert_eq!(
            ids(recents.list().await.unwrap()),
            [repository_id(9), repository_id(3), repository_id(2)]
        );
        // Paths are compared as written on case-sensitive platforms.
        recents.add(record(8, "/Repositories/1")).await.unwrap();
        let expected = if cfg!(windows) {
            vec![repository_id(8), repository_id(3), repository_id(2)]
        } else {
            vec![repository_id(8), repository_id(9), repository_id(3)]
        };
        assert_eq!(ids(recents.list().await.unwrap()), expected);
        recents.remove(&repository_id(3)).await.unwrap();
        recents.remove(&repository_id(3)).await.unwrap();
        assert!(!ids(recents.list().await.unwrap()).contains(&repository_id(3)));
    }

    #[tokio::test]
    async fn an_invalid_record_is_not_saved() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("recent.json");
        let recents = store(path.clone());
        recents.add(record(1, "/kept")).await.unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        for invalid in [
            RecentRecord {
                id: "repo-1".into(),
                ..record(2, "/a")
            },
            RecentRecord {
                name: String::new(),
                ..record(2, "/a")
            },
            RecentRecord {
                name: "n".repeat(513),
                ..record(2, "/a")
            },
            record(2, "relative/path"),
            record(2, "/with\0nul"),
            RecentRecord {
                last_opened_at: "yesterday".into(),
                ..record(2, "/a")
            },
        ] {
            let error = recents.add(invalid).await.unwrap_err();
            assert!(!error.is_expected());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(recents.list().await.unwrap(), [record(1, "/kept")]);
        // More records than the document may hold are refused rather than silently dropped.
        let wide = RecentRepositoryStore::new(RecentRepositoryStoreOptions {
            file_path: root.path().join("wide.json"),
            max_entries: Some(60),
        });
        for index in 0..50 {
            wide.add(record(index, &format!("/r/{index}"))).await.unwrap();
        }
        assert!(wide.add(record(50, "/r/50")).await.is_err());
        assert_eq!(wide.list().await.unwrap().len(), 50);
    }

    #[tokio::test]
    async fn documents_are_read_exactly_as_the_schema_allows() {
        let entry = json!({
            "id": repository_id(1),
            "name": "one",
            "path": "/one",
            "lastOpenedAt": "2026-01-02T03:04:05+02:00"
        });
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut value = entry.clone();
            change(&mut value);
            json!({ "version": 1, "entries": [value] }).to_string()
        };
        let accepted = [
            json!({ "version": 1, "entries": [] }).to_string(),
            json!({ "version": 1, "entries": [entry] }).to_string(),
            // Numbers JavaScript reads as the integer 1.
            r#"{"version":1.0,"entries":[]}"#.to_owned(),
            r#"{"version":1e0,"entries":[]}"#.to_owned(),
            // A repeated key keeps its last value.
            r#"{"version":7,"version":1,"entries":[]}"#.to_owned(),
            with(&|value| value["name"] = json!("n".repeat(512))),
            with(&|value| value["name"] = json!("😀".repeat(256))),
        ];
        for text in accepted {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("recent.json");
            std::fs::write(&path, &text).unwrap();
            store(path).list().await.unwrap();
            assert_eq!(
                corrupt_copies(root.path(), "recent.json"),
                Vec::<String>::new(),
                "{text}"
            );
        }
        let fifty_one: Vec<_> = (0..51)
            .map(|index| json!({ "id": repository_id(index), "name": "n", "path": "/p", "lastOpenedAt": "2026-01-02T03:04:05Z" }))
            .collect();
        let rejected = [
            "{broken".to_owned(),
            "null".to_owned(),
            "[]".to_owned(),
            "\u{feff}{\"version\":1,\"entries\":[]}".to_owned(),
            json!({ "version": 2, "entries": [] }).to_string(),
            json!({ "version": "1", "entries": [] }).to_string(),
            json!({ "version": 1 }).to_string(),
            json!({ "version": 1, "entries": [], "extra": true }).to_string(),
            json!({ "version": 1, "entries": fifty_one }).to_string(),
            with(&|value| value["id"] = json!(format!("repo-{}", "A".repeat(64)))),
            with(&|value| value["name"] = json!("")),
            // The bound is 512 code points, which is how zod measures it: 512 emoji fit, 513 do not.
            with(&|value| value["name"] = json!("😀".repeat(513))),
            with(&|value| value["path"] = json!("relative")),
            with(&|value| value["path"] = json!("/a\u{0}b")),
            with(&|value| value["lastOpenedAt"] = json!("2026-01-02T03:04Z")),
            with(&|value| value["lastOpenedAt"] = json!("2026-02-30T03:04:05Z")),
            with(&|value| value["extra"] = json!(1)),
            with(&|value| {
                value.as_object_mut().unwrap().remove("name");
            }),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("recent.json");
            std::fs::write(&path, &text).unwrap();
            assert_eq!(store(path.clone()).list().await.unwrap(), Vec::new(), "{text}");
            let kept = corrupt_copies(root.path(), "recent.json");
            assert_eq!(kept.len(), 1, "{text}");
            assert_eq!(std::fs::read_to_string(root.path().join(&kept[0])).unwrap(), text);
            assert!(!path.exists());
        }
    }

    #[test]
    fn date_times_match_the_contract() {
        for (value, valid) in [
            ("2026-01-02T03:04:05.678Z", true),
            ("2026-01-02T03:04:05Z", true),
            ("2026-01-02T03:04Z", false),
            ("2026-01-02T03:04:05+02:00", true),
            ("2026-01-02T03:04:05.1+0200", false),
            ("2026-02-30T03:04:05Z", false),
            ("2026-01-02t03:04:05z", false),
            ("2026-01-02T03:04:05Z\n", false),
            ("2026-01-02T24:00:00Z", false),
            ("2026-01-02T03:04:05-23:59", true),
            ("2024-02-29T00:00:00Z", true),
            ("2023-02-29T00:00:00Z", false),
            ("2026-01-02T03:04:05,5Z", false),
            ("٢٠٢٦-01-02T03:04:05Z", false),
        ] {
            assert_eq!(is_offset_datetime(value), valid, "{value:?}");
        }
        assert!(is_offset_datetime(&now_iso()));
    }

    #[tokio::test]
    async fn a_path_is_available_missing_or_not_a_directory() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, "content").unwrap();
        assert_eq!(
            recent_path_status(&root.path().to_string_lossy()).await,
            RecentPathStatus::Available
        );
        assert_eq!(
            recent_path_status(&file.to_string_lossy()).await,
            RecentPathStatus::NotDirectory
        );
        assert_eq!(
            recent_path_status(&root.path().join("absent").to_string_lossy()).await,
            RecentPathStatus::Missing
        );
        assert_eq!(recent_path_status("").await, RecentPathStatus::Missing);
        assert_eq!(
            serde_json::to_value([
                RecentPathStatus::Available,
                RecentPathStatus::Missing,
                RecentPathStatus::NotDirectory
            ])
            .unwrap(),
            json!(["available", "missing", "not-directory"])
        );
    }
}
