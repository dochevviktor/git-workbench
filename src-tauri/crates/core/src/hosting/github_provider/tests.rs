use std::sync::Arc;

use serde_json::json;
use time::OffsetDateTime;

use super::*;
use crate::http::HttpMethod;
use crate::testing::contract::sample;
use crate::testing::FakeHttp;

const TOKEN: &str = "synthetic_token_for_unit_tests";
const REPOSITORY: &str = "example/project";

fn provider(http: &Arc<FakeHttp>) -> GitHubProvider {
    GitHubProvider::new(http.clone())
}

/// Prepares the answer a test case is about.
type Script = Box<dyn Fn(&FakeHttp)>;

fn cancel() -> CancellationToken {
    CancellationToken::new()
}

fn notifications(page: u32, all: bool, participating: bool) -> HostingActivityRequest {
    HostingActivityRequest::Notifications(HostingNotificationsRequest {
        account_id: "github-42".to_owned(),
        page,
        all,
        participating,
    })
}

fn search(page: u32, state: HostingActivityStateFilter) -> HostingActivitySearch {
    HostingActivitySearch {
        account_id: "github-42".to_owned(),
        repository_id: "12".to_owned(),
        page,
        state,
        author: String::new(),
        assignee: String::new(),
        text: String::new(),
    }
}

fn failure(error: &Error) -> (ErrorCode, String) {
    let expected = error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected error, not {error:?}"));
    (expected.code, expected.message.clone())
}

fn printed(error: &Error) -> String {
    format!("{error} {error:?}")
}

fn notification(id: &str, subject_type: &str, url: serde_json::Value) -> serde_json::Value {
    json!({
        "id": id,
        "unread": true,
        "reason": "mention",
        "updated_at": "2026-09-22T10:00:00Z",
        "repository": { "full_name": REPOSITORY },
        "subject": { "type": subject_type, "title": "Title", "url": url },
    })
}

fn issue(id: u64, number: u64, state: &str) -> serde_json::Value {
    json!({
        "id": id,
        "number": number,
        "title": "An issue",
        "state": state,
        "updated_at": "2026-09-22T10:00:00Z",
        "repository_url": "https://api.github.com/repos/example/project",
    })
}

/// A clock that always reads `now`, in milliseconds since the Unix epoch.
fn fixed_clock(now: i64) -> Clock {
    Arc::new(move || {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(now) * 1_000_000).expect("a representable time")
    })
}

/// Answers the next notification poll with `response`.
async fn poll(http: &FakeHttp, provider: &GitHubProvider, response: HttpResponse) -> Result<HostingActivityPage> {
    http.reply(response);
    provider
        .activity(TOKEN, &notifications(1, false, false), None, &cancel())
        .await
}

#[tokio::test]
async fn rejects_foreign_repository_search_results_and_malformed_notification_payloads() {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|_| {
        Some(Ok(HttpResponse::new(200).with_json(&json!({
            "total_count": 1,
            "incomplete_results": false,
            "items": [{
                "id": 1,
                "number": 1,
                "title": "wrong repository",
                "state": "open",
                "updated_at": "2026-09-22T10:00:00Z",
                "repository_url": "https://api.github.com/repos/other/project",
            }],
        }))))
    });
    let provider = provider(&http);
    let issues = HostingActivityRequest::Issues(search(1, HostingActivityStateFilter::Open));
    let error = provider
        .activity(TOKEN, &issues, Some(REPOSITORY), &cancel())
        .await
        .unwrap_err();
    assert!(failure(&error).1.contains("unsupported"));
    // The same search payload is not a list of notifications.
    let error = provider
        .activity(TOKEN, &notifications(1, false, false), None, &cancel())
        .await
        .unwrap_err();
    assert!(failure(&error).1.contains("unsupported"));
}

#[tokio::test]
async fn builds_scoped_searches_with_author_assignee_and_phrase_filters_and_reports_the_search_cap() {
    let http = Arc::new(FakeHttp::new());
    http.reply_json(
        200,
        json!({
            "total_count": 1200,
            "incomplete_results": false,
            "items": [{
                "id": 7,
                "number": 8,
                "title": "<script>inert</script>",
                "state": "closed",
                "updated_at": "2026-09-22T10:00:00Z",
                "repository_url": "https://api.github.com/repos/example/project",
                "pull_request": { "merged_at": "2026-09-22T10:00:00Z" },
            }],
        }),
    );
    let request = HostingActivityRequest::PullRequests(HostingActivitySearch {
        author: "alice".to_owned(),
        assignee: "bob".to_owned(),
        text: "repo:other/project".to_owned(),
        ..search(1, HostingActivityStateFilter::Closed)
    });
    let result = provider(&http)
        .activity(TOKEN, &request, Some(REPOSITORY), &cancel())
        .await
        .unwrap();
    let sent = http.requests();
    let url = url::Url::parse(&sent[0].url).unwrap();
    assert_eq!(url.origin().ascii_serialization(), "https://api.github.com");
    assert_eq!(url.path(), "/search/issues");
    let query = url
        .query_pairs()
        .find(|(key, _)| key == "q")
        .map(|(_, value)| value.into_owned());
    assert_eq!(
        query.as_deref(),
        Some("repo:example/project is:pr is:closed author:alice assignee:bob \"repo:other/project\" in:title")
    );
    assert!(sent[0]
        .url
        .starts_with("https://api.github.com/search/issues?per_page=100&page=1&sort=updated&order=desc&q=repo%3Aexample%2Fproject%20is%3Apr"));
    assert_eq!(result.next_page, Some(2));
    assert!(result.limited);
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].state, Some(HostingActivityState::Merged));
    assert_eq!(result.items[0].kind, HostingActivityKind::PullRequest);
    assert_eq!(result.items[0].title, "<script>inert</script>");
    sample("hostingActivityPageSchema", &result);

    // The search API serves ten pages at most, so the contract refuses an eleventh.
    let eleventh = HostingActivityRequest::Issues(HostingActivitySearch {
        account_id: "x".to_owned(),
        ..search(11, HostingActivityStateFilter::All)
    });
    assert!(eleventh.validate().is_err());
    let error = provider(&http)
        .activity(TOKEN, &eleventh, Some(REPOSITORY), &cancel())
        .await
        .unwrap_err();
    assert!(!error.is_expected());
    assert_eq!(http.request_count(), 1);
}

