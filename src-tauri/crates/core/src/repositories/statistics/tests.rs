use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::error::ErrorCode;
use crate::git::{CommandResult, GitRunner, GitRunnerOptions, GitVersion};
use crate::testing::contract::sample;
use crate::testing::{isolated_environment, temporary_directory};

/// A path with a non-ASCII character and, where the file system allows it, a line feed.
const UNUSUAL_PATH: &str = if cfg!(windows) {
    "docs/café notes.txt"
} else {
    "docs/café\nnotes.txt"
};

/// An empty repository on `main` whose only configuration is its author, Alice.
struct Fixture {
    root: TempDir,
    cwd: PathBuf,
    runner: Arc<GitRunner>,
}

impl Fixture {
    async fn new() -> Self {
        let root = temporary_directory("workbench-statistics-");
        let cwd = root.path().join("repo");
        let mut environment = isolated_environment();
        environment.set("GIT_CONFIG_GLOBAL", root.path().join("global-config").into_os_string());
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        let runner = Arc::new(GitRunner::new(GitRunnerOptions {
            environment: Some(environment),
            ..GitRunnerOptions::default()
        }));
        std::fs::create_dir(&cwd).unwrap();
        let fixture = Self { root, cwd, runner };
        fixture.run(&["init", "-q", "-b", "main"]).await;
        fixture.run(&["config", "user.name", "Alice"]).await;
        fixture.run(&["config", "user.email", "alice@example.test"]).await;
        fixture
    }

    async fn run(&self, args: &[&str]) -> String {
        self.run_with(args, RunOptions::new(&self.cwd)).await
    }

    async fn run_with(&self, args: &[&str], options: RunOptions) -> String {
        let args: Vec<String> = args.iter().map(|value| (*value).to_owned()).collect();
        match self.runner.run(&args, options).await {
            Ok(result) => result.text().trim().to_owned(),
            Err(error) => {
                let detail = error
                    .git_command()
                    .map(|command| command.stderr.clone())
                    .unwrap_or_else(|| error.to_string());
                panic!("git {args:?} failed: {detail}")
            }
        }
    }

    fn write(&self, relative: &str, content: &str) {
        std::fs::write(self.cwd.join(relative), content).unwrap();
    }

    /// Commits everything in the working tree with the same author and committer date.
    async fn commit(&self, message: &str, date: &str, author: Option<&str>) {
        self.run(&["add", "."]).await;
        self.run_with(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "--author",
                author.unwrap_or("Alice <alice@example.test>"),
                "-qm",
                message,
            ],
            RunOptions::new(&self.cwd)
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date),
        )
        .await;
    }

    /// Three commits: files added late on 31 January in UTC-2, a change by Bob, an empty commit.
    async fn populate(&self) {
        std::fs::create_dir(self.cwd.join("docs")).unwrap();
        self.write(UNUSUAL_PATH, "one\n");
        self.write("README.md", "one\n");
        self.commit("Initial files", "2025-01-31T23:30:00-02:00", None).await;
        self.write("README.md", "two\n");
        self.commit("Update README", "2025-03-03T12:00:00Z", Some("Bob <bob@example.test>"))
            .await;
        self.commit("Empty commit", "2025-03-04T12:00:00Z", None).await;
    }

    /// Fast-import is restricted to the disposable fixture; author dates deliberately differ from
    /// commit dates.
    async fn populate_large(&self) {
        let mut records = String::new();
        for index in 0..10_005 {
            let subject = format!("Commit {index}");
            let date = if index == 0 || index == 10_004 {
                "1735689600"
            } else {
                "1767225600"
            };
            records.push_str(&format!(
                "commit refs/heads/main\nauthor Author <author@example.test> {date} +0000\ncommitter Committer <committer@example.test> 1704067200 +0000\ndata {}\n{subject}\n\n",
                subject.len()
            ));
        }
        self.run_with(
            &["fast-import", "--quiet"],
            RunOptions::new(&self.cwd).stdin(records).timeout_ms(15_000),
        )
        .await;
    }
}

/// One command a [`Recording`] passed on.
struct Call {
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
}

impl Call {
    fn has(&self, argument: &str) -> bool {
        self.args.iter().any(|value| value == argument)
    }
}

/// Passes every command on and remembers its arguments and standard input.
struct Recording {
    inner: Arc<GitRunner>,
    calls: Mutex<Vec<Call>>,
}

