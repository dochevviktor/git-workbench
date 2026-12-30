//! Stash lists that Git would take long to make.

use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::testing::TempRepo;

/// Adds `count` empty stashes to the list of a repository that has a commit. Each has its number in
/// the list as its message, `stash 0` for the first. Returns their commits in that order.
pub(crate) async fn many_stashes(repository: &TempRepo, count: usize) -> Vec<String> {
    let base = repository.head().await;
    let log_path = repository.git_dir().join("logs/refs/stash");
    let mut log = std::fs::read_to_string(log_path).unwrap_or_default();
    let first = log.lines().count();
    let marks = repository.sibling("marks");
    let who = "committer T <t@example.test> 1700000000 +0000";
    let mut stream = format!("commit refs/import/index\nmark :1\n{who}\ndata 0\nfrom {base}\n\n");
    for index in 0..count {
        let message = format!("On main: stash {}", first + index);
        stream.push_str(&format!(
            "reset refs/import/stash\nfrom {base}\n\ncommit refs/import/stash\nmark :{}\n{who}\ndata {}\n{message}\n\
             from {base}\nmerge :1\n\n",
            index + 2,
            message.len()
        ));
    }
    let args = git_args![
        "fast-import",
        "--quiet",
        "--force",
        format!("--export-marks={}", marks.display())
    ];
    let options = RunOptions::new(&repository.path).stdin(stream);
    repository.runner.run(&args, options).await.expect("an import");
    let mut commits = vec![String::new(); count];
    for line in std::fs::read_to_string(marks).expect("the marks").lines() {
        let (mark, id) = line.split_once(' ').expect("a mark");
        if let Some(index) = mark[1..].parse::<usize>().expect("a number").checked_sub(2) {
            id.clone_into(&mut commits[index]);
        }
    }
    // Every line names the commit of the one before it.
    let mut previous = match log.lines().last() {
        Some(line) => line.split(' ').nth(1).expect("a commit").to_owned(),
        None => "0".repeat(base.len()),
    };
    for (index, commit) in commits.iter().enumerate() {
        log.push_str(&format!(
            "{previous} {commit} T <t@example.test> 1700000000 +0000\tOn main: stash {}\n",
            first + index
        ));
        previous.clone_from(commit);
    }
    repository.git(&["update-ref", "refs/stash", &previous]).await;
    repository.write(".git/logs/refs/stash", log);
    for name in ["refs/import/index", "refs/import/stash"] {
        repository.git(&["update-ref", "-d", name]).await;
    }
    commits
}
