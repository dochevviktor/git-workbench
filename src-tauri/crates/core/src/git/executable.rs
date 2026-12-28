//! Finding the Git executable without asking a shell to interpret anything.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::process::{canonicalize, program_invocation};

async fn is_executable(candidate: &Path) -> bool {
    let Ok(details) = tokio::fs::metadata(candidate).await else {
        return false;
    };
    if !details.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        let path = candidate.to_owned();
        let executable =
            tokio::task::spawn_blocking(move || rustix::fs::access(&path, rustix::fs::Access::EXEC_OK).is_ok())
                .await
                .unwrap_or(false);
        if !executable {
            return false;
        }
    }
    if cfg!(windows) {
        // Only something this process can start directly counts: a native executable or a Node CLI.
        return match candidate.to_str() {
            Some(path) => program_invocation(path, &[]).await.is_ok(),
            None => false,
        };
    }
    true
}

fn looks_like_path(requested: &str) -> bool {
    Path::new(requested).is_absolute() || requested.contains('/') || (cfg!(windows) && requested.contains('\\'))
}

/// Resolves the configured Git executable to a canonical path.
///
/// A value with a separator is a path, relative to the current directory when it is not absolute.
/// A bare name is searched in `search_path` (the `PATH` value). Nothing is found by running a
/// shell, and the repository directory is never searched.
pub async fn resolve_git_executable(requested: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    if requested.is_empty() || requested.contains('\0') {
        return None;
    }
    if looks_like_path(requested) {
        let path = Path::new(requested);
        let candidate = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        return if is_executable(&candidate).await {
            canonicalize(&candidate).await.ok()
        } else {
            None
        };
    }
    let lower = requested.to_ascii_lowercase();
    let extensions: &[&str] = if !cfg!(windows) || lower.ends_with(".exe") || lower.ends_with(".com") {
        &[""]
    } else {
        &[".exe", ".com"]
    };
    for directory in search_path.map(std::env::split_paths).into_iter().flatten() {
        let base = if directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            directory
        };
        for extension in extensions {
            let candidate = base.join(format!("{requested}{extension}"));
            if is_executable(&candidate).await {
                if let Ok(resolved) = canonicalize(&candidate).await {
                    return Some(resolved);
                }
            }
        }
    }
    None
}

/// Where Git for Windows installs itself when it is not on `PATH`.
///
/// Git for Windows is the MinGW-w64/MSYS2 distribution that also provides Bash, OpenSSH and GnuPG,
/// which hooks, SSH remotes and signing rely on. The installer can leave it off `PATH`, so the
/// standard locations are checked as a fallback. Other platforms have no such locations.
pub fn windows_git_locations(variable: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut locations = Vec::new();
    for name in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = variable(name) {
            locations.push(PathBuf::from(root).join("Git").join("cmd").join("git.exe"));
        }
    }
    if let Some(root) = variable("LOCALAPPDATA") {
        locations.push(
            PathBuf::from(root)
                .join("Programs")
                .join("Git")
                .join("cmd")
                .join("git.exe"),
        );
    }
    locations.dedup();
    locations
}

/// Tries `requested` first, then each fallback location in order.
///
/// Fallbacks are used only for the default name `git`: a user who selected a specific executable
/// gets that one or an explicit "missing" state, never a silent substitute.
pub async fn resolve_git_executable_with_fallbacks(
    requested: &str,
    search_path: Option<&OsStr>,
    fallbacks: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(found) = resolve_git_executable(requested, search_path).await {
        return Some(found);
    }
    if requested != "git" {
        return None;
    }
    for candidate in fallbacks {
        if is_executable(candidate).await {
            if let Ok(resolved) = canonicalize(candidate).await {
                return Some(resolved);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable_file(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        });
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn resolves_a_bare_name_through_the_search_path() {
        let directory = tempfile::tempdir().unwrap();
        let program = executable_file(directory.path(), "git");
        let found = resolve_git_executable("git", Some(directory.path().as_os_str())).await;
        assert_eq!(found, Some(canonicalize(&program).await.unwrap()));
        assert_eq!(resolve_git_executable("git", Some(OsStr::new(""))).await, None);
        assert_eq!(resolve_git_executable("git", None).await, None);
    }

    #[tokio::test]
    async fn resolves_an_explicit_path_and_rejects_directories() {
        let directory = tempfile::tempdir().unwrap();
        let program = executable_file(directory.path(), "custom-git");
        let found = resolve_git_executable(program.to_str().unwrap(), None).await;
        assert_eq!(found, Some(canonicalize(&program).await.unwrap()));
        assert_eq!(
            resolve_git_executable(directory.path().to_str().unwrap(), None).await,
            None
        );
        assert_eq!(resolve_git_executable("", None).await, None);
    }

    #[tokio::test]
    async fn fallbacks_apply_only_to_the_default_name() {
        let directory = tempfile::tempdir().unwrap();
        let program = executable_file(directory.path(), "git");
        let fallbacks = vec![directory.path().join("missing"), program.clone()];
        let found = resolve_git_executable_with_fallbacks("git", None, &fallbacks).await;
        assert_eq!(found, Some(canonicalize(&program).await.unwrap()));
        assert_eq!(
            resolve_git_executable_with_fallbacks("other-git", None, &fallbacks).await,
            None
        );
    }

    #[test]
    fn only_windows_has_install_locations() {
        let locations = windows_git_locations(|name| Some(std::ffi::OsString::from(format!("C:\\{name}"))));
        assert_eq!(locations.is_empty(), !cfg!(windows));
    }
}
