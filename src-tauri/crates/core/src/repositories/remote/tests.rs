use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::git::{CommandResult, GitVersion};
use crate::repositories::network::fixtures::{fetch, push, repository_id, text, Fixture};
use crate::testing::contract::sample;
use crate::testing::TempRepo;

fn input(cwd: &Path, action: RepositoryRemoteAction) -> RemoteActionInput {
    RemoteActionInput {
        repository_id: repository_id(),
        cwd: cwd.to_owned(),
        action,
    }
}

async fn apply(repository: &TempRepo, action: RepositoryRemoteAction) -> RepositoryRemoteActionResult {
    let result = apply_remote_action(&*repository.runner, input(&repository.path, action))
        .await
        .unwrap();
    sample("repositoryRemoteActionResultSchema", &result);
    result
}

async fn list(repository: &TempRepo) -> Vec<RepositoryRemote> {
    let remotes = read_remotes(&*repository.runner, &repository.path).await.unwrap();
    for remote in &remotes {
        sample("repositoryRemoteSchema", remote);
    }
    remotes
}

fn reason(result: &RepositoryRemoteActionResult) -> Option<RepositoryRemoteFailureReason> {
    match result {
        RepositoryRemoteActionResult::Blocked { reason, .. } => Some(*reason),
        RepositoryRemoteActionResult::Applied { .. } => None,
    }
}

fn add(name: &str, url: &str) -> RepositoryRemoteAction {
    RepositoryRemoteAction::Add {
        name: name.to_owned(),
        url: url.to_owned(),
    }
}

fn set_url(name: &str, url: &str, push: bool) -> RepositoryRemoteAction {
    RepositoryRemoteAction::SetUrl {
        name: name.to_owned(),
        url: url.to_owned(),
        push,
    }
}

fn remove(name: &str) -> RepositoryRemoteAction {
    RepositoryRemoteAction::Remove { name: name.to_owned() }
}

// --- which URLs a remote may have ---

#[test]
fn declines_a_remote_url_that_would_run_a_local_command() {
    assert!(is_allowed_remote_url("https://example.test/repo.git"));
    assert!(is_allowed_remote_url("git@example.test:team/repo.git"));
    assert!(!is_allowed_remote_url("ext::sh -c \"curl http://example.test\""));
}

#[test]
fn accepts_a_public_github_login_in_an_https_remote_but_rejects_token_urls() {
    assert!(is_allowed_remote_url("https://fixture-user@github.com/org/private.git"));
    assert!(is_allowed_remote_url(
        "https://fixture_user@git.example:8443/group/subgroup/private.git"
    ));
    for url in [
        "https://user:password@github.com/org/private.git",
        "https://ghp_token@github.com/org/private.git",
        "https://glpat-private_token@gitlab.com/org/private.git",
        "https://user@github.com/org/private.git?token=private",
    ] {
        assert!(!is_allowed_remote_url(url), "{url}");
    }
}

#[test]
fn rejects_arbitrary_remote_helpers_and_embedded_secrets_while_allowing_local_and_ssh_urls() {
    assert!(!is_standalone_repository_url("../source"));
    assert!(!is_standalone_repository_url("source"));
    assert!(is_standalone_repository_url("/tmp/source"));
    for url in [
        "ext::sh command",
        "custom::payload",
        "https://user:secret@example.invalid/repo",
        "-u",
        "file:///tmp/a\nb",
    ] {
        assert!(!is_allowed_remote_url(url), "{url:?}");
    }
    for url in [
        "/tmp/a repo",
        "file:///tmp/repo",
        "git@example.invalid:team/repo.git",
        "ssh://git@example.invalid/repo",
        "https://example.invalid/repo",
    ] {
        assert!(is_allowed_remote_url(url), "{url:?}");
    }
}

