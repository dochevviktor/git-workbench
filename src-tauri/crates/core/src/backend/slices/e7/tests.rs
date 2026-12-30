//! The channels of this slice, called through the router as a window calls them. Every provider
//! is the harness's scripted transport, the keyring is in memory and the browser only records.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::backend::testing::TestBackend;
use crate::error::{Error, ErrorCode, Result};
use crate::http::{HttpRequest, HttpResponse};
use crate::ipc::{channels, Caller, Envelope, InspectorKind, OwnerId, WindowKind};
use crate::shell::{OpenDialog, SaveDialog, Shell};
use crate::testing::{FakeShell, TempRepo};

const TOKEN: &str = "synthetic_token_for_unit_tests";
const BROWSER_FAILURE: &str = "The system browser could not be opened.";

/// github.com with one user, one repository, one issue and one notification.
fn github(request: &HttpRequest) -> Option<Value> {
    let path = request.url.strip_prefix("https://api.github.com")?;
    let route = path.split('?').next().unwrap_or(path);
    Some(match route {
        "/user" => json!({ "id": 42, "login": "example" }),
        "/user/repos" => json!([
            { "id": 12, "full_name": "example/project", "private": true, "archived": false }
        ]),
        "/search/issues" => json!({
            "total_count": 1,
            "incomplete_results": false,
            "items": [{
                "id": 7,
                "number": 8,
                "title": "An issue",
                "state": "open",
                "updated_at": "2026-09-22T10:00:00Z",
                "repository_url": "https://api.github.com/repos/example/project",
            }],
        }),
        "/notifications" => json!([{
            "id": "9",
            "unread": true,
            "reason": "mention",
            "updated_at": "2026-09-22T10:00:00Z",
            "repository": { "full_name": "example/project" },
            "subject": {
                "type": "Issue",
                "title": "An issue",
                "url": "https://api.github.com/repos/example/project/issues/8",
            },
        }]),
        _ => return None,
    })
}

fn serve_github(app: &TestBackend) {
    app.http
        .respond_with(|request| github(request).map(|body| Ok(HttpResponse::new(200).with_json(&body))));
}

/// A desktop whose browser does not start.
struct NoBrowser(Arc<FakeShell>);

#[async_trait]
impl Shell for NoBrowser {
    fn emit(&self, owner_id: OwnerId, channel: &'static str, payload: Value) {
        self.0.emit(owner_id, channel, payload);
    }

    fn main_windows(&self) -> Vec<OwnerId> {
        self.0.main_windows()
    }

    async fn pick_paths(&self, owner_id: OwnerId, dialog: OpenDialog) -> Result<Vec<PathBuf>> {
        self.0.pick_paths(owner_id, dialog).await
    }

    async fn pick_save_path(&self, owner_id: OwnerId, dialog: SaveDialog) -> Result<Option<PathBuf>> {
        self.0.pick_save_path(owner_id, dialog).await
    }

    async fn open_external(&self, _url: &str) -> Result<()> {
        Err(Error::internal("This desktop has no browser."))
    }

    async fn open_path(&self, path: &Path) -> Result<()> {
        self.0.open_path(path).await
    }

    async fn read_clipboard_text(&self) -> Result<String> {
        self.0.read_clipboard_text().await
    }

    async fn write_clipboard_text(&self, text: &str) -> Result<()> {
        self.0.write_clipboard_text(text).await
    }
}

fn without_browser() -> TestBackend {
    TestBackend::builder()
        .shell_with(|shell| Arc::new(NoBrowser(shell)))
        .build()
}

/// A backend with a clock that stands until the test moves it.
fn with_clock() -> (TestBackend, Arc<AtomicI64>) {
    let now = Arc::new(AtomicI64::new(1_790_000_000_000));
    let reading = Arc::clone(&now);
    let clock = move || {
        let milliseconds = i128::from(reading.load(Ordering::SeqCst));
        OffsetDateTime::from_unix_timestamp_nanos(milliseconds * 1_000_000).unwrap()
    };
    (TestBackend::builder().clock(Arc::new(clock)).build(), now)
}

