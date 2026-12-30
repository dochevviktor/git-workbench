use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::fixtures::*;
use super::*;
use crate::dto::OperationStatus;
use crate::git::GitVersion;
use crate::operations::OperationRegistry;
use crate::testing::contract::sample;

fn plan(request: &RepositoryNetworkRequest) -> NetworkPlan {
    plan_network_operation(&branch_head(), request).expect("a plannable request")
}

fn pull(request: NetworkPullRequest) -> RepositoryNetworkRequest {
    RepositoryNetworkRequest::Pull(request)
}

/// Waits up to ten seconds for a condition another process or task brings about.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

// --- network command planning ---

#[test]
fn builds_fetch_pull_push_and_delete_invocations_from_named_options_only() {
    assert_eq!(
        plan(&fetch(Some("origin"), true, false)).args,
        [
            "fetch",
            "--progress",
            "--no-auto-gc",
            "--prune",
            "--no-tags",
            "--",
            "origin"
        ]
    );
    assert_eq!(
        plan(&fetch(None, false, true)).args,
        ["fetch", "--progress", "--no-auto-gc", "--tags", "--all"]
    );

    let pulled = plan(&pull(NetworkPullRequest::default()));
    assert_eq!(
        pulled.args,
        ["pull", "--progress", "--ff-only", "--no-rebase", "--no-autostash"]
    );
    assert_eq!(pulled.title, "Pull 'main'");

    let pushed = plan(&RepositoryNetworkRequest::Push(push_request(
        &[("refs/heads/main", "main"), ("refs/heads/topic", "renamed")],
        true,
        true,
        PushForce::WithLease,
        None,
    )));
    assert_eq!(
        pushed.args,
        [
            "push",
            "--progress",
            "--no-follow-tags",
            "--set-upstream",
            "--tags",
            "--",
            "origin",
            "refs/heads/main:refs/heads/main",
            "refs/heads/topic:refs/heads/renamed",
        ]
    );
    assert_eq!(pushed.title, "Push 2 branches to 'origin'");

    assert_eq!(
        plan(&delete_remote_branch("topic")).args,
        [
            "push",
            "--progress",
            "--no-follow-tags",
            "--",
            "origin",
            ":refs/heads/topic"
        ]
    );
}

#[test]
fn refuses_to_push_anything_that_is_not_a_local_branch() {
    let error = plan_network_operation(&branch_head(), &push(&[("refs/stash", "main")], false, false)).unwrap_err();
    assert!(error.message.contains("local branches"), "{}", error.message);
    assert_eq!(error.reason, FailureReason::NotFound);
    for full_name in [
        "refs/heads/",
        "refs/heads/-option",
        "refs/heads/two words",
        "refs/heads/tab\there",
        "refs/tags/v1",
        "main",
    ] {
        assert!(
            plan_network_operation(&branch_head(), &push(&[(full_name, "main")], false, false)).is_err(),
            "{full_name:?} is not a local branch"
        );
    }
}

#[test]
fn refuses_to_pull_with_a_detached_head_instead_of_guessing_an_upstream() {
    let detached = RepositoryHead {
        state: HeadState::Detached,
        name: None,
        commit: Some("b".repeat(40)),
    };
    let error = plan_network_operation(&detached, &pull(NetworkPullRequest::default())).unwrap_err();
    assert!(error.message.contains("detached HEAD"), "{}", error.message);
    assert_eq!(error.reason, FailureReason::NoUpstream);
    // The planner's refusal reaches a caller that uses `?` as a recognisable domain error.
    let wrapped = Error::from(error.clone());
    assert_eq!(wrapped.downcast_ref::<NetworkRequestError>(), Some(&error));
    assert_eq!(wrapped.to_string(), error.message);
}

#[test]
fn plans_every_pull_mode_with_its_title_and_displays_the_command_without_credentials() {
    let explicit = NetworkPullRequest {
        prune: true,
        remote: Some("origin".to_owned()),
        branch: Some("topic".to_owned()),
        ..NetworkPullRequest::default()
    };
    let planned = plan(&pull(explicit.clone()));
    assert_eq!(
        planned.args,
        [
            "pull",
            "--progress",
            "--ff-only",
            "--no-rebase",
            "--no-autostash",
            "--prune",
            "--",
            "origin",
            "refs/heads/topic",
        ]
    );
    assert_eq!(planned.title, "Pull 'origin/topic' into 'main'");
    assert_eq!(planned.kind, OperationKind::Pull);
    assert_eq!(
        planned.command,
        "git pull --progress --ff-only --no-rebase --no-autostash --prune -- origin refs/heads/topic"
    );

    let rebased = plan(&pull(NetworkPullRequest {
        rebase: Some(true),
        ..NetworkPullRequest::default()
    }));
    assert_eq!(rebased.args, ["pull", "--progress", "--rebase", "--no-autostash"]);
    let merged = plan(&pull(NetworkPullRequest {
        rebase: Some(false),
        ..NetworkPullRequest::default()
    }));
    assert_eq!(
        merged.args,
        ["pull", "--progress", "--no-rebase", "--ff", "--no-autostash"]
    );

    // A named destination is enough when HEAD is detached, and it is what the title shows.
    let detached = RepositoryHead {
        state: HeadState::Detached,
        name: None,
        commit: Some("b".repeat(40)),
    };
    let into = NetworkPullRequest {
        into: Some("refs/heads/release".to_owned()),
        ..explicit.clone()
    };
    assert_eq!(
        plan_network_operation(&detached, &pull(into)).unwrap().title,
        "Pull 'origin/topic' into 'release'"
    );
    let upstream = NetworkPullRequest {
        into: Some("refs/heads/release".to_owned()),
        ..NetworkPullRequest::default()
    };
    assert_eq!(
        plan_network_operation(&detached, &pull(upstream)).unwrap().title,
        "Pull 'release'"
    );

    let half = NetworkPullRequest {
        branch: None,
        ..explicit
    };
    let error = plan_network_operation(&branch_head(), &pull(half)).unwrap_err();
    assert_eq!(error.message, "Choose a remote and a source branch together.");
    assert_eq!(error.reason, FailureReason::NotFound);

    let forward = plan(&RepositoryNetworkRequest::FastForward(NetworkFastForwardRequest {
        full_name: "refs/heads/feature/one".to_owned(),
        snapshot: "c".repeat(64),
    }));
    assert_eq!(forward.kind, OperationKind::FastForward);
    assert_eq!(forward.title, "Fast-Forward 'feature/one'");
    assert!(forward.args.is_empty() && forward.command.is_empty());

    assert_eq!(plan(&fetch(None, false, false)).title, "Fetch all remotes");
    assert_eq!(plan(&fetch(Some("origin"), false, false)).title, "Fetch 'origin'");
    assert_eq!(
        plan(&push(&[("refs/heads/main", "trunk")], false, false)).title,
        "Push 'trunk' to 'origin'"
    );
    assert_eq!(plan(&delete_remote_branch("topic")).title, "Delete 'origin/topic'");

    let secret = RepositoryNetworkRequest::Fetch(NetworkFetchRequest {
        remote: Some("https://user:secret@example.test/repo.git".to_owned()),
        prune: false,
        tags: false,
    });
    assert_eq!(
        plan(&secret).command,
        "git fetch --progress --no-auto-gc --no-tags -- https://<redacted>@example.test/repo.git"
    );
    assert_eq!(utf16_len(&display_command(&["x".repeat(5_000)])), 4_096);
}

// --- network output handling ---

#[test]
fn classifies_the_refusals_a_remote_can_answer_with() {
    use FailureReason::*;
    use OperationKind::{Fetch, Pull, Push};
    let reason = |kind, output: &str| classify_network_failure(kind, output).reason;
    assert_eq!(
        reason(Push, "fatal: Authentication failed for https://example.test"),
        Authentication
    );
    assert_eq!(
        reason(Fetch, "fatal: unable to access: Could not resolve host: example"),
        Network
    );
    let rejected = classify_network_failure(
        Push,
        "! [rejected] main -> main (non-fast-forward)\nUpdates were rejected",
    );
    assert_eq!(rejected.reason, NotFastForward);
    assert!(rejected.can_force_with_lease);
    let stale = classify_network_failure(Push, "! [rejected] main -> main (stale info)");
    assert_eq!(stale.reason, Lease);
    assert!(!stale.can_force_with_lease);
    assert_eq!(
        reason(Push, "! [remote rejected] main -> main (pre-receive hook declined)"),
        Rejected
    );
    let diverged = classify_network_failure(Pull, "fatal: Not possible to fast-forward, aborting.");
    assert_eq!(diverged.reason, NotFastForward);
    assert!(!diverged.can_force_with_lease);
    assert_eq!(
        reason(Push, "fatal: The current branch main has no upstream branch"),
        NoUpstream
    );
    assert_eq!(reason(Fetch, "fatal: couldn't find remote ref topic"), NotFound);
    assert_eq!(reason(Fetch, "something unexpected"), Other);
}

