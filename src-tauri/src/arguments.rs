//! The command line of an ordinary launch.
//!
//! Two things are read from it: where the profile lives, and which repositories to open. Which
//! arguments are repository paths is decided by the core crate's `stores::launch_paths`, the port
//! of the Electron shell's `launch-paths.ts`; this module only adapts it to the two places a
//! command line comes from: this process, and a second launch that handed its own over.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use git_workbench_core::stores::launch_paths;

/// At most this many repositories are queued by one launch request, as in the Electron shell's
/// `main.ts`. The core rule applies the same limit to one command line.
pub const MAX_LAUNCH_PATHS: usize = 20;

/// What a launch asks of the shell itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    /// `--user-data-dir=<path>`: the profile directory to use instead of the default one.
    pub user_data_dir: Option<PathBuf>,
    /// `--enable-logging`: write the web view's console to standard output, where supported.
    pub log_console: bool,
}

/// Reads the shell's own switches. Everything after `--` is positional and never a switch.
pub fn launch_options(argv: &[OsString], cwd: &Path) -> LaunchOptions {
    let mut options = LaunchOptions::default();
    let mut index = 1;
    while index < argv.len() {
        let argument = &argv[index];
        index += 1;
        if argument == "--" {
            break;
        }
        if argument == "--enable-logging" || switch_value(argument, "--enable-logging").is_some() {
            options.log_console = true;
        } else if let Some(value) = switch_value(argument, "--user-data-dir") {
            options.user_data_dir = profile_path(&value, cwd);
        } else if argument == "--user-data-dir" {
            // The separate form: the value is the next argument unless that is another switch.
            if let Some(value) = argv.get(index).filter(|next| !next.to_string_lossy().starts_with('-')) {
                options.user_data_dir = profile_path(value, cwd);
                index += 1;
            }
        }
    }
    options
}

fn profile_path(value: &OsStr, cwd: &Path) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    Some(resolve(cwd, Path::new(value))).filter(|path| path.is_absolute())
}

/// The value of `--switch=value`, kept as the operating system passed it.
fn switch_value(argument: &OsStr, switch: &str) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let rest = argument.as_bytes().strip_prefix(switch.as_bytes())?;
        rest.strip_prefix(b"=")
            .map(|value| OsStr::from_bytes(value).to_os_string())
    }
    #[cfg(not(unix))]
    {
        argument
            .to_str()?
            .strip_prefix(switch)?
            .strip_prefix('=')
            .map(OsString::from)
    }
}

