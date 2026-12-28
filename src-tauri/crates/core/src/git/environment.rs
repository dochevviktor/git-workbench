//! The environment a Git child process receives.

use std::collections::HashMap;
use std::ffi::OsString;

use super::auth::{apply_authentication_policy, AuthPolicy};

/// An environment with platform-correct name identity.
///
/// Windows treats names case-insensitively. Merging `Path` and `PATH` as two entries would hand
/// Git whichever the operating system happens to pick, so each identity is stored once. The
/// variables Git policy controls (`GIT_*`, `GCM_*`, `SSH_ASKPASS*`) are stored upper-case there;
/// every other name keeps its spelling, because Git's Bash hooks can use lower-case shell names.
#[derive(Debug, Clone, Default)]
pub struct Environment {
    /// Identity → (name as passed to the child, value).
    entries: HashMap<String, (String, OsString)>,
}

fn identity(name: &str) -> String {
    if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    }
}

fn is_policy_name(identity: &str) -> bool {
    identity.starts_with("GIT_")
        || identity.starts_with("GCM_")
        || identity == "SSH_ASKPASS"
        || identity.starts_with("SSH_ASKPASS_")
}

impl Environment {
    pub fn new() -> Self {
        Self::default()
    }

    /// This process's environment. Names that are not valid Unicode are left out.
    pub fn from_process() -> Self {
        let mut environment = Self::new();
        for (name, value) in std::env::vars_os() {
            if let Some(name) = name.to_str() {
                environment.set(name, value);
            }
        }
        environment
    }

    pub fn from_pairs<N: AsRef<str>, V: Into<OsString>>(pairs: impl IntoIterator<Item = (N, V)>) -> Self {
        let mut environment = Self::new();
        environment.extend(pairs);
        environment
    }

    pub fn set(&mut self, name: &str, value: impl Into<OsString>) {
        let identity = identity(name);
        let key = if cfg!(windows) && is_policy_name(&identity) {
            identity.clone()
        } else {
            name.to_owned()
        };
        self.entries.insert(identity, (key, value.into()));
    }

    pub fn extend<N: AsRef<str>, V: Into<OsString>>(&mut self, pairs: impl IntoIterator<Item = (N, V)>) {
        for (name, value) in pairs {
            self.set(name.as_ref(), value);
        }
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.remove(&identity(name));
    }

    pub fn get(&self, name: &str) -> Option<&OsString> {
        self.entries.get(&identity(name)).map(|(_, value)| value)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(&identity(name))
    }

    /// True when the variable is present and not empty, like a truthy `process.env` value.
    pub fn is_set(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| !value.is_empty())
    }

    /// Removes every variable whose identity satisfies `predicate`.
    pub fn remove_where(&mut self, predicate: impl Fn(&str) -> bool) {
        self.entries.retain(|identity, _| !predicate(identity));
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &OsString)> {
        self.entries.values().map(|(name, value)| (name.as_str(), value))
    }

    pub fn into_pairs(self) -> Vec<(String, OsString)> {
        self.entries.into_values().collect()
    }
}

/// Variables that can silently redirect a repository operation away from the selected path.
const REDIRECTING_VARIABLES: [&str; 16] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_OBJECT_DIRECTORY_RELATIVE",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_EXEC_PATH",
];

fn is_trace_or_injected_config(identity: &str) -> bool {
    identity.starts_with("GIT_TRACE")
        || identity.starts_with("GCM_TRACE")
        || identity.starts_with("GIT_CONFIG_KEY_")
        || identity.starts_with("GIT_CONFIG_VALUE_")
}

