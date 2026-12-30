//! Hostile names, the exact command lines, and the request contract.

use super::*;
use crate::repositories::network::fixtures::Fixture;
use RepositoryReferenceFailureReason as Reason;

/// Names Git must refuse, whatever reaches the service.
const REFUSED_NAMES: [&str; 27] = [
    "-topic",
    "--force",
    "-",
    "a..b",
    "..",
    "../escape",
    "a@{1}",
    "a.lock",
    "dir.lock/a",
    ".hidden",
    "a/.hidden",
    "a.",
    "/a",
    "a/",
    "a//b",
    "a b",
    "a~1",
    "a^",
    "a:b",
    "a?",
    "a*",
    "a[b",
    "a\\b",
    "a\nb",
    "a\tb",
    "a\u{7f}b",
    "a\0b",
];

#[tokio::test]
async fn refuses_hostile_names_for_every_action_that_creates_one() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    let commit = local.head().await;
    let before = state(local).await;
    let start_point = RepositoryReferenceStartPoint::Commit { commit_id: commit };
    let runner = RecordingRunner::new(local);
    let mut input = request(
        &runner,
        &local.path,
        json!({ "kind": "checkout-branch", "fullName": "refs/heads/topic" }),
    )
    .await;
    for name in REFUSED_NAMES.into_iter().chain([""]) {
        let name = name.to_owned();
        for (action, noun) in [
            (
                RepositoryReferenceAction::CreateBranch {
                    local_changes: None,
                    changes_snapshot: None,
                    name: name.clone(),
                    start_point: start_point.clone(),
                    checkout: true,
                    tracking: RepositoryReferenceTracking::Auto,
                },
                "branch",
            ),
            (
                RepositoryReferenceAction::RenameBranch {
                    full_name: "refs/heads/topic".into(),
                    name: name.clone(),
                },
                "branch",
            ),
            (
                RepositoryReferenceAction::CheckoutRemoteBranch {
                    local_changes: None,
                    changes_snapshot: None,
                    full_name: "refs/remotes/origin/main".into(),
                    name: name.clone(),
                },
                "branch",
            ),
            (
                RepositoryReferenceAction::CreateTag {
                    signing: None,
                    name: name.clone(),
                    start_point: start_point.clone(),
                    message: String::new(),
                    push_remote: None,
                },
                "tag",
            ),
        ] {
            input.action = action;
            let result = apply_input(&runner, &input).await;
            let (message, _) = assert_blocked(&result, Reason::InvalidName, false);
            assert_eq!(message, format!("Git does not accept '{name}' as a {noun} name."));
        }
    }
    assert_eq!(runner.mutations(), []);
    assert!(
        runner
            .calls()
            .iter()
            .filter(|call| call.args[0] == "check-ref-format")
            .all(|call| call.args.len() == 2 && call.args[1].starts_with("refs/")),
        "a name never stands alone on the command line"
    );
    assert_eq!(state(local).await, before);
}