impl Recording {
    fn new(inner: &Arc<GitRunner>) -> Self {
        Self {
            inner: Arc::clone(inner),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn any(&self, argument: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|call| call.has(argument))
    }

    fn stdin_of(&self, argument: &str) -> Option<Vec<u8>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .find(|call| call.has(argument))
            .and_then(|call| call.stdin.clone())
    }

    fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push(Call {
            args: args.to_vec(),
            stdin: options.stdin.clone(),
        });
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn request() -> StatisticsRequest {
    StatisticsRequest {
        id: format!("repo-{}", "a".repeat(64)),
        read_id: uuid::Uuid::new_v4().to_string(),
        from: None,
        to: None,
        refresh: false,
        limit_scale: None,
    }
}

fn between(from: &str, to: &str) -> StatisticsRequest {
    StatisticsRequest {
        from: Some(from.to_owned()),
        to: Some(to.to_owned()),
        ..request()
    }
}

fn signal() -> CancellationToken {
    CancellationToken::new()
}

fn changes<'a>(statistics: &'a Statistics, path: &str) -> Option<&'a Vec<u32>> {
    statistics
        .files
        .iter()
        .find(|file| file.path == path)
        .map(|file| &file.commits)
}

fn assert_limit(error: &Error, text: &str) {
    let expected = error
        .as_expected()
        .unwrap_or_else(|| panic!("an expected failure, not {error:?}"));
    assert_eq!(expected.code, ErrorCode::Unavailable);
    assert!(expected.message.contains(text), "{}", expected.message);
}

#[tokio::test]
async fn counts_utc_author_dates_exact_identities_empty_commits_and_unusual_paths_and_preserves_git_state() {
    let f = Fixture::new().await;
    f.populate().await;
    let before = f.run(&["show-ref"]).await;
    let service = StatisticsService::new();
    let data = service.read(&*f.runner, &f.cwd, &request(), &signal()).await.unwrap();
    sample("statisticsSchema", &data);
    assert_eq!(data.commits.len(), 3);
    assert_eq!(
        data.months,
        [
            StatisticsMonth {
                month: "2025-02".to_owned(),
                count: 1
            },
            StatisticsMonth {
                month: "2025-03".to_owned(),
                count: 2
            },
        ]
    );
    assert_eq!(
        data.authors,
        [
            StatisticsAuthor {
                author: "Alice <alice@example.test>".to_owned(),
                count: 2
            },
            StatisticsAuthor {
                author: "Bob <bob@example.test>".to_owned(),
                count: 1
            },
        ]
    );
    assert_eq!(
        data.files
            .iter()
            .map(|file| (file.path.as_str(), file.commits.len()))
            .collect::<Vec<_>>(),
        [("README.md", 2), (UNUSUAL_PATH, 1)]
    );
    assert_eq!(data.head.as_deref(), Some(f.run(&["rev-parse", "HEAD"]).await.as_str()));
    assert!(!data.shallow);
    assert_eq!(
        (data.from.as_deref(), data.to.as_deref()),
        (Some("2025-02-01"), Some("2025-03-04"))
    );
    let filtered = service
        .read(&*f.runner, &f.cwd, &between("2025-03-03", "2025-03-03"), &signal())
        .await
        .unwrap();
    sample("statisticsSchema", &filtered);
    assert_eq!(
        filtered
            .commits
            .iter()
            .map(|commit| commit.subject.as_str())
            .collect::<Vec<_>>(),
        ["Update README"]
    );
    assert_eq!(f.run(&["show-ref"]).await, before);
    assert_eq!(f.run(&["status", "--porcelain"]).await, "");
}

