//! Tags pushed to, and branches and tags deleted on, remotes. Every remote is a local bare
//! repository.

use std::path::PathBuf;

use super::*;
use crate::error::GitError;
use crate::repositories::network::fixtures::Fixture;
use RepositoryReferenceFailureReason as Reason;

fn create_published(commit: &str, name: &str, remote: &str) -> Value {
    json!({
        "kind": "create-tag", "name": name, "message": "", "pushRemote": remote,
        "startPoint": { "kind": "commit", "commitId": commit }
    })
}

fn delete_upstream(name: &str) -> Value {
    json!({
        "kind": "delete-branch", "fullName": format!("refs/heads/{name}"), "force": false, "deleteUpstream": true
    })
}

fn delete_tag(name: &str, remotes: &[&str]) -> Value {
    json!({ "kind": "delete-tag", "fullName": format!("refs/tags/{name}"), "remoteNames": remotes })
}

async fn add_second_remote(fixture: &Fixture, name: &str) -> PathBuf {
    let path = fixture.local.sibling(&format!("{name}.git"));
    fixture
        .local
        .git_in(
            fixture.local.root.path(),
            &["init", "--quiet", "--bare", "--initial-branch=main", text(&path)],
        )
        .await;
    fixture.local.git(&["remote", "add", name, text(&path)]).await;
    path
}

#[tokio::test]
async fn pushes_a_created_or_existing_tag_and_deletes_selected_remote_copies() {
    let fixture = Fixture::published().await;
    let commit = fixture.local.head().await;
    assert_applied(&apply(&fixture.local, create_published(&commit, "published", "origin")).await);
    assert_eq!(
        fixture.remote_git(&["cat-file", "-t", "refs/tags/published"]).await,
        "tag"
    );
    let push = json!({ "kind": "push-tag", "fullName": "refs/tags/published", "remote": "origin" });
    let pushed = apply(&fixture.local, push).await;
    assert_applied(&pushed);
    assert_eq!(pushed.message(), "Pushed tag 'published' to 'origin'.");
    assert_applied(&apply(&fixture.local, delete_tag("published", &["origin", "origin"])).await);
    assert_eq!(output(&fixture.local, &["tag", "--list"]).await, None);
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "");
}

#[tokio::test]
async fn pushes_exactly_one_tag_even_when_git_is_configured_to_follow_tags() {
    let fixture = Fixture::published().await;
    fixture.local.git(&["tag", "lightweight"]).await;
    fixture
        .local
        .git(&["tag", "-a", "-m", "reachable", "annotated-at-base"])
        .await;
    fixture.local.git(&["config", "push.followTags", "true"]).await;
    let push = json!({ "kind": "push-tag", "fullName": "refs/tags/lightweight", "remote": "origin" });
    assert_applied(&apply(&fixture.local, push).await);
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "lightweight");
}

#[tokio::test]
async fn reports_a_partial_tag_push_failure_and_retains_the_created_local_annotated_tag() {
    let repository = TempRepo::with_commit().await;
    let missing = repository.sibling("missing.git");
    repository.git(&["remote", "add", "missing", text(&missing)]).await;
    let commit = repository.head().await;
    let result = apply(&repository, create_published(&commit, "retained", "missing")).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(
        message,
        "Created annotated tag 'retained'. The remote or its branch no longer exists. Fetch with pruning, then choose another branch or update its tracking settings."
    );
    assert_eq!(repository.git(&["cat-file", "-t", "refs/tags/retained"]).await, "tag");
}

