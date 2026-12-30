//! What a listing reports, how large it may get, and what its snapshot covers.

use std::fmt::Write as _;

use super::*;
use crate::repositories::network::fixtures::{fetch, push, Fixture};
use crate::repositories::pending_operation::RepositoryCommitPendingOperation;

const OLD_LIMIT: usize = 8 * 1024 * 1024;

fn branch<'a>(context: &'a RepositoryReferenceContext, name: &str) -> &'a RepositoryBranch {
    context
        .branches
        .iter()
        .find(|branch| branch.name == name)
        .unwrap_or_else(|| panic!("no branch {name}"))
}

#[tokio::test]
async fn lists_branches_tags_remotes_and_working_tree_state() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    repository.git(&["tag", "v1"]).await;
    repository.git(&["tag", "--annotate", "-m", "release", "v2"]).await;
    repository.write("untracked.txt", "new\n");

    let current = context(&repository).await;
    let names: Vec<&str> = current.branches.iter().map(|branch| branch.name.as_str()).collect();
    assert_eq!(names, ["feature", "main"]);
    assert!(branch(&current, "main").is_head);
    assert!(branch(&current, "main").merged);
    assert!(!branch(&current, "feature").merged);
    let tags: Vec<(&str, bool)> = current
        .tags
        .iter()
        .map(|tag| (tag.name.as_str(), tag.annotated))
        .collect();
    assert_eq!(tags, [("v1", false), ("v2", true)]);
    let head = repository.head().await;
    assert_eq!(current.tags[1].target, head);
    assert_eq!(current.tags[1].message, "release\n");
    assert_eq!(current.tags[1].object_id, repository.git(&["rev-parse", "v2"]).await);
    assert_eq!(current.tags[0].object_id, head);
    assert_eq!((&current.tags[0].tagger, &current.tags[0].tagged_at), (&None, &None));
    assert_eq!(
        current.tags[0].message, "",
        "a lightweight tag does not show its commit's message"
    );
    assert_eq!(current.untracked_count, 1);
    assert!(!current.dirty);
    assert_eq!(current.pending_operation, None);
    assert!(!current.truncated);
}

#[tokio::test]
async fn an_unborn_repository_has_an_empty_listing() {
    let repository = TempRepo::init().await;
    let current = context(&repository).await;
    assert_eq!(current.head.state, crate::dto::HeadState::Unborn);
    assert!(current.branches.is_empty() && current.tags.is_empty() && current.remotes.is_empty());
}

#[tokio::test]
async fn marks_a_branch_whose_upstream_was_deleted_as_gone() {
    let fixture = Fixture::published().await;
    assert!(!context(&fixture.local).await.branches[0].upstream_gone);

    fixture
        .local
        .git(&["update-ref", "-d", "refs/remotes/origin/main"])
        .await;
    let stale = context(&fixture.local).await;
    let main = branch(&stale, "main");
    assert_eq!(main.upstream.as_deref(), Some("origin/main"));
    assert!(main.upstream_gone);
    assert_eq!((main.ahead, main.behind), (None, None));
}

#[tokio::test]
async fn a_pruned_upstream_reads_as_gone() {
    let fixture = Fixture::published().await;
    fixture.local.git(&["branch", "orphaned"]).await;
    fixture
        .local
        .git(&["push", "--quiet", "-u", "origin", "orphaned"])
        .await;
    fixture.remote_git(&["update-ref", "-d", "refs/heads/orphaned"]).await;
    fixture.network(fetch(Some("origin"), true, false)).await;
    assert!(branch(&context(&fixture.local).await, "orphaned").upstream_gone);
}

#[tokio::test]
async fn reports_the_linked_worktree_that_has_a_branch_checked_out() {
    let repository = TempRepo::with_commit().await;
    add_branch_commit(&repository, "feature", "feature\n").await;
    let linked = repository.sibling("linked");
    repository
        .git(&["worktree", "add", "--quiet", text(&linked), "feature"])
        .await;

    let current = context(&repository).await;
    assert_eq!(
        branch(&current, "feature").worktree_path.as_deref(),
        Some(text(&linked))
    );
    assert_eq!(branch(&current, "main").worktree_path, None);

    // Seen from the linked worktree, `feature` is its own and `main` belongs to the other.
    let input = ReferenceContextInput {
        git_dir: repository.git_dir().join("worktrees/linked"),
        ..input_at(&*repository.runner, &linked).await
    };
    let other = read_reference_context(&*repository.runner, &input, ReferencePurpose::Display)
        .await
        .unwrap();
    assert_eq!(branch(&other, "feature").worktree_path, None);
    assert_eq!(
        branch(&other, "main").worktree_path.as_deref(),
        Some(text(&repository.path))
    );
}

