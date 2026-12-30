use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;

use super::super::person::EPOCH;
use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitVersion};
use crate::repositories::stash::fixtures::many_stashes;
use crate::testing::contract::sample;
use crate::testing::TempRepo;

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

async fn read_head(repository: &TempRepo) -> RepositoryHead {
    let line = |result: Result<CommandResult>| result.ok().map(|output| output.line());
    RepositoryHead::from_parts(
        line(
            repository
                .try_git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                .await,
        ),
        line(
            repository
                .try_git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
                .await,
        ),
    )
}

async fn input(repository: &TempRepo, offset: usize, limit: usize) -> ReadHistoryInput {
    ReadHistoryInput::new(
        repository_id(),
        &repository.path,
        read_head(repository).await,
        offset,
        limit,
    )
}

async fn read(repository: &TempRepo, input: ReadHistoryInput) -> RepositoryHistoryPage {
    let page = read_repository_history(&*repository.runner, input).await.unwrap();
    sample("repositoryHistoryPageSchema", &page);
    page
}

async fn page(repository: &TempRepo, offset: usize, limit: usize) -> RepositoryHistoryPage {
    read(repository, input(repository, offset, limit).await).await
}

fn ids(page: &RepositoryHistoryPage) -> Vec<&str> {
    page.commits.iter().map(|commit| commit.id.as_str()).collect()
}

fn reference<'a>(page: &'a RepositoryHistoryPage, full_name: &str) -> &'a RepositoryHistoryReference {
    page.references
        .iter()
        .find(|reference| reference.full_name == full_name)
        .unwrap_or_else(|| panic!("{full_name} is listed"))
}

async fn commit_as(
    repository: &TempRepo,
    subject: &str,
    body: &str,
    (name, email): (&str, &str),
    date: &str,
) -> String {
    repository.git(&["add", "--", "."]).await;
    let mut args = git_args![
        "-c",
        format!("user.name={name}"),
        "-c",
        format!("user.email={email}"),
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        subject,
    ];
    if !body.is_empty() {
        args.extend(git_args!["-m", body]);
    }
    run_dated(repository, &args, date).await;
    repository.head().await
}

async fn run_dated(repository: &TempRepo, args: &[String], date: &str) -> String {
    let date = format!("{date}T12:00:00+00:00");
    let options = RunOptions::new(&repository.path)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date);
    repository.runner.run(args, options).await.unwrap().line()
}

/// Stores a commit object with exactly these bytes, however malformed.
async fn raw_commit(repository: &TempRepo, content: &[u8]) -> String {
    repository
        .runner
        .run(
            &git_args!["hash-object", "-t", "commit", "-w", "--stdin", "--literally"],
            RunOptions::new(&repository.path).stdin(content),
        )
        .await
        .unwrap()
        .line()
}

async fn empty_tree(repository: &TempRepo) -> String {
    let options = RunOptions::new(&repository.path).stdin("");
    repository
        .runner
        .run(&git_args!["mktree"], options)
        .await
        .unwrap()
        .line()
}

fn search(query: &str, field: HistorySearchField, scope: HistorySearchScope) -> RepositoryHistoryFilter {
    RepositoryHistoryFilter::CommitSearch {
        query: query.to_owned(),
        field: Some(field),
        scope: Some(scope),
    }
}

/// Answers every command from a function and records the arguments.
struct Scripted<F> {
    answer: F,
    calls: Mutex<Vec<Vec<String>>>,
}

impl<F> Scripted<F> {
    fn new(answer: F) -> Self {
        Self {
            answer,
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl<F: Fn(&[String]) -> Result<Vec<u8>> + Send + Sync> GitRun for Scripted<F> {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], _options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        (self.answer)(args).map(|stdout| CommandResult {
            stdout,
            ..CommandResult::default()
        })
    }

    async fn version(&self) -> Result<GitVersion> {
        unreachable!("no service reads the version")
    }
}

fn scripted_input(filter: Option<RepositoryHistoryFilter>) -> ReadHistoryInput {
    let head = RepositoryHead::from_parts(Some("main".to_owned()), Some("a".repeat(40)));
    ReadHistoryInput {
        filter,
        ..ReadHistoryInput::new(repository_id(), "/repository", head, 0, 50)
    }
}

/// One commit as `COMMIT_PRETTY` prints it.
fn printed(id: &str, author: &str, subject: &str, body: &str) -> String {
    let date = "1767225600 +0000";
    format!("{id}\0\0{author}\0\0{date}\0{author}\0\0{date}\0{subject}\0{body}\0")
}

#[test]
fn validates_search_fields_scopes_and_object_only_navigation_anchors() {
    let parse = |extra: serde_json::Value| {
        let mut value = json!({ "id": repository_id(), "offset": 0, "limit": 100 });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<RepositoryHistoryRequest>(value)
            .ok()
            .filter(|request| request.validate().is_ok())
    };
    let request = parse(json!({
        "filter": { "kind": "commit-search", "query": " hello\u{feff}", "field": "author", "scope": "current-branch" },
        "anchor": { "kind": "commit", "commitId": "a".repeat(40) },
    }))
    .unwrap();
    assert_eq!(
        request.filter,
        Some(search(
            "hello",
            HistorySearchField::Author,
            HistorySearchScope::CurrentBranch
        ))
    );
    sample("repositoryHistoryRequestSchema", &request);
    for filter in [
        json!({ "kind": "commit-search", "query": "hello", "field": "--exec" }),
        json!({ "kind": "commit-search", "query": "hello", "scope": "--all" }),
        json!({ "kind": "commit-search", "query": "hello\0there" }),
        json!({ "kind": "commit-search", "query": "   " }),
        json!({ "kind": "commit-search", "query": "q".repeat(257) }),
        json!({ "kind": "commit-search", "query": "hello", "field": null }),
        json!({ "kind": "reference", "target": "HEAD" }),
        json!({ "kind": "all", "target": "a".repeat(40) }),
        json!(null),
    ] {
        assert!(parse(json!({ "filter": filter })).is_none(), "{filter}");
    }
    assert!(parse(json!({ "anchor": { "kind": "commit", "commitId": "HEAD;touch file" } })).is_none());
    assert!(parse(json!({ "mode": "lost" })).is_none());
    assert!(parse(json!({ "limit": 101 })).is_none());
    assert!(parse(json!({ "limit": 0 })).is_none());
    assert!(parse(json!({ "offset": 1_000_001 })).is_none());
    assert!(parse(json!({ "offset": -1 })).is_none());
    assert!(parse(json!({ "readId": "x" })).is_none());
    for valid in [
        json!({}),
        json!({ "mode": "reflog", "filter": { "kind": "all" }, "anchor": { "kind": "oldest" } }),
        json!({ "sortOrder": "date", "filter": { "kind": "reference", "target": "b".repeat(64) } }),
        json!({ "filter": { "kind": "commit-search", "query": "[literal]" } }),
        json!({ "readId": uuid::Uuid::new_v4().to_string(), "offset": 1_000_000 }),
    ] {
        sample("repositoryHistoryRequestSchema", &parse(valid).unwrap());
    }
}

#[tokio::test]
async fn adds_bounded_reflog_only_commits_above_the_reachable_graph_and_supports_paging() {
    let repository = TempRepo::init().await;
    let author = ("Reflog Author", "reflog@example.test");
    repository.write("history.txt", "base\n");
    let base = commit_as(&repository, "Reachable base", "", author, "2026-02-01").await;
    repository.write("history.txt", "lost\n");
    let lost = commit_as(&repository, "Lost commit", "", author, "2026-02-02").await;
    repository.git(&["reset", "--quiet", "--hard", &base]).await;
    let reflog = async |offset, limit, anchor| {
        let input = ReadHistoryInput {
            mode: Some(RepositoryHistoryMode::Reflog),
            anchor,
            ..input(&repository, offset, limit).await
        };
        read(&repository, input).await
    };

    assert_eq!(ids(&page(&repository, 0, 50).await), [&base]);
    let first = reflog(0, 1, None).await;
    assert_eq!(ids(&first), [&lost]);
    assert_eq!(first.commits[0].subject, "Lost commit");
    assert_eq!(first.commits[0].parents, [base.as_str()]);
    assert!(first.has_more);
    assert_eq!(first.next_offset, Some(1));

    let second = reflog(1, 1, None).await;
    assert_eq!(ids(&second), [&base]);
    assert!(!second.has_more);

    let anchor = |id: &str| RepositoryHistoryAnchor::Commit {
        commit_id: id.to_owned(),
    };
    let located = reflog(0, 2, Some(anchor(&lost))).await;
    assert!(ids(&located).contains(&lost.as_str()));
    // A reachable commit is located behind the lost ones.
    let located = reflog(0, 1, Some(anchor(&base))).await;
    assert_eq!((located.offset, ids(&located)), (1, vec![base.as_str()]));
    let oldest = reflog(0, 1, Some(RepositoryHistoryAnchor::Oldest {})).await;
    assert_eq!((oldest.offset, ids(&oldest)), (1, vec![base.as_str()]));
}

#[tokio::test]
async fn passes_a_cancellation_through() {
    let runner = Scripted::new(|args: &[String]| {
        if args.iter().any(|argument| argument == "--grep=slow-investigation") {
            Err(crate::error::GitError::Cancelled.into())
        } else {
            Ok(Vec::new())
        }
    });
    let filter = RepositoryHistoryFilter::CommitSearch {
        query: "slow-investigation".to_owned(),
        field: None,
        scope: None,
    };
    let error = read_repository_history(&runner, scripted_input(Some(filter)))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
}

#[tokio::test]
async fn handles_expired_reflogs_and_unavailable_objects_without_inventing_lost_revisions() {
    let repository = TempRepo::init().await;
    let author = ("Expiry", "expiry@example.test");
    repository.write("file.txt", "base");
    let base = commit_as(&repository, "base", "", author, "2026-02-01").await;
    repository.write("file.txt", "lost");
    commit_as(&repository, "lost", "", author, "2026-02-02").await;
    repository.git(&["reset", "--quiet", "--hard", &base]).await;
    repository
        .git(&["reflog", "expire", "--expire=now", "--expire-unreachable=now", "--all"])
        .await;
    repository.git(&["prune", "--expire=now"]).await;
    let input = ReadHistoryInput {
        mode: Some(RepositoryHistoryMode::Reflog),
        ..input(&repository, 0, 50).await
    };
    assert_eq!(ids(&read(&repository, input).await), [&base]);
    assert_eq!(repository.head().await, base);
}

#[tokio::test]
async fn keeps_octopus_parents_reordered_dates_disconnected_roots_and_detached_selection_consistent_with_git() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let create = async |message: &str, date: &str, parents: &[&str]| {
        let mut args = git_args!["commit-tree", tree.as_str()];
        for parent in parents {
            args.extend(git_args!["-p", *parent]);
        }
        args.extend(git_args!["-m", message]);
        run_dated(&repository, &args, date).await
    };
    let root = create("root", "2026-01-05", &[]).await;
    let left = create("left", "2026-01-02", &[&root]).await;
    let middle = create("middle", "2026-01-03", &[&root]).await;
    let right = create("right", "2026-01-04", &[&root]).await;
    let merge = create("octopus", "2026-01-01", &[&left, &middle, &right]).await;
    let disconnected = create("disconnected", "2026-01-06", &[]).await;
    repository.git(&["update-ref", "refs/heads/main", &merge]).await;
    repository
        .git(&["update-ref", "refs/heads/disconnected", &disconnected])
        .await;
    repository.git(&["update-ref", "refs/tags/root-label", &root]).await;
    repository.git(&["switch", "--quiet", "--detach", &merge]).await;
    let expected = repository
        .git(&["rev-list", "--all", "--topo-order", "--parents", &merge])
        .await;
    let expected: Vec<Vec<&str>> = expected.lines().map(|line| line.split(' ').collect()).collect();

