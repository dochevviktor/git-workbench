use std::ffi::OsString;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use super::fixture::{create_empty_gnupg_home, gpg_home, stop_daemons, SigningFixture};
use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

/// Runs every command with one more environment variable, as a caller-supplied override.
struct WithEnvironment {
    inner: Arc<GitRunner>,
    name: &'static str,
    value: OsString,
}

#[async_trait]
impl GitRun for WithEnvironment {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.inner.run(args, options.env(self.name, self.value.clone())).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn verify_request(f: &SigningFixture, object_id: &str, kind: SignedObjectKind) -> RepositoryVerifySignatureRequest {
    RepositoryVerifySignatureRequest {
        id: f.repository_id.clone(),
        object_id: object_id.to_owned(),
        kind,
    }
}

async fn verify(f: &SigningFixture, object_id: &str, kind: SignedObjectKind) -> Result<RepositorySignature> {
    verify_signature(&*f.runner, &f.cwd, &verify_request(f, object_id, kind)).await
}

fn key_request(f: &SigningFixture, snapshot: &str, key: Option<&str>) -> RepositorySigningSettingsRequest {
    RepositorySigningSettingsRequest {
        id: f.repository_id.clone(),
        snapshot: snapshot.to_owned(),
        key: key.map(str::to_owned),
        commits: None,
        tags: None,
    }
}

// The signatures of this case are made with plain `git commit -S` and `git tag -s`. Signing through
// the commit and reference services is covered where those services are tested.
#[tokio::test]
async fn verifies_signed_commits_and_exact_tag_objects_and_detects_tampering_and_missing_keys() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    let unsigned = f.run(&["rev-parse", "HEAD"]).await;
    assert_eq!(
        verify(&f, &unsigned, SignedObjectKind::Commit).await.unwrap().status,
        RepositorySignatureStatus::Unsigned
    );
    std::fs::write(f.cwd.join("file.txt"), "signed content\n").unwrap();
    f.run(&["add", "."]).await;
    f.run(&["commit", "-S", "-qm", "Signed commit"]).await;
    let signed = f.run(&["rev-parse", "HEAD"]).await;
    let valid = verify(&f, &signed, SignedObjectKind::Commit).await.unwrap();
    assert_eq!(
        valid,
        RepositorySignature {
            status: RepositorySignatureStatus::Valid,
            fingerprint: Some(f.fingerprint.clone()),
        }
    );
    sample("repositorySignatureSchema", &valid);
    f.run(&["commit", "--amend", "-S", "-qm", "Signed amend"]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    assert_eq!(
        verify(&f, &head, SignedObjectKind::Commit).await.unwrap().status,
        RepositorySignatureStatus::Valid
    );
    f.run(&["tag", "-s", "-m", "signed-tag", "signed-tag", &head]).await;
    let tag = f.run(&["rev-parse", "refs/tags/signed-tag"]).await;
    assert_eq!(
        verify(&f, &tag, SignedObjectKind::Tag).await.unwrap(),
        RepositorySignature {
            status: RepositorySignatureStatus::Valid,
            fingerprint: Some(f.fingerprint.clone()),
        }
    );
    let mismatch = verify(&f, &head, SignedObjectKind::Tag).await.unwrap_err();
    assert!(mismatch.to_string().contains("different type"));
    let raw = f.try_run(&["cat-file", "commit", &signed], None).await.unwrap().text();
    let corrupt = f
        .try_run(
            &["hash-object", "-w", "-t", "commit", "--stdin"],
            Some(raw.replace("Signed commit", "Altered commit").into_bytes()),
        )
        .await
        .unwrap()
        .text()
        .trim()
        .to_owned();
    let invalid = verify(&f, &corrupt, SignedObjectKind::Commit).await.unwrap();
    assert_eq!(invalid.status, RepositorySignatureStatus::Invalid);
    sample("repositorySignatureSchema", &invalid);
    let empty_keys = f.root().join("empty-keys");
    create_empty_gnupg_home(&empty_keys);
    let missing = WithEnvironment {
        inner: Arc::clone(&f.runner),
        name: "GNUPGHOME",
        value: gpg_home(&empty_keys),
    };
    let outcome = verify_signature(&missing, &f.cwd, &verify_request(&f, &signed, SignedObjectKind::Commit)).await;
    let mut environment = f.environment.clone();
    environment.set("GNUPGHOME", gpg_home(&empty_keys));
    stop_daemons(&empty_keys, &environment);
    let missing_key = outcome.unwrap();
    assert_eq!(missing_key.status, RepositorySignatureStatus::MissingKey);
    sample("repositorySignatureSchema", &missing_key);
}

// Signing with an unavailable key is the commit and reference services' concern and is tested with
// them. Here: objects created unsigned, against signing defaults, are reported unsigned.
#[tokio::test]
async fn reports_objects_created_unsigned_despite_signing_defaults_as_unsigned() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    f.run(&["config", "user.signingkey", &"0".repeat(40)]).await;
    std::fs::write(f.cwd.join("file"), "staged").unwrap();
    f.run(&["add", "."]).await;
    f.run(&["config", "tag.gpgsign", "true"]).await;
    f.run(&[
        "tag",
        "--no-sign",
        "-a",
        "-m",
        "unavailable-key",
        "unavailable-key",
        "HEAD",
    ])
    .await;
    let tag = f.run(&["rev-parse", "refs/tags/unavailable-key"]).await;
    assert_eq!(
        verify(&f, &tag, SignedObjectKind::Tag).await.unwrap(),
        RepositorySignature {
            status: RepositorySignatureStatus::Unsigned,
            fingerprint: None,
        }
    );
    f.run(&["config", "commit.gpgsign", "true"]).await;
    f.run(&["commit", "--no-gpg-sign", "-qm", "Failure"]).await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    assert_eq!(
        verify(&f, &head, SignedObjectKind::Commit).await.unwrap().status,
        RepositorySignatureStatus::Unsigned
    );
}