#[tokio::test]
async fn validates_notification_subject_paths_and_ignores_hostile_next_links() {
    let http = Arc::new(FakeHttp::new());
    http.reply(
        HttpResponse::new(200)
            .with_header("link", "<https://evil.example/>; rel=\"next\"")
            .with_json(&json!([
                notification(
                    "9",
                    "Issue",
                    json!("https://api.github.com/repos/example/project/issues/8")
                ),
                notification("10", "Issue", json!("https://evil.example/secret")),
            ])),
    );
    let result = provider(&http)
        .activity(TOKEN, &notifications(1, false, true), None, &cancel())
        .await
        .unwrap();
    let kinds: Vec<_> = result.items.iter().map(|item| (item.kind, item.number)).collect();
    assert_eq!(
        kinds,
        [
            (HostingActivityKind::Issue, Some(8)),
            (HostingActivityKind::Notification, None)
        ]
    );
    assert_eq!(result.next_page, Some(2));
    let sent = http.requests();
    assert_eq!(sent.len(), 1, "the next link is never requested");
    assert_eq!(
        sent[0].url,
        "https://api.github.com/notifications?per_page=100&page=1&all=false&participating=true"
    );
    assert_eq!(result.items[0].id, "notification-9");
    assert_eq!(result.items[0].state, None);
    assert!(result.items[0].unread);
    assert_eq!(result.items[0].reason, "mention");
    assert_eq!(result.items[0].updated_at, "2026-09-22T10:00:00Z");
    sample("hostingActivityPageSchema", &result);
    sample("hostingActivityItemSchema", &result.items[0]);
    sample("hostingActivityItemSchema", &result.items[1]);
}

#[tokio::test]
async fn recognises_only_exact_subjects_of_the_named_repository() {
    let http = Arc::new(FakeHttp::new());
    let api = "https://api.github.com/repos";
    http.reply_json(
        200,
        json!([
            notification("1", "PullRequest", json!(format!("{api}/example/project/pulls/3"))),
            // The path and the declared type disagree.
            notification("2", "Issue", json!(format!("{api}/example/project/pulls/3"))),
            notification("3", "PullRequest", json!(format!("{api}/example/project/issues/3"))),
            // Another repository than the one the notification names.
            notification("4", "Issue", json!(format!("{api}/other/project/issues/3"))),
            // Not exactly an issue or pull-request path.
            notification("5", "Issue", json!(format!("{api}/example/project/issues/3/comments"))),
            notification("6", "Issue", json!(format!("{api}/example/project/issues/03"))),
            notification("7", "Issue", json!(format!("{api}/example/project/issues/0"))),
            notification("8", "Commit", json!(format!("{api}/example/project/commits/abc"))),
            notification("9", "Discussion", json!(null)),
            // A number past the safe-integer range is not a number the renderer can show.
            notification(
                "10",
                "Issue",
                json!(format!("{api}/example/project/issues/9007199254740992"))
            ),
            notification(
                "11",
                "Issue",
                json!(format!("{api}/example/project/issues/9007199254740991"))
            ),
            notification(
                "12",
                "Issue",
                json!("https://api.github.com.evil.test/repos/example/project/issues/3")
            ),
        ]),
    );
    let result = provider(&http)
        .activity(TOKEN, &notifications(10_000, true, false), None, &cancel())
        .await
        .unwrap();
    let kinds: Vec<_> = result
        .items
        .iter()
        .map(|item| (item.id.as_str(), item.kind, item.number))
        .collect();
    use HostingActivityKind::{Issue, Notification, PullRequest};
    assert_eq!(
        kinds,
        [
            ("notification-1", PullRequest, Some(3)),
            ("notification-2", Notification, None),
            ("notification-3", Notification, None),
            ("notification-4", Notification, None),
            ("notification-5", Notification, None),
            ("notification-6", Notification, None),
            ("notification-7", Notification, None),
            ("notification-8", Notification, None),
            ("notification-9", Notification, None),
            ("notification-10", Notification, None),
            ("notification-11", Issue, Some(9_007_199_254_740_991)),
            ("notification-12", Notification, None),
        ]
    );
    assert_eq!(result.next_page, None);
    assert!(http.requests()[0]
        .url
        .contains("page=10000&all=true&participating=false"));
    sample("hostingActivityPageSchema", &result);
}

#[tokio::test]
async fn refuses_notification_payloads_that_break_the_documented_shape() {
    let valid = notification(
        "9",
        "Issue",
        json!("https://api.github.com/repos/example/project/issues/8"),
    );
    let change = |pointer: &str, value: serde_json::Value| {
        let mut item = valid.clone();
        *item.pointer_mut(pointer).unwrap() = value;
        json!([item])
    };
    let without = |key: &str| {
        let mut item = valid.clone();
        item["subject"].as_object_mut().unwrap().remove(key);
        json!([item])
    };
    let bodies = [
        json!({ "items": [] }),
        json!(null),
        change("/id", json!(9)),
        change("/id", json!("9a")),
        change("/id", json!("")),
        change("/unread", json!("yes")),
        change("/reason", json!("r".repeat(101))),
        change("/updated_at", json!("yesterday")),
        change("/updated_at", json!("2026-09-22T10:00:00+02:00")),
        change("/repository/full_name", json!("../project")),
        change("/repository", json!(null)),
        change("/subject/title", json!("t".repeat(1025))),
        change("/subject/type", json!(null)),
        change("/subject/url", json!(7)),
        without("url"),
        json!(vec![valid.clone(); 101]),
    ];
    for body in bodies {
        let http = Arc::new(FakeHttp::new());
        http.reply_json(200, body.clone());
        let error = provider(&http)
            .activity(TOKEN, &notifications(1, false, false), None, &cancel())
            .await
            .unwrap_err();
        assert_eq!(
            failure(&error),
            (
                ErrorCode::Unavailable,
                "GitHub returned an unsupported or oversized response.".to_owned()
            ),
            "{body}"
        );
    }
    // The bounds themselves are accepted.
    let http = Arc::new(FakeHttp::new());
    let mut widest = valid.clone();
    widest["reason"] = json!("r".repeat(100));
    widest["subject"]["title"] = json!("t".repeat(1024));
    widest["updated_at"] = json!("2026-09-22T10:00:00.123Z");
    http.reply_json(200, json!(vec![widest; 100]));
    let page = provider(&http)
        .activity(TOKEN, &notifications(1, false, false), None, &cancel())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 100);
    assert!(page.validate().is_ok());
    sample("hostingActivityPageSchema", &page);
}

