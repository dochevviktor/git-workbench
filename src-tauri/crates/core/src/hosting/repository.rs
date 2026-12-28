//! Web addresses for opening a pull request from a repository's remote URL.
//!
//! Only known hosting web destinations are produced; repository URLs never become arbitrary
//! browser URLs. A remote on one of the public services maps onto that service's fixed address. A
//! remote on any other host maps onto a web address only when a connected account registered that
//! server, so a custom origin always comes from a verified account and never from the remote.

use url::Url;

use crate::ipc::validate::is_ecmascript_whitespace;
use crate::text::utf16_len;

use super::account_store::HostingAccount;
use super::github_provider::{is_hosted_repository_name, HostingProviderId};
use super::http::encode_uri_component;

/// The host and path of an scp-like remote, `[user@]host:path`.
///
/// The user may not contain `@`, `/` or white space, the host may not contain `/`, `:` or white
/// space, and the path is everything after the first colon that follows the host: at least one
/// character and no line break.
fn scp_like(remote: &str) -> Option<(&str, &str)> {
    let excluded = |character: char| character == '/' || is_ecmascript_whitespace(character);
    let host_and_path = |start: usize| -> Option<(&str, &str)> {
        let rest = &remote[start..];
        let end = rest.find(|character: char| character == ':' || excluded(character))?;
        if end == 0 || !rest[end..].starts_with(':') {
            return None;
        }
        let path = &rest[end + 1..];
        let single_line = !path.contains(['\n', '\r', '\u{2028}', '\u{2029}']);
        (!path.is_empty() && single_line).then_some((&rest[..end], path))
    };
    if let Some(at) = remote.find('@') {
        let user = &remote[..at];
        if !user.is_empty() && !user.contains(excluded) {
            if let Some(found) = host_and_path(at + 1) {
                return Some(found);
            }
        }
    }
    // Without a user the host itself may contain `@`.
    host_and_path(0)
}

/// A remote as a URL: an scp-like remote becomes `ssh://host/path`, anything else is parsed as
/// it is.
fn parse_remote(remote: &str) -> Option<Url> {
    match scp_like(remote) {
        Some((host, path)) if !remote.contains("://") => Url::parse(&format!("ssh://{host}/{path}")).ok(),
        _ => Url::parse(remote).ok(),
    }
}

/// Whether the URL has a non-empty query (`?` alone is none).
fn has_query(url: &Url) -> bool {
    url.query().is_some_and(|query| !query.is_empty())
}

/// Whether the URL has a non-empty fragment (`#` alone is none).
fn has_fragment(url: &Url) -> bool {
    url.fragment().is_some_and(|fragment| !fragment.is_empty())
}

/// `decodeURIComponent`: every `%XX` is decoded and the result must be UTF-8. `None` for a
/// malformed escape or a byte sequence that is not UTF-8.
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let digits = bytes.get(index + 1..index + 3)?;
            let high = char::from(digits[0]).to_digit(16)?;
            let low = char::from(digits[1]).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The canonical form of `address` with one query parameter added.
fn with_query(address: &str, name: &str, value: &str) -> Option<String> {
    let mut url = Url::parse(address).ok()?;
    url.query_pairs_mut().append_pair(name, value);
    Some(url.into())
}

/// The canonical form of `address`.
fn canonical(address: &str) -> Option<String> {
    Url::parse(address).ok().map(Into::into)
}

/// A path without one trailing slash: the root is the empty prefix.
fn without_trailing_slash(path: &str) -> &str {
    path.strip_suffix('/').unwrap_or(path)
}

