use super::*;
use crate::hosting::account_store::HostingStorage;

fn account(id: &str, provider: HostingProviderId, server_url: &str) -> HostingAccount {
    HostingAccount {
        id: id.to_owned(),
        provider,
        server_url: Some(server_url.to_owned()),
        authentication: None,
        login: "example".to_owned(),
        storage: HostingStorage::Session,
        notifications_enabled: None,
    }
}

fn accounts() -> Vec<HostingAccount> {
    vec![
        account(
            "enterprise",
            HostingProviderId::GitHubEnterprise,
            "https://enterprise.example:8443",
        ),
        account("lab", HostingProviderId::GitLabServer, "https://lab.example/git"),
        account("gitea", HostingProviderId::Gitea, "https://tea.example"),
        account("bb", HostingProviderId::BitbucketServer, "https://bb.example/bitbucket"),
    ]
}

#[test]
fn creates_only_known_hosting_browser_urls_and_encodes_branch_names() {
    assert_eq!(
        pull_request_url("git@github.com:team/repo.git", "feature/a#b").as_deref(),
        Some("https://github.com/team/repo/compare/feature%2Fa%23b?expand=1")
    );
    assert!(pull_request_url("https://gitlab.com/team/sub/repo.git", "topic")
        .unwrap()
        .contains("/-/merge_requests/new?merge_request%5Bsource_branch%5D=topic"));
    assert_eq!(
        pull_request_url("git@bitbucket.org:team/repo.git", "topic").as_deref(),
        Some("https://bitbucket.org/team/repo/pull-requests/new?source=topic")
    );
    assert_eq!(
        pull_request_url("git@ssh.dev.azure.com:v3/team/project/repo", "topic").as_deref(),
        Some("https://dev.azure.com/team/project/_git/repo/pullrequestcreate?sourceRef=topic")
    );
    for url in [
        "file:///tmp/repo",
        "https://github.com.evil.test/team/repo",
        "javascript:alert(1)",
        "https://example.test/team/repo",
    ] {
        assert_eq!(pull_request_url(url, "topic"), None, "{url}");
    }
}

#[test]
fn uses_only_registered_https_server_origins_for_custom_pr_forms_and_includes_legacy_azure_urls() {
    let accounts = accounts();
    assert_eq!(
        configured_pull_request_url(
            "https://enterprise.example:8443/team/repo.git",
            "feature/a#b",
            &accounts
        )
        .as_deref(),
        Some("https://enterprise.example:8443/team/repo/compare/feature%2Fa%23b?expand=1")
    );
    assert_eq!(
        configured_pull_request_url("https://lab.example/git/group/subgroup/repo.git", "topic", &accounts).as_deref(),
        Some("https://lab.example/git/group/subgroup/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=topic")
    );
    assert_eq!(
        configured_pull_request_url("git@tea.example:team/repo.git", "topic", &accounts).as_deref(),
        Some("https://tea.example/team/repo/compare/topic")
    );
    assert_eq!(
        configured_pull_request_url("ssh://git@bb.example:7999/PROJECT/repo.git", "feature/a", &accounts).as_deref(),
        Some(
            "https://bb.example/bitbucket/projects/PROJECT/repos/repo/compare/commits?sourceBranch=refs%2Fheads%2Ffeature%2Fa"
        )
    );
    assert_eq!(
        pull_request_url("https://team.visualstudio.com/project/_git/repo", "feature/a").as_deref(),
        Some("https://team.visualstudio.com/project/_git/repo/pullrequestcreate?sourceRef=feature%2Fa")
    );
    for url in [
        "https://enterprise.example.evil.test/team/repo.git",
        "https://lab.example/outside/group/repo.git",
        "https://bb.example/bitbucketevil/scm/project/repo.git",
        "https://lab.example/git/team/%2e%2e/repo.git",
        "file:///tmp/repo",
        "https://unregistered.example/team/repo.git",
        "https://lab.example/git/team/repo.git?next=https://evil.test",
    ] {
        assert_eq!(configured_pull_request_url(url, "topic", &accounts), None, "{url}");
    }
}