#[tokio::test]
async fn suppresses_notification_error_bodies() {
    for status in [401, 403, 429, 500] {
        let http = Arc::new(FakeHttp::new());
        http.respond_with(move |_| Some(Ok(HttpResponse::new(status).with_json(&json!({ "message": TOKEN })))));
        let error = provider(&http)
            .activity(TOKEN, &notifications(1, false, false), None, &cancel())
            .await
            .unwrap_err();
        assert!(error.is_expected(), "{status}");
        assert!(!printed(&error).contains(TOKEN), "{status}");
        // The error body is never requested from the transport.
        assert_eq!(http.requests()[0].max_error_body_bytes, 0);
    }
}

#[tokio::test]
async fn uses_fixed_authenticated_endpoints_maps_metadata_and_never_follows_a_pagination_url() {
    let http = Arc::new(FakeHttp::new());
    http.reply_json(200, json!({ "id": 42, "login": "example", "extra": "discarded" }));
    http.reply(
        HttpResponse::new(200)
            .with_header("link", "<https://evil.example/stolen>; rel=\"next\"")
            .with_json(&json!([{
                "id": 12,
                "full_name": REPOSITORY,
                "private": true,
                "archived": false,
                "clone_url": "https://evil.example/secret",
            }])),
    );
    let provider = provider(&http);
    let signal = cancel();
    assert_eq!(
        provider.identity(TOKEN, &signal).await.unwrap(),
        HostingIdentity {
            id: "42".to_owned(),
            login: "example".to_owned()
        }
    );
    let repositories = provider.repositories(TOKEN, 1, &signal).await.unwrap();
    assert_eq!(
        repositories,
        HostedRepositories {
            repositories: vec![HostedRepository {
                id: "12".to_owned(),
                full_name: REPOSITORY.to_owned(),
                private: true,
                archived: false,
            }],
            page: 1,
            next_page: Some(2),
        }
    );
    let sent = http.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].url, "https://api.github.com/user");
    assert_eq!(
        sent[1].url,
        "https://api.github.com/user/repos?per_page=100&sort=full_name&direction=asc&page=1"
    );
    for request in &sent {
        assert_eq!(request.method, HttpMethod::Get);
        assert_eq!(
            request.header_value("Authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert_eq!(request.header_value("Accept"), Some("application/vnd.github+json"));
        assert_eq!(request.header_value("X-GitHub-Api-Version"), Some("2022-11-28"));
        assert_eq!(request.header_value("User-Agent"), Some("Git-Workbench"));
        assert_eq!(request.headers.len(), 4);
        assert!(request.body.is_none());
        // The transport refuses redirects; the provider bounds time and size and passes cancellation on.
        assert_eq!(request.timeout, std::time::Duration::from_secs(10));
        assert_eq!(request.max_body_bytes, 4 * 1024 * 1024);
        assert!(request.cancel.is_some());
    }
    assert_eq!(provider.id(), HostingProviderId::GitHub);
    sample("hostedRepositoriesSchema", &repositories);
    sample("hostedRepositorySchema", &repositories.repositories[0]);
}

#[tokio::test]
async fn sanitizes_status() {
    for (status, header, code) in [
        (401, None, ErrorCode::HostingAuth),
        (403, None, ErrorCode::HostingAuth),
        (403, Some(("x-ratelimit-remaining", "0")), ErrorCode::HostingRateLimit),
        (403, Some(("retry-after", "60")), ErrorCode::HostingRateLimit),
        (403, Some(("x-ratelimit-remaining", "12")), ErrorCode::HostingAuth),
        (429, None, ErrorCode::HostingRateLimit),
        (503, None, ErrorCode::Unavailable),
        (404, None, ErrorCode::Unavailable),
        (
            302,
            Some(("location", "https://other.example/")),
            ErrorCode::Unavailable,
        ),
    ] {
        let http = Arc::new(FakeHttp::new());
        let mut response = HttpResponse::new(status).with_json(&json!({ "message": TOKEN }));
        if let Some((name, value)) = header {
            response = response.with_header(name, value);
        }
        http.reply(response);
        let error = provider(&http).identity(TOKEN, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error).0, code, "{status} {header:?}");
        assert!(!printed(&error).contains(TOKEN));
        assert_eq!(http.request_count(), 1, "a refusal is not retried or followed");
    }
}

#[tokio::test]
async fn failure_messages_are_fixed_text() {
    let cases = [
        (
            HttpResponse::new(401),
            "The GitHub token expired or was revoked. Update the token in Accounts.",
        ),
        (
            HttpResponse::new(429),
            "GitHub rate limit reached. Wait before refreshing.",
        ),
        (
            HttpResponse::new(403),
            "GitHub denied access. Check token permissions and organization SSO authorization.",
        ),
        (
            HttpResponse::new(500),
            "GitHub could not complete the request. Try again later.",
        ),
        (
            HttpResponse::new(204),
            "GitHub returned an unsupported or oversized response.",
        ),
        (
            HttpResponse::new(200).with_body("not json"),
            "GitHub is unavailable, timed out, or returned an invalid response. Check your connection.",
        ),
        (
            HttpResponse::new(200),
            "GitHub is unavailable, timed out, or returned an invalid response. Check your connection.",
        ),
    ];
    for (response, message) in cases {
        let http = Arc::new(FakeHttp::new());
        http.reply(response.clone());
        let error = provider(&http).identity(TOKEN, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error).1, message, "{}", response.status);
    }
}

#[tokio::test]
async fn contains_transport_errors_malformed_responses_and_oversized_bodies() {
    let oversized = "x".repeat(4 * 1024 * 1024 + 1);
    let scripts: Vec<Script> = vec![
        Box::new(|http| {
            http.fail(HttpError::Network(TOKEN.to_owned()));
        }),
        Box::new(|http| {
            http.fail(HttpError::InvalidRequest(TOKEN.to_owned()));
        }),
        Box::new(|http| {
            http.fail(HttpError::Timeout);
        }),
        Box::new(|http| {
            http.fail(HttpError::Redirect);
        }),
        Box::new(|http| {
            http.reply_json(200, json!({ "id": 1, "login": "../bad" }));
        }),
        Box::new(|http| {
            http.reply_json(200, json!({ "id": 1.5, "login": "example" }));
        }),
        Box::new(|http| {
            http.reply_json(200, json!({ "id": 0, "login": "example" }));
        }),
        Box::new(|http| {
            http.reply_json(200, json!({ "id": "1", "login": "example" }));
        }),
        Box::new(|http| {
            http.reply_json(200, json!({ "id": 1, "login": "l".repeat(101) }));
        }),
        Box::new(|http| {
            http.reply_json(200, json!([{ "id": 1, "login": "example" }]));
        }),
        // The transport refuses a body past the limit...
        Box::new({
            let oversized = oversized.clone();
            move |http| {
                http.reply(HttpResponse::new(200).with_body(oversized.clone()));
            }
        }),
        // ...and the provider checks again, whatever the transport did.
        Box::new({
            let oversized = oversized.clone();
            move |http| {
                let oversized = oversized.clone();
                http.respond_with(move |_| Some(Ok(HttpResponse::new(200).with_body(oversized.clone()))));
            }
        }),
    ];
    for (index, script) in scripts.iter().enumerate() {
        let http = Arc::new(FakeHttp::new());
        script(&http);
        let error = provider(&http).identity(TOKEN, &cancel()).await.unwrap_err();
        assert_eq!(failure(&error).0, ErrorCode::Unavailable, "case {index}");
        assert!(!printed(&error).contains(TOKEN), "case {index}");
        if index >= 10 {
            assert_eq!(
                failure(&error).1,
                "GitHub returned an unsupported or oversized response."
            );
        }
    }
}

