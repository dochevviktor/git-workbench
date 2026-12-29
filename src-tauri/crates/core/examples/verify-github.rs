//! An opt-in, read-only check of the GitHub provider against github.com:
//!
//! ```sh
//! cargo run -p git-workbench-core --example verify-github -- --live <token file>
//! ```
//!
//! It reads the account's identity, its repositories and the activity of the first one, and prints
//! which reads passed. It saves nothing and prints no credential, account, repository name or
//! server message. No test runs it: tests reach no real host.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use git_workbench_core::error::{Error, Result};
use git_workbench_core::hosting::credential_file::read_credential_file;
use git_workbench_core::hosting::github_provider::{
    GitHubProvider, HostingActivityRequest, HostingActivitySearch, HostingActivityStateFilter,
    HostingNotificationsRequest, HostingProvider,
};
use git_workbench_core::http::ReqwestTransport;
use tokio_util::sync::CancellationToken;

const ACCOUNT: &str = "live";

/// The code of an expected failure; anything else might repeat what the server said.
fn outcome<T>(result: &Result<T>) -> String {
    match result {
        Ok(_) => "passed".to_owned(),
        Err(Error::Expected(error)) => format!("{:?}", error.code),
        Err(_) => "failed".to_owned(),
    }
}

fn search(repository_id: &str) -> HostingActivitySearch {
    HostingActivitySearch {
        account_id: ACCOUNT.to_owned(),
        repository_id: repository_id.to_owned(),
        page: 1,
        state: HostingActivityStateFilter::All,
        author: String::new(),
        assignee: String::new(),
        text: String::new(),
    }
}

async fn verify(token: &str) -> Result<()> {
    let transport = ReqwestTransport::new("Git-Workbench").map_err(Error::other)?;
    let provider = GitHubProvider::new(Arc::new(transport));
    let cancel = CancellationToken::new();
    let deadline = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(90)).await;
        deadline.cancel();
    });

    provider.identity(token, &cancel).await?;
    println!("identity: passed");
    let first = provider.repositories(token, 1, &cancel).await?;
    println!("repositories: passed");
    match first.next_page {
        Some(page) => {
            provider.repositories(token, page, &cancel).await?;
            println!("second page: passed");
        }
        None => println!("second page: not needed"),
    }
    if let Some(repository) = first.repositories.first() {
        for (name, request) in [
            ("issues", HostingActivityRequest::Issues(search(&repository.id))),
            (
                "pull requests",
                HostingActivityRequest::PullRequests(search(&repository.id)),
            ),
        ] {
            let result = provider
                .activity(token, &request, Some(&repository.full_name), &cancel)
                .await;
            println!("{name}: {}", outcome(&result));
        }
    }
    let notifications = HostingActivityRequest::Notifications(HostingNotificationsRequest {
        account_id: ACCOUNT.to_owned(),
        page: 1,
        all: false,
        participating: false,
    });
    let result = provider.activity(token, &notifications, None, &cancel).await;
    println!("notifications: {}", outcome(&result));
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let [live, token_file] = arguments.as_slice() else {
        eprintln!("Pass --live and a file that contains a GitHub token to authorize the reads.");
        return std::process::ExitCode::FAILURE;
    };
    if live != "--live" {
        eprintln!("Pass --live to authorize the reads.");
        return std::process::ExitCode::FAILURE;
    }
    let token = match read_credential_file(Path::new(token_file)).await {
        Ok(token) if !token.is_empty() => token,
        _ => {
            eprintln!("The token file has to be a regular file that contains a token.");
            return std::process::ExitCode::FAILURE;
        }
    };
    match verify(&token).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            match error.as_expected() {
                Some(error) => eprintln!("{:?}: {}", error.code, error.message),
                None => eprintln!("The live GitHub check failed; the details are not shown."),
            }
            std::process::ExitCode::FAILURE
        }
    }
}
