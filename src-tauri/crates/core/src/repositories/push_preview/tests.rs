use std::sync::{Arc, Mutex};

use serde_json::json;

use super::*;
use crate::dto::{FailureReason, OperationKind, OperationStatus, RepositoryOperation};
use crate::error::ErrorCode;
use crate::ipc::validate::is_uuid;
use crate::repositories::network::fixtures::{fetch, push, push_request, repository_id, target, text, Fixture, OWNER};
use crate::repositories::network::{NetworkPlan, PushForce};
use crate::testing::contract::sample;

const MAIN: [(&str, &str); 1] = [("refs/heads/main", "main")];

fn request(tags: bool) -> RepositoryPushPreviewRequest {
    RepositoryPushPreviewRequest {
        id: repository_id(),
        remote: "origin".to_owned(),
        targets: vec![target("refs/heads/main", "main")],
        tags,
    }
}

fn forced(token: Option<&str>, tags: bool) -> NetworkPushRequest {
    push_request(&MAIN, false, tags, PushForce::WithLease, token)
}

async fn review(store: &PushPreviewStore, f: &Fixture) -> RepositoryPushPreview {
    let preview = store
        .preview(&*f.local.runner, f.cwd(), OWNER, &request(false))
        .await
        .unwrap();
    sample("repositoryPushPreviewSchema", &preview);
    preview
}

async fn confirm(store: &PushPreviewStore, f: &Fixture, token: Option<&str>) -> crate::Result<Vec<String>> {
    store
        .consume(
            &*f.local.runner,
            f.cwd(),
            OWNER,
            &repository_id(),
            &forced(token, false),
        )
        .await
}

/// Confirms a review and runs the push it allows, as the repository service does.
async fn force(store: &PushPreviewStore, f: &Fixture, token: &str) -> RepositoryOperation {
    let args = confirm(store, f, Some(token)).await.unwrap();
    let command = std::iter::once("git")
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    f.run_plan(NetworkPlan {
        kind: OperationKind::Push,
        args,
        title: "Push 'main' to 'origin'".to_owned(),
        command,
    })
    .await
}

fn code(error: &crate::Error) -> Option<ErrorCode> {
    error.as_expected().map(|expected| expected.code)
}

#[tokio::test]
async fn keeps_the_reviewed_lease_when_a_fetch_advances_tracking_refs_then_permits_a_fresh_review() {
    let f = Fixture::published().await;
    let store = PushPreviewStore::new();
    let baseline = f.local.head().await;
    f.local
        .git(&["commit", "--quiet", "--allow-empty", "-m", "local"])
        .await;
    let reviewed = review(&store, &f).await;
    assert!(is_uuid(&reviewed.token));
    assert_eq!(reviewed.remote, "origin");
    assert_eq!(reviewed.tag_count, 0);
    assert_eq!(
        reviewed.targets,
        [RepositoryPushPreviewTarget {
            full_name: "refs/heads/main".to_owned(),
            remote_branch: "main".to_owned(),
            local_id: f.local.head().await,
            remote_id: Some(baseline.clone()),
            replaced_commits: 0,
        }]
    );

    let other = f.peer("peer").await;
    f.local
        .git_in(&other, &["commit", "--quiet", "--allow-empty", "-m", "remote"])
        .await;
    f.local.git_in(&other, &["push", "--quiet", "origin", "main"]).await;
    let advanced = f.remote_git(&["rev-parse", "main"]).await;
    f.network(fetch(Some("origin"), true, false)).await;

    let refused = force(&store, &f, &reviewed.token).await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(refused.failure_reason, Some(FailureReason::Lease));
    assert!(!refused.can_force_with_lease);
    assert!(
        refused
            .command
            .contains(&format!("--force-with-lease=refs/heads/main:{baseline}")),
        "{}",
        refused.command
    );
    assert_eq!(f.remote_git(&["rev-parse", "main"]).await, advanced);

    // A force without a review is refused before any command is built.
    let unreviewed = confirm(&store, &f, None).await.unwrap_err();
    assert_eq!(code(&unreviewed), Some(ErrorCode::StaleSnapshot));
    assert_eq!(unreviewed.to_string(), "Review the force push before confirming it.");

    let fresh = review(&store, &f).await;
    assert_eq!(fresh.targets[0].remote_id.as_deref(), Some(advanced.as_str()));
    assert_eq!(fresh.targets[0].replaced_commits, 1);
    assert_eq!(force(&store, &f, &fresh.token).await.status, OperationStatus::Succeeded);
    assert_eq!(f.remote_git(&["rev-parse", "main"]).await, f.local.head().await);

    // A review is spent by the push it allowed.
    let spent = confirm(&store, &f, Some(&fresh.token)).await.unwrap_err();
    assert_eq!(code(&spent), Some(ErrorCode::StaleSnapshot));
}

