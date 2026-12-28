use std::path::Path;

use serde_json::{json, Value};

use super::*;
use crate::git::{GitRun, RunOptions};
use crate::testing::{isolated_environment, temporary_directory, TempRepo};

/// The name the test harness gives [`sequence_editor_entry`].
fn entry_test_name() -> String {
    let module = module_path!();
    let within_crate = module.split_once("::").map_or(module, |(_, rest)| rest);
    format!("{within_crate}::sequence_editor_entry")
}

/// The editor command for this crate's tests. A test binary is not the application, so Git is
/// told to start the test binary on exactly one test, [`sequence_editor_entry`], which hands the
/// rest of the command line to [`run`] the way `main` does.
pub(crate) fn harness_editor() -> Result<EditorCommand> {
    let application = EditorCommand::application()?;
    let mut arguments = vec![
        entry_test_name(),
        "--exact".to_owned(),
        "--nocapture".to_owned(),
        "--".to_owned(),
    ];
    arguments.extend(application.arguments);
    Ok(EditorCommand {
        program: application.program,
        arguments,
    })
}

/// Not a test of its own: the process entry of the sequence editor inside the test binary. In an
/// ordinary test run the hidden argument is absent and this does nothing.
#[test]
fn sequence_editor_entry() {
    let arguments: Vec<OsString> = std::env::args_os().collect();
    let Some(position) = arguments
        .iter()
        .position(|argument| argument == SEQUENCE_EDITOR_ARGUMENT)
    else {
        return;
    };
    let code = editor_arguments(&arguments[position..]).map_or(1, run);
    std::process::exit(code);
}

fn words(values: &[&Path]) -> Vec<OsString> {
    values.iter().map(|value| value.as_os_str().to_owned()).collect()
}

/// Git as the tests run it, in `cwd`.
fn git_in(cwd: &Path) -> GitInvocation {
    GitInvocation {
        cwd: Some(cwd.to_owned()),
        environment: Some(
            isolated_environment()
                .into_pairs()
                .into_iter()
                .map(|(name, value)| (OsString::from(name), value))
                .collect(),
        ),
        // What Git prints stays out of the test log.
        forward_diagnostics: false,
        ..GitInvocation::inherited()
    }
}

fn commit(character: &str) -> String {
    character.repeat(20)
}

/// The plan and the generated todo list of a rebase that preserves a merge, and the result the
/// original editor produced for them.
fn merge_plan() -> (SequencePlan, String, String) {
    let (a, b, c, m) = (commit("a1"), commit("b2"), commit("c3"), commit("d4"));
    let plan = SequencePlan {
        todo: "ignored when replacements are present\n".into(),
        replacements: Some(vec![
            SequenceReplacement {
                commit_id: a.clone(),
                lines: vec![
                    format!("pick {a} first"),
                    "exec git commit --amend --file 'message-0.txt'".into(),
                ],
            },
            SequenceReplacement {
                commit_id: b.clone(),
                lines: vec![],
            },
            SequenceReplacement {
                commit_id: m.clone(),
                lines: vec![
                    MERGE_PLACEHOLDER.into(),
                    "exec 'editor' '--append-message' 'message-1.txt'".into(),
                ],
            },
            SequenceReplacement {
                commit_id: c.clone(),
                lines: vec![format!("fixup {c} third")],
            },
        ]),
        update_refs: Some(vec!["refs/heads/kept".into(), "refs/heads/also kept".into()]),
    };
    let generated = [
        "label onto".to_owned(),
        String::new(),
        "# Branch topic".to_owned(),
        "reset onto".to_owned(),
        format!("pick {} first", &a[..7]),
        "update-ref refs/heads/kept".to_owned(),
        format!("pick {} second # empty", &b[..7]),
        "update-ref refs/heads/dropped".to_owned(),
        "label topic".to_owned(),
        "   ".to_owned(),
        "reset onto".to_owned(),
        format!("merge -C {} topic # Merge branch 'topic'", &m[..7]),
        "update-ref refs/heads/also kept  ".to_owned(),
        format!("pick {c} third"),
        String::new(),
        "# Rebase 1234567..89abcde onto 1234567 (4 commands)".to_owned(),
        "#".to_owned(),
        "# Commands:".to_owned(),
        String::new(),
    ]
    .join("\n");
    let installed = [
        "label onto".to_owned(),
        String::new(),
        "# Branch topic".to_owned(),
        "reset onto".to_owned(),
        format!("pick {a} first"),
        "exec git commit --amend --file 'message-0.txt'".to_owned(),
        "update-ref refs/heads/kept".to_owned(),
        "label topic".to_owned(),
        "   ".to_owned(),
        "reset onto".to_owned(),
        format!("merge -C {} topic # Merge branch 'topic'", &m[..7]),
        "exec 'editor' '--append-message' 'message-1.txt'".to_owned(),
        "update-ref refs/heads/also kept  ".to_owned(),
        format!("fixup {c} third"),
        String::new(),
        "# Rebase 1234567..89abcde onto 1234567 (4 commands)".to_owned(),
        "#".to_owned(),
        "# Commands:".to_owned(),
        String::new(),
    ]
    .join("\n");
    (plan, generated, installed)
}