#[tokio::test]
async fn an_integral_number_is_an_identifier_however_json_spells_it() {
    let http = Arc::new(FakeHttp::new());
    http.reply(HttpResponse::new(200).with_body(r#"{"id":4.2e1,"login":"example"}"#));
    let identity = provider(&http).identity(TOKEN, &cancel()).await.unwrap();
    assert_eq!(identity.id, "42");
}

#[tokio::test]
async fn a_cancelled_request_reports_cancellation_and_nothing_else() {
    let http = Arc::new(FakeHttp::new());
    let signal = cancel();
    signal.cancel();
    let provider = provider(&http);
    let error = provider.identity(TOKEN, &signal).await.unwrap_err();
    assert_eq!(
        failure(&error),
        (ErrorCode::Unavailable, "The hosting request was cancelled.".to_owned())
    );
    assert_eq!(http.request_count(), 0);

    // Cancellation that arrives while the response is being read is reported the same way.
    let late = cancel();
    let trigger = late.clone();
    http.respond_with(move |_| {
        trigger.cancel();
        Some(Err(HttpError::Cancelled))
    });
    let error = provider.repositories(TOKEN, 1, &late).await.unwrap_err();
    assert_eq!(failure(&error).1, "The hosting request was cancelled.");
}

#[tokio::test]
async fn repository_pages_are_bounded_and_strictly_shaped() {
    let http = Arc::new(FakeHttp::new());
    let provider = provider(&http);
    for page in [0, 10_001, u32::MAX] {
        let error = provider.repositories(TOKEN, page, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "GitHub returned an unsupported or oversized response."
        );
    }
    assert_eq!(http.request_count(), 0);

    // The last page never claims a successor, whatever the server says.
    http.reply(
        HttpResponse::new(200)
            .with_header("link", "<x>; rel=\"next\"")
            .with_json(&json!([])),
    );
    let last = provider.repositories(TOKEN, 10_000, &cancel()).await.unwrap();
    assert_eq!((last.repositories.len(), last.page, last.next_page), (0, 10_000, None));
    sample("hostedRepositoriesSchema", &last);

    let repository = json!({ "id": 12, "full_name": REPOSITORY, "private": false, "archived": true });
    let change = |key: &str, value: serde_json::Value| {
        let mut changed = repository.clone();
        changed[key] = value;
        json!([changed])
    };
    for body in [
        change("id", json!(-1)),
        change("id", json!("12")),
        change("full_name", json!("project")),
        change("full_name", json!("example/../project")),
        change("full_name", json!("example/pro ject")),
        change("private", json!(null)),
        change("archived", json!(1)),
        json!(vec![repository.clone(); 101]),
        json!({ "repositories": [] }),
    ] {
        http.reply_json(200, body.clone());
        let error = provider.repositories(TOKEN, 1, &cancel()).await.unwrap_err();
        assert_eq!(
            failure(&error).1,
            "GitHub returned an unsupported or oversized response.",
            "{body}"
        );
    }
    http.reply_json(200, json!(vec![repository; 100]));
    let full = provider.repositories(TOKEN, 3, &cancel()).await.unwrap();
    assert_eq!((full.repositories.len(), full.next_page), (100, None));
    assert!(full.repositories[0].archived && !full.repositories[0].private);
    assert!(full.validate().is_ok());
    sample("hostedRepositoriesSchema", &full);
}

#[tokio::test]
async fn search_results_report_open_closed_and_merged_states_and_paging() {
    let http = Arc::new(FakeHttp::new());
    let provider = provider(&http);
    let mut merged = issue(3, 30, "closed");
    merged["pull_request"] = json!({ "merged_at": "2026-09-21T08:00:00Z" });
    let mut unmerged = issue(4, 40, "closed");
    unmerged["pull_request"] = json!({ "merged_at": null });
    let mut open = issue(5, 50, "open");
    open["pull_request"] = json!({});
    http.reply_json(
        200,
        json!({ "total_count": 3, "incomplete_results": false, "items": [merged, unmerged, open] }),
    );
    let pulls = HostingActivityRequest::PullRequests(search(1, HostingActivityStateFilter::All));
    let page = provider
        .activity(TOKEN, &pulls, Some(REPOSITORY), &cancel())
        .await
        .unwrap();
    use HostingActivityState::{Closed, Merged, Open};
    assert_eq!(
        page.items
            .iter()
            .map(|item| (item.id.as_str(), item.number, item.state))
            .collect::<Vec<_>>(),
        [
            ("item-3", Some(30), Some(Merged)),
            ("item-4", Some(40), Some(Closed)),
            ("item-5", Some(50), Some(Open))
        ]
    );
    assert_eq!((page.next_page, page.limited), (None, false));
    assert!(page.items.iter().all(|item| !item.unread && item.reason.is_empty()));
    sample("hostingActivityPageSchema", &page);
    assert!(http.requests()[0]
        .url
        .ends_with("&q=repo%3Aexample%2Fproject%20is%3Apr"));

    // An incomplete search is reported as limited; an empty one has no next page.
    http.reply_json(
        200,
        json!({ "total_count": 0, "incomplete_results": true, "items": [] }),
    );
    let issues = HostingActivityRequest::Issues(HostingActivitySearch {
        text: "  spaced phrase \u{feff}".to_owned(),
        ..search(2, HostingActivityStateFilter::Open)
    });
    let empty = provider
        .activity(TOKEN, &issues, Some(REPOSITORY), &cancel())
        .await
        .unwrap();
    assert_eq!(
        (empty.items.len(), empty.page, empty.next_page, empty.limited),
        (0, 2, None, true)
    );
    sample("hostingActivityPageSchema", &empty);
    assert!(http.requests()[1].url.ends_with(
        "page=2&sort=updated&order=desc&q=repo%3Aexample%2Fproject%20is%3Aissue%20is%3Aopen%20%22spaced%20phrase%22%20in%3Atitle"
    ));

    // The tenth page is the last one the search API serves.
    http.reply_json(
        200,
        json!({ "total_count": 5000, "incomplete_results": false, "items": [issue(6, 60, "open")] }),
    );
    let tenth = HostingActivityRequest::Issues(search(10, HostingActivityStateFilter::All));
    let last = provider
        .activity(TOKEN, &tenth, Some(REPOSITORY), &cancel())
        .await
        .unwrap();
    assert_eq!((last.next_page, last.limited), (None, true));
    assert_eq!(last.items[0].kind, HostingActivityKind::Issue);
    sample("hostingActivityPageSchema", &last);
}

#[tokio::test]
async fn refuses_search_results_of_the_wrong_kind_or_shape() {
    let mut pull = issue(1, 1, "open");
    pull["pull_request"] = json!({});
    let wrap = |item: serde_json::Value| json!({ "total_count": 1, "incomplete_results": false, "items": [item] });
    let change = |key: &str, value: serde_json::Value| {
        let mut item = issue(1, 1, "open");
        item[key] = value;
        wrap(item)
    };
    let bodies = [
        // A pull request in an issue search.
        wrap(pull),
        change("state", json!("merged")),
        change("number", json!(0)),
        change("id", json!(1.5)),
        change("title", json!("t".repeat(1025))),
        change("updated_at", json!("2026-02-30T10:00:00Z")),
        change("pull_request", json!(null)),
        change("repository_url", json!("https://api.github.com/repos/example/project/")),
        json!({ "total_count": -1, "incomplete_results": false, "items": [] }),
        json!({ "total_count": 1, "items": [] }),
        json!({ "total_count": 1, "incomplete_results": false }),
        json!([]),
    ];
    for body in bodies {
        let http = Arc::new(FakeHttp::new());
        http.reply_json(200, body.clone());
        let request = HostingActivityRequest::Issues(search(1, HostingActivityStateFilter::All));
        let error = provider(&http)
            .activity(TOKEN, &request, Some(REPOSITORY), &cancel())
            .await
            .unwrap_err();
        assert_eq!(
            failure(&error).1,
            "GitHub returned an unsupported or oversized response.",
            "{body}"
        );
    }
    // An issue in a pull-request search is as wrong as the reverse.
    let http = Arc::new(FakeHttp::new());
    http.reply_json(200, wrap(issue(1, 1, "open")));
    let request = HostingActivityRequest::PullRequests(search(1, HostingActivityStateFilter::All));
    assert!(provider(&http)
        .activity(TOKEN, &request, Some(REPOSITORY), &cancel())
        .await
        .is_err());
    // A search without a repository, or with a name that is not one, never reaches the network.
    for repository in [None, Some("project"), Some("example/../project")] {
        let error = provider(&http)
            .activity(TOKEN, &request, repository, &cancel())
            .await
            .unwrap_err();
        assert!(!error.is_expected());
    }
    assert_eq!(http.request_count(), 1);
}

#[tokio::test]
async fn supports_enterprise_identity_search_notifications_without_following_returned_urls() {
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        Some(Ok(if request.url.ends_with("/user") {
            HttpResponse::new(200).with_json(&json!({ "id": 42, "login": "example" }))
        } else {
            HttpResponse::new(200).with_json(&json!([{
                "id": "9",
                "unread": true,
                "reason": "mention",
                "updated_at": "2026-09-30T12:00:00Z",
                "repository": { "full_name": "example/project" },
                "subject": {
                    "title": "Enterprise",
                    "type": "Issue",
                    "url": "https://foreign.example/repos/example/project/issues/8",
                },
            }]))
        }))
    });
    let provider = GitHubProvider::with_api(
        http.clone(),
        HostingProviderId::GitHubEnterprise,
        "https://enterprise.example/api/v3",
    );
    provider.identity(TOKEN, &cancel()).await.unwrap();
    let result = provider
        .activity(TOKEN, &notifications(1, false, false), None, &cancel())
        .await
        .unwrap();
    assert_eq!(
        (result.items[0].kind, result.items[0].number),
        (HostingActivityKind::Notification, None)
    );
    let urls: Vec<_> = http.requests().into_iter().map(|request| request.url).collect();
    assert_eq!(
        urls,
        [
            "https://enterprise.example/api/v3/user",
            "https://enterprise.example/api/v3/notifications?per_page=100&page=1&all=false&participating=false",
        ]
    );
    assert_eq!(provider.id(), HostingProviderId::GitHubEnterprise);

    // A subject on the Enterprise server's own API is recognised, and a search is checked against it.
    http.respond_with(|request| {
        Some(Ok(if request.url.contains("/notifications?") {
            HttpResponse::new(200).with_json(&json!([{
                "id": "10",
                "unread": false,
                "reason": "subscribed",
                "updated_at": "2026-09-30T12:00:00Z",
                "repository": { "full_name": "example/project" },
                "subject": {
                    "title": "Own",
                    "type": "PullRequest",
                    "url": "https://enterprise.example/api/v3/repos/example/project/pulls/8",
                },
            }]))
        } else {
            HttpResponse::new(200).with_json(&json!({
                "total_count": 1,
                "incomplete_results": false,
                "items": [{
                    "id": 1,
                    "number": 2,
                    "title": "Enterprise issue",
                    "state": "open",
                    "updated_at": "2026-09-30T12:00:00Z",
                    "repository_url": "https://enterprise.example/api/v3/repos/example/project",
                }],
            }))
        }))
    });
    let own = provider
        .activity(TOKEN, &notifications(1, false, false), None, &cancel())
        .await
        .unwrap();
    assert_eq!(
        (own.items[0].kind, own.items[0].number, own.items[0].unread),
        (HostingActivityKind::PullRequest, Some(8), false)
    );
    sample("hostingActivityPageSchema", &own);
    let issues = HostingActivityRequest::Issues(search(1, HostingActivityStateFilter::All));
    let found = provider
        .activity(TOKEN, &issues, Some(REPOSITORY), &cancel())
        .await
        .unwrap();
    assert_eq!(found.items[0].number, Some(2));
    assert!(http
        .requests()
        .iter()
        .all(|request| request.url.starts_with("https://enterprise.example/api/v3/")));
}