    let page = page(&repository, 0, 100).await;
    let actual: Vec<Vec<&str>> = page
        .commits
        .iter()
        .map(|commit| {
            std::iter::once(commit.id.as_str())
                .chain(commit.parents.iter().map(String::as_str))
                .collect()
        })
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(page.head, RepositoryHead::from_parts(None, Some(merge.clone())));
    let octopus = page.commits.iter().find(|commit| commit.id == merge).unwrap();
    assert_eq!(octopus.parents, [left, middle, right]);
    assert_eq!(page.references[0].kind, RepositoryHistoryReferenceKind::Head);
    assert_eq!(octopus.decorations[0].full_name, "HEAD");
    assert!(octopus.decorations[0].is_head);

    let anchored = async |anchor| {
        let input = ReadHistoryInput {
            anchor: Some(anchor),
            ..input(&repository, 0, 2).await
        };
        read(&repository, input).await
    };
    let located = anchored(RepositoryHistoryAnchor::Commit {
        commit_id: root.clone(),
    })
    .await;
    assert!(ids(&located).contains(&root.as_str()));
    let oldest = anchored(RepositoryHistoryAnchor::Oldest {}).await;
    assert_eq!(ids(&oldest).last(), expected.last().map(|line| &line[0]));
    assert!(!oldest.has_more);
}

#[tokio::test]
async fn reads_commit_metadata_merge_ancestry_references_tags_and_pages_from_git() {
    let repository = TempRepo::init().await;
    repository.write("root.txt", "root\n");
    let root = commit_as(
        &repository,
        "Root subject",
        "Root body",
        ("Ada", "ada@example.test"),
        "2026-01-01",
    )
    .await;
    repository.git(&["switch", "--quiet", "-c", "feature"]).await;
    repository.write("feature.txt", "feature\n");
    let feature = commit_as(
        &repository,
        "Feature subject",
        "Feature body\nwith another line",
        ("Bea", "bea@example.test"),
        "2026-01-02",
    )
    .await;
    repository.git(&["switch", "--quiet", "main"]).await;
    repository.write("main.txt", "main\n");
    let main = commit_as(&repository, "Main subject", "", ("Cy", "cy@example.test"), "2026-01-03").await;
    let merge_args = git_args!["merge", "--no-ff", "--quiet", "-m", "Merge feature", "feature"];
    run_dated(&repository, &merge_args, "2026-01-04").await;
    let merge = repository.head().await;
    run_dated(
        &repository,
        &git_args!["tag", "-a", "v1.0", "-m", "Release"],
        "2026-01-04",
    )
    .await;

    let first = page(&repository, 0, 2).await;
    assert_eq!(
        first.head,
        RepositoryHead::from_parts(Some("main".to_owned()), Some(merge.clone()))
    );
    assert!(first.has_more);
    assert_eq!(first.next_offset, Some(2));
    assert_eq!(first.tracking, RepositoryHistoryTracking::default());
    let second = page(&repository, 2, 2).await;
    assert!(!second.has_more);
    assert_eq!(second.next_offset, None);
    let commits: Vec<&RepositoryHistoryCommit> = first.commits.iter().chain(&second.commits).collect();
    let actual: Vec<String> = commits
        .iter()
        .map(|commit| [vec![commit.id.clone()], commit.parents.clone()].concat().join(" "))
        .collect();
    let expected = repository
        .git(&["rev-list", "--all", "--topo-order", "--parents"])
        .await;
    assert_eq!(actual, expected.lines().collect::<Vec<_>>());

    let read_feature = commits.iter().find(|commit| commit.id == feature).unwrap();
    assert_eq!(read_feature.subject, "Feature subject");
    assert_eq!(read_feature.body, "Feature body\nwith another line\n");
    assert_eq!(
        read_feature.author,
        RepositoryHistoryPerson {
            name: "Bea".to_owned(),
            email: "bea@example.test".to_owned(),
            date: "2026-01-02T12:00:00Z".to_owned(),
        }
    );
    let tip = &first.commits[0];
    assert_eq!(
        (tip.id.as_str(), tip.subject.as_str()),
        (merge.as_str(), "Merge feature")
    );
    assert_eq!(tip.parents, [main, feature.clone()]);
    let decorations: Vec<_> = tip
        .decorations
        .iter()
        .map(|decoration| (decoration.name.as_str(), decoration.kind, decoration.is_head))
        .collect();
    assert_eq!(
        decorations,
        [
            ("main", RepositoryHistoryReferenceKind::Branch, true),
            ("v1.0", RepositoryHistoryReferenceKind::Tag, false),
        ]
    );
    assert!(reference(&first, "refs/heads/main").is_head);
    assert_eq!(reference(&first, "refs/heads/feature").name, "feature");
    let tag = reference(&first, "refs/tags/v1.0");
    assert_eq!((tag.name.as_str(), &tag.target), ("v1.0", &merge));

    let filtered = async |offset, limit, filter| {
        let input = ReadHistoryInput {
            filter: Some(filter),
            ..input(&repository, offset, limit).await
        };
        read(&repository, input).await
    };
    let ancestry = filtered(
        0,
        50,
        RepositoryHistoryFilter::Reference {
            target: feature.clone(),
        },
    )
    .await;
    assert_eq!(ids(&ancestry), [&feature, &root]);
    let message = |query: &str| RepositoryHistoryFilter::CommitSearch {
        query: query.to_owned(),
        field: None,
        scope: None,
    };
    assert_eq!(ids(&filtered(0, 50, message("Feature subject")).await), [&feature]);
    let first_match = filtered(0, 1, message("subject")).await;
    let other_matches = filtered(1, 2, message("subject")).await;
    assert!(first_match.has_more);
    assert_eq!(first_match.next_offset, Some(1));
    let subjects: HashSet<&str> = first_match
        .commits
        .iter()
        .chain(&other_matches.commits)
        .map(|commit| commit.subject.as_str())
        .collect();
    assert_eq!(
        subjects,
        HashSet::from(["Feature subject", "Main subject", "Root subject"])
    );
    assert!(filtered(0, 50, message("Feature [subject]")).await.commits.is_empty());
}