/// `git checkout --no-guess -f --` would discard local changes and report success.
#[tokio::test]
async fn never_passes_an_existing_name_that_reads_as_an_option_to_git() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["update-ref", "refs/heads/-f", "HEAD"]).await;
    local.git(&["update-ref", "refs/tags/-f", "HEAD"]).await;
    local.git(&["config", "branch.-f.remote", "origin"]).await;
    local.git(&["config", "branch.-f.merge", "refs/heads/main"]).await;
    local.write("file.txt", "stashed\n");
    local.git(&["stash", "push", "--quiet", "-m", "saved before"]).await;
    local.write("file.txt", "staged\n");
    local.git(&["add", "file.txt"]).await;
    local.write("file.txt", "staged\nunstaged\n");
    local.write("untracked.txt", "untracked\n");
    let before = state(local).await;
    let runner = RecordingRunner::new(local);

    let branch = "refs/heads/-f";
    let rename = "'-f' begins with a dash, so Git could read it as an option. Rename the branch with Git first: git branch -m -- <old name> <new name>.";
    let delete = "'-f' begins with a dash, so Git could read it as an option. Delete the tag with Git instead: git tag -d -- <name>.";
    for (value, expected) in [
        (json!({ "kind": "checkout-branch", "fullName": branch }), rename),
        (
            json!({ "kind": "delete-branch", "fullName": branch, "force": false }),
            rename,
        ),
        (
            json!({ "kind": "delete-branch", "fullName": branch, "force": true, "deleteUpstream": true }),
            rename,
        ),
        (
            json!({ "kind": "rename-branch", "fullName": branch, "name": "fine" }),
            rename,
        ),
        (
            json!({ "kind": "set-upstream", "fullName": branch, "upstream": "origin/main" }),
            rename,
        ),
        (
            json!({ "kind": "set-upstream", "fullName": branch, "upstream": null }),
            rename,
        ),
        (json!({ "kind": "delete-tag", "fullName": "refs/tags/-f" }), delete),
        (
            json!({ "kind": "delete-tag", "fullName": "refs/tags/-f", "remoteNames": ["origin"] }),
            delete,
        ),
    ] {
        let input = request(&runner, &local.path, value).await;
        let result = apply_input(&runner, &input).await;
        let (message, _) = assert_blocked(&result, Reason::InvalidName, false);
        assert_eq!(message, expected);
        assert_eq!(state(local).await, before);
        assert_eq!(local.read("file.txt"), "staged\nunstaged\n");
        assert_eq!(local.read("untracked.txt"), "untracked\n");
    }
    assert_eq!(runner.mutations(), []);
    assert!(runner
        .calls()
        .iter()
        .all(|call| !call.args.iter().any(|arg| arg == "-f")));
    assert_eq!(
        fixture.remote_git(&["branch", "--format=%(refname)"]).await,
        "refs/heads/main"
    );
}

/// Deleting a selection separates the names from the options, so it can remove such a name.
#[tokio::test]
async fn batch_deletion_addresses_names_that_begin_with_a_dash() {
    let repository = TempRepo::with_commit().await;
    for name in ["-f", "--force", "keep"] {
        repository
            .git(&["update-ref", &format!("refs/heads/{name}"), "HEAD"])
            .await;
        repository
            .git(&["update-ref", &format!("refs/tags/{name}"), "HEAD"])
            .await;
    }
    repository.write("file.txt", "local edit\n");
    let before = state(&repository).await;
    let runner = RecordingRunner::new(&repository);
    for (namespace, command) in [("heads", "branch"), ("tags", "tag")] {
        let names = [format!("refs/{namespace}/-f"), format!("refs/{namespace}/--force")];
        let value = json!({ "kind": "delete-references", "fullNames": names, "force": false });
        let input = request(&runner, &repository.path, value).await;
        runner.clear();
        assert_applied(&apply_input(&runner, &input).await);
        assert_eq!(runner.mutations()[0].args, [command, "-d", "--", "-f", "--force"]);
    }
    let references = repository.git(&["for-each-ref", "--format=%(refname)"]).await;
    assert_eq!(references, "refs/heads/keep\nrefs/heads/main\nrefs/tags/keep");
    let after = state(&repository).await;
    assert_eq!((after.symbolic_head, after.index), (before.symbolic_head, before.index));
    assert_eq!((after.status, after.unstaged), (before.status, before.unstaged));
    assert_eq!(repository.read("file.txt"), "local edit\n");
}

#[tokio::test]
async fn accepts_unusual_names_git_allows() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    for name in [
        "feature/ünï",
        "a@b",
        "@",
        "x{y}",
        "a-",
        "$(touch x)",
        "'quoted'",
        "a;b",
        "日本語",
    ] {
        let create = |kind: &str| {
            let mut value =
                json!({ "kind": kind, "name": name, "startPoint": { "kind": "commit", "commitId": commit } });
            if kind == "create-branch" {
                value["checkout"] = json!(false);
                value["tracking"] = json!("auto");
            } else {
                value["message"] = json!("");
            }
            value
        };
        // `git branch` keeps the bare name `@` for HEAD; as a tag it is allowed.
        if name != "@" && !name.contains(' ') {
            assert_applied(&apply(&repository, create("create-branch")).await);
        }
        if !name.contains(' ') {
            assert_applied(&apply(&repository, create("create-tag")).await);
        }
    }
}

#[tokio::test]
async fn a_long_name_or_path_keeps_the_message_within_the_contract() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    let mut input = request(
        &*repository.runner,
        &repository.path,
        json!({
            "kind": "create-tag", "name": "x", "message": "",
            "startPoint": { "kind": "commit", "commitId": commit }
        }),
    )
    .await;
    if let RepositoryReferenceAction::CreateTag { name, .. } = &mut input.action {
        *name = format!("{} ", "ü".repeat(600));
    }
    let result = apply_input(&*repository.runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::InvalidName, false);
    assert_eq!(crate::text::utf16_len(message), 512);
    assert!(message.ends_with("ü…"));
}