/// Git lists the files of a refusal, one to a line that starts with a tab.
#[test]
fn a_file_name_does_not_decide_what_went_wrong() {
    let output = "error: Your local changes to the following files would be overwritten by merge:\n\
                  \tnotes/authentication failed.md\n\tconnection refused.txt\n\tPermission denied (publickey)\n\
                  Please commit your changes or stash them before you merge.\nAborting";
    for kind in [OperationKind::Pull, OperationKind::Fetch] {
        let failure = classify_network_failure(kind, output);
        assert_eq!(failure.reason, FailureReason::LocalChanges, "{}", failure.message);
    }
}

#[test]
fn classifies_expired_credentials_as_authentication() {
    for status in [401, 403] {
        let failure = classify_network_failure(
            OperationKind::Fetch,
            &format!("fatal: unable to access: The requested URL returned error: {status}"),
        );
        assert_eq!(failure.reason, FailureReason::Authentication);
        assert!(!failure.can_force_with_lease);
    }
}

#[test]
fn classifies_each_remaining_reason_and_keeps_the_messages_verbatim() {
    use FailureReason::*;
    let classify = |output: &str| classify_network_failure(OperationKind::Lfs, output);
    let host = classify("Host key verification failed.\nfatal: Could not read from remote repository.");
    assert_eq!(host.reason, Authentication);
    assert_eq!(
        host.message,
        "SSH could not verify this host. Check its fingerprint and your known_hosts entry with SSH before retrying."
    );
    assert_eq!(
        classify("git@example.test: Permission denied (publickey).").message,
        "Authentication failed. For GitHub HTTPS, check the token and repository permissions in Preferences → Accounts. Other remotes use your Git credential helper or SSH key."
    );
    assert_eq!(
        classify("fatal: credential helper '!f' told us to quit").reason,
        Authentication
    );
    assert_eq!(
        classify("ssh: connect to host example.test port 22: Connection refused").message,
        "The remote host could not be reached. Check the remote URL and your connection, then retry."
    );
    let gone = classify("error: src refspec main does not match any");
    assert_eq!(gone.reason, NotFound);
    assert_eq!(
        gone.message,
        "The local branch or tag to push no longer exists. Refresh the repository and choose again."
    );
    // Only a push can be completed by a lease-checked force.
    let rejected = classify("! [rejected] main -> main (fetch first)");
    assert_eq!(rejected.reason, NotFastForward);
    assert!(!rejected.can_force_with_lease);
    assert_eq!(
        rejected.message,
        "The remote branch has commits this branch does not. Fetch and integrate them, or push with a lease check."
    );
    assert_eq!(
        classify("remote: GH006: Protected branch update failed").message,
        "The remote rejected the push. Its output is shown below."
    );
    assert_eq!(
        classify("There is no tracking information for the current branch.").message,
        "This branch has no upstream branch yet. Push it with \"Set upstream\" to create one."
    );
    assert_eq!(
        classify("hint: Diverging branches can't be fast-forwarded").message,
        "The upstream branch has diverged, so a fast-forward pull is not possible. Choose Merge or Rebase, then resolve any conflicts in Recovery."
    );
    let local = classify("error: Your local changes to the following files would be overwritten by merge:");
    assert_eq!(local.reason, LocalChanges);
    assert_eq!(
        local.message,
        "Local changes would be overwritten. Commit or stash them first."
    );
    let untracked = "error: The following untracked working tree files would be overwritten by merge:";
    assert_eq!(classify(untracked).reason, LocalChanges);
    assert_eq!(
        classify("fatal: 'gone' does not appear to be a git repository").message,
        "The remote or its branch no longer exists. Fetch with pruning, then choose another branch or update its tracking settings."
    );
    assert_eq!(
        classify("").message,
        "Git could not complete the operation. Its output is shown below."
    );
    // The first matching reason wins, in the order a user has to deal with them.
    assert_eq!(
        classify("fatal: unable to access 'https://example.test/': The requested URL returned error: 403").reason,
        Authentication
    );
    assert_eq!(classify("AUTHENTICATION FAILED").reason, Authentication);
}

#[test]
fn turns_carriage_return_progress_into_updates_and_keeps_only_completed_phases_in_the_log() {
    let progress = Arc::new(Mutex::new(Vec::new()));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let (updates, kept) = (Arc::clone(&progress), Arc::clone(&lines));
    let collector = ProgressCollector::new(
        move |update| updates.lock().unwrap().push(update),
        move |line| kept.lock().unwrap().push(line.to_owned()),
    );

    collector.push("remote: Enumerating objects: 5, done.\rReceiving objects:  40% (2/5)\r");
    collector.push("Receiving objects: 100% (5/5), done.\nFrom https://user:secret@example.test/repo\n");
    collector.push(" * branch main -> FETCH_HEAD");
    collector.flush();

    assert_eq!(
        *progress.lock().unwrap(),
        [
            OperationProgress {
                phase: "Receiving objects".to_owned(),
                percent: Some(40),
            },
            OperationProgress {
                phase: "Receiving objects".to_owned(),
                percent: Some(100),
            },
        ]
    );
    assert_eq!(
        *lines.lock().unwrap(),
        [
            "remote: Enumerating objects: 5, done.",
            "Receiving objects: 100% (5/5), done.",
            "From https://<redacted>@example.test/repo",
            " * branch main -> FETCH_HEAD",
        ]
    );
}

#[test]
fn a_line_split_across_chunks_is_reported_once_and_a_flush_reports_nothing_twice() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&lines);
    let collector = Arc::new(ProgressCollector::new(
        |_| {},
        move |line| kept.lock().unwrap().push(line.to_owned()),
    ));
    let sink = collector.callback();
    sink("first li");
    sink("ne\r");
    sink("\nsecond line   \r\n\r\n");
    sink("   \n");
    assert_eq!(*lines.lock().unwrap(), ["first line", "second line"]);
    collector.flush();
    collector.flush();
    assert_eq!(lines.lock().unwrap().len(), 2);
    assert_eq!(split_lines("a\r\nb\rc\nd"), ["a", "b", "c", "d"]);
    assert_eq!(split_lines("a\n"), ["a", ""]);
    assert_eq!(split_lines(""), [""]);
}

#[test]
fn reads_git_progress_percentages_and_ignores_ordinary_lines() {
    assert_eq!(
        parse_progress("Resolving deltas:  67% (2/3)"),
        Some(OperationProgress {
            phase: "Resolving deltas".to_owned(),
            percent: Some(67),
        })
    );
    assert_eq!(
        parse_progress("remote: Counting objects:   5% (1/20)"),
        Some(OperationProgress {
            phase: "Counting objects".to_owned(),
            percent: Some(5),
        })
    );
    assert_eq!(parse_progress("To https://example.test/repo.git"), None);
}

#[test]
fn progress_outside_a_percentage_has_no_number_and_a_long_phase_is_bounded() {
    assert_eq!(parse_progress("Receiving objects: 250% (5/2)").unwrap().percent, None);
    assert_eq!(parse_progress("Receiving objects: 100%").unwrap().percent, Some(100));
    assert_eq!(parse_progress("Receiving objects: 0% (0/9)").unwrap().percent, Some(0));
    assert_eq!(
        parse_progress("remote:Compressing objects: 12%").unwrap().phase,
        "Compressing objects"
    );
    assert_eq!(parse_progress("Receiving objects:40%"), None);
    assert_eq!(parse_progress("9 objects: 40%"), None);
    assert_eq!(parse_progress("Receiving objects: 1000%"), None);
    assert_eq!(parse_progress(" Receiving objects: 40%"), None);
    let long = format!("{}: 10%", "p".repeat(200));
    assert_eq!(parse_progress(&long).unwrap().phase, "p".repeat(128));
}

