//! Rules the profile documents share: what the zod schemas accept, how Node's `path` module reads a
//! path string, and how the stores with their own persistence replace and set aside their files.
//!
//! The documents were written by a JavaScript process, so a string is measured, trimmed and compared
//! the way JavaScript does it, and a path is absolute when Node says so on the running platform.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer};
use serde_json::{Number, Value};

use crate::ipc::validate::is_ecmascript_whitespace;
use crate::text::contract_len;

/// `Number.MAX_SAFE_INTEGER`, the largest value `z.number().int()` accepts.
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// `String.prototype.trim`: unlike `str::trim` it removes U+FEFF and keeps U+0085.
pub fn trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

/// `z.uuid()` and `z.string().uuid()`: an RFC 9562 UUID of version 1 to 8 in either case, the nil
/// UUID, or the lower-case max UUID. Any other 8-4-4-4-12 group of hexadecimal digits is refused.
pub fn is_uuid(value: &str) -> bool {
    if value == "00000000-0000-0000-0000-000000000000" || value == "ffffffff-ffff-ffff-ffff-ffffffffffff" {
        return true;
    }
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => matches!(byte, b'1'..=b'8'),
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The `text(max)` of the custom-command and external-tool schemas: at most `max` code points (zod's
/// measure) and no NUL.
pub fn is_text(value: &str, max: usize) -> bool {
    contract_len(value) <= max && !value.contains('\0')
}

/// Rewrites every number that JavaScript would read as a safe integer (`1.0`, `1e3`, `-0`) as a JSON
/// integer, so a document `JSON.parse` and `z.number().int()` accept also deserializes into the
/// integer fields here. Fractions and values beyond the safe range stay as they are and are refused.
pub fn integral_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => Value::Number(integral(number)),
        Value::Array(items) => Value::Array(items.into_iter().map(integral_numbers).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, entry)| (key, integral_numbers(entry)))
                .collect(),
        ),
        other => other,
    }
}

fn integral(number: Number) -> Number {
    if number.is_i64() || number.is_u64() {
        return number;
    }
    match number.as_f64() {
        Some(float) if float.fract() == 0.0 && float.abs() <= MAX_SAFE_INTEGER as f64 => Number::from(float as i64),
        _ => number,
    }
}

/// A `.nullable()` field: the key must be present, and `null` is a value. Without this, serde reads
/// a missing `Option` field as `None`, which the schema refuses.
pub fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// An `.optional()` field: the key may be absent, but `null` is not a value. Use with
/// `#[serde(default)]`.
pub fn optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A `z.string().trim()` field whose other checks all follow the trim: the value is what the schema
/// would hand on.
pub fn trimmed<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    Ok(trim(&value).to_owned())
}

/// A `text(100).trim()` name: the length limit and the NUL check apply to the text as written, and
/// only then is it trimmed.
pub fn trimmed_name<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if !is_text(&value, 100) {
        return Err(serde::de::Error::custom("a name has at most 100 characters and no NUL"));
    }
    Ok(trim(&value).to_owned())
}

/// How two saved paths are compared: Windows file names are case-insensitive.
pub fn path_key(path: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        Cow::Owned(path.to_lowercase())
    } else {
        Cow::Borrowed(path)
    }
}

/// `path.isAbsolute` of the running platform.
pub fn is_absolute_path(path: &str) -> bool {
    if cfg!(windows) {
        win32_is_absolute(path)
    } else {
        posix_is_absolute(path)
    }
}

/// `path.basename` of the running platform: the last component, ignoring trailing separators, or the
/// empty string when there is none.
pub fn basename(path: &str) -> &str {
    if cfg!(windows) {
        win32_basename(path)
    } else {
        posix_basename(path)
    }
}