#[test]
fn decides_each_form_of_url_by_its_transport_and_credentials() {
    // (url, allowed as a remote, usable without a repository to resolve it against)
    let cases = [
        ("http://example.test/repo.git", true, true),
        ("git://example.test/repo.git", true, true),
        ("HTTPS://Example.Test/repo.git", true, true),
        ("ssh://git@example.test:2222/repo.git", true, true),
        ("ssh://[::1]:22/repo.git", true, true),
        ("ssh://example.test/repo.git#frag", true, true),
        ("ssh://git@example.test/repo.git?", true, true),
        ("ssh://git@example.test/repo.git?x=1", false, false),
        ("ssh://git:secret@example.test/repo.git", false, false),
        // A path after the colon is not a port, so this is neither a URL nor free of user info.
        ("ssh://git@example.test:team/repo.git", false, false),
        ("user@host:/abs/path", true, true),
        ("user@host:1234/path", true, true),
        ("user@host:", false, false),
        ("us er@host:path", false, false),
        ("user@host::module", false, false),
        // The short form of an SSH address needs no user.
        ("example.test:team/repo.git", true, true),
        ("host:path", true, true),
        ("ho st:path", false, false),
        ("[::1]:path", true, true),
        ("git@[::1]:path", true, true),
        ("[git@host:22]:path", true, true),
        ("user:secret@host:path", false, false),
        ("custom::payload", false, false),
        ("::payload", false, false),
        ("a/b::c", true, false),
        ("https://user@github.com/org/private.git?", true, true),
        ("https://user:@github.com/org/private.git", true, true),
        ("https://user@github.com/org/private.git#readme", false, false),
        ("https://:secret@github.com/org/private.git", false, false),
        ("https://GHP_token@github.com/org/private.git", false, false),
        ("https://github_pat_abc@github.com/org/private.git", false, false),
        ("https://glab-x@gitlab.com/org/private.git", false, false),
        ("https://gitea_abc@example.test/org/private.git", false, false),
        ("https://gl-x@example.test/org/repo.git", true, true),
        ("https://user%40corp@example.test/org/repo.git", false, false),
        ("https://a+b@host/x", false, false),
        ("https://example.test/repo.git?token=abc", false, false),
        ("https://example.test/repo.git?ref=main", true, true),
        ("https://exa mple.test/repo.git", false, false),
        ("ssh://exa mple.test/repo.git", false, false),
        ("https://user:secret@exa mple.test/repo.git", false, false),
        ("https://example.test:99999/repo.git", false, false),
        ("https://", false, false),
        ("https:", false, false),
        // Without two slashes, Git reads a host with the name `https`.
        ("https:example.test/repo", true, true),
        ("file:///tmp/a repo", true, true),
        ("file://host/share/repo", true, true),
        ("ftp://example.test/repo.git", false, false),
        ("rsync://example.test/repo.git", false, false),
        ("git+ssh://git@example.test/repo.git", false, false),
        ("./source", true, false),
        ("./source:copy", true, false),
        ("~/source", true, false),
        ("//server/share/repo", true, true),
        ("C:\\repo", true, true),
        ("C:/repo", true, true),
        ("c:repo", true, !cfg!(windows)),
        ("x://y", false, false),
        ("--upload-pack=sh", false, false),
        ("", false, false),
        (" ", false, false),
        ("\u{feff}", false, false),
        (" https://example.test/repo.git", false, false),
        ("https://example.test/a\rb", false, false),
        ("https://example.test/a\0b", false, false),
        ("https://<redacted>@example.test/repo.git", true, true),
        ("/tmp/password=hunter2/repo", false, false),
    ];
    for (url, allowed, standalone) in cases {
        assert_eq!(is_allowed_remote_url(url), allowed, "{url:?} as a remote");
        assert_eq!(is_standalone_repository_url(url), standalone, "{url:?} on its own");
    }
    for (url, problem) in [
        ("x://y", RemoteUrlProblem::Transport),
        ("ext::sh -c id", RemoteUrlProblem::Transport),
        (
            "https://user:secret@example.test/repo.git",
            RemoteUrlProblem::Credentials,
        ),
        ("user:secret@host:path", RemoteUrlProblem::Credentials),
        ("https://exa mple.test/repo.git", RemoteUrlProblem::Invalid),
        ("host:", RemoteUrlProblem::Invalid),
    ] {
        assert_eq!(remote_url_problem(url), Some(problem), "{url:?}");
    }
    let account = |length: usize| format!("https://{}@example.test/r.git", "u".repeat(length));
    assert!(is_allowed_remote_url(&account(100)));
    assert!(!is_allowed_remote_url(&account(101)));
}