#[tokio::test]
async fn notification_polling_follows_the_interval_and_retry_time_the_server_sets() {
    let start = 1_800_000_000_000_i64;
    let http = Arc::new(FakeHttp::new());
    let provider = GitHubProvider::new(http.clone()).with_clock(fixed_clock(start));
    assert_eq!(provider.notification_poll_interval(), Some(60));
    assert_eq!(provider.notification_retry_at(), Some(0));
    let answer = |interval: &str| {
        HttpResponse::new(200)
            .with_header("x-poll-interval", interval)
            .with_json(&json!([]))
    };

    // The interval is taken from a successful answer and from a refusal alike.
    poll(&http, &provider, answer("120")).await.unwrap();
    assert_eq!(provider.notification_poll_interval(), Some(120));
    assert_eq!(provider.notification_retry_at(), Some(0));
    // Values that are not a whole number of seconds within a day are ignored.
    for ignored in ["0", "-5", "1.5", "86401", "soon", ""] {
        poll(&http, &provider, answer(ignored)).await.unwrap();
        assert_eq!(provider.notification_poll_interval(), Some(120), "{ignored:?}");
    }
    poll(&http, &provider, answer("86400")).await.unwrap();
    assert_eq!(provider.notification_poll_interval(), Some(86_400));

    // A refusal names the time before which the server will not answer.
    let refused = poll(
        &http,
        &provider,
        HttpResponse::new(429)
            .with_header("retry-after", "3600")
            .with_header("x-poll-interval", "90"),
    )
    .await
    .unwrap_err();
    assert_eq!(failure(&refused).0, ErrorCode::HostingRateLimit);
    assert_eq!(provider.notification_poll_interval(), Some(90));
    assert_eq!(provider.notification_retry_at(), Some(start + 3_600_000));

    // The retry time never moves backwards, and a success does not clear it.
    poll(
        &http,
        &provider,
        HttpResponse::new(403).with_header("retry-after", "60"),
    )
    .await
    .unwrap_err();
    poll(&http, &provider, HttpResponse::new(200).with_json(&json!([])))
        .await
        .unwrap();
    assert_eq!(provider.notification_retry_at(), Some(start + 3_600_000));

    // The later of Retry-After and the rate-limit reset wins; the reset is in epoch seconds.
    let reset = (start + 7_200_000) / 1000;
    poll(
        &http,
        &provider,
        HttpResponse::new(403)
            .with_header("retry-after", "30")
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", &reset.to_string()),
    )
    .await
    .unwrap_err();
    assert_eq!(provider.notification_retry_at(), Some(start + 7_200_000));

    // An HTTP date is understood as well.
    let date = 1_792_567_680_000_i64;
    let dated = GitHubProvider::new(http.clone()).with_clock(fixed_clock(date - 10_800_000));
    poll(
        &http,
        &dated,
        HttpResponse::new(429).with_header("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT"),
    )
    .await
    .unwrap_err();
    assert_eq!(dated.notification_retry_at(), Some(date));
}