#[test]
fn installs_a_linear_plan_as_written() {
    let directory = temporary_directory("git-workbench-editor-");
    let plan_path = directory.path().join("plan.json");
    let todo_path = directory.path().join("git-rebase-todo");
    let todo = "# Git Workbench writes this reviewed plan.\npick 1234567 ünï \"q\"\ndrop 89abcde two\n";
    std::fs::write(&plan_path, SequencePlan::new(todo).to_json().unwrap()).unwrap();
    std::fs::write(&todo_path, "pick 89abcde two\npick 1234567 one\n\n# Rebase …\n").unwrap();

    assert_eq!(run(&words(&[&plan_path, &todo_path])), 0);
    assert_eq!(std::fs::read_to_string(&todo_path).unwrap(), todo);
    // The plan is only read.
    assert_eq!(
        std::fs::read_to_string(&plan_path).unwrap(),
        format!(r#"{{"version":1,"todo":{}}}"#, serde_json::to_string(todo).unwrap())
    );
    // Without replacements Git's list is not even looked at: it may be missing or unreadable.
    let absent = directory.path().join("created");
    assert_eq!(run(&words(&[&plan_path, &absent])), 0);
    assert_eq!(std::fs::read_to_string(&absent).unwrap(), todo);
}

#[test]
fn keeps_gits_frame_and_replaces_each_commit_of_a_merge_preserving_rebase() {
    let (plan, generated, installed) = merge_plan();
    assert_eq!(plan.install(&generated).unwrap(), installed);

    let directory = temporary_directory("git-workbench-editor-");
    let plan_path = directory.path().join("plan.json");
    let todo_path = directory.path().join("git-rebase-todo");
    std::fs::write(&plan_path, plan.to_json().unwrap()).unwrap();
    std::fs::write(&todo_path, &generated).unwrap();
    assert_eq!(run(&words(&[&plan_path, &todo_path])), 0);
    assert_eq!(std::fs::read_to_string(&todo_path).unwrap(), installed);
}

#[test]
fn refuses_a_generated_list_that_differs_from_the_review() {
    let (plan, generated, _) = merge_plan();
    let (a, b) = (commit("a1"), commit("b2"));
    let with_line = |line: &str| format!("{generated}{line}\n");
    let without = |fragment: &str| {
        generated
            .split('\n')
            .filter(|line| !line.contains(fragment))
            .collect::<Vec<_>>()
            .join("\n")
    };

    // A commit nobody reviewed, and one listed twice.
    assert_eq!(
        plan.install(&with_line("pick e5e5e5e unknown")),
        Err("Git generated an unexpected commit.")
    );
    assert_eq!(
        plan.install(&with_line(&format!("pick {} first again", &a[..7]))),
        Err("Git generated an unexpected commit.")
    );
    assert_eq!(
        plan.install(&with_line(&format!("merge -C {} topic", &b[..9]))),
        Err("Git generated an unexpected commit.")
    );
    // A reviewed commit that Git left out.
    assert_eq!(plan.install(&without("second")), Err("Git omitted a reviewed commit."));
    assert_eq!(plan.install(""), Err("Git omitted a reviewed commit."));
    // Instructions the review never contains.
    for line in [
        "exec rm -rf /",
        "fixup a1a1a1a first",
        "squash a1a1a1a first",
        "break",
        "drop a1a1a1a first",
        "edit a1a1a1a first",
        "merge topic",
        "merge -c a1a1a1a topic",
        "p a1a1a1a first",
        "pick",
        "pick ",
        "pick  a1a1a1a first",
        "pick A1A1A1A first",
        "pick a1a1a1ag first",
        "pick a1a1a1a_first",
        " pick a1a1a1a first",
        "label",
        "reset",
        "labelx onto",
        "update-ref",
        "noop",
    ] {
        assert_eq!(
            plan.install(&with_line(line)),
            Err("Git generated an unsupported plan instruction."),
            "{line:?}"
        );
    }
    // The failure leaves Git's list untouched.
    let directory = temporary_directory("git-workbench-editor-");
    let plan_path = directory.path().join("plan.json");
    let todo_path = directory.path().join("git-rebase-todo");
    std::fs::write(&plan_path, plan.to_json().unwrap()).unwrap();
    let unexpected = with_line("exec rm -rf /");
    std::fs::write(&todo_path, &unexpected).unwrap();
    assert_eq!(
        edit(&words(&[&plan_path, &todo_path]), &GitInvocation::inherited()),
        Err(Failure::Input("Git generated an unsupported plan instruction."))
    );
    assert_eq!(std::fs::read_to_string(&todo_path).unwrap(), unexpected);
}

#[test]
fn matches_generated_commits_by_abbreviation_and_word_boundary() {
    let id = commit("a1");
    let plan = |lines: Vec<String>| SequencePlan {
        todo: String::new(),
        replacements: Some(vec![SequenceReplacement {
            commit_id: id.clone(),
            lines,
        }]),
        update_refs: None,
    };
    let reviewed = plan(vec!["reviewed".into()]);
    for line in [
        "pick a first".to_owned(),
        "pick a1a1 first".to_owned(),
        format!("pick {id}"),
        format!("pick {id} first"),
        "pick a1a1\tfirst".to_owned(),
        "pick a1a1-first".to_owned(),
        "pick a1a1# first".to_owned(),
        "merge -C a1a1 topic".to_owned(),
        // A character outside ASCII is not part of a word.
        "pick a1a1ü".to_owned(),
    ] {
        assert_eq!(reviewed.install(&line).unwrap(), "reviewed", "{line:?}");
    }
    assert_eq!(
        reviewed.install("pick a1a2 first"),
        Err("Git generated an unexpected commit.")
    );
    assert_eq!(
        reviewed.install(&format!("pick {id}a first")),
        Err("Git generated an unexpected commit.")
    );

    // The placeholder is replaced only as a whole line, and as often as it occurs.
    let merged = plan(vec![
        MERGE_PLACEHOLDER.into(),
        "$MERGE ".into(),
        "exec echo $MERGE".into(),
        MERGE_PLACEHOLDER.into(),
    ]);
    assert_eq!(
        merged.install("merge -C a1a1 topic # subject").unwrap(),
        "merge -C a1a1 topic # subject\n$MERGE \nexec echo $MERGE\nmerge -C a1a1 topic # subject"
    );
    // No reviewed lines drops the commit.
    assert_eq!(
        plan(vec![]).install("label onto\npick a1a1 first\n").unwrap(),
        "label onto\n"
    );

    // The first reviewed commit that the abbreviation fits is the one that is used.
    let ambiguous = SequencePlan {
        todo: String::new(),
        replacements: Some(vec![
            SequenceReplacement {
                commit_id: format!("a1{}", "0".repeat(38)),
                lines: vec!["first".into()],
            },
            SequenceReplacement {
                commit_id: format!("a1{}", "f".repeat(38)),
                lines: vec!["second".into()],
            },
        ]),
        update_refs: None,
    };
    assert_eq!(
        ambiguous.install("pick a1f one\npick a10 two").unwrap(),
        "second\nfirst"
    );
    assert_eq!(
        ambiguous.install("pick a1 one\npick a1 two"),
        Err("Git generated an unexpected commit.")
    );
    // Two reviews of one commit can never both be used.
    let repeated = SequencePlan {
        todo: String::new(),
        replacements: Some(vec![
            SequenceReplacement {
                commit_id: id.clone(),
                lines: vec![],
            },
            SequenceReplacement {
                commit_id: id.clone(),
                lines: vec![],
            },
        ]),
        update_refs: None,
    };
    assert_eq!(repeated.install("pick a1a1 one"), Err("Git omitted a reviewed commit."));
}

#[test]
fn keeps_only_reviewed_branch_updates() {
    let plan = |update_refs: Option<Vec<String>>| SequencePlan {
        todo: "unused".into(),
        replacements: Some(vec![]),
        update_refs,
    };
    let generated =
        "update-ref refs/heads/one\nupdate-ref   refs/heads/two\t\nupdate-ref refs/heads/three\nupdate-ref \n";
    assert_eq!(
        plan(Some(vec!["refs/heads/two".into(), "refs/heads/three".into()]))
            .install(generated)
            .unwrap(),
        "update-ref   refs/heads/two\t\nupdate-ref refs/heads/three\n"
    );
    assert_eq!(plan(Some(vec![])).install(generated).unwrap(), "");
    assert_eq!(plan(None).install(generated).unwrap(), "");
    // An empty list of replacements still means "keep Git's frame", not "install the todo".
    assert_eq!(
        plan(None).install("label onto\n# comment\n").unwrap(),
        "label onto\n# comment\n"
    );
    assert_eq!(
        SequencePlan::new("as written").install("label onto\n").unwrap(),
        "as written"
    );
}

#[test]
fn writes_the_plan_document_the_original_backend_wrote() {
    assert_eq!(
        SequencePlan::new("pick 1 a\n").to_json().unwrap(),
        r#"{"version":1,"todo":"pick 1 a\n"}"#
    );
    let full = SequencePlan {
        todo: "# t\n".into(),
        replacements: Some(vec![SequenceReplacement {
            commit_id: "a".repeat(40),
            lines: vec![MERGE_PLACEHOLDER.into(), "exec 'x' 'y'".into()],
        }]),
        update_refs: Some(vec!["refs/heads/ünï \"q\"".into()]),
    };
    assert_eq!(
        full.to_json().unwrap(),
        concat!(
            r##"{"version":1,"todo":"# t\n","replacements":[{"commitId":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","##,
            r#""lines":["$MERGE","exec 'x' 'y'"]}],"updateRefs":["refs/heads/ünï \"q\""]}"#
        )
    );
    assert_eq!(SequencePlan::from_json(&full.to_json().unwrap()), Some(full));
    let empty = SequencePlan {
        todo: String::new(),
        replacements: Some(vec![]),
        update_refs: Some(vec![]),
    };
    assert_eq!(
        empty.to_json().unwrap(),
        r#"{"version":1,"todo":"","replacements":[],"updateRefs":[]}"#
    );
    assert_eq!(SequencePlan::from_json(&empty.to_json().unwrap()), Some(empty));
    assert_eq!(SequencePlan::default(), SequencePlan::new(""));
}

#[test]
fn refuses_a_plan_outside_the_bounds_of_its_format() {
    let base = json!({
        "version": 1,
        "todo": "pick 1 a\n",
        "replacements": [{ "commitId": "a".repeat(40), "lines": ["$MERGE"] }],
        "updateRefs": ["refs/heads/main"],
    });
    let altered = |change: &dyn Fn(&mut Value)| {
        let mut value = base.clone();
        change(&mut value);
        value.to_string()
    };
    assert!(SequencePlan::from_json(&base.to_string()).is_some());
    let rejected = [
        String::new(),
        "null".to_owned(),
        "[]".to_owned(),
        "{".to_owned(),
        altered(&|value| value["version"] = json!(2)),
        altered(&|value| value["version"] = json!("1")),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("version");
        }),
        altered(&|value| {
            value.as_object_mut().unwrap().remove("todo");
        }),
        altered(&|value| value["todo"] = json!(["pick"])),
        altered(&|value| value["todo"] = json!("x".repeat(8 * 1024 * 1024 + 1))),
        altered(&|value| value["extra"] = json!(true)),
        altered(&|value| value["replacements"] = Value::Null),
        altered(&|value| value["updateRefs"] = Value::Null),
        altered(&|value| value["updateRefs"] = json!(["refs/tags/v1"])),
        altered(&|value| value["updateRefs"] = json!(["main"])),
        altered(&|value| value["updateRefs"] = json!([format!("refs/heads/{}", "b".repeat(4_086))])),
        altered(&|value| value["updateRefs"] = json!(vec!["refs/heads/main"; 10_001])),
        altered(&|value| value["replacements"][0]["commitId"] = json!("a".repeat(39))),
        altered(&|value| value["replacements"][0]["commitId"] = json!("A".repeat(40))),
        altered(&|value| value["replacements"][0]["commitId"] = json!("a".repeat(41))),
        altered(&|value| value["replacements"][0]["commitId"] = json!("abc1234")),
        altered(&|value| value["replacements"][0]["extra"] = json!(1)),
        altered(&|value| {
            value["replacements"][0].as_object_mut().unwrap().remove("lines");
        }),
        altered(&|value| value["replacements"][0]["lines"] = json!(vec!["x"; 9])),
        altered(&|value| value["replacements"][0]["lines"] = json!(["x".repeat(32_769)])),
        altered(&|value| value["replacements"][0]["lines"] = json!([1])),
        altered(&|value| {
            let row = value["replacements"][0].clone();
            value["replacements"] = json!(vec![row; 501]);
        }),
    ];
    for document in &rejected {
        let shown: String = document.chars().take(120).collect();
        assert_eq!(SequencePlan::from_json(document), None, "{shown}");
    }
    let accepted = [
        altered(&|value| value["todo"] = json!("x".repeat(8 * 1024 * 1024))),
        altered(&|value| value["todo"] = json!("")),
        altered(&|value| value["version"] = json!(1.0)),
        altered(&|value| value["updateRefs"] = json!([format!("refs/heads/{}", "b".repeat(4_085))])),
        altered(&|value| value["updateRefs"] = json!(vec!["refs/heads/main"; 10_000])),
        altered(&|value| value["replacements"][0]["commitId"] = json!("0".repeat(64))),
        altered(&|value| value["replacements"][0]["lines"] = json!(vec!["x"; 8])),
        altered(&|value| value["replacements"][0]["lines"] = json!(["x".repeat(32_768)])),
        altered(&|value| value["replacements"][0]["lines"] = json!([])),
        altered(&|value| {
            let row = value["replacements"][0].clone();
            value["replacements"] = json!(vec![row; 500]);
        }),
        altered(&|value| {
            let fields = value.as_object_mut().unwrap();
            fields.remove("replacements");
            fields.remove("updateRefs");
        }),
    ];
    for document in &accepted {
        let shown: String = document.chars().take(120).collect();
        assert!(SequencePlan::from_json(document).is_some(), "{shown}");
    }

    // A plan that would be refused is not written either.
    let oversized = SequencePlan::new("x".repeat(8 * 1024 * 1024 + 1));
    assert!(!oversized.is_valid());
    assert!(oversized.to_json().is_err());
    let invalid = SequencePlan {
        todo: String::new(),
        replacements: None,
        update_refs: Some(vec!["main".into()]),
    };
    assert!(invalid.to_json().is_err());
}