// --- remote management ---

#[tokio::test]
async fn adds_renames_retargets_and_removes_a_remote() {
    let context = Fixture::new().await;
    let repository = &context.local;
    let listed = list(repository).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0],
        RepositoryRemote {
            name: "origin".to_owned(),
            fetch_url: text(&context.remote).to_owned(),
            push_url: None,
            branch_count: 0,
            fetch_automatically: true,
            snapshot: listed[0].snapshot.clone(),
        }
    );
    assert!(listed[0].snapshot.as_deref().is_some_and(is_snapshot));

    let added = apply(repository, add("upstream", "https://example.test/repo.git")).await;
    assert!(added.is_applied());
    assert_eq!(added.message(), "Added the remote 'upstream'.");
    let mut names: Vec<String> = list(repository).await.into_iter().map(|remote| remote.name).collect();
    names.sort();
    assert_eq!(names, ["origin", "upstream"]);

    let duplicate = apply(repository, add("upstream", "https://example.test/other.git")).await;
    assert_eq!(reason(&duplicate), Some(RepositoryRemoteFailureReason::Exists));
    assert_eq!(duplicate.message(), "A remote named 'upstream' already exists.");

    let invalid_url = apply(repository, add("dangerous", "ext::sh -c cat")).await;
    assert_eq!(reason(&invalid_url), Some(RepositoryRemoteFailureReason::InvalidUrl));
    assert_eq!(invalid_url.remotes().len(), 2);

    let renamed = apply(
        repository,
        RepositoryRemoteAction::Rename {
            name: "upstream".to_owned(),
            new_name: "fork".to_owned(),
        },
    )
    .await;
    assert!(renamed.is_applied());
    assert_eq!(renamed.message(), "Renamed 'upstream' to 'fork'.");

    let retargeted = apply(repository, set_url("fork", "https://example.test/pushed.git", true)).await;
    assert!(retargeted.is_applied());
    assert_eq!(retargeted.message(), "Changed the push URL of 'fork'.");
    let fork = list(repository)
        .await
        .into_iter()
        .find(|remote| remote.name == "fork")
        .unwrap();
    assert_eq!(fork.fetch_url, "https://example.test/repo.git");
    assert_eq!(fork.push_url.as_deref(), Some("https://example.test/pushed.git"));

    let removed = apply(repository, remove("fork")).await;
    assert!(removed.is_applied());
    assert_eq!(removed.message(), "Removed the remote 'fork'.");
    assert_eq!(list(repository).await.len(), 1);

    let missing = apply(repository, remove("fork")).await;
    assert_eq!(reason(&missing), Some(RepositoryRemoteFailureReason::NotFound));
    assert_eq!(missing.message(), "This repository has no remote named 'fork'.");
}

#[tokio::test]
async fn refuses_names_git_rejects_and_urls_that_are_not_complete_replacements() {
    let context = Fixture::new().await;
    let repository = &context.local;
    for name in ["bad..name", "two words", "-option", "ends.lock"] {
        let refused = apply(repository, add(name, "https://example.test/repo.git")).await;
        assert_eq!(
            reason(&refused),
            Some(RepositoryRemoteFailureReason::InvalidName),
            "{name:?}"
        );
        assert_eq!(
            refused.message(),
            format!("Git does not accept '{name}' as a remote name.")
        );
    }
    let renamed_onto = apply(
        repository,
        RepositoryRemoteAction::Rename {
            name: "missing".to_owned(),
            new_name: "origin".to_owned(),
        },
    )
    .await;
    assert_eq!(reason(&renamed_onto), Some(RepositoryRemoteFailureReason::Exists));
    let rename_missing = apply(
        repository,
        RepositoryRemoteAction::Rename {
            name: "missing".to_owned(),
            new_name: "fresh".to_owned(),
        },
    )
    .await;
    assert_eq!(reason(&rename_missing), Some(RepositoryRemoteFailureReason::NotFound));

    let redacted = apply(repository, add("copy", "https://<redacted>@example.test/repo.git")).await;
    assert_eq!(reason(&redacted), Some(RepositoryRemoteFailureReason::InvalidUrl));
    assert_eq!(
        redacted.message(),
        "Enter a complete replacement URL without embedded credentials."
    );
    let secret = apply(
        repository,
        set_url("origin", "https://user:secret@example.test/repo.git", false),
    )
    .await;
    assert_eq!(reason(&secret), Some(RepositoryRemoteFailureReason::InvalidUrl));
    assert_eq!(
        secret.message(),
        "Use a remote URL without embedded passwords or tokens, or local command transports. Credentials belong in a Git credential helper or SSH agent."
    );

    let changed = apply(repository, set_url("origin", "https://example.test/moved.git", false)).await;
    assert_eq!(changed.message(), "Changed the URL of 'origin'.");
    assert_eq!(
        repository.git(&["remote", "get-url", "origin"]).await,
        "https://example.test/moved.git"
    );
    // A push URL that was never set is not "unchanged" when the fetch URL is entered for it.
    let separate = apply(repository, set_url("origin", "https://example.test/moved.git", true)).await;
    assert_eq!(separate.message(), "Changed the push URL of 'origin'.");
    let unchanged = apply(repository, set_url("origin", "https://example.test/moved.git", true)).await;
    assert!(unchanged.is_applied());
    assert_eq!(unchanged.message(), "The URL is unchanged.");
}

