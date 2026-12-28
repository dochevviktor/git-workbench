//! Git's merge, diff3 and zdiff3 conflict markers in a text file.
//!
//! The renderer parses the same text with `src/common/conflict-text.ts` to draw the regions of the
//! conflict editor. The two parsers must agree on every input: a region the editor shows and the
//! backend does not see (or the reverse) would make a finished resolution impossible to stage, or
//! let one with markers through. The table in the tests is generated from the TypeScript parser.
//!
//! Line endings and empty alternatives are kept byte for byte.

/// The shortest run of a marker character that Git writes and this parser recognises. A longer run
/// (`conflict-marker-size`) sets the width every other marker of the same region must have.
const MARKER_WIDTH: usize = 7;

/// One complete conflict region, markers included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictTextRegion {
    /// Position among the regions of the text, from 0.
    pub id: usize,
    /// Index of the line holding the opening marker, from 0.
    pub start_line: usize,
    /// Index of the line after the closing marker.
    pub end_line: usize,
    /// Byte offset of the opening marker's line. (The renderer counts UTF-16 code units.)
    pub start_offset: usize,
    /// Byte offset after the closing marker's line, its line ending included.
    pub end_offset: usize,
    pub ours: String,
    pub theirs: String,
    /// The common ancestor, when the region has a diff3 or zdiff3 base section.
    pub base: Option<String>,
}

struct Lines<'a> {
    content: &'a str,
    lines: Vec<&'a str>,
    /// The byte offset of each line, and of the end of the text.
    offsets: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(content: &'a str) -> Self {
        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        let mut offsets = Vec::with_capacity(lines.len() + 1);
        let mut offset = 0;
        offsets.push(offset);
        for line in &lines {
            offset += line.len();
            offsets.push(offset);
        }
        Self {
            content,
            lines,
            offsets,
        }
    }

    /// The line without its line ending; empty past the end of the text.
    fn value(&self, index: usize) -> &'a str {
        crate::text::strip_final_newline(self.lines.get(index).copied().unwrap_or_default())
    }

    fn offset(&self, index: usize) -> usize {
        self.offsets.get(index).copied().unwrap_or(self.content.len())
    }

    /// The text of the lines `start..end`; empty for a range that does not exist.
    fn text(&self, start: usize, end: usize) -> &'a str {
        self.content
            .get(self.offset(start)..self.offset(end))
            .unwrap_or_default()
    }

    /// Whether the line is a run of exactly `width` marker characters, alone or before a label.
    fn is_marker(&self, index: usize, marker: char, width: usize) -> bool {
        let line = self.value(index);
        let rest = line.trim_start_matches(marker);
        line.len() - rest.len() == width && (rest.is_empty() || rest.starts_with(' '))
    }

    /// The first line at or after `start` that satisfies `wanted`, or the number of lines.
    fn find(&self, start: usize, wanted: impl Fn(usize) -> bool) -> usize {
        (start..self.lines.len())
            .find(|index| wanted(*index))
            .unwrap_or(self.lines.len())
    }
}

/// The characters JavaScript's regular expressions treat as line ends.
fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The marker width of a line that opens a region. A label cannot contain a line terminator, so a
/// stray carriage return before the line ending makes the line ordinary text.
fn opening_width(line: &str) -> Option<usize> {
    let rest = line.trim_start_matches('<');
    let width = line.len() - rest.len();
    let labelled = rest.starts_with(' ') && !rest.contains(is_line_terminator);
    (width >= MARKER_WIDTH && (rest.is_empty() || labelled)).then_some(width)
}

/// Every complete region of the text, in order.
///
/// A region that is not finished ends the search: what follows a broken marker cannot be
/// attributed to a side. Markers of another width inside a region belong to its text.
pub fn conflict_text_regions(content: &str) -> Vec<ConflictTextRegion> {
    let lines = Lines::new(content);
    let mut regions = Vec::new();
    let mut cursor = 0;
    while cursor < lines.lines.len() {
        let Some(width) = opening_width(lines.value(cursor)) else {
            cursor += 1;
            continue;
        };
        let first = cursor;
        let ours_start = first + 1;
        cursor = lines.find(ours_start, |index| {
            lines.is_marker(index, '|', width) || lines.is_marker(index, '=', width)
        });
        let ours = lines.text(ours_start, cursor);
        let mut base = None;
        if lines.is_marker(cursor, '|', width) {
            let base_start = cursor + 1;
            cursor = lines.find(base_start, |index| lines.is_marker(index, '=', width));
            base = Some(lines.text(base_start, cursor).to_owned());
        }
        if !lines.is_marker(cursor, '=', width) {
            break;
        }
        let theirs_start = cursor + 1;
        cursor = lines.find(theirs_start, |index| lines.is_marker(index, '>', width));
        if !lines.is_marker(cursor, '>', width) {
            break;
        }
        regions.push(ConflictTextRegion {
            id: regions.len(),
            start_line: first,
            end_line: cursor + 1,
            start_offset: lines.offset(first),
            end_offset: lines.offset(cursor + 1),
            ours: ours.to_owned(),
            theirs: lines.text(theirs_start, cursor).to_owned(),
            base,
        });
        cursor += 1;
    }
    regions
}

/// Whether any line starts with a run of at least seven marker characters.
///
/// Deliberately broader than [`conflict_text_regions`]: a damaged, unlabelled or unfinished marker
/// must keep a file from being staged too. Lines also end at a lone carriage return, U+2028 and
/// U+2029 here.
pub fn has_conflict_markers(content: &str) -> bool {
    content.split(is_line_terminator).any(|line| {
        ["<<<<<<<", "|||||||", "=======", ">>>>>>>"]
            .iter()
            .any(|marker| line.starts_with(marker))
    })
}

#[cfg(test)]
mod tests;