#[test]
fn refuses_input_that_is_missing_or_too_large() {
    let directory = temporary_directory("git-workbench-editor-");
    let plan_path = directory.path().join("plan.json");
    let todo_path = directory.path().join("git-rebase-todo");
    let git = GitInvocation::inherited();
    let invalid = Err(Failure::Input("Invalid sequence editor input."));
    std::fs::write(&todo_path, "pick 1234567 one\n").unwrap();

    assert_eq!(edit(&[], &git), invalid);
    assert_eq!(edit(&words(&[&plan_path]), &git), invalid);
    assert_eq!(edit(&[OsString::new(), todo_path.clone().into()], &git), invalid);
    assert_eq!(edit(&[plan_path.clone().into(), OsString::new()], &git), invalid);
    assert_eq!(edit(&[OsString::from(APPEND_MESSAGE_ARGUMENT)], &git), invalid);
    // No plan at all.
    assert_eq!(
        edit(&words(&[&plan_path, &todo_path]), &git),
        Err(Failure::Io(std::io::ErrorKind::NotFound))
    );
    // Not a plan.
    std::fs::write(&plan_path, r#"{"version":2,"todo":"drop everything\n"}"#).unwrap();
    assert_eq!(edit(&words(&[&plan_path, &todo_path]), &git), invalid);
    // A directory in place of the plan.
    std::fs::remove_file(&plan_path).unwrap();
    std::fs::create_dir(&plan_path).unwrap();
    assert!(matches!(
        edit(&words(&[&plan_path, &todo_path]), &git),
        Err(Failure::Io(_))
    ));
    std::fs::remove_dir(&plan_path).unwrap();
    // A plan file larger than 16 MiB is not read.
    let large = std::fs::File::create(&plan_path).unwrap();
    large.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(large);
    assert_eq!(edit(&words(&[&plan_path, &todo_path]), &git), invalid);

    // With replacements, Git's list is bounded as well.
    let (plan, generated, installed) = merge_plan();
    std::fs::write(&plan_path, plan.to_json().unwrap()).unwrap();
    let large = std::fs::File::create(&todo_path).unwrap();
    large.set_len(8 * 1024 * 1024 + 1).unwrap();
    drop(large);
    assert_eq!(
        edit(&words(&[&plan_path, &todo_path]), &git),
        Err(Failure::Input("The Git plan is too large."))
    );
    std::fs::remove_file(&todo_path).unwrap();
    assert_eq!(
        edit(&words(&[&plan_path, &todo_path]), &git),
        Err(Failure::Io(std::io::ErrorKind::NotFound))
    );
    assert!(!todo_path.exists());
    std::fs::write(&todo_path, &generated).unwrap();
    assert_eq!(edit(&words(&[&plan_path, &todo_path]), &git), Ok(()));
    assert_eq!(std::fs::read_to_string(&todo_path).unwrap(), installed);
}

#[test]
fn recognizes_the_hidden_argument_only_in_first_place() {
    let arguments = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(SEQUENCE_EDITOR_ARGUMENT, "--git-workbench-rebase-sequence-editor");
    assert_eq!(APPEND_MESSAGE_ARGUMENT, "--append-message");
    assert_eq!(MERGE_PLACEHOLDER, "$MERGE");
    assert_eq!(
        FAILURE_MESSAGE,
        "The reviewed rebase plan could not be installed. The original history is retained.\n"
    );

    let started = arguments(&[SEQUENCE_EDITOR_ARGUMENT, "plan.json", "todo"]);
    assert_eq!(editor_arguments(&started), Some(&started[1..]));
    let bare = arguments(&[SEQUENCE_EDITOR_ARGUMENT]);
    assert_eq!(editor_arguments(&bare), Some(&[][..]));
    assert_eq!(editor_arguments(&[]), None);
    assert_eq!(editor_arguments(&arguments(&["/home/me/repository"])), None);
    assert_eq!(
        editor_arguments(&arguments(&["--other", SEQUENCE_EDITOR_ARGUMENT, "plan.json", "todo"])),
        None
    );
    assert_eq!(
        editor_arguments(&arguments(&["--git-workbench-rebase-sequence-editor=plan.json"])),
        None
    );
}

#[test]
fn quotes_the_editor_command_for_the_shell_git_uses() {
    assert_eq!(shell_quote("plain"), "'plain'");
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("it's"), r"'it'\''s'");
    assert_eq!(
        shell_quote("a b\t$HOME `x` \"q\" \\ ;&|"),
        "'a b\t$HOME `x` \"q\" \\ ;&|'"
    );

    let editor = EditorCommand {
        program: "/opt/Git Workbench/it's here/git-workbench".into(),
        arguments: vec![SEQUENCE_EDITOR_ARGUMENT.into()],
    };
    assert_eq!(
        editor.sequence_editor("/repo/.git/git-workbench-interactive-rebase/id/plan.json"),
        concat!(
            r"'/opt/Git Workbench/it'\''s here/git-workbench' '--git-workbench-rebase-sequence-editor' ",
            "'/repo/.git/git-workbench-interactive-rebase/id/plan.json'"
        )
    );
    assert_eq!(
        editor.message_editor(),
        r"'/opt/Git Workbench/it'\''s here/git-workbench' '--git-workbench-rebase-sequence-editor' '--append-message'"
    );
    let windows = EditorCommand {
        program: r"C:\Program Files\Git Workbench\git-workbench.exe".into(),
        arguments: vec![SEQUENCE_EDITOR_ARGUMENT.into()],
    };
    assert_eq!(
        windows.sequence_editor(r"C:\repo\.git\git-workbench-interactive-rebase\id\plan.json"),
        concat!(
            r"'C:\Program Files\Git Workbench\git-workbench.exe' '--git-workbench-rebase-sequence-editor' ",
            r"'C:\repo\.git\git-workbench-interactive-rebase\id\plan.json'"
        )
    );

    let application = EditorCommand::application().unwrap();
    assert_eq!(Path::new(&application.program), std::env::current_exe().unwrap());
    assert_eq!(application.arguments, [SEQUENCE_EDITOR_ARGUMENT]);
    let harness = harness_editor().unwrap();
    assert_eq!(harness.program, application.program);
    assert_eq!(harness.arguments.last().unwrap(), SEQUENCE_EDITOR_ARGUMENT);
    assert_eq!(
        harness.arguments[0],
        "repositories::rebase_sequence_editor::tests::sequence_editor_entry"
    );
}

