//! Helpers shared by the hosting providers, the OAuth client and the credential stores.
//!
//! A provider response is untrusted: it is read as JSON and then checked field by field against the
//! exact shape the caller expects, so nothing a server adds (a URL, a message, an extra field) is
//! ever used. The accessors here follow the rules of the shared schema library the renderer uses: a
//! required field must be present with the right type, an optional field may be absent but not
//! `null`, an integer is a JSON number without a fraction inside the safe-integer range, and string
//! lengths count UTF-16 code units.
//!
//! The remaining functions reproduce the JavaScript primitives the hosting code relies on
//! (`encodeURIComponent`, lenient base64 decoding, `Number(text)`, `String.prototype.trim`) so that
//! URLs, stored credentials and header handling stay identical to the reference behaviour.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use time::format_description::well_known::{Rfc2822, Rfc3339};
use time::OffsetDateTime;

use crate::clock::Clock;
use crate::http::HttpResponse;
use crate::ipc::validate::is_ecmascript_whitespace;

/// Deadline of one hosting request, including reading its body.
pub const HOSTING_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest JSON document accepted from a hosting API.
pub const HOSTING_JSON_LIMIT: usize = 4 * 1024 * 1024;

/// The `User-Agent` every hosting request carries.
pub const HOSTING_USER_AGENT: &str = "Git-Workbench";

/// `Number.MAX_SAFE_INTEGER`.
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// A response that does not have the documented shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported;

/// The outcome of checking part of a response.
pub type Shape<T> = std::result::Result<T, Unsupported>;

/// Turns a failed condition into [`Unsupported`].
pub fn require(condition: bool) -> Shape<()> {
    if condition {
        Ok(())
    } else {
        Err(Unsupported)
    }
}

/// The response body as JSON. Invalid UTF-8 is replaced before parsing, like a decoded `Buffer`.
pub fn json_body(response: &HttpResponse) -> Option<Value> {
    serde_json::from_str(&String::from_utf8_lossy(&response.body)).ok()
}

/// A JSON object. Arrays, `null` and scalars are refused.
pub fn object(value: &Value) -> Shape<&Map<String, Value>> {
    value.as_object().ok_or(Unsupported)
}

/// A JSON array of at most `max` elements.
pub fn array(value: &Value, max: usize) -> Shape<&Vec<Value>> {
    let items = value.as_array().ok_or(Unsupported)?;
    require(items.len() <= max)?;
    Ok(items)
}

/// A required field of any type.
pub fn field<'a>(map: &'a Map<String, Value>, key: &str) -> Shape<&'a Value> {
    map.get(key).ok_or(Unsupported)
}

/// A required string field.
pub fn string<'a>(map: &'a Map<String, Value>, key: &str) -> Shape<&'a str> {
    field(map, key)?.as_str().ok_or(Unsupported)
}

/// An optional string field: absent is `None`, anything but a string (including `null`) is refused.
pub fn optional_string<'a>(map: &'a Map<String, Value>, key: &str) -> Shape<Option<&'a str>> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or(Unsupported),
    }
}

/// A required field that holds a string or `null`.
pub fn nullable_string<'a>(map: &'a Map<String, Value>, key: &str) -> Shape<Option<&'a str>> {
    match field(map, key)? {
        Value::Null => Ok(None),
        value => value.as_str().map(Some).ok_or(Unsupported),
    }
}

/// A required boolean field.
pub fn boolean(map: &Map<String, Value>, key: &str) -> Shape<bool> {
    field(map, key)?.as_bool().ok_or(Unsupported)
}

/// An optional boolean field: absent is `None`, anything but a boolean is refused.
pub fn optional_boolean(map: &Map<String, Value>, key: &str) -> Shape<Option<bool>> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => value.as_bool().map(Some).ok_or(Unsupported),
    }
}