#[tokio::test]
async fn marks_a_branch_whose_upstream_no_longer_exists_as_gone() {
    let repository = TempRepo::with_commit().await;
    // A local bare repository stands in for a remote; nothing leaves this machine.
    let remote = repository.sibling("remote.git").to_string_lossy().into_owned();
    repository.git(&["init", "--quiet", "--bare", &remote]).await;
    repository.git(&["remote", "add", "origin", &remote]).await;
    repository
        .git(&["push", "--quiet", "--set-upstream", "origin", "main"])
        .await;
    repository.commit_file("ahead.txt", "ahead\n", "ahead").await;

    let tracked = page(&repository, 0, 10).await;
    let branch = reference(&tracked, "refs/heads/main");
    assert_eq!(branch.upstream.as_deref(), Some("origin/main"));
    assert!(!branch.upstream_gone);
    assert_eq!((branch.ahead, branch.behind), (Some(1), Some(0)));
    assert_eq!(
        tracked.tracking,
        RepositoryHistoryTracking {
            upstream: Some("origin/main".to_owned()),
            ahead: Some(1),
            behind: Some(0),
        }
    );

    repository.git(&["update-ref", "-d", "refs/remotes/origin/main"]).await;
    let stale = page(&repository, 0, 10).await;
    let branch = reference(&stale, "refs/heads/main");
    assert_eq!(branch.upstream.as_deref(), Some("origin/main"));
    assert!(branch.upstream_gone);
    assert_eq!((branch.ahead, branch.behind), (None, None));
    assert_eq!(stale.tracking.upstream.as_deref(), Some("origin/main"));
}

#[tokio::test]
async fn searches_literal_author_changed_path_and_diff_content_in_either_scope_without_checkout() {
    let repository = TempRepo::init().await;
    let ada = ("Ada [Team]", "ada@test.invalid");
    repository.write("docs/literal[one].txt", "keep\nneedle[1]\n");
    let root = commit_as(&repository, "first", "", ada, "2026-01-01").await;
    repository.git(&["switch", "--quiet", "-c", "other"]).await;
    repository.write("other.txt", "other\n");
    let other = commit_as(
        &repository,
        "sidebar other",
        "",
        ("Bea", "bea@test.invalid"),
        "2026-01-02",
    )
    .await;
    repository.git(&["switch", "--quiet", "main"]).await;
    // Same count, but changed line: -S alone would miss this commit.
    repository.write("docs/literal[one].txt", "keep\nchanged needle[1]\n");
    let changed = commit_as(&repository, "sidebar main", "", ada, "2026-01-03").await;
    let find_in = async |field, query: &str, scope| {
        let input = ReadHistoryInput {
            filter: Some(search(query, field, scope)),
            ..input(&repository, 0, 50).await
        };
        let page = read(&repository, input).await;
        page.commits.into_iter().map(|commit| commit.id).collect::<Vec<_>>()
    };
    let find = async |field, query: &str| find_in(field, query, HistorySearchScope::Repository).await;
    use HistorySearchField::{Author, Content, Hash, Message, Path};
    assert_eq!(find(Author, "ADA [team]").await, [changed.as_str(), root.as_str()]);
    assert_eq!(find(Path, "LITERAL[ONE]").await, [changed.as_str(), root.as_str()]);
    assert_eq!(find(Path, "docs/literal[one]").await, [changed.as_str(), root.as_str()]);
    assert!(find(Path, "literal*").await.is_empty());
    assert_eq!(find(Content, "needle[1]").await, [changed.as_str(), root.as_str()]);
    assert!(find(Content, "needle.*").await.is_empty());
    let sidebar: HashSet<String> = find(Message, "sidebar").await.into_iter().collect();
    assert_eq!(sidebar, HashSet::from([changed.clone(), other.clone()]));
    assert_eq!(
        find_in(Message, "sidebar", HistorySearchScope::CurrentBranch).await,
        [changed.as_str()]
    );
    assert_eq!(find(Hash, &changed).await, [changed.as_str()]);
    assert_eq!(find(Hash, &root[..9].to_uppercase()).await, [root.as_str()]);
    assert!(find_in(Hash, &other, HistorySearchScope::CurrentBranch)
        .await
        .is_empty());
    assert_eq!(find(Hash, &other).await, [other.as_str()]);
    for query in ["HEAD", "--all", &root[..3]] {
        assert!(find(Hash, query).await.is_empty());
    }
    // A full SHA does not widen this scoped search to unreachable objects.
    let unreachable = repository
        .git(&["commit-tree", &format!("{changed}^{{tree}}"), "-m", "unreachable"])
        .await;
    assert!(find(Hash, &unreachable).await.is_empty());
    assert_eq!(repository.git(&["symbolic-ref", "--short", "HEAD"]).await, "main");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn returns_a_valid_empty_history_for_an_unborn_repository() {
    let repository = TempRepo::init().await;
    let page = page(&repository, 0, 50).await;
    assert!(page.commits.is_empty() && page.references.is_empty() && !page.has_more);
    assert_eq!(page.next_offset, None);
    assert_eq!((page.head.state, &page.head.commit), (HeadState::Unborn, &None));
}

#[tokio::test]
async fn an_unborn_current_branch_has_no_matches_although_other_references_exist() {
    let repository = TempRepo::with_commit().await;
    let first = repository.head().await;
    repository.git(&["switch", "--quiet", "--orphan", "fresh"]).await;
    for field in [HistorySearchField::Message, HistorySearchField::Hash] {
        for (scope, expected) in [
            (HistorySearchScope::CurrentBranch, 0),
            (HistorySearchScope::Repository, 1),
        ] {
            let query = if field == HistorySearchField::Hash {
                &first[..8]
            } else {
                "first"
            };
            let input = ReadHistoryInput {
                filter: Some(search(query, field, scope)),
                ..input(&repository, 0, 50).await
            };
            assert_eq!(read(&repository, input).await.commits.len(), expected);
        }
    }
}

#[tokio::test]
async fn orders_history_by_git_date_order_across_pages_without_changing_the_repository() {
    let repository = TempRepo::init().await;
    let author = ("P12", "p12@example.test");
    commit_as(&repository, "Root", "", author, "2026-01-01").await;
    repository.git(&["branch", "topic"]).await;
    commit_as(&repository, "Main", "", author, "2026-01-02").await;
    commit_as(&repository, "Main again", "", author, "2026-01-04").await;
    repository.git(&["checkout", "--quiet", "topic"]).await;
    commit_as(&repository, "Topic", "", author, "2026-01-03").await;
    repository.git(&["checkout", "--quiet", "main"]).await;
    let expected = repository.git(&["log", "--all", "--date-order", "--format=%H"]).await;
    let expected: Vec<&str> = expected.lines().collect();
    let mut actual = Vec::new();
    for offset in 0..expected.len() {
        let input = ReadHistoryInput {
            sort_order: Some(HistorySortOrder::Date),
            ..input(&repository, offset, 1).await
        };
        actual.extend(
            read(&repository, input)
                .await
                .commits
                .into_iter()
                .map(|commit| commit.id),
        );
    }
    assert_eq!(actual, expected);
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn lists_a_stash_as_a_reference_and_its_commit_in_the_history() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "work\n");
    repository
        .git(&["stash", "push", "--quiet", "-m", "selected work"])
        .await;
    let stash = repository.git(&["rev-parse", "refs/stash"]).await;
    let page = page(&repository, 0, 50).await;
    assert!(page
        .references
        .iter()
        .all(|reference| reference.full_name != "refs/stash"));
    let listed = reference(&page, &format!("refs/git-workbench/stash/{stash}"));
    assert_eq!(listed.name, "stash@{0}: selected work");
    assert_eq!(listed.kind, RepositoryHistoryReferenceKind::Stash);
    assert_eq!(listed.target, stash);
    let commit = page.commits.iter().find(|commit| commit.id == stash).unwrap();
    assert_eq!(commit.decorations.len(), 1);
    assert_eq!(commit.decorations[0].name, "stash@{0}: selected work");
}