#[tokio::test]
async fn excludes_the_symbolic_remote_head_from_the_upstream_choices() {
    let fixture = Fixture::published().await;
    fixture
        .local
        .git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"])
        .await;
    let current = context(&fixture.local).await;
    assert_eq!(current.remote_branches, ["origin/main"]);
    assert_eq!(current.remotes, ["origin"]);
}

#[tokio::test]
async fn recognizes_local_upstreams_and_externally_changed_references() {
    let repository = TempRepo::with_commit().await;
    repository.git(&["branch", "topic"]).await;
    repository.git(&["branch", "--set-upstream-to=main", "topic"]).await;
    let before = context(&repository).await;
    let topic = branch(&before, "topic");
    assert!(!topic.upstream_gone);
    assert_eq!(topic.upstream_full_name.as_deref(), Some("refs/heads/main"));
    assert_eq!(topic.upstream_remote.as_deref(), Some("."));
    assert_eq!(topic.upstream_branch.as_deref(), Some("main"));

    repository.git(&["checkout", "--quiet", "topic"]).await;
    let switched = context(&repository).await;
    assert_ne!(switched.snapshot, before.snapshot);
    repository.git(&["branch", "external"]).await;
    assert_ne!(context(&repository).await.snapshot, switched.snapshot);
}

#[tokio::test]
async fn uses_the_exact_upstream_remote_when_remote_names_share_a_prefix() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    // New Git rejects adding overlapping names; older or external configuration can contain them.
    local
        .git(&["config", "remote.origin/team.url", text(&fixture.remote)])
        .await;
    local
        .git(&[
            "config",
            "remote.origin/team.fetch",
            "+refs/heads/*:refs/remotes/origin/team/*",
        ])
        .await;
    local
        .git(&["update-ref", "refs/remotes/origin/team/main", "HEAD"])
        .await;
    local.git(&["config", "branch.main.remote", "origin/team"]).await;
    local.git(&["config", "branch.main.merge", "refs/heads/main"]).await;
    let current = context(local).await;
    let head = current.branches.iter().find(|branch| branch.is_head).unwrap();
    assert_eq!(head.upstream_remote.as_deref(), Some("origin/team"));
    assert_eq!(head.upstream_branch.as_deref(), Some("main"));
    assert!(!head.upstream_gone);
}

#[tokio::test]
async fn reports_the_tracking_counts_after_a_push_a_commit_and_a_fetch() {
    let fixture = Fixture::new().await;
    fixture.network(push(&[("refs/heads/main", "main")], true, false)).await;
    let level = context(&fixture.local).await;
    assert_eq!(level.branches[0].upstream.as_deref(), Some("origin/main"));
    assert_eq!((level.branches[0].ahead, level.branches[0].behind), (Some(0), Some(0)));

    let peer = fixture.peer("peer").await;
    fixture
        .peer_commit(&peer, "peer.txt", "remote change\n", "remote commit")
        .await;
    fixture.network(fetch(Some("origin"), false, false)).await;
    let behind = context(&fixture.local).await;
    assert_eq!(
        (behind.branches[0].ahead, behind.branches[0].behind),
        (Some(0), Some(1))
    );
    assert_eq!(
        behind.snapshot, level.snapshot,
        "a background fetch keeps dialogs valid"
    );

    fixture.local.commit_file("file.txt", "two\n", "second").await;
    let diverged = context(&fixture.local).await;
    assert_eq!(
        (diverged.branches[0].ahead, diverged.branches[0].behind),
        (Some(1), Some(1))
    );
    assert!(!diverged.branches[0].upstream_gone);

    // Checkout validation reads identities only, and agrees on the snapshot.
    let checkout = read_with(&*fixture.local.runner, fixture.cwd(), ReferencePurpose::Checkout).await;
    assert_eq!(checkout.snapshot, diverged.snapshot);
    assert_eq!(
        (checkout.branches[0].ahead, checkout.branches[0].behind),
        (Some(0), Some(0))
    );
    assert!(!checkout.branches[0].merged);
}