/// A JSON number that is an integer in the safe range. `42.0` and `4.2e1` count, as they are the
/// same number as `42` to a JavaScript reader.
pub fn json_integer(value: &Value) -> Option<i64> {
    let number = value.as_number()?;
    let integer = if let Some(integer) = number.as_i64() {
        integer
    } else if number.is_u64() {
        // Larger than `i64::MAX`, so far outside the safe range.
        return None;
    } else {
        let float = number.as_f64()?;
        if !float.is_finite() || float.fract() != 0.0 || float.abs() > MAX_SAFE_INTEGER as f64 {
            return None;
        }
        float as i64
    };
    (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
        .contains(&integer)
        .then_some(integer)
}

/// A required integer field.
pub fn integer(map: &Map<String, Value>, key: &str) -> Shape<i64> {
    json_integer(field(map, key)?).ok_or(Unsupported)
}

/// A required integer field greater than zero.
pub fn positive_integer(map: &Map<String, Value>, key: &str) -> Shape<u64> {
    let value = integer(map, key)?;
    require(value > 0)?;
    Ok(value as u64)
}

/// An optional integer field: absent is `None`, anything but an integer is refused.
pub fn optional_integer(map: &Map<String, Value>, key: &str) -> Shape<Option<i64>> {
    match map.get(key) {
        None => Ok(None),
        Some(value) => json_integer(value).map(Some).ok_or(Unsupported),
    }
}

/// An optional integer field that, when present, lies in `min..=max`.
pub fn optional_integer_between(map: &Map<String, Value>, key: &str, min: i64, max: i64) -> Shape<Option<i64>> {
    let value = optional_integer(map, key)?;
    require(value.is_none_or(|value| (min..=max).contains(&value)))?;
    Ok(value)
}

/// All values of a response header joined with `", "`, which is how `Headers.get` reports a header
/// that was sent more than once.
pub fn header(response: &HttpResponse, name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    let values: Vec<&str> = response
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(&name))
        .map(|(_, value)| value.as_str())
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values.join(", "))
    }
}

/// Whether a `Link` header names a `next` relation. Only its presence matters: the URL beside it
/// is supplied by the server and is never requested.
pub fn has_next_relation(link: &str) -> bool {
    link.match_indices("rel=\"next\"")
        .any(|(index, _)| link[..index].trim_end_matches(is_ecmascript_whitespace).ends_with(';'))
}

/// A rate-limit answer: `429`, or `403` together with an exhausted quota or a `Retry-After`.
pub fn is_rate_limited(response: &HttpResponse) -> bool {
    response.status == 429
        || (response.status == 403
            && (header(response, "x-ratelimit-remaining").as_deref() == Some("0")
                || response.has_header("retry-after")))
}

/// Removes leading and trailing white space as `String.prototype.trim` does: the byte order mark
/// counts as white space and U+0085 does not.
pub fn js_trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// The text after the first `units` UTF-16 code units, like `value.slice(units)`. A character that
/// straddles the boundary is dropped whole.
pub fn skip_utf16(value: &str, units: usize) -> &str {
    let mut seen = 0;
    for (index, character) in value.char_indices() {
        if seen >= units {
            return &value[index..];
        }
        seen += character.len_utf16();
    }
    ""
}

/// `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded as UTF-8.
pub fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Decodes base64 the way stored credentials have always been read: both alphabets are accepted,
/// characters outside them are skipped, decoding stops at the first `=`, and an incomplete final
/// group yields only its whole bytes. It never fails.
pub fn decode_base64_lenient(value: &str) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(value.len() / 4 * 3 + 3);
    let mut buffer = 0_u32;
    let mut bits = 0_u8;
    for byte in value.bytes() {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    decoded
}

/// Lower-case hexadecimal SHA-256 of `value`.
pub fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// The current time in milliseconds since the Unix epoch, like `Date.now()`.
pub fn epoch_millis(clock: &Clock) -> i64 {
    (clock().unix_timestamp_nanos() / 1_000_000) as i64
}

fn all_digits(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit())
}