#[tokio::test]
async fn automatic_fetching_is_a_preference_and_not_a_git_remote_action() {
    let context = Fixture::new().await;
    let preference = |name: &str| RepositoryRemoteAction::SetAutomaticFetch {
        name: name.to_owned(),
        enabled: false,
    };
    let missing = apply(&context.local, preference("elsewhere")).await;
    assert_eq!(reason(&missing), Some(RepositoryRemoteFailureReason::NotFound));
    let error = apply_remote_action(&*context.local.runner, input(&context.local.path, preference("origin")))
        .await
        .unwrap_err();
    assert!(!error.is_expected());
    assert_eq!(
        error.to_string(),
        "Automatic fetch preferences are not Git remote actions."
    );
    assert_eq!(
        remote_message(&preference("origin")),
        "Disabled automatic fetching for 'origin'."
    );
}

#[tokio::test]
async fn a_result_outside_the_contract_is_an_internal_failure() {
    let context = Fixture::new().await;
    let mut request = input(&context.local.path, remove("missing"));
    request.repository_id = "repo".to_owned();
    let error = apply_remote_action(&*context.local.runner, request).await.unwrap_err();
    assert!(!error.is_expected());
}

#[tokio::test]
async fn counts_the_remote_tracking_branches_a_remote_has() {
    let context = Fixture::new().await;
    context
        .network(push(
            &[("refs/heads/main", "main"), ("refs/heads/main", "release")],
            false,
            false,
        ))
        .await;
    context.network(fetch(Some("origin"), false, false)).await;
    // `origin/HEAD` names one of those branches again and is not a third.
    context.local.git(&["remote", "set-head", "origin", "main"]).await;
    let listed = list(&context.local).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "origin");
    assert_eq!(listed[0].fetch_url, text(&context.remote));
    assert_eq!(listed[0].push_url, None);
    assert_eq!(listed[0].branch_count, 2);
    assert!(listed[0].fetch_automatically);
    assert!(listed[0].snapshot.is_some());
}