#[tokio::test]
async fn classifies_and_orders_references_and_peels_tags_of_tags() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    repository.git(&["tag", "light"]).await;
    repository.git(&["tag", "-a", "inner", "-m", "inner"]).await;
    repository.git(&["tag", "-a", "outer", "-m", "outer", "inner"]).await;
    let blob = repository.git(&["rev-parse", "HEAD:file.txt"]).await;
    repository.git(&["update-ref", "refs/tags/blob", &blob]).await;
    for name in [
        "refs/heads/Beta",
        "refs/heads/alpha_x",
        "refs/heads/alpha-x",
        "refs/heads/alpha/x",
        "refs/notes/commits",
        "refs/stash/odd",
        "refs/remotes/origin/main",
    ] {
        repository.git(&["update-ref", name, &head]).await;
    }
    repository
        .git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"])
        .await;
    let page = page(&repository, 0, 50).await;
    use RepositoryHistoryReferenceKind::{Branch, Other, Remote, Stash, Tag};
    let listed: Vec<_> = page
        .references
        .iter()
        .map(|reference| (reference.name.as_str(), reference.kind))
        .collect();
    assert_eq!(
        listed,
        [
            ("alpha_x", Branch),
            ("alpha-x", Branch),
            ("alpha/x", Branch),
            ("Beta", Branch),
            ("main", Branch),
            ("origin/HEAD", Remote),
            ("origin/main", Remote),
            ("blob", Tag),
            ("inner", Tag),
            ("light", Tag),
            ("outer", Tag),
            ("refs/stash/odd", Stash),
            ("refs/notes/commits", Other),
        ]
    );
    for tag in ["light", "inner", "outer"] {
        assert_eq!(reference(&page, &format!("refs/tags/{tag}")).target, head);
    }
    assert_eq!(reference(&page, "refs/tags/blob").target, blob);
    // Decorations follow the full name alone, so the kinds mix.
    let decorations: Vec<_> = page.commits[0]
        .decorations
        .iter()
        .map(|decoration| decoration.full_name.as_str())
        .collect();
    assert_eq!(decorations.len(), 12);
    assert_eq!(decorations[4..6], ["refs/heads/main", "refs/notes/commits"]);
}

#[tokio::test]
async fn keeps_messages_and_names_with_separators_control_characters_and_other_bytes() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let long = "x".repeat(16_384);
    let message = [
        b"a %x00 \\0 \x01\x1e\x1f\x7f caf\xe9 \xe2\x82\r tail\n\nbody\rone\r\n\r\n\n\ttwo \xff\xfe\n\n\n".as_slice(),
        long.as_bytes(),
        b"\n",
    ]
    .concat();
    let mut content = format!("tree {tree}\nauthor ").into_bytes();
    content.extend_from_slice(b"J\xf6rg \x02 <j\xf6@x> 1700000000 +0530\ncommitter C <c@x> 1700000000 -0330\n\n");
    content.extend_from_slice(&message);
    let odd = raw_commit(&repository, &content).await;
    let plain = format!(
        "tree {tree}\nparent {odd}\nauthor A <a@x> 1700000001 +0000\ncommitter C <c@x> 1700000001 +0000\n\n{long}\n"
    );
    let plain = raw_commit(&repository, plain.as_bytes()).await;
    repository.git(&["update-ref", "refs/heads/main", &plain]).await;
    let page = page(&repository, 0, 10).await;
    assert_eq!(ids(&page), [&plain, &odd]);
    assert_eq!(page.commits[0].subject, long);
    let commit = &page.commits[1];
    assert_eq!(commit.author.name, "J\u{fffd}rg \u{2}");
    assert_eq!(commit.author.email, "j\u{fffd}@x");
    assert_eq!(commit.author.date, "2023-11-15T03:43:20+05:30");
    assert_eq!(commit.committer.date, "2023-11-14T18:43:20-03:30");
    assert_eq!(
        commit.subject,
        "a %x00 \\0 \u{1}\u{1e}\u{1f}\u{7f} caf\u{fffd} \u{fffd}\r tail"
    );
    assert_eq!(
        commit.body,
        format!("body\rone\r\n\r\n\n\ttwo \u{fffd}\u{fffd}\n\n\n{long}\n")
    );
}

#[tokio::test]
async fn a_message_ends_at_an_embedded_nul_and_the_next_record_stays_whole() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let people = "author A <a@x> 1700000000 +0000\ncommitter C <c@x> 1700000000 +0000\n";
    let first = raw_commit(
        &repository,
        format!("tree {tree}\n{people}\nsub\0ject\n\nbody\n").as_bytes(),
    )
    .await;
    let second = format!("tree {tree}\nparent {first}\n{people}\nsubject\n\nbo\0dy\n");
    let second = raw_commit(&repository, second.as_bytes()).await;
    repository.git(&["update-ref", "refs/heads/main", &second]).await;
    let page = page(&repository, 0, 10).await;
    let messages: Vec<_> = page
        .commits
        .iter()
        .map(|commit| (commit.subject.as_str(), commit.body.as_str()))
        .collect();
    assert_eq!(messages, [("subject", "bo"), ("sub", "")]);
}

#[tokio::test]
async fn empty_names_subjects_and_bodies_do_not_shift_or_lose_records() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let mut parent = String::new();
    let mut expected = Vec::new();
    for index in 0..4 {
        let content =
            format!("tree {tree}\n{parent}author  <> 170000000{index} +0000\ncommitter  <> 170000000{index} +0000\n\n");
        let id = raw_commit(&repository, content.as_bytes()).await;
        parent = format!("parent {id}\n");
        expected.insert(0, id);
    }
    repository.git(&["update-ref", "refs/heads/main", &expected[0]]).await;
    let page = page(&repository, 0, 10).await;
    assert_eq!(ids(&page), expected);
    for commit in &page.commits {
        assert_eq!((commit.subject.as_str(), commit.body.as_str()), ("", ""));
        assert_eq!((commit.author.name.as_str(), commit.author.email.as_str()), ("", ""));
    }
}

/// Puts a commit with exactly this content on `main`, with one ordinary commit below it.
async fn above_ordinary_commit(content: impl Fn(&str, &str) -> String) -> (TempRepo, [String; 2]) {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let below = commit_as(&repository, "ordinary", "", ("A", "a@x"), "2026-01-01").await;
    let id = raw_commit(&repository, content(&tree, &below).as_bytes()).await;
    repository.git(&["update-ref", "refs/heads/main", &id]).await;
    (repository, [id, below])
}

const COMMITTER: &str = "committer C <c@x> 1700000000 +0000";

#[tokio::test]
async fn lists_commits_with_unusual_dates_and_shows_what_is_left_of_the_date() {
    for (identity, date) in [
        // No date Git can find: the epoch, as Git shows it.
        ("author A <a@x>", EPOCH),
        ("author A <a@x> 1700000000", EPOCH),
        ("author A <a@x> -5 +0000", EPOCH),
        ("author A <a@x> 99999999999999999999 +0000", EPOCH),
        ("author A <a@x> 9223372036854775807 +0000", EPOCH),
        // A year the contract cannot carry.
        ("author A <a@x> 300000000000 +0000", EPOCH),
        // An offset that is no time of day: the same instant in UTC.
        ("author A <a@x> 1700000000 +051800", "2023-11-14T22:13:20Z"),
        ("author A <a@x> 1700000000 -2400", "2023-11-14T22:13:20Z"),
        ("author A <a@x> 1700000000 +1290", "2023-11-14T22:13:20Z"),
        ("author A <a@x> 1700000000 +99999999999", "2023-11-14T22:13:20Z"),
        // A local time before the epoch, for which Git's own ISO format ends the whole `git log`.
        ("author A <a@x> 0 -1200", "1969-12-31T12:00:00-12:00"),
        // The local time would be in the year 10000.
        ("author A <a@x> 253402300799 +0100", "9999-12-31T23:59:59Z"),
    ] {
        let (repository, expected) = above_ordinary_commit(|tree, below| {
            format!("tree {tree}\nparent {below}\n{identity}\n{COMMITTER}\n\nmessage\n")
        })
        .await;
        let first = page(&repository, 0, 10).await;
        assert_eq!(ids(&first), expected, "{identity}");
        assert_eq!(first.commits[0].author.date, date, "{identity}");
        assert_eq!(first.commits[0].author.name, "A");
        assert_eq!(first.commits[0].committer.date, "2023-11-14T22:13:20Z");
        assert_eq!(first.commits[1].author.date, "2026-01-01T12:00:00Z");

        // As the commit after the page.
        let head = commit_as(&repository, "above", "", ("A", "a@x"), "2026-01-02").await;
        let above = page(&repository, 0, 1).await;
        assert_eq!((ids(&above), above.has_more), (vec![head.as_str()], true));

        // Among the lost commits.
        repository.git(&["update-ref", "refs/heads/main", &expected[1]]).await;
        let input = ReadHistoryInput {
            mode: Some(RepositoryHistoryMode::Reflog),
            ..input(&repository, 0, 10).await
        };
        let lost = read(&repository, input).await;
        assert_eq!(ids(&lost), [&head, &expected[0], &expected[1]]);
        assert_eq!(lost.commits[1].author.date, date);
    }
}