#[cfg(unix)]
#[tokio::test]
async fn retains_local_references_on_denied_remote_deletion_and_deletes_only_the_reviewed_mapped_upstream() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    local.git(&["push", "--quiet", "-u", "origin", "topic:published"]).await;
    fixture.remote_git(&["config", "receive.denyDeletes", "true"]).await;
    let refused = apply(local, delete_upstream("topic")).await;
    let (message, _) = assert_blocked(&refused, Reason::Other, false);
    assert!(message.contains("local reference was retained"), "{message}");
    assert!(message.contains("The remote rejected the push."), "{message}");
    assert_eq!(local.git(&["rev-parse", "topic"]).await, local.head().await);
    assert_eq!(
        fixture.remote_git(&["rev-parse", "published"]).await,
        local.head().await
    );

    local.git(&["tag", "-a", "-m", "", "empty-tag"]).await;
    local.git(&["push", "--quiet", "origin", "refs/tags/empty-tag"]).await;
    let hook = fixture.remote.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho 'protected tag' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let refused = apply(local, delete_tag("empty-tag", &["origin"])).await;
    assert_blocked(&refused, Reason::Other, false);
    assert!(refused.output().contains("protected tag"));
    assert_eq!(local.git(&["cat-file", "-t", "empty-tag"]).await, "tag");

    std::fs::remove_file(&hook).unwrap();
    fixture.remote_git(&["config", "receive.denyDeletes", "false"]).await;
    assert_applied(&apply(local, delete_upstream("topic")).await);
    assert_eq!(
        fixture
            .remote_git(&["for-each-ref", "--format=%(refname)", "refs/heads"])
            .await,
        "refs/heads/main"
    );
    assert_eq!(output(local, &["branch", "--list", "topic"]).await, None);
    assert_applied(&apply(local, delete_tag("empty-tag", &["origin"])).await);
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "");
}

/// Adds a commit to `branch` in the remote repository, as a push from another clone does.
async fn push_from_elsewhere(fixture: &Fixture, branch: &str) -> String {
    let commit = fixture
        .remote_git(&[
            "-c",
            "user.name=Colleague",
            "-c",
            "user.email=colleague@example.test",
            "commit-tree",
            "-p",
            branch,
            "-m",
            "elsewhere",
            &format!("{branch}^{{tree}}"),
        ])
        .await;
    fixture
        .remote_git(&["update-ref", &format!("refs/heads/{branch}"), &commit])
        .await;
    commit
}

#[tokio::test]
async fn keeps_an_upstream_with_commits_that_were_not_fetched() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    local.git(&["push", "--quiet", "-u", "origin", "topic"]).await;
    let pushed = push_from_elsewhere(&fixture, "topic").await;
    let mut forced = delete_upstream("topic");
    forced["force"] = json!(true);
    for action in [delete_upstream("topic"), forced] {
        let refused = apply(local, action).await;
        let (message, _) = assert_blocked(&refused, Reason::Other, false);
        assert_eq!(
            message,
            "The local reference was retained. The branch on the remote was changed or deleted since the last fetch, so nothing was deleted there. Fetch with pruning and review it first."
        );
        assert_eq!(fixture.remote_git(&["rev-parse", "topic"]).await, pushed);
        assert!(output(local, &["rev-parse", "refs/heads/topic"]).await.is_some());
    }

    local.git(&["fetch", "--quiet", "origin"]).await;
    let deleted = apply(local, delete_upstream("topic")).await;
    assert_applied(&deleted);
    // Nothing here names the commit any more, so the output does.
    assert!(
        deleted
            .output()
            .contains(&format!("Deleted remote branch origin/topic (was {pushed}).")),
        "{}",
        deleted.output()
    );
    assert_eq!(fixture.remote_git(&["branch", "--list", "topic"]).await, "");
    assert_eq!(output(local, &["branch", "--list", "topic"]).await, None);
}

#[tokio::test]
async fn refuses_to_delete_an_upstream_that_was_never_fetched() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    local.git(&["push", "--quiet", "-u", "origin", "topic"]).await;
    local.git(&["update-ref", "-d", "refs/remotes/origin/topic"]).await;
    let refused = apply(local, delete_upstream("topic")).await;
    let (message, _) = assert_blocked(&refused, Reason::NotFound, false);
    assert_eq!(
        message,
        "The remote branch is not known in this repository, so its commits cannot be reviewed. Fetch first, or delete only the local branch."
    );
    assert!(output(local, &["rev-parse", "refs/heads/topic"]).await.is_some());
    assert_ne!(fixture.remote_git(&["branch", "--list", "topic"]).await, "");
}