#[tokio::test]
async fn retry_times_outside_the_next_day_or_from_other_requests_are_ignored() {
    let start = 1_800_000_000_000_i64;
    let http = Arc::new(FakeHttp::new());
    let provider = GitHubProvider::new(http.clone()).with_clock(fixed_clock(start));
    let refusals = [
        // More than a day ahead.
        HttpResponse::new(429).with_header("retry-after", "86401"),
        HttpResponse::new(429).with_header("x-ratelimit-reset", &((start + 86_401_000) / 1000).to_string()),
        // Not in the future.
        HttpResponse::new(429).with_header("retry-after", "0"),
        HttpResponse::new(429).with_header("x-ratelimit-reset", &((start - 1000) / 1000).to_string()),
        HttpResponse::new(429).with_header("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT"),
        // Not a delay or a date.
        HttpResponse::new(429).with_header("retry-after", "soon"),
        HttpResponse::new(429).with_header("retry-after", "-60"),
        HttpResponse::new(429),
        // A server error says nothing about polling.
        HttpResponse::new(500).with_header("retry-after", "600"),
    ];
    for response in refusals {
        poll(&http, &provider, response.clone()).await.unwrap_err();
        assert_eq!(provider.notification_retry_at(), Some(0), "{response:?}");
    }
    // Other endpoints do not change the notification schedule.
    http.reply(
        HttpResponse::new(429)
            .with_header("retry-after", "600")
            .with_header("x-poll-interval", "300"),
    );
    provider.identity(TOKEN, &cancel()).await.unwrap_err();
    http.reply(
        HttpResponse::new(429)
            .with_header("retry-after", "600")
            .with_header("x-poll-interval", "300"),
    );
    provider.repositories(TOKEN, 1, &cancel()).await.unwrap_err();
    assert_eq!(provider.notification_retry_at(), Some(0));
    assert_eq!(provider.notification_poll_interval(), Some(60));
    // The longest accepted delay is exactly one day.
    poll(
        &http,
        &provider,
        HttpResponse::new(429).with_header("retry-after", "86400"),
    )
    .await
    .unwrap_err();
    assert_eq!(provider.notification_retry_at(), Some(start + 86_400_000));
}

#[test]
fn provider_identifiers_and_names_match_the_contract() {
    let all = [
        (HostingProviderId::Gitea, "gitea", "Gitea"),
        (HostingProviderId::GitHub, "github", "GitHub"),
        (
            HostingProviderId::GitHubEnterprise,
            "github-enterprise",
            "GitHub Enterprise",
        ),
        (HostingProviderId::GitLab, "gitlab", "GitLab"),
        (HostingProviderId::GitLabServer, "gitlab-server", "GitLab Server"),
        (HostingProviderId::Bitbucket, "bitbucket", "Bitbucket"),
        (
            HostingProviderId::BitbucketServer,
            "bitbucket-server",
            "Bitbucket Server",
        ),
    ];
    for (id, text, name) in all {
        assert_eq!(sample("hostingProviderSchema", &id), json!(text));
        assert_eq!(serde_json::from_value::<HostingProviderId>(json!(text)).unwrap(), id);
        assert_eq!(id.as_str(), text);
        assert_eq!(id.to_string(), text);
        assert_eq!(id.name(), name);
        assert_eq!(id.is_gitlab(), text.starts_with("gitlab"));
        assert_eq!(id.is_bitbucket(), text.starts_with("bitbucket"));
        assert_eq!(id.is_cloud(), matches!(text, "github" | "gitlab" | "bitbucket"));
        assert_eq!(id.supports_activity(), matches!(text, "github" | "github-enterprise"));
    }
    assert!(serde_json::from_value::<HostingProviderId>(json!("GitHub")).is_err());
    assert!(serde_json::from_value::<HostingProviderId>(json!("azure")).is_err());
}