#[tokio::test]
async fn lists_a_commit_without_an_author_line() {
    let (repository, expected) =
        above_ordinary_commit(|tree, below| format!("tree {tree}\nparent {below}\n{COMMITTER}\n\nmessage\n")).await;
    let page = page(&repository, 0, 10).await;
    assert_eq!(ids(&page), expected);
    let author = &page.commits[0].author;
    assert_eq!(
        (author.name.as_str(), author.email.as_str(), author.date.as_str()),
        ("", "", EPOCH)
    );
}

#[tokio::test]
async fn formats_ordinary_dates_exactly_as_git_does() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let seconds = [
        86_400,
        172_799,
        951_782_400,
        1_709_251_199,
        1_700_000_000,
        4_102_444_800_i64,
        253_402_214_400,
    ];
    // Git for Windows prints no date after the year 3000.
    let seconds = &seconds[..if cfg!(windows) { 6 } else { 7 }];
    let offsets = [
        "+0000", "-0000", "+0100", "-0800", "+0530", "-0330", "+0545", "-0030", "+0045", "+1400", "-1200", "+2359",
    ];
    let mut parent = String::new();
    for (index, offset) in offsets.iter().enumerate() {
        for seconds in seconds {
            let other = offsets[(index + 5) % offsets.len()];
            let content = format!(
                "tree {tree}\n{parent}author A <a@x> {seconds} {offset}\ncommitter C <c@x> {seconds} {other}\n\nx\n"
            );
            parent = format!("parent {}\n", raw_commit(&repository, content.as_bytes()).await);
        }
    }
    let head = parent.trim().strip_prefix("parent ").unwrap().to_owned();
    repository.git(&["update-ref", "refs/heads/main", &head]).await;
    // The configured date format has no influence.
    repository.git(&["config", "log.date", "relative"]).await;
    let expected = repository.git(&["log", "--format=%aI %cI"]).await;
    // Git before 2.45 prints `+00:00` where newer versions print `Z`.
    let expected = expected.replace("+00:00", "Z");
    let page = page(&repository, 0, 100).await;
    let actual: Vec<String> = page
        .commits
        .iter()
        .map(|commit| format!("{} {}", commit.author.date, commit.committer.date))
        .collect();
    assert_eq!(actual.len(), seconds.len() * offsets.len());
    assert_eq!(actual, expected.lines().collect::<Vec<_>>());
}

#[tokio::test]
async fn cuts_commit_text_beyond_the_contract() {
    let id = "b".repeat(40);
    // Two UTF-16 units each, and one unit before them: the cut never splits a character.
    let subject = format!("a{}", "\u{1f600}".repeat(8_192));
    let commits = printed(&id, &"n".repeat(4_097), &subject, &"b".repeat(262_145));
    let runner = Scripted::new(move |args: &[String]| {
        Ok(if args[0] == "log" {
            commits.clone().into_bytes()
        } else {
            Vec::new()
        })
    });
    let page = read_repository_history(&runner, scripted_input(None)).await.unwrap();
    sample("repositoryHistoryPageSchema", &page);
    let commit = &page.commits[0];
    assert_eq!(commit.author.name, "n".repeat(4_096));
    assert_eq!(commit.subject, format!("a{}", "\u{1f600}".repeat(8_191)));
    assert_eq!(commit.body, "b".repeat(262_144));

    // The same through Git, and text exactly at the bounds stays whole.
    let (repository, expected) = above_ordinary_commit(|tree, below| {
        let (subject, body) = ("s".repeat(16_385), "b".repeat(262_144));
        format!("tree {tree}\nparent {below}\nauthor A <a@x> 1 +0000\n{COMMITTER}\n\n{subject}\n\n{body}")
    })
    .await;
    let page = self::page(&repository, 0, 10).await;
    assert_eq!(ids(&page), expected);
    assert_eq!(page.commits[0].subject, "s".repeat(16_384));
    assert_eq!(page.commits[0].body, "b".repeat(262_144));
}

#[tokio::test]
async fn keeps_the_first_128_parents() {
    let repository = TempRepo::init().await;
    let tree = empty_tree(&repository).await;
    let mut parents = Vec::new();
    for index in 0..130 {
        let content = format!("tree {tree}\nauthor A <a@x> {index} +0000\n{COMMITTER}\n\nparent {index}\n");
        parents.push(raw_commit(&repository, content.as_bytes()).await);
    }
    let lines: String = parents.iter().map(|parent| format!("parent {parent}\n")).collect();
    let content = format!("tree {tree}\n{lines}author A <a@x> 200 +0000\n{COMMITTER}\n\noctopus\n");
    let merge = raw_commit(&repository, content.as_bytes()).await;
    repository.git(&["update-ref", "refs/heads/main", &merge]).await;
    let first = page(&repository, 0, 100).await;
    assert_eq!(first.commits[0].id, merge);
    assert_eq!(first.commits[0].parents, parents[..128]);
    // The other two are still listed as commits.
    let second = page(&repository, 100, 100).await;
    assert_eq!(first.commits.len() + second.commits.len(), 131);
}

/// Writes the references as one packed file, which is as fast for thousands as for one.
fn pack_references(repository: &TempRepo, mut references: Vec<(String, String)>) {
    references.sort();
    let lines: String = references.iter().map(|(name, id)| format!("{id} {name}\n")).collect();
    let packed = format!("# pack-refs with: peeled fully-peeled sorted \n{lines}");
    std::fs::write(repository.git_dir().join("packed-refs"), packed).unwrap();
}

fn count_kind(page: &RepositoryHistoryPage, kind: RepositoryHistoryReferenceKind) -> usize {
    page.references
        .iter()
        .filter(|reference| reference.kind == kind)
        .count()
}

#[tokio::test]
async fn keeps_the_most_useful_ten_thousand_references() {
    use RepositoryHistoryReferenceKind::{Branch, Other, Remote, Stash, Tag};
    let repository = TempRepo::with_commit().await;
    let old = repository.head().await;
    repository.write("file.txt", "work\n");
    repository.git(&["stash", "push", "--quiet", "-m", "kept"]).await;
    let stash = repository.git(&["rev-parse", "refs/stash"]).await;
    let head = repository.commit_file("next.txt", "next\n", "second").await;
    repository.git(&["config", "branch.main.remote", "origin"]).await;
    repository
        .git(&["config", "branch.main.merge", "refs/heads/main"])
        .await;
    repository.git(&["config", "remote.origin.url", "."]).await;
    repository
        .git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"])
        .await;
    let numbered = |prefix: &str, count: usize| -> Vec<(String, String)> {
        (0..count)
            .map(|index| (format!("{prefix}{index:05}"), old.clone()))
            .collect()
    };
    let fixed = [
        ("refs/heads/main".to_owned(), head.clone()),
        ("refs/remotes/origin/main".to_owned(), old.clone()),
        ("refs/stash".to_owned(), stash.clone()),
        ("refs/tags/zz-newest".to_owned(), head.clone()),
        ("refs/zz/label".to_owned(), head.clone()),
    ];
    let fixture = |groups: [Vec<(String, String)>; 3]| groups.into_iter().flatten().chain(fixed.clone()).collect();
    // A page that shows only the newest commit: most references point elsewhere.
    let top = async || {
        let input = ReadHistoryInput {
            filter: Some(RepositoryHistoryFilter::Reference { target: head.clone() }),
            ..input(&repository, 0, 1).await
        };
        let page = read(&repository, input).await;
        assert_eq!(ids(&page), [&head]);
        for name in [
            "refs/heads/main",
            "refs/remotes/origin/main",
            "refs/tags/zz-newest",
            "refs/zz/label",
        ] {
            reference(&page, name);
        }
        reference(&page, &format!("refs/git-workbench/stash/{stash}"));
        assert_eq!(page.tracking.upstream.as_deref(), Some("origin/main"));
        assert_eq!((page.tracking.ahead, page.tracking.behind), (Some(1), Some(0)));
        assert!(!reference(&page, "refs/heads/main").upstream_gone);
        assert_eq!(page.commits[0].decorations.len(), 3);
        assert!(page.references.is_sorted_by(|left, right| {
            (kind_order(left.kind), &left.full_name) <= (kind_order(right.kind), &right.full_name)
        }));
        page
    };

    // Exactly at the bound: nothing is dropped. The stash label replaces `refs/stash`.
    pack_references(&repository, fixture([numbered("refs/heads/b", 9_995), vec![], vec![]]));
    let page = top().await;
    assert_eq!((page.references.len(), page.references_incomplete), (10_000, false));
    // One more: the last branch goes.
    pack_references(&repository, fixture([numbered("refs/heads/b", 9_996), vec![], vec![]]));
    let page = top().await;
    assert_eq!((page.references.len(), page.references_incomplete), (10_000, true));
    assert!(page.references.iter().all(|reference| reference.name != "b09995"));
    reference(&page, "refs/heads/b09994");

    // 25,000: every branch, then every remote branch, then the first tags.
    let groups = [
        numbered("refs/heads/b", 5_000),
        numbered("refs/remotes/origin/r", 4_000),
        numbered("refs/tags/t", 15_995),
    ];
    pack_references(&repository, fixture(groups));
    let page = top().await;
    assert_eq!(page.references.len(), 10_000);
    assert_eq!(count_kind(&page, Branch), 5_001);
    assert_eq!(count_kind(&page, Remote), 4_001);
    assert_eq!(count_kind(&page, Tag), 996);
    assert_eq!((count_kind(&page, Stash), count_kind(&page, Other)), (1, 1));

    // Labels of the page's commits come before branches elsewhere.
    let input = ReadHistoryInput {
        filter: Some(RepositoryHistoryFilter::Reference { target: old.clone() }),
        ..input(&repository, 0, 1).await
    };
    let page = read(&repository, input).await;
    assert_eq!(page.references.len(), 10_000);
    assert_eq!(count_kind(&page, Branch), 5_001);
    assert_eq!(page.commits[0].decorations.len(), 9_998);
}

