//! Runtime validation of request payloads.
//!
//! serde checks shape and types. The limits the shared zod schemas add on top (lengths, ranges,
//! identifier formats, cross-field rules) are checked here, so a payload the renderer's schema
//! would reject is rejected by the backend too, whatever sent it.

use std::sync::LazyLock;

use regex::Regex;

use crate::text::contract_len;

/// Why a payload was refused. The reason is for logs and tests; the renderer only ever sees
/// `INVALID_REQUEST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

pub type Validation = std::result::Result<(), Invalid>;

/// Implemented by every request payload type.
pub trait Validate {
    fn validate(&self) -> Validation;
}

impl Validate for () {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

impl<T: Validate> Validate for Option<T> {
    fn validate(&self) -> Validation {
        match self {
            Some(value) => value.validate(),
            None => Ok(()),
        }
    }
}

impl<T: Validate> Validate for Vec<T> {
    fn validate(&self) -> Validation {
        self.iter().try_for_each(Validate::validate)
    }
}

pub fn check(condition: bool, reason: &'static str) -> Validation {
    if condition {
        Ok(())
    } else {
        Err(Invalid(reason))
    }
}

/// `z.string().max(max)`: at most `max` code points, which is how zod measures a string.
pub fn max_len(value: &str, max: usize, reason: &'static str) -> Validation {
    check(contract_len(value) <= max, reason)
}

/// `z.string().min(min).max(max)`.
pub fn len_between(value: &str, min: usize, max: usize, reason: &'static str) -> Validation {
    let length = contract_len(value);
    check(length >= min && length <= max, reason)
}

/// `z.array(...).max(max)`.
pub fn max_items<T>(values: &[T], max: usize, reason: &'static str) -> Validation {
    check(values.len() <= max, reason)
}

/// `z.array(...).min(min).max(max)`.
pub fn items_between<T>(values: &[T], min: usize, max: usize, reason: &'static str) -> Validation {
    check(values.len() >= min && values.len() <= max, reason)
}

/// `z.number().int().min(min).max(max)` for a value that already deserialized as an integer.
pub fn int_between(value: i64, min: i64, max: i64, reason: &'static str) -> Validation {
    check(value >= min && value <= max, reason)
}

fn is_lower_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn prefixed_hex(value: &str, prefix: &str, digits: usize) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.len() == digits && is_lower_hex(rest))
}

/// `repositoryIdSchema`: `repo-` and 64 lower-case hexadecimal digits.
pub fn is_repository_id(value: &str) -> bool {
    prefixed_hex(value, "repo-", 64)
}

/// `sourceDirectoryIdSchema`.
pub fn is_source_directory_id(value: &str) -> bool {
    prefixed_hex(value, "source-", 64)
}

/// `repositoryManagerFolderIdSchema`.
pub fn is_manager_folder_id(value: &str) -> bool {
    prefixed_hex(value, "folder-", 64)
}

/// `repositoryManagerRepositoryIdSchema`.
pub fn is_manager_repository_id(value: &str) -> bool {
    prefixed_hex(value, "manager-repo-", 64)
}

/// `repositoryOperationIdSchema`: `op-` and 32 lower-case hexadecimal digits.
pub fn is_operation_id(value: &str) -> bool {
    prefixed_hex(value, "op-", 32)
}

/// `gitObjectIdSchema`: a full SHA-1 or SHA-256 object ID in lower case.
pub fn is_object_id(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && is_lower_hex(value)
}

/// `repositoryDiffSnapshotSchema` and the other 64-digit snapshot tokens.
pub fn is_snapshot(value: &str) -> bool {
    value.len() == 64 && is_lower_hex(value)
}

