//! Where the application keeps its state.
//!
//! The profile is the directory the Electron build used, so an existing installation keeps its
//! repositories, settings and window positions: `<configuration directory>/Git Workbench`.
//! `--user-data-dir=<path>` replaces it, and then nothing the run stores, the web view's own data
//! included, is written anywhere else.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::arguments::resolve;

/// The profile directory's name under the configuration directory. It is the Electron
/// application name, with its space.
pub const PROFILE_DIRECTORY_NAME: &str = "Git Workbench";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Linux
        }
    }

    /// `process.platform` as the contract's `appInfoSchema` names it.
    pub const fn contract_name(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::MacOs => "darwin",
            Platform::Windows => "win32",
        }
    }
}

/// The per-user configuration directory, as Electron's `app.getPath('appData')` resolves it:
/// `$XDG_CONFIG_HOME` or `~/.config` on Linux, `~/Library/Application Support` on macOS and
/// `%APPDATA%` on Windows.
pub fn config_directory(platform: Platform, variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| {
        variable(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    match platform {
        Platform::Linux => absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|home| home.join(".config"))),
        Platform::MacOs => absolute("HOME").map(|home| home.join("Library").join("Application Support")),
        Platform::Windows => {
            absolute("APPDATA").or_else(|| absolute("USERPROFILE").map(|home| home.join("AppData").join("Roaming")))
        }
    }
}

/// The directory that holds every file of one profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    directory: PathBuf,
    /// Whether `--user-data-dir` chose a directory other than the default one.
    overridden: bool,
}