/// A mirror of a large project: Git's lists of all references are over every limit, and the pull
/// requests come before the tags and the remote branches.
#[tokio::test]
async fn shows_the_branches_of_a_repository_with_a_hundred_thousand_other_references() {
    let repository = TempRepo::with_commit().await;
    let old = repository.head().await;
    repository
        .git(&["tag", "--annotate", "--message", "inner", "inner"])
        .await;
    repository
        .git(&["tag", "--annotate", "--message", "outer", "outer", "inner"])
        .await;
    let outer = repository.git(&["rev-parse", "refs/tags/outer"]).await;
    let head = repository.commit_file("next.txt", "next\n", "second").await;
    repository.git(&["config", "branch.main.remote", "origin"]).await;
    repository
        .git(&["config", "branch.main.merge", "refs/heads/main"])
        .await;
    repository.git(&["config", "remote.origin.url", "."]).await;
    repository
        .git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"])
        .await;
    let mut references: Vec<(String, String)> = (0..100_000)
        .map(|index| {
            (
                format!("refs/pull/{index:06}/the-head-of-the-pull-request"),
                old.clone(),
            )
        })
        .collect();
    references.extend([
        ("refs/heads/main".to_owned(), head.clone()),
        ("refs/heads/stale".to_owned(), old.clone()),
        ("refs/remotes/origin/main".to_owned(), old.clone()),
        ("refs/tags/outer".to_owned(), outer),
    ]);
    pack_references(&repository, references);

    let page = page(&repository, 0, 10).await;
    assert!(page.references_incomplete);
    assert_eq!(page.references.len(), 10_000);
    assert_eq!(page.tracking.upstream.as_deref(), Some("origin/main"));
    assert_eq!((page.tracking.ahead, page.tracking.behind), (Some(1), Some(0)));
    assert!(!reference(&page, "refs/heads/main").upstream_gone);
    reference(&page, "refs/heads/stale");
    reference(&page, "refs/remotes/origin/main");
    // The tag of a tag stands at its commit all the same.
    assert_eq!(reference(&page, "refs/tags/outer").target, old);
}

#[tokio::test]
async fn shows_the_newest_thousand_stashes_and_says_that_there_are_more() {
    let repository = TempRepo::with_commit().await;
    let commits = many_stashes(&repository, 1_001).await;
    let stashes = |page: &RepositoryHistoryPage| {
        let is_stash =
            |reference: &&RepositoryHistoryReference| reference.kind == RepositoryHistoryReferenceKind::Stash;
        page.references.iter().filter(is_stash).count()
    };
    // The listed stashes, the commit of their index and the first commit.
    let last = page(&repository, 950, 100).await;
    assert_eq!((stashes(&last), last.references_incomplete), (1_000, true));
    assert_eq!(last.commits.len(), 52);
    assert!(last.commits.iter().all(|commit| commit.id != commits[0]));

    repository.git(&["stash", "drop", "--quiet", "stash@{1000}"]).await;
    let first = page(&repository, 0, 3).await;
    assert_eq!((stashes(&first), first.references_incomplete), (1_000, false));
}

#[tokio::test]
async fn a_long_stash_message_is_cut_in_its_label() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "work\n");
    let created = repository.git(&["stash", "create"]).await;
    let message = format!("On main: {}", "m".repeat(20_000));
    repository.git(&["stash", "store", "-m", &message, &created]).await;
    let page = page(&repository, 0, 10).await;
    let label = &reference(&page, &format!("refs/git-workbench/stash/{created}")).name;
    assert_eq!(*label, format!("stash@{{0}}: {}", "m".repeat(4_096 - 11)));
    assert_eq!(page.commits[0].decorations[0].name, *label);
}

#[tokio::test]
async fn a_stash_without_a_message_does_not_hide_the_history() {
    let repository = TempRepo::with_commit().await;
    repository.write("file.txt", "work\n");
    let created = repository.git(&["stash", "create"]).await;
    repository.git(&["stash", "store", "-m", "", &created]).await;
    let page = page(&repository, 0, 10).await;
    assert!(ids(&page).contains(&created.as_str()));
    let label = reference(&page, &format!("refs/git-workbench/stash/{created}"));
    assert_eq!(label.name, "stash@{0}: ");
}

#[tokio::test]
async fn a_cancelled_tracking_count_cancels_the_read_and_other_failures_do_not() {
    use crate::error::GitError;
    let id = "a".repeat(40);
    let run = async |failure: fn() -> GitError| {
        let id = id.clone();
        let runner = Scripted::new(move |args: &[String]| match args[0].as_str() {
            "rev-list" => Err(failure().into()),
            "for-each-ref" => {
                Ok(format!("refs/heads/main\0{id}\0commit\0refs/remotes/origin/main\0origin/main\0*\0\n").into_bytes())
            }
            _ => Ok(Vec::new()),
        });
        read_repository_history(&runner, scripted_input(None)).await
    };
    assert!(run(|| GitError::Cancelled).await.unwrap_err().is_cancelled());
    for failure in [
        || GitError::Timeout,
        || {
            GitError::Command(Box::new(crate::error::GitCommandError {
                args: Vec::new(),
                exit_code: Some(128),
                signal: None,
                stdout: Vec::new(),
                stderr: String::new(),
            }))
        },
    ] {
        let page = run(failure).await.unwrap();
        assert_eq!(
            page.tracking,
            RepositoryHistoryTracking {
                upstream: Some("origin/main".to_owned()),
                ahead: None,
                behind: None,
            }
        );
    }
}

#[test]
fn records_are_counted_by_field_and_incomplete_output_is_refused() {
    let split = |output: &str| {
        nul_records::<3>(output.as_bytes(), "commit")
            .map(|records| {
                records
                    .iter()
                    .map(|fields| fields.map(|field| String::from_utf8_lossy(field).into_owned()))
                    .collect::<Vec<_>>()
            })
            .map_err(|error| error.to_string())
    };
    let records = |values: &[[&str; 3]]| Ok(values.iter().map(|fields| fields.map(str::to_owned)).collect());
    let incomplete = || Err("Git returned an incomplete commit record.".to_owned());
    assert_eq!(split(""), records(&[]));
    assert_eq!(split("\r\n\n"), records(&[]));
    assert_eq!(split("a\0b\0c\0"), records(&[["a", "b", "c"]]));
    assert_eq!(split("a\0b\0c"), records(&[["a", "b", "c"]]));
    assert_eq!(
        split("a\0\0\0\nb\0\n\0\n\0\n"),
        records(&[["a", "", ""], ["b", "\n", "\n"]])
    );
    assert_eq!(
        split("a\0b\0c\0\r\n\nd\0e\0f\0"),
        records(&[["a", "b", "c"], ["\nd", "e", "f"]])
    );
    assert_eq!(split("\0b\0c\0"), records(&[["", "b", "c"]]));
    for output in ["a", "a\0b", "a\0b\0c\0d", "a\0b\0c\0\0", "\0\0\0", "a\0b\0c\0\n\0\0\0"] {
        assert_eq!(split(output), incomplete(), "{output:?}");
    }
}

