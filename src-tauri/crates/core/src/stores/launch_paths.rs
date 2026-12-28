//! Which command-line arguments are repository paths to open.
//!
//! Only positional arguments are resolved; switches, URLs and executable paths are never opened.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::support::{integral_numbers, is_absolute_path, resolve_path};
use crate::ipc::validate::is_repository_path;
use crate::text::utf16_len;

/// The most repositories one launch opens.
const MAX_LAUNCH_PATHS: usize = 20;

/// Switches whose value is the next argument.
const VALUED_SWITCHES: [&str; 8] = [
    "--user-data-dir",
    "--ozone-platform",
    "--js-flags",
    "--remote-debugging-port",
    "--inspect",
    "--inspect-brk",
    "--lang",
    "--log-file",
];

/// Switches that never take a value.
const BOOLEAN_SWITCHES: [&str; 4] = [
    "--disable-gpu",
    "--enable-logging",
    "--no-sandbox",
    "--disable-dev-shm-usage",
];

/// An argument that starts with a URL scheme and `://`.
static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.\-]*://").expect("the URL pattern is valid"));

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ForwardedPaths {
    version: u32,
    repository_paths: Vec<String>,
}

/// The repository paths a second instance forwarded with its launch, or `None` when `data` is not
/// exactly such a record. The launching instance resolved them against its own working directory,
/// so they do not depend on the order in which the arguments arrive.
pub fn forwarded_repository_paths(data: &Value) -> Option<Vec<String>> {
    let forwarded: ForwardedPaths = serde_json::from_value(integral_numbers(data.clone())).ok()?;
    let valid = forwarded.version == 1
        && forwarded.repository_paths.len() <= MAX_LAUNCH_PATHS
        && forwarded
            .repository_paths
            .iter()
            .all(|path| is_repository_path(path) && is_absolute_path(path));
    if !valid {
        return None;
    }
    let mut paths: Vec<String> = Vec::new();
    for path in forwarded.repository_paths {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Some(paths)
}

/// The record a launch forwards to the instance that is already running. It is what
/// [`forwarded_repository_paths`] accepts.
pub fn forwarded_launch_record(repository_paths: &[String]) -> Value {
    serde_json::json!({ "version": 1, "repositoryPaths": repository_paths })
}

/// Resolves the positional repository paths of a command line against `cwd`, at most twenty and
/// each once.
///
/// `argv[0]` is the executable. When `default_app` is set the first positional argument is the
/// application the runtime was asked to run, and it is skipped too. After `--` every argument is
/// positional, so a name that begins with a dash has to follow it. Before that, a switch that is
/// not known to be valueless and is not written as `--name=value` takes the next argument as its
/// value unless that one is a switch itself. Empty arguments, URLs, and arguments that contain a
/// NUL or exceed the path limit are ignored.
pub fn repository_paths_from_arguments<A: AsRef<str>>(argv: &[A], cwd: &str, default_app: bool) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let mut positional_only = false;
    let mut skip_application = default_app;
    let mut index = 1;
    while index < argv.len() && paths.len() < MAX_LAUNCH_PATHS {
        let argument = argv[index].as_ref();
        index += 1;
        if !positional_only && argument == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only && argument.starts_with('-') {
            let next_is_switch = argv.get(index).is_some_and(|next| next.as_ref().starts_with('-'));
            if VALUED_SWITCHES.contains(&argument)
                || (!argument.contains('=') && !BOOLEAN_SWITCHES.contains(&argument) && !next_is_switch)
            {
                index += 1;
            }
            continue;
        }
        if skip_application {
            skip_application = false;
            continue;
        }
        if argument.is_empty() || utf16_len(argument) > 32_768 || argument.contains('\0') || URL.is_match(argument) {
            continue;
        }
        let path = resolve_path(cwd, argument);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// What `path.resolve` gives for an already normal path of the running platform.
    fn resolved(path: &str) -> String {
        resolve_path("", path)
    }

    #[test]
    fn validates_forwarded_launch_paths_independently_of_reordered_arguments() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let (one, two) = (format!("{root}one"), format!("{root}two"));
        assert_eq!(
            forwarded_repository_paths(&json!({ "version": 1, "repositoryPaths": [one, one, two] })),
            Some(vec![one.clone(), two.clone()])
        );
        assert_eq!(
            forwarded_repository_paths(&json!({ "version": 1, "repositoryPaths": ["relative"] })),
            None
        );
        assert_eq!(
            forwarded_repository_paths(&json!({ "version": 1, "repositoryPaths": [one], "command": "anything" })),
            None
        );
    }

    #[test]
    fn forwarded_records_are_read_exactly_as_the_schema_allows() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let path = |name: &str| format!("{root}{name}");
        let twenty: Vec<String> = (0..20).map(|index| path(&index.to_string())).collect();
        let twenty_one: Vec<String> = (0..21).map(|index| path(&index.to_string())).collect();
        assert_eq!(
            forwarded_repository_paths(&json!({ "version": 1, "repositoryPaths": [] })),
            Some(Vec::new())
        );
        assert_eq!(
            forwarded_repository_paths(&json!({ "version": 1.0, "repositoryPaths": twenty })),
            Some(twenty.clone())
        );
        assert_eq!(
            forwarded_repository_paths(&forwarded_launch_record(&twenty)),
            Some(twenty)
        );
        for invalid in [
            json!(null),
            json!([]),
            json!("/one"),
            json!({ "version": 2, "repositoryPaths": [] }),
            json!({ "version": "1", "repositoryPaths": [] }),
            json!({ "version": 1 }),
            json!({ "repositoryPaths": [] }),
            json!({ "version": 1, "repositoryPaths": twenty_one }),
            json!({ "version": 1, "repositoryPaths": [""] }),
            json!({ "version": 1, "repositoryPaths": [path("a\u{0}b")] }),
            json!({ "version": 1, "repositoryPaths": [path(&"p".repeat(32_768))] }),
            json!({ "version": 1, "repositoryPaths": [7] }),
            json!({ "version": 1, "repositoryPaths": path("one") }),
        ] {
            assert_eq!(forwarded_repository_paths(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn resolves_caller_relative_repository_paths_skips_runtime_flags_and_requires_a_separator_for_dash_names() {
        assert_eq!(
            repository_paths_from_arguments(
                &[
                    "/electron",
                    ".",
                    "--user-data-dir=/profile",
                    "--ozone-platform",
                    "headless",
                    "repo one",
                    "--",
                    "-repo",
                ],
                "/work",
                true,
            ),
            [resolved("/work/repo one"), resolved("/work/-repo")]
        );
        assert_eq!(
            repository_paths_from_arguments(&["/app", "--disable-gpu", "/one", "/one", "--", "-two"], "/work", false),
            [resolved("/one"), resolved("/work/-two")]
        );
    }

    #[test]
    fn rejects_urls_nuls_and_ambiguous_switch_values_and_bounds_a_launch_to_twenty_paths() {
        assert_eq!(
            repository_paths_from_arguments(
                &[
                    "/app",
                    "--unknown",
                    "/switch-value",
                    "https://host/repo",
                    "bad\0path",
                    "--",
                    "good"
                ],
                "/work",
                false,
            ),
            [resolved("/work/good")]
        );
        let mut argv = vec!["/app".to_owned()];
        argv.extend((0..30).map(|index| format!("/repo-{index}")));
        let paths = repository_paths_from_arguments(&argv, "/work", false);
        assert_eq!(paths.len(), 20);
        assert_eq!(paths[19], resolved("/repo-19"));
    }

    #[test]
    fn switches_take_a_value_only_when_one_can_follow() {
        let paths = |argv: &[&str], default_app| repository_paths_from_arguments(argv, "/work", default_app);
        let work = |name: &str| resolved(&format!("/work/{name}"));
        // A valued switch always takes the next argument, even one that looks like a switch.
        assert_eq!(paths(&["/app", "--lang", "--", "a"], false), [work("a")]);
        assert_eq!(paths(&["/app", "--inspect", "9229", "a"], false), [work("a")]);
        // An unknown switch takes the next argument unless that is a switch.
        assert_eq!(paths(&["/app", "--unknown", "--other", "a", "b"], false), [work("b")]);
        assert_eq!(paths(&["/app", "-x", "a", "b"], false), [work("b")]);
        assert_eq!(paths(&["/app", "--unknown=1", "a"], false), [work("a")]);
        assert_eq!(paths(&["/app", "--no-sandbox", "a"], false), [work("a")]);
        assert_eq!(paths(&["/app", "a", "--unknown"], false), [work("a")]);
        assert_eq!(paths(&["/app", "-", "a", "b"], false), [work("b")]);
        // After the separator nothing is a switch, a second separator included.
        assert_eq!(
            paths(&["/app", "--", "--lang", "--", "-"], false),
            [work("--lang"), work("--"), work("-")]
        );
        // Only the first positional argument is the application, wherever the switches are.
        assert_eq!(paths(&["/runtime", "--no-sandbox", "app.js", "a"], true), [work("a")]);
        assert_eq!(paths(&["/runtime", "--", "app.js", "a"], true), [work("a")]);
        assert_eq!(paths(&["/runtime", "app.js"], true), Vec::<String>::new());
        assert_eq!(paths(&["/runtime"], true), Vec::<String>::new());
        assert_eq!(paths(&[], false), Vec::<String>::new());
        // The executable itself is never a repository.
        assert_eq!(paths(&["relative-executable"], false), Vec::<String>::new());
    }

    #[test]
    fn arguments_that_are_not_paths_are_ignored() {
        let paths = |argv: &[&str]| repository_paths_from_arguments(argv, "/work", false);
        let work = |name: &str| resolved(&format!("/work/{name}"));
        for url in [
            "https://host/repo",
            "HTTP://HOST",
            "git+ssh://host/repo",
            "x-scheme.v1://",
            "file:///tmp/repo",
            // Letters that are only equal to ASCII letters when case is ignored count as well.
            "\u{17f}sh://host",
            "\u{212a}ttp://host",
            "a\u{17f}://host",
        ] {
            assert_eq!(paths(&["/app", url, "kept"]), [work("kept")], "{url}");
        }
        // Not URLs: no scheme, a scheme that starts with a digit, or no `//`.
        for name in [
            "://host",
            "1http://host",
            "mailto:someone",
            "c:/repo",
            "a b://c",
            "h\u{131}ttp://host",
        ] {
            assert_eq!(paths(&["/app", name]).len(), 1, "{name}");
        }
        assert_eq!(paths(&["/app", "", "a\0", "kept"]), [work("kept")]);
        let long = "p".repeat(32_769);
        assert_eq!(paths(&["/app", &long, "kept"]), [work("kept")]);
        let longest = "p".repeat(32_768);
        assert_eq!(paths(&["/app", &longest]).len(), 1);
        // The limit counts UTF-16 code units.
        let astral = "😀".repeat(16_385);
        assert_eq!(paths(&["/app", &astral]), Vec::<String>::new());
        // Different spellings of one directory are opened once.
        assert_eq!(paths(&["/app", "a", "./a/", "b/../a", "/work/a"]), [work("a")]);
    }
}