/// `path.resolve(cwd, argument)` of the running platform: an absolute, normalized path. A relative
/// `cwd` is itself resolved against the process's working directory, as Node does.
pub fn resolve_path(cwd: &str, argument: &str) -> String {
    let process_cwd = || {
        std::env::current_dir()
            .map(|directory| directory.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    if cfg!(windows) {
        // Windows keeps one working directory per drive in variables named like `=C:`.
        let drive_cwd = |device: &str| {
            std::env::var(format!("={device}"))
                .ok()
                .filter(|value| !value.is_empty())
        };
        win32_resolve(&[cwd, argument], &process_cwd, &drive_cwd)
    } else {
        posix_resolve(&[cwd, argument], &process_cwd)
    }
}

fn is_posix_separator(code: u8) -> bool {
    code == b'/'
}

fn is_win32_separator(code: u8) -> bool {
    code == b'/' || code == b'\\'
}

fn is_windows_device_root(code: u8) -> bool {
    code.is_ascii_alphabetic()
}

pub(crate) fn posix_is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

pub(crate) fn win32_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    let Some(&code) = bytes.first() else {
        return false;
    };
    is_win32_separator(code)
        // Possible device root.
        || (bytes.len() > 2 && is_windows_device_root(code) && bytes[1] == b':' && is_win32_separator(bytes[2]))
}

fn last_component(path: &str, first: usize, is_separator: fn(u8) -> bool) -> &str {
    let bytes = path.as_bytes();
    let mut start = first;
    let mut end = None;
    let mut matched_slash = true;
    for index in (first..bytes.len()).rev() {
        if is_separator(bytes[index]) {
            // A separator that is not part of the trailing run ends the component.
            if !matched_slash {
                start = index + 1;
                break;
            }
        } else if end.is_none() {
            matched_slash = false;
            end = Some(index + 1);
        }
    }
    match end {
        Some(end) => &path[start..end],
        None => "",
    }
}

pub(crate) fn posix_basename(path: &str) -> &str {
    last_component(path, 0, is_posix_separator)
}

pub(crate) fn win32_basename(path: &str) -> &str {
    let bytes = path.as_bytes();
    // A drive letter prefix is not a component, and the separator after it is not a trailing one.
    let first = if bytes.len() >= 2 && is_windows_device_root(bytes[0]) && bytes[1] == b':' {
        2
    } else {
        0
    };
    last_component(path, first, is_win32_separator)
}

/// Resolves `.` and `..` segments and drops empty ones. Every character it inspects is ASCII, so
/// byte positions are character boundaries wherever the text is cut.
fn normalize_string(path: &str, allow_above_root: bool, separator: char, is_separator: fn(u8) -> bool) -> String {
    let bytes = path.as_bytes();
    let length = bytes.len() as isize;
    let mut result = String::new();
    let mut last_segment_length: isize = 0;
    let mut last_slash: isize = -1;
    let mut dots: i32 = 0;
    let mut code = 0_u8;
    let mut index: isize = 0;
    while index <= length {
        if index < length {
            code = bytes[index as usize];
        } else if is_separator(code) {
            break;
        } else {
            code = b'/';
        }

        if is_separator(code) {
            if last_slash == index - 1 || dots == 1 {
                // An empty segment or `.`: nothing to add.
            } else if dots == 2 {
                if result.len() < 2 || last_segment_length != 2 || !result.ends_with("..") {
                    if result.len() > 2 {
                        match result.rfind(separator) {
                            None => {
                                result.clear();
                                last_segment_length = 0;
                            }
                            Some(position) => {
                                result.truncate(position);
                                last_segment_length = match result.rfind(separator) {
                                    Some(previous) => (result.len() - 1 - previous) as isize,
                                    None => result.len() as isize,
                                };
                            }
                        }
                        last_slash = index;
                        dots = 0;
                        index += 1;
                        continue;
                    } else if !result.is_empty() {
                        result.clear();
                        last_segment_length = 0;
                        last_slash = index;
                        dots = 0;
                        index += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    if !result.is_empty() {
                        result.push(separator);
                    }
                    result.push_str("..");
                    last_segment_length = 2;
                }
            } else {
                if !result.is_empty() {
                    result.push(separator);
                }
                result.push_str(&path[(last_slash + 1) as usize..index as usize]);
                last_segment_length = index - last_slash - 1;
            }
            last_slash = index;
            dots = 0;
        } else if code == b'.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        index += 1;
    }
    result
}

pub(crate) fn posix_resolve(paths: &[&str], process_cwd: &dyn Fn() -> String) -> String {
    if paths.is_empty() || (paths.len() == 1 && (paths[0].is_empty() || paths[0] == ".")) {
        let cwd = process_cwd();
        if cwd.starts_with('/') {
            return cwd;
        }
    }
    let mut resolved = String::new();
    let mut absolute = false;
    for path in paths.iter().rev() {
        if absolute {
            break;
        }
        // Empty entries are skipped.
        if path.is_empty() {
            continue;
        }
        resolved = format!("{path}/{resolved}");
        absolute = path.starts_with('/');
    }
    if !absolute {
        let cwd = process_cwd();
        resolved = format!("{cwd}/{resolved}");
        absolute = cwd.starts_with('/');
    }
    // The path is absolute by now unless the working directory could not be read.
    let normalized = normalize_string(&resolved, !absolute, '/', is_posix_separator);
    if absolute {
        format!("/{normalized}")
    } else if normalized.is_empty() {
        ".".to_owned()
    } else {
        normalized
    }
}

/// The first two UTF-16 code units of `value`, like `value.slice(0, 2)`.
fn utf16_prefix(value: &str) -> String {
    let units: Vec<u16> = value.encode_utf16().take(2).collect();
    String::from_utf16_lossy(&units)
}

pub(crate) fn win32_resolve(
    paths: &[&str],
    process_cwd: &dyn Fn() -> String,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> String {
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_absolute = false;

    let mut position = paths.len() as isize - 1;
    while position >= -1 {
        let current = position;
        position -= 1;
        let path: String = if current >= 0 {
            let path = paths[current as usize];
            // Empty entries are skipped.
            if path.is_empty() {
                continue;
            }
            path.to_owned()
        } else if resolved_device.is_empty() {
            let path = process_cwd();
            // The fast path for the working directory itself.
            if paths.is_empty()
                || (paths.len() == 1
                    && (paths[0].is_empty() || paths[0] == ".")
                    && path.as_bytes().first().copied().is_some_and(is_win32_separator))
            {
                return path;
            }
            path
        } else {
            // A drive letter was resolved but no absolute path yet: use that drive's own working
            // directory, or the process's when the drive has none. A UNC device cannot get here,
            // because UNC paths are always absolute.
            let path = drive_cwd(&resolved_device).unwrap_or_else(process_cwd);
            // When the directory found is on another drive, fall back to the drive's root.
            if utf16_prefix(&path).to_lowercase() != resolved_device.to_lowercase()
                && path.encode_utf16().nth(2) == Some(u16::from(b'\\'))
            {
                format!("{resolved_device}\\")
            } else {
                path
            }
        };

        let bytes = path.as_bytes();
        let length = bytes.len();
        let mut root_end = 0;
        let mut device = String::new();
        let mut is_absolute = false;
        let code = bytes.first().copied().unwrap_or(0);

        // Try to match a root.
        if length == 1 {
            if is_win32_separator(code) {
                // Just a path separator.
                root_end = 1;
                is_absolute = true;
            }
        } else if is_win32_separator(code) {
            // Possible UNC root. A leading separator makes the path absolute in any case.
            is_absolute = true;

            if is_win32_separator(bytes[1]) {
                // Matched a double path separator at the beginning.
                let mut j = 2;
                let mut last = j;
                // Match one or more non-separators.
                while j < length && !is_win32_separator(bytes[j]) {
                    j += 1;
                }
                if j < length && j != last {
                    let first_part = &path[last..j];
                    last = j;
                    // Match one or more separators.
                    while j < length && is_win32_separator(bytes[j]) {
                        j += 1;
                    }
                    if j < length && j != last {
                        last = j;
                        // Match one or more non-separators.
                        while j < length && !is_win32_separator(bytes[j]) {
                            j += 1;
                        }
                        if j == length || j != last {
                            if first_part != "." && first_part != "?" {
                                // A UNC root.
                                device = format!("\\\\{first_part}\\{}", &path[last..j]);
                                root_end = j;
                            } else {
                                // A device root such as `\\.\PHYSICALDRIVE0`.
                                device = format!("\\\\{first_part}");
                                root_end = 4;
                            }
                        }
                    }
                }
            } else {
                root_end = 1;
            }
        } else if length >= 2 && is_windows_device_root(code) && bytes[1] == b':' {
            // Possible device root.
            device = path[..2].to_owned();
            root_end = 2;
            if length > 2 && is_win32_separator(bytes[2]) {
                // A separator after the drive name makes the path absolute.
                is_absolute = true;
                root_end = 3;
            }
        }

        if !device.is_empty() {
            if !resolved_device.is_empty() {
                if device.to_lowercase() != resolved_device.to_lowercase() {
                    // This path points to another device, so it does not apply.
                    continue;
                }
            } else {
                resolved_device = device;
            }
        }

        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            resolved_tail = format!("{}\\{resolved_tail}", &path[root_end..]);
            resolved_absolute = is_absolute;
            if is_absolute && !resolved_device.is_empty() {
                break;
            }
        }
    }

    // The path is absolute by now unless the working directory could not be read.
    let tail = normalize_string(&resolved_tail, !resolved_absolute, '\\', is_win32_separator);
    if resolved_absolute {
        format!("{resolved_device}\\{tail}")
    } else if resolved_device.is_empty() && tail.is_empty() {
        ".".to_owned()
    } else {
        format!("{resolved_device}{tail}")
    }
}

/// `path` with `suffix` appended to the whole path text, whatever its last component is.
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text: OsString = path.as_os_str().to_owned();
    text.push(suffix);
    PathBuf::from(text)
}

/// Milliseconds since the Unix epoch, like `Date.now()`.
pub fn epoch_milliseconds() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default()
}

