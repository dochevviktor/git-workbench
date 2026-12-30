//! The rules of a reviewed plan, and the todo list it becomes. Nothing here runs Git or touches
//! files: a plan is accepted or refused, and its text decided, before anything is written.
//!
//! The contract lists commits newest first, as the user sees them. Every function here works on
//! rows in replay order, oldest first, unless it says otherwise.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::{
    InteractiveRebaseRequestError, RepositoryInteractiveRebaseBranch, RepositoryInteractiveRebaseCommand as Command,
    RepositoryInteractiveRebaseCommit, RepositoryInteractiveRebasePlan, RepositoryInteractiveRebaseRequest,
};
use crate::repositories::pending_operation::is_javascript_whitespace;
use crate::repositories::rebase_sequence_editor::{shell_quote, SequencePlan, SequenceReplacement, MERGE_PLACEHOLDER};

type Row = RepositoryInteractiveRebaseCommit;
type Checked<T = ()> = Result<T, InteractiveRebaseRequestError>;

fn refuse<T>(message: &str) -> Checked<T> {
    Err(InteractiveRebaseRequestError::new(message))
}

fn combines(row: &Row) -> bool {
    matches!(row.action, Command::Squash | Command::Fixup)
}

fn trim_end(value: &str) -> &str {
    value.trim_end_matches(is_javascript_whitespace)
}

/// Joins the reviewed rows with what the plan recorded about their commits. The request must
/// name the reviewed range and every reviewed commit exactly once.
pub(super) fn validate_rows(
    plan: &RepositoryInteractiveRebasePlan,
    request: &RepositoryInteractiveRebaseRequest,
) -> Checked<Vec<Row>> {
    if request.id != plan.repository_id || request.onto_commit_id != plan.onto_commit_id {
        return refuse("The interactive rebase target changed. Review the plan again.");
    }
    let original: HashMap<&str, &Row> = plan.commits.iter().map(|row| (row.commit_id.as_str(), row)).collect();
    let mut seen = HashSet::new();
    let mut rows = Vec::with_capacity(request.actions.len());
    for action in &request.actions {
        let row = original.get(action.commit_id.as_str());
        let Some(row) = row.filter(|_| seen.insert(action.commit_id.as_str())) else {
            return refuse("The rebase plan contains an unknown or duplicate commit.");
        };
        rows.push(action.applied_to(row));
    }
    if seen.len() != original.len() {
        return refuse("The rebase plan must retain every reviewed commit as pick or drop.");
    }
    rows.reverse();
    Ok(rows)
}

/// Moves each `fixup! <target>` and `squash! <target>` commit that is still a pick behind its
/// target, after the commits already combined with it. A target is an earlier retained commit
/// whose ID starts with the text or whose subject, reviewed or original, equals it; failing that,
/// one whose subject starts with it.
pub(super) fn apply_autosquash(rows: &[Row], originals: &[Row]) -> Vec<Row> {
    static MARKER: LazyLock<Regex> = LazyLock::new(|| {
        // `.` in JavaScript stops at four line terminators, and its `\s` includes U+FEFF but not U+0085.
        Regex::new(r"^(fixup|squash)![\s\u{feff}--\u{85}]+([^\n\r\u{2028}\u{2029}]+)$").expect("a valid pattern")
    });
    let mut next = rows.to_vec();
    let subjects: HashMap<&str, &str> = originals
        .iter()
        .map(|row| (row.commit_id.as_str(), row.subject.as_str()))
        .collect();
    let mut index = 0;
    while index < next.len() {
        let current = index;
        index += 1;
        if next[current].action != Command::Pick {
            continue;
        }
        let subject = next[current].subject.trim_matches(is_javascript_whitespace).to_owned();
        let Some(captures) = MARKER.captures(&subject) else {
            continue;
        };
        let target = &captures[2];
        let find = |matches: &dyn Fn(&Row, Option<&str>) -> bool| {
            next[..current].iter().position(|row| {
                row.action != Command::Drop && matches(row, subjects.get(row.commit_id.as_str()).copied())
            })
        };
        let position = find(&|row, original| {
            row.commit_id.starts_with(target) || row.subject == target || original == Some(target)
        })
        .or_else(|| {
            find(&|row, original| {
                row.subject.starts_with(target) || original.is_some_and(|subject| subject.starts_with(target))
            })
        });
        let Some(position) = position else {
            continue;
        };
        let mut moved = next.remove(current);
        moved.action = if &captures[1] == "fixup" {
            Command::Fixup
        } else {
            Command::Squash
        };
        let mut insertion = position + 1;
        while next.get(insertion).is_some_and(combines) {
            insertion += 1;
        }
        next.insert(insertion, moved);
        // The rows from the insertion on have shifted, so the scan resumes there.
        index = insertion;
    }
    next
}

