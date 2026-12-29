use std::path::PathBuf;

use serde_json::{json, Value};

use super::*;
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, TempRepo};

/// A release finish after its first merge, exactly as the original backend stored it.
const RELEASE_DOCUMENT: &str = concat!(
    r#"{"version":1,"config":{"productionBranch":"main","developBranch":"develop","featurePrefix":"feature/","#,
    r#""releasePrefix":"release/","hotfixPrefix":"hotfix/","tagPrefix":"v"},"source":{"type":"release","#,
    r#""name":"1.2.0","fullName":"refs/heads/release/1.2.0","baseBranch":"develop","#,
    r#""target":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isHead":true},"noFastForward":false,"keepBranch":true,"#,
    r#""tagMessage":"release 1.2.0\n\n\"quoted\" — ünïcödé 😀\ttab","tag":"v1.2.0","targets":[{"branch":"main","#,
    r#""before":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","result":"cccccccccccccccccccccccccccccccccccccccc"},"#,
    r#"{"branch":"develop","before":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","#,
    r#""result":null}],"next":1,"tagged":false}"#
);

/// A feature finish before its only merge, without a tag or a tag prefix.
const FEATURE_DOCUMENT: &str = concat!(
    r#"{"version":1,"config":{"productionBranch":"main","developBranch":"develop","featurePrefix":"feature/","#,
    r#""releasePrefix":"release/","hotfixPrefix":"hotfix/"},"source":{"type":"feature","name":"login","#,
    r#""fullName":"refs/heads/feature/login","baseBranch":"develop","#,
    r#""target":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isHead":false},"noFastForward":true,"keepBranch":false,"#,
    r#""tagMessage":"","tag":null,"targets":[{"branch":"develop","#,
    r#""before":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","result":null}],"next":0,"tagged":false}"#
);

fn config() -> RepositoryGitFlowConfig {
    RepositoryGitFlowConfig {
        production_branch: "main".into(),
        develop_branch: "develop".into(),
        feature_prefix: "feature/".into(),
        release_prefix: "release/".into(),
        hotfix_prefix: "hotfix/".into(),
        tag_prefix: Some("v".into()),
    }
}

fn release() -> GitFlowJournal {
    GitFlowJournal {
        config: config(),
        source: RepositoryGitFlowBranch {
            kind: RepositoryGitFlowType::Release,
            name: "1.2.0".into(),
            full_name: "refs/heads/release/1.2.0".into(),
            base_branch: "develop".into(),
            target: "a".repeat(40),
            is_head: true,
        },
        no_fast_forward: false,
        keep_branch: true,
        tag_message: "release 1.2.0\n\n\"quoted\" — ünïcödé 😀\ttab".into(),
        tag: Some("v1.2.0".into()),
        targets: vec![
            GitFlowJournalTarget {
                branch: "main".into(),
                before: "b".repeat(40),
                result: Some("c".repeat(40)),
            },
            GitFlowJournalTarget {
                branch: "develop".into(),
                before: "d".repeat(64),
                result: None,
            },
        ],
        next: 1,
        tagged: false,
    }
}

fn feature() -> GitFlowJournal {
    GitFlowJournal {
        config: RepositoryGitFlowConfig {
            tag_prefix: None,
            ..config()
        },
        source: RepositoryGitFlowBranch {
            kind: RepositoryGitFlowType::Feature,
            name: "login".into(),
            full_name: "refs/heads/feature/login".into(),
            base_branch: "develop".into(),
            target: "a".repeat(40),
            is_head: false,
        },
        no_fast_forward: true,
        keep_branch: false,
        tag_message: String::new(),
        tag: None,
        targets: vec![GitFlowJournalTarget {
            branch: "develop".into(),
            before: "b".repeat(40),
            result: None,
        }],
        next: 0,
        tagged: false,
    }
}

fn journal_path(git_dir: &std::path::Path) -> PathBuf {
    git_dir.join(GIT_FLOW_JOURNAL_FILE)
}