/// `[A-Za-z0-9-]+.visualstudio.com`, compared as written.
fn is_visual_studio_host(host: &str) -> bool {
    host.strip_suffix(".visualstudio.com").is_some_and(|account| {
        !account.is_empty() && account.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// The page that opens a pull request for `branch` on GitHub, GitLab, Bitbucket or Azure DevOps,
/// when `remote_url` names a repository on one of them. `None` for every other remote.
///
/// A remote with a port, a query, a fragment or an encoded separator or dot in its path is
/// refused.
pub fn pull_request_url(remote_url: &str, branch: &str) -> Option<String> {
    let parsed = parse_remote(remote_url)?;
    if !matches!(parsed.scheme(), "https" | "http" | "ssh") {
        return None;
    }
    let path = parsed.path();
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let disguised = parts.iter().any(|part| {
        let part = part.to_ascii_lowercase();
        part.contains("%2f") || part.contains("%5c") || part.contains("%2e")
    });
    if disguised || parsed.port().is_some() || has_query(&parsed) || has_fragment(&parsed) {
        return None;
    }
    let path = parts
        .iter()
        .map(|part| decode_uri_component(part).map(|part| encode_uri_component(&part)))
        .collect::<Option<Vec<_>>>()?
        .join("/");
    let host = parsed.host_str().unwrap_or("");
    match host.to_lowercase().as_str() {
        "github.com" => {
            if parts.len() != 2 {
                return None;
            }
            with_query(
                &format!("https://github.com/{path}/compare/{}", encode_uri_component(branch)),
                "expand",
                "1",
            )
        }
        "gitlab.com" => {
            if parts.len() < 2 {
                return None;
            }
            with_query(
                &format!("https://gitlab.com/{path}/-/merge_requests/new"),
                "merge_request[source_branch]",
                branch,
            )
        }
        "bitbucket.org" => {
            if parts.len() != 2 {
                return None;
            }
            with_query(
                &format!("https://bitbucket.org/{path}/pull-requests/new"),
                "source",
                branch,
            )
        }
        "dev.azure.com" => {
            if parts.len() != 4 || parts[2] != "_git" {
                return None;
            }
            with_query(
                &format!("https://dev.azure.com/{path}/pullrequestcreate"),
                "sourceRef",
                branch,
            )
        }
        "ssh.dev.azure.com" => {
            if parts.len() != 4 || parts[0] != "v3" {
                return None;
            }
            with_query(
                &format!(
                    "https://dev.azure.com/{}/{}/_git/{}/pullrequestcreate",
                    encode_uri_component(parts[1]),
                    encode_uri_component(parts[2]),
                    encode_uri_component(parts[3])
                ),
                "sourceRef",
                branch,
            )
        }
        _ => {
            if is_visual_studio_host(host) && parts.len() == 3 && parts[1] == "_git" {
                return with_query(&format!("https://{host}/{path}/pullrequestcreate"), "sourceRef", branch);
            }
            None
        }
    }
}

/// [`pull_request_url`], and for a remote on another host the pull-request page of the connected
/// self-hosted account that serves it.
///
/// Custom web origins come only from verified account registrations. An HTTPS remote must lie
/// below the registered server address; an SSH remote is matched by host name and only when a
/// single registration has that host.
pub fn configured_pull_request_url(remote: &str, branch: &str, accounts: &[HostingAccount]) -> Option<String> {
    if let Some(url) = pull_request_url(remote, branch) {
        return Some(url);
    }
    let target = parse_remote(remote)?;
    let https = match target.scheme() {
        "https" => true,
        "ssh" => false,
        _ => return None,
    };
    if has_query(&target) || has_fragment(&target) || target.path().contains(['%', '\\']) {
        return None;
    }
    let mut distinct: Vec<(&HostingAccount, &str, Url)> = Vec::new();
    for account in accounts {
        let Some(address) = account.server_url.as_deref().filter(|address| !address.is_empty()) else {
            continue;
        };
        if account.provider.is_cloud() {
            continue;
        }
        let Ok(server) = Url::parse(address) else {
            continue;
        };
        let matches = if https {
            target.origin().ascii_serialization() == server.origin().ascii_serialization()
                && target
                    .path()
                    .starts_with(&format!("{}/", without_trailing_slash(server.path())))
        } else {
            target.host_str().unwrap_or("") == server.host_str().unwrap_or("")
        };
        let known = distinct
            .iter()
            .any(|(other, other_address, _)| other.provider == account.provider && *other_address == address);
        if matches && !known {
            distinct.push((account, address, server));
        }
    }
    // The most specific registration first; registrations of equal length keep their order.
    distinct.sort_by_key(|(_, address, _)| std::cmp::Reverse(utf16_len(address)));
    if distinct.is_empty() || (!https && distinct.len() > 1) {
        return None;
    }
    let (account, base, server) = &distinct[0];
    let prefix = if https {
        without_trailing_slash(server.path())
    } else {
        ""
    };
    let rest = target.path().get(prefix.len() + 1..).unwrap_or("");
    let mut repository = rest.strip_suffix(".git").unwrap_or(rest);
    if account.provider == HostingProviderId::BitbucketServer && https {
        repository = repository.strip_prefix("scm/")?;
    }
    if !is_hosted_repository_name(repository) {
        return None;
    }
    if account.provider.is_gitlab() {
        return with_query(
            &format!("{base}/{repository}/-/merge_requests/new"),
            "merge_request[source_branch]",
            branch,
        );
    }
    if account.provider == HostingProviderId::BitbucketServer {
        let mut parts = repository.split('/');
        let (project, name) = (parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        return with_query(
            &format!("{base}/projects/{project}/repos/{name}/compare/commits"),
            "sourceBranch",
            &format!("refs/heads/{branch}"),
        );
    }
    if repository.split('/').count() != 2 {
        return None;
    }
    let address = format!("{base}/{repository}/compare/{}", encode_uri_component(branch));
    if account.provider == HostingProviderId::GitHubEnterprise {
        with_query(&address, "expand", "1")
    } else {
        canonical(&address)
    }
}

#[cfg(test)]
mod tests;