#[tokio::test]
async fn refuses_moved_sources_retargeted_urls_cross_window_tokens_and_unknown_remote_branches() {
    let f = Fixture::published().await;
    let store = PushPreviewStore::new();
    let preview = review(&store, &f).await;
    f.local
        .git(&["commit", "--quiet", "--allow-empty", "-m", "changed after review"])
        .await;
    let moved = confirm(&store, &f, Some(&preview.token)).await.unwrap_err();
    assert_eq!(code(&moved), Some(ErrorCode::StaleSnapshot));
    assert!(moved.to_string().contains("changed"), "{moved}");

    let second = review(&store, &f).await;
    let cross = store
        .consume(
            &*f.local.runner,
            f.cwd(),
            OWNER + 1,
            &repository_id(),
            &forced(Some(&second.token), false),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&cross), Some(ErrorCode::StaleSnapshot));
    assert_eq!(cross.to_string(), "Review the force push before confirming it.");
    let elsewhere = store
        .consume(
            &*f.local.runner,
            f.cwd(),
            OWNER,
            &format!("repo-{}", "b".repeat(64)),
            &forced(Some(&second.token), false),
        )
        .await
        .unwrap_err();
    assert_eq!(elsewhere.to_string(), "Review the force push before confirming it.");

    // The owner's review survived both attempts, and is refused once the destination moves.
    let redirected = f.local.sibling("other.git");
    f.local
        .git_in(f.local.root.path(), &["init", "--quiet", "--bare", text(&redirected)])
        .await;
    f.local
        .git(&["remote", "set-url", "--push", "origin", text(&redirected)])
        .await;
    let retargeted = confirm(&store, &f, Some(&second.token)).await.unwrap_err();
    assert_eq!(code(&retargeted), Some(ErrorCode::StaleSnapshot));
    assert_eq!(
        retargeted.to_string(),
        "The push selection or local references changed. Review the push again."
    );
    assert_eq!(f.local.git_in(&redirected, &["for-each-ref"]).await, "");

    f.local.git(&["config", "--unset-all", "remote.origin.pushurl"]).await;
    f.local.git(&["update-ref", "-d", "refs/remotes/origin/main"]).await;
    let unknown = review(&store, &f).await;
    assert_eq!(unknown.targets[0].remote_id, None);
    assert_eq!(unknown.targets[0].replaced_commits, 0);
    let refused = force(&store, &f, &unknown.token).await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(refused.failure_reason, Some(FailureReason::Lease));
    assert!(refused.command.contains("--force-with-lease=refs/heads/main: "));
}

#[tokio::test]
async fn rejects_a_diverged_push_and_only_overwrites_after_an_explicit_lease_checked_retry() {
    let f = Fixture::new().await;
    let store = PushPreviewStore::new();
    f.network(push(&MAIN, true, false)).await;
    let other = f.peer("other").await;
    f.peer_commit(&other, "remote.txt", "remote\n", "remote commit").await;
    f.local.commit_file("local.txt", "local\n", "local commit").await;
    let remote_tip = f.remote_git(&["rev-parse", "refs/heads/main"]).await;

    let rejected = f.network(push(&MAIN, false, false)).await;
    assert_eq!(rejected.status, OperationStatus::Failed);
    assert_eq!(rejected.failure_reason, Some(FailureReason::NotFastForward));
    assert!(rejected.can_force_with_lease);
    // Nothing was overwritten: an ordinary push never falls back to a force.
    assert_eq!(f.remote_git(&["rev-parse", "refs/heads/main"]).await, remote_tip);

    // The lease is stale until the remote's commit is fetched, so even a lease-checked push refuses.
    let stale_preview = review(&store, &f).await;
    let stale = force(&store, &f, &stale_preview.token).await;
    assert_eq!(stale.status, OperationStatus::Failed);
    assert_eq!(stale.failure_reason, Some(FailureReason::Lease));
    assert!(!stale.can_force_with_lease);
    assert_eq!(f.remote_git(&["rev-parse", "refs/heads/main"]).await, remote_tip);

    f.network(fetch(Some("origin"), false, false)).await;
    let fresh_preview = review(&store, &f).await;
    assert_eq!(fresh_preview.targets[0].replaced_commits, 1);
    let forced = force(&store, &f, &fresh_preview.token).await;
    assert_eq!(forced.status, OperationStatus::Succeeded);
    assert_eq!(forced.message, "Pushed.");
    assert_eq!(
        f.remote_git(&["rev-parse", "refs/heads/main"]).await,
        f.local.head().await
    );
}