pub(super) fn validate_actions(rows: &[Row]) -> Checked {
    match rows.iter().find(|row| row.action != Command::Drop) {
        None => refuse("Keep at least one commit in the rebase plan."),
        Some(first) if combines(first) => refuse("The first retained commit must be Pick, Reword, or Edit."),
        Some(_) => Ok(()),
    }
}

/// Git writes the instructions that rebuild merges, so a plan with merges may change commits but
/// not their order or number of parents.
pub(super) fn validate_merge_plan(plan: &RepositoryInteractiveRebasePlan, rows: &[Row], autosquash: bool) -> Checked {
    let reviewed = plan.commits.iter().rev();
    if autosquash
        || rows.len() != plan.commits.len()
        || rows
            .iter()
            .zip(reviewed)
            .any(|(row, reviewed)| row.commit_id != reviewed.commit_id || combines(row))
    {
        return refuse(
            "Merge plans preserve their topology: use Pick, Reword, Edit or Drop without reordering or combining commits.",
        );
    }
    if rows
        .iter()
        .any(|row| row.parents.len() > 1 && !matches!(row.action, Command::Pick | Command::Reword))
    {
        return refuse(
            "A merge node must be kept. Its message can be reworded; edit or drop individual commits on its branches.",
        );
    }
    Ok(())
}

/// The retained rows, each with the squash and fixup rows that are combined into it.
fn message_groups(rows: &[Row]) -> Checked<Vec<Vec<&Row>>> {
    let mut groups: Vec<Vec<&Row>> = Vec::new();
    for row in rows.iter().filter(|row| row.action != Command::Drop) {
        if !combines(row) {
            groups.push(vec![row]);
        } else if let Some(group) = groups.last_mut() {
            group.push(row);
        } else {
            return refuse("A squash or fixup needs an earlier retained commit.");
        }
    }
    Ok(groups)
}

fn has_squash(group: &[&Row]) -> bool {
    group.iter().any(|row| row.action == Command::Squash)
}

fn needs_message(group: &[&Row]) -> bool {
    group.first().is_some_and(|row| row.action == Command::Reword) || has_squash(group)
}

/// Whether the group's commit gets its message while the rebase is stopped at it. The squashed
/// messages are then appended to whatever the user wrote, instead of replacing it.
fn append_to_amendment(group: &[&Row]) -> bool {
    group
        .first()
        .is_some_and(|row| row.action == Command::Edit && row.combined_message.is_none())
        && has_squash(group)
}

/// The contents of the message files, in the order [`build_plan`] refers to them.
pub(super) fn collect_message_contents(rows: &[Row]) -> Checked<Vec<String>> {
    Ok(message_groups(rows)?
        .iter()
        .filter(|group| needs_message(group))
        .map(|group| {
            if append_to_amendment(group) {
                group
                    .iter()
                    .filter(|row| row.action == Command::Squash)
                    .map(|row| trim_end(&commit_message(row)).to_owned())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                combined_message(group)
            }
        })
        .collect())
}

fn commit_message(row: &Row) -> String {
    let normalize = |value: &str| value.replace("\r\n", "\n").replace('\r', "\n");
    let subject = normalize(&row.subject);
    let subject = subject
        .split('\n')
        .next()
        .unwrap_or_default()
        .trim_matches(is_javascript_whitespace);
    let body = normalize(&row.body);
    let body = trim_end(body.trim_start_matches('\n'));
    match (subject.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{body}\n"),
        (false, true) => format!("{subject}\n"),
        (false, false) => format!("{subject}\n\n{body}\n"),
    }
}

