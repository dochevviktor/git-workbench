use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitRunner, GitRunnerOptions, GitVersion};
use crate::testing::contract::sample;
use crate::testing::{isolated_environment, temporary_directory};

/// A repository on `main` and a global configuration with an identity and an unrelated alias.
struct Fixture {
    root: TempDir,
    /// The global configuration every command of the fixture's runner sees.
    global: PathBuf,
    cwd: PathBuf,
    /// The repository's own configuration file.
    path: PathBuf,
    runner: Arc<GitRunner>,
}

impl Fixture {
    async fn new() -> Self {
        let root = temporary_directory("workbench-f34-");
        let global = root.path().join("global");
        std::fs::write(
            &global,
            "[user]\n name = Global Author\n email = global@example.test\n[alias]\n retained = status\n",
        )
        .unwrap();
        let mut environment = isolated_environment();
        environment.set("GIT_CONFIG_GLOBAL", global.clone().into_os_string());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        let runner = Arc::new(GitRunner::new(GitRunnerOptions {
            environment: Some(environment),
            ..GitRunnerOptions::default()
        }));
        let cwd = root.path().join("repo");
        std::fs::create_dir(&cwd).unwrap();
        let path = cwd.join(".git").join("config");
        let fixture = Self {
            root,
            global,
            cwd,
            path,
            runner,
        };
        fixture.run(&["init", "-q", "-b", "main"]).await;
        fixture
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    async fn run(&self, args: &[&str]) -> String {
        self.run_in(&self.cwd, args).await
    }

    async fn run_in(&self, directory: &Path, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        match self.runner.run(&args, RunOptions::new(directory)).await {
            Ok(result) => result.text().trim_end().to_owned(),
            Err(error) => {
                let detail = error
                    .git_command()
                    .map(|command| command.stderr.clone())
                    .unwrap_or_else(|| error.to_string());
                panic!("git {args:?} failed: {detail}")
            }
        }
    }

    /// The repository's settings as the dialog reads them.
    async fn read(&self) -> GitSettings {
        read_git_settings(&*self.runner, Some("repo"), &self.cwd, &self.path)
            .await
            .unwrap()
    }

    async fn read_global(&self, cwd: &Path) -> GitSettings {
        read_git_settings(&*self.runner, None, cwd, &self.global).await.unwrap()
    }

    async fn save(&self, request: &SaveGitSettings) -> Result<GitSettings> {
        save_git_settings(&*self.runner, &self.cwd, &self.path, request).await
    }

    async fn save_global(&self, cwd: &Path, request: &SaveGitSettings) -> Result<GitSettings> {
        save_git_settings(&*self.runner, cwd, &self.global, request).await
    }
}

/// A save that changes nothing: the values of a reading, with its snapshot.
fn input(settings: &GitSettings) -> SaveGitSettings {
    SaveGitSettings {
        id: settings.id.clone(),
        snapshot: settings.snapshot.clone(),
        name: settings.name.clone(),
        email: settings.email.clone(),
        issue_rule: settings.issue_rule.clone(),
        options: None,
    }
}

fn option(key: GitOptionKey, value: Option<&str>) -> GitOption {
    GitOption {
        key,
        value: value.map(str::to_owned),
    }
}

fn effective(settings: &GitSettings, key: GitOptionKey) -> &GitSettingsField {
    &settings
        .options
        .as_ref()
        .unwrap()
        .iter()
        .find(|entry| entry.key == key)
        .unwrap()
        .effective
}

fn code(error: &Error) -> ErrorCode {
    error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected failure, not {error:?}"))
        .code
}

fn lock_of(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.lock", path.display()))
}

#[tokio::test]
async fn atomically_saves_global_signing_and_template_defaults_and_repository_overrides_while_retaining_unrelated_values(
) {
    let f = Fixture::new().await;
    let template = f.root().join("message template.txt");
    std::fs::write(&template, "Reviewed subject\n\nBody\n").unwrap();
    let template = template.to_string_lossy().into_owned();
    let global = f.read_global(&f.cwd).await;
    sample("gitSettingsSchema", &global);
    let key = "A".repeat(40);
    let defaults = SaveGitSettings {
        options: Some(vec![
            option(GitOptionKey::UserSigningKey, Some(&key)),
            option(GitOptionKey::CommitGpgSign, Some("true")),
            option(GitOptionKey::TagGpgSign, Some("false")),
            option(GitOptionKey::CommitTemplate, Some(&template)),
        ]),
        ..input(&global)
    };
    sample("saveGitSettingsSchema", &defaults);
    let saved = f.save_global(&f.cwd, &defaults).await.unwrap();
    sample("gitSettingsSchema", &saved);
    assert_eq!(f.run(&["config", "--bool", "commit.gpgsign"]).await, "true");
    assert_eq!(f.run(&["config", "commit.template"]).await, template);
    assert_eq!(f.run(&["config", "alias.retained"]).await, "status");
    let local = f.read().await;
    let signing = effective(&local, GitOptionKey::UserSigningKey);
    assert_eq!(signing.value.as_deref(), Some(key.as_str()));
    assert_eq!(signing.scope.as_deref(), Some("global"));
    let disabled = SaveGitSettings {
        options: Some(vec![option(GitOptionKey::CommitGpgSign, Some("false"))]),
        ..input(&local)
    };
    f.save(&disabled).await.unwrap();
    assert_eq!(f.run(&["config", "--bool", "commit.gpgsign"]).await, "false");
    let inherited = SaveGitSettings {
        options: Some(vec![option(GitOptionKey::CommitGpgSign, None)]),
        ..input(&f.read().await)
    };
    sample("saveGitSettingsSchema", &inherited);
    f.save(&inherited).await.unwrap();
    assert_eq!(f.run(&["config", "--bool", "commit.gpgsign"]).await, "true");
    let before = std::fs::read(&f.global).unwrap();
    let no_op = f.read_global(&f.cwd).await;
    f.save_global(&f.cwd, &input(&no_op)).await.unwrap();
    assert_eq!(std::fs::read(&f.global).unwrap(), before);
    f.run(&["config", "--global", "tag.gpgsign", "yes"]).await;
    let outdated = SaveGitSettings {
        options: Some(vec![option(GitOptionKey::CommitTemplate, None)]),
        ..input(&no_op)
    };
    let error = f.save_global(&f.cwd, &outdated).await.unwrap_err();
    assert_eq!(code(&error), ErrorCode::StaleSnapshot);
    assert!(error.to_string().contains("changed outside"));
}

#[tokio::test]
async fn does_not_remove_a_new_writer_lock_acquired_immediately_after_publishing() {
    let f = Fixture::new().await;
    // Stands in for another writer that takes the lock the moment the new file is in place.
    fn next_writer(destination: &Path) {
        std::fs::write(lock_of(destination), "next writer").unwrap();
    }
    let request = SaveGitSettings {
        name: Some("Published".to_owned()),
        ..input(&f.read().await)
    };
    save(&*f.runner, &f.cwd, &f.path, &request, next_writer).await.unwrap();
    assert_eq!(std::fs::read_to_string(lock_of(&f.path)).unwrap(), "next writer");
    assert_eq!(f.run(&["config", "--local", "user.name"]).await, "Published");
}

#[tokio::test]
async fn reads_without_mutation_and_atomically_saves_identity_preserving_unrelated_configuration() {
    let f = Fixture::new().await;
    let bytes = std::fs::read(&f.path).unwrap();
    let before = f.read().await;
    sample("gitSettingsSchema", &before);
    assert_eq!(before.effective_name.value.as_deref(), Some("Global Author"));
    assert_eq!(before.effective_name.scope.as_deref(), Some("global"));
    assert_eq!(std::fs::read(&f.path).unwrap(), bytes);
    f.save(&input(&before)).await.unwrap();
    assert_eq!(std::fs::read(&f.path).unwrap(), bytes);
    let identity = SaveGitSettings {
        name: Some("Local Café".to_owned()),
        email: Some("local@example.test".to_owned()),
        ..input(&before)
    };
    sample("saveGitSettingsSchema", &identity);
    let saved = f.save(&identity).await.unwrap();
    sample("gitSettingsSchema", &saved);
    assert_eq!(saved.effective_name.value.as_deref(), Some("Local Café"));
    assert_eq!(saved.effective_name.scope.as_deref(), Some("local"));
    assert_eq!(f.run(&["config", "--get", "core.repositoryformatversion"]).await, "0");
    assert!(f
        .run(&["var", "GIT_AUTHOR_IDENT"])
        .await
        .contains("Local Café <local@example.test>"));
    let removed = f
        .save(&SaveGitSettings {
            name: None,
            email: None,
            ..input(&saved)
        })
        .await
        .unwrap();
    assert_eq!(removed.effective_name.value.as_deref(), Some("Global Author"));
    assert!(std::fs::read_to_string(&f.global)
        .unwrap()
        .contains("retained = status"));
}

#[tokio::test]
async fn global_edits_affect_inheritance_across_repositories_and_local_values_remain_isolated() {
    let f = Fixture::new().await;
    let second = f.root().join("second");
    std::fs::create_dir(&second).unwrap();
    f.run_in(&second, &["init", "-q"]).await;
    f.save(&SaveGitSettings {
        name: Some("Local".to_owned()),
        email: None,
        ..input(&f.read().await)
    })
    .await
    .unwrap();
    let global = f.read_global(f.root()).await;
    f.save_global(
        f.root(),
        &SaveGitSettings {
            name: Some("Changed global".to_owned()),
            email: Some("new@example.test".to_owned()),
            ..input(&global)
        },
    )
    .await
    .unwrap();
    assert_eq!(f.read().await.effective_name.value.as_deref(), Some("Local"));
    let other = read_git_settings(&*f.runner, Some("second"), &second, &second.join(".git").join("config"))
        .await
        .unwrap();
    assert_eq!(other.effective_name.value.as_deref(), Some("Changed global"));
    assert_eq!(other.effective_email.value.as_deref(), Some("new@example.test"));
    assert_eq!(f.run(&["config", "--global", "alias.retained"]).await, "status");
}

#[tokio::test]
async fn shares_repository_configuration_with_linked_worktrees_without_erasing_worktree_overrides() {
    let f = Fixture::new().await;
    f.run(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "--allow-empty",
        "-qm",
        "Initial",
    ])
    .await;
    let linked = f.root().join("linked");
    f.run(&["worktree", "add", "-qb", "linked", &linked.to_string_lossy()])
        .await;
    let before = f.read().await;
    f.save(&SaveGitSettings {
        name: Some("Shared".to_owned()),
        email: Some("shared@example.test".to_owned()),
        ..input(&before)
    })
    .await
    .unwrap();
    let read_linked = || async {
        read_git_settings(&*f.runner, Some("linked"), &linked, &f.path)
            .await
            .unwrap()
    };
    assert_eq!(read_linked().await.effective_name.value.as_deref(), Some("Shared"));
    f.run(&["config", "extensions.worktreeConfig", "true"]).await;
    f.run_in(&linked, &["config", "--worktree", "user.name", "Worktree"])
        .await;
    let settings = read_linked().await;
    assert_eq!(settings.effective_name.scope.as_deref(), Some("worktree"));
    sample("gitSettingsSchema", &settings);
    let result = save_git_settings(
        &*f.runner,
        &linked,
        &f.path,
        &SaveGitSettings {
            name: None,
            email: None,
            ..input(&settings)
        },
    )
    .await
    .unwrap();
    assert_eq!(result.effective_name.value.as_deref(), Some("Worktree"));
    assert_eq!(f.read().await.effective_name.value.as_deref(), Some("Global Author"));
}