#[test]
fn public_services_accept_only_their_own_repository_shapes() {
    // The number of path segments each service has.
    for remote in [
        "https://github.com/team",
        "https://github.com/team/sub/repo.git",
        "https://gitlab.com/team",
        "https://bitbucket.org/team/sub/repo",
        "https://dev.azure.com/team/project/repo",
        "https://dev.azure.com/team/project/_git/repo/extra",
        "git@ssh.dev.azure.com:v2/team/project/repo",
        "https://team.visualstudio.com/project/repo",
        "https://team.evil.visualstudio.com/project/_git/repo",
        "https://visualstudio.com/project/_git/repo",
    ] {
        assert_eq!(pull_request_url(remote, "topic"), None, "{remote}");
    }
    // A port, a query, a fragment and an encoded separator or dot are refused on every service.
    for remote in [
        "https://github.com:8443/team/repo.git",
        "ssh://git@github.com:22/team/repo.git",
        "https://github.com/team/repo.git?ref=main",
        "https://github.com/team/repo.git#readme",
        "https://github.com/team%2Fother/repo",
        "https://github.com/team%2fother/repo",
        "https://github.com/team/%2E%2E",
        "https://github.com/team/re%5Cpo",
        "https://github.com/team/%zz",
        "https://github.com/team/%ff%fe",
    ] {
        assert_eq!(pull_request_url(remote, "topic"), None, "{remote}");
    }
    // The default port is the same destination, and the scheme of the remote does not matter.
    for remote in [
        "https://github.com:443/team/repo.git",
        "http://github.com/team/repo",
        "ssh://git@github.com/team/repo.git",
        "ssh://git@GitHub.com/team/repo.git",
        "github.com:team/repo.git",
        "https://github.com/team/repo.git?",
    ] {
        assert_eq!(
            pull_request_url(remote, "topic").as_deref(),
            Some("https://github.com/team/repo/compare/topic?expand=1"),
            "{remote}"
        );
    }
    assert_eq!(
        pull_request_url("https://dev.azure.com/team/project/_git/repo", "feature/a b").as_deref(),
        Some("https://dev.azure.com/team/project/_git/repo/pullrequestcreate?sourceRef=feature%2Fa+b")
    );
    // A percent-encoded name is decoded once and encoded again; a dot-only branch cannot climb.
    assert_eq!(
        pull_request_url("https://github.com/te%61m/re%20po", "topic").as_deref(),
        Some("https://github.com/team/re%20po/compare/topic?expand=1")
    );
    assert_eq!(
        pull_request_url("https://github.com/team/repo", "..").as_deref(),
        Some("https://github.com/team/repo/?expand=1")
    );
}

#[test]
fn scp_like_remotes_follow_the_original_pattern() {
    assert_eq!(
        scp_like("git@github.com:team/repo.git"),
        Some(("github.com", "team/repo.git"))
    );
    assert_eq!(
        scp_like("github.com:team/repo.git"),
        Some(("github.com", "team/repo.git"))
    );
    // Without a valid user the host may contain the at sign.
    assert_eq!(scp_like("a/b@host:path"), None);
    assert_eq!(scp_like("@host:path"), Some(("@host", "path")));
    assert_eq!(scp_like("user@host@other:path"), Some(("host@other", "path")));
    assert_eq!(scp_like("user@ho st:path"), None);
    assert_eq!(scp_like("user@host:"), None);
    assert_eq!(scp_like("user@:path"), Some(("user@", "path")));
    assert_eq!(scp_like("host:first\nsecond"), None);
    assert_eq!(scp_like("host:a:b"), Some(("host", "a:b")));
    assert_eq!(scp_like("/local/path:with-colon"), None);
    assert_eq!(scp_like("no-colon"), None);
    // A URL is never rewritten, even though the pattern would match it.
    assert_eq!(
        parse_remote("https://github.com/team/repo").unwrap().as_str(),
        "https://github.com/team/repo"
    );
    assert_eq!(
        parse_remote("git@github.com:team/repo.git").unwrap().as_str(),
        "ssh://github.com/team/repo.git"
    );
    // A Windows path reads as an scp-like remote on a host that no service or account has.
    assert_eq!(pull_request_url("C:\\Users\\example\\repo", "topic"), None);
    assert_eq!(
        configured_pull_request_url("C:\\Users\\example\\repo", "topic", &accounts()),
        None
    );
}

