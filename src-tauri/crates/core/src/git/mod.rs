//! Running Git: the process boundary, its environment policy, and the layers that decide which
//! commands a repository may run.

pub mod auth;
pub mod capabilities;
pub mod credentials;
pub mod environment;
pub mod executable;
pub mod runner;

pub mod credential_broker;
pub mod credential_helper;
pub mod instance_store;
pub mod read_coordinator;
pub mod repository_runner;
pub mod trust_store;

pub use auth::AuthPolicy;
pub use capabilities::{git_capabilities, GitCapabilities, MINIMUM_GIT_VERSION};
pub use credentials::{CredentialBridge, CredentialProgress, CredentialSession};
pub use environment::Environment;
pub use runner::{
    display_command, git_command_index, redact_url_credentials, sanitize_git_output, CommandResult, GitLogEntry,
    GitLogger, GitRun, GitRunner, GitRunnerOptions, GitVersion, RunOptions, SharedRunner,
};
