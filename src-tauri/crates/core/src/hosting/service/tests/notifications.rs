//! Notification polling: opt-in, one schedule for all windows, server deadlines and backoff.
//!
//! The tests that wait run on the paused clock, which [`TestClock`] follows.

use super::providers::Server;
use super::*;
use crate::hosting::github_provider::{GitHubProvider, HostingActivitySearch, HostingActivityStateFilter};

fn inbox_page() -> HostingActivityPage {
    page_of(vec![notification()], 1, None)
}

fn preference(account_id: &str, enabled: bool) -> HostingNotificationPreference {
    let preference = HostingNotificationPreference {
        account_id: account_id.to_owned(),
        enabled,
    };
    preference.validate().unwrap();
    preference
}

async fn enable(service: &HostingService, account_id: &str) {
    service.set_notifications(preference(account_id, true)).await.unwrap();
}

/// The inbox of the only account.
async fn inbox(service: &HostingService) -> HostingNotificationAccount {
    let snapshot = service.get_notifications().await.unwrap();
    snapshot.validate().unwrap();
    assert_eq!(snapshot.accounts.len(), 1);
    snapshot.accounts.into_iter().next().unwrap()
}

fn search(account_id: &str, text: &str) -> HostingActivitySearch {
    HostingActivitySearch {
        account_id: account_id.to_owned(),
        repository_id: "12".to_owned(),
        page: 1,
        state: HostingActivityStateFilter::Open,
        author: String::new(),
        assignee: String::new(),
        text: text.to_owned(),
    }
}