#[tokio::test]
async fn names_the_remotes_already_updated_when_a_later_one_fails() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    let missing = local.sibling("missing.git");
    local.git(&["remote", "add", "backup", text(&missing)]).await;
    local.git(&["tag", "v1"]).await;
    local.git(&["push", "--quiet", "origin", "refs/tags/v1"]).await;
    let result = apply(local, delete_tag("v1", &["origin", "backup"])).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert!(message.starts_with("The local reference was retained. "), "{message}");
    assert!(message.ends_with(" Completed remotes: origin."), "{message}");
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "");
    assert_eq!(local.git(&["tag", "--list"]).await, "v1");
}

#[tokio::test]
async fn deletes_a_tag_on_every_selected_remote() {
    let fixture = Fixture::published().await;
    let backup = add_second_remote(&fixture, "backup").await;
    let local = &fixture.local;
    local.git(&["tag", "v1"]).await;
    for remote in ["origin", "backup"] {
        local.git(&["push", "--quiet", remote, "refs/tags/v1"]).await;
    }
    assert_applied(&apply(local, delete_tag("v1", &["origin", "backup"])).await);
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "");
    assert_eq!(local.git_in(&backup, &["tag", "--list"]).await, "");
    assert_eq!(output(local, &["tag", "--list"]).await, None);
}

/// Somebody moved the tag on one remote, and another remote never had it.
#[tokio::test]
async fn keeps_a_tag_on_a_remote_where_it_is_another_one() {
    let fixture = Fixture::published().await;
    let backup = add_second_remote(&fixture, "backup").await;
    let local = &fixture.local;
    local.git(&["tag", "-a", "-m", "one", "v1"]).await;
    local.git(&["push", "--quiet", "origin", "refs/tags/v1"]).await;
    let moved = push_from_elsewhere(&fixture, "main").await;
    fixture.remote_git(&["update-ref", "refs/tags/v1", &moved]).await;
    let refused = apply(local, delete_tag("v1", &["backup", "origin"])).await;
    let (message, _) = assert_blocked(&refused, Reason::Other, false);
    assert_eq!(
        message,
        format!(
            "The local reference was retained. The tag on 'origin' is another one ({}), so it was not deleted there. To \
             review it, delete the tag only here and fetch the tags of that remote. Completed remotes: backup.",
            &moved[..7]
        )
    );
    assert_eq!(fixture.remote_git(&["rev-parse", "refs/tags/v1"]).await, moved);
    assert_eq!(local.git(&["tag", "--list"]).await, "v1");
    assert_eq!(local.git_in(&backup, &["tag", "--list"]).await, "");

    // What the message says leads to the deletion.
    assert_applied(&apply(local, delete_tag("v1", &[])).await);
    local.git(&["fetch", "--quiet", "--tags", "origin"]).await;
    assert_applied(&apply(local, delete_tag("v1", &["origin", "backup"])).await);
    assert_eq!(fixture.remote_git(&["tag", "--list"]).await, "");
    assert_eq!(output(local, &["tag", "--list"]).await, None);
}

#[tokio::test]
async fn refuses_an_upstream_deletion_without_a_remote_upstream() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "plain"]).await;
    local.git(&["branch", "--track", "local-upstream", "main"]).await;
    let before = state(local).await;
    for name in ["plain", "local-upstream"] {
        let result = apply(local, delete_upstream(name)).await;
        let (message, _) = assert_blocked(&result, Reason::NotFound, false);
        assert_eq!(message, "This branch has no configured remote upstream to delete.");
    }
    assert_eq!(state(local).await, before);
}

