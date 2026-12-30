//! Text bounds that agree with the renderer's schemas.
//!
//! The application's own logic measures strings the way JavaScript does, in UTF-16 code units
//! ([`utf16_len`], [`truncate_utf16`]). The bounds of the shared zod schemas are measured in code
//! points ([`contract_len`]). A limit checked in bytes here could accept a string the renderer then
//! rejects (or the reverse), so every length limit goes through these helpers.

/// Length in UTF-16 code units, like JavaScript's `String.prototype.length`.
///
/// This is the measure of the application's own logic (`.length`, `.slice`, truncation). It is not
/// the measure of a schema bound: see [`contract_len`].
pub fn utf16_len(value: &str) -> usize {
    value.chars().map(char::len_utf16).sum()
}

/// Length as `z.string().min(n)` and `.max(n)` of the shared contract measure it: in Unicode code
/// points (zod 4 counts code points, not UTF-16 units; one emoji is one, not two).
///
/// A text that fits a bound in UTF-16 units also fits it in code points, so text this crate cut
/// with [`truncate_utf16`] always satisfies the contract. The reverse does not hold: a request the
/// renderer's schema accepted may be longer than the bound in UTF-16 units.
pub fn contract_len(value: &str) -> usize {
    value.chars().count()
}

/// The longest prefix of at most `max_units` UTF-16 code units, like `value.slice(0, max_units)`
/// except that a character is never split in half.
pub fn truncate_utf16(value: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (index, character) in value.char_indices() {
        units += character.len_utf16();
        if units > max_units {
            return &value[..index];
        }
    }
    value
}

/// `value` if it is within a contract bound of `max` characters, or else its start with `…` as the
/// last character, so that whoever reads it sees that it goes on.
pub fn shortened(value: String, max: usize) -> String {
    if contract_len(&value) <= max {
        return value;
    }
    value.chars().take(max.saturating_sub(1)).chain(['…']).collect()
}

/// The longest suffix of at most `max_units` UTF-16 code units, never splitting a character.
pub fn tail_utf16(value: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (index, character) in value.char_indices().rev() {
        units += character.len_utf16();
        if units > max_units {
            return &value[index + character.len_utf8()..];
        }
    }
    value
}

/// Removes one final line ending (`\n` or `\r\n`), like `value.replace(/\r?\n$/, '')`.
pub fn strip_final_newline(value: &str) -> &str {
    match value.strip_suffix('\n') {
        Some(rest) => rest.strip_suffix('\r').unwrap_or(rest),
        None => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_like_javascript() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("é"), 1);
        assert_eq!(utf16_len("😀"), 2);
        assert_eq!(utf16_len(""), 0);
    }

    #[test]
    fn truncates_without_splitting_characters() {
        assert_eq!(truncate_utf16("abcdef", 3), "abc");
        assert_eq!(truncate_utf16("a😀b", 2), "a");
        assert_eq!(truncate_utf16("a😀b", 3), "a😀");
        assert_eq!(truncate_utf16("short", 100), "short");
        assert_eq!(tail_utf16("abcdef", 2), "ef");
        assert_eq!(tail_utf16("a😀b", 2), "b");
        assert_eq!(tail_utf16("a😀b", 3), "😀b");
        assert_eq!(tail_utf16("short", 100), "short");
    }

    #[test]
    fn strips_exactly_one_line_ending() {
        assert_eq!(strip_final_newline("value\n"), "value");
        assert_eq!(strip_final_newline("value\r\n"), "value");
        assert_eq!(strip_final_newline("value\n\n"), "value\n");
        assert_eq!(strip_final_newline("value"), "value");
    }
}