/// `z.string().uuid()`: the canonical 8-4-4-4-12 hexadecimal form with a version of 1 to 8 and an
/// RFC 4122 variant, or the nil or (lower-case) max UUID. zod accepts nothing else.
pub fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    let shaped = bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    shaped
        && ((matches!(bytes[14], b'1'..=b'8') && matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B'))
            || value == "00000000-0000-0000-0000-000000000000"
            || value == "ffffffff-ffff-ffff-ffff-ffffffffffff")
}

/// `z.string().datetime({ offset: true })`: an RFC 3339 date and time with seconds, an optional
/// fraction, and `Z` or a numeric offset. The calendar date has to exist.
pub fn is_offset_datetime(value: &str) -> bool {
    static DATETIME: LazyLock<Regex> = LazyLock::new(|| {
        let date = concat!(
            r"(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29",
            r"|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])",
            r"|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)",
            r"|(?:02)-(?:0[1-9]|1[0-9]|2[0-8])))"
        );
        let time = r"(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\.[0-9]+)?";
        let zone = r"(?:Z|[+-](?:[01][0-9]|2[0-3]):[0-5][0-9])";
        Regex::new(&format!("^{date}T{time}{zone}$")).expect("the date-time pattern is valid")
    });
    DATETIME.is_match(value)
}

/// `repositoryPathSchema`: 1 to 32,768 code points and no NUL. Whether the path is absolute
/// and exists is decided by the service that uses it.
pub fn is_repository_path(value: &str) -> bool {
    let length = contract_len(value);
    (1..=32_768).contains(&length) && !value.contains('\0')
}

fn has_control_character(value: &str) -> bool {
    value
        .chars()
        .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'))
}

/// `repositoryReferenceNameSchema`: 1 to 255 code points, no leading dash, no control characters.
/// Git's own `check-ref-format` still decides whether the name is acceptable.
pub fn is_reference_name(value: &str) -> bool {
    let length = contract_len(value);
    (1..=255).contains(&length) && !value.starts_with('-') && !has_control_character(value)
}

/// `repositoryRemoteNameSchema`: like a reference name, and without any white space.
pub fn is_remote_name(value: &str) -> bool {
    is_reference_name(value) && !value.chars().any(is_ecmascript_whitespace)
}

/// The characters JavaScript's `\s` matches.
pub fn is_ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// `{ id: repositoryIdSchema }`, the payload of every "this open repository" request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositorySession {
    pub id: String,
}