fn combined_message(group: &[&Row]) -> String {
    let Some((first, rest)) = group.split_first() else {
        return String::new();
    };
    if let Some(message) = first.combined_message.as_deref().filter(|_| has_squash(group)) {
        return format!("{}\n", trim_end(message));
    }
    let parts: Vec<String> = std::iter::once(first)
        .chain(rest.iter().filter(|row| row.action == Command::Squash))
        .map(|row| trim_end(&commit_message(row)).to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    format!("{}\n", parts.join("\n\n"))
}

fn single_line(value: &str) -> String {
    value
        .split(is_javascript_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The document the sequence editor installs. No line opens an editor: a reworded or squashed
/// message is applied by an `exec` line that reads it from its file. `rows` are final,
/// `message_files` belong to the contents of [`collect_message_contents`].
pub(super) fn build_plan(
    rows: &[Row],
    message_files: &[String],
    plan: &RepositoryInteractiveRebasePlan,
    update_refs: bool,
    message_editor: &str,
) -> Checked<SequencePlan> {
    let mut files = message_files.iter();
    // Keyed by the last commit of a group: only after it is the combined commit complete.
    let mut messages: HashMap<&str, String> = HashMap::new();
    let mut references: HashMap<&str, Vec<&str>> = HashMap::new();
    for group in message_groups(rows)? {
        let Some(last) = group.last().map(|row| row.commit_id.as_str()) else {
            continue;
        };
        if needs_message(&group) {
            if let Some(file) = files.next().map(|path| shell_quote(path)) {
                messages.insert(
                    last,
                    if append_to_amendment(&group) {
                        format!("exec {message_editor} {file}")
                    } else {
                        format!(
                            "exec git commit --amend --allow-empty --allow-empty-message --cleanup=verbatim --no-verify --file {file}"
                        )
                    },
                );
            }
        }
        if update_refs {
            let names = plan
                .dependent_branches
                .iter()
                .filter(|branch| !branch.checked_out && group.iter().any(|row| row.commit_id == branch.commit_id))
                .map(|branch| branch.full_name.as_str());
            references.insert(last, names.collect());
        }
    }

    let mut lines = vec!["# Git Workbench writes this reviewed plan.".to_owned()];
    let mut replacements = Vec::with_capacity(rows.len());
    for row in rows {
        let commit_id = row.commit_id.as_str();
        let mut fragment = vec![if row.parents.len() > 1 {
            MERGE_PLACEHOLDER.to_owned()
        } else {
            let action = match row.action {
                Command::Pick | Command::Reword => "pick",
                Command::Squash | Command::Fixup => "fixup",
                Command::Edit => "edit",
                Command::Drop => "drop",
            };
            format!("{action} {commit_id} {}", single_line(&row.subject))
        }];
        fragment.extend(messages.remove(commit_id));
        lines.extend(fragment.iter().cloned());
        for reference in references.get(commit_id).into_iter().flatten() {
            lines.push(format!("update-ref {reference}"));
        }
        replacements.push(SequenceReplacement {
            commit_id: commit_id.to_owned(),
            lines: fragment,
        });
    }
    let mut document = SequencePlan::new(format!("{}\n", lines.join("\n")));
    if plan.merge_commit_count > 0 {
        document.replacements = Some(replacements);
        document.update_refs = Some(if update_refs {
            plan.dependent_branches
                .iter()
                .filter(|branch| {
                    !branch.checked_out
                        && rows
                            .iter()
                            .any(|row| row.commit_id == branch.commit_id && row.action != Command::Drop)
                })
                .map(|branch| branch.full_name.clone())
                .collect()
        } else {
            Vec::new()
        });
    }
    Ok(document)
}

/// The commit the rebase starts from. Git leaves the first picks alone while they stand on what they
/// stood on before, and everything they wrote stays in the files.
pub(super) fn unchanged_base<'a>(
    plan: &'a RepositoryInteractiveRebasePlan,
    rows: &'a [Row],
    update_refs: bool,
) -> Option<&'a str> {
    let mut base = plan.onto_commit_id.as_deref();
    if plan.merge_commit_count > 0 || base.is_none() {
        return base;
    }
    for row in rows {
        if row.action != Command::Pick || row.parents.first().map(String::as_str) != base {
            break;
        }
        base = Some(&row.commit_id);
        let moves_a_branch =
            |branch: &RepositoryInteractiveRebaseBranch| !branch.checked_out && branch.commit_id == row.commit_id;
        if update_refs && plan.dependent_branches.iter().any(moves_a_branch) {
            break;
        }
    }
    base
}

/// The rebase command. Every setting of the repository that could change what a reviewed plan
/// means (abbreviated commands, autosquash, autostash, fork point, reference updates, merges) is
/// overridden.
pub(super) fn rebase_args(plan: &RepositoryInteractiveRebasePlan, update_refs: bool) -> Vec<String> {
    let mut args = crate::git_args![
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
        if plan.merge_commit_count > 0 {
            "--rebase-merges=no-rebase-cousins"
        } else {
            "--no-rebase-merges"
        },
        if update_refs {
            "--update-refs"
        } else {
            "--no-update-refs"
        },
    ];
    match &plan.onto_commit_id {
        Some(onto) => args.extend(crate::git_args!["--onto", onto.as_str(), onto.as_str()]),
        None => args.push("--root".to_owned()),
    }
    args.push(plan.branch_name.clone());
    args
}
