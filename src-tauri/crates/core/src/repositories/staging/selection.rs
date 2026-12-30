//! Builds the patch for one hunk, or for some lines of one, out of the diff the user looked at.
//!
//! The result is applied without a person looking at it, so it must be exact in three respects:
//!
//! - **Bytes.** Lines are handled as bytes. The text shown to the user replaces what is not UTF-8,
//!   and a patch made from that text would write the replacement characters into the file.
//! - **Place.** `git apply` starts to look for a hunk at the line its header names on the side that
//!   is written, and takes the nearest place that matches. The header of a hunk taken out of a
//!   larger diff counts the hunks before it, which are not applied, so in a repetitive file (or
//!   without context) it leads to the wrong copy. [`Numbering::Applied`] names the line at which the
//!   target really has the text.
//! - **The end of the file.** A last line without a line ending can stop being the last line when
//!   only part of a change is selected. It then gets a line ending; Git would otherwise join it
//!   with the line that follows.

use std::collections::HashSet;

use super::{RepositoryWorkingChangeSelection, WorkingChangeActionError};
use crate::error::Result;

/// The context lines kept on each side of a selection of lines.
const PATCH_CONTEXT_LINES: usize = 3;
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file";

/// Which line numbers the hunk header of the result carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::repositories) enum Numbering {
    /// Those of the diff the lines come from, for display.
    Shown,
    /// The line at which the changed side holds the text, moved by `offset` lines when the target
    /// is not that side itself but a later version of it.
    Applied { offset: i64 },
}

/// The part of the target a patch replaces, context included, as zero-based lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::repositories) struct TargetRange {
    pub start: u64,
    pub count: u64,
}

pub(in crate::repositories) struct SelectedPatch {
    /// Empty when the selection holds no changed line.
    pub bytes: Vec<u8>,
    pub target: TargetRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Context,
    Add,
    Remove,
    Note,
}

#[derive(Debug, Clone, Copy)]
struct Line<'a> {
    kind: Kind,
    /// The line without its marker and line ending.
    body: &'a [u8],
    /// Whether the line ends with a line feed in the file.
    newline: bool,
    /// How many lines of each side of the file precede it.
    old_before: u64,
    new_before: u64,
}

impl Line<'_> {
    fn is_change(&self) -> bool {
        matches!(self.kind, Kind::Add | Kind::Remove)
    }
}

pub(in crate::repositories) struct Hunk<'a> {
    /// Zero-based first line and length of the hunk on each side.
    pub old: TargetRange,
    pub new: TargetRange,
    suffix: &'a [u8],
    lines: Vec<Line<'a>>,
}

pub(in crate::repositories) struct Patch<'a> {
    preamble: Vec<&'a [u8]>,
    pub hunks: Vec<Hunk<'a>>,
}

/// Parses the diff of one file. A diff without a textual hunk is an error, and so is the diff of a
/// file that changed its type: Git shows it as two, and no part of either is a file by itself.
pub(in crate::repositories) fn parse_patch(content: &[u8]) -> Result<Patch<'_>> {
    let source = content.strip_suffix(b"\n").unwrap_or(content);
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    // The lines of a hunk start with their marker.
    if lines.iter().filter(|line| line.starts_with(b"diff --git ")).count() > 1 {
        return Err(WorkingChangeActionError::new(
            "This file changed its type, into a symbolic link for example. Select the whole file.",
        )
        .into());
    }
    let first = lines
        .iter()
        .position(|line| line.starts_with(b"@@ -"))
        .ok_or_else(|| WorkingChangeActionError::new("The selected diff has no textual hunks."))?;
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    let (mut old, mut new) = (0, 0);
    for &line in &lines[first..] {
        if let Some(hunk) = parse_hunk_header(line) {
            (old, new) = (hunk.old.start, hunk.new.start);
            hunks.push(hunk);
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            continue;
        };
        if line == NO_NEWLINE {
            if let Some(previous) = hunk.lines.last_mut() {
                previous.newline = false;
            }
            hunk.lines.push(Line {
                kind: Kind::Note,
                body: line,
                newline: true,
                old_before: old,
                new_before: new,
            });
            continue;
        }
        let kind = match line.first() {
            Some(b' ') => Kind::Context,
            Some(b'-') => Kind::Remove,
            Some(b'+') => Kind::Add,
            _ => {
                return Err(WorkingChangeActionError::new("Git returned a diff with an invalid hunk line.").into());
            }
        };
        hunk.lines.push(Line {
            kind,
            body: &line[1..],
            newline: true,
            old_before: old,
            new_before: new,
        });
        old += u64::from(kind != Kind::Add);
        new += u64::from(kind != Kind::Remove);
    }
    Ok(Patch {
        preamble: lines[..first].to_vec(),
        hunks,
    })
}