fn entries(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

async fn unreadable_message(git_dir: &std::path::Path) -> String {
    let error = read_git_flow_journal(git_dir).await.unwrap_err();
    assert!(!error.is_expected(), "{error:?}");
    error.to_string()
}

const UNREADABLE: &str = "The saved Git-flow finish could not be read. Its branches and tags have been retained.";

#[tokio::test]
async fn stores_the_journal_in_the_git_directory_and_reads_it_back() {
    let repository = TempRepo::with_commit().await;
    let git_dir = repository.git_dir();
    assert_eq!(read_git_flow_journal(&git_dir).await.unwrap(), None);

    write_git_flow_journal(&git_dir, &release()).await.unwrap();
    assert_eq!(read_git_flow_journal(&git_dir).await.unwrap(), Some(release()));
    assert_eq!(
        journal_path(&git_dir).file_name().unwrap(),
        "git-workbench-gitflow-finish.json"
    );
    // Git itself is not disturbed by the extra file.
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    // Progress replaces the previous journal.
    let mut advanced = release();
    advanced.targets[1].result = Some("e".repeat(64));
    advanced.next = 2;
    advanced.tagged = true;
    write_git_flow_journal(&git_dir, &advanced).await.unwrap();
    assert_eq!(read_git_flow_journal(&git_dir).await.unwrap(), Some(advanced));

    clear_git_flow_journal(&git_dir).await.unwrap();
    assert_eq!(read_git_flow_journal(&git_dir).await.unwrap(), None);
    // Clearing twice is harmless.
    clear_git_flow_journal(&git_dir).await.unwrap();
}

#[tokio::test]
async fn writes_the_same_document_the_original_backend_wrote() {
    let directory = temporary_directory("git-workbench-gitflow-");
    write_git_flow_journal(directory.path(), &release()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(journal_path(directory.path())).unwrap(),
        RELEASE_DOCUMENT
    );
    write_git_flow_journal(directory.path(), &feature()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(journal_path(directory.path())).unwrap(),
        FEATURE_DOCUMENT
    );
    // Only the journal is left behind: no unfinished copy.
    assert_eq!(entries(directory.path()), [GIT_FLOW_JOURNAL_FILE]);
}

#[tokio::test]
async fn reads_a_journal_the_original_backend_wrote() {
    let directory = temporary_directory("git-workbench-gitflow-");
    std::fs::write(journal_path(directory.path()), RELEASE_DOCUMENT).unwrap();
    assert_eq!(read_git_flow_journal(directory.path()).await.unwrap(), Some(release()));
    std::fs::write(journal_path(directory.path()), FEATURE_DOCUMENT).unwrap();
    assert_eq!(read_git_flow_journal(directory.path()).await.unwrap(), Some(feature()));
    // Key order and white space are not part of the format.
    let reordered: Value = serde_json::from_str(RELEASE_DOCUMENT).unwrap();
    std::fs::write(
        journal_path(directory.path()),
        serde_json::to_string_pretty(&reordered).unwrap(),
    )
    .unwrap();
    assert_eq!(read_git_flow_journal(directory.path()).await.unwrap(), Some(release()));
}

#[cfg(unix)]
#[tokio::test]
async fn keeps_the_journal_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;

    let directory = temporary_directory("git-workbench-gitflow-");
    write_git_flow_journal(directory.path(), &feature()).await.unwrap();
    let mode = std::fs::metadata(journal_path(directory.path()))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn refuses_a_journal_that_cannot_be_trusted_without_removing_it() {
    let directory = temporary_directory("git-workbench-gitflow-");
    let path = journal_path(directory.path());
    let document: Value = serde_json::from_str(RELEASE_DOCUMENT).unwrap();
    let altered = |change: &dyn Fn(&mut Value)| {
        let mut value = document.clone();
        change(&mut value);
        value.to_string()
    };
    let rejected = [
        String::new(),
        "not json".to_owned(),
        "null".to_owned(),
        "[]".to_owned(),
        format!("\u{feff}{RELEASE_DOCUMENT}"),
        altered(&|value| value["version"] = json!(2)),
        altered(&|value| value["version"] = json!("1")),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("version");
        }),
        altered(&|value| value["extra"] = json!(true)),
        altered(&|value| value["config"]["extra"] = json!(true)),
        altered(&|value| value["config"]["productionBranch"] = json!("-option")),
        altered(&|value| value["config"]["developBranch"] = json!("")),
        altered(&|value| value["config"]["featurePrefix"] = json!("feature")),
        altered(&|value| value["config"]["releasePrefix"] = json!("/release/")),
        altered(&|value| value["config"]["hotfixPrefix"] = json!("-hotfix/")),
        altered(&|value| value["config"]["hotfixPrefix"] = json!("hot\u{7}fix/")),
        altered(&|value| value["config"]["featurePrefix"] = json!(format!("{}/", "f".repeat(128)))),
        altered(&|value| value["config"]["tagPrefix"] = json!("v".repeat(129))),
        altered(&|value| value["config"]["tagPrefix"] = Value::Null),
        altered(&|value| value["source"]["type"] = json!("bugfix")),
        altered(&|value| value["source"]["name"] = json!("line\nbreak")),
        altered(&|value| value["source"]["fullName"] = json!("refs/tags/1.2.0")),
        altered(&|value| value["source"]["fullName"] = json!(format!("refs/heads/{}", "n".repeat(32_758)))),
        altered(&|value| value["source"]["baseBranch"] = json!("b".repeat(256))),
        altered(&|value| value["source"]["target"] = json!("HEAD")),
        altered(&|value| value["source"]["isHead"] = json!("yes")),
        altered(&|value| {
            value["source"].as_object_mut().unwrap().remove("isHead");
        }),
        altered(&|value| value["noFastForward"] = Value::Null),
        altered(&|value| value["tagMessage"] = json!("m".repeat(65_537))),
        altered(&|value| value["tag"] = json!("-v1")),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("tag");
        }),
        altered(&|value| value["targets"] = json!([])),
        altered(&|value| {
            let first = value["targets"][0].clone();
            value["targets"].as_array_mut().unwrap().push(first);
        }),
        altered(&|value| value["targets"][0]["branch"] = json!("")),
        altered(&|value| value["targets"][0]["before"] = json!("b".repeat(39))),
        altered(&|value| value["targets"][0]["result"] = json!("C".repeat(40))),
        altered(&|value| {
            value["targets"][1].as_object_mut().unwrap().remove("result");
        }),
        altered(&|value| value["targets"][1]["extra"] = json!(1)),
        altered(&|value| value["next"] = json!(3)),
        altered(&|value| value["next"] = json!(-1)),
        altered(&|value| value["next"] = json!(0.5)),
        altered(&|value| value["tagged"] = json!(0)),
    ];
    for content in &rejected {
        std::fs::write(&path, content).unwrap();
        assert_eq!(unreadable_message(directory.path()).await, UNREADABLE, "{content}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), *content);
    }

    // The bounds themselves are still accepted.
    let accepted = [
        altered(&|value| value["config"]["featurePrefix"] = json!(format!("{}/", "f".repeat(127)))),
        altered(&|value| value["config"]["tagPrefix"] = json!("v".repeat(128))),
        altered(&|value| value["config"]["tagPrefix"] = json!("")),
        altered(&|value| value["source"]["fullName"] = json!(format!("refs/heads/{}", "n".repeat(32_757)))),
        altered(&|value| value["tagMessage"] = json!("m".repeat(65_536))),
        altered(&|value| value["next"] = json!(2)),
        altered(&|value| value["version"] = json!(1.0)),
    ];
    for content in &accepted {
        std::fs::write(&path, content).unwrap();
        assert!(
            read_git_flow_journal(directory.path()).await.unwrap().is_some(),
            "{content}"
        );
    }
}