#[test]
fn custom_servers_are_matched_by_origin_and_whole_path_segments() {
    let accounts = accounts();
    for remote in [
        // Another port, another scheme, a sibling path and a parent path.
        "https://enterprise.example/team/repo.git",
        "https://enterprise.example:8444/team/repo.git",
        "http://enterprise.example:8443/team/repo.git",
        "https://lab.example/gitlab/group/repo.git",
        "https://lab.example/git",
        "https://lab.example/git/",
        "https://lab.example/git/repo.git",
        // Bitbucket Server serves Git below `scm/` only, and a project has no sub-groups.
        "https://bb.example/bitbucket/project/repo.git",
        "https://bb.example/bitbucket/scm/project/group/repo.git",
        // GitHub Enterprise and Gitea repositories are exactly owner/name.
        "https://enterprise.example:8443/team/sub/repo.git",
        "https://tea.example/team/sub/repo.git",
        // Anything encoded, a backslash, a fragment.
        "https://tea.example/team/re%70o.git",
        "git@tea.example:team\\repo.git",
        "https://tea.example/team/repo.git#x",
        "http://tea.example/team/repo.git",
        "git://tea.example/team/repo.git",
    ] {
        assert_eq!(
            configured_pull_request_url(remote, "topic", &accounts),
            None,
            "{remote}"
        );
    }
    assert_eq!(
        configured_pull_request_url("https://bb.example/bitbucket/scm/project/repo.git", "topic", &accounts).as_deref(),
        Some("https://bb.example/bitbucket/projects/project/repos/repo/compare/commits?sourceBranch=refs%2Fheads%2Ftopic")
    );
    assert_eq!(
        configured_pull_request_url("ssh://git@lab.example/group/subgroup/repo.git", "a b", &accounts).as_deref(),
        Some("https://lab.example/git/group/subgroup/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=a+b")
    );
    // A public service wins before any registration is consulted.
    assert_eq!(
        configured_pull_request_url("git@github.com:team/repo.git", "topic", &accounts).as_deref(),
        Some("https://github.com/team/repo/compare/topic?expand=1")
    );
    assert_eq!(
        configured_pull_request_url("git@tea.example:team/repo.git", "topic", &[]),
        None
    );
}

#[test]
fn the_most_specific_registration_wins_and_an_ambiguous_ssh_host_is_refused() {
    let shared = vec![
        account("root", HostingProviderId::Gitea, "https://code.example"),
        account("nested", HostingProviderId::GitLabServer, "https://code.example/lab"),
        // The same registration twice counts once.
        account("again", HostingProviderId::GitLabServer, "https://code.example/lab"),
    ];
    assert_eq!(
        configured_pull_request_url("https://code.example/lab/group/repo.git", "topic", &shared).as_deref(),
        Some("https://code.example/lab/group/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=topic")
    );
    assert_eq!(
        configured_pull_request_url("https://code.example/team/repo.git", "topic", &shared).as_deref(),
        Some("https://code.example/team/repo/compare/topic")
    );
    // Over SSH the path says nothing about which installation is meant.
    assert_eq!(
        configured_pull_request_url("git@code.example:group/repo.git", "topic", &shared),
        None
    );
    let single = &shared[1..];
    assert_eq!(
        configured_pull_request_url("git@code.example:group/repo.git", "topic", single).as_deref(),
        Some("https://code.example/lab/group/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=topic")
    );
    // A cloud account never lends its server address to a custom remote.
    let cloud = [account("cloud", HostingProviderId::GitLab, "https://code.example")];
    assert_eq!(
        configured_pull_request_url("https://code.example/team/repo.git", "topic", &cloud),
        None
    );
}