impl Profile {
    /// `user_data_dir` is the value of `--user-data-dir`, if given. `None` is returned when no
    /// profile directory can be determined, which stops the launch.
    pub fn resolve(
        user_data_dir: Option<&Path>,
        cwd: &Path,
        platform: Platform,
        variable: impl Fn(&str) -> Option<OsString>,
    ) -> Option<Self> {
        let default = config_directory(platform, variable).map(|directory| directory.join(PROFILE_DIRECTORY_NAME));
        let chosen = user_data_dir
            .map(|path| resolve(cwd, path))
            .filter(|path| path.is_absolute());
        match chosen {
            Some(directory) => {
                let overridden = default.as_ref() != Some(&directory);
                Some(Self { directory, overridden })
            }
            // A value that cannot be resolved must not silently select the user's real profile.
            None if user_data_dir.is_some() => None,
            None => default.map(|directory| Self {
                directory,
                overridden: false,
            }),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[cfg(all(test, unix))]
    pub fn is_overridden(&self) -> bool {
        self.overridden
    }

    /// Where the web view keeps local storage, caches and the rest of its own data.
    pub fn webview_data_directory(&self) -> PathBuf {
        self.directory.join("webview")
    }

    /// The identity under which one running instance is found by a second launch.
    ///
    /// The default profile uses the application identifier. Another profile gets its own identity,
    /// derived from its path, so a test run or a second profile neither joins nor disturbs the
    /// instance that owns the user's real one, as with Electron's per-profile lock.
    pub fn instance_identifier(&self, application_identifier: &str) -> String {
        if !self.overridden {
            return application_identifier.to_owned();
        }
        format!(
            "{application_identifier}.p{:016x}",
            fnv1a(self.identity().as_encoded_bytes(), 0)
        )
    }

    /// Sixteen bytes that name this profile's web view data store on platforms that isolate
    /// browsing data by identifier instead of by directory. `None` for the default profile.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn webview_profile_identifier(&self) -> Option<[u8; 16]> {
        if !self.overridden {
            return None;
        }
        let identity = self.identity();
        let bytes = identity.as_encoded_bytes();
        let mut identifier = [0_u8; 16];
        identifier[..8].copy_from_slice(&fnv1a(bytes, 0).to_be_bytes());
        identifier[8..].copy_from_slice(&fnv1a(bytes, 1).to_be_bytes());
        Some(identifier)
    }

    /// The directory as the filesystem names it once it exists, so two spellings of one profile
    /// share an identity.
    fn identity(&self) -> OsString {
        std::fs::canonicalize(&self.directory)
            .unwrap_or_else(|_| self.directory.clone())
            .into_os_string()
    }
}

/// 64-bit FNV-1a. Unlike the standard library's hasher its result never changes between builds,
/// which the single-instance identity depends on.
fn fnv1a(bytes: &[u8], seed: u8) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in std::iter::once(&seed).chain(bytes) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn environment(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn the_configuration_directory_follows_each_platform() {
        assert_eq!(
            config_directory(Platform::Linux, environment(&[("HOME", "/home/user")])),
            Some(PathBuf::from("/home/user/.config"))
        );
        assert_eq!(
            config_directory(
                Platform::Linux,
                environment(&[("HOME", "/home/user"), ("XDG_CONFIG_HOME", "/data/config")])
            ),
            Some(PathBuf::from("/data/config"))
        );
        // An empty or relative XDG value is not a directory to use.
        for unusable in [
            &[("HOME", "/home/user"), ("XDG_CONFIG_HOME", "")],
            &[("HOME", "/home/user"), ("XDG_CONFIG_HOME", "config")],
        ] {
            assert_eq!(
                config_directory(Platform::Linux, environment(unusable)),
                Some(PathBuf::from("/home/user/.config"))
            );
        }
        assert_eq!(
            config_directory(Platform::MacOs, environment(&[("HOME", "/Users/user")])),
            Some(PathBuf::from("/Users/user/Library/Application Support"))
        );
        assert_eq!(config_directory(Platform::Linux, environment(&[])), None);
        assert_eq!(config_directory(Platform::MacOs, environment(&[])), None);
        assert_eq!(config_directory(Platform::Windows, environment(&[])), None);
    }

    #[test]
    fn the_default_profile_is_the_electron_one() {
        let profile = Profile::resolve(
            None,
            Path::new("/work"),
            Platform::Linux,
            environment(&[("HOME", "/home/user")]),
        )
        .unwrap();
        assert_eq!(profile.directory(), Path::new("/home/user/.config/Git Workbench"));
        assert!(!profile.is_overridden());
        assert_eq!(
            profile.webview_data_directory(),
            Path::new("/home/user/.config/Git Workbench/webview")
        );
        assert_eq!(
            profile.instance_identifier("dev.gitworkbench.desktop"),
            "dev.gitworkbench.desktop"
        );
        assert_eq!(profile.webview_profile_identifier(), None);
    }

    #[test]
    fn the_switch_replaces_the_profile_and_everything_under_it() {
        let home = environment(&[("HOME", "/home/user")]);
        let profile = Profile::resolve(
            Some(Path::new("/tmp/profile-a")),
            Path::new("/work"),
            Platform::Linux,
            &home,
        )
        .unwrap();
        assert_eq!(profile.directory(), Path::new("/tmp/profile-a"));
        assert!(profile.is_overridden());
        assert_eq!(profile.webview_data_directory(), Path::new("/tmp/profile-a/webview"));

        // Relative to the launch directory, as a shell would pass it.
        let relative = Profile::resolve(
            Some(Path::new("profiles/b")),
            Path::new("/work"),
            Platform::Linux,
            &home,
        );
        assert_eq!(relative.unwrap().directory(), Path::new("/work/profiles/b"));

        // Works without any configuration directory, and never falls back to the real profile.
        let lone = Profile::resolve(
            Some(Path::new("/tmp/profile-a")),
            Path::new("/work"),
            Platform::Linux,
            environment(&[]),
        );
        assert_eq!(lone.unwrap().directory(), Path::new("/tmp/profile-a"));
        assert_eq!(
            Profile::resolve(
                Some(Path::new("profile")),
                Path::new("relative"),
                Platform::Linux,
                &home
            ),
            None
        );
        assert_eq!(
            Profile::resolve(None, Path::new("/work"), Platform::Linux, environment(&[])),
            None
        );
    }

    #[test]
    fn naming_the_default_directory_is_not_an_override() {
        let profile = Profile::resolve(
            Some(Path::new("/home/user/.config/Git Workbench/")),
            Path::new("/work"),
            Platform::Linux,
            environment(&[("HOME", "/home/user")]),
        )
        .unwrap();
        assert!(!profile.is_overridden());
    }

    #[test]
    fn another_profile_has_its_own_stable_instance_identity() {
        let home = environment(&[("HOME", "/home/user")]);
        let profile =
            |path: &str| Profile::resolve(Some(Path::new(path)), Path::new("/work"), Platform::Linux, &home).unwrap();
        let first = profile("/nonexistent/profile-a").instance_identifier("dev.gitworkbench.desktop");
        let again = profile("/nonexistent/profile-a").instance_identifier("dev.gitworkbench.desktop");
        let other = profile("/nonexistent/profile-b").instance_identifier("dev.gitworkbench.desktop");
        assert_eq!(first, again);
        assert_ne!(first, other);
        // A fixed value, computed independently as 64-bit FNV-1a over a zero byte and the path:
        // the identity must not change from one build to the next.
        assert_eq!(first, "dev.gitworkbench.desktop.p84076f306cecbe2b");
        // The suffix is one D-Bus name element: it starts with a letter and has no separator.
        let suffix = first.strip_prefix("dev.gitworkbench.desktop.").unwrap();
        assert!(suffix.starts_with('p') && suffix.len() == 17 && suffix.chars().all(|c| c.is_ascii_alphanumeric()));

        let store = profile("/nonexistent/profile-a").webview_profile_identifier().unwrap();
        assert_eq!(
            store,
            profile("/nonexistent/profile-a").webview_profile_identifier().unwrap()
        );
        assert_ne!(
            store,
            profile("/nonexistent/profile-b").webview_profile_identifier().unwrap()
        );
        assert_ne!(store[..8], store[8..]);
    }

    #[test]
    fn two_spellings_of_an_existing_directory_are_one_profile() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("real")).unwrap();
        std::os::unix::fs::symlink(directory.path().join("real"), directory.path().join("link")).unwrap();
        let home = environment(&[("HOME", "/home/user")]);
        let identity = |name: &str| {
            Profile::resolve(
                Some(&directory.path().join(name)),
                Path::new("/work"),
                Platform::Linux,
                &home,
            )
            .unwrap()
            .instance_identifier("app")
        };
        assert_eq!(identity("real"), identity("link"));
    }
}