/// Whether the selected lines are all changed lines of the only hunk.
pub(super) fn selects_everything(content: &[u8], line_indexes: &[u32]) -> Result<bool> {
    let parsed = parse_patch(content)?;
    let selected: HashSet<usize> = line_indexes.iter().map(|index| *index as usize).collect();
    Ok(is_complete(&parsed, Some(&selected)))
}

/// Whether the selection is the whole change of the file's text. `None` selects a whole hunk.
fn is_complete(parsed: &Patch<'_>, selected: Option<&HashSet<usize>>) -> bool {
    let [hunk] = &parsed.hunks[..] else {
        return false;
    };
    selected.is_none_or(|selected| {
        hunk.lines
            .iter()
            .enumerate()
            .all(|(index, line)| !line.is_change() || selected.contains(&index))
    })
}

/// `@@ -<start>[,<count>] +<start>[,<count>] @@<suffix>`.
fn parse_hunk_header(line: &[u8]) -> Option<Hunk<'_>> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (old, rest) = parse_range(rest)?;
    let (new, rest) = parse_range(rest.strip_prefix(b" +")?)?;
    Some(Hunk {
        old,
        new,
        suffix: rest.strip_prefix(b" @@")?,
        lines: Vec::new(),
    })
}

/// A range as zero-based lines. Git names the line *before* an empty range.
fn parse_range(text: &[u8]) -> Option<(TargetRange, &[u8])> {
    let (start, rest) = parse_number(text)?;
    let (count, rest) = match rest.strip_prefix(b",") {
        Some(rest) => parse_number(rest)?,
        None => (1, rest),
    };
    let start = if count == 0 { start } else { start.saturating_sub(1) };
    Some((TargetRange { start, count }, rest))
}

fn parse_number(text: &[u8]) -> Option<(u64, &[u8])> {
    let end = text
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(text.len());
    let number = std::str::from_utf8(&text[..end]).ok()?.parse().ok()?;
    Some((number, &text[end..]))
}