#[test]
fn display_output_is_inert_bounded_and_free_of_credentials() {
    assert_eq!(
        display_output(b"  stdout line\n\n".as_slice(), " stderr line \n"),
        "stdout line\nstderr line"
    );
    assert_eq!(display_output("", "only stderr\n"), "only stderr");
    assert_eq!(display_output("", ""), "");
    assert_eq!(
        display_output(
            "",
            "Receiving:  10%\rReceiving: 100%\r\n\u{1b}[31mred\u{1b}[0m\u{1b}[K bell\u{7} null\u{0} tab\tkept\u{7f}"
        ),
        "Receiving:  10%\nReceiving: 100%\n\nred bell null tab\tkept"
    );
    assert_eq!(
        display_output("To https://user:secret@example.test/repo.git", "password=hunter2"),
        "To https://<redacted>@example.test/repo.git\npassword=<redacted>"
    );
    assert_eq!(display_output(b"bad \xff byte".as_slice(), ""), "bad \u{fffd} byte");

    let exact = "x".repeat(OUTPUT_DISPLAY_LIMIT);
    assert_eq!(display_output(&exact, ""), exact);
    let long = display_output("y".repeat(OUTPUT_DISPLAY_LIMIT + 10), "");
    assert_eq!(
        long,
        format!("{}\n… output truncated.", "y".repeat(OUTPUT_DISPLAY_LIMIT))
    );
    // The bound counts UTF-16 code units and never splits a character.
    let wide = display_output("😀".repeat(OUTPUT_DISPLAY_LIMIT / 2 + 1), "");
    assert_eq!(
        wide,
        format!("{}\n… output truncated.", "😀".repeat(OUTPUT_DISPLAY_LIMIT / 2))
    );
}

// --- how an operation is run ---

/// Answers every command with empty output and remembers how it was asked to run.
#[derive(Default)]
struct RecordingRunner {
    seen: Mutex<Vec<(Vec<String>, RunOptions)>>,
    stderr: &'static str,
}

#[async_trait]
impl GitRun for RecordingRunner {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        if let Some(on_stderr) = &options.on_stderr {
            on_stderr(self.stderr);
        }
        self.seen.lock().unwrap().push((args.to_vec(), options));
        Ok(CommandResult {
            stdout: Vec::new(),
            stderr: self.stderr.to_owned(),
            exit_code: 0,
        })
    }

    async fn version(&self) -> Result<GitVersion> {
        Ok(GitVersion {
            executable: "git".to_owned(),
            version: "0.0.0".to_owned(),
        })
    }
}

/// Fails every command the same way.
struct FailingRunner(fn() -> Error);

#[async_trait]
impl GitRun for FailingRunner {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, _args: &[String], _options: RunOptions) -> Result<CommandResult> {
        Err((self.0)())
    }

    async fn version(&self) -> Result<GitVersion> {
        Err((self.0)())
    }
}

fn fetch_plan() -> NetworkPlan {
    NetworkPlan {
        kind: OperationKind::Fetch,
        args: vec!["fetch".to_owned()],
        title: "Fetch".to_owned(),
        command: "git fetch".to_owned(),
    }
}

#[tokio::test]
async fn carries_a_silent_policy_through_background_network_execution_and_prompt_through_explicit_work() {
    let runner = Arc::new(RecordingRunner::default());
    let cwd = Path::new("/synthetic");
    run_operation(runner.clone(), fetch_plan(), cwd, AuthPolicy::Silent).await;
    run_operation(runner.clone(), fetch_plan(), cwd, AuthPolicy::Prompt).await;
    let seen = runner.seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .map(|(_, options)| options.authentication)
            .collect::<Vec<_>>(),
        [AuthPolicy::Silent, AuthPolicy::Prompt]
    );
    // Network work gets its own long bound and can be cancelled through the operation.
    let (args, options) = &seen[0];
    assert_eq!(args, &["fetch"]);
    assert_eq!(options.cwd, cwd);
    assert_eq!(options.timeout_ms, Some(600_000));
    assert_eq!(options.max_output_bytes, Some(8 * 1024 * 1024));
    assert!(options.cancel.is_some() && options.on_stderr.is_some());
}

#[tokio::test]
async fn reports_progress_lines_while_running_and_words_each_success() {
    let chatty = Arc::new(RecordingRunner {
        stderr: "Receiving objects: 100% (5/5), done.\nFrom /tmp/remote\n * [new branch] main -> origin/main\n",
        ..RecordingRunner::default()
    });
    let fetched = run_operation(
        chatty.clone(),
        fetch_plan(),
        Path::new("/synthetic"),
        AuthPolicy::Prompt,
    )
    .await;
    assert_eq!(fetched.status, OperationStatus::Succeeded);
    assert_eq!(fetched.message, "Fetched new changes.");
    assert_eq!(
        fetched.output,
        "Receiving objects: 100% (5/5), done.\nFrom /tmp/remote\n * [new branch] main -> origin/main"
    );
    assert_eq!(fetched.failure_reason, None);
    assert!(!fetched.can_force_with_lease);

    let message = |kind, args: &[&str], stderr: &'static str| {
        let plan = NetworkPlan {
            kind,
            args: args.iter().map(|argument| (*argument).to_owned()).collect(),
            title: String::new(),
            command: String::new(),
        };
        let result = CommandResult {
            stdout: Vec::new(),
            stderr: stderr.to_owned(),
            exit_code: 0,
        };
        success_message(&plan, &result)
    };
    assert_eq!(message(OperationKind::Fetch, &["fetch"], ""), "Already up to date.");
    assert_eq!(message(OperationKind::Fetch, &["fetch"], " \n"), "Already up to date.");
    assert_eq!(
        message(OperationKind::Push, &["push"], "Everything up-to-date\n"),
        "Everything is up to date."
    );
    assert_eq!(
        message(OperationKind::Pull, &["pull"], "Already up to date.\n"),
        "Already up to date."
    );
    assert_eq!(
        message(OperationKind::Pull, &["pull", "--ff-only"], "Updating 1..2"),
        "Fast-forwarded to the upstream branch."
    );
    assert_eq!(
        message(OperationKind::Pull, &["pull", "--rebase"], "Successfully rebased"),
        "Pulled changes with rebase."
    );
    assert_eq!(
        message(OperationKind::Pull, &["pull", "--no-rebase", "--ff"], "Merge made"),
        "Pulled remote changes."
    );
    assert_eq!(message(OperationKind::Push, &["push"], "To /tmp/remote"), "Pushed.");
    assert_eq!(
        message(OperationKind::DeleteRemoteBranch, &["push"], " - [deleted] topic"),
        "Deleted the branch on the remote."
    );
    assert_eq!(message(OperationKind::Clone, &["clone"], "Cloning into"), "Completed.");
}

#[tokio::test]
async fn reports_cancellation_timeouts_and_account_failures_without_git_output() {
    let run = |failure: fn() -> Error| {
        run_operation(
            Arc::new(FailingRunner(failure)),
            fetch_plan(),
            Path::new("/synthetic"),
            AuthPolicy::Prompt,
        )
    };
    let timed_out = run(|| crate::GitError::Timeout.into()).await;
    assert_eq!(timed_out.status, OperationStatus::Failed);
    assert_eq!(timed_out.failure_reason, Some(FailureReason::Timeout));
    assert_eq!(
        timed_out.message,
        "Git stopped responding. Refresh the repository to see what it had already done."
    );
    assert_eq!(timed_out.output, "");

    let cancelled = run(|| crate::GitError::Cancelled.into()).await;
    assert_eq!(cancelled.status, OperationStatus::Failed);
    assert_eq!(cancelled.failure_reason, Some(FailureReason::Cancelled));
    assert_eq!(cancelled.message, CANCELLED);

    let account = run(|| Error::expected(ErrorCode::HostingAuth, "Reconnect the GitHub account.")).await;
    assert_eq!(account.failure_reason, Some(FailureReason::Authentication));
    assert_eq!(account.message, "Reconnect the GitHub account.");
    assert_eq!(account.output, "");

    // Anything else is not a Git answer and is not dressed up as one. Its text is for the log.
    let unexpected = run(|| Error::internal("the runner broke")).await;
    assert_eq!(unexpected.status, OperationStatus::Failed);
    assert_eq!(unexpected.failure_reason, Some(FailureReason::Other));
    assert_eq!(unexpected.message, crate::error::INTERNAL_ERROR_MESSAGE);
    let other_expected = run(|| Error::unavailable("Git is busy.")).await;
    assert_eq!(other_expected.failure_reason, Some(FailureReason::Other));
    assert_eq!(other_expected.message, "Git is busy.");
}

