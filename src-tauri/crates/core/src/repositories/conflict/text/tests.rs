use super::*;
use crate::text::utf16_len;

/// Lines, UTF-16 offsets, ours, base, theirs.
type Region = (
    usize,
    usize,
    usize,
    usize,
    &'static str,
    Option<&'static str>,
    &'static str,
);

struct Case {
    name: &'static str,
    content: &'static str,
    markers: bool,
    regions: &'static [Region],
}

/// Inputs and results recorded from `src/common/conflict-text.ts`. A change there needs the same
/// change here, or the editor and the backend disagree about what is resolved.
const CASES: &[Case] = &[
    Case { name: "no text", content: "", markers: false, regions: &[] },
    Case { name: "no markers", content: "one\ntwo", markers: false, regions: &[] },
    Case { name: "both sides", content: "head\n<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\ntail\n", markers: true, regions: &[(1, 6, 5, 45, "a\n", None, "b\n")] },
    Case { name: "two regions, no text between", content: "<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n<<<<<<< ours\nc\n=======\nd\n>>>>>>> theirs\n", markers: true, regions: &[(0, 5, 0, 40, "a\n", None, "b\n"), (5, 10, 40, 80, "c\n", None, "d\n")] },
    Case { name: "diff3 base", content: "<<<<<<< ours\na\n||||||| base\nc\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 7, 0, 55, "a\n", Some("c\n"), "b\n")] },
    Case { name: "empty diff3 base", content: "<<<<<<< ours\na\n||||||| base\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 6, 0, 53, "a\n", Some(""), "b\n")] },
    Case { name: "zdiff3, common lines outside", content: "same\n<<<<<<< ours\na\n||||||| 1234567\nold\n=======\nb\n>>>>>>> theirs\nsame end\n", markers: true, regions: &[(1, 8, 5, 65, "a\n", Some("old\n"), "b\n")] },
    Case { name: "empty sides", content: "<<<<<<< ours\n=======\n>>>>>>> theirs\n", markers: true, regions: &[(0, 3, 0, 36, "", None, "")] },
    Case { name: "no labels", content: "<<<<<<<\na\n=======\nb\n>>>>>>>\n", markers: true, regions: &[(0, 5, 0, 28, "a\n", None, "b\n")] },
    Case { name: "label is one space", content: "<<<<<<< \na\n======= \nb\n>>>>>>> \n", markers: true, regions: &[(0, 5, 0, 31, "a\n", None, "b\n")] },
    Case { name: "closing marker without a newline", content: "<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs", markers: true, regions: &[(0, 5, 0, 39, "a\n", None, "b\n")] },
    Case { name: "bare closing marker without a newline", content: "<<<<<<<\n=======\n>>>>>>>", markers: true, regions: &[(0, 3, 0, 23, "", None, "")] },
    Case { name: "closing marker ends in a lone CR", content: "<<<<<<<\n=======\n>>>>>>>\r", markers: true, regions: &[] },
    Case { name: "CRLF", content: "x\r\n<<<<<<< ours\r\na\r\n||||||| base\r\n=======\r\nb\r\n>>>>>>> theirs\r\ny\r\n", markers: true, regions: &[(1, 7, 3, 62, "a\r\n", Some(""), "b\r\n")] },
    Case { name: "mixed line endings", content: "<<<<<<< ours\na\r\n=======\r\nb\n>>>>>>> theirs\r\n", markers: true, regions: &[(0, 5, 0, 43, "a\r\n", None, "b\n")] },
    Case { name: "stray CR in the opening label", content: "<<<<<<< ours\r\r\na\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[] },
    Case { name: "stray CR in the closing label", content: "<<<<<<< ours\na\n======= \r\r\nb\n>>>>>>> theirs\r\r\n", markers: true, regions: &[(0, 5, 0, 45, "a\n", None, "b\n")] },
    Case { name: "bare separator with a stray CR", content: "<<<<<<< ours\na\n=======\r\r\nb\n>>>>>>> theirs\n", markers: true, regions: &[] },
    Case { name: "CR line endings only", content: "<<<<<<< ours\ra\r=======\rb\r>>>>>>> theirs\r", markers: true, regions: &[] },
    Case { name: "line separator in the opening label", content: "<<<<<<< a\u{2028}b\n=======\n>>>>>>>\n", markers: true, regions: &[] },
    Case { name: "line separator in the other labels", content: "<<<<<<<\n======= a\u{2028}b\n>>>>>>> c\u{2029}d\n", markers: true, regions: &[(0, 3, 0, 32, "", None, "")] },
    Case { name: "next line character in a label", content: "<<<<<<< a\u{85}b\n=======\n>>>>>>>\n", markers: true, regions: &[(0, 3, 0, 28, "", None, "")] },
    Case { name: "marker after a line separator", content: "x\u{2028}=======", markers: true, regions: &[] },
    Case { name: "marker after a lone CR", content: "x\r>>>>>>>", markers: true, regions: &[] },
    Case { name: "marker after a next line character", content: "x\u{85}>>>>>>>", markers: false, regions: &[] },
    Case { name: "nine characters wide", content: "<<<<<<<<< ours\na\n||||||||| base\n=======\n=========\nb\n>>>>>>> no\n>>>>>>>>> theirs\n", markers: true, regions: &[(0, 8, 0, 80, "a\n", Some("=======\n"), "b\n>>>>>>> no\n")] },
    Case { name: "separator wider than the opening", content: "<<<<<<< ours\na\n========\nb\n>>>>>>> theirs\n", markers: true, regions: &[] },
    Case { name: "six characters", content: "<<<<<< ours\n======\n>>>>>> theirs\n", markers: false, regions: &[] },
    Case { name: "text directly after the marker", content: "<<<<<<<ours\n=======\n>>>>>>>\n", markers: true, regions: &[] },
    Case { name: "tab after the marker", content: "<<<<<<<\tours\n=======\n>>>>>>>\n", markers: true, regions: &[] },
    Case { name: "tab after the separator", content: "<<<<<<< ours\n=======\t\n=======\n>>>>>>>\n", markers: true, regions: &[(0, 4, 0, 38, "=======\t\n", None, "")] },
    Case { name: "indented markers", content: " <<<<<<< ours\n =======\n >>>>>>> theirs\n", markers: false, regions: &[] },
    Case { name: "nested opening in ours", content: "<<<<<<< ours\n<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n=======\nc\n>>>>>>> theirs\n", markers: true, regions: &[(0, 6, 0, 53, "<<<<<<< ours\na\n", None, "b\n")] },
    Case { name: "complete nested region in theirs", content: "<<<<<<< ours\na\n=======\n<<<<<<< ours\nb\n=======\nc\n>>>>>>> theirs\nd\n>>>>>>> theirs\n", markers: true, regions: &[(0, 8, 0, 63, "a\n", None, "<<<<<<< ours\nb\n=======\nc\n")] },
    Case { name: "nested wider region in the base", content: "<<<<<<< ours\na\n||||||| base\n<<<<<<<<< x\n||||||||| y\n=========\n>>>>>>>>> z\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 10, 0, 99, "a\n", Some("<<<<<<<<< x\n||||||||| y\n=========\n>>>>>>>>> z\n"), "b\n")] },
    Case { name: "base marker in theirs", content: "<<<<<<< ours\na\n=======\n||||||| base\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 6, 0, 53, "a\n", None, "||||||| base\nb\n")] },
    Case { name: "second base marker", content: "<<<<<<< ours\na\n||||||| base\n||||||| base\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 7, 0, 66, "a\n", Some("||||||| base\n"), "b\n")] },
    Case { name: "closing marker in ours", content: "<<<<<<< ours\na\n>>>>>>> theirs\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(0, 6, 0, 55, "a\n>>>>>>> theirs\n", None, "b\n")] },
    Case { name: "only an opening marker", content: "<<<<<<< ours\n", markers: true, regions: &[] },
    Case { name: "no separator", content: "<<<<<<< ours\na\n>>>>>>> theirs\n", markers: true, regions: &[] },
    Case { name: "no separator after the base", content: "<<<<<<< ours\na\n||||||| base\nc\n>>>>>>> theirs\n", markers: true, regions: &[] },
    Case { name: "no closing marker", content: "<<<<<<< ours\na\n=======\nb\n", markers: true, regions: &[] },
    Case { name: "unfinished region after a complete one", content: "<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n<<<<<<< ours\nc\n", markers: true, regions: &[(0, 5, 0, 40, "a\n", None, "b\n")] },
    Case { name: "broken region hides a complete one", content: "<<<<<<< ours\nx\n>>>>>>> theirs\n<<<<<<<< wide\na\n========\nb\n>>>>>>>> wide\n", markers: true, regions: &[] },
    Case { name: "damaged start, complete region later", content: "<<<<<<<ours\n=======\n<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n", markers: true, regions: &[(2, 7, 20, 60, "a\n", None, "b\n")] },
    Case { name: "heading underline", content: "Title\n=======\n", markers: true, regions: &[] },
    Case { name: "long lines", content: "<<<<<<< ours\nxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n=======\néééééééééééééééééééééééééééééééééééééééé\n>>>>>>> theirs\n", markers: true, regions: &[(0, 5, 0, 118, "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n", None, "éééééééééééééééééééééééééééééééééééééééé\n")] },
    Case { name: "non-ASCII text", content: "ä😀\n<<<<<<< ünï 😀\n漢字\n=======\n😀\n>>>>>>> 分支\nß\n", markers: true, regions: &[(1, 6, 4, 44, "漢字\n", None, "😀\n")] },
    Case { name: "lone surrogates", content: "\u{fffd}\n<<<<<<< \u{fffd}\n\u{fffd}\n=======\nx\u{fffd}\n>>>>>>>\n", markers: true, regions: &[(1, 6, 2, 33, "\u{fffd}\n", None, "x\u{fffd}\n")] },
    Case { name: "byte order mark before the marker", content: "\u{feff}<<<<<<<\n=======\n>>>>>>>\n", markers: true, regions: &[] },
    Case { name: "NUL characters", content: "<<<<<<< \0\n\0\n=======\n>>>>>>>\n", markers: true, regions: &[(0, 4, 0, 28, "\0\n", None, "")] },
    Case { name: "blank lines", content: "<<<<<<<\n\n=======\n\n\n>>>>>>>\n\n", markers: true, regions: &[(0, 6, 0, 27, "\n", None, "\n\n")] },

];

#[test]
fn agrees_with_the_parser_of_the_conflict_editor() {
    for case in CASES {
        let regions = conflict_text_regions(case.content);
        let units = |offset: usize| utf16_len(&case.content[..offset]);
        let found: Vec<_> = regions
            .iter()
            .map(|region| {
                (
                    region.start_line,
                    region.end_line,
                    units(region.start_offset),
                    units(region.end_offset),
                    region.ours.as_str(),
                    region.base.as_deref(),
                    region.theirs.as_str(),
                )
            })
            .collect();
        assert_eq!(found, case.regions, "{}", case.name);
        assert!(
            regions.iter().enumerate().all(|(index, region)| region.id == index),
            "{}",
            case.name
        );
        assert_eq!(has_conflict_markers(case.content), case.markers, "{}", case.name);
    }
}

/// What the editor's side buttons put in place of the region.
fn replace(content: &str, region: &ConflictTextRegion, replacement: &str) -> String {
    [
        &content[..region.start_offset],
        replacement,
        &content[region.end_offset..],
    ]
    .concat()
}

#[test]
fn parses_crlf_diff3_custom_markers_keeps_empty_choices_empty_and_rejects_broken_markers() {
    let source =
        "start\r\n<<<<<<<<< ours\r\n||||||||| base\r\nbase\r\n=========\r\nincoming\r\n>>>>>>>>> theirs\r\nend\r\n";
    let regions = conflict_text_regions(source);
    let region = &regions[0];
    assert_eq!(region.base.as_deref(), Some("base\r\n"));
    assert_eq!(replace(source, region, &region.ours), "start\r\nend\r\n");
    let both = format!("{}{}", region.theirs, region.ours);
    assert_eq!(replace(source, region, &both), "start\r\nincoming\r\nend\r\n");
    assert!(has_conflict_markers("<<<<<<< damaged\nnot closed"));
}

#[test]
fn stays_linear_on_unfinished_markers() {
    let content = "<<<<<<< a\n".repeat(200_000);
    assert!(conflict_text_regions(&content).is_empty());
    let regions = conflict_text_regions(&"<<<<<<<\n=======\n>>>>>>>\n".repeat(50_000));
    assert_eq!(regions.len(), 50_000);
    assert_eq!(regions[49_999].end_line, 150_000);
}