/// Builds the environment for one Git invocation from the inherited one and the caller's overrides.
///
/// Inherited settings that redirect Git, trace secrets or inject configuration are removed. Prompts
/// on the terminal, pagers and editors are disabled, output is in the `C` locale so it can be
/// parsed, and optional locks are off so a background status never rewrites the index.
pub fn controlled_environment(
    inherited: &Environment,
    overrides: &[(String, OsString)],
    authentication: AuthPolicy,
) -> Environment {
    let selected = Environment::from_pairs(overrides.iter().map(|(name, value)| (name.as_str(), value.clone())));
    let mut environment = inherited.clone();
    environment.extend(overrides.iter().map(|(name, value)| (name.as_str(), value.clone())));
    environment.remove_where(is_trace_or_injected_config);
    for name in REDIRECTING_VARIABLES {
        environment.remove(name);
    }
    environment.set("GIT_TERMINAL_PROMPT", "0");
    // Background status must not rewrite the index and trigger another watcher refresh.
    // Required locks for explicit mutations (add, commit, checkout, ...) remain enabled.
    environment.set("GIT_OPTIONAL_LOCKS", "0");
    // Every file capability names literal repository paths, never user-supplied pathspecs.
    for name in [
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
        "GIT_LITERAL_PATHSPECS",
    ] {
        environment.remove(name);
    }
    environment.set("GIT_PAGER", "cat");
    environment.set("GIT_EDITOR", ":");
    if !selected.is_set("GIT_SEQUENCE_EDITOR") {
        environment.remove("GIT_SEQUENCE_EDITOR");
    }
    environment.set("LC_ALL", "C");
    apply_authentication_policy(&mut environment, authentication);
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, OsString)> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(*value)))
            .collect()
    }

    #[test]
    fn removes_redirecting_and_tracing_variables() {
        let inherited = Environment::from_pairs([
            ("GIT_DIR", "/elsewhere/.git"),
            ("GIT_INDEX_FILE", "/elsewhere/index"),
            ("GIT_TRACE", "1"),
            ("GIT_CONFIG_KEY_0", "core.sshCommand"),
            ("GIT_CONFIG_VALUE_0", "evil"),
            ("GIT_LITERAL_PATHSPECS", "0"),
            ("GIT_SEQUENCE_EDITOR", "vim"),
            ("HOME", "/home/test"),
        ]);
        let environment = controlled_environment(&inherited, &[], AuthPolicy::Prompt);
        for name in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_TRACE",
            "GIT_LITERAL_PATHSPECS",
            "GIT_SEQUENCE_EDITOR",
        ] {
            assert!(!environment.contains(name), "{name} must not be inherited");
        }
        assert!(!environment.contains("GIT_CONFIG_KEY_0"));
        assert_eq!(environment.get("HOME").unwrap(), "/home/test");
        assert_eq!(environment.get("GIT_TERMINAL_PROMPT").unwrap(), "0");
        assert_eq!(environment.get("GIT_OPTIONAL_LOCKS").unwrap(), "0");
        assert_eq!(environment.get("GIT_PAGER").unwrap(), "cat");
        assert_eq!(environment.get("GIT_EDITOR").unwrap(), ":");
        assert_eq!(environment.get("LC_ALL").unwrap(), "C");
    }

    #[test]
    fn keeps_a_sequence_editor_the_backend_selected() {
        let inherited = Environment::from_pairs([("GIT_SEQUENCE_EDITOR", "vim")]);
        let overrides = pairs(&[("GIT_SEQUENCE_EDITOR", "/app/editor")]);
        let environment = controlled_environment(&inherited, &overrides, AuthPolicy::Silent);
        assert_eq!(environment.get("GIT_SEQUENCE_EDITOR").unwrap(), "/app/editor");
    }

    #[test]
    fn silent_authentication_masks_every_prompting_route() {
        let inherited = Environment::from_pairs([("SSH_ASKPASS", "/usr/bin/askpass")]);
        let environment = controlled_environment(&inherited, &[], AuthPolicy::Silent);
        assert_eq!(environment.get("GIT_ASKPASS").unwrap(), "false");
        assert_eq!(environment.get("SSH_ASKPASS").unwrap(), "false");
        assert_eq!(environment.get("SSH_ASKPASS_REQUIRE").unwrap(), "never");
        assert_eq!(environment.get("GIT_CONFIG_KEY_0").unwrap(), "credential.interactive");
    }

    #[test]
    fn later_values_replace_earlier_ones() {
        let mut environment = Environment::from_pairs([("NAME", "one")]);
        environment.set("NAME", "two");
        assert_eq!(environment.get("NAME").unwrap(), "two");
        assert_eq!(environment.iter().count(), 1);
    }
}
