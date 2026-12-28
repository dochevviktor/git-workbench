//! What the installed Git can do.

use serde::Serialize;

/// Conservative supported baseline, exercised with the disposable-repository test matrix.
pub const MINIMUM_GIT_VERSION: &str = "2.43.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCapabilities {
    pub supported: bool,
    pub porcelain_v2: bool,
    pub pathspec_from_file: bool,
    pub rebase_update_refs: bool,
}

/// Derives capabilities from a version such as `2.55.0` or `2.47.1.windows.2`.
pub fn git_capabilities(version: &str) -> GitCapabilities {
    let parts = parse_version(version);
    let at_least = |major: u64, minor: u64| match parts {
        Some((actual_major, actual_minor, _)) => {
            actual_major > major || (actual_major == major && actual_minor >= minor)
        }
        None => false,
    };
    GitCapabilities {
        supported: at_least(2, 43),
        porcelain_v2: at_least(2, 11),
        pathspec_from_file: at_least(2, 25),
        rebase_update_refs: at_least(2, 38),
    }
}

fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut numbers = version.splitn(3, '.');
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next()?.parse().ok()?;
    let rest = numbers.next()?;
    let end = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    // Only a `.` or `-` suffix is a version qualifier; anything else is not a Git version.
    if !matches!(rest[end..].chars().next(), None | Some('.') | Some('-')) {
        return None;
    }
    Some((major, minor, rest[..end].parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_the_minimum_version() {
        assert!(git_capabilities("2.43.0").supported);
        assert!(git_capabilities("2.55.0").supported);
        assert!(git_capabilities("3.0.0").supported);
        assert!(!git_capabilities("2.42.9").supported);
        assert!(git_capabilities("2.42.9").rebase_update_refs);
        assert!(!git_capabilities("2.37.0").rebase_update_refs);
    }

    #[test]
    fn accepts_vendor_suffixes_and_rejects_noise() {
        assert!(git_capabilities("2.47.1.windows.2").supported);
        assert!(git_capabilities("2.50.1-rc0").supported);
        for version in ["", "2", "2.43", "2.43.x", "2.43.0beta", "git 2.43.0"] {
            assert!(!git_capabilities(version).supported, "{version:?} is not a version");
        }
    }
}