#[tokio::test]
async fn saves_remote_name_fetch_and_push_urls_together_and_rejects_stale_or_invalid_edits_before_mutation() {
    let f = Fixture::published().await;
    let repository = &f.local;
    let bare = text(&f.remote).to_owned();
    let publish = text(&repository.sibling("publish.git")).to_owned();
    let old = list(repository).await.remove(0);
    let edit =
        |name: &str, new_name: &str, url: &str, push_url: Option<&str>, snapshot: &str| RepositoryRemoteAction::Edit {
            name: name.to_owned(),
            new_name: new_name.to_owned(),
            url: url.to_owned(),
            push_url: push_url.map(str::to_owned),
            snapshot: snapshot.to_owned(),
        };
    let snapshot = old.snapshot.clone().unwrap();

    let invalid = apply(
        repository,
        edit("origin", "team", "ext::sh bad", Some(&publish), &snapshot),
    )
    .await;
    assert_eq!(reason(&invalid), Some(RepositoryRemoteFailureReason::InvalidUrl));
    assert_eq!(
        invalid.message(),
        "Enter a complete URL without embedded passwords, tokens or command transports."
    );
    assert_eq!(repository.git(&["remote"]).await, "origin");

    let saved = apply(repository, edit("origin", "team", &bare, Some(&publish), &snapshot)).await;
    assert!(saved.is_applied());
    assert_eq!(saved.message(), "Updated 'team'.");
    assert_eq!(repository.git(&["config", "--get", "branch.main.remote"]).await, "team");
    assert_eq!(repository.git(&["remote", "get-url", "--push", "team"]).await, publish);

    let updated = list(repository).await.remove(0);
    assert_ne!(updated.snapshot, old.snapshot);
    repository
        .git(&["remote", "set-url", "team", "/different/location"])
        .await;
    let stale = apply(
        repository,
        edit("team", "renamed", &bare, None, updated.snapshot.as_deref().unwrap()),
    )
    .await;
    assert_eq!(reason(&stale), Some(RepositoryRemoteFailureReason::Other));
    assert_eq!(
        stale.message(),
        "The remote changed after this dialog opened. Reopen it to review the current URLs."
    );
    assert_eq!(repository.git(&["remote"]).await, "team");

    let fresh = list(repository).await.remove(0);
    let restored = apply(
        repository,
        edit("team", "team", &bare, None, fresh.snapshot.as_deref().unwrap()),
    )
    .await;
    assert!(restored.is_applied());
    assert_eq!(repository.git(&["remote", "get-url", "--push", "team"]).await, bare);

    // The remaining refusals of an edit, each before anything is written.
    let current = list(repository).await.remove(0);
    let snapshot = current.snapshot.as_deref().unwrap();
    let gone = apply(repository, edit("origin", "origin", &bare, None, snapshot)).await;
    assert_eq!(reason(&gone), Some(RepositoryRemoteFailureReason::NotFound));
    assert_eq!(gone.message(), "The remote no longer exists. Reopen Remotes.");
    let unnamed = apply(repository, edit("team", "bad..name", &bare, None, snapshot)).await;
    assert_eq!(reason(&unnamed), Some(RepositoryRemoteFailureReason::InvalidName));
    assert_eq!(unnamed.message(), "Enter a valid remote name.");
    repository
        .git(&["remote", "add", "other", "https://example.test/other.git"])
        .await;
    let taken = apply(repository, edit("team", "other", &bare, None, snapshot)).await;
    assert_eq!(reason(&taken), Some(RepositoryRemoteFailureReason::Exists));
    assert_eq!(taken.message(), "A remote named 'other' already exists.");
    assert_eq!(repository.git(&["remote"]).await, "other\nteam");
}

#[tokio::test]
async fn reports_a_refused_edit_with_the_values_git_kept() {
    let f = Fixture::new().await;
    let repository = &f.local;
    let moved = |name: &str, new_name: &str, snapshot: &Option<String>| RepositoryRemoteAction::Edit {
        name: name.to_owned(),
        new_name: new_name.to_owned(),
        url: "https://example.test/moved.git".to_owned(),
        push_url: None,
        snapshot: snapshot.clone().unwrap(),
    };

    // Git refuses the first change while another process holds the configuration lock.
    let current = list(repository).await.remove(0);
    let lock = repository.git_dir().join("config.lock");
    std::fs::write(&lock, "").unwrap();
    let refused = apply(repository, moved("origin", "origin", &current.snapshot)).await;
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(reason(&refused), Some(RepositoryRemoteFailureReason::Other));
    assert_eq!(
        refused.message(),
        "Git could not save the remote. Check for an existing configuration lock and retry."
    );
    assert_eq!(refused.remotes()[0].fetch_url, text(&f.remote));

    // A refusal after the rename leaves the rename in place, and the result says so.
    let runner = CountingRunner {
        inner: repository.runner.clone(),
        calls: Mutex::new(Vec::new()),
        refuse: Some(|args| args.starts_with(&git_args!["remote", "set-url"])),
    };
    let partial = apply_remote_action(
        &runner,
        input(&repository.path, moved("origin", "team", &current.snapshot)),
    )
    .await
    .unwrap();
    sample("repositoryRemoteActionResultSchema", &partial);
    assert_eq!(reason(&partial), Some(RepositoryRemoteFailureReason::Other));
    assert_eq!(
        partial.message(),
        "Some remote settings were saved before Git refused the next change. Reopen Remotes to review the saved values."
    );
    assert_eq!(partial.remotes()[0].name, "team");
    assert_eq!(partial.remotes()[0].fetch_url, text(&f.remote));
    assert_eq!(repository.git(&["remote"]).await, "team");
}