/// The command lines are the boundary to Git: option order and separators are part of behaviour.
#[tokio::test]
async fn every_action_runs_its_exact_command() {
    const READ: u64 = 15_000;
    const WRITE: u64 = 120_000;
    const NETWORK: u64 = 600_000;
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    local.git(&["branch", "topic"]).await;
    local.git(&["branch", "second"]).await;
    local.git(&["tag", "v1"]).await;
    local.git(&["push", "--quiet", "-u", "origin", "topic:mapped"]).await;
    let id = local.head().await;
    let commit = json!({ "kind": "commit", "commitId": id });
    let remote = json!({ "kind": "reference", "fullName": "refs/remotes/origin/main" });
    // Every changing command is answered without running it, so the cases share one repository.
    let runner = RecordingRunner::intercepting(local, |args| {
        let index = crate::git::runner::git_command_index(args);
        ["branch", "tag", "checkout", "push", "update-ref"]
            .contains(&args[index].as_str())
            .then(|| {
                Ok(CommandResult {
                    stdout: Vec::new(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
    });
    let tag = |signing: &str| {
        json!({
            "kind": "create-tag", "name": "n", "message": " a\r\nb\rc \n", "signing": signing,
            "startPoint": commit, "pushRemote": "origin"
        })
    };
    let create = |start: &Value, checkout: bool, tracking: &str| {
        json!({
            "kind": "create-branch", "name": "n", "startPoint": start, "checkout": checkout, "tracking": tracking
        })
    };
    let push_n = "push --progress --porcelain --no-follow-tags -- origin refs/tags/n:refs/tags/n";
    let cases: Vec<(Value, Vec<(String, u64)>)> = vec![
        (create(&commit, false, "auto"), vec![(format!("branch n {id}"), READ)]),
        (
            create(&remote, false, "track"),
            vec![("branch --track n refs/remotes/origin/main".into(), READ)],
        ),
        (
            create(&remote, true, "no-track"),
            vec![("checkout --no-overwrite-ignore -b n --no-track refs/remotes/origin/main --".into(), WRITE)],
        ),
        (
            json!({ "kind": "rename-branch", "fullName": "refs/heads/topic", "name": "n" }),
            vec![("branch --move topic n".into(), READ)],
        ),
        (
            json!({ "kind": "delete-branch", "fullName": "refs/heads/topic", "force": false }),
            vec![("branch --delete topic".into(), READ)],
        ),
        (
            json!({ "kind": "delete-branch", "fullName": "refs/heads/topic", "force": true, "deleteUpstream": true }),
            vec![
                (
                    format!("push --progress --porcelain --no-follow-tags --force-with-lease=refs/heads/mapped:{id} -- origin :refs/heads/mapped"),
                    NETWORK,
                ),
                ("update-ref --no-deref --stdin -z".into(), READ),
            ],
        ),
        (
            json!({ "kind": "delete-references", "fullNames": ["refs/heads/topic", "refs/heads/second"], "force": false }),
            vec![("branch -d -- topic second".into(), READ)],
        ),
        (
            json!({ "kind": "delete-references", "fullNames": ["refs/heads/topic"], "force": true }),
            vec![("update-ref --no-deref --stdin -z".into(), READ)],
        ),
        (
            json!({ "kind": "delete-references", "fullNames": ["refs/tags/v1"], "force": true }),
            vec![("tag -d -- v1".into(), READ)],
        ),
        (
            json!({ "kind": "set-upstream", "fullName": "refs/heads/topic", "upstream": "origin/main" }),
            vec![("branch --set-upstream-to=refs/remotes/origin/main topic".into(), READ)],
        ),
        (
            json!({ "kind": "set-upstream", "fullName": "refs/heads/topic", "upstream": null }),
            vec![("branch --unset-upstream topic".into(), READ)],
        ),
        (
            json!({ "kind": "checkout-branch", "fullName": "refs/heads/topic" }),
            vec![("checkout --no-overwrite-ignore --no-guess topic --".into(), WRITE)],
        ),
        (
            json!({ "kind": "checkout-remote-branch", "fullName": "refs/remotes/origin/main", "name": "n" }),
            vec![("checkout --no-overwrite-ignore -b n --track refs/remotes/origin/main --".into(), WRITE)],
        ),
        (
            json!({ "kind": "checkout-commit", "commitId": id }),
            vec![(format!("checkout --no-overwrite-ignore --detach {id} --"), WRITE)],
        ),
        (
            tag("gpg"),
            vec![
                (
                    format!("-c gpg.format=openpgp tag --annotate --sign --cleanup=whitespace --file=- n {id}"),
                    WRITE,
                ),
                (push_n.into(), NETWORK),
            ],
        ),
        (
            tag("unsigned"),
            vec![
                (
                    format!("tag --annotate --no-sign --cleanup=whitespace --file=- n {id}"),
                    WRITE,
                ),
                (push_n.into(), NETWORK),
            ],
        ),
        (
            tag("inherit"),
            vec![
                (format!("tag --annotate --cleanup=whitespace --file=- n {id}"), WRITE),
                (push_n.into(), NETWORK),
            ],
        ),
        (
            json!({ "kind": "delete-tag", "fullName": "refs/tags/v1", "remoteNames": ["origin"] }),
            vec![
                (
                    format!(
                        "push --progress --porcelain --no-follow-tags --force-with-lease=refs/tags/v1:{id} \
                         -- origin :refs/tags/v1"
                    ),
                    NETWORK,
                ),
                ("tag --delete v1".into(), READ),
            ],
        ),
        (
            json!({ "kind": "push-tag", "fullName": "refs/tags/v1", "remote": "origin" }),
            vec![(
                "push --progress --porcelain --no-follow-tags -- origin refs/tags/v1:refs/tags/v1".into(),
                NETWORK,
            )],
        ),
    ];
    for (value, expected) in cases {
        let input = request(&runner, &local.path, value.clone()).await;
        runner.clear();
        assert_applied(&apply_input(&runner, &input).await);
        let calls = runner.mutations();
        let ran: Vec<(String, u64)> = calls
            .iter()
            .map(|call| (call.args.join(" "), call.timeout_ms.unwrap()))
            .collect();
        assert_eq!(ran, expected, "{value}");
        for call in calls {
            let pushes = call.args[0] == "push";
            let policy = if pushes { AuthPolicy::Prompt } else { AuthPolicy::Silent };
            assert_eq!(call.authentication, policy, "{:?}", call.args);
            assert_eq!(call.max_output_bytes, Some(1024 * 1024));
            // What is deleted goes with the commit it was reviewed at.
            if call.args[0] == "update-ref" {
                let topic = input.context.head.commit.as_deref();
                let commands = format!("delete refs/heads/topic\0{}\0", topic.unwrap());
                assert_eq!(call.stdin, Some(commands));
                continue;
            }
            let creates_tag = call.args.iter().any(|argument| argument == "--annotate");
            assert_eq!(call.stdin.as_deref(), creates_tag.then_some("a\nb\nc\n"));
        }
    }
}

fn parsed(value: Value) -> Option<RepositoryReferenceActionRequest> {
    let request: RepositoryReferenceActionRequest = serde_json::from_value(value).ok()?;
    request.validate().ok()?;
    Some(request)
}

fn envelope(action: Value) -> Value {
    json!({ "id": repository_id(), "action": action, "snapshot": "a".repeat(64) })
}

#[test]
fn requests_accept_what_the_contract_accepts() {
    let commit = json!({ "kind": "commit", "commitId": "a".repeat(40) });
    for action in [
        json!({
            "kind": "create-branch", "localChanges": "stash", "changesSnapshot": "b".repeat(64), "name": "topic",
            "startPoint": commit, "checkout": true, "tracking": "no-track"
        }),
        json!({ "kind": "checkout-commit", "commitId": "a".repeat(64), "localChanges": "discard" }),
        json!({ "kind": "set-upstream", "fullName": "refs/heads/main", "upstream": null }),
        json!({ "kind": "delete-tag", "fullName": "refs/tags/v1", "remoteNames": [] }),
        json!({ "kind": "create-tag", "name": "n".repeat(255), "startPoint": commit, "message": "x".repeat(65_536) }),
    ] {
        let request = parsed(envelope(action.clone())).unwrap_or_else(|| panic!("refused {action}"));
        let value = sample("repositoryReferenceActionRequestSchema", &request);
        assert_eq!(value, envelope(action));
    }
}

#[test]
fn requests_refuse_what_the_contract_refuses() {
    let commit = json!({ "kind": "commit", "commitId": "a".repeat(40) });
    let create = |name: &str| {
        json!({
            "kind": "create-branch", "name": name, "startPoint": commit, "checkout": false, "tracking": "auto"
        })
    };
    assert!(parsed(envelope(create("topic"))).is_some());
    let with = |mut value: Value, key: &str, field: Value| {
        value[key] = field;
        value
    };
    let checkout = json!({ "kind": "checkout-branch", "fullName": "refs/heads/main" });
    let tag = json!({ "kind": "create-tag", "name": "v1", "startPoint": commit, "message": "" });
    for action in [
        create("--force"),
        create(""),
        create("a\nb"),
        create(&"n".repeat(256)),
        with(
            create("topic"),
            "startPoint",
            json!({ "kind": "commit", "commitId": "HEAD" }),
        ),
        with(
            create("topic"),
            "startPoint",
            json!({ "kind": "reference", "fullName": "" }),
        ),
        with(create("topic"), "tracking", json!("sometimes")),
        with(create("topic"), "force", json!(true)),
        json!({ "kind": "reset-branch", "fullName": "refs/heads/main" }),
        json!({ "kind": "set-upstream", "fullName": "refs/heads/main" }),
        json!({ "kind": "set-upstream", "fullName": "refs/heads/main", "upstream": "" }),
        json!({ "kind": "delete-references", "fullNames": [], "force": false }),
        json!({ "kind": "delete-references", "fullNames": vec!["refs/heads/a"; 101], "force": false }),
        json!({ "kind": "delete-references", "fullNames": [""], "force": false }),
        json!({ "kind": "delete-branch", "fullName": "refs/heads/a", "force": false, "deleteUpstream": null }),
        json!({ "kind": "delete-branch", "fullName": "x".repeat(32_769), "force": false }),
        json!({ "kind": "checkout-commit", "commitId": "abc1234" }),
        with(checkout.clone(), "localChanges", json!("drop")),
        with(checkout.clone(), "localChanges", Value::Null),
        with(checkout, "changesSnapshot", json!("short")),
        with(tag.clone(), "message", json!("x".repeat(65_537))),
        with(tag.clone(), "pushRemote", json!("")),
        with(tag, "signing", json!("ssh")),
        json!({ "kind": "delete-tag", "fullName": "refs/tags/v1", "remoteNames": [""] }),
        json!({ "kind": "push-tag", "fullName": "refs/tags/v1", "remote": "" }),
    ] {
        assert!(parsed(envelope(action.clone())).is_none(), "accepted {action}");
    }
    assert!(parsed(with(envelope(create("topic")), "snapshot", json!("stale"))).is_none());
    assert!(parsed(with(envelope(create("topic")), "id", json!("not-a-repository"))).is_none());
}

#[test]
fn an_action_states_its_local_changes_policy() {
    let policy = |value: Value| {
        let action = action(value);
        (
            action.checks_out(),
            action.local_changes(),
            action.changes_snapshot().map(str::len),
        )
    };
    let commit = json!({ "kind": "commit", "commitId": "a".repeat(40) });
    assert_eq!(
        policy(json!({ "kind": "checkout-branch", "fullName": "refs/heads/a" })),
        (true, RepositoryLocalChangesPolicy::Keep, None)
    );
    assert_eq!(
        policy(json!({
            "kind": "checkout-commit", "commitId": "a".repeat(40), "localChanges": "discard",
            "changesSnapshot": "c".repeat(64)
        })),
        (true, RepositoryLocalChangesPolicy::Discard, Some(64))
    );
    // A policy without a checkout is reported as sent; refusing the combination is the caller's.
    assert_eq!(
        policy(json!({
            "kind": "create-branch", "name": "n", "startPoint": commit, "checkout": false, "tracking": "auto",
            "localChanges": "stash"
        })),
        (false, RepositoryLocalChangesPolicy::Stash, None)
    );
    assert_eq!(
        policy(json!({ "kind": "delete-tag", "fullName": "refs/tags/a" })),
        (false, RepositoryLocalChangesPolicy::Keep, None)
    );
}