#[tokio::test]
async fn preserves_config_inheritance_and_linked_worktree_scope_and_rejects_stale_settings() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    let inherited = "A".repeat(40);
    f.run(&["config", "--global", "user.signingkey", &inherited]).await;
    f.run(&["config", "custom.untouched", "keep"]).await;
    let mut settings = read_signing_settings(&*f.runner, &f.cwd, &f.repository_id)
        .await
        .unwrap();
    f.run(&["config", "user.signingkey", &"B".repeat(40)]).await;
    let stale = set_signing_key(&*f.runner, &f.cwd, &key_request(&f, &settings.snapshot, None))
        .await
        .unwrap_err();
    assert_eq!(stale.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    assert!(stale.to_string().contains("changed"));
    settings = read_signing_settings(&*f.runner, &f.cwd, &f.repository_id)
        .await
        .unwrap();
    sample("repositorySigningSettingsSchema", &settings);
    let removed = set_signing_key(&*f.runner, &f.cwd, &key_request(&f, &settings.snapshot, None))
        .await
        .unwrap();
    assert_eq!(removed.key.as_deref(), Some(inherited.as_str()));
    assert_eq!(removed.local_key, None);
    sample("repositorySigningSettingsSchema", &removed);
    let linked = f.root().join("linked");
    f.run(&["worktree", "add", "-b", "linked", &linked.to_string_lossy()])
        .await;
    settings = read_signing_settings(&*f.runner, &linked, &f.repository_id)
        .await
        .unwrap();
    set_signing_key(
        &*f.runner,
        &linked,
        &key_request(&f, &settings.snapshot, Some(&f.fingerprint)),
    )
    .await
    .unwrap();
    assert_eq!(f.run(&["config", "--local", "user.signingkey"]).await, f.fingerprint);
    assert_eq!(f.run(&["config", "custom.untouched"]).await, "keep");
    assert_eq!(f.run(&["config", "--global", "user.signingkey"]).await, inherited);
    settings = read_signing_settings(&*f.runner, &f.cwd, &f.repository_id)
        .await
        .unwrap();
    let config = f.cwd.join(".git").join("config");
    let lock = f.cwd.join(".git").join("config.lock");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&lock, "external writer").unwrap();
    assert!(set_signing_key(
        &*f.runner,
        &f.cwd,
        &key_request(&f, &settings.snapshot, Some(&inherited)),
    )
    .await
    .is_err());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "external writer");
}

