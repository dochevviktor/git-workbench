//! What changed between two commits of a submodule.

use std::path::Path;

use super::{
    read_options, resolve, safe_directory_path, RepositorySubmodule, RepositorySubmoduleCommit,
    RepositorySubmoduleComparison, RepositorySubmoduleComparisonArea, READ_OUTPUT_LIMIT,
};
use crate::error::Result;
use crate::git::GitRun;
use crate::git_args;
use crate::ipc::validate::is_object_id;
use crate::repositories::history::{contract_date, RAW_DATES};
use crate::text::truncate_utf16;

/// The date is printed as [`RAW_DATES`] says: for some commits `%aI` ends the whole command.
const FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ad%x00%s%x00";
const COMMIT_LIMIT: usize = 100;

/// Bounded, local object reads for the selected staged/unstaged gitlink comparison.
///
/// `submodule` comes from [`super::read_submodule_context`] for the repository at `cwd`. Nothing
/// is fetched: a commit the child does not have is named in `before` or `after` and is missing
/// from `commits`. The comparison is empty when the child is not initialized or can only be
/// reached through a symbolic link.
pub async fn read_submodule_comparison(
    runner: &dyn GitRun,
    cwd: &Path,
    submodule: &RepositorySubmodule,
    area: RepositorySubmoduleComparisonArea,
) -> Result<RepositorySubmoduleComparison> {
    let revisions = &submodule.revisions;
    let (before, after) = match area {
        RepositorySubmoduleComparisonArea::Staged => (revisions.head.clone(), revisions.index.clone()),
        RepositorySubmoduleComparisonArea::Unstaged => (revisions.index.clone(), revisions.working.clone()),
    };
    let mut comparison = RepositorySubmoduleComparison {
        before: before.clone(),
        after: after.clone(),
        commits: Vec::new(),
        ahead: None,
        behind: None,
        truncated: false,
    };
    if !submodule.initialized || !safe_directory_path(cwd, &submodule.path).await? {
        return Ok(comparison);
    }
    let child_cwd = resolve(cwd, &submodule.path);
    let same = before == after;
    let mut available: Vec<String> = Vec::new();
    for id in [before.as_ref(), after.as_ref().filter(|_| !same)]
        .into_iter()
        .flatten()
    {
        let arguments = git_args!["cat-file", "-e", format!("{id}^{{commit}}")];
        match runner.run(&arguments, read_options(&child_cwd, 1_024)).await {
            Ok(_) => available.push(id.clone()),
            Err(error) if error.is_git_command() => {}
            Err(error) => return Err(error),
        }
    }
    if available.is_empty() {
        return Ok(comparison);
    }
    let both = match (&before, &after) {
        (Some(before), Some(after)) if available.contains(before) && available.contains(after) => {
            Some(format!("{before}...{after}"))
        }
        _ => None,
    };

    let mut arguments = git_args![
        "log",
        "--no-show-signature",
        "--no-decorate",
        "--no-ext-diff",
        "--no-textconv",
        "--topo-order",
        if same { "--max-count=1" } else { "--max-count=101" },
        RAW_DATES,
        FORMAT,
    ];
    match &both {
        Some(range) if !same => arguments.push(range.clone()),
        _ => arguments.extend(available.iter().cloned()),
    }
    arguments.push("--".to_owned());
    let log = runner
        .run(&arguments, read_options(&child_cwd, READ_OUTPUT_LIMIT))
        .await?;
    collect_commits(&log.text(), &mut comparison.commits);
    comparison.truncated = comparison.commits.len() > COMMIT_LIMIT;
    comparison.commits.truncate(COMMIT_LIMIT);
    // The two compared commits are always shown, wherever the limit fell.
    for id in &available {
        if !comparison.commits.iter().any(|commit| &commit.id == id) {
            let arguments = git_args![
                "log",
                "--no-show-signature",
                "--no-decorate",
                "-1",
                RAW_DATES,
                FORMAT,
                id.as_str(),
                "--"
            ];
            let log = runner
                .run(&arguments, read_options(&child_cwd, READ_OUTPUT_LIMIT))
                .await?;
            collect_commits(&log.text(), &mut comparison.commits);
        }
    }
    if let Some(range) = both {
        let arguments = git_args!["rev-list", "--left-right", "--count", range, "--"];
        let counts = runner.run(&arguments, read_options(&child_cwd, 1_024)).await?.text();
        let mut counts = counts
            .split_whitespace()
            .map(|count| count.parse::<u64>().unwrap_or_default());
        comparison.behind = Some(counts.next().unwrap_or_default());
        comparison.ahead = Some(counts.next().unwrap_or_default());
    }
    Ok(comparison)
}

/// Reads complete five-field records and leaves out commits that are already listed.
fn collect_commits(output: &str, commits: &mut Vec<RepositorySubmoduleCommit>) {
    let fields: Vec<&str> = output.split('\0').collect();
    for record in fields.chunks_exact(5) {
        let id = record[0].trim();
        if !is_object_id(id) || commits.iter().any(|commit| commit.id == id) {
            continue;
        }
        commits.push(RepositorySubmoduleCommit {
            id: id.to_owned(),
            parents: record[1]
                .split(' ')
                .filter(|parent| is_object_id(parent))
                .take(64)
                .map(str::to_owned)
                .collect(),
            subject: truncate_utf16(record[4], 4_096).to_owned(),
            author: truncate_utf16(record[2], 4_096).to_owned(),
            date: contract_date(record[3]),
        });
    }
}