/// The whole message of `HEAD`, byte for byte.
async fn head_message(repository: &TempRepo) -> String {
    let raw = repository
        .try_git(&["cat-file", "commit", "HEAD"])
        .await
        .unwrap()
        .text();
    raw.split_once("\n\n").map(|(_, message)| message.to_owned()).unwrap()
}

#[tokio::test]
async fn appends_a_reviewed_message_to_the_commit_just_made() {
    let repository = TempRepo::init().await;
    repository.write("file.txt", "one\n");
    repository.git(&["add", "--all"]).await;
    repository
        .git(&["commit", "--quiet", "-m", "Subject\n\nBody of the first commit.\n\n\n"])
        .await;
    let tree = repository.git(&["rev-parse", "HEAD^{tree}"]).await;
    let message = repository.sibling("message-0.txt");
    std::fs::write(&message, "Squashed subject\n\n# kept, not a comment\nünï \"q\"  \n\n\n").unwrap();
    let git = git_in(&repository.path);

    assert_eq!(
        edit(&[OsString::from(APPEND_MESSAGE_ARGUMENT), message.clone().into()], &git),
        Ok(())
    );
    assert_eq!(
        head_message(&repository).await,
        "Subject\n\nBody of the first commit.\n\nSquashed subject\n\n# kept, not a comment\nünï \"q\"\n"
    );
    // Only the message changed: same tree, still one commit, nothing staged or modified.
    assert_eq!(repository.git(&["rev-parse", "HEAD^{tree}"]).await, tree);
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "1");
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(
        std::fs::read_to_string(&message).unwrap().lines().next(),
        Some("Squashed subject")
    );

    // An empty commit with an empty message is amended as well.
    repository
        .git(&["commit", "--quiet", "--allow-empty", "--allow-empty-message", "-m", ""])
        .await;
    std::fs::write(&message, "Only the appended part").unwrap();
    assert_eq!(
        edit(&[OsString::from(APPEND_MESSAGE_ARGUMENT), message.clone().into()], &git),
        Ok(())
    );
    assert_eq!(head_message(&repository).await, "\n\nOnly the appended part\n");
    assert_eq!(repository.git(&["rev-list", "--count", "HEAD"]).await, "2");
}

