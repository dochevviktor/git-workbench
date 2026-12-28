//! Every selection of lines against the same edit made by hand.
//!
//! Each case is a file of its own in one repository, so that one `git apply` covers thousands of
//! them. The files are repetitive on purpose: a patch that is applied at a wrong but matching place
//! gives a different result.

use std::collections::HashMap;

use super::fixtures::Selection;
use super::observed::{nul_terminated, stage_arguments, Observed};
use super::selection::{select_patch, Numbering};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::testing::TempRepo;

/// A small deterministic generator (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn one_in(&mut self, chance: usize) -> bool {
        self.below(chance) == 0
    }
}

fn split_lines(content: &[u8]) -> Vec<Vec<u8>> {
    content
        .split_inclusive(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

fn random_line(random: &mut Random) -> Vec<u8> {
    let long = "x".repeat(9_000);
    let texts: [&[u8]; 13] = [
        b"a",
        b"a",
        b"b",
        b"b",
        b"",
        b" ",
        b"\t",
        b"caf\xe9",
        b"\xff\xfe",
        b"-- ",
        b"++ b",
        b"@@ -1 +1 @@",
        b"\\ note",
    ];
    let mut line = if random.one_in(120) {
        long.into_bytes()
    } else {
        texts[random.below(texts.len())].to_vec()
    };
    line.extend_from_slice(if random.one_in(5) { b"\r\n" } else { b"\n" });
    line
}

/// An old and a new version of a file.
fn random_edit(random: &mut Random) -> (Vec<u8>, Vec<u8>) {
    let length = [0, 1, 2, 3, 5, 9, 14, 30][random.below(8)];
    let mut old: Vec<Vec<u8>> = (0..length).map(|_| random_line(random)).collect();
    let mut new = old.clone();
    for _ in 0..1 + random.below(3) {
        let at = match random.below(4) {
            0 => 0,
            1 => new.len(),
            _ => random.below(new.len() + 1),
        };
        let removed = random.below(3).min(new.len() - at);
        let added: Vec<Vec<u8>> = (0..random.below(3)).map(|_| random_line(random)).collect();
        new.splice(at..at + removed, added);
    }
    for side in [&mut old, &mut new] {
        if random.one_in(3) {
            if let Some(last) = side.last_mut() {
                last.pop();
            }
        }
    }
    (old.concat(), new.concat())
}

/// One hunk as the user sees it: the first line of each side, and the lines with their marker.
struct ShownHunk {
    old: usize,
    new: usize,
    lines: Vec<(u8, Vec<u8>)>,
}

fn shown_hunks(patch: &[u8]) -> Vec<ShownHunk> {
    let mut hunks: Vec<ShownHunk> = Vec::new();
    for line in split_lines(patch) {
        if line.starts_with(b"@@ -") {
            let text = String::from_utf8_lossy(&line).into_owned();
            let range = |part: &str| {
                let mut numbers = part[1..].split(',').map(|number| number.parse::<usize>().unwrap());
                let start = numbers.next().unwrap();
                if numbers.next() == Some(0) {
                    start
                } else {
                    start - 1
                }
            };
            let mut parts = text.split(' ').skip(1);
            hunks.push(ShownHunk {
                old: range(parts.next().unwrap()),
                new: range(parts.next().unwrap()),
                lines: Vec::new(),
            });
        } else if let Some(hunk) = hunks.last_mut() {
            if line[0] == b'\\' {
                // The line before it has no line ending in the file.
                hunk.lines.last_mut().unwrap().1.pop();
            }
            hunk.lines.push((line[0], line[1..].to_vec()));
        }
    }
    hunks
}

/// Makes the selected line changes directly: to the old file, or back from the new one.
fn by_hand(target: &[u8], hunk: &ShownHunk, selected: &[u32], reverse: bool) -> Vec<u8> {
    let target = split_lines(target);
    let start = if reverse { hunk.new } else { hunk.old };
    let mut result: Vec<Vec<u8>> = target[..start].to_vec();
    let mut used = start;
    let mut removed: Vec<(bool, Vec<u8>)> = Vec::new();
    let mut added: Vec<(bool, Vec<u8>)> = Vec::new();
    let flush = |removed: &mut Vec<(bool, Vec<u8>)>, added: &mut Vec<(bool, Vec<u8>)>, result: &mut Vec<Vec<u8>>| {
        for pair in 0..removed.len().max(added.len()) {
            if let Some((chosen, line)) = removed.get(pair) {
                if *chosen == reverse {
                    result.push(line.clone());
                }
            }
            if let Some((chosen, line)) = added.get(pair) {
                if *chosen != reverse {
                    result.push(line.clone());
                }
            }
        }
        removed.clear();
        added.clear();
    };
    for (index, (marker, line)) in hunk.lines.iter().enumerate() {
        let chosen = selected.contains(&(index as u32));
        match marker {
            b'-' => removed.push((chosen, line.clone())),
            b'+' => added.push((chosen, line.clone())),
            b' ' => {
                flush(&mut removed, &mut added, &mut result);
                result.push(line.clone());
            }
            _ => continue,
        }
        used += usize::from(*marker == b' ' || *marker == if reverse { b'+' } else { b'-' });
    }
    flush(&mut removed, &mut added, &mut result);
    result.extend_from_slice(&target[used..]);
    let last = result.len().saturating_sub(1);
    for (index, line) in result.iter_mut().enumerate() {
        if index != last && line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
    }
    result.concat()
}

struct Case {
    old: Vec<u8>,
    new: Vec<u8>,
    hunk: usize,
    /// Which of the changed lines of the hunk are selected, as bits.
    subset: u64,
}

struct Bench {
    repository: TempRepo,
    context: u8,
}

fn name(index: usize) -> String {
    format!("case-{index:06}")
}

impl Bench {
    async fn run(&self, args: Vec<String>, stdin: Vec<u8>) -> Vec<u8> {
        let options = RunOptions::new(&self.repository.path)
            .timeout_ms(120_000)
            .max_output_bytes(512 * 1024 * 1024)
            .stdin(stdin);
        match self.repository.runner.run(&args, options).await {
            Ok(output) => output.stdout,
            Err(error) => panic!("{args:?}: {:?}", error.git_command().map(|command| &command.stderr)),
        }
    }

    /// Puts one content per case into the index, or removes the entry.
    async fn set_index(&self, contents: &[Option<Vec<u8>>]) {
        self.set_files(contents);
        self.run(stage_arguments(), nul_terminated((0..contents.len()).map(name)))
            .await;
    }

    fn set_files(&self, contents: &[Option<Vec<u8>>]) {
        for (index, content) in contents.iter().enumerate() {
            let path = self.repository.path.join(name(index));
            match content {
                Some(content) => std::fs::write(path, content).unwrap(),
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    fn files(&self, count: usize) -> Vec<Option<Vec<u8>>> {
        (0..count)
            .map(|index| std::fs::read(self.repository.path.join(name(index))).ok())
            .collect()
    }

    async fn index(&self, count: usize) -> Vec<Option<Vec<u8>>> {
        let names: Vec<u8> = (0..count)
            .flat_map(|index| format!(":{}\n", name(index)).into_bytes())
            .collect();
        let output = self.run(git_args!["cat-file", "--batch"], names).await;
        let mut rest = &output[..];
        (0..count)
            .map(|_| {
                let end = rest.iter().position(|byte| *byte == b'\n').unwrap();
                let header = String::from_utf8_lossy(&rest[..end]).into_owned();
                rest = &rest[end + 1..];
                let size: usize = header.rsplit(' ').next()?.parse().ok()?;
                let content = rest[..size].to_vec();
                rest = &rest[size + 1..];
                Some(content)
            })
            .collect()
    }

    /// The patch of each case that differs, through the reader the actions use.
    async fn patches(&self, cached: bool) -> HashMap<usize, Vec<u8>> {
        let observed = Observed::new(&*self.repository.runner);
        let mut args = git_args![
            "diff",
            "--full-index",
            "--patch",
            "-M",
            "-C",
            format!("--unified={}", self.context)
        ];
        if cached {
            args.push("--cached".into());
        }
        let options = RunOptions::new(&self.repository.path)
            .timeout_ms(120_000)
            .max_output_bytes(512 * 1024 * 1024);
        observed.run(&args, options).await.unwrap();
        let mut patches = HashMap::new();
        let mut current: Option<usize> = None;
        for line in split_lines(&observed.diff()) {
            if let Some(header) = line.strip_prefix(b"diff --git a/case-") {
                current = Some(String::from_utf8_lossy(&header[..6]).parse().unwrap());
            }
            patches
                .entry(current.unwrap())
                .or_insert_with(Vec::new)
                .extend_from_slice(&line);
        }
        patches
    }

    async fn apply(&self, patches: Vec<u8>, flags: &[&str]) {
        let mut args = git_args!["apply", "--whitespace=nowarn"];
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        if self.context == 0 {
            args.push("--unidiff-zero".into());
        }
        self.run(args, patches).await;
    }

    fn selection(&self, hunk: usize, line_indexes: Vec<u32>) -> Selection {
        Selection::Lines {
            hunk: hunk as u32,
            line_indexes,
            context_lines: Some(self.context),
            entire_file: None,
        }
    }
}

/// The changed lines of a hunk that the bits select.
fn chosen(hunk: &ShownHunk, subset: u64) -> Vec<u32> {
    let changed = (0..)
        .zip(&hunk.lines)
        .filter(|(_, (marker, _))| matches!(marker, b'-' | b'+'));
    changed
        .enumerate()
        .filter(|(bit, _)| subset & (1 << (bit % 64)) != 0)
        .map(|(_, (index, _))| index)
        .collect()
}

/// Generates edits until there are about `count` cases, with every subset of small hunks.
async fn generate(bench: &Bench, random: &mut Random, count: usize) -> Vec<Case> {
    let edits: Vec<_> = (0..count / 6)
        .map(|_| random_edit(random))
        .filter(|(old, new)| old != new)
        .collect();
    let side = |new: bool| -> Vec<_> {
        edits
            .iter()
            .map(|edit| Some(if new { edit.1.clone() } else { edit.0.clone() }))
            .collect()
    };
    bench.set_index(&side(false)).await;
    bench.set_files(&side(true));
    let patches = bench.patches(false).await;
    assert_eq!(patches.len(), edits.len(), "every edit has a patch");
    let mut cases = Vec::new();
    for (index, (old, new)) in edits.iter().enumerate() {
        for (number, hunk) in shown_hunks(&patches[&index]).iter().enumerate() {
            let changed = hunk
                .lines
                .iter()
                .filter(|(marker, _)| matches!(marker, b'-' | b'+'))
                .count();
            let all = (1u64 << changed) - 1;
            let subsets: Vec<u64> = if changed <= 4 {
                (1..=all).collect()
            } else {
                (0..10)
                    .map(|_| 1 + random.below(all as usize) as u64)
                    .chain([all, 1, 1 << (changed - 1)])
                    .collect()
            };
            cases.extend(subsets.into_iter().map(|subset| Case {
                old: old.clone(),
                new: new.clone(),
                hunk: number,
                subset,
            }));
        }
    }
    for index in 0..edits.len() {
        let _ = std::fs::remove_file(bench.repository.path.join(name(index)));
    }
    cases
}

/// Builds the patch of every case and what it must lead to.
fn build(
    bench: &Bench,
    cases: &[Case],
    patches: &HashMap<usize, Vec<u8>>,
    reverse: bool,
    vanishes: impl Fn(&[u8]) -> bool,
) -> (Vec<u8>, Vec<Option<Vec<u8>>>) {
    let mut combined = Vec::new();
    let mut expected = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let patch = &patches[&index];
        let hunks = shown_hunks(patch);
        let hunk = &hunks[case.hunk];
        let selected = chosen(hunk, case.subset);
        let selection = bench.selection(case.hunk, selected.clone());
        let built = select_patch(patch, &selection, reverse, Numbering::Applied { offset: 0 }).unwrap();
        combined.extend(built.bytes);
        let result = by_hand(if reverse { &case.new } else { &case.old }, hunk, &selected, reverse);
        expected.push((!vanishes(&result)).then_some(result));
    }
    (combined, expected)
}

fn compare(what: &str, cases: &[Case], actual: &[Option<Vec<u8>>], expected: &[Option<Vec<u8>>]) {
    for (index, case) in cases.iter().enumerate() {
        let text = |content: &Option<Vec<u8>>| content.as_ref().map(|bytes| bytes.escape_ascii().to_string());
        assert!(
            actual[index] == expected[index],
            "{what}, case {index}: old {:?}, new {:?}, hunk {}, lines {:b}\n  got {:?}\n want {:?}",
            case.old.escape_ascii().to_string(),
            case.new.escape_ascii().to_string(),
            case.hunk,
            case.subset,
            text(&actual[index]),
            text(&expected[index]),
        );
    }
}

/// Returns how many patches were compared.
async fn check_modifications(context: u8, seed: u64, count: usize) -> usize {
    let bench = Bench {
        repository: TempRepo::init().await,
        context,
    };
    let mut random = Random(seed);
    let cases = generate(&bench, &mut random, count).await;
    let old: Vec<_> = cases.iter().map(|case| Some(case.old.clone())).collect();
    let new: Vec<_> = cases.iter().map(|case| Some(case.new.clone())).collect();
    bench.set_index(&old).await;
    bench.set_files(&new);
    let patches = bench.patches(false).await;

    // Unstage: from the new version in the index, back towards the old one.
    let (reverse, restored) = build(&bench, &cases, &patches, true, |_| false);
    bench.set_index(&new).await;
    bench.apply(reverse.clone(), &["--cached", "--reverse"]).await;
    compare("unstage", &cases, &bench.index(cases.len()).await, &restored);
    // Discard: the same in the working tree.
    bench.apply(reverse, &["--reverse"]).await;
    compare("discard", &cases, &bench.files(cases.len()), &restored);

    // Stage, and then the rest as complete hunks.
    bench.set_index(&old).await;
    bench.set_files(&new);
    let (forward, staged) = build(&bench, &cases, &patches, false, |_| false);
    bench.apply(forward, &["--cached"]).await;
    compare("stage", &cases, &bench.index(cases.len()).await, &staged);
    loop {
        let remaining = bench.patches(false).await;
        if remaining.is_empty() {
            break;
        }
        let mut combined = Vec::new();
        for patch in remaining.values() {
            let selection = Selection::Hunk {
                hunk: 0,
                context_lines: Some(bench.context),
                entire_file: None,
            };
            let built = select_patch(patch, &selection, false, Numbering::Applied { offset: 0 }).unwrap();
            combined.extend(built.bytes);
        }
        bench.apply(combined, &["--cached"]).await;
    }
    compare("the rest", &cases, &bench.index(cases.len()).await, &new);
    cases.len() * 4
}

#[tokio::test]
async fn every_line_selection_equals_the_same_edit_made_by_hand() {
    let mut compared = 0;
    for (context, seed) in [(0, 11), (1, 12), (3, 13), (3, 14), (100, 15)] {
        compared += check_modifications(context, seed * 0x9E37_79B9, 1_800).await;
    }
    println!("{compared} patches compared for modified files");
    assert!(compared > 20_000);
}

/// Files that are created or deleted as a whole: a partial selection keeps the file, and a complete
/// one creates or removes it.
#[tokio::test]
async fn every_line_selection_of_a_new_or_deleted_file_equals_the_same_edit_made_by_hand() {
    let mut compared = 0;
    for (context, seed) in [(0, 21), (3, 22)] {
        let bench = Bench {
            repository: TempRepo::init().await,
            context,
        };
        bench
            .repository
            .git(&["commit", "--quiet", "--allow-empty", "-m", "empty"])
            .await;
        let mut random = Random(seed * 0x9E37_79B9);
        let mut cases = Vec::new();
        while cases.len() < 500 {
            let (content, _) = random_edit(&mut random);
            let count = split_lines(&content).len();
            if count == 0 || count > 9 {
                continue;
            }
            for _ in 0..6 {
                cases.push(Case {
                    old: Vec::new(),
                    new: content.clone(),
                    hunk: 0,
                    subset: 1 + random.below((1 << count) - 1) as u64,
                });
            }
        }
        let new: Vec<_> = cases.iter().map(|case| Some(case.new.clone())).collect();
        // Unstage part of an added file.
        bench.set_index(&new).await;
        let patches = bench.patches(true).await;
        let (reverse, expected) = build(&bench, &cases, &patches, true, <[u8]>::is_empty);
        bench.apply(reverse, &["--cached", "--reverse"]).await;
        compare("unstage added", &cases, &bench.index(cases.len()).await, &expected);

        // Restore part of a deleted file, and stage part of the deletion.
        bench.set_index(&new).await;
        bench.set_files(&vec![None; cases.len()]);
        for case in &mut cases {
            std::mem::swap(&mut case.old, &mut case.new);
        }
        let patches = bench.patches(false).await;
        let (forward, staged) = build(&bench, &cases, &patches, false, <[u8]>::is_empty);
        let (reverse, restored) = build(&bench, &cases, &patches, true, |_| false);
        bench.apply(forward, &["--cached"]).await;
        compare("stage deletion", &cases, &bench.index(cases.len()).await, &staged);
        bench.apply(reverse, &["--reverse"]).await;
        compare("restore deleted", &cases, &bench.files(cases.len()), &restored);
        compared += cases.len() * 3;
    }
    println!("{compared} patches compared for new and deleted files");
    assert!(compared > 2_500);
}