#[test]
fn never_labels_expired_revoked_failed_or_untrusted_signatures_trusted_and_rejects_unsafe_inputs() {
    let valid = format!("[GNUPG:] VALIDSIG {} 2026 1 0 4 0 22 8 00\n", "A".repeat(40));
    let untrusted = parse_signature_status(&valid, true).unwrap();
    assert_eq!(untrusted.status, RepositorySignatureStatus::Untrusted);
    sample("repositorySignatureSchema", &untrusted);
    let unavailable = parse_signature_status(&valid, false).unwrap();
    assert_eq!(unavailable.status, RepositorySignatureStatus::Unavailable);
    sample("repositorySignatureSchema", &unavailable);
    for (record, status) in [
        ("EXPKEYSIG", RepositorySignatureStatus::Expired),
        ("EXPSIG", RepositorySignatureStatus::Expired),
        ("REVKEYSIG", RepositorySignatureStatus::Revoked),
        ("BADSIG", RepositorySignatureStatus::Invalid),
    ] {
        let signature =
            parse_signature_status(&format!("{valid}[GNUPG:] {record} key\n[GNUPG:] TRUST_ULTIMATE"), true).unwrap();
        assert_eq!(signature.status, status);
        sample("repositorySignatureSchema", &signature);
    }
    let id = format!("repo-{}", "a".repeat(64));
    let key: RepositorySigningSettingsRequest =
        serde_json::from_value(json!({ "id": id, "key": "--exec=bad", "snapshot": "a".repeat(64) })).unwrap();
    assert!(key.validate().is_err());
    let object: RepositoryVerifySignatureRequest =
        serde_json::from_value(json!({ "id": id, "objectId": "HEAD^{commit}", "kind": "commit" })).unwrap();
    assert!(object.validate().is_err());
}

#[tokio::test]
async fn saves_commit_and_tag_defaults_atomically_with_inheritance_lock_failures_and_signed_git_default_output() {
    let Some(f) = SigningFixture::create().await else {
        return;
    };
    f.run(&["config", "other.preserve", "unchanged"]).await;
    let mut settings = read_signing_settings(&*f.runner, &f.cwd, &f.repository_id)
        .await
        .unwrap();
    let mut request = key_request(&f, &settings.snapshot, Some(&f.fingerprint));
    request.commits = Some(Some(true));
    request.tags = Some(Some(true));
    sample("repositorySigningSettingsRequestSchema", &request);
    settings = set_signing_key(&*f.runner, &f.cwd, &request).await.unwrap();
    assert!(settings.commits && settings.tags);
    assert_eq!(settings.local_commits, Some(true));
    assert_eq!(settings.local_tags, Some(true));
    sample("repositorySigningSettingsSchema", &settings);
    f.run(&["commit", "--allow-empty", "-qm", "Default signing"]).await;
    f.run(&["tag", "-am", "Default tag", "default-tag"]).await;
    f.run(&["verify-commit", "HEAD"]).await;
    f.run(&["verify-tag", "default-tag"]).await;
    let config = f.cwd.join(".git").join("config");
    let lock = f.cwd.join(".git").join("config.lock");
    let before = std::fs::read(&config).unwrap();
    std::fs::write(&lock, "external").unwrap();
    let mut blocked = key_request(&f, &settings.snapshot, None);
    blocked.commits = Some(Some(false));
    blocked.tags = Some(Some(false));
    assert!(set_signing_key(&*f.runner, &f.cwd, &blocked).await.is_err());
    assert_eq!(std::fs::read(&config).unwrap(), before);
    std::fs::remove_file(&lock).unwrap();
    let mut inherit = key_request(&f, &settings.snapshot, Some(&f.fingerprint));
    inherit.commits = Some(None);
    inherit.tags = Some(None);
    sample("repositorySigningSettingsRequestSchema", &inherit);
    settings = set_signing_key(&*f.runner, &f.cwd, &inherit).await.unwrap();
    assert!(!settings.commits && !settings.tags);
    assert_eq!(settings.local_commits, None);
    assert_eq!(settings.local_tags, None);
    assert_eq!(f.run(&["config", "other.preserve"]).await, "unchanged");
    assert!(!lock.exists());
}