#[tokio::test]
async fn refuses_a_message_it_cannot_append() {
    let repository = TempRepo::with_commit().await;
    let head = repository.head().await;
    let message = repository.sibling("message-0.txt");
    let git = git_in(&repository.path);
    let append = |path: &Path| edit(&[OsString::from(APPEND_MESSAGE_ARGUMENT), path.into()], &git);

    assert_eq!(append(&message), Err(Failure::Io(std::io::ErrorKind::NotFound)));
    std::fs::write(&message, "x".repeat(262_145)).unwrap();
    assert_eq!(append(&message), Err(Failure::Input("The message is too large.")));
    assert_eq!(repository.head().await, head);
    std::fs::write(&message, "x".repeat(262_144)).unwrap();
    assert_eq!(append(&message), Ok(()));
    assert_ne!(repository.head().await, head);

    // Outside a repository Git fails, and so does the editor.
    let outside = temporary_directory("git-workbench-editor-");
    std::fs::write(&message, "appended\n").unwrap();
    assert_eq!(
        edit(
            &[OsString::from(APPEND_MESSAGE_ARGUMENT), message.clone().into()],
            &git_in(outside.path())
        ),
        Err(Failure::Git("Git reported a failure."))
    );
    // A Git that cannot be started is a failure too.
    let missing = GitInvocation {
        program: outside.path().join("no-such-git").into(),
        ..git_in(&repository.path)
    };
    assert_eq!(
        edit(&[OsString::from(APPEND_MESSAGE_ARGUMENT), message.into()], &missing),
        Err(Failure::Io(std::io::ErrorKind::NotFound))
    );
}