/// Builds a Git patch that contains one complete hunk or the selected changed lines of one.
///
/// `reverse` says that the patch is going to be applied in reverse, to the new side: a forward
/// patch keeps the old lines that are not selected, a reverse one the new lines. In a replacement
/// the lines are taken in pairs, the first removed with the first added one, and so on; that is the
/// order in which kept and changed lines appear in the result.
pub(in crate::repositories) fn select_patch(
    content: &[u8],
    selection: &RepositoryWorkingChangeSelection,
    reverse: bool,
    numbering: Numbering,
) -> Result<SelectedPatch> {
    let parsed = parse_patch(content)?;
    let (number, selected) = match selection {
        RepositoryWorkingChangeSelection::File {} => {
            return Err(WorkingChangeActionError::new("Select at least one changed line.").into());
        }
        RepositoryWorkingChangeSelection::Hunk { hunk, .. } => (*hunk, None),
        RepositoryWorkingChangeSelection::Lines { hunk, line_indexes, .. } => (
            *hunk,
            Some(
                line_indexes
                    .iter()
                    .map(|index| *index as usize)
                    .collect::<HashSet<usize>>(),
            ),
        ),
    };
    let preamble = selected_preamble(&parsed, selected.as_ref(), reverse)?;
    let hunk = parsed.hunks.get(number as usize).ok_or_else(|| {
        WorkingChangeActionError::new("That diff hunk is no longer available. Refresh and try again.")
    })?;

    let (start, output) = match &selected {
        None => (
            0,
            hunk.lines
                .iter()
                .filter(|line| line.kind != Kind::Note)
                .copied()
                .collect(),
        ),
        Some(selected) => {
            if selected
                .iter()
                .any(|index| !hunk.lines.get(*index).is_some_and(Line::is_change))
            {
                return Err(WorkingChangeActionError::new("Only added or removed lines can be selected.").into());
            }
            selected_lines(&hunk.lines, selected, reverse)
        }
    };
    let output = terminated(output, reverse);
    let count = |without: Kind| output.iter().filter(|line| line.kind != without).count() as u64;
    let (old_count, new_count) = (count(Kind::Add), count(Kind::Remove));
    let (old_start, new_start) = match hunk.lines.get(start) {
        Some(line) => (line.old_before, line.new_before),
        None => (hunk.old.start, hunk.new.start),
    };
    let target = if reverse {
        TargetRange {
            start: new_start,
            count: new_count,
        }
    } else {
        TargetRange {
            start: old_start,
            count: old_count,
        }
    };
    if !output.iter().any(Line::is_change) {
        return Ok(SelectedPatch {
            bytes: Vec::new(),
            target,
        });
    }
    let (old_shown, new_shown) = match numbering {
        Numbering::Shown => (shown_start(old_start, old_count), shown_start(new_start, new_count)),
        Numbering::Applied { offset } => {
            let line = target.start.saturating_add_signed(offset) + 1;
            (line, line)
        }
    };

    let mut bytes = Vec::with_capacity(content.len().min(64 * 1024));
    for line in &preamble {
        bytes.extend_from_slice(line);
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(
        format!(
            "@@ -{} +{} @@",
            format_range(old_shown, old_count),
            format_range(new_shown, new_count)
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(hunk.suffix);
    bytes.push(b'\n');
    for line in &output {
        bytes.push(match line.kind {
            Kind::Add => b'+',
            Kind::Remove => b'-',
            Kind::Context | Kind::Note => b' ',
        });
        bytes.extend_from_slice(line.body);
        bytes.push(b'\n');
        if !line.newline {
            bytes.extend_from_slice(NO_NEWLINE);
            bytes.push(b'\n');
        }
    }
    Ok(SelectedPatch { bytes, target })
}

fn shown_start(before: u64, count: u64) -> u64 {
    before + u64::from(count > 0)
}

fn format_range(start: u64, count: u64) -> String {
    if count == 1 {
        start.to_string()
    } else {
        format!("{start},{count}")
    }
}

/// The first line taken from the hunk, and the lines of the new one.
fn selected_lines<'a>(lines: &[Line<'a>], selected: &HashSet<usize>, reverse: bool) -> (usize, Vec<Line<'a>>) {
    let (Some(&lowest), Some(&highest)) = (selected.iter().min(), selected.iter().max()) else {
        return (0, Vec::new());
    };
    let context = |line: &&Line<'_>| line.kind == Kind::Context;
    let first_group = changed_group(lines, lowest).start;
    let last_group = changed_group(lines, highest).end;
    let start = first_group
        - lines[..first_group]
            .iter()
            .rev()
            .take_while(context)
            .take(PATCH_CONTEXT_LINES)
            .count();
    let end = last_group
        + lines[last_group..]
            .iter()
            .take_while(context)
            .take(PATCH_CONTEXT_LINES)
            .count();
    let mut output = Vec::with_capacity(end - start);
    let mut index = start;
    while index < end {
        if lines[index].is_change() {
            let group = changed_group(lines, index);
            index = group.end;
            push_selected_group(&mut output, lines, group, selected, reverse);
        } else {
            if lines[index].kind == Kind::Context {
                output.push(lines[index]);
            }
            index += 1;
        }
    }
    (start, output)
}

/// The run of lines without context around the changed line `index`.
fn changed_group(lines: &[Line<'_>], index: usize) -> std::ops::Range<usize> {
    let changed = |line: &&Line<'_>| line.kind != Kind::Context;
    index - lines[..index].iter().rev().take_while(changed).count()
        ..index + lines[index..].iter().take_while(changed).count()
}

fn push_selected_group<'a>(
    output: &mut Vec<Line<'a>>,
    lines: &[Line<'a>],
    group: std::ops::Range<usize>,
    selected: &HashSet<usize>,
    reverse: bool,
) {
    let of = |kind: Kind| {
        group
            .clone()
            .filter(|index| lines[*index].kind == kind)
            .collect::<Vec<_>>()
    };
    let (removals, additions) = (of(Kind::Remove), of(Kind::Add));
    // The target of a forward patch has every removed line, that of a reverse patch every added one.
    // Those that are not selected stay, as context.
    let mut push = |index: Option<&usize>, in_target: bool| {
        let Some(&index) = index else {
            return;
        };
        let line = lines[index];
        if selected.contains(&index) {
            output.push(line);
        } else if in_target {
            output.push(Line {
                kind: Kind::Context,
                ..line
            });
        }
    };
    for pair in 0..removals.len().max(additions.len()) {
        push(removals.get(pair), !reverse);
        push(additions.get(pair), reverse);
    }
}

/// Gives every line of the result but the last a line ending.
///
/// Only the last line of a file can lack one. A line that lacks it and is followed by another in
/// the result gets one: an inserted line directly, a kept one by being replaced with itself.
fn terminated<'a>(lines: Vec<Line<'a>>, reverse: bool) -> Vec<Line<'a>> {
    let (inserted, deleted) = if reverse {
        (Kind::Remove, Kind::Add)
    } else {
        (Kind::Add, Kind::Remove)
    };
    let last = lines.iter().rposition(|line| line.kind != deleted);
    let mut output = Vec::with_capacity(lines.len() + 1);
    for (index, line) in lines.into_iter().enumerate() {
        if line.newline || line.kind == deleted || Some(index) == last {
            output.push(line);
            continue;
        }
        if line.kind == Kind::Context {
            output.push(Line { kind: deleted, ..line });
        }
        output.push(Line {
            kind: inserted,
            newline: true,
            ..line
        });
    }
    output
}