#[tokio::test]
async fn reviews_tags_with_the_push_and_refuses_when_they_change() {
    let f = Fixture::published().await;
    let store = PushPreviewStore::new();
    f.local.git(&["tag", "lightweight"]).await;
    f.local.git(&["tag", "-a", "-m", "annotated", "release"]).await;
    let tagged = |token: Option<&str>| forced(token, true);
    let preview = store
        .preview(&*f.local.runner, f.cwd(), OWNER, &request(true))
        .await
        .unwrap();
    sample("repositoryPushPreviewSchema", &preview);
    assert_eq!(preview.tag_count, 2);

    // The tag choice is part of what was reviewed.
    let without_tags = confirm(&store, &f, Some(&preview.token)).await.unwrap_err();
    assert_eq!(code(&without_tags), Some(ErrorCode::StaleSnapshot));

    let preview = store
        .preview(&*f.local.runner, f.cwd(), OWNER, &request(true))
        .await
        .unwrap();
    let head = f.local.head().await;
    let annotated = f.local.git(&["rev-parse", "refs/tags/release"]).await;
    let args = store
        .consume(
            &*f.local.runner,
            f.cwd(),
            OWNER,
            &repository_id(),
            &tagged(Some(&preview.token)),
        )
        .await
        .unwrap();
    assert_eq!(
        args,
        [
            "push".to_owned(),
            "--progress".to_owned(),
            "--no-follow-tags".to_owned(),
            format!("--force-with-lease=refs/heads/main:{head}"),
            "--".to_owned(),
            "origin".to_owned(),
            format!("{head}:refs/heads/main"),
            format!("{head}:refs/tags/lightweight"),
            format!("{annotated}:refs/tags/release"),
        ]
    );

    let preview = store
        .preview(&*f.local.runner, f.cwd(), OWNER, &request(true))
        .await
        .unwrap();
    f.local.git(&["tag", "later"]).await;
    let changed = store
        .consume(
            &*f.local.runner,
            f.cwd(),
            OWNER,
            &repository_id(),
            &tagged(Some(&preview.token)),
        )
        .await
        .unwrap_err();
    assert_eq!(
        changed.to_string(),
        "The push selection or local references changed. Review the push again."
    );
}

/// Together they are longer than a command line of Windows.
#[tokio::test]
async fn pushes_as_many_tags_as_a_review_allows() {
    let f = Fixture::published().await;
    let store = PushPreviewStore::new();
    let head = f.local.head().await;
    let created: String = (0..TAG_LIMIT)
        .map(|index| format!("create refs/tags/release-{index:04} {head}\n"))
        .collect();
    let options = RunOptions::new(&f.local.path).stdin(created).timeout_ms(300_000);
    let update = git_args!["update-ref", "--stdin"];
    f.local.runner.run(&update, options).await.unwrap();
    let preview = store
        .preview(&*f.local.runner, f.cwd(), OWNER, &request(true))
        .await
        .unwrap();
    assert_eq!(preview.tag_count, TAG_LIMIT as u32);
    let pushed = forced(Some(&preview.token), true);
    let args = store
        .consume(&*f.local.runner, f.cwd(), OWNER, &repository_id(), &pushed)
        .await
        .unwrap();
    assert_eq!(
        args[6..],
        [format!("{head}:refs/heads/main"), "refs/tags/*:refs/tags/*".to_owned()]
    );
    let options = RunOptions::new(&f.local.path).timeout_ms(300_000);
    f.local.runner.run(&args, options).await.unwrap();
    let there = f
        .remote_git(&["for-each-ref", "--format=%(objectname)", "refs/tags"])
        .await;
    assert_eq!(there.lines().filter(|id| *id == head).count(), TAG_LIMIT);
}

