//! The Git executable the user selected in Preferences.
//!
//! A selected executable applies at the next start, so running operations keep the Git instance
//! they began with. A selection is saved only after the executable has reported a supported Git
//! version. A settings file that cannot be understood is set aside, where the recovery of the
//! workspace lists it, and the default Git is used; one that cannot be read at the moment is
//! reported and left in place.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::capabilities::{git_capabilities, MINIMUM_GIT_VERSION};
use super::environment::Environment;
use super::runner::{GitRun, GitRunner, GitRunnerOptions};
use super::trust_store::read_document;
use crate::error::{Error, ErrorCode, Result};
use crate::ipc::strict::nullable;
use crate::ipc::validate::{max_len, Validate, Validation};
use crate::storage::write_atomic;
use crate::stores::support::quarantine_document;

const MAX_DOCUMENT_UNITS: usize = 8192;
const MAX_EXECUTABLE_UNITS: usize = 4096;
const MAX_REVISION_UNITS: usize = 64;
/// The revision of a profile that has never saved a selection.
const INITIAL_REVISION: &str = "initial";

/// `gitInstanceSchema`: the selected executable and the revision of the stored selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitInstance {
    /// An absolute path, or `None` to use the Git found on the search path. The key itself is
    /// required in a request.
    #[serde(deserialize_with = "nullable")]
    pub executable: Option<String>,
    /// Changes with every save, so a Preferences window that shows an older selection cannot
    /// overwrite a newer one.
    pub revision: String,
}

impl Validate for GitInstance {
    fn validate(&self) -> Validation {
        if let Some(executable) = &self.executable {
            max_len(executable, MAX_EXECUTABLE_UNITS, "executable")?;
        }
        max_len(&self.revision, MAX_REVISION_UNITS, "revision")
    }
}

#[derive(Serialize)]
struct Document<'a> {
    version: u8,
    executable: Option<&'a str>,
    revision: &'a str,
}

/// Whether `path` is absolute in the sense the selection was always checked: rooted on POSIX; on
/// Windows rooted, with or without a drive (`C:\…`, `\…`, `\\server\…`).
fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !cfg!(windows) {
        return bytes.first() == Some(&b'/');
    }
    let separator = |byte: u8| byte == b'/' || byte == b'\\';
    match bytes.first() {
        None => false,
        Some(first) if separator(*first) => true,
        Some(first) => bytes.len() > 2 && first.is_ascii_alphabetic() && bytes[1] == b':' && separator(bytes[2]),
    }
}

/// Accepts exactly `{"version":1,"executable":<absolute path or null>,"revision":<text>}`.
fn parse(text: &str) -> Option<GitInstance> {
    let value: Value = serde_json::from_str(text).ok()?;
    let document = value.as_object()?;
    if document.len() != 3 || document.get("version")?.as_f64() != Some(1.0) {
        return None;
    }
    let executable = match document.get("executable")? {
        Value::Null => None,
        Value::String(executable) => Some(executable.clone()),
        _ => return None,
    };
    let instance = GitInstance {
        executable,
        revision: document.get("revision")?.as_str()?.to_owned(),
    };
    let absolute = instance.executable.as_deref().is_none_or(is_absolute);
    (instance.validate().is_ok() && absolute).then_some(instance)
}

fn unreadable() -> Error {
    Error::unavailable("Git instance settings could not be read. The file has been preserved.")
}

/// The persisted Git executable selection.
pub struct GitInstanceStore {
    path: PathBuf,
    /// One save at a time, in the order the saves were requested.
    writers: tokio::sync::Mutex<()>,
    environment: Option<Environment>,
}