/// Text selections do not select a rename or mode change. Partial creations and deletions keep the
/// file.
fn selected_preamble(parsed: &Patch<'_>, selected: Option<&HashSet<usize>>, reverse: bool) -> Result<Vec<Vec<u8>>> {
    let has = |prefixes: &[&str]| parsed.preamble.iter().any(|line| starts_with_any(line, prefixes));
    let complete = is_complete(parsed, selected);
    let renamed = has(&["rename from ", "copy from "]);
    let keep_file = !complete
        && has(&[if reverse {
            "new file mode "
        } else {
            "deleted file mode "
        }]);
    let marker: &[u8] = if reverse { b"+++ " } else { b"--- " };
    let target = parsed.preamble.iter().find_map(|line| line.strip_prefix(marker));
    let rewrite = renamed || keep_file;
    let target = match target {
        Some(target) if !target.is_empty() && target != b"/dev/null" => target,
        _ if rewrite => {
            return Err(WorkingChangeActionError::new("Select the whole file for this metadata change.").into());
        }
        _ => b"",
    };
    let named = |lead: &str, sides: &[u8]| {
        let mut line = lead.as_bytes().to_vec();
        for (index, side) in sides.iter().enumerate() {
            if index > 0 {
                line.push(b' ');
            }
            line.extend(with_side(target, *side));
        }
        line
    };
    Ok(parsed
        .preamble
        .iter()
        .filter(|line| !starts_with_any(line, &["old mode ", "new mode ", "index "]))
        .filter(|line| {
            !rewrite
                || !starts_with_any(
                    line,
                    &[
                        "similarity index ",
                        "dissimilarity index ",
                        "rename ",
                        "copy ",
                        "new file mode ",
                        "deleted file mode ",
                    ],
                )
        })
        .map(|line| {
            if !rewrite {
                line.to_vec()
            } else if line.starts_with(b"diff --git ") {
                named("diff --git ", b"ab")
            } else if line.starts_with(b"--- ") {
                named("--- ", b"a")
            } else if line.starts_with(b"+++ ") {
                named("+++ ", b"b")
            } else {
                line.to_vec()
            }
        })
        .collect())
}

fn starts_with_any(line: &[u8], prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| line.starts_with(prefix.as_bytes()))
}

/// `a/path` or `"b/path"` with the given side letter.
fn with_side(target: &[u8], side: u8) -> Vec<u8> {
    let mut named = target.to_vec();
    let at = usize::from(named.first() == Some(&b'"'));
    if matches!(named.get(at..at + 2), Some(b"a/" | b"b/")) {
        named[at] = side;
    }
    named
}