#[tokio::test]
async fn rejects_stale_writes_locks_and_invalid_fields_without_losing_either_identity_field() {
    let f = Fixture::new().await;
    let before = f.read().await;
    f.run(&["config", "alias.external", "status"]).await;
    let stale = f
        .save(&SaveGitSettings {
            name: Some("Stale".to_owned()),
            ..input(&before)
        })
        .await
        .unwrap_err();
    assert_eq!(code(&stale), ErrorCode::StaleSnapshot);
    assert_eq!(
        stale.to_string(),
        "Settings changed outside this dialog. Reload settings before saving."
    );
    let current = f.read().await;
    std::fs::write(lock_of(&f.path), "external lock").unwrap();
    let locked = f
        .save(&SaveGitSettings {
            name: Some("Locked".to_owned()),
            ..input(&current)
        })
        .await
        .unwrap_err();
    assert_eq!(code(&locked), ErrorCode::OperationFailed);
    assert_eq!(
        locked.to_string(),
        "Cannot lock configuration. Check permissions or another Git settings writer."
    );
    assert_eq!(std::fs::read_to_string(lock_of(&f.path)).unwrap(), "external lock");
    assert_eq!(f.read().await.name, None);
    let invalid_name = SaveGitSettings {
        name: Some("Bad\nName".to_owned()),
        ..input(&current)
    };
    assert!(invalid_name.validate().is_err());
    let invalid_email = SaveGitSettings {
        email: Some("invalid".to_owned()),
        ..input(&current)
    };
    assert!(invalid_email.validate().is_err());
    assert!(input(&current).validate().is_ok());
}