impl GitInstanceStore {
    /// `path` is the settings file. A candidate executable runs with this process's environment.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            writers: tokio::sync::Mutex::new(()),
            environment: None,
        }
    }

    /// Runs a candidate executable with `environment` instead of this process's environment.
    pub fn with_environment(mut self, environment: Environment) -> Self {
        self.environment = Some(environment);
        self
    }

    /// The selected executable, if there is one and the file can be understood. Never changes the
    /// file.
    pub async fn selected(&self) -> Option<String> {
        let text = read_document(&self.path, MAX_DOCUMENT_UNITS).await.ok()??;
        parse(&text)?.executable.filter(|executable| !executable.is_empty())
    }

    /// The stored selection. A missing file is the initial state: no selection, revision
    /// `initial`. So is one that cannot be understood, which is set aside first. Fails with
    /// `UNAVAILABLE` when the file cannot be read or set aside.
    pub async fn read(&self) -> Result<GitInstance> {
        let _turn = self.writers.lock().await;
        self.read_in_turn().await
    }

    /// [`Self::read`] for the holder of `writers`: nothing this store has saved is set aside.
    async fn read_in_turn(&self) -> Result<GitInstance> {
        let document = match read_document(&self.path, MAX_DOCUMENT_UNITS).await {
            Ok(document) => document,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Some(String::new()),
            Err(_) => return Err(unreadable()),
        };
        if let Some(text) = document {
            if let Some(instance) = parse(&text) {
                return Ok(instance);
            }
            quarantine_document(&self.path).await.map_err(|_| unreadable())?;
        }
        Ok(GitInstance {
            executable: None,
            revision: INITIAL_REVISION.to_owned(),
        })
    }

    /// Replaces the selection and returns it with its new revision.
    ///
    /// `input.revision` must be the stored revision (`STALE_SNAPSHOT` otherwise). A selected
    /// executable must be an absolute path (`INVALID_REQUEST`) and must report a supported Git
    /// version when it is run (`GIT_UNAVAILABLE`).
    pub async fn save(&self, input: GitInstance) -> Result<GitInstance> {
        input
            .validate()
            .map_err(|invalid| Error::internal(format!("The Git instance request has an invalid {}.", invalid.0)))?;
        let _turn = self.writers.lock().await;
        if self.read_in_turn().await?.revision != input.revision {
            return Err(Error::stale_snapshot(
                "Git instance settings changed. Reopen Preferences.",
            ));
        }
        if let Some(executable) = &input.executable {
            if !is_absolute(executable) {
                return Err(Error::invalid_request("Choose an absolute Git executable path."));
            }
            if !self.reports_supported_git(executable).await {
                return Err(Error::expected(
                    ErrorCode::GitUnavailable,
                    format!("The selected executable must report Git {MINIMUM_GIT_VERSION} or newer."),
                ));
            }
        }
        let saved = GitInstance {
            executable: input.executable,
            revision: uuid::Uuid::new_v4().to_string(),
        };
        let failed = || Error::operation_failed("Git instance settings could not be saved.");
        let document = serde_json::to_string(&Document {
            version: 1,
            executable: saved.executable.as_deref(),
            revision: &saved.revision,
        })
        .map_err(|_| failed())?;
        write_atomic(&self.path, document.as_bytes())
            .await
            .map_err(|_| failed())?;
        Ok(saved)
    }

    async fn reports_supported_git(&self, executable: &str) -> bool {
        let runner = GitRunner::new(GitRunnerOptions {
            executable: Some(executable.to_owned()),
            environment: self.environment.clone(),
            ..GitRunnerOptions::default()
        });
        match runner.version().await {
            Ok(version) => git_capabilities(&version.version).supported,
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{contract, isolated_environment, temporary_directory, test_runner};

    fn store(path: &std::path::Path) -> GitInstanceStore {
        GitInstanceStore::new(path).with_environment(isolated_environment())
    }

    fn code(error: &Error) -> ErrorCode {
        error.as_expected().expect("an expected failure").code
    }

    #[tokio::test]
    async fn validates_and_persists_git_selection_and_rejects_missing_executables_stale_saves_and_damaged_files() {
        let root = temporary_directory("workbench-f34-");
        let path = root.path().join("instance.json");
        let instances = store(&path);
        let initial = instances.read().await.unwrap();
        assert_eq!(initial.executable, None);
        contract::sample("gitInstanceSchema", &initial);

        let missing = root.path().join("missing-git").to_string_lossy().into_owned();
        let error = instances
            .save(GitInstance {
                executable: Some(missing),
                ..initial.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::GitUnavailable);
        assert_eq!(
            error.to_string(),
            "The selected executable must report Git 2.43.0 or newer."
        );
        let error = instances
            .save(GitInstance {
                executable: Some("relative-git".into()),
                ..initial.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::InvalidRequest);
        assert_eq!(error.to_string(), "Choose an absolute Git executable path.");

        let executable = test_runner().version().await.unwrap().executable;
        let saved = instances
            .save(GitInstance {
                executable: Some(executable.clone()),
                ..initial.clone()
            })
            .await
            .unwrap();
        assert_eq!(saved.executable.as_deref(), Some(executable.as_str()));
        assert_ne!(saved.revision, initial.revision);
        assert_eq!(store(&path).read().await.unwrap(), saved);
        contract::sample("gitInstanceSchema", &saved);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                r#"{{"version":1,"executable":{},"revision":"{}"}}"#,
                serde_json::to_string(&executable).unwrap(),
                saved.revision
            )
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let error = instances
            .save(GitInstance {
                executable: None,
                ..initial.clone()
            })
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::StaleSnapshot);
        assert_eq!(error.to_string(), "Git instance settings changed. Reopen Preferences.");
        let cleared = instances
            .save(GitInstance {
                executable: None,
                ..saved.clone()
            })
            .await
            .unwrap();
        assert_eq!(cleared.executable, None);
        assert_eq!(instances.read().await.unwrap(), cleared);

        // What cannot be read now may be readable later: it is reported and stays where it is.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        for error in [
            instances.read().await.unwrap_err(),
            instances.save(cleared).await.unwrap_err(),
        ] {
            assert_eq!(code(&error), ErrorCode::Unavailable);
            assert_eq!(
                error.to_string(),
                "Git instance settings could not be read. The file has been preserved."
            );
        }
        assert!(path.is_dir());
    }

    #[tokio::test]
    async fn sets_a_damaged_file_aside_and_uses_the_default() {
        let oversized = format!(
            r#"{{"version":1,"executable":null,"revision":"r"{}}}"#,
            " ".repeat(MAX_DOCUMENT_UNITS)
        );
        for damaged in ["damaged", "", &oversized] {
            let root = temporary_directory("workbench-f34-");
            let path = root.path().join("instance.json");
            std::fs::write(&path, damaged).unwrap();
            let instances = store(&path);
            // Looking for the program to run changes nothing.
            assert_eq!(instances.selected().await, None);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged);

            let initial = instances.read().await.unwrap();
            assert_eq!(
                (&initial.executable, initial.revision.as_str()),
                (&None, INITIAL_REVISION)
            );
            let kept: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(kept.len(), 1, "{kept:?}");
            assert!(kept[0].to_string_lossy().contains("instance.json.corrupt-"), "{kept:?}");
            assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), damaged);
            // A new selection can be saved at once.
            let saved = instances.save(initial).await.unwrap();
            assert_eq!(instances.read().await.unwrap(), saved);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_an_executable_that_does_not_report_a_supported_git() {
        use std::os::unix::fs::PermissionsExt;
        let root = temporary_directory("workbench-f34-");
        let instances = store(&root.path().join("instance.json"));
        let initial = instances.read().await.unwrap();
        for (name, script) in [
            ("old-git", "#!/bin/sh\necho 'git version 2.42.9'\n"),
            ("not-git", "#!/bin/sh\necho 'something else 9.9.9'\n"),
            ("failing-git", "#!/bin/sh\necho 'git version 2.55.0'\nexit 1\n"),
        ] {
            let program = root.path().join(name);
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let error = instances
                .save(GitInstance {
                    executable: Some(program.to_string_lossy().into_owned()),
                    ..initial.clone()
                })
                .await
                .unwrap_err();
            assert_eq!(code(&error), ErrorCode::GitUnavailable, "{name}");
        }
        assert!(!root.path().join("instance.json").exists());
        let program = root.path().join("new-git");
        std::fs::write(&program, "#!/bin/sh\necho 'git version 2.43.0'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saved = instances
            .save(GitInstance {
                executable: Some(program.to_string_lossy().into_owned()),
                ..initial
            })
            .await
            .unwrap();
        assert_eq!(instances.read().await.unwrap(), saved);
    }

    #[test]
    fn stored_documents_are_strict() {
        let absolute = if cfg!(windows) {
            r"C:\\Git\\git.exe"
        } else {
            "/usr/bin/git"
        };
        let valid = format!(r#"{{"version":1,"executable":"{absolute}","revision":"r1"}}"#);
        assert!(parse(&valid).is_some());
        assert_eq!(
            parse(r#"{"revision":"r2","executable":null,"version":1.0}"#),
            Some(GitInstance {
                executable: None,
                revision: "r2".into()
            })
        );
        for invalid in [
            "damaged".to_owned(),
            "null".to_owned(),
            r#"{"version":2,"executable":null,"revision":"r"}"#.to_owned(),
            r#"{"executable":null,"revision":"r"}"#.to_owned(),
            r#"{"version":1,"revision":"r"}"#.to_owned(),
            r#"{"version":1,"executable":null,"revision":"r","extra":1}"#.to_owned(),
            r#"{"version":1,"executable":7,"revision":"r"}"#.to_owned(),
            r#"{"version":1,"executable":null,"revision":7}"#.to_owned(),
            r#"{"version":1,"executable":"relative/git","revision":"r"}"#.to_owned(),
            format!(r#"{{"version":1,"executable":null,"revision":"{}"}}"#, "r".repeat(65)),
        ] {
            assert_eq!(parse(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn requests_follow_the_contract_bounds() {
        let request = |value: serde_json::Value| serde_json::from_value::<GitInstance>(value);
        let parsed = request(serde_json::json!({ "executable": null, "revision": "initial" })).unwrap();
        assert!(parsed.validate().is_ok());
        assert!(request(serde_json::json!({ "revision": "initial" })).is_err());
        assert!(request(serde_json::json!({ "executable": null })).is_err());
        assert!(request(serde_json::json!({ "executable": null, "revision": "r", "version": 1 })).is_err());
        let long = GitInstance {
            executable: Some("x".repeat(MAX_EXECUTABLE_UNITS + 1)),
            revision: "r".into(),
        };
        assert!(long.validate().is_err());
        let stale = GitInstance {
            executable: None,
            revision: "r".repeat(MAX_REVISION_UNITS + 1),
        };
        assert!(stale.validate().is_err());
        assert_eq!(
            serde_json::to_value(GitInstance {
                executable: None,
                revision: "initial".into()
            })
            .unwrap(),
            serde_json::json!({ "executable": null, "revision": "initial" })
        );
    }

    #[test]
    fn absolute_paths_are_recognised_per_platform() {
        assert!(!is_absolute(""));
        assert!(!is_absolute("git"));
        assert!(!is_absolute("bin/git"));
        if cfg!(windows) {
            assert!(is_absolute(r"C:\Git\cmd\git.exe"));
            assert!(is_absolute("C:/Git/cmd/git.exe"));
            assert!(is_absolute(r"\\server\share\git.exe"));
            assert!(is_absolute(r"\Git\git.exe"));
            assert!(!is_absolute("C:git.exe"));
        } else {
            assert!(is_absolute("/usr/bin/git"));
            assert!(!is_absolute(r"C:\Git\cmd\git.exe"));
        }
    }
}