// A protected key is unlocked by the agent's own pinentry, and the resulting signature verifies.
// A cancelled and a waiting pinentry are the commit service's concern and are tested with it.
#[cfg(unix)]
#[tokio::test]
async fn a_protected_key_signs_through_the_native_agent_and_its_pinentry() {
    let Some(f) = SigningFixture::create_protected().await else {
        return;
    };
    std::fs::write(f.cwd.join("file"), "protected content\n").unwrap();
    f.run(&["add", "."]).await;
    f.kill_agent();
    assert!(!f.pinentry_started());
    f.run(&["commit", "-S", "-qm", "Protected signature"]).await;
    assert!(f.pinentry_started());
    let head = f.run(&["rev-parse", "HEAD"]).await;
    assert_eq!(
        verify(&f, &head, SignedObjectKind::Commit).await.unwrap().status,
        RepositorySignatureStatus::Valid
    );
    f.kill_agent();
}

fn session_request(repository: &str, object_id: &str, kind: SignedObjectKind) -> RepositoryVerifySignatureRequest {
    RepositoryVerifySignatureRequest {
        id: repository.to_owned(),
        object_id: object_id.to_owned(),
        kind,
    }
}

#[tokio::test]
async fn classifies_unsigned_and_foreign_signatures_without_a_verifier() {
    let repository = TempRepo::with_commit().await;
    let id = format!("repo-{}", "b".repeat(64));
    let head = repository.head().await;
    let request = session_request(&id, &head, SignedObjectKind::Commit);
    sample("repositoryVerifySignatureRequestSchema", &request);
    let unsigned = verify_signature(&*repository.runner, &repository.path, &request)
        .await
        .unwrap();
    assert_eq!(
        unsigned,
        RepositorySignature {
            status: RepositorySignatureStatus::Unsigned,
            fingerprint: None,
        }
    );
    sample("repositorySignatureSchema", &unsigned);
    repository
        .git(&["tag", "--no-sign", "-a", "-m", "plain", "plain"])
        .await;
    let tag = repository.git(&["rev-parse", "refs/tags/plain"]).await;
    assert_eq!(
        verify_signature(
            &*repository.runner,
            &repository.path,
            &session_request(&id, &tag, SignedObjectKind::Tag)
        )
        .await
        .unwrap()
        .status,
        RepositorySignatureStatus::Unsigned
    );
    // The tag is not peeled: asking for the commit behind a tag object is a type mismatch.
    let mismatch = verify_signature(
        &*repository.runner,
        &repository.path,
        &session_request(&id, &tag, SignedObjectKind::Commit),
    )
    .await
    .unwrap_err();
    assert_eq!(mismatch.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    assert_eq!(
        mismatch.to_string(),
        "The selected object has a different type. Refresh and try again."
    );
    // A signature in another format is recognised from the object alone and never handed to GnuPG.
    let raw = repository.git(&["cat-file", "commit", &head]).await;
    let (header, message) = raw.split_once("\n\n").unwrap();
    let foreign = format!(
        "{header}\ngpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lH\n -----END SSH SIGNATURE-----\n\n{message}\n"
    );
    let args = git_args!["hash-object", "-w", "-t", "commit", "--stdin"];
    let ssh = repository
        .runner
        .run(&args, RunOptions::new(&repository.path).stdin(foreign))
        .await
        .unwrap()
        .text()
        .trim()
        .to_owned();
    let unsupported = verify_signature(
        &*repository.runner,
        &repository.path,
        &session_request(&id, &ssh, SignedObjectKind::Commit),
    )
    .await
    .unwrap();
    assert_eq!(unsupported.status, RepositorySignatureStatus::Unsupported);
    sample("repositorySignatureSchema", &unsupported);
    // Text that only resembles a signature header inside the message does not make a commit signed.
    let quoted = format!("{header}\n\nsubject\n\ngpgsig -----BEGIN PGP SIGNATURE-----\n");
    let plain = repository
        .runner
        .run(&args, RunOptions::new(&repository.path).stdin(quoted))
        .await
        .unwrap()
        .text()
        .trim()
        .to_owned();
    assert_eq!(
        verify_signature(
            &*repository.runner,
            &repository.path,
            &session_request(&id, &plain, SignedObjectKind::Commit)
        )
        .await
        .unwrap()
        .status,
        RepositorySignatureStatus::Unsigned
    );
}

#[tokio::test]
async fn reads_and_writes_local_signing_settings_under_gits_lock() {
    let repository = TempRepo::with_commit().await;
    let id = format!("repo-{}", "c".repeat(64));
    let config = repository.git_dir().join("config");
    let original = std::fs::read(&config).unwrap();
    let before = read_signing_settings(&*repository.runner, &repository.path, &id)
        .await
        .unwrap();
    // The fixture's global configuration disables signing; the repository itself says nothing.
    assert_eq!(before.key, None);
    assert_eq!(before.local_key, None);
    assert_eq!(before.format, "openpgp");
    assert!(!before.commits && !before.tags);
    assert_eq!((before.local_commits, before.local_tags), (None, None));
    assert_eq!(std::fs::read(&config).unwrap(), original);
    sample("repositorySigningSettingsSchema", &before);
    // Nothing to change: the file is not rewritten and no lock is left behind.
    let unchanged = set_signing_key(
        &*repository.runner,
        &repository.path,
        &RepositorySigningSettingsRequest {
            id: id.clone(),
            snapshot: before.snapshot.clone(),
            key: None,
            commits: None,
            tags: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(unchanged, before);
    assert_eq!(std::fs::read(&config).unwrap(), original);
    let key = format!("{}!", "D".repeat(16));
    let request = RepositorySigningSettingsRequest {
        id: id.clone(),
        snapshot: before.snapshot.clone(),
        key: Some(key.clone()),
        commits: Some(Some(true)),
        tags: None,
    };
    sample("repositorySigningSettingsRequestSchema", &request);
    let saved = set_signing_key(&*repository.runner, &repository.path, &request)
        .await
        .unwrap();
    assert_eq!(saved.key.as_deref(), Some(key.as_str()));
    assert_eq!(saved.local_key.as_deref(), Some(key.as_str()));
    assert!(saved.commits && !saved.tags);
    assert_eq!((saved.local_commits, saved.local_tags), (Some(true), None));
    assert_ne!(saved.snapshot, before.snapshot);
    sample("repositorySigningSettingsSchema", &saved);
    assert_eq!(repository.git(&["config", "user.name"]).await, "Test Author");
    assert!(!repository.git_dir().join("config.lock").exists());
    // A request made from an older reading is refused before anything is locked.
    let stale = set_signing_key(&*repository.runner, &repository.path, &request)
        .await
        .unwrap_err();
    assert_eq!(stale.as_expected().unwrap().code, ErrorCode::StaleSnapshot);
    assert_eq!(
        stale.to_string(),
        "Signing settings changed. Reopen settings before saving."
    );
    // The published file keeps the permissions of the one it replaces, also those that the
    // process's umask would take away.
    #[cfg(unix)]
    for (wanted, commits) in [(0o600, None), (0o666, Some(true))] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(wanted)).unwrap();
        let current = read_signing_settings(&*repository.runner, &repository.path, &id)
            .await
            .unwrap();
        set_signing_key(
            &*repository.runner,
            &repository.path,
            &RepositorySigningSettingsRequest {
                id: id.clone(),
                snapshot: current.snapshot,
                key: None,
                commits: Some(commits),
                tags: None,
            },
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, wanted);
    }
}

#[tokio::test]
async fn shows_the_start_of_a_very_long_key() {
    let repository = TempRepo::with_commit().await;
    let id = format!("repo-{}", "c".repeat(64));
    let long = "k".repeat(5_000);
    repository.git(&["config", "user.signingkey", &long]).await;
    repository.git(&["config", "gpg.format", &long]).await;
    let settings = read_signing_settings(&*repository.runner, &repository.path, &id)
        .await
        .unwrap();
    sample("repositorySigningSettingsSchema", &settings);
    assert_eq!(settings.key, Some(format!("{}…", "k".repeat(4_095))));
    assert_eq!(settings.local_key, settings.key);
    assert_eq!(settings.format, format!("{}…", "k".repeat(127)));
}

#[tokio::test]
async fn refuses_a_configuration_that_is_not_a_small_regular_file() {
    let repository = TempRepo::with_commit().await;
    let id = format!("repo-{}", "d".repeat(64));
    let config = repository.git_dir().join("config");
    let mut content = std::fs::read(&config).unwrap();
    content.extend(std::iter::repeat_n(b"# padding\n", 110_000).flatten());
    std::fs::write(&config, content).unwrap();
    let error = read_signing_settings(&*repository.runner, &repository.path, &id)
        .await
        .unwrap_err();
    let expected = error.as_expected().unwrap();
    assert_eq!(expected.code, ErrorCode::Unavailable);
    assert_eq!(
        expected.message,
        "Signing settings require a regular Git config smaller than 1 MiB."
    );
}

#[test]
fn signing_requests_follow_the_contract() {
    let id = format!("repo-{}", "a".repeat(64));
    let snapshot = "a".repeat(64);
    let parse = |value: serde_json::Value| serde_json::from_value::<RepositorySigningSettingsRequest>(value);
    for key in [
        "A".repeat(16),
        "b".repeat(40),
        "0".repeat(64),
        format!("{}!", "F".repeat(40)),
    ] {
        let request = parse(json!({ "id": id, "snapshot": snapshot, "key": key })).unwrap();
        assert!(request.validate().is_ok(), "{key}");
        assert_eq!((request.commits, request.tags), (None, None));
    }
    for key in [
        "../private.key".to_owned(),
        "A".repeat(15),
        "A".repeat(41),
        format!("{}!!", "A".repeat(16)),
        format!("{}g", "A".repeat(15)),
        String::new(),
        "!".to_owned(),
    ] {
        let request = parse(json!({ "id": id, "snapshot": snapshot, "key": key })).unwrap();
        assert!(request.validate().is_err(), "{key}");
    }
    let states = parse(json!({ "id": id, "snapshot": snapshot, "key": null, "commits": null, "tags": false })).unwrap();
    assert!(states.validate().is_ok());
    assert_eq!((states.commits, states.tags), (Some(None), Some(Some(false))));
    // The key is nullable but not optional, and the object is strict.
    assert!(parse(json!({ "id": id, "snapshot": snapshot })).is_err());
    assert!(parse(json!({ "id": id, "snapshot": snapshot, "key": null, "force": true })).is_err());
    assert!(parse(json!({ "id": id, "snapshot": snapshot, "key": null, "commits": "true" })).is_err());
    assert!(parse(json!({ "id": "repo-1", "snapshot": snapshot, "key": null }))
        .unwrap()
        .validate()
        .is_err());
    assert!(parse(json!({ "id": id, "snapshot": "stale", "key": null }))
        .unwrap()
        .validate()
        .is_err());
    let verify = |value: serde_json::Value| serde_json::from_value::<RepositoryVerifySignatureRequest>(value);
    assert!(verify(json!({ "id": id, "objectId": "a".repeat(40), "kind": "tag" }))
        .unwrap()
        .validate()
        .is_ok());
    assert!(verify(json!({ "id": id, "objectId": "A".repeat(40), "kind": "tag" }))
        .unwrap()
        .validate()
        .is_err());
    assert!(verify(json!({ "id": id, "objectId": "a".repeat(40), "kind": "blob" })).is_err());
    assert_eq!(
        serde_json::to_value([
            RepositorySigningMode::Inherit,
            RepositorySigningMode::Gpg,
            RepositorySigningMode::Unsigned
        ])
        .unwrap(),
        json!(["inherit", "gpg", "unsigned"])
    );
    for mode in [
        RepositorySigningMode::Inherit,
        RepositorySigningMode::Gpg,
        RepositorySigningMode::Unsigned,
    ] {
        sample("repositorySigningModeSchema", &mode);
    }
    assert_eq!(
        serde_json::to_value(RepositorySignatureStatus::MissingKey).unwrap(),
        json!("missing-key")
    );
}

#[test]
fn reads_only_machine_status_records() {
    let fingerprint = "0123456789ABCDEF0123456789abcdef01234567";
    // Carriage returns before a line feed belong to the line ending; diagnostics are ignored.
    let output = format!(
        "gpg: Good signature from \"Mallory <m@example.test>\" [ultimate]\r\n[GNUPG:] VALIDSIG {fingerprint} 2026\r\n[GNUPG:] TRUST_FULLY 0 pgp\r\n"
    );
    assert_eq!(
        parse_signature_status(&output, true).unwrap(),
        RepositorySignature {
            status: RepositorySignatureStatus::Valid,
            fingerprint: Some(fingerprint.to_owned()),
        }
    );
    // A final record that ends in a bare carriage return is not the record it resembles.
    let bare = format!("[GNUPG:] VALIDSIG {fingerprint} 2026\n[GNUPG:] TRUST_ULTIMATE\r");
    assert_eq!(
        parse_signature_status(&bare, true).unwrap().status,
        RepositorySignatureStatus::Untrusted
    );
    assert_eq!(
        parse_signature_status("[GNUPG:] NO_PUBKEY 0123456789ABCDEF\n[GNUPG:] ERRSIG x", false).unwrap(),
        RepositorySignature {
            status: RepositorySignatureStatus::MissingKey,
            fingerprint: None,
        }
    );
    assert_eq!(
        parse_signature_status("", true).unwrap().status,
        RepositorySignatureStatus::Unavailable
    );
    // Text that merely mentions a status keyword is not a record.
    assert_eq!(
        parse_signature_status("note: [GNUPG:] VALIDSIG forged\n TRUST_ULTIMATE", true)
            .unwrap()
            .status,
        RepositorySignatureStatus::Unavailable
    );
    // A fingerprint that is not one is refused instead of crossing IPC.
    assert!(parse_signature_status("[GNUPG:] VALIDSIG not-a-fingerprint", true).is_err());
    assert!(parse_signature_status("[GNUPG:] VALIDSIG  spaced", true).is_err());
    assert_eq!(
        parse_signature_status("[GNUPG:] VALIDSIG", true).unwrap(),
        RepositorySignature {
            status: RepositorySignatureStatus::Untrusted,
            fingerprint: None,
        }
    );
}

#[test]
fn finds_signature_headers_only_at_line_starts() {
    let signed = ["gpgsig ", "gpgsig-sha256 "];
    assert!(has_line_starting_with("tree 1\ngpgsig -----BEGIN", &signed));
    assert!(has_line_starting_with("gpgsig-sha256 x", &signed));
    assert!(has_line_starting_with("author a\u{2028}gpgsig x", &signed));
    assert!(has_line_starting_with("author a\rgpgsig x", &signed));
    assert!(!has_line_starting_with("author gpgsig x", &signed));
    assert!(!has_line_starting_with("tree 1\n gpgsig x", &signed));
    assert!(!has_line_starting_with("", &signed));
    assert_eq!(lines("a\r\nb\nc\r").collect::<Vec<_>>(), ["a", "b", "c\r"]);
    assert_eq!(lines("").collect::<Vec<_>>(), [""]);
}

#[cfg(unix)]
#[test]
fn resolves_the_common_directory_lexically() {
    use std::path::Path;

    let base = Path::new("/work/repository");
    assert_eq!(resolve(base, Path::new(".git")), Path::new("/work/repository/.git"));
    assert_eq!(resolve(base, Path::new("../main/.git")), Path::new("/work/main/.git"));
    assert_eq!(
        resolve(base, Path::new("/elsewhere/./.git/")),
        Path::new("/elsewhere/.git")
    );
    assert_eq!(resolve(base, Path::new("../../../..")), Path::new("/"));
    assert_eq!(resolve(base, Path::new("")), Path::new("/work/repository"));
    assert_eq!(lexically_normal(Path::new("a/./b/../../../c/")), Path::new("../c"));
    assert_eq!(
        lexically_normal(Path::new("/home/user/../.gitconfig")),
        Path::new("/home/.gitconfig")
    );
    assert_eq!(
        lock_path_of(Path::new("/work/repository/.git/config")),
        Path::new("/work/repository/.git/config.lock")
    );
}

/// The facade runs requests on a multi-threaded runtime, which needs futures that are `Send`.
#[test]
fn futures_can_move_between_threads() {
    fn assert_send<T: Send>(_: &T) {}
    let runner = crate::testing::test_runner();
    let cwd = std::path::Path::new(".");
    let repository = format!("repo-{}", "f".repeat(64));
    let settings = RepositorySigningSettingsRequest {
        id: repository.clone(),
        snapshot: "a".repeat(64),
        key: None,
        commits: None,
        tags: None,
    };
    let verification = session_request(&repository, &"a".repeat(40), SignedObjectKind::Commit);
    assert_send(&read_signing_settings(&*runner, cwd, &repository));
    assert_send(&set_signing_key(&*runner, cwd, &settings));
    assert_send(&verify_signature(&*runner, cwd, &verification));
}