// --- network operations against a local remote ---

#[tokio::test]
async fn pushes_a_branch_and_sets_its_upstream() {
    let context = Fixture::new().await;
    let pushed = context.network(push(&[("refs/heads/main", "main")], true, false)).await;

    assert_eq!(pushed.status, OperationStatus::Succeeded);
    assert_eq!(pushed.kind, OperationKind::Push);
    assert_eq!(pushed.failure_reason, None);
    assert_eq!(pushed.message, "Pushed.");
    assert_eq!(
        pushed.command,
        "git push --progress --no-follow-tags --set-upstream -- origin refs/heads/main:refs/heads/main"
    );
    assert_eq!(
        context.remote_git(&["rev-parse", "refs/heads/main"]).await,
        context.local.head().await
    );
    assert_eq!(
        context
            .local
            .git(&["rev-parse", "--abbrev-ref", "main@{upstream}"])
            .await,
        "origin/main"
    );

    // Nothing new to send is its own answer.
    let again = context
        .network(push(&[("refs/heads/main", "main")], false, false))
        .await;
    assert_eq!(again.status, OperationStatus::Succeeded);
    assert_eq!(again.message, "Everything is up to date.");
}

#[tokio::test]
async fn fetches_new_commits_from_the_remote_and_prunes_a_deleted_branch() {
    let context = Fixture::new().await;
    context.network(push(&[("refs/heads/main", "main")], true, false)).await;
    // A second clone commits on the remote, which is the change the fetch must bring back.
    let other = context.peer("other").await;
    context
        .peer_commit(&other, "file.txt", "remote change\n", "remote commit")
        .await;
    context
        .local
        .git_in(&other, &["push", "--quiet", "origin", "main:doomed"])
        .await;

    let fetched = context.network(fetch(Some("origin"), false, false)).await;
    assert_eq!(fetched.status, OperationStatus::Succeeded);
    assert_eq!(fetched.kind, OperationKind::Fetch);
    assert_eq!(fetched.message, "Fetched new changes.");
    assert_eq!(
        context
            .local
            .git(&["rev-parse", "refs/remotes/origin/doomed"])
            .await
            .len(),
        40
    );
    assert_eq!(
        context
            .local
            .git(&["rev-list", "--left-right", "--count", "main...origin/main"])
            .await,
        "0\t1"
    );

    context
        .local
        .git_in(&other, &["push", "--quiet", "origin", "--delete", "doomed"])
        .await;
    context.network(fetch(Some("origin"), true, false)).await;
    assert_eq!(
        context
            .local
            .git(&["for-each-ref", "--format=%(refname)", "refs/remotes/origin/doomed"])
            .await,
        ""
    );

    let unchanged = context.network(fetch(None, false, false)).await;
    assert_eq!(unchanged.status, OperationStatus::Succeeded);
    assert_eq!(unchanged.message, "Already up to date.");
}

#[tokio::test]
async fn fast_forwards_a_pull_and_refuses_one_that_would_need_a_merge() {
    let context = Fixture::new().await;
    context.network(push(&[("refs/heads/main", "main")], true, false)).await;
    let other = context.peer("other").await;
    context
        .peer_commit(&other, "remote.txt", "remote\n", "remote commit")
        .await;

    let pulled = context.network(pull(NetworkPullRequest::default())).await;
    assert_eq!(pulled.status, OperationStatus::Succeeded);
    assert_eq!(pulled.kind, OperationKind::Pull);
    assert_eq!(pulled.message, "Fast-forwarded to the upstream branch.");
    assert_eq!(context.local.git(&["log", "-1", "--format=%s"]).await, "remote commit");

    // Both sides now commit, so the next pull is no longer a fast-forward.
    context
        .peer_commit(&other, "remote.txt", "remote again\n", "second remote commit")
        .await;
    context.local.commit_file("local.txt", "local\n", "local commit").await;

    let refused = context.network(pull(NetworkPullRequest::default())).await;
    assert_eq!(refused.status, OperationStatus::Failed);
    assert_eq!(refused.failure_reason, Some(FailureReason::NotFastForward));
    assert!(!refused.can_force_with_lease);
    assert_eq!(context.local.git(&["log", "-1", "--format=%s"]).await, "local commit");
}

/// The three ways to pull, without and with the source named.
fn every_pull() -> Vec<NetworkPullRequest> {
    let mut requests = Vec::new();
    for named in [None, Some("origin")] {
        for rebase in [None, Some(false), Some(true)] {
            requests.push(NetworkPullRequest {
                remote: named.map(str::to_owned),
                branch: named.map(|_| "main".to_owned()),
                rebase,
                ..NetworkPullRequest::default()
            });
        }
    }
    requests
}