#[test]
fn contract_text_formats_are_enforced() {
    for valid in ["a", "github-42", "A_b-9", &"i".repeat(100)] {
        assert!(is_hosting_identifier(valid), "{valid}");
    }
    for invalid in ["", "a b", "a.b", "a/b", "é", &"i".repeat(101)] {
        assert!(!is_hosting_identifier(invalid), "{invalid}");
    }
    for valid in ["example", "a.b_c-d", &"l".repeat(100)] {
        assert!(is_hosting_login(valid), "{valid}");
    }
    for invalid in ["", "a b", "a@b", "a/b", &"l".repeat(101)] {
        assert!(!is_hosting_login(invalid), "{invalid}");
    }
    for valid in [
        "a/b",
        "example/project",
        "group/subgroup/project",
        "PROJECT/re.po_~-1",
        "a/...",
    ] {
        assert!(is_hosted_repository_name(valid), "{valid}");
    }
    for invalid in [
        "",
        "ab",
        "project",
        "/project",
        "example/",
        "example//project",
        "example/./project",
        "../project",
        "example/..",
        "example/pro ject",
        "example/project?x",
        "example/projéct",
        &format!("a/{}", "b".repeat(499)),
    ] {
        assert!(!is_hosted_repository_name(invalid), "{invalid}");
    }
    assert!(is_hosted_repository_name(&format!("a/{}", "b".repeat(498))));
    for valid in [
        "https://git.example",
        "https://git.example/",
        "https://git.example:8443/lab",
        "https://git.example/a/b_c/d-e.f/",
        "https://[::1]:8443",
        "https://GIT.Example",
        "https://git.example/-x",
    ] {
        assert!(is_hosting_server_url(valid), "{valid}");
    }
    for invalid in [
        "",
        "http://git.example",
        "https://user:secret@git.example",
        "https://user@git.example",
        "https://git.example?token=private",
        "https://git.example/#fragment",
        "https://git.example/../other",
        "https://git.example/./other",
        "https://git.example/.hidden",
        "https://git.example//double",
        "https://git.example/a b",
        "https://git.example:123456",
        "https://git.example\n",
        "file:///etc/passwd",
        "HTTPS://git.example",
        " https://git.example",
        &format!("https://git.example/{}", "p".repeat(490)),
    ] {
        assert!(!is_hosting_server_url(invalid), "{invalid:?}");
    }
}

#[test]
fn activity_requests_deserialize_strictly_and_enforce_the_contract_bounds() {
    let inbox: HostingActivityRequest = serde_json::from_value(json!({
        "accountId": "github-42", "kind": "notifications", "page": 1, "all": false, "participating": true,
    }))
    .unwrap();
    assert_eq!(inbox, notifications(1, false, true));
    assert!(inbox.validate().is_ok());
    assert_eq!(
        (inbox.kind(), inbox.account_id(), inbox.page()),
        ("notifications", "github-42", 1)
    );
    assert!(inbox.search().is_none());
    sample("hostingActivityRequestSchema", &inbox);

    let search_value = json!({
        "accountId": "github-42", "repositoryId": "12", "kind": "pull-requests", "page": 10,
        "state": "all", "author": "alice", "assignee": "", "text": "fix: crash",
    });
    let pulls: HostingActivityRequest = serde_json::from_value(search_value.clone()).unwrap();
    assert!(matches!(&pulls, HostingActivityRequest::PullRequests(search) if search.author == "alice"));
    assert!(pulls.validate().is_ok());
    assert_eq!((pulls.kind(), pulls.page()), ("pull-requests", 10));
    assert_eq!(pulls.search().unwrap().repository_id, "12");
    assert_eq!(sample("hostingActivityRequestSchema", &pulls), search_value);
    let mut issues_value = search_value.clone();
    issues_value["kind"] = json!("issues");
    issues_value["state"] = json!("closed");
    let issues: HostingActivityRequest = serde_json::from_value(issues_value).unwrap();
    assert_eq!(issues.kind(), "issues");
    sample("hostingActivityRequestSchema", &issues);

    // Shape: unknown fields, missing fields, wrong kinds and fields of the other variant.
    let change = |key: &str, value: serde_json::Value| {
        let mut changed = search_value.clone();
        changed[key] = value;
        changed
    };
    let mut missing = search_value.clone();
    missing.as_object_mut().unwrap().remove("text");
    for shape in [
        change("path", json!("/etc/passwd")),
        change("kind", json!("commits")),
        change("kind", json!("notifications")),
        change("state", json!("merged")),
        change("page", json!("1")),
        change("page", json!(-1)),
        missing,
        json!({ "accountId": "a", "kind": "notifications", "page": 1, "all": false }),
        json!({ "accountId": "a", "kind": "notifications", "page": 1, "all": false, "participating": false, "repositoryId": "1" }),
        json!({ "accountId": "a", "page": 1, "all": false, "participating": false }),
    ] {
        assert!(
            serde_json::from_value::<HostingActivityRequest>(shape.clone()).is_err(),
            "{shape}"
        );
    }
    // Bounds serde does not check.
    for bounds in [
        change("accountId", json!("")),
        change("accountId", json!("a b")),
        change("repositoryId", json!("../12")),
        change("page", json!(0)),
        change("page", json!(11)),
        change("author", json!("alice smith")),
        change("author", json!("a".repeat(101))),
        change("assignee", json!("bob_")),
        change("text", json!("t".repeat(201))),
        change("text", json!("quote\"")),
        change("text", json!("back\\slash")),
        change("text", json!("line\nbreak")),
        change("text", json!("tab\t")),
    ] {
        let request: HostingActivityRequest = serde_json::from_value(bounds.clone()).unwrap();
        assert!(request.validate().is_err(), "{bounds}");
    }
    let widest: HostingActivityRequest = serde_json::from_value(change("text", json!("é".repeat(200)))).unwrap();
    assert!(widest.validate().is_ok());
    sample("hostingActivityRequestSchema", &widest);
    for page in [0, 10_001] {
        assert!(notifications(page, false, false).validate().is_err());
    }
    assert!(notifications(10_000, true, true).validate().is_ok());
    sample("hostingActivityRequestSchema", &notifications(10_000, true, true));
}