#[tokio::test]
async fn handles_unborn_deleted_paths_renames_first_parent_merge_changes_and_head_cache_invalidation() {
    let f = Fixture::new().await;
    let service = StatisticsService::new();
    let unborn = service.read(&*f.runner, &f.cwd, &request(), &signal()).await.unwrap();
    assert!(unborn.commits.is_empty());
    assert_eq!(unborn.head, None);
    assert_eq!((unborn.from.as_deref(), unborn.to.as_deref()), (None, None));
    assert!(unborn.months.is_empty() && unborn.authors.is_empty() && unborn.files.is_empty());
    sample("statisticsSchema", &unborn);
    f.populate().await;
    service.read(&*f.runner, &f.cwd, &request(), &signal()).await.unwrap();
    f.run(&["mv", "README.md", "renamed.md"]).await;
    f.commit("Rename", "2025-04-01T00:00:00Z", None).await;
    f.run(&["checkout", "-qb", "topic"]).await;
    f.write("topic.txt", "topic");
    f.commit("Topic", "2025-04-02T00:00:00Z", None).await;
    f.run(&["checkout", "main"]).await;
    f.run(&["merge", "--no-ff", "--no-gpg-sign", "-m", "Merge topic", "topic"])
        .await;
    let data = service.read(&*f.runner, &f.cwd, &request(), &signal()).await.unwrap();
    let count: usize = f.run(&["rev-list", "--count", "HEAD"]).await.parse().unwrap();
    assert_eq!(data.commits.len(), count);
    assert_eq!(changes(&data, "README.md").map(Vec::len), Some(3));
    assert_eq!(changes(&data, "renamed.md").map(Vec::len), Some(1));
    assert_eq!(changes(&data, "topic.txt").map(Vec::len), Some(2));
    let recording = Recording::new(&f.runner);
    service.read(&recording, &f.cwd, &request(), &signal()).await.unwrap();
    assert!(!recording.any("log"));
    let refreshed = StatisticsRequest {
        refresh: true,
        ..request()
    };
    service.read(&recording, &f.cwd, &refreshed, &signal()).await.unwrap();
    assert!(recording.any("log"));
}

// The request rules only: who may send a statistics request, and what happens to a malformed
// response, is decided and tested in the IPC layer.
#[test]
fn rejects_invalid_ranges_and_read_identifiers() {
    let impossible = StatisticsRequest {
        from: Some("2025-02-30".to_owned()),
        ..request()
    };
    assert!(impossible.validate().is_err());
    assert!(between("2025-03-01", "2025-02-01").validate().is_err());
    let unnamed = StatisticsRequest {
        read_id: "bad".to_owned(),
        ..request()
    };
    assert!(unnamed.validate().is_err());
    assert!(request().validate().is_ok());
    assert!(between("2025-02-01", "2025-03-01").validate().is_ok());
    assert!(between("2024-02-29", "2024-02-29").validate().is_ok());
}

#[tokio::test]
async fn keeps_aliases_distinct_despite_mailmap_and_supports_detached_and_shallow_history() {
    let f = Fixture::new().await;
    f.populate().await;
    let mailmap = f.root.path().join("mailmap");
    std::fs::write(
        &mailmap,
        "Canonical <canonical@example.test> Alice <alice@example.test>\n",
    )
    .unwrap();
    f.run(&["config", "mailmap.file", &mailmap.to_string_lossy()]).await;
    f.commit("Alias", "2025-03-05T00:00:00Z", Some("Alice <alias@example.test>"))
        .await;
    f.run(&["checkout", "--detach"]).await;
    let service = StatisticsService::new();
    let data = service.read(&*f.runner, &f.cwd, &request(), &signal()).await.unwrap();
    let authors: Vec<&str> = data.authors.iter().map(|author| author.author.as_str()).collect();
    assert!(authors.contains(&"Alice <alice@example.test>"));
    assert!(authors.contains(&"Alice <alias@example.test>"));
    assert!(!authors.iter().any(|author| author.contains("Canonical")));
    let shallow = f.root.path().join("shallow");
    f.run(&[
        "clone",
        "--depth=1",
        &format!("file://{}", f.cwd.display()),
        &shallow.to_string_lossy(),
    ])
    .await;
    let partial = service.read(&*f.runner, &shallow, &request(), &signal()).await.unwrap();
    assert!(partial.shallow);
    assert_eq!(partial.commits.len(), 1);
    sample("statisticsSchema", &partial);
    let bare = f.root.path().join("bare.git");
    f.run(&["clone", "--bare", &f.cwd.to_string_lossy(), &bare.to_string_lossy()])
        .await;
    assert_eq!(
        service
            .read(&*f.runner, &bare, &request(), &signal())
            .await
            .unwrap()
            .commits
            .len(),
        4
    );
}