/// A repository on `main` without commits, whose upstream has `remote.txt` and `built`.
async fn unborn() -> Fixture {
    let context = Fixture::published().await;
    let peer = context.peer("peer").await;
    context.peer_commit(&peer, "built", "remote\n", "built").await;
    context.local.git(&["update-ref", "-d", "HEAD"]).await;
    context.local.git(&["rm", "--quiet", "--cached", "-r", "."]).await;
    for entry in std::fs::read_dir(&context.local.path).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != ".git" {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    context
}

#[tokio::test]
async fn a_branch_without_commits_takes_over_the_ones_of_its_upstream() {
    for request in every_pull() {
        let context = unborn().await;
        let tip = context.remote_git(&["rev-parse", "main"]).await;
        let pulled = run_pull_in(&context.local, context.cwd(), plan(&pull(request.clone()))).await;
        assert_eq!(pulled.status, OperationStatus::Succeeded, "{request:?}: {pulled:?}");
        assert_eq!(context.local.head().await, tip);
        assert_eq!(context.local.git(&["symbolic-ref", "HEAD"]).await, "refs/heads/main");
        assert_eq!(context.local.read("built"), "remote\n");
        assert_eq!(context.local.git(&["status", "--porcelain"]).await, "");
    }
}

/// Git refuses to replace an untracked file there, but not an ignored one.
#[tokio::test]
async fn a_branch_without_commits_keeps_the_files_in_the_way_of_a_pull() {
    for request in every_pull() {
        for ignored in [true, false] {
            let context = unborn().await;
            if ignored {
                context.local.ignore("built");
            }
            context.local.write("built", "mine\n");
            let refused = run_pull_in(&context.local, context.cwd(), plan(&pull(request.clone()))).await;
            assert_eq!(refused.status, OperationStatus::Failed, "{request:?}: {refused:?}");
            assert_eq!(refused.failure_reason, Some(FailureReason::LocalChanges));
            assert_eq!(
                refused.message,
                if ignored {
                    "Git ignores 'built' here, and the pull would overwrite it, so it was not started. Move or \
                     rename it first, then try again."
                } else {
                    "Local changes would be overwritten. Commit or stash them first."
                }
            );
            assert_eq!(context.local.read("built"), "mine\n");
            assert_eq!(context.local.git(&["for-each-ref", "refs/heads"]).await, "");
        }
    }
}

/// `git pull --ff` and `--ff-only` go before the setting `merge.ff`, and so do the steps.
#[tokio::test]
async fn a_pull_goes_before_the_setting_that_a_merge_reads() {
    for setting in ["false", "only"] {
        for request in every_pull() {
            let context = Fixture::published().await;
            context.local.git(&["config", "merge.ff", setting]).await;
            let peer = context.peer("peer").await;
            context.peer_commit(&peer, "one.txt", "one\n", "one").await;
            let tip = context.remote_git(&["rev-parse", "main"]).await;
            let pulled = run_pull_in(&context.local, context.cwd(), plan(&pull(request.clone()))).await;
            assert_eq!(pulled.status, OperationStatus::Succeeded, "{setting}: {pulled:?}");
            assert_eq!(context.local.head().await, tip, "{setting}: {request:?}");
        }
        let context = Fixture::published().await;
        context.local.git(&["config", "merge.ff", setting]).await;
        let peer = context.peer("peer").await;
        context.peer_commit(&peer, "one.txt", "one\n", "one").await;
        context.local.commit_file("local.txt", "local\n", "local").await;
        let request = NetworkPullRequest {
            rebase: Some(false),
            ..NetworkPullRequest::default()
        };
        let merged = run_pull_in(&context.local, context.cwd(), plan(&pull(request))).await;
        assert_eq!(merged.status, OperationStatus::Succeeded, "{setting}: {merged:?}");
        let parents = context.local.git(&["show", "-s", "--format=%P", "HEAD"]).await;
        assert_eq!(parents.split(' ').count(), 2);
    }
}

/// `git pull` merges all of them at once, and refuses the other two ways.
#[tokio::test]
async fn a_pull_of_two_upstream_branches_merges_both() {
    let context = Fixture::published().await;
    let peer = context.peer("peer").await;
    for branch in ["one", "two"] {
        context
            .local
            .git_in(&peer, &["checkout", "--quiet", "-b", branch, "origin/main"])
            .await;
        context.peer_commit(&peer, branch, "remote\n", branch).await;
    }
    let merges = "branch.main.merge";
    context.local.git(&["config", merges, "refs/heads/one"]).await;
    context.local.git(&["config", "--add", merges, "refs/heads/two"]).await;
    let before = context.local.head().await;
    for (rebase, message) in [
        (None, UPSTREAM_DIVERGED),
        (
            Some(true),
            "This branch has several upstream branches, so it cannot be rebased. Choose a remote and a branch to pull.",
        ),
    ] {
        let request = NetworkPullRequest {
            rebase,
            ..NetworkPullRequest::default()
        };
        let refused = run_pull_in(&context.local, context.cwd(), plan(&pull(request))).await;
        assert_eq!(refused.message, message, "{refused:?}");
        assert_eq!(context.local.head().await, before);
    }
    let request = NetworkPullRequest {
        rebase: Some(false),
        ..NetworkPullRequest::default()
    };
    let merged = run_pull_in(&context.local, context.cwd(), plan(&pull(request.clone()))).await;
    assert_eq!(merged.status, OperationStatus::Succeeded, "{merged:?}");
    let parents = context.local.git(&["show", "-s", "--format=%P", "HEAD"]).await;
    assert_eq!(
        parents,
        context
            .local
            .git(&["rev-parse", "origin/one", "origin/two"])
            .await
            .replace('\n', " ")
    );

    // Neither Git nor this can tell which of them a branch without commits starts from.
    context.local.git(&["switch", "--quiet", "--orphan", "empty"]).await;
    let merges = "branch.empty.merge";
    context.local.git(&["config", "branch.empty.remote", "origin"]).await;
    context.local.git(&["config", merges, "refs/heads/one"]).await;
    context.local.git(&["config", "--add", merges, "refs/heads/two"]).await;
    let refused = run_pull_in(&context.local, context.cwd(), plan(&pull(request))).await;
    assert_eq!(
        refused.message,
        "This branch has several upstream branches and no commits yet, so they cannot be merged. Choose a remote and \
         a branch to pull."
    );
}

/// Every worktree has a record of its own of what was fetched for it.
#[tokio::test]
async fn a_pull_in_a_linked_worktree_merges_what_was_fetched_there() {
    let context = Fixture::published().await;
    let peer = context.peer("peer").await;
    context
        .local
        .git_in(&peer, &["checkout", "--quiet", "-b", "topic"])
        .await;
    context.peer_commit(&peer, "topic.txt", "remote\n", "topic").await;
    let linked = context.local.sibling("linked");
    context.local.git(&["fetch", "--quiet", "origin", "topic"]).await;
    context
        .local
        .git(&["worktree", "add", "--quiet", "-b", "topic", text(&linked), "main"])
        .await;
    context
        .local
        .git(&["branch", "--quiet", "--set-upstream-to=origin/topic", "topic"])
        .await;
    // The main worktree fetched something else last.
    context.local.git(&["fetch", "--quiet", "origin", "main"]).await;
    let main = context.local.head().await;
    let pulled = run_pull_in(&context.local, &linked, plan(&pull(NetworkPullRequest::default()))).await;
    assert_eq!(pulled.status, OperationStatus::Succeeded, "{pulled:?}");
    assert_eq!(
        context.local.git_in(&linked, &["rev-parse", "HEAD"]).await,
        context.remote_git(&["rev-parse", "topic"]).await
    );
    assert_eq!(context.local.head().await, main);
}

/// Doing the merge of three again fails, and Git takes that back with a hard reset.
#[tokio::test]
async fn a_pull_that_merges_several_branches_again_keeps_an_edit_git_was_told_to_ignore() {
    let context = Fixture::new().await;
    let local = &context.local;
    local.commit_file("marked.txt", "committed\n", "marked").await;
    let base = local.commit_file("shared.txt", "base\n", "base").await;
    local
        .git(&["push", "--quiet", "--set-upstream", "origin", "main"])
        .await;
    for (branch, path) in [("one", "shared.txt"), ("two", "two.txt")] {
        local.git(&["checkout", "--quiet", "-b", branch, &base]).await;
        local.commit_file(path, &format!("{branch}\n"), branch).await;
    }
    local.git(&["checkout", "--quiet", "main"]).await;
    local.commit_file("shared.txt", "main\n", "main").await;
    let merge = [
        "commit-tree",
        "-m",
        "octopus",
        "-p",
        "HEAD",
        "-p",
        "one",
        "-p",
        "two",
        "HEAD^{tree}",
    ];
    let octopus = local.git(&merge).await;
    local.git(&["reset", "--quiet", "--hard", &octopus]).await;
    local.git(&["config", "rebase.rebaseMerges", "true"]).await;
    let peer = context.peer("peer").await;
    context.peer_commit(&peer, "remote.txt", "remote\n", "remote").await;
    local.git(&["update-index", "--assume-unchanged", "marked.txt"]).await;
    local.write("marked.txt", "mine\n");
    let request = NetworkPullRequest {
        rebase: Some(true),
        ..NetworkPullRequest::default()
    };
    let stopped = run_pull_in(local, context.cwd(), plan(&pull(request))).await;
    assert_eq!(stopped.status, OperationStatus::Failed, "{stopped:?}");
    assert!(local.path.join(".git/rebase-merge").exists(), "{stopped:?}");
    assert_eq!(local.read("marked.txt"), "mine\n");
}

#[tokio::test]
async fn rejects_a_diverged_push_without_overwriting_the_remote() {
    let context = Fixture::new().await;
    context.network(push(&[("refs/heads/main", "main")], true, false)).await;
    let other = context.peer("other").await;
    context
        .peer_commit(&other, "remote.txt", "remote\n", "remote commit")
        .await;
    context.local.commit_file("local.txt", "local\n", "local commit").await;
    let remote_tip = context.remote_git(&["rev-parse", "refs/heads/main"]).await;

    let rejected = context
        .network(push(&[("refs/heads/main", "main")], false, false))
        .await;
    assert_eq!(rejected.status, OperationStatus::Failed);
    assert_eq!(rejected.failure_reason, Some(FailureReason::NotFastForward));
    assert!(rejected.can_force_with_lease);
    assert!(!rejected.output.is_empty());
    // Nothing was overwritten: an ordinary push never falls back to a force.
    assert_eq!(context.remote_git(&["rev-parse", "refs/heads/main"]).await, remote_tip);
}

#[tokio::test]
async fn deletes_a_branch_on_the_remote_and_reports_a_missing_one_as_not_found() {
    let context = Fixture::new().await;
    context
        .network(push(
            &[("refs/heads/main", "main"), ("refs/heads/main", "temporary")],
            false,
            false,
        ))
        .await;
    assert_eq!(
        context.remote_git(&["rev-parse", "refs/heads/temporary"]).await.len(),
        40
    );

    let deleted = context.network(delete_remote_branch("temporary")).await;
    assert_eq!(deleted.status, OperationStatus::Succeeded);
    assert_eq!(deleted.kind, OperationKind::DeleteRemoteBranch);
    assert_eq!(deleted.message, "Deleted the branch on the remote.");
    assert_eq!(
        context
            .remote_git(&["for-each-ref", "--format=%(refname)", "refs/heads/temporary"])
            .await,
        ""
    );

    // Git answers a delete of a branch the remote no longer has with a warning, not an error.
    let repeated = context.network(delete_remote_branch("temporary")).await;
    assert_eq!(repeated.status, OperationStatus::Succeeded);
    assert!(repeated.output.contains("non-existent ref"), "{}", repeated.output);

    // A remote that does not exist at all is reported as such instead of being invented.
    let unknown_remote = context.network(fetch(Some("invented"), false, false)).await;
    assert_eq!(unknown_remote.status, OperationStatus::Failed);
    assert_eq!(unknown_remote.failure_reason, Some(FailureReason::NotFound));
}

#[tokio::test]
async fn reports_an_unreachable_remote_without_leaving_the_operation_running() {
    let context = Fixture::new().await;
    std::fs::remove_dir_all(&context.remote).unwrap();
    let failed = context.network(fetch(Some("origin"), false, false)).await;
    assert_eq!(failed.status, OperationStatus::Failed);
    assert!(failed.finished_at.is_some());
    assert!(!failed.output.is_empty());
    assert_eq!(failed.progress, None);
}

#[tokio::test]
async fn cancels_a_running_operation_and_reports_what_it_left_behind() {
    let context = Fixture::new().await;
    let slow = Arc::new(DelayedRunner {
        inner: context.runner(),
        matches: |args| args.first().is_some_and(|command| command == "fetch"),
        delay: Duration::from_millis(400),
    });
    let registry = OperationRegistry::default();
    let accepted = start_operation(
        &registry,
        slow,
        plan(&fetch(Some("origin"), false, false)),
        context.cwd().to_owned(),
        AuthPolicy::Prompt,
    );
    let requested = registry.cancel(OWNER, &accepted.id).unwrap();
    assert_eq!(requested.status, OperationStatus::Running);
    registry.settled().await;
    let cancelled = registry.get(&accepted.id).unwrap();
    assert_eq!(cancelled.status, OperationStatus::Cancelled);
    assert_eq!(cancelled.failure_reason, Some(FailureReason::Cancelled));
    assert!(cancelled.finished_at.is_some());
    sample("repositoryOperationSchema", &cancelled);
}

#[tokio::test]
async fn tests_a_connection_with_a_plan_of_another_kind() {
    let context = Fixture::published().await;
    let url = text(&context.remote).to_owned();
    let args = vec![
        "-c".to_owned(),
        "protocol.ext.allow=never".to_owned(),
        "ls-remote".to_owned(),
        "--symref".to_owned(),
        "--".to_owned(),
        url.clone(),
    ];
    let checked = context
        .run_plan(NetworkPlan {
            kind: OperationKind::Connection,
            args,
            title: "Test Connection".to_owned(),
            command: format!("git ls-remote --symref {url}"),
        })
        .await;
    assert_eq!(checked.status, OperationStatus::Succeeded);
    assert_eq!(checked.kind, OperationKind::Connection);
    assert_eq!(checked.message, "Completed.");
    assert!(checked.output.contains("refs/heads/main"));
}

#[tokio::test]
async fn pushes_all_tags_including_lightweight_and_unrelated_annotated_tags_only_when_asked() {
    let f = Fixture::published().await;
    f.local.git(&["tag", "lightweight"]).await;
    f.local
        .git(&["tag", "-a", "-m", "reachable", "annotated-at-base"])
        .await;
    f.local.git(&["checkout", "--quiet", "--orphan", "unrelated"]).await;
    f.local
        .git(&["commit", "--quiet", "--allow-empty", "-m", "unrelated"])
        .await;
    f.local.git(&["tag", "-a", "-m", "separate", "unrelated-tag"]).await;
    f.local.git(&["checkout", "--quiet", "main"]).await;
    f.local.git(&["branch", "publish"]).await;
    f.local.git(&["config", "push.followTags", "true"]).await;

    let publish = |tags| {
        let mut request = push_request(
            &[("refs/heads/publish", "different-name")],
            false,
            tags,
            PushForce::None,
            None,
        );
        request.targets[0].set_upstream = Some(false);
        RepositoryNetworkRequest::Push(request)
    };
    assert_eq!(f.network(publish(false)).await.status, OperationStatus::Succeeded);
    assert_eq!(f.remote_git(&["tag", "--list"]).await, "");

    let result = f.network(publish(true)).await;
    assert_eq!(result.status, OperationStatus::Succeeded);
    assert_eq!(
        f.remote_git(&["tag", "--list"]).await,
        "annotated-at-base\nlightweight\nunrelated-tag"
    );
    assert_eq!(
        f.remote_git(&["cat-file", "-t", "refs/tags/lightweight"]).await,
        "commit"
    );
    assert_eq!(
        f.remote_git(&["cat-file", "-t", "refs/tags/unrelated-tag"]).await,
        "tag"
    );
    assert_eq!(
        f.remote_git(&["rev-parse", "refs/heads/different-name"]).await,
        f.local.git(&["rev-parse", "publish"]).await
    );
    // Without "Set upstream" the push leaves the branch untracked.
    assert!(f
        .local
        .try_git(&["config", "--get", "branch.publish.remote"])
        .await
        .unwrap_err()
        .is_git_command());
}

#[tokio::test]
async fn reports_a_pull_from_a_deleted_remote_branch_as_not_found() {
    let f = Fixture::published().await;
    f.local.git(&["branch", "orphaned"]).await;
    f.local.git(&["push", "--quiet", "-u", "origin", "orphaned"]).await;
    f.local
        .git(&["push", "--quiet", "origin", "--delete", "orphaned"])
        .await;
    assert_eq!(
        f.network(fetch(Some("origin"), true, false)).await.status,
        OperationStatus::Succeeded
    );
    let pulled = f
        .network(pull(NetworkPullRequest {
            prune: true,
            remote: Some("origin".to_owned()),
            branch: Some("orphaned".to_owned()),
            into: Some("refs/heads/main".to_owned()),
            expected_head: Some(f.local.head().await),
            ..NetworkPullRequest::default()
        }))
        .await;
    assert_eq!(pulled.status, OperationStatus::Failed);
    assert_eq!(pulled.failure_reason, Some(FailureReason::NotFound));
    assert!(pulled.message.contains("tracking"), "{}", pulled.message);
}

#[cfg(unix)]
mod receiver {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn alive(pid: i32) -> bool {
        rustix::process::Pid::from_raw(pid).is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
    }

    /// A push is cancelled while a hook of the receiving repository holds it open. The whole
    /// process tree ends, and the record says cancelled whatever the remote had already done.
    async fn cancels_an_accepting_receiver(hook_name: &str) {
        let f = Fixture::published().await;
        let before = f.remote_git(&["rev-parse", "main"]).await;
        f.local
            .git(&["commit", "--quiet", "--allow-empty", "-m", "to push"])
            .await;
        let hooks = f.remote.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join(hook_name);
        std::fs::write(
            &hook,
            "#!/bin/sh\necho $$ > receiver.pid\necho 'P05 accepting receiver waiting' >&2\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();

        let registry = OperationRegistry::default();
        let accepted = start_operation(
            &registry,
            f.runner(),
            plan(&push(&[("refs/heads/main", "main")], false, false)),
            f.cwd().to_owned(),
            AuthPolicy::Prompt,
        );
        eventually("the receiving hook to report", || {
            registry
                .get(&accepted.id)
                .is_some_and(|operation| operation.output.contains("P05 accepting receiver"))
        })
        .await;
        let requested = registry.cancel(OWNER, &accepted.id).unwrap();
        assert_eq!(requested.status, OperationStatus::Running);
        assert_eq!(requested.cancel_requested, Some(true));
        registry.settled().await;
        let finished = registry.get(&accepted.id).unwrap();
        assert_eq!(finished.status, OperationStatus::Cancelled);
        assert_eq!(finished.failure_reason, Some(FailureReason::Cancelled));
        sample("repositoryOperationSchema", &finished);
        let expected = if hook_name == "pre-receive" {
            before
        } else {
            f.local.head().await
        };
        assert_eq!(f.remote_git(&["rev-parse", "main"]).await, expected);
        let pid: i32 = std::fs::read_to_string(f.remote.join("receiver.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        eventually("the receiving hook to exit", || !alive(pid)).await;
    }

    #[tokio::test]
    async fn cancels_an_accepting_receiver_at_pre_receive_and_reports_the_actual_remote_state() {
        cancels_an_accepting_receiver("pre-receive").await;
    }

    #[tokio::test]
    async fn cancels_an_accepting_receiver_at_post_receive_and_reports_the_actual_remote_state() {
        cancels_an_accepting_receiver("post-receive").await;
    }
}

#[cfg(target_os = "linux")]
mod ssh_agent {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    use super::*;
    use crate::process::find_program;
    use crate::testing::{temporary_directory, test_runner};

    async fn tool(name: &str) -> Option<PathBuf> {
        if let Some(found) = find_program(name).await {
            return Some(found);
        }
        // The daemon is often installed outside an unprivileged user's search path.
        ["/usr/sbin", "/sbin"]
            .iter()
            .map(|directory| Path::new(directory).join(name))
            .find(|candidate| candidate.is_file())
    }

    fn quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    async fn succeed(command: &mut Command) -> String {
        let output = command.stdin(Stdio::null()).output().await.expect("the tool starts");
        assert!(
            output.status.success(),
            "{command:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[tokio::test]
    async fn uses_a_real_ssh_agent_and_encrypted_key_for_git_against_an_isolated_loopback_sshd() {
        let mut tools = std::collections::HashMap::new();
        for name in ["ssh", "ssh-keygen", "ssh-agent", "ssh-add", "sshd", "id"] {
            match tool(name).await {
                Some(path) => tools.insert(name, path),
                None => {
                    eprintln!("skipped: {name} is not installed");
                    return;
                }
            };
        }
        let directory = temporary_directory("workbench-ssh-");
        let root = directory.path();
        let runner = test_runner();
        let git = |args: &[&str], cwd: &Path| {
            let args: Vec<String> = args.iter().map(|argument| (*argument).to_owned()).collect();
            let runner = runner.clone();
            let cwd = cwd.to_owned();
            async move {
                match runner.run(&args, RunOptions::new(&cwd)).await {
                    Ok(result) => result.text().trim().to_owned(),
                    Err(error) => panic!(
                        "git {args:?} failed: {}",
                        error
                            .git_command()
                            .map_or_else(|| error.to_string(), |command| command.stderr.clone())
                    ),
                }
            }
        };

        // Every key, known host, authorized-key file and agent belongs only to this fixture.
        let host_key = root.join("host");
        let key = root.join("identity");
        let known_hosts = root.join("known-hosts");
        let socket = root.join("agent.socket");
        let marker = root.join("prompted");
        let helper = root.join("askpass");
        // A synthetic native-helper stand-in; it never reads a real credential or opens a window.
        std::fs::write(
            &helper,
            "#!/bin/sh\nif [ -n \"$GIT_WORKBENCH_ASKPASS_TEST_MARKER\" ]; then printf 'invoked\\n' > \"$GIT_WORKBENCH_ASKPASS_TEST_MARKER\"; fi\ncase \"$1\" in Username*) printf 'fixture-user\\n' ;; *) printf 'fixture-password\\n' ;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        succeed(Command::new(&tools["ssh-keygen"]).args(["-q", "-t", "ed25519", "-N", "", "-f", text(&host_key)]))
            .await;
        succeed(Command::new(&tools["ssh-keygen"]).args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "fixture-password",
            "-f",
            text(&key),
        ]))
        .await;
        let mut agent = Command::new(&tools["ssh-agent"])
            .args(["-D", "-a", text(&socket)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let ssh_add = |args: &[&str]| {
            let mut command = Command::new(&tools["ssh-add"]);
            command
                .args(args)
                .env("SSH_AUTH_SOCK", &socket)
                .env("SSH_ASKPASS", &helper)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("GIT_WORKBENCH_ASKPASS_TEST_MARKER", &marker)
                .stdin(Stdio::null());
            command
        };
        let mut ready = false;
        for _ in 0..200 {
            // An agent without identities answers 1; one that cannot be reached answers 2.
            let status = ssh_add(&["-l"]).output().await.unwrap().status;
            if matches!(status.code(), Some(0 | 1)) {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready, "the SSH agent did not start");
        succeed(&mut ssh_add(&[text(&key)])).await;
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "invoked\n");

        let port = {
            let reservation = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            reservation.local_addr().unwrap().port()
        };
        let public = std::fs::read_to_string(host_key.with_extension("pub")).unwrap();
        let host = public.split(' ').take(2).collect::<Vec<_>>().join(" ");
        std::fs::write(&known_hosts, format!("[127.0.0.1]:{port} {host}\n")).unwrap();
        let user = succeed(Command::new(&tools["id"]).arg("-un")).await.trim().to_owned();
        // No installed daemon, account, home-directory file or system configuration is changed.
        let mut server = Command::new(&tools["sshd"])
            .args([
                "-D",
                "-e",
                "-f",
                "/dev/null",
                "-p",
                &port.to_string(),
                "-h",
                text(&host_key),
            ])
            .args(["-o", "ListenAddress=127.0.0.1"])
            .args([
                "-o",
                &format!("AuthorizedKeysFile={}", text(&key.with_extension("pub"))),
            ])
            .args(["-o", "StrictModes=no"])
            .args(["-o", "UsePAM=no"])
            .args(["-o", "PasswordAuthentication=no"])
            .args(["-o", "KbdInteractiveAuthentication=no"])
            .args(["-o", &format!("PidFile={}", text(&root.join("sshd.pid")))])
            .args(["-o", &format!("AllowUsers={user}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&log);
        let stderr = server.stderr.take().unwrap();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        eventually("the SSH server to listen", || {
            log.lock().unwrap().contains("Server listening")
        })
        .await;

        let bare = root.join("hub.git");
        let seed = root.join("seed");
        let checkout = root.join("checkout");
        git(&["init", "--bare", "-b", "main", text(&bare)], root).await;
        git(&["init", "-b", "main", text(&seed)], root).await;
        git(&["config", "user.name", "SSH Fixture"], &seed).await;
        git(&["config", "user.email", "ssh@example.invalid"], &seed).await;
        git(&["commit", "--allow-empty", "-m", "base"], &seed).await;
        git(&["push", text(&bare), "main"], &seed).await;
        let ssh_command = format!(
            "{} -F /dev/null -oIdentityFile=none -oBatchMode=yes -oStrictHostKeyChecking=yes -oUserKnownHostsFile={}",
            quote(text(&tools["ssh"])),
            quote(text(&known_hosts))
        );
        let network = |args: &[&str], cwd: &Path| {
            let args: Vec<String> = args.iter().map(|argument| (*argument).to_owned()).collect();
            let options = RunOptions::new(cwd)
                .authentication(AuthPolicy::Silent)
                .env("SSH_AUTH_SOCK", &socket)
                .env("GIT_SSH_COMMAND", &ssh_command);
            let runner = runner.clone();
            async move { runner.run(&args, options).await }
        };
        let described = |result: Result<CommandResult>| match result {
            Ok(result) => result,
            Err(error) => panic!(
                "{}\n{}",
                error
                    .git_command()
                    .map_or_else(|| error.to_string(), |command| command.stderr.clone()),
                log.lock().unwrap()
            ),
        };
        let url = format!("ssh://{user}@127.0.0.1:{port}{}", text(&bare));
        described(network(&["clone", &url, text(&checkout)], root).await);
        git(&["commit", "--allow-empty", "-m", "remote advance"], &seed).await;
        git(&["push", text(&bare), "main"], &seed).await;
        described(network(&["fetch", "origin"], &checkout).await);
        described(network(&["pull", "--ff-only"], &checkout).await);
        git(&["config", "user.name", "SSH Fixture"], &checkout).await;
        git(&["config", "user.email", "ssh@example.invalid"], &checkout).await;
        git(&["commit", "--allow-empty", "-m", "pushed with agent"], &checkout).await;
        described(network(&["push", "origin", "main"], &checkout).await);
        assert_eq!(
            git(&["rev-parse", "main"], &bare).await,
            git(&["rev-parse", "HEAD"], &checkout).await
        );
        assert!(!std::fs::read_to_string(checkout.join(".git/config"))
            .unwrap()
            .contains("fixture-password"));
        succeed(&mut ssh_add(&["-D"])).await;
        let failure = network(&["fetch", "origin"], &checkout).await.unwrap_err();
        let command = failure.git_command().expect("Git reports the refused key itself");
        assert_eq!(
            classify_network_failure(OperationKind::Fetch, &command.stderr).reason,
            FailureReason::Authentication
        );

        let _ = server.kill().await;
        let _ = agent.kill().await;
    }
}

// --- request validation ---

fn parse(value: serde_json::Value) -> std::result::Result<RepositoryNetworkRequestEnvelope, serde_json::Error> {
    serde_json::from_value(value)
}

fn accepted(value: serde_json::Value) -> bool {
    parse(value).is_ok_and(|request| request.validate().is_ok())
}

#[test]
fn validates_and_reads_network_operation_requests() {
    let id = format!("repo-{}", "5".repeat(64));
    let request = json!({
        "id": id,
        "request": {
            "kind": "push",
            "remote": "origin",
            "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main" }],
            "setUpstream": true,
            "force": "none",
            "tags": false,
        },
    });
    let parsed = parse(request.clone()).unwrap();
    assert!(parsed.validate().is_ok());
    assert_eq!(
        parsed.request,
        push(&[("refs/heads/main", "main")], true, false),
        "the renderer's payload reads as the planned request"
    );
    assert_eq!(sample("repositoryNetworkRequestEnvelopeSchema", &parsed), request);

    let with = |change: fn(&mut serde_json::Value)| {
        let mut changed = request.clone();
        change(&mut changed["request"]);
        changed
    };
    // A remote name that Git would read as an option never crosses IPC.
    assert!(!accepted(with(|push| push["remote"] = json!("--upload-pack=sh"))));
    assert!(!accepted(with(|push| push["targets"] = json!([]))));
    assert!(!accepted(with(|push| push["force"] = json!("always"))));
    assert!(!accepted(with(|push| push["remote"] = json!("my remote"))));
    assert!(!accepted(with(|push| push["extra"] = json!(true))));
    assert!(!accepted(with(|push| push["previewToken"] = json!("not-a-token"))));
    assert!(!accepted(with(|push| push["previewToken"] = json!(null))));
    assert!(!accepted(with(
        |push| push["targets"][0]["remoteBranch"] = json!("-delete")
    )));
    assert!(!accepted(with(|push| push["targets"][0]["fullName"] = json!(""))));
    assert!(!accepted(with(|push| push["targets"][0]["setUpstream"] = json!(null))));
    assert!(!accepted(with(
        |push| push["targets"][0]["refspec"] = json!("+refs/*:refs/*")
    )));
    assert!(!accepted(with(|push| {
        let target = push["targets"][0].clone();
        push["targets"] = json!(vec![target; 51]);
    })));
    assert!(accepted(with(|push| {
        let target = push["targets"][0].clone();
        push["targets"] = json!(vec![target; 50]);
    })));
    assert!(accepted(with(|push| {
        push["force"] = json!("with-lease");
        push["previewToken"] = json!("12345678-1234-4234-8234-123456789abc");
        push["targets"][0]["setUpstream"] = json!(true);
    })));
    // The renderer's UUID check wants a version and a variant, not just the shape.
    assert!(!accepted(with(
        |push| push["previewToken"] = json!("12345678-1234-0234-8234-123456789abc")
    )));
    assert!(!accepted(with(
        |push| push["previewToken"] = json!("12345678-1234-4234-7234-123456789abc")
    )));
    assert!(accepted(with(
        |push| push["previewToken"] = json!("00000000-0000-0000-0000-000000000000")
    )));

    let mut wrong_id = request.clone();
    wrong_id["id"] = json!("repo");
    assert!(!accepted(wrong_id));
}

#[test]
fn validates_every_kind_of_network_request() {
    let id = format!("repo-{}", "5".repeat(64));
    let envelope = |request: serde_json::Value| json!({ "id": id, "request": request });
    let ok = |request: serde_json::Value| accepted(envelope(request));

    assert!(ok(
        json!({ "kind": "fetch", "remote": null, "prune": false, "tags": true })
    ));
    assert!(ok(
        json!({ "kind": "fetch", "remote": "origin", "prune": true, "tags": false })
    ));
    // `remote` is nullable, not optional: leaving it out is not a request to fetch everything.
    assert!(!ok(json!({ "kind": "fetch", "prune": false, "tags": true })));
    assert!(!ok(
        json!({ "kind": "fetch", "remote": "-all", "prune": false, "tags": true })
    ));
    assert!(!ok(
        json!({ "kind": "fetch", "remote": "bad\u{7}name", "prune": false, "tags": true })
    ));
    assert!(!ok(
        json!({ "kind": "fetch", "remote": null, "prune": 1, "tags": true })
    ));
    assert!(!ok(
        json!({ "kind": "fetch", "remote": null, "prune": false, "tags": true, "depth": 1 })
    ));

    assert!(ok(json!({ "kind": "pull", "prune": false })));
    let snapshot = "d".repeat(64);
    assert!(ok(json!({
        "kind": "pull",
        "prune": true,
        "remote": "origin",
        "branch": "feature/one",
        "into": "refs/heads/main",
        "expectedHead": "a".repeat(40),
        "snapshot": snapshot,
        "rebase": false,
        "autostash": true,
        "changesSnapshot": snapshot,
    })));
    assert!(!ok(json!({ "kind": "pull" })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "remote": null })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "branch": "-b" })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "into": "main" })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "expectedHead": "HEAD" })));
    assert!(!ok(
        json!({ "kind": "pull", "prune": false, "snapshot": "A".repeat(64) })
    ));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "changesSnapshot": "abc" })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "rebase": "true" })));
    assert!(!ok(json!({ "kind": "pull", "prune": false, "strategy": "ours" })));

    assert!(ok(
        json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": snapshot })
    ));
    assert!(!ok(
        json!({ "kind": "fast-forward", "fullName": "refs/tags/v1", "snapshot": snapshot })
    ));
    assert!(!ok(
        json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": "x" })
    ));
    assert!(!ok(json!({ "kind": "fast-forward", "fullName": "refs/heads/main" })));
    assert!(!ok(json!({
        "kind": "fast-forward",
        "fullName": format!("refs/heads/{}", "n".repeat(32_768)),
        "snapshot": snapshot,
    })));

    assert!(ok(
        json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "topic" })
    ));
    assert!(!ok(
        json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "" })
    ));
    assert!(!ok(
        json!({ "kind": "delete-remote-branch", "remote": "o rigin", "remoteBranch": "topic" })
    ));
    assert!(!ok(
        json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "n".repeat(256) })
    ));

    assert!(!ok(json!({ "kind": "clone", "url": "https://example.test/repo.git" })));
    assert!(!ok(json!({ "remote": null, "prune": false, "tags": true })));
}