/// The parent directory `mkdir` has to create before a file at `path` can be written.
pub fn parent_directory(path: &Path) -> Option<&Path> {
    path.parent().filter(|parent| !parent.as_os_str().is_empty())
}

/// Reads a whole file as text. Invalid UTF-8 becomes U+FFFD, as `readFile(path, 'utf8')` reads it.
pub async fn read_text_lossy(path: &Path) -> std::io::Result<String> {
    let bytes = tokio::fs::read(path).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Replaces the document at `path` through a private temporary sibling named after the process and
/// the time. When the write or the rename fails the temporary file is kept as `<name>.failed`
/// rather than deleted, and the original failure is returned.
pub async fn replace_document(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = parent_directory(path) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temporary = with_suffix(path, &format!(".tmp-{}-{}", std::process::id(), epoch_milliseconds()));
    let written = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, content.as_bytes()).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await
    }
    .await;
    if written.is_err() {
        // The original failure is what the caller acts on; a failed clean-up is not actionable.
        let _ = tokio::fs::rename(&temporary, with_suffix(&temporary, ".failed")).await;
    }
    written
}

/// Replaces the document at `path` through a private temporary sibling `<name>.<uuid>.tmp` that
/// must not exist yet. The temporary file never outlives the call, whether it succeeds or fails.
pub async fn replace_through_new_file(path: &Path, content: &str) -> std::io::Result<()> {
    let temporary = with_suffix(path, &format!(".{}.tmp", uuid::Uuid::new_v4()));
    let written = async {
        if let Some(parent) = parent_directory(path) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, content.as_bytes()).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await
    }
    .await;
    let _ = tokio::fs::remove_file(&temporary).await;
    written
}