#[test]
fn results_are_checked_against_the_contract_bounds() {
    let item = HostingActivityItem {
        id: "notification-9".to_owned(),
        repository: REPOSITORY.to_owned(),
        title: "Title".to_owned(),
        kind: HostingActivityKind::Issue,
        number: Some(8),
        state: None,
        updated_at: "2026-09-22T10:00:00Z".to_owned(),
        unread: true,
        reason: "mention".to_owned(),
    };
    let page = HostingActivityPage {
        items: vec![item.clone()],
        page: 1,
        next_page: Some(2),
        limited: false,
        recent_searches: Some(vec!["search".to_owned()]),
        preferences_error: Some(String::new()),
    };
    assert!(page.validate().is_ok());
    let value = sample("hostingActivityPageSchema", &page);
    assert_eq!(value["recentSearches"], json!(["search"]));
    assert_eq!(value["preferencesError"], json!(""));
    // Absent optional fields are left out, not written as null.
    let bare = HostingActivityPage {
        recent_searches: None,
        preferences_error: None,
        ..page.clone()
    };
    let value = serde_json::to_value(&bare).unwrap();
    assert!(value.get("recentSearches").is_none() && value.get("preferencesError").is_none());
    assert_eq!(value["items"][0]["state"], json!(null));
    assert_eq!(value["nextPage"], json!(2));

    let with_item = |change: &dyn Fn(&mut HostingActivityItem)| {
        let mut changed = item.clone();
        change(&mut changed);
        HostingActivityPage {
            items: vec![changed],
            ..bare.clone()
        }
    };
    let invalid = [
        with_item(&|item| item.id = "a b".to_owned()),
        with_item(&|item| item.repository = "project".to_owned()),
        with_item(&|item| item.title = "t".repeat(1025)),
        with_item(&|item| item.number = Some(0)),
        with_item(&|item| item.updated_at = "today".to_owned()),
        with_item(&|item| item.reason = "r".repeat(101)),
        HostingActivityPage {
            items: vec![item.clone(); 101],
            ..bare.clone()
        },
        HostingActivityPage {
            page: 0,
            ..bare.clone()
        },
        HostingActivityPage {
            next_page: Some(10_001),
            ..bare.clone()
        },
        HostingActivityPage {
            recent_searches: Some(vec![String::new(); 11]),
            ..bare.clone()
        },
        HostingActivityPage {
            recent_searches: Some(vec!["s".repeat(201)]),
            ..bare.clone()
        },
        HostingActivityPage {
            preferences_error: Some("e".repeat(501)),
            ..bare.clone()
        },
    ];
    for page in invalid {
        assert!(page.validate().is_err(), "{page:?}");
    }

    // A result is read back exactly as the contract reads it: a nullable key must be present and
    // an optional one may not be null.
    for page in [&page, &bare] {
        let text = serde_json::to_string(page).unwrap();
        assert_eq!(&serde_json::from_str::<HostingActivityPage>(&text).unwrap(), page);
    }
    let written = serde_json::to_value(&bare).unwrap();
    let without = |path: &[&str]| {
        let mut changed = written.clone();
        let (last, parents) = path.split_last().unwrap();
        let mut target = &mut changed;
        for key in parents {
            target = if let Ok(index) = key.parse::<usize>() {
                &mut target[index]
            } else {
                &mut target[*key]
            };
        }
        target.as_object_mut().unwrap().remove(*last).unwrap();
        changed
    };
    let with = |key: &str, value: serde_json::Value| {
        let mut changed = written.clone();
        changed[key] = value;
        changed
    };
    for refused in [
        without(&["nextPage"]),
        without(&["items", "0", "number"]),
        without(&["items", "0", "state"]),
        with("recentSearches", json!(null)),
        with("preferencesError", json!(null)),
        with("extra", json!(1)),
    ] {
        assert!(
            serde_json::from_value::<HostingActivityPage>(refused.clone()).is_err(),
            "{refused}"
        );
    }
    assert!(serde_json::from_value::<HostedRepositories>(json!({ "repositories": [], "page": 1 })).is_err());
    assert_eq!(
        serde_json::from_value::<HostedRepositories>(json!({ "repositories": [], "page": 1, "nextPage": null }))
            .unwrap()
            .next_page,
        None
    );

    let repository = HostedRepository {
        id: "12".to_owned(),
        full_name: REPOSITORY.to_owned(),
        private: true,
        archived: false,
    };
    let repositories = HostedRepositories {
        repositories: vec![repository.clone()],
        page: 1,
        next_page: None,
    };
    assert!(repositories.validate().is_ok());
    assert_eq!(
        serde_json::to_value(&repositories).unwrap(),
        json!({
            "repositories": [{ "id": "12", "fullName": "example/project", "private": true, "archived": false }],
            "page": 1,
            "nextPage": null,
        })
    );
    for invalid in [
        HostedRepositories {
            repositories: vec![repository.clone(); 101],
            ..repositories.clone()
        },
        HostedRepositories {
            repositories: vec![HostedRepository {
                id: "1/2".to_owned(),
                ..repository.clone()
            }],
            ..repositories.clone()
        },
        HostedRepositories {
            repositories: vec![HostedRepository {
                full_name: "..".to_owned(),
                ..repository.clone()
            }],
            ..repositories.clone()
        },
        HostedRepositories {
            page: 10_001,
            ..repositories.clone()
        },
        HostedRepositories {
            next_page: Some(0),
            ..repositories.clone()
        },
    ] {
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_never_answers_ends_at_the_deadline_or_on_cancellation() {
    let http = Arc::new(FakeHttp::new());
    http.stall().stall();
    let provider = provider(&http);
    let started = tokio::time::Instant::now();
    let error = provider.identity(TOKEN, &cancel()).await.unwrap_err();
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(10));
    assert_eq!(
        failure(&error),
        (
            ErrorCode::Unavailable,
            "GitHub is unavailable, timed out, or returned an invalid response. Check your connection.".to_owned()
        )
    );

    // Cancelled while the request is in flight.
    let signal = cancel();
    let pending = provider.repositories(TOKEN, 1, &signal);
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        signal.cancel();
    };
    let (outcome, ()) = tokio::join!(pending, stop);
    assert_eq!(failure(&outcome.unwrap_err()).1, "The hosting request was cancelled.");
    assert_eq!(http.request_count(), 2);
}