#[tokio::test]
async fn refuses_commits_and_references_git_should_not_print() {
    let read = async |commits: String, references: &str| {
        let references = references.to_owned();
        let runner = Scripted::new(move |args: &[String]| {
            Ok(match args[0].as_str() {
                "log" => commits.clone().into_bytes(),
                "for-each-ref" => references.clone().into_bytes(),
                _ => Vec::new(),
            })
        });
        read_repository_history(&runner, scripted_input(None)).await
    };
    let id = "b".repeat(40);
    let valid = printed(&id, "A", "s", "b");
    assert_eq!(read(valid.clone(), "").await.unwrap().commits.len(), 1);
    for (commits, message) in [
        (valid.replacen(&id, "HEAD", 1), "Git returned an invalid commit ID."),
        (
            valid.replacen("\0\0", "\0main\0", 1),
            "Git returned an invalid parent commit ID.",
        ),
        (format!("{valid}\n{id}\0"), "Git returned an incomplete commit record."),
    ] {
        let error = read(commits, "").await.unwrap_err();
        assert_eq!(error.to_string(), message);
        assert!(!error.is_expected());
    }
    for references in [
        "refs/heads/x\0HEAD\0commit\0\0\0 \0\n",
        &format!("refs/heads/x\0{id}\0\0\0\0 \0\n"),
    ] {
        let error = read(valid.clone(), references).await.unwrap_err();
        assert_eq!(error.to_string(), "Git returned an invalid reference.");
    }
}

#[tokio::test]
async fn passes_exactly_the_expected_arguments() {
    let run = async |input: ReadHistoryInput| {
        let runner = Scripted::new(|args: &[String]| {
            Ok(if args[0] == "stash" {
                format!("stash@{{0}}\0{}\0\0{}\0On main: x\n", "c".repeat(40), 1).into_bytes()
            } else {
                Vec::new()
            })
        });
        read_repository_history(&runner, input).await.unwrap();
        runner.calls.into_inner().unwrap()
    };
    let head = "a".repeat(40);
    let calls = run(scripted_input(None)).await;
    let expected: Vec<Vec<String>> = vec![
        git_args![
            "stash",
            "list",
            "--max-count=1001",
            "--format=%gd%x00%H%x00%P%x00%ct%x00%gs"
        ],
        git_args![
            "log",
            "--all",
            "--topo-order",
            "--no-decorate",
            "--no-color",
            "--skip=0",
            "--max-count=51",
            RAW_DATES,
            COMMIT_PRETTY,
            head.as_str(),
            "c".repeat(40),
            "--",
        ],
        git_args!["for-each-ref", "--count=50001", REFERENCE_FORMAT],
        git_args!["show-ref", "--dereference"],
    ];
    assert_eq!(calls, expected);

    let log = async |filter| run(scripted_input(Some(filter))).await[1].join(" ");
    let current = HistorySearchScope::CurrentBranch;
    let start = format!("--skip=0 --max-count=51 {RAW_DATES} {COMMIT_PRETTY}");
    assert_eq!(
        log(search("a.b[c]\\", HistorySearchField::Content, current)).await,
        format!(
            "log --topo-order --no-decorate --no-color -Ga\\.b\\[c\\]\\\\ --no-ext-diff --no-textconv \
             --diff-merges=first-parent --no-patch {start} {head} --"
        )
    );
    assert_eq!(
        log(search(
            "a?[b]*\\",
            HistorySearchField::Path,
            HistorySearchScope::Repository
        ))
        .await,
        format!(
            "log --all --topo-order --no-decorate --no-color --full-history {start} {head} -- \
             :(icase)*a[?][[]b[]][*]\\\\*"
        )
    );
    assert_eq!(
        log(search("--exec=x", HistorySearchField::Author, current)).await,
        format!(
            "log --topo-order --no-decorate --no-color --fixed-strings --regexp-ignore-case \
             --author=--exec=x {start} {head} --"
        )
    );
    let target = "d".repeat(40);
    assert_eq!(
        log(RepositoryHistoryFilter::Reference { target: target.clone() }).await,
        format!("log --topo-order --no-decorate --no-color {start} {target} --")
    );
}

#[tokio::test]
async fn refuses_unknown_anchors_filtered_reflogs_and_histories_too_long_to_search() {
    let repository = TempRepo::with_commit().await;
    let missing = ReadHistoryInput {
        anchor: Some(RepositoryHistoryAnchor::Commit {
            commit_id: "f".repeat(40),
        }),
        ..input(&repository, 0, 10).await
    };
    let error = read_repository_history(&*repository.runner, missing).await.unwrap_err();
    assert_eq!(error.as_expected().unwrap().code, ErrorCode::OperationFailed);
    assert_eq!(
        error.to_string(),
        "That commit is not present in the current history. Clear the branch filter or refresh the repository."
    );

    let filtered = ReadHistoryInput {
        mode: Some(RepositoryHistoryMode::Reflog),
        filter: Some(search("x", HistorySearchField::Message, HistorySearchScope::Repository)),
        ..input(&repository, 0, 10).await
    };
    let error = read_repository_history(&*repository.runner, filtered)
        .await
        .unwrap_err();
    assert_eq!(error.as_expected().unwrap().code, ErrorCode::InvalidRequest);

    let many: String = (0..=MAX_LOCATED_COMMITS)
        .map(|index| format!("{index:040x}\n"))
        .collect();
    let runner = Scripted::new(move |args: &[String]| {
        Ok(if args.iter().any(|argument| argument == "--format=%H") {
            many.clone().into_bytes()
        } else {
            Vec::new()
        })
    });
    let anchored = |anchor| ReadHistoryInput {
        anchor: Some(anchor),
        ..scripted_input(None)
    };
    let too_long =
        "Direct history navigation is limited to 200,000 commits. Filter by a branch to narrow this history.";
    for anchor in [
        RepositoryHistoryAnchor::Oldest {},
        RepositoryHistoryAnchor::Commit {
            commit_id: "f".repeat(40),
        },
    ] {
        let error = read_repository_history(&runner, anchored(anchor)).await.unwrap_err();
        assert_eq!(error.to_string(), too_long);
    }
    let found = anchored(RepositoryHistoryAnchor::Commit {
        commit_id: format!("{:040x}", 150_000),
    });
    assert_eq!(read_repository_history(&runner, found).await.unwrap().offset, 149_975);
    let hash = search("0000", HistorySearchField::Hash, HistorySearchScope::Repository);
    let error = read_repository_history(&runner, scripted_input(Some(hash)))
        .await
        .unwrap_err();
    assert_eq!(error.as_expected().unwrap().code, ErrorCode::Unavailable);
}

#[tokio::test]
async fn limits_lost_commits_and_reads_them_once() {
    let lost = |count: usize| {
        let records: Vec<String> = (0..count)
            .map(|index| printed(&format!("{index:040x}"), "A", "s", ""))
            .collect();
        records.join("\n").into_bytes()
    };
    let read = async |count: usize| {
        let runner = Scripted::new(move |args: &[String]| {
            Ok(if args.iter().any(|argument| argument == "--reflog") {
                lost(count)
            } else {
                Vec::new()
            })
        });
        let input = ReadHistoryInput {
            mode: Some(RepositoryHistoryMode::Reflog),
            anchor: Some(RepositoryHistoryAnchor::Commit {
                commit_id: format!("{:040x}", 10_000),
            }),
            ..scripted_input(None)
        };
        let page = read_repository_history(&runner, input).await;
        (page, runner.calls.into_inner().unwrap())
    };
    let (page, calls) = read(MAX_LOST_COMMITS).await;
    let page = page.unwrap();
    assert_eq!((page.offset, page.commits.len(), page.has_more), (9_975, 50, true));
    assert_eq!(calls.iter().filter(|args| args[0] == "log").count(), 1);
    let (page, _) = read(MAX_LOST_COMMITS + 1).await;
    assert_eq!(
        page.unwrap_err().to_string(),
        "Reflog mode is limited to 20,000 lost commits. Recover or prune older entries before inspecting more."
    );
}

#[test]
fn futures_can_move_between_threads() {
    fn assert_send(_: impl Send) {}
    let runner = Scripted::new(|_: &[String]| Ok(Vec::new()));
    assert_send(read_repository_history(&runner, scripted_input(None)));
}

#[test]
fn orders_ascii_names_as_locale_compare_does() {
    let expected = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";
    let mut characters: Vec<String> = (' '..='~').map(String::from).collect();
    characters.sort_by(|left, right| compare_names(left, right));
    assert_eq!(characters.concat(), expected);
    let mut names = ["b", "ab", "aB", "Ab", "a/b", "a-b", "a", "a10", "a2", "Aa"];
    names.sort_by(|left, right| compare_names(left, right));
    assert_eq!(names, ["a", "a-b", "a/b", "a10", "a2", "Aa", "ab", "aB", "Ab", "b"]);
}

/// A field of `/proc/self/status` in MiB, or zero where there is no such file.
fn process_memory(field: &str) -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|value| value.trim().strip_suffix(" kB")?.parse::<f64>().ok())
        .map_or(0.0, |kibibytes| kibibytes / 1024.0)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "scale benchmark: builds a history of 100,000 commits and 1,000 references"]