#[tokio::test]
async fn honors_cancellation_and_rejects_over_limit_logs_instead_of_publishing_partial_totals() {
    let f = Fixture::new().await;
    f.populate().await;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = StatisticsService::new()
        .read(&*f.runner, &f.cwd, &request(), &cancelled)
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
    let record = ["", &"a".repeat(40), "A", "a@test", "1738547200", "subject", ""].join("\0");
    let log = record.repeat(10_001);
    let over = parse_statistics_log(log.as_bytes(), &signal(), None).await.unwrap_err();
    assert_limit(&over, "10,000 commit limit");
    assert_eq!(
        parse_statistics_log(log.as_bytes(), &signal(), Some(StatisticsLimitScale::Two))
            .await
            .unwrap()
            .len(),
        10_001
    );
}

#[tokio::test]
async fn filters_author_dates_before_limits_and_diff_reads_including_old_dates_beyond_the_former_scan_cap() {
    let f = Fixture::new().await;
    f.populate_large().await;
    let service = StatisticsService::new();
    let recording = Recording::new(&f.runner);
    let over = service
        .read(&recording, &f.cwd, &request(), &signal())
        .await
        .unwrap_err();
    assert_limit(&over, "10,000 commit limit");
    assert!(!recording.any("--name-only"));
    recording.clear();
    let selected = service
        .read(&recording, &f.cwd, &between("2025-01-01", "2025-01-01"), &signal())
        .await
        .unwrap();
    let mut subjects: Vec<&str> = selected.commits.iter().map(|commit| commit.subject.as_str()).collect();
    subjects.sort_unstable();
    assert_eq!(subjects, ["Commit 0", "Commit 10004"]);
    let stdin = String::from_utf8(recording.stdin_of("--name-only").unwrap()).unwrap();
    assert_eq!(stdin.trim().split('\n').count(), 2);
    assert!(!recording.any("--format=%H%x00%at"));
    assert_eq!(
        service
            .read(&*f.runner, &f.cwd, &between("2027-01-01", "2027-01-02"), &signal())
            .await
            .unwrap()
            .commits
            .len(),
        0
    );
    let raised = StatisticsRequest {
        limit_scale: Some(StatisticsLimitScale::Two),
        ..request()
    };
    sample("statisticsRequestSchema", &raised);
    assert_eq!(
        service
            .read(&*f.runner, &f.cwd, &raised, &signal())
            .await
            .unwrap()
            .commits
            .len(),
        10_005
    );
    // A raised-limit cache cannot let a later standard request bypass its limit.
    let standard = service
        .read(&*f.runner, &f.cwd, &request(), &signal())
        .await
        .unwrap_err();
    assert_limit(&standard, "10,000 commit limit");
    let mut value = serde_json::to_value(request()).unwrap();
    value["limitScale"] = json!(1000);
    assert!(serde_json::from_value::<StatisticsRequest>(value).is_err());
}

/// Scale benchmark, run on request only:
///
/// ```text
/// cargo test -p git-workbench-core --release \
///     repositories::statistics::tests::p14_statistics_cold_and_warm_budgets_on_100k_commits -- --ignored --nocapture
/// ```
///
/// The timings are printed, and also written to `$P14_REPORT_DIR/statistics-scale.json` when that
/// variable names a directory.
#[tokio::test]
#[ignore = "scale benchmark: builds a history of 100,000 commits"]
async fn p14_statistics_cold_and_warm_budgets_on_100k_commits() {
    let root = temporary_directory("workbench-p14-statistics-");
    let runner = crate::testing::test_runner();
    let run = |args: Vec<String>, options: RunOptions| {
        let runner = Arc::clone(&runner);
        async move { runner.run(&args, options).await.unwrap() }
    };
    run(git_args!["init", "-q", "-b", "main"], RunOptions::new(root.path())).await;
    let mut source = String::new();
    for index in 0..100_000_u64 {
        let message = format!("Revision {index}");
        source.push_str(&format!(
            "commit refs/heads/main\ncommitter Scale Author <scale@example.test> {} +0000\ndata {}\n{message}\n\n",
            1_700_000_000 + index,
            message.len()
        ));
    }
    run(
        git_args!["fast-import", "--quiet"],
        RunOptions::new(root.path()).stdin(source).timeout_ms(120_000),
    )
    .await;
    let statistics = StatisticsService::new();
    let request = StatisticsRequest {
        limit_scale: Some(StatisticsLimitScale::Ten),
        ..request()
    };
    let start = std::time::Instant::now();
    let cold = statistics
        .read(&*runner, root.path(), &request, &signal())
        .await
        .unwrap();
    let cold_ms = start.elapsed().as_secs_f64() * 1000.0;
    let warm_start = std::time::Instant::now();
    let warm = statistics
        .read(&*runner, root.path(), &request, &signal())
        .await
        .unwrap();
    let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    let report = serde_json::to_string_pretty(&json!({
        "commits": cold.commits.len(),
        "coldMs": cold_ms,
        "warmMs": warm_ms,
        "files": 0,
        "limitScale": 10,
    }))
    .unwrap();
    println!("{report}");
    if let Some(directory) = std::env::var_os("P14_REPORT_DIR").filter(|value| !value.is_empty()) {
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(PathBuf::from(directory).join("statistics-scale.json"), &report).unwrap();
    }
    assert_eq!(cold.commits.len(), 100_000);
    assert_eq!(warm.commits, cold.commits);
    assert!(cold_ms < 15_000.0, "cold read took {cold_ms} ms");
    assert!(warm_ms < 3_000.0, "warm read took {warm_ms} ms");
}

