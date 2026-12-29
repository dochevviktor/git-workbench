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

/// The folder beside the application in which the Windows installer puts its own copy of Git.
const BUNDLED_GIT: &str = "mingit";

/// The Git for Windows installations to try, in order, when Git is not on `PATH`.
///
/// Git for Windows is the MinGW-w64/MSYS2 distribution that also provides a shell and OpenSSH, which
/// hooks and SSH remotes rely on. Its installer can leave it off `PATH`, so the standard locations
/// are checked first. The last one is the copy that comes with the application (MinGit, the edition
/// made for applications to bundle): with it Git works on a system that has none. Other platforms
/// have no such locations.
pub fn windows_git_directories(
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
    application: Option<&Path>,
) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    git_directories(variable, application)
}

fn git_directories(variable: impl Fn(&str) -> Option<std::ffi::OsString>, application: Option<&Path>) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for name in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = variable(name) {
            directories.push(PathBuf::from(root).join("Git"));
        }
    }
    if let Some(root) = variable("LOCALAPPDATA") {
        directories.push(PathBuf::from(root).join("Programs").join("Git"));
    }
    directories.dedup();
    if let Some(folder) = application.and_then(Path::parent) {
        directories.push(folder.join(BUNDLED_GIT));
    }
    directories
}

/// The Git program of each of [`windows_git_directories`], for this process.
pub fn windows_git_locations() -> Vec<PathBuf> {
    let application = std::env::current_exe().ok();
    windows_git_directories(|name| std::env::var_os(name), application.as_deref())
        .into_iter()
        .map(|directory| directory.join("cmd").join("git.exe"))
        .collect()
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
    fn git_for_windows_is_looked_for_in_its_installations_and_then_beside_the_application() {
        let folder = |parts: &[&str]| parts.iter().collect::<PathBuf>();
        let application = folder(&["apps", "Git Workbench", "git-workbench.exe"]);
        let variable = |name: &str| match name {
            // A 64-bit process sees the same folder under both names.
            "ProgramW6432" | "ProgramFiles" => Some("programs".into()),
            "ProgramFiles(x86)" => Some("programs-x86".into()),
            "LOCALAPPDATA" => Some("local".into()),
            _ => None,
        };
        assert_eq!(
            git_directories(variable, Some(&application)),
            [
                folder(&["programs", "Git"]),
                folder(&["programs-x86", "Git"]),
                folder(&["local", "Programs", "Git"]),
                folder(&["apps", "Git Workbench", "mingit"]),
            ]
        );
        assert_eq!(git_directories(|_| None, None), Vec::<PathBuf>::new());
        if !cfg!(windows) {
            assert_eq!(
                windows_git_directories(variable, Some(&application)),
                Vec::<PathBuf>::new()
            );
            assert_eq!(windows_git_locations(), Vec::<PathBuf>::new());
        }
    }
}