#[tokio::test]
async fn keeps_url_credentials_out_of_dtos_and_preserves_an_unchanged_redacted_url() {
    let repository = TempRepo::with_commit().await;
    let private_url = "https://fixture-user:fixture-secret@example.test/repo.git";
    repository.git(&["remote", "add", "origin", private_url]).await;
    repository
        .git(&["remote", "set-url", "--push", "origin", private_url])
        .await;
    let remote = list(&repository).await.remove(0);
    assert!(!serde_json::to_string(&remote).unwrap().contains("fixture-secret"));
    assert_eq!(remote.fetch_url, "https://<redacted>@example.test/repo.git");
    assert_eq!(
        remote.push_url.as_deref(),
        Some("https://<redacted>@example.test/repo.git")
    );

    let unchanged = apply(&repository, set_url("origin", &remote.fetch_url, false)).await;
    assert!(unchanged.is_applied());
    assert_eq!(repository.git(&["remote", "get-url", "origin"]).await, private_url);

    let replaced = apply(
        &repository,
        set_url("origin", "https://<redacted>@another.test/repo.git", false),
    )
    .await;
    assert!(!replaced.is_applied());

    // An edit that leaves both redacted URLs as shown keeps the privileged ones.
    let kept = apply(
        &repository,
        RepositoryRemoteAction::Edit {
            name: "origin".to_owned(),
            new_name: "primary".to_owned(),
            url: remote.fetch_url.clone(),
            push_url: remote.push_url.clone(),
            snapshot: remote.snapshot.clone().unwrap(),
        },
    )
    .await;
    assert!(kept.is_applied());
    assert_eq!(repository.git(&["remote", "get-url", "primary"]).await, private_url);
    assert_eq!(
        repository.git(&["remote", "get-url", "--push", "primary"]).await,
        private_url
    );

    repository
        .git(&[
            "config",
            "url.https://fixture-user:fixture-secret@example.test/.insteadOf",
            "private:",
        ])
        .await;
    repository
        .git(&["remote", "add", "rewritten", "private:repo.git"])
        .await;
    assert!(!serde_json::to_string(&list(&repository).await)
        .unwrap()
        .contains("fixture-secret"));
}

/// Records the commands a call costs, and can answer some of them with a refusal from Git.
struct CountingRunner {
    inner: Arc<dyn GitRun>,
    calls: Mutex<Vec<Vec<String>>>,
    refuse: Option<fn(&[String]) -> bool>,
}

#[async_trait]
impl GitRun for CountingRunner {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        if self.refuse.is_some_and(|refuse| refuse(args)) {
            return Err(crate::GitError::Command(Box::new(crate::GitCommandError {
                args: args.to_vec(),
                exit_code: Some(128),
                signal: None,
                stdout: Vec::new(),
                stderr: "error: could not lock config file".to_owned(),
            }))
            .into());
        }
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

#[tokio::test]
async fn lists_remotes_without_duplicate_scans() {
    let repository = TempRepo::with_commit().await;
    let runner = CountingRunner {
        inner: repository.runner.clone(),
        calls: Mutex::new(Vec::new()),
        refuse: None,
    };
    assert!(read_remotes(&runner, &repository.path).await.unwrap().is_empty());
    assert_eq!(runner.calls.lock().unwrap().len(), 2);

    repository
        .git(&["remote", "add", "origin", "https://example.test/repo.git"])
        .await;
    runner.calls.lock().unwrap().clear();
    assert_eq!(read_remotes(&runner, &repository.path).await.unwrap().len(), 1);
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 4, "two for the list and two for each remote");
    assert!(calls.contains(&git_args!["remote", "get-url", "--all", "--", "origin"]));
    assert!(calls.contains(&git_args!["config", "--get-all", "remote.origin.pushurl"]));
}