#[test]
fn requests_serialize_as_the_contract_spells_them() {
    let pulled = pull(NetworkPullRequest {
        prune: true,
        remote: Some("origin".to_owned()),
        branch: Some("topic".to_owned()),
        into: Some("refs/heads/main".to_owned()),
        expected_head: Some("a".repeat(40)),
        snapshot: Some("b".repeat(64)),
        rebase: Some(true),
        autostash: Some(false),
        changes_snapshot: Some("c".repeat(64)),
    });
    assert_eq!(
        sample("repositoryNetworkRequestSchema", &pulled),
        json!({
            "kind": "pull",
            "prune": true,
            "remote": "origin",
            "branch": "topic",
            "into": "refs/heads/main",
            "expectedHead": "a".repeat(40),
            "snapshot": "b".repeat(64),
            "rebase": true,
            "autostash": false,
            "changesSnapshot": "c".repeat(64),
        })
    );
    assert_eq!(
        sample("repositoryNetworkRequestSchema", &pull(NetworkPullRequest::default())),
        json!({ "kind": "pull", "prune": false }),
        "an optional field is absent, not null"
    );
    assert_eq!(
        sample("repositoryNetworkRequestSchema", &fetch(None, true, false)),
        json!({ "kind": "fetch", "remote": null, "prune": true, "tags": false })
    );
    sample("repositoryNetworkRequestSchema", &fetch(Some("origin"), false, true));
    assert_eq!(
        sample(
            "repositoryNetworkRequestSchema",
            &RepositoryNetworkRequest::FastForward(NetworkFastForwardRequest {
                full_name: "refs/heads/main".to_owned(),
                snapshot: "b".repeat(64),
            })
        ),
        json!({ "kind": "fast-forward", "fullName": "refs/heads/main", "snapshot": "b".repeat(64) })
    );
    let mut forced = push_request(
        &[("refs/heads/main", "main")],
        false,
        true,
        PushForce::WithLease,
        Some("12345678-1234-4234-8234-123456789abc"),
    );
    forced.targets[0].set_upstream = Some(true);
    sample("repositoryPushTargetSchema", &forced.targets[0]);
    assert_eq!(
        sample(
            "repositoryNetworkRequestSchema",
            &RepositoryNetworkRequest::Push(forced)
        ),
        json!({
            "kind": "push",
            "remote": "origin",
            "targets": [{ "fullName": "refs/heads/main", "remoteBranch": "main", "setUpstream": true }],
            "setUpstream": false,
            "force": "with-lease",
            "tags": true,
            "previewToken": "12345678-1234-4234-8234-123456789abc",
        })
    );
    assert_eq!(
        sample("repositoryNetworkRequestSchema", &delete_remote_branch("topic")),
        json!({ "kind": "delete-remote-branch", "remote": "origin", "remoteBranch": "topic" })
    );
}