#[tokio::test]
async fn refuses_unconfigured_remotes_and_transports_that_run_a_program() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["tag", "v1"]).await;
    let commit = local.head().await;
    let runner = RecordingRunner::new(local);
    for value in [
        create_published(&commit, "v2", "absent"),
        delete_tag("v1", &["origin", "absent"]),
        json!({ "kind": "push-tag", "fullName": "refs/tags/v1", "remote": "--receive-pack=touch" }),
        json!({ "kind": "push-tag", "fullName": "refs/tags/v1", "remote": text(&fixture.remote) }),
    ] {
        let input = request(&runner, &local.path, value).await;
        let result = apply_input(&runner, &input).await;
        let (message, _) = assert_blocked(&result, Reason::NotFound, false);
        assert_eq!(
            message,
            "A selected remote is no longer configured. Review the remote selection again."
        );
    }
    // Every push URL is checked, not only the first.
    let url = ["remote", "set-url", "--push", "origin", text(&fixture.remote)];
    local.git(&url).await;
    local
        .git(&["remote", "set-url", "--add", "--push", "origin", "ext::sh -c touch"])
        .await;
    for value in [
        create_published(&commit, "v2", "origin"),
        delete_tag("v1", &["origin"]),
        json!({ "kind": "push-tag", "fullName": "refs/tags/v1", "remote": "origin" }),
        delete_upstream("main"),
    ] {
        let input = request(&runner, &local.path, value).await;
        let result = apply_input(&runner, &input).await;
        let (message, _) = assert_blocked(&result, Reason::Other, false);
        assert_eq!(
            message,
            "The configured transport for 'origin' is unavailable. Review its URL first."
        );
    }
    assert_eq!(runner.mutations(), [], "nothing was created, deleted or pushed");
}

#[tokio::test]
async fn keeps_the_local_reference_when_the_repository_changed_during_the_remote_deletion() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    local.git(&["push", "--quiet", "-u", "origin", "topic"]).await;
    let (path, head) = (local.git_dir(), local.head().await);
    // Another program creates a branch while the push runs.
    let runner = RecordingRunner::intercepting(local, move |args| {
        if args[0] == "push" {
            std::fs::write(path.join("refs/heads/elsewhere"), format!("{head}\n")).unwrap();
        }
        None
    });
    let input = request(&runner, &local.path, delete_upstream("topic")).await;
    let result = apply_input(&runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(
        message,
        "Remote deletion completed, but local references changed. The local reference was retained; review it again."
    );
    assert!(output(local, &["rev-parse", "refs/heads/topic"]).await.is_some());
    assert_eq!(fixture.remote_git(&["branch", "--list", "topic"]).await, "");
}

#[tokio::test]
async fn a_cancelled_remote_deletion_is_blocked_and_keeps_the_local_reference() {
    let fixture = Fixture::published().await;
    fixture.local.git(&["tag", "v1"]).await;
    let runner = RecordingRunner::intercepting(&fixture.local, |args| {
        (args[0] == "push").then(|| Err(GitError::Cancelled.into()))
    });
    let input = request(&runner, fixture.cwd(), delete_tag("v1", &["origin"])).await;
    let result = apply_input(&runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(
        message,
        "The local reference was retained. Remote update did not complete. Refresh before retrying."
    );
    assert_eq!(fixture.local.git(&["tag", "--list"]).await, "v1");
}

#[tokio::test]
async fn reports_commands_progress_and_output_of_a_push() {
    let fixture = Fixture::published().await;
    let commit = fixture.local.head().await;
    let commands = Arc::new(Mutex::new(Vec::new()));
    let progress = Arc::new(Mutex::new(Vec::new()));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let mut input = request(
        &*fixture.local.runner,
        fixture.cwd(),
        create_published(&commit, "v1", "origin"),
    )
    .await;
    let sink = commands.clone();
    input.on_command = Some(Arc::new(move |args: &[String]| {
        sink.lock().unwrap().push(args.join(" "))
    }));
    let sink = progress.clone();
    input.on_progress = Some(Arc::new(move |value| sink.lock().unwrap().push(value)));
    let sink = lines.clone();
    input.on_output = Some(Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_owned())));
    assert_applied(&apply_input(&*fixture.local.runner, &input).await);

    assert_eq!(
        *commands.lock().unwrap(),
        [
            format!("tag --annotate --cleanup=whitespace --file=- v1 {commit}"),
            "push --progress --porcelain --no-follow-tags -- origin refs/tags/v1:refs/tags/v1".to_owned(),
        ]
    );
    let progress = progress.lock().unwrap();
    assert!(
        progress
            .iter()
            .any(|value| value.phase == "Writing objects" && value.percent == Some(100)),
        "{progress:?}"
    );
    let lines = lines.lock().unwrap();
    assert!(
        lines.iter().any(|line| line.starts_with("Writing objects: 100%")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|line| line.ends_with('\n')));
}