#[tokio::test]
async fn tracks_inherited_include_changes_and_edits_only_the_explicit_destination() {
    let f = Fixture::new().await;
    let included = f.root().join("identity");
    std::fs::write(&included, "[user]\n name = Included\n").unwrap();
    f.run(&[
        "config",
        "--file",
        &f.global.to_string_lossy(),
        "include.path",
        &included.to_string_lossy(),
    ])
    .await;
    let before = f.read().await;
    assert_eq!(
        before.effective_name.origin,
        Some(format!("file:{}", included.display()))
    );
    std::fs::write(&included, "[user]\n name = Externally changed\n").unwrap();
    let stale = f
        .save(&SaveGitSettings {
            name: Some("Local".to_owned()),
            ..input(&before)
        })
        .await
        .unwrap_err();
    assert_eq!(code(&stale), ErrorCode::StaleSnapshot);
    assert!(std::fs::read_to_string(&included)
        .unwrap()
        .contains("Externally changed"));
}

/// Fails the command that would write the email address into the private copy.
struct FailingEmail {
    inner: Arc<GitRunner>,
}

#[async_trait]
impl GitRun for FailingEmail {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if args.iter().any(|value| value == "--replace-all") && args.iter().any(|value| value == "user.email") {
            return Err(Error::internal("Injected preparation failure"));
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn does_not_partially_publish_identity_when_preparing_the_second_field_fails() {
    let f = Fixture::new().await;
    let original = std::fs::read(&f.path).unwrap();
    let failing = FailingEmail {
        inner: Arc::clone(&f.runner),
    };
    let request = SaveGitSettings {
        name: Some("First".to_owned()),
        email: Some("second@example.test".to_owned()),
        ..input(&f.read().await)
    };
    let error = save_git_settings(&failing, &f.cwd, &f.path, &request)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Injected"));
    assert_eq!(std::fs::read(&f.path).unwrap(), original);
    assert_eq!(
        std::fs::read(lock_of(&f.path)).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

// Whether the commit inspector may call the settings channels is the IPC layer's policy and is
// tested there.
#[tokio::test]
async fn persists_issue_rules_and_rejects_unsafe_destinations() {
    let f = Fixture::new().await;
    let issue_rule = IssueRule {
        prefix: "BUG-".to_owned(),
        url: "https://example.test/issues/{id}".to_owned(),
    };
    sample("issueRuleSchema", &issue_rule);
    let request = SaveGitSettings {
        issue_rule: Some(issue_rule.clone()),
        ..input(&f.read().await)
    };
    sample("saveGitSettingsSchema", &request);
    f.save(&request).await.unwrap();
    let stored = f.read().await;
    assert_eq!(stored.issue_rule, Some(issue_rule.clone()));
    sample("gitSettingsSchema", &stored);
    assert_eq!(
        f.run(&["config", "--local", "gitworkbench.issueRule"]).await,
        r#"{"prefix":"BUG-","url":"https://example.test/issues/{id}"}"#
    );
    for url in [
        "javascript:alert(1)",
        "https://user:secret@example.test/{id}",
        "https://{id}.test/",
        "https://example.test/",
    ] {
        let unsafe_rule = IssueRule {
            url: url.to_owned(),
            ..issue_rule.clone()
        };
        assert!(unsafe_rule.validate().is_err(), "{url}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn resolves_global_write_scope_and_preserves_symlink_destinations() {
    let f = Fixture::new().await;
    let home = f.root().join("home");
    std::fs::create_dir_all(home.join(".config").join("git")).unwrap();
    let xdg = home.join(".config").join("git").join("config");
    std::fs::write(&xdg, "").unwrap();
    let environment = Environment::from_pairs([("HOME", home.clone().into_os_string())]);
    assert_eq!(global_config_path(&environment).await.unwrap(), xdg);
    let link = home.join(".gitconfig");
    std::os::unix::fs::symlink(&f.global, &link).unwrap();
    assert_eq!(global_config_path(&environment).await.unwrap(), link);
    let settings = read_git_settings(&*f.runner, None, f.root(), &link).await.unwrap();
    assert_eq!(settings.path, f.global.to_string_lossy());
    save_git_settings(
        &*f.runner,
        f.root(),
        &link,
        &SaveGitSettings {
            name: Some("Through link".to_owned()),
            ..input(&settings)
        },
    )
    .await
    .unwrap();
    assert!(std::fs::read_to_string(&f.global).unwrap().contains("Through link"));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
}

#[tokio::test]
async fn finds_gits_global_write_destination() {
    let root = temporary_directory("workbench-f34-global-");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home_text = home.clone().into_os_string();
    // Neither file exists: Git would create the one in the home directory.
    let plain = Environment::from_pairs([("HOME", home_text.clone())]);
    assert_eq!(global_config_path(&plain).await.unwrap(), home.join(".gitconfig"));
    // Empty variables mean to Git what they mean here: `git var GIT_CONFIG_GLOBAL` lists the same.
    #[cfg(unix)]
    {
        let mut empty = Environment::from_pairs([("HOME", std::ffi::OsString::new())]);
        empty.set("XDG_CONFIG_HOME", root.path().join("absent").into_os_string());
        assert_eq!(global_config_path(&empty).await.unwrap(), PathBuf::from("/.gitconfig"));
        let configuration = home.join(".config").join("git").join("config");
        std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
        std::fs::write(&configuration, "").unwrap();
        let mut unset = plain.clone();
        unset.set("XDG_CONFIG_HOME", "");
        assert_eq!(global_config_path(&unset).await.unwrap(), configuration);
        std::fs::remove_file(&configuration).unwrap();
    }
    // An existing XDG file is used, also in a relocated configuration directory.
    let xdg_home = root.path().join("xdg");
    std::fs::create_dir_all(xdg_home.join("git")).unwrap();
    std::fs::write(xdg_home.join("git").join("config"), "").unwrap();
    let mut relocated = Environment::from_pairs([("HOME", home_text.clone())]);
    relocated.set("XDG_CONFIG_HOME", xdg_home.clone().into_os_string());
    assert_eq!(
        global_config_path(&relocated).await.unwrap(),
        xdg_home.join("git").join("config")
    );
    // The file in the home directory wins once it exists.
    std::fs::write(home.join(".gitconfig"), "").unwrap();
    assert_eq!(global_config_path(&relocated).await.unwrap(), home.join(".gitconfig"));
    // An explicit override wins over both, whether or not it exists, and is made absolute.
    let explicit = root.path().join("elsewhere").join("config");
    let mut overridden = relocated.clone();
    overridden.set(
        "GIT_CONFIG_GLOBAL",
        root.path().join("elsewhere/./x/../config").into_os_string(),
    );
    assert_eq!(global_config_path(&overridden).await.unwrap(), explicit);
    overridden.set("GIT_CONFIG_GLOBAL", "relative/config");
    assert_eq!(
        global_config_path(&overridden).await.unwrap(),
        std::env::current_dir().unwrap().join("relative/config")
    );
    // An empty override is no override.
    overridden.set("GIT_CONFIG_GLOBAL", "");
    assert_eq!(global_config_path(&overridden).await.unwrap(), home.join(".gitconfig"));
}

#[tokio::test]
async fn reads_an_absent_or_empty_destination_as_unset_and_creates_it_on_save() {
    let f = Fixture::new().await;
    let absent = f.root().join("absent").join("config");
    let settings = read_git_settings(&*f.runner, None, f.root(), &absent).await.unwrap();
    assert_eq!(settings.path, absent.to_string_lossy());
    assert_eq!((settings.name.as_deref(), settings.email.as_deref()), (None, None));
    // What Git uses still comes from the configured global file.
    assert_eq!(settings.effective_name.value.as_deref(), Some("Global Author"));
    assert!(settings
        .options
        .as_ref()
        .unwrap()
        .iter()
        .map(|entry| entry.key)
        .eq(GIT_OPTION_KEYS));
    assert!(settings
        .options
        .as_ref()
        .unwrap()
        .iter()
        .all(|entry| entry.value.is_none() && entry.effective.value.is_none()));
    sample("gitSettingsSchema", &settings);
    // The directory of the lock does not exist, so the destination cannot be locked.
    let request = SaveGitSettings {
        name: Some("New".to_owned()),
        ..input(&settings)
    };
    let error = save_git_settings(&*f.runner, f.root(), &absent, &request)
        .await
        .unwrap_err();
    assert_eq!(code(&error), ErrorCode::OperationFailed);
    std::fs::create_dir(absent.parent().unwrap()).unwrap();
    let created = save_git_settings(&*f.runner, f.root(), &absent, &request)
        .await
        .unwrap();
    assert_eq!(created.name.as_deref(), Some("New"));
    assert_eq!(std::fs::read_to_string(&absent).unwrap(), "[user]\n\tname = New\n");
    assert!(!lock_of(&absent).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&absent), 0o600);
        // An existing file keeps its permissions when it is replaced.
        std::fs::set_permissions(&absent, std::fs::Permissions::from_mode(0o640)).unwrap();
        save_git_settings(
            &*f.runner,
            f.root(),
            &absent,
            &SaveGitSettings {
                name: Some("Again".to_owned()),
                ..input(&created)
            },
        )
        .await
        .unwrap();
        assert_eq!(mode(&absent), 0o640);
    }
}

#[tokio::test]
async fn refuses_destinations_that_are_not_small_regular_files_and_invalid_stored_rules() {
    let f = Fixture::new().await;
    let directory = f.root().join("directory");
    std::fs::create_dir(&directory).unwrap();
    let error = read_git_settings(&*f.runner, None, f.root(), &directory)
        .await
        .unwrap_err();
    assert_eq!(code(&error), ErrorCode::OperationFailed);
    assert_eq!(
        error.to_string(),
        "Settings require a regular configuration file smaller than 1 MiB."
    );
    let large = f.root().join("large");
    std::fs::write(&large, vec![b'#'; 1024 * 1024 + 1]).unwrap();
    let error = read_git_settings(&*f.runner, None, f.root(), &large).await.unwrap_err();
    assert_eq!(code(&error), ErrorCode::OperationFailed);
    for stored in [
        "not json",
        r#"{"prefix":"BUG-"}"#,
        r#"{"prefix":"BUG-","url":"http://example.test/{id}"}"#,
        r#"{"prefix":"BUG-","url":"https://example.test/{id}","extra":1}"#,
        r#"["BUG-","https://example.test/{id}"]"#,
    ] {
        f.run(&["config", "gitworkbench.issueRule", stored]).await;
        let error = read_git_settings(&*f.runner, Some("repo"), &f.cwd, &f.path)
            .await
            .unwrap_err();
        assert_eq!(code(&error), ErrorCode::OperationFailed, "{stored}");
        assert_eq!(
            error.to_string(),
            "The repository issue-link rule is invalid. Correct gitworkbench.issueRule in Git configuration."
        );
    }
    // The global scope has no issue rule: one stored there is not read, and none can be saved.
    let global = f.read_global(&f.cwd).await;
    let error = f
        .save_global(
            &f.cwd,
            &SaveGitSettings {
                issue_rule: Some(IssueRule {
                    prefix: "BUG-".to_owned(),
                    url: "https://example.test/{id}".to_owned(),
                }),
                ..input(&global)
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code(&error), ErrorCode::InvalidRequest);
    assert_eq!(error.to_string(), "Issue links belong to a repository.");
}

#[tokio::test]
async fn shows_the_start_of_a_very_long_value_and_never_writes_it() {
    let f = Fixture::new().await;
    let long = "n".repeat(5_000);
    f.run(&["config", "user.name", &long]).await;
    f.run(&["config", "commit.template", &long]).await;
    let settings = f.read().await;
    sample("gitSettingsSchema", &settings);
    let shown = format!("{}…", "n".repeat(4_095));
    assert_eq!(settings.name.as_ref(), Some(&shown));
    assert_eq!(settings.effective_name.value.as_ref(), Some(&shown));
    let template = effective(&settings, GitOptionKey::CommitTemplate);
    assert_eq!(template.value.as_ref(), Some(&shown));

    // The dialog sends the template back as it showed it, beside a new name.
    let request = SaveGitSettings {
        name: Some("Short".to_owned()),
        options: Some(vec![option(GitOptionKey::CommitTemplate, Some(&shown))]),
        ..input(&settings)
    };
    let saved = f.save(&request).await.unwrap();
    assert_eq!(saved.name.as_deref(), Some("Short"));
    assert_eq!(f.run(&["config", "user.name"]).await, "Short");
    assert_eq!(f.run(&["config", "commit.template"]).await, long);
}

#[tokio::test]
async fn snapshots_cover_the_values_and_the_bytes_of_the_destination() {
    let f = Fixture::new().await;
    let global = f.read_global(&f.cwd).await;
    // The snapshot is the SHA-256 of a JSON array: the values in a fixed order, then the SHA-256
    // of the destination's bytes.
    let path = f.global.to_string_lossy().into_owned();
    let origin = serde_json::to_string(&format!("file:{path}")).unwrap();
    let field = |value: &str| format!(r#"{{"value":"{value}","origin":{origin},"scope":"global"}}"#);
    let options = GIT_OPTION_KEYS
        .iter()
        .map(|key| {
            format!(
                r#"{{"key":"{}","value":null,"effective":{{"value":null,"origin":null,"scope":null}}}}"#,
                key.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let values = format!(
        r#"{{"id":null,"path":{},"name":"Global Author","email":"global@example.test","effectiveName":{},"effectiveEmail":{},"issueRule":null,"options":[{options}]}}"#,
        serde_json::to_string(&path).unwrap(),
        field("Global Author"),
        field("global@example.test"),
    );
    let raw = std::fs::read(&f.global).unwrap();
    let expected = sha256_hex(format!(r#"[{values},"{}"]"#, sha256_hex(&raw)));
    assert_eq!(global.snapshot, expected);
    // A comment changes no value, and still makes the reading a different one.
    std::fs::write(&f.global, [raw.as_slice(), b"# note\n"].concat()).unwrap();
    assert_ne!(f.read_global(&f.cwd).await.snapshot, global.snapshot);
}

#[test]
fn settings_requests_follow_the_contract() {
    let snapshot = "a".repeat(64);
    let base = json!({ "id": "repo", "snapshot": snapshot, "name": null, "email": null, "issueRule": null });
    let parse = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut value = base.clone();
        change(&mut value);
        serde_json::from_value::<SaveGitSettings>(value)
    };
    let valid = |change: &dyn Fn(&mut serde_json::Value)| parse(change).is_ok_and(|request| request.validate().is_ok());
    assert!(valid(&|_| {}));
    assert!(valid(&|value| value["id"] = json!(null)));
    // Every field but the options must be present, and the object is strict.
    for field in ["id", "snapshot", "name", "email", "issueRule"] {
        assert!(
            parse(&|value| {
                value.as_object_mut().unwrap().remove(field);
            })
            .is_err(),
            "{field}"
        );
    }
    assert!(parse(&|value| value["force"] = json!(true)).is_err());
    assert!(parse(&|value| value["options"] = json!(null)).is_err());
    assert!(!valid(&|value| value["id"] = json!("")));
    assert!(!valid(&|value| value["id"] = json!("r".repeat(129))));
    assert!(!valid(&|value| value["snapshot"] = json!("A".repeat(64))));

    // Identity values are trimmed before they are checked and before they are saved.
    let padded = parse(&|value| {
        value["name"] = json!("  Ada Lovelace\u{feff}\n");
        value["email"] = json!("\tada@example.test ");
    })
    .unwrap()
    .normalized()
    .unwrap();
    assert_eq!(padded.name.as_deref(), Some("Ada Lovelace"));
    assert_eq!(padded.email.as_deref(), Some("ada@example.test"));
    assert!(valid(&|value| value["name"] = json!("n".repeat(256))));
    assert!(valid(&|value| value["name"] = json!(format!(" {} ", "n".repeat(256)))));
    for name in ["", "   ", "Bad\nName", "Bad\u{7f}", "Bad\u{85}", "A <a@b>", "a>b"] {
        assert!(!valid(&|value| value["name"] = json!(name)), "{name:?}");
    }
    assert!(!valid(&|value| value["name"] = json!("n".repeat(257))));
    assert!(valid(&|value| value["email"] = json!("a@b")));
    for email in ["invalid", "@b", "a@", "a@b@c", "a b@c", "a@b\u{a0}c", "<a@b>"] {
        assert!(!valid(&|value| value["email"] = json!(email)), "{email:?}");
    }

    let options = |entries: serde_json::Value| valid(&|value| value["options"] = entries.clone());
    assert!(options(json!([])));
    assert!(options(json!([
        { "key": "user.signingkey", "value": "0xABCDEF" },
        { "key": "commit.gpgsign", "value": "true" },
        { "key": "tag.gpgsign", "value": null },
        { "key": "commit.template", "value": "/home/user/template with spaces.txt" },
    ])));
    assert!(!options(json!([{ "key": "commit.gpgsign", "value": "yes" }])));
    assert!(!options(json!([{ "key": "tag.gpgsign", "value": "" }])));
    assert!(!options(json!([{ "key": "commit.template", "value": "a\nb" }])));
    assert!(!options(
        json!([{ "key": "commit.template", "value": "t".repeat(4097) }])
    ));
    assert!(options(json!([{ "key": "commit.template", "value": "" }])));
    assert!(!options(json!([
        { "key": "commit.template", "value": "a" },
        { "key": "commit.template", "value": "b" },
    ])));
    assert!(parse(&|value| value["options"] = json!([{ "key": "core.editor", "value": "vi" }])).is_err());
    assert!(parse(&|value| value["options"] = json!([{ "key": "commit.template" }])).is_err());
    assert!(
        parse(&|value| value["options"] = json!([{ "key": "commit.template", "value": null, "scope": "global" }]))
            .is_err()
    );

    let target = |value: serde_json::Value| serde_json::from_value::<SettingsTarget>(value);
    assert!(target(json!({ "id": null })).unwrap().validate().is_ok());
    assert!(target(json!({ "id": "repo" })).unwrap().validate().is_ok());
    assert!(target(json!({ "id": "" })).unwrap().validate().is_err());
    assert!(target(json!({})).is_err());
    assert!(target(json!({ "id": null, "path": "/" })).is_err());
    sample("settingsTargetSchema", &SettingsTarget { id: None });
    sample(
        "settingsTargetSchema",
        &SettingsTarget {
            id: Some("repo".to_owned()),
        },
    );

    let issue = |id: &str, number: &str| OpenIssue {
        id: id.to_owned(),
        number: number.to_owned(),
    };
    assert!(issue("repo", "123456789012").validate().is_ok());
    sample("openIssueSchema", &issue("repo", "42"));
    for number in ["", "1234567890123", "12a", "-1", "١٢"] {
        assert!(issue("repo", number).validate().is_err(), "{number}");
    }
    assert!(issue("", "1").validate().is_err());
    assert_eq!(
        serde_json::to_value(GIT_OPTION_KEYS).unwrap(),
        json!(["user.signingkey", "commit.gpgsign", "tag.gpgsign", "commit.template"])
    );
}

#[test]
fn issue_rules_are_https_links_with_one_placeholder() {
    let rule = |prefix: &str, url: &str| {
        IssueRule {
            prefix: prefix.to_owned(),
            url: url.to_owned(),
        }
        .normalized()
    };
    assert!(rule("BUG-", "https://example.test/issues/{id}").is_ok());
    assert!(rule("#", "https://example.test/browse?issue={id}&view=1#top").is_ok());
    assert!(rule("a_B-9#", "https://example.test:8443/{id}").is_ok());
    // White space around the link, and tabs or line breaks inside it, are not part of it.
    assert_eq!(
        rule("BUG-", " \thttps://example.test/is\nsues/{id}\r\n").unwrap().url,
        "https://example.test/issues/{id}"
    );
    for prefix in ["", "BUG 1", "BÜG-", "x".repeat(33).as_str(), "a.b"] {
        assert!(rule(prefix, "https://example.test/{id}").is_err(), "{prefix:?}");
    }
    for url in [
        "http://example.test/{id}",
        "HTTPS://example.test/{id}",
        "https://example.test",
        "https://example.test/{id}/{id}",
        "https://example.test/{ID}",
        "https://example.test/a b/{id}",
        "https://example.test/a\\{id}",
        "https://example.test/\u{1}{id}",
        "https://example.test?issue={id}",
        "https://example.test#{id}",
        "https:///example.test/{id}",
        "//example.test/{id}",
        "example.test/{id}",
        "",
    ] {
        assert!(rule("BUG-", url).is_err(), "{url:?}");
    }
    let longest = format!("https://example.test/{}{{id}}", "p".repeat(2048 - 25));
    assert_eq!(crate::text::utf16_len(&longest), 2048);
    assert!(rule("BUG-", &longest).is_ok());
    assert!(rule("BUG-", &format!("{longest}x")).is_err());
    // A rule stored by hand is read with the same rules, the last of a repeated key counting.
    assert_eq!(
        parse_issue_rule(r#"{"url":"https://old.test/{id}","prefix":"BUG-","url":" https://example.test/{id} "}"#),
        Some(IssueRule {
            prefix: "BUG-".to_owned(),
            url: "https://example.test/{id}".to_owned(),
        })
    );
    assert_eq!(parse_issue_rule("null"), None);
    assert_eq!(parse_issue_rule(r#"["BUG-","https://example.test/{id}"]"#), None);
}

/// The facade runs requests on a multi-threaded runtime, which needs futures that are `Send`.
#[test]
fn futures_can_move_between_threads() {
    fn assert_send<T: Send>(_: &T) {}
    let runner = crate::testing::test_runner();
    let path = Path::new("config");
    let request = SaveGitSettings {
        id: None,
        snapshot: "a".repeat(64),
        name: None,
        email: None,
        issue_rule: None,
        options: None,
    };
    let environment = Environment::new();
    assert_send(&read_git_settings(&*runner, None, path, path));
    assert_send(&save_git_settings(&*runner, path, path, &request));
    assert_send(&global_config_path(&environment));
}