#[tokio::test]
async fn refuses_selections_it_cannot_review() {
    let f = Fixture::published().await;
    let store = PushPreviewStore::new();
    let review_of = |targets: Vec<crate::repositories::network::RepositoryPushTarget>| {
        let request = RepositoryPushPreviewRequest {
            targets,
            ..request(false)
        };
        let store = &store;
        let f = &f;
        async move { store.preview(&*f.local.runner, f.cwd(), OWNER, &request).await }
    };

    let twice = review_of(vec![
        target("refs/heads/main", "main"),
        target("refs/heads/main", "main"),
    ])
    .await
    .unwrap_err();
    assert_eq!(code(&twice), Some(ErrorCode::InvalidRequest));
    assert_eq!(twice.to_string(), "Choose each destination branch once.");
    let not_a_branch = review_of(vec![target("refs/tags/v1", "main")]).await.unwrap_err();
    assert_eq!(not_a_branch.to_string(), "Choose each destination branch once.");
    for (refused, expected) in [
        (
            target("refs/heads/main", "bad..name"),
            "Enter a valid destination branch name before pushing.",
        ),
        (
            target("refs/heads/missing", "main"),
            "The selected local branch no longer exists.",
        ),
        (
            target("refs/heads/main~0", "main"),
            "The selected local branch no longer exists.",
        ),
    ] {
        let error = review_of(vec![refused]).await.unwrap_err();
        assert_eq!(code(&error), Some(ErrorCode::InvalidRequest));
        assert_eq!(error.to_string(), expected);
    }

    // The selection itself is reviewed: another destination or remote needs its own review.
    let preview = review(&store, &f).await;
    let mut renamed = forced(Some(&preview.token), false);
    renamed.targets[0].remote_branch = "other".to_owned();
    let changed = store
        .consume(&*f.local.runner, f.cwd(), OWNER, &repository_id(), &renamed)
        .await
        .unwrap_err();
    assert_eq!(code(&changed), Some(ErrorCode::StaleSnapshot));
    let preview = review(&store, &f).await;
    let mut tracked = forced(Some(&preview.token), false);
    tracked.targets[0].set_upstream = Some(true);
    assert!(store
        .consume(&*f.local.runner, f.cwd(), OWNER, &repository_id(), &tracked)
        .await
        .is_err());

    f.local
        .git(&["remote", "set-url", "--add", "--push", "origin", text(&f.remote)])
        .await;
    f.local
        .git(&[
            "remote",
            "set-url",
            "--add",
            "--push",
            "origin",
            "https://example.test/mirror.git",
        ])
        .await;
    let several = review_of(vec![target("refs/heads/main", "main")]).await.unwrap_err();
    assert_eq!(code(&several), Some(ErrorCode::Unavailable));
    assert_eq!(
        several.to_string(),
        "Force push requires one push URL. Choose a remote with a single destination."
    );
}

#[tokio::test]
async fn a_review_expires_and_is_forgotten_with_its_window_or_repository() {
    let f = Fixture::published().await;
    let now = Arc::new(Mutex::new(time::OffsetDateTime::now_utc()));
    let source = Arc::clone(&now);
    let store = PushPreviewStore::with_clock(Arc::new(move || *source.lock().unwrap()));
    let advance = |minutes| *now.lock().unwrap() += time::Duration::minutes(minutes);

    let early = review(&store, &f).await;
    advance(4);
    assert!(confirm(&store, &f, Some(&early.token)).await.is_ok());
    let late = review(&store, &f).await;
    advance(6);
    let expired = confirm(&store, &f, Some(&late.token)).await.unwrap_err();
    assert_eq!(
        expired.to_string(),
        "The push selection or local references changed. Review the push again."
    );

    // Releasing is scoped to the window and repository it names.
    let kept = review(&store, &f).await;
    store.release(Some(OWNER + 1), None);
    store.release(Some(OWNER), Some("repo-elsewhere"));
    assert!(confirm(&store, &f, Some(&kept.token)).await.is_ok());
    for (owner, repository) in [
        (Some(OWNER), None),
        (None, Some(repository_id())),
        (Some(OWNER), Some(repository_id())),
        (None, None),
    ] {
        let released = review(&store, &f).await;
        store.release(owner, repository.as_deref());
        let error = confirm(&store, &f, Some(&released.token)).await.unwrap_err();
        assert_eq!(error.to_string(), "Review the force push before confirming it.");
    }

    // Only the newest reviews are kept, and an expired one makes room first.
    let oldest = review(&store, &f).await;
    let mut newest = oldest.clone();
    for _ in 0..PREVIEW_LIMIT {
        newest = review(&store, &f).await;
    }
    assert_eq!(lock(&store.entries).len(), PREVIEW_LIMIT);
    assert!(confirm(&store, &f, Some(&oldest.token)).await.is_err());
    assert!(confirm(&store, &f, Some(&newest.token)).await.is_ok());
    advance(6);
    review(&store, &f).await;
    assert_eq!(lock(&store.entries).len(), 1);
}