impl Validate for RepositorySession {
    fn validate(&self) -> Validation {
        check(is_repository_id(&self.id), "repository id")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_match_the_contract_formats() {
        let hex64 = "a".repeat(64);
        assert!(is_repository_id(&format!("repo-{hex64}")));
        assert!(!is_repository_id(&format!("repo-{}", "A".repeat(64))));
        assert!(!is_repository_id(&format!("repo-{}", "a".repeat(63))));
        assert!(!is_repository_id(&hex64));
        assert!(is_operation_id(&format!("op-{}", "0".repeat(32))));
        assert!(is_manager_repository_id(&format!("manager-repo-{hex64}")));
        assert!(is_object_id(&"b".repeat(40)) && is_object_id(&hex64));
        assert!(!is_object_id(&"b".repeat(41)) && !is_object_id("HEAD"));
        assert!(is_snapshot(&hex64) && !is_snapshot(&"b".repeat(40)));
    }

    #[test]
    fn names_reject_options_and_control_characters() {
        assert!(is_reference_name("feature/one"));
        assert!(!is_reference_name("-delete"));
        assert!(!is_reference_name("bad\u{7}name"));
        assert!(!is_reference_name(""));
        assert!(!is_reference_name(&"n".repeat(256)));
        assert!(is_remote_name("origin"));
        assert!(!is_remote_name("my remote"));
        assert!(!is_remote_name("tab\tname"));
        assert!(is_repository_path("/home/user/repository"));
        assert!(!is_repository_path("") && !is_repository_path("a\0b"));
    }

    #[test]
    fn lengths_count_code_points_as_zod_does() {
        // Verified against zod 4.6.5: `z.string().max(4)` accepts four emoji (eight UTF-16 units)
        // and refuses five; `z.string().min(2)` refuses one emoji.
        assert!(max_len("😀", 1, "emoji").is_ok());
        assert!(max_len("😀😀😀😀", 4, "emoji").is_ok());
        assert!(max_len("😀😀😀😀😀", 4, "emoji").is_err());
        assert!(len_between("😀", 2, 4, "emoji").is_err());
        assert!(is_reference_name(&"😀".repeat(255)) && !is_reference_name(&"😀".repeat(256)));
        assert!(len_between("ab", 1, 2, "text").is_ok());
        assert!(len_between("", 1, 2, "text").is_err());
        assert!(items_between(&[1, 2], 1, 2, "items").is_ok());
        assert!(max_items(&[1, 2, 3], 2, "items").is_err());
        assert_eq!(int_between(5, 0, 4, "range"), Err(Invalid("range")));
    }

    #[test]
    fn a_session_payload_is_strict() {
        let id = format!("repo-{}", "c".repeat(64));
        let session: RepositorySession = serde_json::from_value(serde_json::json!({ "id": id })).unwrap();
        assert!(session.validate().is_ok());
        assert!(serde_json::from_value::<RepositorySession>(serde_json::json!({ "id": id, "force": true })).is_err());
        let wrong: RepositorySession = serde_json::from_value(serde_json::json!({ "id": "HEAD" })).unwrap();
        assert!(wrong.validate().is_err());
    }

    #[test]
    fn uuids_follow_the_contract_and_not_just_the_grouping() {
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(is_uuid("123E4567-E89B-12D3-A456-426614174000"));
        assert!(is_uuid(&uuid::Uuid::new_v4().to_string()));
        assert!(is_uuid("00000000-0000-0000-0000-000000000000"));
        assert!(is_uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"));
        // Version 0 and 9, a variant outside 8 to b, and the upper-case max UUID are refused.
        assert!(!is_uuid("00000000-0000-0000-0000-000000000001"));
        assert!(!is_uuid("123e4567-e89b-92d3-a456-426614174000"));
        assert!(!is_uuid("123e4567-e89b-12d3-c456-426614174000"));
        assert!(!is_uuid("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid("123e4567-e89b-12d3-a456-42661417400g"));
        assert!(!is_uuid("123e4567-e89b-12d3-a456-426614174000\n"));
        assert!(!is_uuid("default"));
    }

    #[test]
    fn accepts_the_dates_the_contract_accepts() {
        for valid in [
            "2026-12-27T18:33:41+01:00",
            "2026-12-27T18:33:41Z",
            "2026-12-27T18:33:41-00:00",
            "2026-12-27T18:33:41.123+01:00",
            "0000-01-01T00:00:00Z",
            "2024-02-29T23:59:59+23:59",
            "2000-02-29T00:00:00Z",
            "1969-12-31T23:59:59-11:30",
        ] {
            assert!(is_offset_datetime(valid), "{valid}");
        }
        for invalid in [
            "",
            "2026-12-27T18:33:41",
            "2026-12-27T18:33:41+24:00",
            "2026-12-27T18:33:41+0100",
            "2026-12-27 18:33:41 +0100",
            "2026-12-27T18:33:60Z",
            "2026-12-27T18:33:41z",
            "2026-12-27t18:33:41Z",
            "2026-02-30T18:33:41Z",
            "2026-02-29T18:33:41Z",
            "1900-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-27T24:00:00Z",
            "2026-12-27T18:33Z",
            "2026-12-27T18:33:41Z\n",
            " 2026-12-27T18:33:41Z",
            "12026-12-27T18:33:41Z",
            "٢٠٢٦-12-27T18:33:41Z",
            "2026-12-27T18:33:41.Z",
        ] {
            assert!(!is_offset_datetime(invalid), "{invalid:?}");
        }
    }
}