#[tokio::test]
async fn a_snapshot_guards_every_configured_url_and_is_stable_while_nothing_changes() {
    let repository = TempRepo::with_commit().await;
    repository
        .git(&["remote", "add", "origin", "https://example.test/repo.git"])
        .await;
    let first = list(&repository).await.remove(0);
    assert_eq!(list(&repository).await.remove(0).snapshot, first.snapshot);
    // A second fetch URL is not shown, but an edit made without seeing it must not overwrite it.
    repository
        .git(&[
            "remote",
            "set-url",
            "--add",
            "origin",
            "https://example.test/mirror.git",
        ])
        .await;
    let second = list(&repository).await.remove(0);
    assert_eq!(second.fetch_url, first.fetch_url);
    assert_ne!(second.snapshot, first.snapshot);
}

#[test]
fn the_snapshot_key_is_used_as_an_hmac() {
    // RFC 4231, test cases 1, 2 and 6.
    assert_eq!(
        hex::encode(hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hex::encode(hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
    let snapshot = remote_snapshot("origin", Some("https://example.test/repo.git"), None).unwrap();
    assert!(is_snapshot(&snapshot));
    assert_eq!(
        snapshot,
        remote_snapshot("origin", Some("https://example.test/repo.git"), None).unwrap()
    );
    assert_ne!(
        snapshot,
        remote_snapshot("origin", Some("https://example.test/repo.git"), Some("")).unwrap()
    );
}

// --- request validation ---

fn accepted(value: serde_json::Value) -> bool {
    serde_json::from_value::<RepositoryRemoteActionRequest>(value).is_ok_and(|request| request.validate().is_ok())
}

#[test]
fn validates_remote_changes_like_the_renderer() {
    let id = format!("repo-{}", "6".repeat(64));
    let request = |action: serde_json::Value| json!({ "id": id, "action": action });
    let ok = |action: serde_json::Value| accepted(request(action));

    let add_origin = json!({ "kind": "add", "name": "origin", "url": "https://example.test/repo.git" });
    let parsed: RepositoryRemoteActionRequest = serde_json::from_value(request(add_origin.clone())).unwrap();
    assert_eq!(parsed.action, add("origin", "https://example.test/repo.git"));
    assert_eq!(
        sample("repositoryRemoteActionRequestSchema", &parsed),
        request(add_origin)
    );

    assert!(!ok(
        json!({ "kind": "add", "name": "my remote", "url": "https://example.test/repo.git" })
    ));
    assert!(!ok(
        json!({ "kind": "add", "name": "-origin", "url": "https://example.test/repo.git" })
    ));
    assert!(!ok(
        json!({ "kind": "add", "name": "n".repeat(256), "url": "https://example.test/repo.git" })
    ));
    assert!(!ok(json!({ "kind": "add", "name": "origin", "url": "" })));
    assert!(!ok(
        json!({ "kind": "add", "name": "origin", "url": "--upload-pack=sh" })
    ));
    assert!(!ok(
        json!({ "kind": "add", "name": "origin", "url": "https://example.test/a\nb" })
    ));
    assert!(!ok(
        json!({ "kind": "add", "name": "origin", "url": "u".repeat(32_769) })
    ));
    assert!(ok(
        json!({ "kind": "add", "name": "origin", "url": "u".repeat(32_768) })
    ));
    assert!(!ok(
        json!({ "kind": "add", "name": "origin", "url": "https://example.test/repo.git", "fetch": true })
    ));
    assert!(!ok(json!({ "kind": "add", "name": "origin" })));

    assert!(ok(json!({ "kind": "rename", "name": "origin", "newName": "upstream" })));
    assert!(!ok(
        json!({ "kind": "rename", "name": "origin", "newName": "up stream" })
    ));
    assert!(ok(json!({ "kind": "remove", "name": "origin" })));
    assert!(!ok(json!({ "kind": "remove", "name": "" })));
    assert!(ok(
        json!({ "kind": "set-url", "name": "origin", "url": "git@example.test:team/repo.git", "push": true })
    ));
    assert!(!ok(
        json!({ "kind": "set-url", "name": "origin", "url": "git@example.test:team/repo.git" })
    ));
    assert!(ok(
        json!({ "kind": "set-automatic-fetch", "name": "origin", "enabled": false })
    ));
    assert!(!ok(
        json!({ "kind": "set-automatic-fetch", "name": "origin", "enabled": "no" })
    ));

    let snapshot = "e".repeat(64);
    let edit = |push_url: serde_json::Value| {
        json!({
            "kind": "edit",
            "name": "origin",
            "newName": "team",
            "url": "https://example.test/repo.git",
            "pushUrl": push_url,
            "snapshot": snapshot,
        })
    };
    assert!(ok(edit(json!(null))));
    assert!(ok(edit(json!("https://example.test/push.git"))));
    assert!(!ok(edit(json!("-push"))));
    // `pushUrl` is nullable, not optional.
    let mut without = edit(json!(null));
    without.as_object_mut().unwrap().remove("pushUrl");
    assert!(!ok(without));
    let mut stale = edit(json!(null));
    stale["snapshot"] = json!("E".repeat(64));
    assert!(!ok(stale));

    assert!(!ok(json!({ "kind": "prune", "name": "origin" })));
    assert!(!accepted(
        json!({ "id": "repo", "action": { "kind": "remove", "name": "origin" } })
    ));
    assert!(!accepted(
        json!({ "id": id, "action": { "kind": "remove", "name": "origin" }, "force": true })
    ));

    for action in [
        add("origin", "https://example.test/repo.git"),
        RepositoryRemoteAction::Rename {
            name: "origin".to_owned(),
            new_name: "team".to_owned(),
        },
        remove("origin"),
        set_url("origin", "/srv/git/repo.git", true),
        RepositoryRemoteAction::SetAutomaticFetch {
            name: "origin".to_owned(),
            enabled: true,
        },
        RepositoryRemoteAction::Edit {
            name: "origin".to_owned(),
            new_name: "team".to_owned(),
            url: "https://example.test/repo.git".to_owned(),
            push_url: None,
            snapshot: snapshot.clone(),
        },
        RepositoryRemoteAction::Edit {
            name: "origin".to_owned(),
            new_name: "team".to_owned(),
            url: "https://example.test/repo.git".to_owned(),
            push_url: Some("https://example.test/push.git".to_owned()),
            snapshot: snapshot.clone(),
        },
    ] {
        assert!(action.validate().is_ok());
        let value = sample("repositoryRemoteActionSchema", &action);
        assert_eq!(serde_json::from_value::<RepositoryRemoteAction>(value).unwrap(), action);
    }
}

#[test]
fn a_remote_reads_its_preference_default_and_writes_every_field() {
    let remote: RepositoryRemote = serde_json::from_value(json!({
        "name": "origin",
        "fetchUrl": "https://example.test/repo.git",
        "pushUrl": null,
        "branchCount": 0,
    }))
    .unwrap();
    assert!(remote.fetch_automatically);
    assert_eq!(remote.snapshot, None);
    assert_eq!(
        sample("repositoryRemoteSchema", &remote),
        json!({
            "name": "origin",
            "fetchUrl": "https://example.test/repo.git",
            "pushUrl": null,
            "branchCount": 0,
            "fetchAutomatically": true,
        })
    );
    let blocked = RepositoryRemoteActionResult::Blocked {
        repository_id: repository_id(),
        reason: RepositoryRemoteFailureReason::InvalidName,
        message: "Enter a valid remote name.".to_owned(),
        remotes: vec![remote.clone()],
    };
    let value = serde_json::to_value(&blocked).unwrap();
    assert_eq!(value["status"], "blocked");
    assert_eq!(value["reason"], "invalid-name");
    let replaced = blocked.with_remotes(Vec::new());
    assert!(replaced.remotes().is_empty() && !replaced.is_applied());
    for (reason, spelling) in [
        (RepositoryRemoteFailureReason::Exists, "exists"),
        (RepositoryRemoteFailureReason::InvalidUrl, "invalid-url"),
        (RepositoryRemoteFailureReason::NotFound, "not-found"),
        (RepositoryRemoteFailureReason::Other, "other"),
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), spelling);
    }
}