#[test]
fn validates_push_review_requests() {
    let id = format!("repo-{}", "5".repeat(64));
    let request = json!({
        "id": id,
        "remote": "origin",
        "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
        "tags": false,
    });
    let accepted = |value: serde_json::Value| {
        serde_json::from_value::<RepositoryPushPreviewRequest>(value).is_ok_and(|request| request.validate().is_ok())
    };
    let parsed: RepositoryPushPreviewRequest = serde_json::from_value(request.clone()).unwrap();
    assert!(parsed.validate().is_ok());
    assert_eq!(sample("repositoryPushPreviewRequestSchema", &parsed), request);

    assert!(!accepted(
        json!({ "id": "repo", "remote": "origin", "targets": [], "tags": false })
    ));
    let with = |change: fn(&mut serde_json::Value)| {
        let mut changed = request.clone();
        change(&mut changed);
        changed
    };
    assert!(!accepted(with(|request| request["remote"] = json!("--upload-pack=sh"))));
    assert!(!accepted(with(|request| request["targets"] = json!([]))));
    assert!(!accepted(with(|request| request["id"] = json!("repo"))));
    assert!(!accepted(with(|request| request["tags"] = json!("yes"))));
    assert!(!accepted(with(|request| request["force"] = json!(true))));
    assert!(!accepted(with(
        |request| request["targets"][0]["remoteBranch"] = json!("a\u{1}b")
    )));
    assert!(!accepted(with(|request| {
        let target = request["targets"][0].clone();
        request["targets"] = json!(vec![target; 51]);
    })));
    assert!(accepted(with(|request| request["tags"] = json!(true))));
}

#[test]
fn a_preview_serializes_as_the_contract_spells_it() {
    let preview = RepositoryPushPreview {
        token: "12345678-1234-4234-8234-123456789abc".to_owned(),
        remote: "origin".to_owned(),
        targets: vec![RepositoryPushPreviewTarget {
            full_name: "refs/heads/main".to_owned(),
            remote_branch: "main".to_owned(),
            local_id: "a".repeat(40),
            remote_id: None,
            replaced_commits: 0,
        }],
        tag_count: 0,
    };
    assert_eq!(
        sample("repositoryPushPreviewSchema", &preview),
        json!({
            "token": "12345678-1234-4234-8234-123456789abc",
            "remote": "origin",
            "tagCount": 0,
            "targets": [{
                "fullName": "refs/heads/main",
                "remoteBranch": "main",
                "localId": "a".repeat(40),
                "remoteId": null,
                "replacedCommits": 0,
            }],
        })
    );
    assert!(serde_json::from_value::<RepositoryPushPreview>(json!({ "token": "fake" })).is_err());
    assert!(conforming(preview.clone()).is_ok());
    let mut symbolic = preview.clone();
    symbolic.targets[0].local_id = "HEAD".to_owned();
    assert!(!conforming(symbolic).unwrap_err().is_expected());
    let mut empty = preview;
    empty.targets.clear();
    assert!(conforming(empty).is_err());
    assert_eq!(parse_count("0").unwrap(), 0);
    assert_eq!(parse_count("12").unwrap(), 12);
    for answer in ["", "many"] {
        assert_eq!(
            parse_count(answer).unwrap_err().to_string(),
            "Git did not say how many commits the push would replace. Review the push again."
        );
    }
}