/// Moves an unreadable document aside as `<name>.corrupt-<milliseconds>-<uuid>` so it can be
/// recovered. The time alone is not enough: a rename replaces a file of the same name without a
/// word. A file that has already gone is not an error.
pub async fn quarantine_document(path: &Path) -> std::io::Result<()> {
    let unique = uuid::Uuid::new_v4();
    let recovery = with_suffix(path, &format!(".corrupt-{}-{unique}", epoch_milliseconds()));
    match tokio::fs::rename(path, recovery).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn trims_what_javascript_trims() {
        assert_eq!(trim("\u{feff} name\t\n"), "name");
        assert_eq!(trim("\u{85}name\u{85}"), "\u{85}name\u{85}");
        assert_eq!(trim("\u{3000}\u{2028}a b\u{a0}"), "a b");
        assert_eq!(trim(" \t "), "");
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
    fn integral_numbers_become_integers_and_nothing_else_changes() {
        let value = integral_numbers(json!({
            "version": 1.0,
            "big": 1e3,
            "negative": -0.0,
            "fraction": 1.5,
            "unsafe": 9007199254740992.0,
            "nested": [2.0, { "x": -3.0 }, "1.0", null, true]
        }));
        assert_eq!(value["version"], json!(1));
        assert!(value["version"].is_u64());
        assert_eq!(value["big"], json!(1000));
        assert!(value["negative"].is_i64() || value["negative"].is_u64());
        assert_eq!(value["negative"].as_i64(), Some(0));
        assert!(value["fraction"].is_f64());
        assert!(value["unsafe"].is_f64());
        assert_eq!(value["nested"], json!([2, { "x": -3 }, "1.0", null, true]));
        assert!(value["nested"][0].is_u64() && value["nested"][1]["x"].is_i64());
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        #[serde(deserialize_with = "nullable")]
        required: Option<String>,
        #[serde(default, deserialize_with = "optional")]
        extra: Option<bool>,
        #[serde(deserialize_with = "trimmed")]
        label: String,
        #[serde(deserialize_with = "trimmed_name")]
        name: String,
    }

    #[test]
    fn nullable_requires_the_key_and_optional_refuses_null() {
        let fields: Fields =
            serde_json::from_value(json!({ "required": null, "label": " a ", "name": "\tb " })).unwrap();
        assert_eq!((fields.required, fields.extra), (None, None));
        assert_eq!((fields.label.as_str(), fields.name.as_str()), ("a", "b"));
        let fields: Fields =
            serde_json::from_value(json!({ "required": "x", "extra": false, "label": "", "name": "" })).unwrap();
        assert_eq!((fields.required.as_deref(), fields.extra), (Some("x"), Some(false)));
        assert!(serde_json::from_value::<Fields>(json!({ "label": "a", "name": "b" })).is_err());
        assert!(serde_json::from_value::<Fields>(
            json!({ "required": null, "extra": null, "label": "a", "name": "b" })
        )
        .is_err());
        // The length of a name is measured before it is trimmed.
        let padded = format!("{}   ", "n".repeat(100));
        assert!(serde_json::from_value::<Fields>(json!({ "required": null, "label": padded, "name": "b" })).is_ok());
        assert!(serde_json::from_value::<Fields>(json!({ "required": null, "label": "a", "name": padded })).is_err());
        assert!(serde_json::from_value::<Fields>(json!({ "required": null, "label": "a", "name": "a\u{0}" })).is_err());
    }

    #[test]
    fn absolute_paths_follow_node_on_each_platform() {
        for (path, posix, win32) in [
            ("", false, false),
            ("/", true, true),
            ("/a/b", true, true),
            ("a/b", false, false),
            ("./a", false, false),
            ("\\a", false, true),
            ("C:\\a", false, true),
            ("c:/a", false, true),
            ("C:", false, false),
            ("C:a", false, false),
            ("\\\\server\\share", false, true),
            ("1:\\a", false, false),
            ("é:\\a", false, false),
        ] {
            assert_eq!(posix_is_absolute(path), posix, "posix {path:?}");
            assert_eq!(win32_is_absolute(path), win32, "win32 {path:?}");
        }
        assert_eq!(is_absolute_path("/a"), !cfg!(windows) || win32_is_absolute("/a"));
    }

    #[test]
    fn basenames_follow_node_on_each_platform() {
        for (path, posix, win32) in [
            ("", "", ""),
            ("/", "", ""),
            ("//", "", ""),
            ("/a/b", "b", "b"),
            ("/a/b/", "b", "b"),
            ("/a/b//", "b", "b"),
            ("a", "a", "a"),
            ("/a/..", "..", ".."),
            ("/a/.", ".", "."),
            ("/a/b c/日本", "日本", "日本"),
            ("C:\\a\\b", "C:\\a\\b", "b"),
            ("C:\\a\\b\\", "C:\\a\\b\\", "b"),
            ("C:\\", "C:\\", ""),
            ("C:", "C:", ""),
            ("C:name", "C:name", "name"),
            ("\\\\server\\share\\repo", "\\\\server\\share\\repo", "repo"),
            ("/a\\b", "a\\b", "b"),
        ] {
            assert_eq!(posix_basename(path), posix, "posix {path:?}");
            assert_eq!(win32_basename(path), win32, "win32 {path:?}");
        }
    }

    #[test]
    fn posix_paths_resolve_like_node() {
        let cwd = || "/process/cwd".to_owned();
        for (base, argument, expected) in [
            ("/work", "repo one", "/work/repo one"),
            ("/work", "-repo", "/work/-repo"),
            ("/work", "/one", "/one"),
            ("/work", ".", "/work"),
            ("/work", "..", "/"),
            ("/work", "../..", "/"),
            ("/work/a/b", "../../c", "/work/c"),
            ("/work/", "a//b/./c/", "/work/a/b/c"),
            ("/work", "a/../../b", "/b"),
            ("/work", "...", "/work/..."),
            ("/work", "a/.../b", "/work/a/.../b"),
            ("/work", ".hidden", "/work/.hidden"),
            ("/work", "a/..b/..", "/work/a"),
            ("/work", "日本/../é", "/work/é"),
            ("/work", "éé/..", "/work"),
            ("/é", "..", "/"),
            ("/ab/c", "../..", "/"),
            ("/a/b", "../../../x", "/x"),
            ("//work//", "x", "/work/x"),
            ("relative", "x", "/process/cwd/relative/x"),
            ("", "x", "/process/cwd/x"),
            ("../up", "./x/", "/process/up/x"),
            ("/work", "a\\b", "/work/a\\b"),
            ("/work", "C:\\repo", "/work/C:\\repo"),
            ("/work", " ", "/work/ "),
        ] {
            assert_eq!(
                posix_resolve(&[base, argument], &cwd),
                expected,
                "{base:?} {argument:?}"
            );
        }
        assert_eq!(posix_resolve(&["."], &cwd), "/process/cwd");
        assert_eq!(posix_resolve(&[], &cwd), "/process/cwd");
        assert_eq!(posix_resolve(&["a", ""], &|| String::new()), "a");
        assert_eq!(posix_resolve(&["..", "x/../.."], &|| String::new()), "../..");
        assert_eq!(posix_resolve(&["", ""], &|| String::new()), ".");
    }

    #[test]
    fn win32_paths_resolve_like_node() {
        let cwd = || "C:\\process\\cwd".to_owned();
        let drives = |device: &str| match device {
            "D:" | "d:" => Some("D:\\drive\\cwd".to_owned()),
            "E:" => Some("C:\\elsewhere".to_owned()),
            _ => None,
        };
        for (base, argument, expected) in [
            ("C:\\work", "repo one", "C:\\work\\repo one"),
            ("C:\\work", "-repo", "C:\\work\\-repo"),
            ("C:\\work", "sub/dir", "C:\\work\\sub\\dir"),
            ("C:\\work", "..\\..\\x", "C:\\x"),
            ("C:\\work", "\\rooted", "C:\\rooted"),
            ("C:\\work", "/rooted/x/", "C:\\rooted\\x"),
            ("C:\\work", "D:\\other", "D:\\other"),
            ("C:\\work", "d:/other/./x", "d:\\other\\x"),
            ("C:\\work", "C:file", "C:\\work\\file"),
            ("C:\\work", "c:file", "c:\\work\\file"),
            ("C:\\work", "D:file", "D:\\drive\\cwd\\file"),
            ("C:\\work", "E:file", "E:\\file"),
            ("C:\\work", "F:file", "F:\\file"),
            ("C:\\work", "C:", "C:\\work"),
            ("C:\\work", "\\\\server\\share\\repo", "\\\\server\\share\\repo"),
            ("C:\\work", "\\\\server\\share", "\\\\server\\share\\"),
            ("C:\\work", "//server/share/a/../b", "\\\\server\\share\\b"),
            ("C:\\work", "\\\\server", "C:\\server"),
            ("C:\\work", "\\\\?\\C:\\repo", "\\\\?\\C:\\repo"),
            ("C:\\work", "\\\\.\\pipe\\x", "\\\\.\\pipe\\x"),
            ("\\\\server\\share\\base", "x", "\\\\server\\share\\base\\x"),
            ("\\\\server\\share\\base", "\\x", "\\\\server\\share\\x"),
            ("\\\\server\\share\\base", "C:x", "C:\\process\\cwd\\x"),
            ("C:\\work", "日本\\..\\é", "C:\\work\\é"),
            ("C:\\", "..", "C:\\"),
            ("C:\\work\\", ".", "C:\\work"),
            ("relative", "x", "C:\\process\\cwd\\relative\\x"),
            ("", "x", "C:\\process\\cwd\\x"),
            ("\\rooted", "x", "C:\\rooted\\x"),
            ("D:relative", "x", "D:\\drive\\cwd\\relative\\x"),
            ("C:\\work", "a\\...\\b", "C:\\work\\a\\...\\b"),
        ] {
            assert_eq!(
                win32_resolve(&[base, argument], &cwd, &drives),
                expected,
                "{base:?} {argument:?}"
            );
        }
        assert_eq!(win32_resolve(&["."], &|| "\\cwd".to_owned(), &drives), "\\cwd");
        assert_eq!(win32_resolve(&["."], &cwd, &drives), "C:\\process\\cwd");
        assert_eq!(win32_resolve(&["", ""], &|| String::new(), &drives), ".");
    }

    #[test]
    fn a_suffix_is_appended_to_the_whole_path_text() {
        assert_eq!(
            with_suffix(Path::new("/a/b.json"), ".corrupt-1"),
            Path::new("/a/b.json.corrupt-1")
        );
        assert_eq!(with_suffix(Path::new("/a/b/"), ".x").as_os_str(), "/a/b/.x");
        assert_eq!(parent_directory(Path::new("file.json")), None);
        assert_eq!(parent_directory(Path::new("/a/file.json")), Some(Path::new("/a")));
    }

    #[tokio::test]
    async fn a_document_is_replaced_privately_and_a_corrupt_one_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("document.json");
        replace_document(&path, "one").await.unwrap();
        replace_document(&path, "two").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        quarantine_document(&path).await.unwrap();
        quarantine_document(&path).await.unwrap();
        let names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        let (time, id) = names[0]
            .strip_prefix("document.json.corrupt-")
            .and_then(|suffix| suffix.split_once('-'))
            .unwrap();
        assert!(
            time.bytes().all(|byte| byte.is_ascii_digit()) && is_uuid(id),
            "{names:?}"
        );
    }

    /// Several of them fall into one millisecond.
    #[tokio::test]
    async fn every_corrupt_document_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("document.json");
        for index in 0..200 {
            std::fs::write(&path, index.to_string()).unwrap();
            quarantine_document(&path).await.unwrap();
        }
        let mut kept: Vec<u32> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap().parse().unwrap())
            .collect();
        kept.sort_unstable();
        assert_eq!(kept, (0..200).collect::<Vec<u32>>());
    }

    #[tokio::test]
    async fn a_failed_replacement_keeps_its_temporary_file_as_failed() {
        let directory = tempfile::tempdir().unwrap();
        // The destination is a non-empty directory, so the rename cannot replace it.
        let path = directory.path().join("document.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "keep").unwrap();
        assert!(replace_document(&path, "content").await.is_err());
        let names: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "document.json")
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("document.json.tmp-") && names[0].ends_with(".failed"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join(&names[0])).unwrap(),
            "content"
        );
    }
}