/// `Number(text)`: surrounding white space is ignored, an empty string is zero, decimal literals
/// may carry a sign, a fraction and an exponent, `0x`/`0o`/`0b` introduce unsigned integers, and
/// anything else is NaN.
pub fn js_number(text: &str) -> f64 {
    let text = js_trim(text);
    if text.is_empty() {
        return 0.0;
    }
    for (prefixes, radix) in [(["0x", "0X"], 16_u32), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        for prefix in prefixes {
            if let Some(digits) = text.strip_prefix(prefix) {
                if digits.is_empty() || !digits.chars().all(|digit| digit.is_digit(radix)) {
                    return f64::NAN;
                }
                return digits.chars().fold(0.0, |total, digit| {
                    total * f64::from(radix) + f64::from(digit.to_digit(radix).unwrap_or(0))
                });
            }
        }
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned == "Infinity" {
        return if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(index) => (&unsigned[..index], Some(&unsigned[index + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !all_digits(whole) || !all_digits(fraction) || (whole.is_empty() && fraction.is_empty()) {
        return f64::NAN;
    }
    if let Some(exponent) = exponent {
        let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if digits.is_empty() || !all_digits(digits) {
            return f64::NAN;
        }
    }
    text.parse().unwrap_or(f64::NAN)
}

/// Milliseconds since the Unix epoch of an HTTP date (`Wed, 21 Oct 2026 07:28:00 GMT`) or an
/// RFC 3339 timestamp.
pub fn parse_http_date(text: &str) -> Option<f64> {
    let text = js_trim(text);
    let moment = OffsetDateTime::parse(text, &Rfc2822)
        .or_else(|_| OffsetDateTime::parse(text, &Rfc3339))
        .ok()?;
    Some((moment.unix_timestamp_nanos() / 1_000_000) as f64)
}

static ISO_DATETIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29",
        r"|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)",
        r"|02-(?:0[1-9]|1[0-9]|2[0-8])))",
        r"T(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\.[0-9]+)?Z$",
    ))
    .expect("the ISO date-time pattern is valid")
});

/// The contract's ISO date-time: a real calendar date, a time with seconds and an optional
/// fraction, in UTC with a literal `Z`.
pub fn is_iso_datetime(value: &str) -> bool {
    ISO_DATETIME.is_match(value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn integers_follow_the_schema_rules() {
        for (value, expected) in [
            (json!(42), Some(42)),
            (json!(42.0), Some(42)),
            (json!(4.2e1), Some(42)),
            (json!(-7), Some(-7)),
            (json!(0), Some(0)),
            (json!(42.5), None),
            (json!("42"), None),
            (json!(null), None),
            (json!(9_007_199_254_740_991_i64), Some(MAX_SAFE_INTEGER)),
            (json!(9_007_199_254_740_992_i64), None),
            (json!(18_446_744_073_709_551_615_u64), None),
            (json!(1e300), None),
        ] {
            assert_eq!(json_integer(&value), expected, "{value}");
        }
    }

    #[test]
    fn fields_distinguish_absent_null_and_mistyped_values() {
        let value = json!({ "name": "one", "empty": null, "count": 3, "flag": true });
        let map = object(&value).unwrap();
        assert_eq!(string(map, "name"), Ok("one"));
        assert_eq!(string(map, "missing"), Err(Unsupported));
        assert_eq!(string(map, "empty"), Err(Unsupported));
        assert_eq!(optional_string(map, "missing"), Ok(None));
        assert_eq!(optional_string(map, "empty"), Err(Unsupported));
        assert_eq!(optional_string(map, "count"), Err(Unsupported));
        assert_eq!(nullable_string(map, "empty"), Ok(None));
        assert_eq!(nullable_string(map, "name"), Ok(Some("one")));
        assert_eq!(nullable_string(map, "missing"), Err(Unsupported));
        assert_eq!(boolean(map, "flag"), Ok(true));
        assert_eq!(optional_boolean(map, "empty"), Err(Unsupported));
        assert_eq!(positive_integer(map, "count"), Ok(3));
        assert_eq!(optional_integer_between(map, "count", 1, 2), Err(Unsupported));
        assert_eq!(optional_integer_between(map, "missing", 1, 2), Ok(None));
        assert!(object(&json!([])).is_err() && object(&json!(null)).is_err());
        assert!(array(&json!([1, 2, 3]), 2).is_err() && array(&json!([1, 2]), 2).is_ok());
        assert!(array(&json!({}), 2).is_err());
    }

    #[test]
    fn a_next_relation_is_recognised_without_reading_its_url() {
        assert!(has_next_relation("<https://evil.example/>; rel=\"next\""));
        assert!(has_next_relation("<a>; rel=\"prev\", <b>;\t rel=\"next\""));
        assert!(has_next_relation("<a>;rel=\"next\""));
        assert!(!has_next_relation("<a>; rel=\"last\""));
        assert!(!has_next_relation("rel=\"next\""));
        assert!(!has_next_relation(""));
    }

    #[test]
    fn repeated_headers_are_joined_and_rate_limits_recognised() {
        let response = HttpResponse::new(403)
            .with_header("Link", "<a>; rel=\"prev\"")
            .with_header("link", "<b>; rel=\"next\"");
        assert_eq!(
            header(&response, "LINK").as_deref(),
            Some("<a>; rel=\"prev\", <b>; rel=\"next\"")
        );
        assert_eq!(header(&response, "x-next-page"), None);
        assert!(!is_rate_limited(&response));
        assert!(is_rate_limited(&HttpResponse::new(429)));
        assert!(is_rate_limited(
            &HttpResponse::new(403).with_header("x-ratelimit-remaining", "0")
        ));
        assert!(!is_rate_limited(
            &HttpResponse::new(403).with_header("x-ratelimit-remaining", "10")
        ));
        assert!(is_rate_limited(
            &HttpResponse::new(403).with_header("retry-after", "30")
        ));
        assert!(!is_rate_limited(
            &HttpResponse::new(500).with_header("retry-after", "30")
        ));
    }

    #[test]
    fn text_primitives_match_javascript() {
        assert_eq!(js_trim("\u{feff} tok \u{85}"), "tok \u{85}");
        assert_eq!(js_trim("\u{a0}x\u{2028}"), "x");
        assert_eq!(skip_utf16("basic:abc", 6), "abc");
        assert_eq!(skip_utf16("short", 6), "");
        assert_eq!(skip_utf16("abcde😀z", 6), "z");
        assert_eq!(
            encode_uri_component("repo:a/b is:pr \"x y\" in:title !~*'()é😀"),
            "repo%3Aa%2Fb%20is%3Apr%20%22x%20y%22%20in%3Atitle%20!~*'()%C3%A9%F0%9F%98%80"
        );
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn base64_is_decoded_leniently_and_never_fails() {
        for (text, expected) in [
            ("YWJj", "abc"),
            ("YWJ", "ab"),
            ("YW", "a"),
            ("Y", ""),
            ("YW Jj\n", "abc"),
            ("YW*Jj", "abc"),
            ("YQ==YQ==", "a"),
            ("SGVsbG8=V29ybGQ=", "Hello"),
            ("=YWJj", ""),
            ("YWJj=", "abc"),
            ("YWJjZA", "abcd"),
            ("YWJjZ", "abc"),
            ("é YWJj", "abc"),
            ("", ""),
        ] {
            assert_eq!(decode_base64_lenient(text), expected.as_bytes(), "{text}");
        }
        assert_eq!(decode_base64_lenient("YW-_"), decode_base64_lenient("YW+/"));
        assert_eq!(decode_base64_lenient("YW+/"), [0x61, 0x6f, 0xbf]);
    }

    #[test]
    fn numbers_are_read_like_javascript() {
        for (text, expected) in [
            ("60", 60.0),
            (" 60 ", 60.0),
            ("0x3c", 60.0),
            ("6e1", 60.0),
            ("", 0.0),
            ("+5", 5.0),
            (".5", 0.5),
            ("5.", 5.0),
            ("0b11", 3.0),
            ("0o17", 15.0),
            ("\u{feff}7", 7.0),
            ("-2.5E+1", -25.0),
        ] {
            assert_eq!(js_number(text), expected, "{text}");
        }
        for text in [
            "1_0", "inf", "nan", "NaN", "-0x1", "1e", ".", "+", "- 5", "0x", "12abc", "1e+", "infinity",
        ] {
            assert!(js_number(text).is_nan(), "{text}");
        }
        assert_eq!(js_number("Infinity"), f64::INFINITY);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
    }

    #[test]
    fn http_dates_and_iso_timestamps_are_understood() {
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2026 07:28:00 GMT"),
            Some(1_792_567_680_000.0)
        );
        assert_eq!(parse_http_date("2026-10-21T07:28:00Z"), Some(1_792_567_680_000.0));
        assert_eq!(parse_http_date("garbage"), None);
        assert_eq!(parse_http_date(""), None);
        for valid in [
            "2026-09-22T10:00:00Z",
            "2026-09-22T10:00:00.123456Z",
            "2024-02-29T23:59:59Z",
        ] {
            assert!(is_iso_datetime(valid), "{valid}");
        }
        for invalid in [
            "2026-09-22T10:00Z",
            "2026-09-22T10:00:00",
            "2026-09-22T10:00:00+00:00",
            "2026-09-22 10:00:00Z",
            "2026-02-29T10:00:00Z",
            "2026-13-01T10:00:00Z",
            "2026-09-22T24:00:00Z",
            "2026-09-22T10:00:00Z\n",
            "2026-09-22T10:00:00z",
            "",
        ] {
            assert!(!is_iso_datetime(invalid), "{invalid}");
        }
    }
}