/// The repository paths a command line names, resolved against the directory it was started in.
///
/// `argv[0]` is the executable. The binary is never started as a runtime's default application, so
/// the first positional argument is already a path.
pub fn repository_paths<A: AsRef<str>>(argv: &[A], cwd: &str) -> Vec<PathBuf> {
    launch_paths::repository_paths_from_arguments(argv, cwd, false)
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// This process's own repository paths. Arguments that are not Unicode are read the way Node read
/// them, with replacement characters, so they keep their place among switches and their values.
pub fn own_repository_paths(argv: &[OsString], cwd: &Path) -> Vec<PathBuf> {
    let argv: Vec<String> = argv
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    repository_paths(&argv, &cwd.to_string_lossy())
}

/// Joins `path` onto `cwd` and removes `.` and `..` without touching the filesystem, like Node's
/// `path.resolve`. An absolute `path` replaces `cwd`.
pub fn resolve(cwd: &Path, path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in cwd.join(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(resolved.components().next_back(), Some(Component::Normal(_))) {
                    resolved.pop();
                }
            }
            Component::Normal(part) => resolved.push(part),
        }
    }
    resolved
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn os_argv(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn repository_paths_follow_the_core_rule_without_a_default_application() {
        // The first positional argument is a path, not an application to skip.
        assert_eq!(
            repository_paths(&["app", "one", "/abs/two", "./three/../four/"], "/work"),
            [
                PathBuf::from("/work/one"),
                PathBuf::from("/abs/two"),
                PathBuf::from("/work/four")
            ]
        );
        // The form the end-to-end tests use: switches and their values are never paths.
        assert_eq!(
            repository_paths(
                &[
                    "app",
                    "--user-data-dir=/tmp/profile",
                    "--enable-logging",
                    "repo",
                    "https://example.com/repo.git"
                ],
                "/work"
            ),
            [PathBuf::from("/work/repo")]
        );
        let many: Vec<String> = std::iter::once("app".to_owned())
            .chain((0..30).map(|index| format!("repo-{index}")))
            .collect();
        assert_eq!(repository_paths(&many, "/work").len(), MAX_LAUNCH_PATHS);
    }

    #[test]
    fn this_process_reads_its_own_arguments_the_same_way() {
        use std::os::unix::ffi::OsStringExt;
        let argv = [
            OsString::from("app"),
            OsString::from("--user-data-dir"),
            OsString::from_vec(b"/tmp/\xff-profile".to_vec()),
            OsString::from("repo"),
        ];
        // The value of the profile switch stays a value although it is not Unicode.
        assert_eq!(
            own_repository_paths(&argv, Path::new("/work")),
            [PathBuf::from("/work/repo")]
        );
    }

    #[test]
    fn the_profile_switch_is_read_in_both_forms() {
        let cwd = Path::new("/work");
        assert_eq!(launch_options(&os_argv(&["app"]), cwd), LaunchOptions::default());
        assert_eq!(
            launch_options(&os_argv(&["app", "--user-data-dir=/tmp/profile", "repo"]), cwd).user_data_dir,
            Some(PathBuf::from("/tmp/profile"))
        );
        assert_eq!(
            launch_options(&os_argv(&["app", "--user-data-dir", "profiles/../test"]), cwd).user_data_dir,
            Some(PathBuf::from("/work/test"))
        );
        // The last one wins, as with Chromium switches.
        assert_eq!(
            launch_options(&os_argv(&["app", "--user-data-dir=/a", "--user-data-dir=/b"]), cwd).user_data_dir,
            Some(PathBuf::from("/b"))
        );
        // Not a profile: an empty value, a missing value, a different switch, or after `--`.
        for launch in [
            os_argv(&["app", "--user-data-dir="]),
            os_argv(&["app", "--user-data-dir"]),
            os_argv(&["app", "--user-data-dir", "--disable-gpu"]),
            os_argv(&["app", "--user-data-directory=/tmp/profile"]),
            os_argv(&["app", "--", "--user-data-dir=/tmp/profile"]),
        ] {
            assert_eq!(launch_options(&launch, cwd).user_data_dir, None, "{launch:?}");
        }
    }

    #[test]
    fn a_profile_path_that_is_not_unicode_is_kept_as_it_is() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let argument = OsString::from_vec(b"--user-data-dir=/tmp/\xff-profile".to_vec());
        let options = launch_options(&[OsString::from("app"), argument], Path::new("/work"));
        assert_eq!(
            options.user_data_dir.unwrap().as_os_str().as_bytes(),
            b"/tmp/\xff-profile"
        );
    }

    #[test]
    fn console_logging_is_requested_by_the_chromium_switch() {
        let cwd = Path::new("/work");
        assert!(launch_options(&os_argv(&["app", "--enable-logging"]), cwd).log_console);
        assert!(launch_options(&os_argv(&["app", "--enable-logging=stderr"]), cwd).log_console);
        assert!(!launch_options(&os_argv(&["app", "--", "--enable-logging"]), cwd).log_console);
        assert!(!launch_options(&os_argv(&["app", "--enable-logging-extra"]), cwd).log_console);
    }

    #[test]
    fn profile_paths_are_resolved_without_touching_the_filesystem() {
        assert_eq!(
            resolve(Path::new("/work"), Path::new("a/./b/../c/")),
            PathBuf::from("/work/a/c")
        );
        assert_eq!(resolve(Path::new("/work"), Path::new("/abs")), PathBuf::from("/abs"));
        assert_eq!(resolve(Path::new("/work"), Path::new("../../..")), PathBuf::from("/"));
        assert!(!resolve(Path::new("relative"), Path::new("profile")).is_absolute());
    }
}