#[test]
fn parses_gits_tracking_summary() {
    for (track, has_upstream, expected) in [
        (None, false, (None, None)),
        (Some("ahead 1"), false, (None, None)),
        (Some("gone"), true, (None, None)),
        (None, true, (Some(0), Some(0))),
        (Some("ahead 3"), true, (Some(3), Some(0))),
        (Some("behind 12"), true, (Some(0), Some(12))),
        (Some("ahead 1, behind 2"), true, (Some(1), Some(2))),
        (Some("unexpected"), true, (Some(0), Some(0))),
        (Some("ahead 5x"), true, (Some(0), Some(0))),
    ] {
        assert_eq!(parse_tracking(track, has_upstream), expected, "{track:?}");
    }
}

#[tokio::test]
async fn reads_a_pending_merge_and_its_conflicts() {
    let repository = TempRepo::with_commit().await;
    add_conflicting_branch(&repository).await;
    repository.commit_file("file.txt", "main content\n", "main").await;
    assert!(repository.try_git(&["merge", "other"]).await.is_err());
    let current = context(&repository).await;
    assert_eq!(current.pending_operation, Some(RepositoryCommitPendingOperation::Merge));
    assert_eq!(current.conflicted_count, 1);
    assert!(current.dirty);
}

#[tokio::test]
async fn malformed_records_are_refused() {
    let repository = TempRepo::with_commit().await;
    for listing in ["refs/heads/main\0not-an-id\0\n", "\0\0\n", "refs/heads/main\n"] {
        let runner = RecordingRunner::intercepting(&repository, move |args| {
            (args[0] == "for-each-ref" && args[1].contains("%(objectname)")).then(|| {
                Ok(CommandResult {
                    stdout: listing.as_bytes().to_vec(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
        });
        let input = input_at(&runner, &repository.path).await;
        let error = read_reference_context(&runner, &input, ReferencePurpose::Display)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Git returned an invalid reference record.");
    }
}

#[tokio::test]
async fn reads_each_namespace_with_only_the_fields_it_needs() {
    let repository = TempRepo::with_commit().await;
    let runner = RecordingRunner::new(&repository);
    let input = input_at(&runner, &repository.path).await;
    for purpose in [ReferencePurpose::Display, ReferencePurpose::Checkout] {
        runner.clear();
        read_reference_context(&runner, &input, purpose).await.unwrap();
        let calls = runner.calls();
        let listing = |namespace: &str| {
            let mut matching = calls
                .iter()
                .filter(|call| call.args[0] == "for-each-ref" && !call.args.iter().any(|arg| arg.contains("--merged")))
                .filter(|call| call.args[2..] == [namespace]);
            let format = matching.next().expect("one read of the namespace").args[1].clone();
            assert!(matching.next().is_none());
            format
        };
        let (branches, tags, remotes) = (listing("refs/heads"), listing("refs/tags"), listing("refs/remotes"));
        // These make Git open every listed object.
        for format in [&branches, &remotes] {
            for field in ["objecttype", "%(*", "tagger", "contents"] {
                assert!(!format.contains(field), "{format}");
            }
        }
        assert_eq!(remotes, "--format=%(refname)%00%(symref)");
        let display = purpose == ReferencePurpose::Display;
        assert_eq!(branches.contains("track"), display);
        assert_eq!(tags.contains("contents") && tags.contains("tagger"), display);
        let merged = calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg.contains("--merged")));
        assert_eq!(merged, display, "a checkout needs no merge ancestry either");
        for call in calls
            .iter()
            .filter(|call| ["for-each-ref", "remote", "worktree"].contains(&call.args[0].as_str()))
        {
            assert_eq!(
                (call.max_output_bytes, call.timeout_ms),
                (Some(OLD_LIMIT), Some(15_000)),
                "{:?}",
                call.args
            );
        }
    }
}

/// Answers the separate reads from one pass over every namespace that asks for every field, so a
/// field that means something else when it is read on its own shows up as a different context.
async fn single_pass_runner(repository: &TempRepo, purpose: ReferencePurpose) -> RecordingRunner {
    let shown = |field: &'static str| {
        if purpose == ReferencePurpose::Display {
            field
        } else {
            ""
        }
    };
    let format = [
        "%(refname)",
        "%(objectname)",
        "%(objecttype)",
        "%(*objectname)",
        "%(upstream)",
        "%(upstream:short)",
        shown("%(upstream:track,nobracket)"),
        "%(HEAD)",
        "%(upstream:remotename)",
        "%(upstream:remoteref)",
        "%(symref)",
        shown("%(taggername) %(taggeremail)"),
        shown("%(taggerdate:iso-strict)"),
        shown("%(if:equals=tag)%(objecttype)%(then)%(contents)%(end)"),
        "",
    ]
    .join("%00");
    let args = crate::git_args![
        "for-each-ref",
        format!("--format={format}"),
        "refs/heads",
        "refs/tags",
        "refs/remotes"
    ];
    let listing = repository
        .runner
        .run(&args, RunOptions::new(&repository.path))
        .await
        .unwrap()
        .text();
    let records: Vec<Vec<String>> = listing
        .split("\0\n")
        .filter(|record| !record.is_empty())
        .map(|record| record.split('\0').map(str::to_owned).collect())
        .collect();
    RecordingRunner::intercepting(repository, move |args| {
        if args[0] != "for-each-ref" || args.iter().any(|arg| arg.contains("--merged")) {
            return None;
        }
        let (fields, terminator): (&[usize], &str) = match args[2].as_str() {
            "refs/heads" => (&[0, 1, 4, 5, 6, 7, 8, 9], "\n"),
            "refs/tags" => (&[0, 1, 2, 3, 11, 12, 13], "\0\n"),
            _ => (&[0, 10], "\n"),
        };
        let output: String = records
            .iter()
            .filter(|record| record[0].starts_with(&format!("{}/", args[2])))
            .map(|record| {
                let selected: Vec<&str> = fields.iter().map(|index| record[*index].as_str()).collect();
                selected.join("\0") + terminator
            })
            .collect();
        Some(Ok(CommandResult {
            stdout: output.into_bytes(),
            stderr: String::new(),
            exit_code: 0,
        }))
    })
}

#[tokio::test]
async fn separate_reads_report_what_a_single_pass_over_every_field_reports() {
    let fixture = Fixture::published().await;
    let local = &fixture.local;
    let first = local.head().await;
    for name in ["gone", "level", "behind", "plain"] {
        local.git(&["branch", name]).await;
    }
    for name in ["gone", "level"] {
        local.git(&["push", "--quiet", "-u", "origin", name]).await;
    }
    local.git(&["update-ref", "-d", "refs/remotes/origin/gone"]).await;
    let head = local.commit_file("file.txt", "two\n", "second").await;
    local.git(&["branch", "--set-upstream-to=main", "behind"]).await;
    add_branch_commit(local, "unmerged", "work\n").await;
    local
        .git(&["symbolic-ref", "refs/heads/alias", "refs/heads/plain"])
        .await;
    local
        .git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"])
        .await;
    local.git(&["tag", "light", &first]).await;
    let message = "Subject\n\nBody with\n\nblank lines and ünïcode";
    local.git(&["tag", "-a", "-m", message, "annotated"]).await;
    local.git(&["tag", "-a", "-m", "outer", "nested", "annotated"]).await;
    local
        .git(&["tag", "-a", "-m", "outermost", "nested-twice", "nested"])
        .await;
    local.git(&["tag", "tree", "HEAD^{tree}"]).await;
    local
        .git(&["tag", "-a", "-m", "blob", "annotated-blob", "HEAD:file.txt"])
        .await;

    for packed in [false, true] {
        if packed {
            local.git(&["pack-refs", "--all"]).await;
        }
        for purpose in [ReferencePurpose::Display, ReferencePurpose::Checkout] {
            let single_pass = single_pass_runner(local, purpose).await;
            let expected = read_with(&single_pass, &local.path, purpose).await;
            let current = read_with(&*local.runner, &local.path, purpose).await;
            assert_eq!(current, expected, "packed: {packed}, {purpose:?}");
            assert_eq!(current.branches.len(), 7);
            assert_eq!(current.tags.len(), 6);
            assert_eq!(current.remote_branches, ["origin/level", "origin/main"]);
        }
    }
    let display = context(local).await;
    assert!(branch(&display, "gone").upstream_gone);
    assert_eq!(
        (branch(&display, "main").ahead, branch(&display, "main").behind),
        (Some(1), Some(0))
    );
    assert_eq!(branch(&display, "behind").behind, Some(1));
    let tag = |name: &str| display.tags.iter().find(|tag| tag.name == name).unwrap();
    assert_eq!(
        (tag("light").target.as_str(), tag("light").annotated),
        (first.as_str(), false)
    );
    assert_eq!(tag("annotated").target, head);
    assert_eq!(tag("annotated").message, format!("{message}\n"));
}

async fn listing_size(repository: &TempRepo, format: &str, namespace: &str) -> usize {
    let args = crate::git_args!["for-each-ref", format!("--format={format}"), namespace];
    let options = RunOptions::new(&repository.path).max_output_bytes(256 * 1024 * 1024);
    repository.runner.run(&args, options).await.unwrap().stdout.len()
}

/// Tags and remote-tracking branches that stay below 8 MiB each and exceed it together.
#[tokio::test]
async fn lists_annotated_tags_and_branches_beyond_eight_mebibytes_together() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    // One annotated tag has a 7 KiB message, as a release announcement does.
    let body = "A line of the release announcement, forty-nine bytes\n".repeat(140);
    let mut import = String::new();
    for index in 0..1_000 {
        let message = format!("Release {index}\n\n{body}");
        write!(
            import,
            "tag release-{index:04}\nfrom {head}\ntagger Test Author <author@example.test> 1700000000 +0000\ndata {}\n{message}\n",
            message.len()
        )
        .unwrap();
    }
    let options = RunOptions::new(&repository.path).stdin(import);
    let import_args = crate::git_args!["fast-import", "--quiet"];
    repository.runner.run(&import_args, options).await.unwrap();
    // In one file, as after a clone. Windows has no file for each reference with a name like that.
    let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
    for index in 0..4_000 {
        let name = "long-branch-name-".repeat(10);
        writeln!(packed, "{head} refs/remotes/origin/team/{index:04}/{name}").unwrap();
    }
    let file = repository.git_dir().join("packed-refs");
    assert!(!file.exists());
    std::fs::write(file, packed).unwrap();

    let tags = listing_size(&repository, "%(refname)%00%(contents)%00", "refs/tags").await;
    let remotes = listing_size(&repository, "%(refname)%00%(objectname)%00", "refs/remotes").await;
    assert!(tags < OLD_LIMIT && remotes < OLD_LIMIT, "{tags} and {remotes} bytes");
    assert!(tags + remotes > OLD_LIMIT, "{tags} and {remotes} bytes");

    let current = context(&repository).await;
    assert_eq!((current.tags.len(), current.remote_branches.len()), (1_000, 4_000));
    assert_eq!(current.tags[999].message, format!("Release 999\n\n{body}"));
    assert!(!current.truncated);
    // The dialogs and every checkout read the same listing.
    let created = apply(
        &repository,
        json!({
            "kind": "create-branch", "name": "topic", "checkout": true, "tracking": "auto",
            "startPoint": { "kind": "reference", "fullName": "refs/tags/release-0999" }
        }),
    )
    .await;
    assert_eq!(assert_applied(&created).name.as_deref(), Some("topic"));
}

/// A remote-tracking branch is listed by name only. Names that fit 8 MiB must not fail, although one
/// listing that gave every reference the same fields would exceed three times that budget.
#[tokio::test]
#[ignore = "lists 320,000 references, a few seconds"]
async fn lists_remote_branches_whose_names_alone_nearly_fill_eight_mebibytes() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
    for index in 0..320_000 {
        writeln!(packed, "{head} refs/remotes/o/{index:06}").unwrap();
    }
    repository.write(".git/packed-refs", packed);
    let names = listing_size(&repository, "%(refname)%00%(symref)", "refs/remotes").await;
    assert!(names < OLD_LIMIT, "{names} bytes");
    let shared = listing_size(
        &repository,
        "%(refname)%00%(objectname)%00%(objecttype)%00%00%00%00%00%(HEAD)%00%00%00%(symref)%00 %00%00%00",
        "refs/remotes",
    )
    .await;
    assert!(
        shared > 3 * OLD_LIMIT,
        "{shared} bytes exceed even the sum of three budgets"
    );

    let current = context(&repository).await;
    assert_eq!(current.remote_branches.len(), 5_000);
    assert_eq!(current.remote_branches[0], "o/000000");
    assert!(current.truncated);
}