async fn ok(app: &TestBackend, channel: &str, payload: Value) -> Value {
    app.call(1, channel, payload)
        .await
        .unwrap_or_else(|error| panic!("{channel} was refused: {error:?}"))
}

#[track_caller]
fn assert_refused(channel: &str, answer: Envelope, code: ErrorCode, message: &str) {
    match answer {
        Envelope::Failure { error, .. } => {
            assert_eq!(error.code, code, "{channel}: {}", error.message);
            assert!(error.message.contains(message), "{channel}: {}", error.message);
        }
        Envelope::Success { value, .. } => panic!("{channel} answered {value}"),
    }
}

async fn refused(app: &TestBackend, channel: &str, payload: Value, code: ErrorCode, message: &str) {
    assert_refused(channel, app.dispatch(1, channel, payload).await, code, message);
}

fn connect(remember: bool) -> Value {
    json!({ "remember": remember, "provider": "github", "token": TOKEN })
}

fn issues() -> Value {
    json!({
        "kind": "issues", "accountId": "github-42", "repositoryId": "12", "page": 1,
        "state": "open", "author": "", "assignee": "", "text": "",
    })
}

// ----- tests/unit/ipc-routing.test.ts -----

/// The half of the case about a frame inside the window's document belongs to the shell, which
/// authenticates the sender before the router is asked.
#[tokio::test]
async fn authorizes_hosting_only_for_the_owner_main_frame_and_cancels_on_close() {
    let app = TestBackend::new();
    serve_github(&app);
    let listed = ok(&app, channels::HOSTING_LIST_ACCOUNTS, Value::Null).await;
    assert_eq!(listed["accounts"], json!([]));
    refused(
        &app,
        channels::HOSTING_CONNECT_ACCOUNT,
        json!({ "remember": false, "token": "forbidden" }),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;

    let hosting = channels::REQUESTS
        .iter()
        .filter(|channel| channel.starts_with("hosting:"))
        .chain([&channels::REPOSITORY_OPEN_PULL_REQUEST]);
    let mut checked = 0;
    for channel in hosting {
        checked += 1;
        for kind in [
            InspectorKind::CommitDetails,
            InspectorKind::FileHistory,
            InspectorKind::Blame,
        ] {
            let inspector = Caller {
                owner_id: 21,
                kind: WindowKind::Inspector(kind),
            };
            let answer = app.call_as(inspector, channel, json!({})).await;
            assert_refused(channel, answer, ErrorCode::Forbidden, "");
        }
    }
    assert_eq!(checked, 19);
    assert_eq!(app.http.request_count(), 0);

    // What the window was shown is forgotten when it closes.
    let selection = json!({ "accountId": "github-42", "repositoryId": "12", "protocol": "https" });
    ok(&app, channels::HOSTING_CONNECT_ACCOUNT, connect(false)).await;
    ok(
        &app,
        channels::HOSTING_LIST_REPOSITORIES,
        json!({ "accountId": "github-42", "page": 1 }),
    )
    .await;
    ok(&app, channels::HOSTING_GET_CLONE_TARGET, selection.clone()).await;
    app.backend.dispose_window(1);
    refused(
        &app,
        channels::HOSTING_GET_CLONE_TARGET,
        selection,
        ErrorCode::StaleSnapshot,
        "",
    )
    .await;
}

// ----- One accepted and one refused request per channel -----

#[tokio::test]
async fn answers_the_account_repository_and_activity_channels() {
    let app = TestBackend::new();
    serve_github(&app);
    let account = json!({ "accountId": "github-42" });

    let connected = ok(&app, channels::HOSTING_CONNECT_ACCOUNT, connect(true)).await;
    assert_eq!(connected["id"], "github-42");
    assert_eq!(connected["login"], "example");
    let listed = ok(&app, channels::HOSTING_LIST_ACCOUNTS, Value::Null).await;
    assert_eq!(listed["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(listed["secureStorageAvailable"], true);
    assert!(!listed.to_string().contains(TOKEN) && !connected.to_string().contains(TOKEN));
    refused(
        &app,
        channels::HOSTING_LIST_ACCOUNTS,
        json!({}),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
    ok(&app, channels::HOSTING_USE_FOR_GIT, account.clone()).await;

    let page = json!({ "accountId": "github-42", "page": 1 });
    let repositories = ok(&app, channels::HOSTING_LIST_REPOSITORIES, page).await;
    assert_eq!(repositories["repositories"][0]["fullName"], "example/project");
    let page = json!({ "accountId": "github-42", "page": 0 });
    refused(
        &app,
        channels::HOSTING_LIST_REPOSITORIES,
        page,
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
    let mut selection = json!({ "accountId": "github-42", "repositoryId": "12", "protocol": "ssh" });
    let target = ok(&app, channels::HOSTING_GET_CLONE_TARGET, selection.clone()).await;
    assert_eq!(
        target,
        json!({ "url": "git@github.com:example/project.git", "name": "project" })
    );
    selection["repositoryId"] = json!("13");
    refused(
        &app,
        channels::HOSTING_GET_CLONE_TARGET,
        selection,
        ErrorCode::StaleSnapshot,
        "",
    )
    .await;
    let activity = ok(&app, channels::HOSTING_LIST_ACTIVITY, issues()).await;
    assert_eq!(activity["items"][0]["id"], "item-7");
    let mut unbounded = issues();
    unbounded["page"] = json!(11);
    refused(
        &app,
        channels::HOSTING_LIST_ACTIVITY,
        unbounded,
        ErrorCode::InvalidRequest,
        "",
    )
    .await;

    let website = json!({ "accountId": "github-42", "repositoryId": "12", "destination": "website" });
    ok(&app, channels::HOSTING_OPEN_REPOSITORY, website).await;
    let item = json!({ "accountId": "github-42", "itemId": "item-7" });
    ok(&app, channels::HOSTING_OPEN_ACTIVITY, item).await;
    ok(&app, channels::HOSTING_MANAGE_CREDENTIAL, account.clone()).await;
    ok(&app, channels::HOSTING_OPEN_TOKEN_SETTINGS, Value::Null).await;
    let opened = app.shell.opened_urls();
    assert_eq!(opened.len(), 4, "{opened:?}");
    assert_eq!(
        opened[..2],
        [
            "https://github.com/example/project",
            "https://github.com/example/project/issues/8"
        ]
    );
    assert!(opened[2].starts_with("https://github.com/settings/"), "{opened:?}");
    assert_eq!(opened[3], "https://github.com/settings/tokens");

    // Cancelling a window's requests also forgets what it was shown.
    ok(&app, channels::HOSTING_CANCEL_REQUESTS, Value::Null).await;
    refused(
        &app,
        channels::HOSTING_CANCEL_REQUESTS,
        json!({}),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
    let item = json!({ "accountId": "github-42", "itemId": "item-7" });
    refused(
        &app,
        channels::HOSTING_OPEN_ACTIVITY,
        item,
        ErrorCode::StaleSnapshot,
        "",
    )
    .await;

    refused(
        &app,
        channels::HOSTING_USE_FOR_GIT,
        json!({ "accountId": "github-7" }),
        ErrorCode::HostingAuth,
        "",
    )
    .await;
    ok(&app, channels::HOSTING_DISCONNECT_ACCOUNT, account.clone()).await;
    refused(
        &app,
        channels::HOSTING_DISCONNECT_ACCOUNT,
        json!({ "accountId": "" }),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
}

#[tokio::test]
async fn answers_the_notification_channels() {
    let (app, now) = with_clock();
    serve_github(&app);
    let account = json!({ "accountId": "github-42" });
    app.backend.main_window_opened(1, "default").unwrap();
    ok(&app, channels::HOSTING_CONNECT_ACCOUNT, connect(true)).await;
    refused(
        &app,
        channels::HOSTING_REFRESH_NOTIFICATIONS,
        account.clone(),
        ErrorCode::Unavailable,
        "",
    )
    .await;
    let enabled = json!({ "accountId": "github-42", "enabled": true });
    ok(&app, channels::HOSTING_SET_NOTIFICATIONS, enabled).await;
    refused(
        &app,
        channels::HOSTING_SET_NOTIFICATIONS,
        account.clone(),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
    // The first check begins by itself, and the server wants a pause after each.
    let checked = async {
        loop {
            let snapshot = ok(&app, channels::HOSTING_GET_NOTIFICATIONS, Value::Null).await;
            if !snapshot["accounts"][0]["checkedAt"].is_null() {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let snapshot = tokio::time::timeout(Duration::from_secs(20), checked).await.unwrap();
    assert_eq!(snapshot["accounts"][0]["items"][0]["id"], "notification-9");
    let refresh = channels::HOSTING_REFRESH_NOTIFICATIONS;
    refused(&app, refresh, account.clone(), ErrorCode::Unavailable, "a pause").await;
    now.fetch_add(3_600_000, Ordering::SeqCst);
    ok(&app, refresh, account).await;
    let later = ok(&app, channels::HOSTING_GET_NOTIFICATIONS, Value::Null).await;
    assert_ne!(later["accounts"][0]["checkedAt"], snapshot["accounts"][0]["checkedAt"]);
    refused(
        &app,
        channels::HOSTING_GET_NOTIFICATIONS,
        json!({}),
        ErrorCode::InvalidRequest,
        "",
    )
    .await;
    assert!(!app.events(1, channels::EVENT_HOSTING_NOTIFICATIONS_CHANGED).is_empty());

    let item = json!({ "accountId": "github-42", "itemId": "notification-9" });
    ok(&app, channels::HOSTING_OPEN_NOTIFICATION, item).await;
    assert_eq!(app.shell.opened_urls(), ["https://github.com/example/project/issues/8"]);
    let item = json!({ "accountId": "github-42", "itemId": "notification-10" });
    refused(
        &app,
        channels::HOSTING_OPEN_NOTIFICATION,
        item,
        ErrorCode::StaleSnapshot,
        "Refresh notifications",
    )
    .await;
    app.shutdown().await;
}

fn device_code() -> Value {
    json!({
        "device_code": "private-device-code",
        "user_code": "TEST-CODE",
        "verification_uri": "https://github.com/login/device",
        "expires_in": 900,
        "interval": 5,
    })
}

const OAUTH_REQUEST: fn() -> Value = || json!({ "remember": false, "username": "example" });

#[tokio::test]
async fn authorizes_a_device_without_showing_its_code_or_the_token() {
    let (app, now) = with_clock();
    serve_github(&app);
    app.http.reply_json(200, device_code());
    let state = ok(&app, channels::HOSTING_BEGIN_OAUTH, OAUTH_REQUEST()).await;
    assert_eq!(
        state,
        json!({ "userCode": "TEST-CODE", "expiresAt": 1_790_000_900_000_i64, "interval": 5 })
    );
    assert_eq!(app.shell.opened_urls(), ["https://github.com/login/device"]);
    let pending = ok(&app, channels::HOSTING_POLL_OAUTH, Value::Null).await;
    assert_eq!(pending, json!({ "account": null, "interval": 5 }));

    now.fetch_add(5_000, Ordering::SeqCst);
    app.http.reply_json(
        200,
        json!({ "access_token": "gho_synthetic_token", "token_type": "bearer" }),
    );
    let authorized = ok(&app, channels::HOSTING_POLL_OAUTH, Value::Null).await;
    assert_eq!(authorized["account"]["id"], "github-42");
    assert!(!authorized.to_string().contains("gho_"));
    // The authorization is spent.
    let again = app.dispatch(1, channels::HOSTING_POLL_OAUTH, Value::Null).await;
    assert!(matches!(again, Envelope::Failure { .. }), "{again:?}");
}

#[tokio::test]
async fn says_so_when_the_browser_does_not_open() {
    let app = without_browser();
    serve_github(&app);
    app.http.reply_json(200, device_code());
    refused(
        &app,
        channels::HOSTING_BEGIN_OAUTH,
        OAUTH_REQUEST(),
        ErrorCode::Unavailable,
        "The system browser could not be opened. Start OAuth again.",
    )
    .await;
    // The authorization was given up with it.
    let poll = app.dispatch(1, channels::HOSTING_POLL_OAUTH, Value::Null).await;
    assert!(matches!(poll, Envelope::Failure { .. }), "{poll:?}");

    ok(&app, channels::HOSTING_CONNECT_ACCOUNT, connect(false)).await;
    let page = json!({ "accountId": "github-42", "page": 1 });
    ok(&app, channels::HOSTING_LIST_REPOSITORIES, page).await;
    for (channel, payload) in [
        (channels::HOSTING_OPEN_TOKEN_SETTINGS, Value::Null),
        (channels::HOSTING_MANAGE_CREDENTIAL, json!({ "accountId": "github-42" })),
        (
            channels::HOSTING_OPEN_REPOSITORY,
            json!({ "accountId": "github-42", "repositoryId": "12", "destination": "issues" }),
        ),
    ] {
        match app.dispatch(1, channel, payload).await {
            Envelope::Failure { error, .. } => {
                assert_eq!(
                    (error.code, error.message.as_str()),
                    (ErrorCode::Unavailable, BROWSER_FAILURE)
                );
            }
            Envelope::Success { .. } => panic!("{channel} was answered"),
        }
    }
}

#[tokio::test]
async fn opens_the_pull_request_page_of_a_configured_hosting_remote() {
    let repository = TempRepo::with_commit().await;
    repository
        .git(&["remote", "add", "origin", "git@github.com:example/project.git"])
        .await;
    repository
        .git(&[
            "remote",
            "add",
            "private",
            "https://git.example.test/example/project.git",
        ])
        .await;
    let app = TestBackend::new();
    let summary = app.open_trusted(1, &repository).await;
    let request = |branch: &str, remote: &str| json!({ "id": summary.id, "fullName": format!("refs/heads/{branch}"), "remote": remote });
    let channel = channels::REPOSITORY_OPEN_PULL_REQUEST;
    ok(&app, channel, request("main", "origin")).await;
    // A branch that tracks another name on the remote is offered under that name.
    repository.git(&["config", "branch.main.remote", "origin"]).await;
    repository
        .git(&["config", "branch.main.merge", "refs/heads/topic/one"])
        .await;
    ok(&app, channel, request("main", "origin")).await;
    let opened = app.shell.opened_urls();
    assert_eq!(opened.len(), 2);
    assert!(
        opened[0].starts_with("https://github.com/example/project/") && opened[0].contains("main"),
        "{opened:?}"
    );
    assert!(opened[1].contains("topic%2Fone"), "{opened:?}");

    let choose = "Choose a local branch and a configured hosting remote.";
    for (branch, remote) in [("missing", "origin"), ("main", "missing")] {
        let payload = request(branch, remote);
        refused(&app, channel, payload, ErrorCode::InvalidRequest, choose).await;
    }
    // The names of more branches than a listing holds, all before this one.
    let head = repository.head().await;
    let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
    for index in 0..=10_000 {
        packed.push_str(&format!("{head} refs/heads/many/{index:05}\n"));
    }
    packed.push_str(&format!("{head} refs/heads/zz-last\n"));
    std::fs::write(repository.path.join(".git/packed-refs"), packed).unwrap();
    ok(&app, channel, request("zz-last", "origin")).await;
    assert!(app.shell.opened_urls()[2].contains("zz-last"));
    // A name is no pattern.
    refused(
        &app,
        channel,
        request("zz-*", "origin"),
        ErrorCode::InvalidRequest,
        choose,
    )
    .await;
    let unsupported =
        "Choose a supported public hosting remote, or connect an account for this server in Preferences → Accounts.";
    let payload = request("main", "private");
    refused(&app, channel, payload, ErrorCode::Unavailable, unsupported).await;
    assert_eq!(app.shell.opened_urls().len(), 3);
    assert_eq!(app.http.request_count(), 0);
}

#[tokio::test]
async fn says_so_when_the_browser_does_not_open_for_a_pull_request() {
    let repository = TempRepo::with_commit().await;
    repository
        .git(&["remote", "add", "origin", "git@github.com:example/project.git"])
        .await;
    let app = without_browser();
    let summary = app.open_trusted(1, &repository).await;
    let payload = json!({ "id": summary.id, "fullName": "refs/heads/main", "remote": "origin" });
    let channel = channels::REPOSITORY_OPEN_PULL_REQUEST;
    refused(&app, channel, payload, ErrorCode::Unavailable, BROWSER_FAILURE).await;
}