/// Lets tasks that are ready run to their next wait.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn honors_the_server_notification_polling_interval_before_both_manual_and_scheduled_checks() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    world.provider.poll_interval.store(10, Ordering::SeqCst);
    service.attach_owner(1);
    enable(&service, &account.id).await;
    advance(1).await;
    assert_eq!(world.provider.activity_calls(), 1);
    refused(
        service.refresh_notifications(&account.id).await,
        ErrorCode::Unavailable,
        "pause",
    );
    advance(9998).await;
    assert_eq!(world.provider.activity_calls(), 1);
    advance(2).await;
    assert_eq!(world.provider.activity_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn is_opt_in_shares_one_schedule_across_windows_persists_preference_and_stops_after_last_window_closes() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    service.attach_owner(1);
    service.attach_owner(2);
    service.list().await.unwrap();
    advance(2000).await;
    assert_eq!(world.provider.activity_calls(), 0);
    enable(&service, &account.id).await;
    advance(1).await;
    assert_eq!(world.provider.activity_calls(), 1);
    let listed = inbox(&service).await;
    assert_eq!(listed.items, [notification()]);
    assert_eq!(listed.error, "");
    assert_eq!(listed.account.notifications_enabled, Some(true));
    assert!(listed.checked_at.is_some());
    assert_eq!(
        service
            .notification_url(&HostingActivitySelection {
                account_id: account.id.clone(),
                item_id: notification().id,
            })
            .unwrap(),
        "https://github.com/example/project/issues/8"
    );
    service.dispose_owner(1);
    advance(1000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    service.dispose_owner(2);
    advance(5000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    assert!(world.saved_preferences().enabled(&account.id).await.unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(world.preferences_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(!std::fs::read_to_string(world.preferences_path())
        .unwrap()
        .contains(TOKEN));
}

enum Reset {
    Disable,
    SignOut,
    Close,
    Replacement,
}

async fn aborts_and_refuses_a_late_notification_result_after(action: Reset) {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    let mut held = world.provider.activity_held(Ok(inbox_page()));
    if matches!(action, Reset::Replacement) {
        // The check of the replaced account finds a server that does not answer, so the only
        // result there could be is the late one.
        world.provider.activity_stalled();
    }
    service.attach_owner(1);
    enable(&service, &account.id).await;
    let read = service.refresh_notifications(&account.id);
    let signal = held.entered().await;
    match action {
        Reset::Disable => service.set_notifications(preference(&account.id, false)).await.unwrap(),
        Reset::SignOut => service.disconnect(&account.id).await.unwrap(),
        Reset::Close => service.dispose_owner(1),
        Reset::Replacement => {
            connect_github(&service, true, "replacement-synthetic-token", Some(&account.id)).await;
        }
    }
    assert!(signal.is_cancelled());
    held.release();
    read.await.unwrap();
    settle().await;
    let snapshot = service.get_notifications().await.unwrap();
    assert!(snapshot.accounts.iter().all(|inbox| inbox.items.is_empty()));
    assert!(snapshot.accounts.iter().all(|inbox| inbox.checked_at.is_none()));
    if matches!(action, Reset::SignOut) {
        assert!(!world.credentials_text().contains(&account.id));
        assert!(!world.saved_preferences().enabled(&account.id).await.unwrap());
    }
    if matches!(action, Reset::Replacement) {
        eventually(|| world.provider.activity_calls() == 2).await;
    }
    service.shutdown().await;
    assert_eq!(
        world.provider.activity_calls(),
        1 + usize::from(matches!(action, Reset::Replacement))
    );
}

#[tokio::test]
async fn aborts_and_refuses_a_late_notification_result_after_disable() {
    aborts_and_refuses_a_late_notification_result_after(Reset::Disable).await;
}

#[tokio::test]
async fn aborts_and_refuses_a_late_notification_result_after_sign_out() {
    aborts_and_refuses_a_late_notification_result_after(Reset::SignOut).await;
}

#[tokio::test]
async fn aborts_and_refuses_a_late_notification_result_after_close() {
    aborts_and_refuses_a_late_notification_result_after(Reset::Close).await;
}

#[tokio::test]
async fn aborts_and_refuses_a_late_notification_result_after_replacement() {
    aborts_and_refuses_a_late_notification_result_after(Reset::Replacement).await;
}

#[tokio::test(start_paused = true)]
async fn backs_off_on_offline_rate_failures_suspends_expired_credentials_and_deduplicates_concurrent_refresh() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    service.attach_owner(1);
    world.provider.activity_once(Err(Error::expected(
        ErrorCode::HostingRateLimit,
        "Wait before trying again.",
    )));
    enable(&service, &account.id).await;
    advance(1).await;
    assert!(inbox(&service).await.error.contains("Wait"));
    advance(1000).await;
    assert_eq!(world.provider.activity_calls(), 1);
    world
        .provider
        .activity_once(Err(Error::expected(ErrorCode::HostingAuth, "Update your token.")));
    advance(1000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    assert_eq!(inbox(&service).await.error, "Update your token.");
    advance(30_000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    // Two manual checks at once are one check.
    let mut held = world.provider.activity_held(Ok(inbox_page()));
    let (first, second) = (
        service.refresh_notifications(&account.id),
        service.refresh_notifications(&account.id),
    );
    held.entered().await;
    held.release();
    first.await.unwrap();
    second.await.unwrap();
    assert_eq!(world.provider.activity_calls(), 3);
    assert_eq!(inbox(&service).await.error, "");
    // The manual check that succeeded resumed the schedule.
    advance(1001).await;
    assert_eq!(world.provider.activity_calls(), 4);
}

#[tokio::test]
async fn persists_bounded_searches_through_restart_scopes_by_repository_kind_and_clears_them_on_sign_out() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    for index in 0..12 {
        let request = HostingActivityRequest::Issues(search(&account.id, &format!("search {index}")));
        request.validate().unwrap();
        service.list_activity(1, request).await.unwrap();
    }
    let next = Arc::new(HostingService::new(world.polling_options()));
    next.list_repositories(2, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let issues = next
        .list_activity(2, HostingActivityRequest::Issues(search(&account.id, "")))
        .await
        .unwrap();
    issues.validate().unwrap();
    assert_eq!(
        issues.recent_searches,
        Some((0..10).map(|index| format!("search {}", 11 - index)).collect())
    );
    let pull_requests = next
        .list_activity(2, HostingActivityRequest::PullRequests(search(&account.id, "")))
        .await
        .unwrap();
    assert_eq!(pull_requests.recent_searches, Some(Vec::new()));
    next.disconnect(&account.id).await.unwrap();
    assert!(world
        .saved_preferences()
        .recent(&format!("{}/issues/12", account.id))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn keeps_credential_creation_replacement_listing_and_removal_usable_with_corrupt_preferences() {
    let world = World::with_inbox().await;
    std::fs::write(world.preferences_path(), "{corrupt original").unwrap();
    let service = Arc::new(HostingService::new(world.polling_options()));
    let account = connect_github(&service, true, TOKEN, None).await;
    assert_eq!(account.id, "github-42");
    let listed = service.list().await.unwrap();
    listed.validate().unwrap();
    assert_eq!(listed.accounts.len(), 1);
    assert_eq!(listed.accounts[0].id, account.id);
    assert_eq!(listed.accounts[0].notifications_enabled, Some(false));
    assert!(listed.preferences_error.unwrap().contains("left unchanged"));
    service.attach_owner(1);
    let snapshot = service.get_notifications().await.unwrap();
    snapshot.validate().unwrap();
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].account.id, account.id);
    assert_eq!(snapshot.accounts[0].account.notifications_enabled, Some(false));
    assert!(snapshot.accounts[0].items.is_empty());
    assert!(snapshot.preferences_error.unwrap().contains("left unchanged"));
    connect_github(&service, true, "replacement-synthetic-token", Some(&account.id)).await;
    let exact = context("github.com", "example/project.git", "");
    let git = service.git_credentials();
    assert_eq!(
        git.get(&exact).await.unwrap(),
        credential("example", "replacement-synthetic-token")
    );
    service
        .list_repositories(1, repositories_request(&account.id, 1))
        .await
        .unwrap();
    let page = service
        .list_activity(1, HostingActivityRequest::Issues(search(&account.id, "useful query")))
        .await
        .unwrap();
    page.validate().unwrap();
    assert_eq!(page.items, [notification()]);
    assert_eq!(page.recent_searches, Some(Vec::new()));
    assert!(page.preferences_error.unwrap().contains("left unchanged"));
    service.disconnect(&account.id).await.unwrap();
    assert!(service.list().await.unwrap().accounts.is_empty());
    assert_eq!(git.get(&exact).await.unwrap(), None);
    assert!(world.store().load().await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(world.preferences_path()).unwrap(),
        "{corrupt original"
    );
}

enum DeadlineReset {
    Toggle,
    Owner,
    Replacement,
}

async fn retains_a_server_retry_deadline_across_notification_resets(reset: DeadlineReset) {
    let world = World::with_inbox().await;
    let (_, account) = world.polling_service().await;
    let http = Arc::new(FakeHttp::new());
    http.respond_with(|request| {
        Some(Ok(if request.url.ends_with("/user") {
            HttpResponse::new(200).with_json(&json!({ "id": 42, "login": "example" }))
        } else {
            HttpResponse::new(429)
                .with_header("retry-after", "3600")
                .with_json(&json!({}))
        }))
    });
    let service = Arc::new(HostingService::new(HostingServiceOptions {
        github: Arc::new(GitHubProvider::new(http.clone()).with_clock(world.clock.clock())),
        ..world.polling_options()
    }));
    service.attach_owner(1);
    enable(&service, &account.id).await;
    advance(1).await;
    assert_eq!(http.request_count(), 1);
    let first = world.clock.now_ms();
    match reset {
        DeadlineReset::Toggle => {
            service.set_notifications(preference(&account.id, false)).await.unwrap();
            enable(&service, &account.id).await;
        }
        DeadlineReset::Owner => {
            service.dispose_owner(1);
            service.attach_owner(2);
            service.list().await.unwrap();
        }
        DeadlineReset::Replacement => {
            connect_github(&service, true, TOKEN, Some(&account.id)).await;
        }
    }
    let notification_calls = || {
        http.requests()
            .iter()
            .filter(|request| request.url.contains("/notifications?"))
            .count()
    };
    advance(1).await;
    refused(
        service.refresh_notifications(&account.id).await,
        ErrorCode::Unavailable,
        "pause",
    );
    advance(3_599_000).await;
    assert_eq!(notification_calls(), 1);
    advance(1000).await;
    assert_eq!(notification_calls(), 2);
    assert!(world.clock.now_ms() - first >= 3_600_000);
}

#[tokio::test(start_paused = true)]
async fn retains_a_server_retry_deadline_across_notification_toggle_resets() {
    retains_a_server_retry_deadline_across_notification_resets(DeadlineReset::Toggle).await;
}

#[tokio::test(start_paused = true)]
async fn retains_a_server_retry_deadline_across_notification_owner_resets() {
    retains_a_server_retry_deadline_across_notification_resets(DeadlineReset::Owner).await;
}

#[tokio::test(start_paused = true)]
async fn retains_a_server_retry_deadline_across_notification_replacement_resets() {
    retains_a_server_retry_deadline_across_notification_resets(DeadlineReset::Replacement).await;
}

#[tokio::test(start_paused = true)]
async fn tells_every_main_window_when_an_account_or_an_inbox_changes_and_nothing_after_disposal() {
    let world = World::with_inbox().await;
    world.shell.set_main_windows(&[1, 2]);
    let (service, account) = world.polling_service().await;
    let changes = |owner| world.shell.events_for(owner, EVENT_HOSTING_NOTIFICATIONS_CHANGED).len();
    // The account was connected.
    assert_eq!((changes(1), changes(2)), (1, 1));
    let before = service.get_notifications().await.unwrap().revision;
    service.attach_owner(1);
    assert_eq!((changes(1), changes(2)), (1, 1));
    enable(&service, &account.id).await;
    advance(1).await;
    // The preference changed, and the first check finished.
    assert_eq!((changes(1), changes(2)), (3, 3));
    assert!(service.get_notifications().await.unwrap().revision > before);
    let events = world.shell.events();
    assert!(events
        .iter()
        .all(|(_, channel, payload)| { *channel == EVENT_HOSTING_NOTIFICATIONS_CHANGED && payload.is_null() }));
    assert!(!format!("{events:?}").contains(TOKEN));
    // A window that is no main window any more receives nothing.
    world.shell.set_main_windows(&[2]);
    advance(1000).await;
    assert_eq!((changes(1), changes(2)), (3, 4));
    service.shutdown().await;
    advance(10_000).await;
    assert_eq!((changes(1), changes(2)), (3, 4));
    assert_eq!(world.provider.activity_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_check_that_outlives_its_deadline_times_out_and_is_tried_again_later() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    service.attach_owner(1);
    world.provider.activity_stalled();
    enable(&service, &account.id).await;
    advance(10_999).await;
    assert_eq!(inbox(&service).await.error, "");
    advance(2).await;
    let timed_out = inbox(&service).await;
    assert_eq!(timed_out.error, "The notification request timed out. Try again later.");
    assert!(timed_out.items.is_empty());
    assert_eq!(timed_out.checked_at, None);
    // One failure: the next check comes after twice the interval.
    advance(1998).await;
    assert_eq!(world.provider.activity_calls(), 1);
    advance(2).await;
    assert_eq!(world.provider.activity_calls(), 2);
    let recovered = inbox(&service).await;
    assert_eq!(recovered.error, "");
    assert_eq!(recovered.items, [notification()]);
}

#[tokio::test(start_paused = true)]
async fn repeated_failures_double_the_wait_up_to_an_hour_and_hide_internal_detail() {
    let world = World::with_inbox().await;
    let service = Arc::new(HostingService::new(HostingServiceOptions {
        preferences: world.saved_preferences(),
        ..world.options()
    }));
    let account = connect_github(&service, true, TOKEN, None).await;
    service.attach_owner(1);
    for _ in 0..6 {
        world
            .provider
            .activity_once(Err(Error::internal("socket closed by 10.0.0.7")));
    }
    enable(&service, &account.id).await;
    advance(1).await;
    assert_eq!(world.provider.activity_calls(), 1);
    assert_eq!(
        inbox(&service).await.error,
        "Notifications could not be checked. Try again later."
    );
    // Five minutes doubled once, twice, three times, and then bounded by an hour.
    let mut calls = 1;
    let mut elapsed = 1;
    for wait in [600_000, 1_200_000, 2_400_000, 3_600_000, 3_600_000_u64] {
        advance(wait - elapsed - 1).await;
        assert_eq!(world.provider.activity_calls(), calls, "before {wait}");
        advance(2).await;
        calls += 1;
        assert_eq!(world.provider.activity_calls(), calls, "after {wait}");
        elapsed = 1;
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_is_polled_without_a_window_and_a_reloading_window_keeps_the_schedule() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    enable(&service, &account.id).await;
    advance(5000).await;
    assert_eq!(world.provider.activity_calls(), 0);
    // A manual check without a window to show it does nothing either.
    service.refresh_notifications(&account.id).await.unwrap();
    assert_eq!(world.provider.activity_calls(), 0);
    // The first window starts the schedule of every account that opted in.
    service.attach_owner(1);
    advance(1).await;
    assert_eq!(world.provider.activity_calls(), 1);
    service.cancel(1);
    advance(1000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    service.dispose_owner(1);
    advance(5000).await;
    assert_eq!(world.provider.activity_calls(), 2);
    assert!(inbox(&service).await.items.is_empty());
}

#[tokio::test]
async fn notifications_need_an_opted_in_account_on_a_provider_that_has_them() {
    let world = World::with_inbox().await;
    let (service, account) = world.polling_service().await;
    service.attach_owner(1);
    refused(
        service.refresh_notifications(&account.id).await,
        ErrorCode::Unavailable,
        "Enable notifications for this account first.",
    );
    refused(
        service.refresh_notifications("github-7").await,
        ErrorCode::HostingAuth,
        "The hosting account is no longer connected.",
    );
    refused(
        service.set_notifications(preference("github-7", true)).await,
        ErrorCode::HostingAuth,
        "The hosting account is no longer connected.",
    );
    refused(
        service.notification_url(&HostingActivitySelection {
            account_id: account.id.clone(),
            item_id: notification().id,
        }),
        ErrorCode::StaleSnapshot,
        "Refresh notifications before opening this item.",
    );
    assert_eq!(world.provider.activity_calls(), 0);

    // A GitLab account has no inbox, and is not listed among them.
    let world = World::without_keyring().await;
    let service = Server::new().service(&world, None);
    let gitlab = service
        .connect_token(
            1,
            connect_request(json!({ "provider": "gitlab", "token": "glpat-synthetic-token_value", "remember": false })),
        )
        .await
        .unwrap()
        .unwrap();
    service.attach_owner(1);
    refused(
        service.set_notifications(preference(&gitlab.id, true)).await,
        ErrorCode::Unavailable,
        "Notifications are supported for GitHub and GitHub Enterprise.",
    );
    refused(
        service.refresh_notifications(&gitlab.id).await,
        ErrorCode::Unavailable,
        "Enable notifications for this account first.",
    );
    assert!(service.get_notifications().await.unwrap().accounts.is_empty());
}