#[tokio::test]
async fn refuses_a_journal_that_is_not_a_bounded_regular_file() {
    let directory = temporary_directory("git-workbench-gitflow-");
    let path = journal_path(directory.path());

    std::fs::create_dir(&path).unwrap();
    assert_eq!(unreadable_message(directory.path()).await, UNREADABLE);
    std::fs::remove_dir(&path).unwrap();

    // A valid document padded past the limit is not read at all.
    let padded = format!("{RELEASE_DOCUMENT}{}", " ".repeat(256 * 1024));
    std::fs::write(&path, &padded).unwrap();
    assert_eq!(unreadable_message(directory.path()).await, UNREADABLE);
    let at_limit = format!("{RELEASE_DOCUMENT}{}", " ".repeat(256 * 1024 - RELEASE_DOCUMENT.len()));
    std::fs::write(&path, &at_limit).unwrap();
    assert_eq!(read_git_flow_journal(directory.path()).await.unwrap(), Some(release()));

    #[cfg(unix)]
    {
        // A link planted in the Git directory is never followed, wherever it points.
        std::fs::remove_file(&path).unwrap();
        let elsewhere = directory.path().join("elsewhere.json");
        std::fs::write(&elsewhere, RELEASE_DOCUMENT).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(unreadable_message(directory.path()).await, UNREADABLE);
    }

    // A Git directory that does not exist has no journal.
    assert_eq!(
        read_git_flow_journal(&directory.path().join("absent")).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn refuses_to_write_an_invalid_journal_and_leaves_the_previous_one() {
    let directory = temporary_directory("git-workbench-gitflow-");
    write_git_flow_journal(directory.path(), &feature()).await.unwrap();

    let mut invalid = feature();
    invalid.targets.clear();
    let error = write_git_flow_journal(directory.path(), &invalid).await.unwrap_err();
    assert!(!error.is_expected());
    let mut invalid = feature();
    invalid.next = 3;
    assert!(write_git_flow_journal(directory.path(), &invalid).await.is_err());
    let mut invalid = feature();
    invalid.source.target = "HEAD".into();
    assert!(write_git_flow_journal(directory.path(), &invalid).await.is_err());
    let mut invalid = feature();
    invalid.config.feature_prefix = "feature".into();
    assert!(write_git_flow_journal(directory.path(), &invalid).await.is_err());

    assert_eq!(read_git_flow_journal(directory.path()).await.unwrap(), Some(feature()));
    assert_eq!(entries(directory.path()), [GIT_FLOW_JOURNAL_FILE]);
}

#[tokio::test]
async fn a_failed_write_leaves_no_unfinished_copy() {
    let directory = temporary_directory("git-workbench-gitflow-");
    // The journal's place is taken by a directory that is not empty, so the final rename fails.
    std::fs::create_dir(journal_path(directory.path())).unwrap();
    std::fs::write(journal_path(directory.path()).join("occupant"), "").unwrap();
    let error = write_git_flow_journal(directory.path(), &feature()).await.unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(entries(directory.path()), [GIT_FLOW_JOURNAL_FILE]);

    // A Git directory that does not exist is not created.
    let absent = directory.path().join("absent");
    assert!(write_git_flow_journal(&absent, &feature())
        .await
        .unwrap_err()
        .is_not_found());
    assert!(!absent.exists());
    clear_git_flow_journal(&absent).await.unwrap();
}

#[test]
fn validates_prefixes_like_the_contract() {
    for prefix in ["feature/", "f/", "a/b/", "ünï/", "with space/"] {
        assert!(is_git_flow_prefix(prefix), "{prefix:?}");
        sample("repositoryGitFlowPrefixSchema", &prefix);
    }
    for prefix in ["", "/", "feature", "/feature/", "-feature/", "fea\tture/", "del\u{7f}/"] {
        assert!(!is_git_flow_prefix(prefix), "{prefix:?}");
    }
    // The bound is in code points.
    assert!(is_git_flow_prefix(&format!("{}/", "😀".repeat(127))));
    assert!(!is_git_flow_prefix(&format!("{}/", "😀".repeat(128))));
}

#[test]
fn contract_types_serialize_as_the_schemas_expect() {
    let with_prefix = sample("repositoryGitFlowConfigSchema", &config());
    assert_eq!(with_prefix["tagPrefix"], "v");
    let without_prefix = sample(
        "repositoryGitFlowConfigSchema",
        &RepositoryGitFlowConfig {
            tag_prefix: None,
            ..config()
        },
    );
    assert!(without_prefix.get("tagPrefix").is_none());
    assert!(config().is_valid());

    for journal in [release(), feature()] {
        assert!(journal.source.is_valid());
        let value = sample("repositoryGitFlowBranchSchema", &journal.source);
        assert_eq!(
            serde_json::from_value::<RepositoryGitFlowBranch>(value).unwrap(),
            journal.source
        );
    }
    let hotfix = RepositoryGitFlowBranch {
        kind: RepositoryGitFlowType::Hotfix,
        name: "1.2.1".into(),
        full_name: "refs/heads/hotfix/1.2.1".into(),
        base_branch: "main".into(),
        target: "f".repeat(64),
        is_head: false,
    };
    assert_eq!(
        sample("repositoryGitFlowBranchSchema", &hotfix),
        json!({
            "type": "hotfix",
            "name": "1.2.1",
            "fullName": "refs/heads/hotfix/1.2.1",
            "baseBranch": "main",
            "target": "f".repeat(64),
            "isHead": false,
        })
    );
    for (kind, text) in [
        (RepositoryGitFlowType::Feature, "feature"),
        (RepositoryGitFlowType::Release, "release"),
        (RepositoryGitFlowType::Hotfix, "hotfix"),
    ] {
        assert_eq!(sample("repositoryGitFlowTypeSchema", &kind), text);
    }
    assert!(
        serde_json::from_value::<RepositoryGitFlowConfig>(json!({
            "productionBranch": "main",
            "developBranch": "develop",
            "featurePrefix": "feature/",
            "releasePrefix": "release/",
            "hotfixPrefix": "hotfix/",
            "tagPrefix": null,
        }))
        .is_err(),
        "an optional field is absent or a string, never null"
    );
}

/// The answer is the reader's own, for the journal as it will be when every result is in it.
#[tokio::test]
async fn a_journal_fits_when_its_reader_accepts_it_completed() {
    let directory = temporary_directory("git-workbench-gitflow-");
    let mut completed = release();
    completed.targets[1].result = Some("e".repeat(64));
    completed.tag_message.clear();
    write_git_flow_journal(directory.path(), &completed).await.unwrap();
    let size = std::fs::metadata(journal_path(directory.path())).unwrap().len();
    // A control character takes six bytes, so the limit is reached before the message's own.
    let room = 256 * 1024 - usize::try_from(size).unwrap();
    for (extra, fits) in [(0, true), (1, false)] {
        let text = "\u{1}".repeat(room / 6) + &"x".repeat(room % 6 + extra);
        completed.tag_message = text;
        let mut started = completed.clone();
        for target in &mut started.targets {
            target.result = None;
        }
        assert_eq!(started.fits_when_completed().unwrap(), fits);
        write_git_flow_journal(directory.path(), &completed).await.unwrap();
        assert_eq!(read_git_flow_journal(directory.path()).await.is_ok(), fits);
    }
}