#[tokio::test]
async fn a_date_outside_four_digit_years_runs_into_the_month_limit() {
    let f = Fixture::new().await;
    f.populate().await;
    let head = f.run(&["rev-parse", "HEAD"]).await;
    let raw = f.run(&["cat-file", "commit", &head]).await;
    // An author time in the year 10000, which Git stores and reports like any other number.
    let hostile: String = raw
        .split('\n')
        .map(|line| {
            if line.starts_with("author ") {
                "author Alice <alice@example.test> 253402300800 +0000".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let crafted = f
        .run_with(
            &["hash-object", "-w", "-t", "commit", "--stdin"],
            RunOptions::new(&f.cwd).stdin(format!("{hostile}\n")),
        )
        .await;
    f.run(&["update-ref", "refs/heads/main", &crafted]).await;
    let service = StatisticsService::new();
    let error = service
        .read(&*f.runner, &f.cwd, &request(), &signal())
        .await
        .unwrap_err();
    assert_limit(&error, "12,000-month safety limit");
    // A range with a first day leaves the crafted commit out: its text sorts before every
    // four-digit year.
    let bounded = service
        .read(&*f.runner, &f.cwd, &between("2025-01-01", "2025-12-31"), &signal())
        .await
        .unwrap();
    assert_eq!(bounded.commits.len(), 2);
    assert!(bounded.commits.iter().all(|commit| commit.date.starts_with("2025-")));
}

#[tokio::test]
async fn parses_headers_and_paths_without_touching_file_name_white_space() {
    let oid = "b".repeat(40);
    let second = "c".repeat(64);
    let log = format!(
        "\0{oid}\0Ada L\0ada@example.test\01738547200\0A subject\0\n lead.txt\0docs/caf\u{e9}\nnotes.txt \0\0{second}\0\0\0-86400\0\0"
    );
    let entries = parse_statistics_log(log.as_bytes(), &signal(), None).await.unwrap();
    assert_eq!(
        entries,
        [
            StatisticsEntry {
                oid: oid.clone(),
                author: "Ada L <ada@example.test>".to_owned(),
                date: "2025-02-03".to_owned(),
                subject: "A subject".to_owned(),
                paths: vec![" lead.txt".to_owned(), "docs/caf\u{e9}\nnotes.txt ".to_owned()],
            },
            StatisticsEntry {
                oid: second,
                author: " <>".to_owned(),
                date: "1969-12-31".to_owned(),
                subject: String::new(),
                paths: Vec::new(),
            },
        ]
    );
    assert!(parse_statistics_log(b"", &signal(), None).await.unwrap().is_empty());
    for malformed in [
        format!("x\0{oid}\0A\0a\01\0s\0"),
        format!("\0{}\0A\0a\01\0s\0", "B".repeat(40)),
        format!("\0{oid}\0A\0a\0soon\0s\0"),
        format!("\0{oid}\0A\0a\099999999999999999\0s\0"),
        format!("\0{oid}\0A"),
        format!("\0{oid}\0A\0a\01"),
    ] {
        let error = parse_statistics_log(malformed.as_bytes(), &signal(), None)
            .await
            .unwrap_err();
        assert!(!error.is_expected(), "{malformed:?}");
    }
    // File changes are bounded separately from commits.
    let mut many = format!("\0{oid}\0A\0a\01\0s\0\n");
    for index in 0..100_001 {
        many.push_str(&format!("f{index}\0"));
    }
    let over = parse_statistics_log(many.as_bytes(), &signal(), None)
        .await
        .unwrap_err();
    assert_limit(&over, "100,000 file-change limit");
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(parse_statistics_log(log.as_bytes(), &cancelled, None)
        .await
        .unwrap_err()
        .is_cancelled());
}

#[test]
fn converts_numbers_and_dates_as_javascript_does() {
    assert_eq!(js_number("1738547200"), 1_738_547_200.0);
    assert_eq!(js_number(" -12\n"), -12.0);
    assert_eq!(js_number(""), 0.0);
    assert_eq!(js_number("+010"), 10.0);
    assert_eq!(js_number("1e3"), 1000.0);
    assert_eq!(js_number("0x1F"), 31.0);
    assert_eq!(js_number("Infinity"), f64::INFINITY);
    for text in [
        "soon", "12abc", "1_000", "nan", "inf", "infinity", "-", ".", "0x", "1 2", "--1",
    ] {
        assert!(js_number(text).is_nan(), "{text}");
    }
    assert_eq!(js_string(2025.0), "2025");
    assert_eq!(js_string(-0.0), "0");
    assert_eq!(js_string(-271.0), "-271");
    assert_eq!(js_string(f64::NAN), "NaN");
    assert_eq!(utf16_slice("2025-02-03", 5, 7), "02");
    assert_eq!(utf16_slice("2025", 5, 7), "");

    assert_eq!(utc_day(0.0).as_deref(), Some("1970-01-01"));
    assert_eq!(utc_day(-1.0).as_deref(), Some("1969-12-31"));
    assert_eq!(utc_day(951_782_400.0).as_deref(), Some("2000-02-29"));
    assert_eq!(utc_day(1_738_375_200.0).as_deref(), Some("2025-02-01"));
    assert_eq!(utc_day(253_402_300_799.0).as_deref(), Some("9999-12-31"));
    assert_eq!(utc_day(-62_167_219_200.0).as_deref(), Some("0000-01-01"));
    // Outside the four-digit years JavaScript prints a sign and six digits; ten characters remain.
    assert_eq!(utc_day(253_402_300_800.0).as_deref(), Some("+010000-01"));
    assert_eq!(utc_day(-62_167_219_201.0).as_deref(), Some("-000001-12"));
    assert_eq!(utc_day(8_640_000_000_000.0).as_deref(), Some("+275760-09"));
    assert_eq!(utc_day(8_640_000_000_001.0), None);
    assert_eq!(utc_day(f64::NAN), None);
    // Every day of four centuries agrees with an independent calendar implementation.
    let mut date = time::Date::from_calendar_date(1900, time::Month::January, 1).unwrap();
    let mut seconds = date.midnight().assume_utc().unix_timestamp();
    while date.year() < 2300 {
        let expected = format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day());
        assert_eq!(utc_day(seconds as f64 + 86_399.0).as_deref(), Some(expected.as_str()));
        date = date.next_day().unwrap();
        seconds += 86_400;
    }

    assert_eq!(grouped(999), "999");
    assert_eq!(grouped(10_000), "10,000");
    assert_eq!(grouped(1_000_000), "1,000,000");
    assert_eq!(
        limit("path", 2_000).to_string(),
        "Statistics exceed the 2,000 path limit for this date range. Narrow the range or increase the Computation limit."
    );
}

#[test]
fn limits_scale_in_the_fixed_steps_of_the_contract() {
    assert_eq!(
        statistics_limits(None),
        StatisticsLimits {
            commits: 10_000,
            paths: 2_000,
            changes: 100_000,
            output_bytes: 16 * 1024 * 1024,
            timeout_ms: 23_000,
        }
    );
    assert_eq!(
        statistics_limits(Some(StatisticsLimitScale::One)),
        statistics_limits(None)
    );
    assert_eq!(
        statistics_limits(Some(StatisticsLimitScale::Ten)),
        StatisticsLimits {
            commits: 100_000,
            paths: 20_000,
            changes: 1_000_000,
            output_bytes: 160 * 1024 * 1024,
            timeout_ms: 95_000,
        }
    );
    for (text, scale) in [
        ("1", StatisticsLimitScale::One),
        ("2", StatisticsLimitScale::Two),
        ("5", StatisticsLimitScale::Five),
        ("10", StatisticsLimitScale::Ten),
        ("5.0", StatisticsLimitScale::Five),
    ] {
        assert_eq!(serde_json::from_str::<StatisticsLimitScale>(text).unwrap(), scale);
        assert_eq!(serde_json::to_string(&scale).unwrap(), scale.factor().to_string());
        sample("statisticsLimitScaleSchema", &scale);
    }
    for text in ["0", "3", "-1", "2.5", "1000", "\"2\"", "null", "true"] {
        assert!(serde_json::from_str::<StatisticsLimitScale>(text).is_err(), "{text}");
    }
}

#[test]
fn statistics_requests_follow_the_contract() {
    let id = format!("repo-{}", "a".repeat(64));
    let read_id = "123e4567-e89b-42d3-a456-426614174000";
    let parse = |value: serde_json::Value| serde_json::from_value::<StatisticsRequest>(value);
    let valid =
        parse(json!({ "id": id, "readId": read_id, "from": null, "to": "2025-03-01", "refresh": true })).unwrap();
    assert!(valid.validate().is_ok());
    assert_eq!(valid.limit_scale, None);
    sample("statisticsRequestSchema", &valid);
    sample("statisticsRequestSchema", &between("2024-02-29", "2025-01-01"));
    // Nullable fields must be present, the scale may be absent but not null, and the object is strict.
    assert!(parse(json!({ "id": id, "readId": read_id, "to": null, "refresh": false })).is_err());
    assert!(parse(json!({ "id": id, "readId": read_id, "from": null, "refresh": false })).is_err());
    assert!(parse(json!({ "id": id, "readId": read_id, "from": null, "to": null })).is_err());
    assert!(parse(
        json!({ "id": id, "readId": read_id, "from": null, "to": null, "refresh": false, "limitScale": null })
    )
    .is_err());
    assert!(
        parse(json!({ "id": id, "readId": read_id, "from": null, "to": null, "refresh": false, "all": true })).is_err()
    );
    let invalid = |change: &dyn Fn(&mut StatisticsRequest)| {
        let mut request = request();
        change(&mut request);
        request.validate().is_err()
    };
    assert!(invalid(&|request| request.id = "repo-1".to_owned()));
    assert!(invalid(&|request| request.from = Some("2025-2-1".to_owned())));
    assert!(invalid(&|request| request.to = Some("2025-13-01".to_owned())));
    assert!(invalid(&|request| request.to = Some("2023-02-29".to_owned())));
    assert!(invalid(&|request| request.from = Some("1900-02-29".to_owned())));
    assert!(invalid(&|request| request.from = Some("2025-04-31".to_owned())));
    assert!(invalid(&|request| request.from = Some(String::new())));
    assert!(invalid(&|request| request.from = Some("2025-03-01\n".to_owned())));
    assert!(!invalid(&|request| request.from = Some("2000-02-29".to_owned())));
    assert!(!invalid(&|request| request.to = Some("0000-02-29".to_owned())));
    // The contract's UUID is stricter than eight-four-four-four-twelve hexadecimal digits.
    for read_id in [
        "123e4567-e89b-12d3-a456-426614174000",
        "123E4567-E89B-82D3-B456-426614174000",
        "00000000-0000-0000-0000-000000000000",
        "ffffffff-ffff-ffff-ffff-ffffffffffff",
    ] {
        assert!(!invalid(&|request| request.read_id = read_id.to_owned()), "{read_id}");
    }
    for read_id in [
        "123e4567-e89b-02d3-a456-426614174000",
        "123e4567-e89b-92d3-a456-426614174000",
        "123e4567-e89b-42d3-7456-426614174000",
        "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
        "123e4567e89b42d3a456426614174000",
        "123e4567-e89b-42d3-a456-42661417400g",
    ] {
        assert!(invalid(&|request| request.read_id = read_id.to_owned()), "{read_id}");
    }
    let cancel: StatisticsCancel = serde_json::from_value(json!({ "id": id, "readId": read_id })).unwrap();
    assert!(cancel.validate().is_ok());
    sample("statisticsCancelSchema", &cancel);
    assert!(StatisticsCancel {
        read_id: "bad".to_owned(),
        ..cancel.clone()
    }
    .validate()
    .is_err());
    assert!(serde_json::from_value::<StatisticsCancel>(json!({ "id": id, "readId": read_id, "from": null })).is_err());
}

#[test]
fn remembers_the_two_most_recent_values() {
    let mut recent: Recent<&str, u32> = Recent::default();
    recent.insert("a", 1);
    recent.insert("b", 2);
    assert_eq!((recent.get(&"a"), recent.get(&"b")), (Some(&1), Some(&2)));
    // Room is made before the key is looked at: refreshing the newer value drops the older one.
    recent.insert("b", 3);
    assert_eq!((recent.get(&"a"), recent.get(&"b")), (None, Some(&3)));
    recent.insert("c", 4);
    recent.insert("d", 5);
    assert_eq!(
        (recent.get(&"b"), recent.get(&"c"), recent.get(&"d")),
        (None, Some(&4), Some(&5))
    );
    recent.remove(&"c");
    assert_eq!(recent.get(&"c"), None);
    recent.clear();
    assert_eq!(recent.get(&"d"), None);
}

#[test]
fn refuses_results_the_contract_would_reject() {
    let commit = StatisticsCommit {
        oid: "a".repeat(40),
        author: "A <a@example.test>".to_owned(),
        date: "2025-02-01".to_owned(),
        subject: "subject".to_owned(),
    };
    let consistent = Statistics {
        head: Some("a".repeat(40)),
        shallow: false,
        from: Some("2025-02-01".to_owned()),
        to: Some("2025-02-01".to_owned()),
        commits: vec![commit.clone()],
        months: vec![StatisticsMonth {
            month: "2025-02".to_owned(),
            count: 1,
        }],
        authors: vec![StatisticsAuthor {
            author: commit.author.clone(),
            count: 1,
        }],
        files: vec![StatisticsFile {
            path: "file".to_owned(),
            commits: vec![0],
        }],
    };
    assert!(check_contract(&consistent).is_ok());
    let broken = |change: &dyn Fn(&mut Statistics)| {
        let mut statistics = consistent.clone();
        change(&mut statistics);
        check_contract(&statistics).is_err_and(|error| !error.is_expected())
    };
    assert!(broken(&|statistics| statistics.head = Some(String::new())));
    assert!(broken(&|statistics| statistics.from = Some("+010000-01".to_owned())));
    assert!(broken(&|statistics| statistics.commits[0].subject = "s".repeat(4097)));
    assert!(broken(
        &|statistics| statistics.commits[0].date = "2025-02-30".to_owned()
    ));
    assert!(broken(&|statistics| statistics.months[0].month = "2025-13".to_owned()));
    assert!(broken(&|statistics| statistics.months[0].count = 2));
    assert!(broken(&|statistics| statistics.authors[0].count = 0));
    assert!(broken(&|statistics| statistics.files[0].commits = vec![1]));
    assert!(broken(&|statistics| statistics.files[0].path = String::new()));
    assert!(!broken(
        &|statistics| statistics.commits[0].subject = "\u{1F600}".repeat(4096)
    ));
    assert!(broken(
        &|statistics| statistics.commits[0].subject = "\u{1F600}".repeat(4097)
    ));
}

#[test]
fn orders_text_without_regard_to_case() {
    let mut names = vec!["b.txt", "A.txt", "a.txt", "B.txt", "_c", "Zeta/α"];
    names.sort_by(|left, right| compare_text(left, right));
    assert_eq!(names, ["_c", "A.txt", "a.txt", "B.txt", "b.txt", "Zeta/α"]);
}

/// The facade runs requests on a multi-threaded runtime, which needs futures that are `Send`,
/// and shares one service between them.
#[test]
fn futures_can_move_between_threads() {
    fn assert_send<T: Send>(_: &T) {}
    fn assert_shared<T: Send + Sync>(_: &T) {}
    let runner = crate::testing::test_runner();
    let service = StatisticsService::new();
    let (request, cancel) = (request(), signal());
    assert_shared(&service);
    assert_send(&service.read(&*runner, Path::new("."), &request, &cancel));
    assert_send(&parse_statistics_log(b"", &cancel, None));
}
