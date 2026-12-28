//! Profile files: small, versioned JSON documents the application owns.
//!
//! Writers are serialized, every write replaces the file atomically with owner-only permissions,
//! and a file that cannot be understood is renamed aside and kept, never overwritten or deleted.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::error::{Error, Result};

/// Largest profile document that is read. Anything bigger is treated as invalid and retained.
pub const MAX_PROFILE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// A unique sibling path for a temporary or retained copy of `path`.
pub fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(format!(".{suffix}"));
    path.with_file_name(name)
}

/// Writes `contents` to `path` by creating a private temporary sibling and renaming it over the
/// destination, so a reader never sees a partial file and a crash leaves the previous version.
pub async fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temporary = sibling_path(path, &format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, contents).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

/// Blocking variant of [`write_atomic`], for the window-state write at close.
pub fn write_atomic_blocking(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = sibling_path(path, &format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.flush()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Reads a bounded UTF-8 file. `Ok(None)` means the file does not exist.
pub async fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Option<String>> {
    let details = match tokio::fs::metadata(path).await {
        Ok(details) => details,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if details.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "The file exceeds its size limit.",
        ));
    }
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

type Validate<T> = Arc<dyn Fn(&T) -> std::result::Result<(), String> + Send + Sync>;
type Migrate = Arc<dyn Fn(Value) -> Value + Send + Sync>;

/// One profile document of type `T`.
///
/// The first read loads and validates the file; later reads return the cached value. A missing file
/// yields the defaults. An unreadable document (bad JSON, wrong shape, failed validation, too big)
/// is renamed to `<name>.corrupt-<uuid>` and the defaults are used, so the original stays available
/// for recovery. Any other I/O failure is returned and leaves the file untouched.
pub struct JsonFile<T> {
    path: PathBuf,
    state: Mutex<Option<T>>,
    defaults: Arc<dyn Fn() -> T + Send + Sync>,
    validate: Validate<T>,
    migrate: Migrate,
}

impl<T> JsonFile<T>
where
    T: Clone + Serialize + DeserializeOwned + Send + 'static,
{
    pub fn new(path: impl Into<PathBuf>, defaults: impl Fn() -> T + Send + Sync + 'static) -> Self {
        Self {
            path: path.into(),
            state: Mutex::new(None),
            defaults: Arc::new(defaults),
            validate: Arc::new(|_| Ok(())),
            migrate: Arc::new(|value| value),
        }
    }

    /// Checks the bounds serde cannot express (lengths, ranges, cross-field rules). The same check
    /// runs on every loaded document and before every write.
    pub fn with_validation(
        mut self,
        validate: impl Fn(&T) -> std::result::Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.validate = Arc::new(validate);
        self
    }

    /// Upgrades an older on-disk shape before it is deserialized.
    pub fn with_migration(mut self, migrate: impl Fn(Value) -> Value + Send + Sync + 'static) -> Self {
        self.migrate = Arc::new(migrate);
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A copy of the current document.
    pub async fn read(&self) -> Result<T> {
        let mut state = self.state.lock().await;
        self.load(&mut state).await.cloned()
    }

    /// Applies `change` to a copy, validates the result and saves it. The cached document changes
    /// only after the file was replaced, so a failed write leaves memory and disk in agreement.
    pub async fn update<R>(&self, change: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
        let mut state = self.state.lock().await;
        let mut next = self.load(&mut state).await?.clone();
        let outcome = change(&mut next)?;
        (self.validate)(&next).map_err(Error::internal)?;
        let mut text = serde_json::to_string_pretty(&next)?;
        text.push('\n');
        write_atomic(&self.path, text.as_bytes()).await?;
        *state = Some(next);
        Ok(outcome)
    }

    async fn load<'a>(&self, state: &'a mut Option<T>) -> Result<&'a T> {
        if state.is_none() {
            let loaded = match read_bounded(&self.path, MAX_PROFILE_FILE_BYTES).await {
                Ok(None) => (self.defaults)(),
                Ok(Some(text)) => match self.parse(&text) {
                    Some(value) => value,
                    None => self.retain_invalid().await?,
                },
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => self.retain_invalid().await?,
                Err(error) => return Err(error.into()),
            };
            *state = Some(loaded);
        }
        Ok(state.as_ref().expect("the document was just loaded"))
    }

    fn parse(&self, text: &str) -> Option<T> {
        let raw: Value = serde_json::from_str(text).ok()?;
        let value: T = serde_json::from_value((self.migrate)(raw)).ok()?;
        (self.validate)(&value).ok()?;
        Some(value)
    }

    async fn retain_invalid(&self) -> Result<T> {
        let retained = sibling_path(&self.path, &format!("corrupt-{}", uuid::Uuid::new_v4()));
        tokio::fs::rename(&self.path, retained).await?;
        Ok((self.defaults)())
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Settings {
        version: u32,
        names: Vec<String>,
    }

    fn file(directory: &Path) -> JsonFile<Settings> {
        JsonFile::new(directory.join("nested").join("settings.json"), || Settings {
            version: 1,
            names: Vec::new(),
        })
        .with_validation(|settings| {
            if settings.names.len() <= 2 {
                Ok(())
            } else {
                Err("Too many names.".into())
            }
        })
    }

    fn retained(directory: &Path) -> Vec<String> {
        std::fs::read_dir(directory.join("nested"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".corrupt-"))
            .collect()
    }

    #[tokio::test]
    async fn a_missing_file_yields_defaults_and_an_update_creates_it() {
        let directory = tempfile::tempdir().unwrap();
        let settings = file(directory.path());
        assert_eq!(settings.read().await.unwrap().names, Vec::<String>::new());
        settings
            .update(|value| {
                value.names.push("one".into());
                Ok(())
            })
            .await
            .unwrap();
        let text = std::fs::read_to_string(settings.path()).unwrap();
        assert_eq!(text, "{\n  \"version\": 1,\n  \"names\": [\n    \"one\"\n  ]\n}\n");
        // A second instance sees what the first one saved.
        assert_eq!(file(directory.path()).read().await.unwrap().names, ["one"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(settings.path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn an_invalid_document_is_retained_and_replaced_by_defaults() {
        for invalid in [
            "not json",
            r#"{"version":1,"names":["a"],"extra":true}"#,
            r#"{"version":1,"names":["a","b","c"]}"#,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let settings = file(directory.path());
            std::fs::create_dir_all(settings.path().parent().unwrap()).unwrap();
            std::fs::write(settings.path(), invalid).unwrap();
            assert_eq!(settings.read().await.unwrap().names, Vec::<String>::new());
            let kept = retained(directory.path());
            assert_eq!(kept.len(), 1, "{invalid} must be kept");
            let original = directory.path().join("nested").join(&kept[0]);
            assert_eq!(std::fs::read_to_string(original).unwrap(), invalid);
        }
    }

    #[tokio::test]
    async fn a_rejected_change_leaves_memory_and_disk_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let settings = file(directory.path());
        settings
            .update(|value| {
                value.names.push("one".into());
                Ok(())
            })
            .await
            .unwrap();
        let rejected = settings
            .update(|value| {
                value.names.extend(["two".into(), "three".into()]);
                Ok(())
            })
            .await;
        assert!(rejected.is_err());
        let refused = settings
            .update(|_| Err::<(), _>(Error::stale_snapshot("Changed.")))
            .await;
        assert!(refused.unwrap_err().is_expected());
        assert_eq!(settings.read().await.unwrap().names, ["one"]);
        assert_eq!(file(directory.path()).read().await.unwrap().names, ["one"]);
    }

    #[tokio::test]
    async fn older_shapes_are_migrated_before_validation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"version":0,"name":"legacy"}"#).unwrap();
        let settings: JsonFile<Settings> = JsonFile::new(&path, || Settings {
            version: 1,
            names: Vec::new(),
        })
        .with_migration(|value| match value.get("name").and_then(Value::as_str) {
            Some(name) => serde_json::json!({ "version": 1, "names": [name] }),
            None => value,
        });
        assert_eq!(
            settings.read().await.unwrap(),
            Settings {
                version: 1,
                names: vec!["legacy".into()]
            }
        );
    }

    #[tokio::test]
    async fn concurrent_updates_are_serialized() {
        let directory = tempfile::tempdir().unwrap();
        let settings = Arc::new(JsonFile::new(directory.path().join("counter.json"), || 0_u32));
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let settings = Arc::clone(&settings);
                tokio::spawn(async move {
                    settings
                        .update(|value| {
                            *value += 1;
                            Ok(())
                        })
                        .await
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(settings.read().await.unwrap(), 20);
    }
}