#[cfg(unix)]
#[test]
fn stops_a_git_that_hangs_or_floods_its_output() {
    let directory = temporary_directory("git-workbench-editor-");
    // A shell stands in for Git; the script is its `-c` argument.
    let shell = |timeout: Duration| GitInvocation {
        program: OsString::from("/bin/sh"),
        cwd: Some(directory.path().to_owned()),
        environment: None,
        timeout,
        forward_diagnostics: false,
    };
    let started = Instant::now();
    assert_eq!(
        run_git(
            &shell(Duration::from_millis(300)),
            &[
                "-c",
                "trap 'echo stopped > stopped; exit 0' TERM; while :; do sleep 0.01; done"
            ],
            None
        ),
        Err(Failure::Git("Git did not finish in time."))
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    // The process was asked to stop, not killed, so it could clean up.
    assert_eq!(
        std::fs::read_to_string(directory.path().join("stopped")).unwrap(),
        "stopped\n"
    );

    let patient = shell(Duration::from_secs(60));
    assert_eq!(
        run_git(&patient, &["-c", "head -c 3000000 /dev/zero"], None),
        Err(Failure::Git("Git wrote more output than expected."))
    );
    assert_eq!(
        run_git(&patient, &["-c", "head -c 3000000 /dev/zero >&2"], None),
        Err(Failure::Git("Git wrote more output than expected."))
    );
    // Exactly the limit is still accepted.
    assert_eq!(
        run_git(&patient, &["-c", "head -c 1048576 /dev/zero"], None).map(|output| output.len()),
        Ok(1024 * 1024)
    );

    // Input is delivered whole, and a program that does not read it does not block the editor.
    let input = "line\n".repeat(100_000).into_bytes();
    assert_eq!(
        run_git(&patient, &["-c", "cat"], Some(input.clone())),
        Ok(input.clone())
    );
    assert_eq!(run_git(&patient, &["-c", "exit 0"], Some(input)), Ok(Vec::new()));
    assert_eq!(
        run_git(&patient, &["-c", "echo partial; exit 3"], None),
        Err(Failure::Git("Git reported a failure."))
    );
}

/// Three commits on `main` after `base`: `one`, `two`, `three`, each adding its own file.
async fn three_commits() -> (TempRepo, String, [String; 3]) {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("base.txt", "base\n", "base").await;
    let one = repository.commit_file("one.txt", "one\n", "one").await;
    let two = repository.commit_file("two.txt", "two\n", "two").await;
    let three = repository.commit_file("three.txt", "three\n", "three").await;
    (repository, base, [one, two, three])
}

fn rebase_arguments(merges: bool, update_refs: bool, onto: &str, branch: &str) -> Vec<String> {
    [
        "-c",
        "rebase.abbreviateCommands=false",
        "-c",
        "rebase.instructionFormat=%s",
        "rebase",
        "--interactive",
        "--empty=keep",
        "--keep-empty",
        "--reapply-cherry-picks",
        "--no-autostash",
        "--no-autosquash",
        "--no-fork-point",
        "--reschedule-failed-exec",
        if merges {
            "--rebase-merges=no-rebase-cousins"
        } else {
            "--no-rebase-merges"
        },
        if update_refs {
            "--update-refs"
        } else {
            "--no-update-refs"
        },
        "--onto",
        onto,
        onto,
        branch,
    ]
    .iter()
    .map(|value| (*value).to_owned())
    .collect()
}

async fn rebase(
    repository: &TempRepo,
    arguments: &[String],
    sequence_editor: &str,
) -> crate::error::Result<crate::git::CommandResult> {
    repository
        .runner
        .run(
            arguments,
            RunOptions::new(&repository.path)
                .timeout_ms(120_000)
                .env("GIT_SEQUENCE_EDITOR", sequence_editor),
        )
        .await
}

#[tokio::test]
async fn git_installs_a_reviewed_plan_through_the_editor() {
    let (repository, base, [one, two, three]) = three_commits().await;
    let artifacts = repository.sibling("artifacts");
    std::fs::create_dir(&artifacts).unwrap();
    let plan_path = artifacts.join("plan.json");
    let reword = artifacts.join("message-0.txt");
    let appended = artifacts.join("message-1.txt");
    std::fs::write(&reword, "three, reworded\n\nWith a body.\n").unwrap();
    std::fs::write(&appended, "one, squashed in\n").unwrap();
    let editor = harness_editor().unwrap();

    // Reorder (three first), reword it, drop nothing, squash `one` into `two` with its message.
    let todo = [
        "# Git Workbench writes this reviewed plan.".to_owned(),
        format!("pick {three} three"),
        format!(
            "exec git commit --amend --allow-empty --allow-empty-message --cleanup=verbatim --no-verify --file {}",
            shell_quote(reword.to_str().unwrap())
        ),
        format!("pick {two} two"),
        format!("fixup {one} one"),
        format!(
            "exec {} {}",
            editor.message_editor(),
            shell_quote(appended.to_str().unwrap())
        ),
        String::new(),
    ]
    .join("\n");
    std::fs::write(&plan_path, SequencePlan::new(todo).to_json().unwrap()).unwrap();

    let result = rebase(
        &repository,
        &rebase_arguments(false, false, &base, "main"),
        &editor.sequence_editor(plan_path.to_str().unwrap()),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(!repository.git_dir().join("rebase-merge").exists());
    assert_eq!(
        repository.git(&["log", "--format=%s", &format!("{base}..main")]).await,
        "two\nthree, reworded"
    );
    assert_eq!(
        repository.git(&["log", "-1", "--format=%B", "main~1"]).await,
        "three, reworded\n\nWith a body."
    );
    assert_eq!(head_message(&repository).await, "two\n\none, squashed in\n");
    assert_eq!(
        repository.git(&["show", "--format=", "--name-only", "main"]).await,
        "one.txt\ntwo.txt"
    );
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    assert_eq!(repository.read("three.txt"), "three\n");
}

#[tokio::test]
async fn git_keeps_the_original_history_when_the_plan_cannot_be_installed() {
    let (repository, base, [_, _, three]) = three_commits().await;
    let plan_path = repository.sibling("plan.json");
    let editor = harness_editor().unwrap();
    let arguments = rebase_arguments(false, false, &base, "main");

    for content in [None, Some(r#"{"version":2,"todo":""}"#), Some("not a plan")] {
        match content {
            Some(content) => std::fs::write(&plan_path, content).unwrap(),
            None => assert!(!plan_path.exists()),
        }
        let error = rebase(
            &repository,
            &arguments,
            &editor.sequence_editor(plan_path.to_str().unwrap()),
        )
        .await
        .unwrap_err();
        let failure = error.git_command().expect("a Git failure");
        assert_ne!(failure.exit_code, Some(0));
        assert!(
            failure.stderr.contains(FAILURE_MESSAGE.trim_end()),
            "{}",
            failure.stderr
        );
        assert_eq!(repository.head().await, three);
        assert_eq!(repository.git(&["branch", "--show-current"]).await, "main");
        assert!(!repository.git_dir().join("rebase-merge").exists());
        assert_eq!(repository.git(&["status", "--porcelain"]).await, "");
    }
}

#[tokio::test]
async fn git_installs_a_plan_that_preserves_a_merge_and_updates_reviewed_branches() {
    let repository = TempRepo::init().await;
    let base = repository.commit_file("base.txt", "base\n", "base").await;
    let onto = repository.commit_file("onto.txt", "onto\n", "onto").await;
    repository.git(&["checkout", "--quiet", "-b", "work", &base]).await;
    let first = repository.commit_file("first.txt", "first\n", "first").await;
    repository.git(&["branch", "kept", &first]).await;
    repository.git(&["branch", "left-alone", &first]).await;
    repository.git(&["checkout", "--quiet", "-b", "side", &first]).await;
    let side = repository.commit_file("side.txt", "side\n", "side").await;
    repository.git(&["checkout", "--quiet", "work"]).await;
    let second = repository.commit_file("second.txt", "second\n", "second").await;
    repository
        .git(&["merge", "--quiet", "--no-ff", "-m", "Merge branch 'side'", "side"])
        .await;
    let merge = repository.head().await;
    repository.git(&["branch", "--quiet", "-D", "side"]).await;

    let artifacts = repository.sibling("artifacts");
    std::fs::create_dir(&artifacts).unwrap();
    let plan_path = artifacts.join("plan.json");
    let appended = artifacts.join("message-0.txt");
    std::fs::write(&appended, "Reviewed by the test.\n").unwrap();
    let editor = harness_editor().unwrap();
    let plan = SequencePlan {
        todo: "# unused: Git's own list is the frame\n".into(),
        replacements: Some(vec![
            SequenceReplacement {
                commit_id: first.clone(),
                lines: vec![format!("pick {first} first")],
            },
            SequenceReplacement {
                commit_id: side.clone(),
                lines: vec![format!("pick {side} side")],
            },
            SequenceReplacement {
                commit_id: second.clone(),
                lines: vec![],
            },
            SequenceReplacement {
                commit_id: merge.clone(),
                lines: vec![
                    MERGE_PLACEHOLDER.into(),
                    format!(
                        "exec {} {}",
                        editor.message_editor(),
                        shell_quote(appended.to_str().unwrap())
                    ),
                ],
            },
        ]),
        update_refs: Some(vec!["refs/heads/kept".into()]),
    };
    std::fs::write(&plan_path, plan.to_json().unwrap()).unwrap();

    let result = rebase(
        &repository,
        &rebase_arguments(true, true, &onto, "work"),
        &editor.sequence_editor(plan_path.to_str().unwrap()),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(!repository.git_dir().join("rebase-merge").exists());

    // The merge survived with both parents, on top of the new base, with the appended message.
    assert_eq!(
        repository
            .git(&["rev-list", "--parents", "-1", "work"])
            .await
            .split(' ')
            .count(),
        3
    );
    assert_eq!(
        head_message(&repository).await,
        "Merge branch 'side'\n\nReviewed by the test.\n"
    );
    assert_eq!(repository.git(&["merge-base", "work", &onto]).await, onto);
    assert_eq!(
        repository
            .git(&["log", "--format=%s", "--first-parent", &format!("{onto}..work")])
            .await,
        "Merge branch 'side'\nfirst"
    );
    assert_eq!(repository.git(&["log", "--format=%s", "work^2", "-1"]).await, "side");
    // The dropped commit is gone, the others are present.
    assert!(!repository.path.join("second.txt").exists());
    assert_eq!(repository.read("first.txt"), "first\n");
    assert_eq!(repository.read("side.txt"), "side\n");
    // Only the reviewed branch moved with the rebase.
    assert_eq!(
        repository.git(&["rev-parse", "kept"]).await,
        repository.git(&["rev-parse", "work^1"]).await
    );
    assert_eq!(repository.git(&["rev-parse", "left-alone"]).await, first);
}

#[tokio::test]
async fn the_editor_process_reports_one_fixed_sentence() {
    let directory = temporary_directory("git-workbench-editor-");
    let editor = harness_editor().unwrap();
    let output = tokio::process::Command::new(&editor.program)
        .args(&editor.arguments)
        .arg(directory.path().join("absent-plan.json"))
        .arg(directory.path().join("todo"))
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).ends_with(FAILURE_MESSAGE),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!directory.path().join("todo").exists());

    let plan_path = directory.path().join("plan.json");
    std::fs::write(&plan_path, SequencePlan::new("noop\n").to_json().unwrap()).unwrap();
    let output = tokio::process::Command::new(&editor.program)
        .args(&editor.arguments)
        .arg(&plan_path)
        .arg(directory.path().join("todo"))
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(FAILURE_MESSAGE.trim_end()));
    assert_eq!(
        std::fs::read_to_string(directory.path().join("todo")).unwrap(),
        "noop\n"
    );

    // What Git itself reports is passed on before the sentence.
    let message = directory.path().join("message-0.txt");
    std::fs::write(&message, "appended\n").unwrap();
    let output = tokio::process::Command::new(&editor.program)
        .args(&editor.arguments)
        .arg(APPEND_MESSAGE_ARGUMENT)
        .arg(&message)
        .current_dir(directory.path())
        .env_clear()
        .envs(isolated_environment().into_pairs())
        .env("LC_ALL", "C")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(diagnostics.contains("not a git repository"), "{diagnostics}");
    assert!(diagnostics.ends_with(FAILURE_MESSAGE), "{diagnostics}");
}