async fn history_budgets_on_100k_commits_and_1k_references() {
    let repository = TempRepo::init().await;
    let mut commands = String::new();
    for index in 1..=100_000_u32 {
        let branch = if index % 100 == 99 { "topic" } else { "main" };
        let message = format!("Commit {index}");
        commands.push_str(&format!(
            "commit refs/heads/{branch}\nmark :{index}\ncommitter Scale Author <scale@test.invalid> {} +0000\n\
             data {}\n{message}\n",
            1_700_000_000 + index,
            message.len()
        ));
        if branch == "topic" {
            commands.push_str(&format!("from :{}\n", index - 1));
        }
        if index % 100 == 0 {
            commands.push_str(&format!("merge :{}\n\n", index - 1));
            commands.push_str(&format!("reset refs/heads/milestone/{index}\nfrom :{index}\n"));
        }
        commands.push('\n');
    }
    let options = RunOptions::new(&repository.path).timeout_ms(120_000).stdin(commands);
    repository
        .runner
        .run(&git_args!["fast-import", "--quiet"], options)
        .await
        .unwrap();
    let head = read_head(&repository).await;
    let timed = async |filter, anchor, sort_order| {
        let input = ReadHistoryInput {
            filter,
            anchor,
            sort_order,
            ..ReadHistoryInput::new(repository_id(), &repository.path, head.clone(), 0, 100)
        };
        let start = std::time::Instant::now();
        let page = read_repository_history(&*repository.runner, input).await.unwrap();
        (page, start.elapsed().as_millis())
    };
    let rss = process_memory("VmRSS");
    let (cold, cold_ms) = timed(None, None, None).await;
    let (warm, warm_ms) = timed(None, None, None).await;
    let listed = repository
        .runner
        .run(
            &git_args!["rev-list", "--all", "--topo-order", "HEAD"],
            RunOptions::new(&repository.path).max_output_bytes(16 * 1024 * 1024),
        )
        .await
        .unwrap()
        .text();
    let commits: Vec<&str> = listed.lines().collect();
    let distant = commits[90_000];
    let anchor = RepositoryHistoryAnchor::Commit {
        commit_id: distant.to_owned(),
    };
    let (anchored, anchor_ms) = timed(None, Some(anchor), None).await;
    let (oldest, oldest_ms) = timed(None, Some(RepositoryHistoryAnchor::Oldest {}), None).await;
    let hash = search(distant, HistorySearchField::Hash, HistorySearchScope::Repository);
    let (found, hash_ms) = timed(Some(hash), None, None).await;
    let peak_growth = process_memory("VmHWM") - rss;

    let start = std::time::Instant::now();
    let concurrent = futures::future::join_all((0..8).map(|_| timed(None, None, None))).await;
    let concurrent_ms = start.elapsed().as_millis();
    println!(
        "history of {} commits and {} references: cold {cold_ms} ms (budget 2000), warm {warm_ms} ms (1500), \
         anchor {anchor_ms} ms (2000), oldest {oldest_ms} ms, hash search {hash_ms} ms, \
         8 concurrent reads {concurrent_ms} ms (3000), memory growth at most {peak_growth:.1} MiB (512)",
        commits.len(),
        cold.references.len()
    );
    assert_eq!(commits.len(), 100_000);
    assert!(cold.references.len() >= 1_000);
    assert_eq!(ids(&cold), ids(&warm));
    assert_eq!(anchored.offset, 89_950);
    assert!(ids(&anchored).contains(&distant));
    assert_eq!(oldest.offset, 99_900);
    assert_eq!(ids(&oldest).last(), commits.last());
    assert!(!oldest.has_more);
    assert_eq!(ids(&found), [distant]);
    assert!(concurrent.iter().all(|(page, _)| *page == cold));
    assert!(cold_ms < 2_000 && warm_ms < 1_500 && anchor_ms < 2_000 && concurrent_ms < 3_000);
    assert!(peak_growth < 512.0);
}

// ---------------------------------------------------------------------------------------------
// How sibling modules read a commit with an unusual date.
// ---------------------------------------------------------------------------------------------

/// The amend target of a HEAD commit with this author line.
async fn amend_context(author: &str) -> Result<crate::repositories::commit::RepositoryCommitContext> {
    use crate::repositories::commit::{read_commit_context, CommitContextInput};
    let (repository, _) =
        above_ordinary_commit(|tree, below| format!("tree {tree}\nparent {below}\n{author}\n{COMMITTER}\n\nmessage\n"))
            .await;
    let input = CommitContextInput {
        repository_id: repository_id(),
        cwd: repository.path.clone(),
        git_dir: repository.git_dir(),
        head: read_head(&repository).await,
    };
    read_commit_context(&*repository.runner, &input).await
}

/// The rebase plan of a range whose only commit has this author line.
async fn rebase_plan(author: &str) -> Result<crate::repositories::interactive_rebase::RepositoryInteractiveRebasePlan> {
    use crate::repositories::interactive_rebase::{
        read_interactive_rebase_plan, InteractiveRebaseContext, RepositoryInteractiveRebasePlanRequest,
    };
    let (repository, [_, below]) =
        above_ordinary_commit(|tree, below| format!("tree {tree}\nparent {below}\n{author}\n{COMMITTER}\n\nmessage\n"))
            .await;
    let git_dir = repository.git_dir();
    let id = repository_id();
    let context = InteractiveRebaseContext {
        repository_id: &id,
        cwd: &repository.path,
        git_dir: &git_dir,
    };
    let request = RepositoryInteractiveRebasePlanRequest {
        id: id.clone(),
        onto_commit_id: Some(below),
        ..RepositoryInteractiveRebasePlanRequest::default()
    };
    read_interactive_rebase_plan(&*repository.runner, context, &request).await
}

const BEFORE_THE_EPOCH: &str = "author A <a@x> 0 -1200";
const WITHOUT_A_DATE: &str = "author A <a@x>";

/// The commit composer reads dates like the history, so a HEAD commit with an unusual date can be
/// amended. With Git's ISO form the first of these blocked amending and the second failed the context.
#[tokio::test]
async fn the_commit_context_carries_a_head_commit_with_an_unusual_date() {
    let ordinary = amend_context("author A <a@x> 1700000000 +0100").await.unwrap();
    assert_eq!(ordinary.amend.unwrap().author.date, "2023-11-14T23:13:20+01:00");
    let context = amend_context(BEFORE_THE_EPOCH).await.unwrap();
    assert_eq!(context.amend_blocked_reason, None);
    assert_eq!(context.amend.unwrap().author.date, "1969-12-31T12:00:00-12:00");
    let context = amend_context(WITHOUT_A_DATE).await.unwrap();
    assert_eq!(context.amend_blocked_reason, None);
    assert_eq!(context.amend.unwrap().author.date, "1970-01-01T00:00:00Z");
}

/// Interactive rebase reads dates like the history, so one commit with an unusual date does not
/// fail the whole plan. With Git's ISO form both of these did.
#[tokio::test]
async fn an_interactive_rebase_plan_lists_a_commit_with_an_unusual_date() {
    let ordinary = rebase_plan("author A <a@x> 1700000000 +0100").await.unwrap();
    assert_eq!(ordinary.commits[0].author.date, "2023-11-14T23:13:20+01:00");
    let plan = rebase_plan(BEFORE_THE_EPOCH).await.unwrap();
    assert_eq!(plan.commits[0].author.date, "1969-12-31T12:00:00-12:00");
    let plan = rebase_plan(WITHOUT_A_DATE).await.unwrap();
    assert_eq!(plan.commits[0].author.date, "1970-01-01T00:00:00Z");
}

/// Lets `git log` wait until the references have been asked for.
struct LogAfterReferences {
    inner: std::sync::Arc<dyn GitRun>,
    listed: tokio::sync::Notify,
}

#[async_trait]
impl GitRun for LogAfterReferences {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        match args[0].as_str() {
            "for-each-ref" => self.listed.notify_one(),
            "log" => self.listed.notified().await,
            _ => {}
        }
        self.inner.run(args, options).await
    }
}

/// Reading the references of a repository with many takes as long as reading the commits, so the
/// first page must not wait for one after the other.
#[tokio::test]
async fn reads_the_references_beside_the_commits() {
    let repository = TempRepo::with_commit().await;
    let runner = LogAfterReferences {
        inner: repository.runner.clone(),
        listed: tokio::sync::Notify::new(),
    };
    let input = input(&repository, 0, 50).await;
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        read_repository_history(&runner, input),
    );
    let page = read.await.expect("the log waited for the references").unwrap();
    assert_eq!(page.commits.len(), 1);
    assert_eq!(page.commits[0].decorations.len(), 1);
}
