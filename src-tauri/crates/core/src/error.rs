//! Failures as they travel through the backend and across IPC.
//!
//! A [`BackendError`] is an *expected* failure: it has a stable code and a message written for the
//! user, and the IPC boundary forwards both. Every other [`Error`] is an internal detail. The router
//! logs it and answers with a generic `INTERNAL_ERROR`, so exceptions, paths and Git diagnostics never
//! reach the renderer by accident.

use serde::{Deserialize, Serialize};

/// The stable failure codes of the IPC result envelope (`src/common/ipc/result.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    Forbidden,
    InternalError,
    Unavailable,
    Timeout,
    GitUnavailable,
    PathNotFound,
    NotADirectory,
    NotARepository,
    RepositoryNotOpen,
    RepositoryUntrusted,
    SourceDirectoryNotFound,
    OperationFailed,
    StaleSnapshot,
    HostingAuth,
    HostingRateLimit,
}

/// What a stopped Git command is called where nothing more is known about it.
pub const GIT_CANCELLED: &str = "The Git operation was cancelled.";

/// A failure the user can act on. Its message crosses IPC unchanged, so it must never contain
/// credentials, raw Git output or other backend detail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct BackendError {
    pub code: ErrorCode,
    pub message: String,
}

impl BackendError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Which standard stream went over its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for OutputStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            OutputStream::Stdout => "stdout",
            OutputStream::Stderr => "stderr",
        })
    }
}

/// Git ran and exited with a non-zero status. The output is raw: sanitize it before showing it.
#[derive(Debug, Clone)]
pub struct GitCommandError {
    pub args: Vec<String>,
    pub exit_code: Option<i32>,
    /// The signal that ended the process, on platforms that report one.
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl GitCommandError {
    /// Standard output as text. Invalid UTF-8 becomes U+FFFD, as it did in the Node backend.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// How a Git process can fail.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GitError {
    #[error("Git executable is not available.")]
    Executable { executable: String },
    #[error("Git could not be started.")]
    Spawn,
    #[error("Git returned a non-zero exit status.")]
    Command(Box<GitCommandError>),
    #[error("The Git operation was cancelled.")]
    Cancelled,
    #[error("The Git operation timed out.")]
    Timeout,
    #[error("Git {0} exceeded the output limit.")]
    OutputLimit(OutputStream),
}

/// Every failure inside the backend.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Expected(#[from] BackendError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A broken invariant or an unexpected state. The message is for the log only.
    #[error("{0}")]
    Internal(String),
    /// A domain error a caller may want to recognise with [`Error::downcast_ref`].
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn expected(code: ErrorCode, message: impl Into<String>) -> Self {
        Error::Expected(BackendError::new(code, message))
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Error::Internal(message.into())
    }

    /// Wraps a domain error so that a caller further up can still recognise its type.
    pub fn other(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Error::Other(Box::new(error))
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::InvalidRequest, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::Forbidden, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::Unavailable, message)
    }

    pub fn operation_failed(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::OperationFailed, message)
    }

    pub fn stale_snapshot(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::StaleSnapshot, message)
    }

    pub fn not_open(message: impl Into<String>) -> Self {
        Self::expected(ErrorCode::RepositoryNotOpen, message)
    }

    /// The expected failure, if this is one.
    pub fn as_expected(&self) -> Option<&BackendError> {
        match self {
            Error::Expected(error) => Some(error),
            _ => None,
        }
    }

    pub fn is_expected(&self) -> bool {
        matches!(self, Error::Expected(_))
    }

    pub fn as_git(&self) -> Option<&GitError> {
        match self {
            Error::Git(error) => Some(error),
            _ => None,
        }
    }

    /// The details of a non-zero Git exit, if that is what this error is.
    pub fn git_command(&self) -> Option<&GitCommandError> {
        match self {
            Error::Git(GitError::Command(error)) => Some(error),
            _ => None,
        }
    }

    pub fn is_git_command(&self) -> bool {
        self.git_command().is_some()
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Git(GitError::Cancelled))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Error::Git(GitError::Timeout))
    }

    pub fn is_output_limit(&self) -> bool {
        matches!(self, Error::Git(GitError::OutputLimit(_)))
    }

    pub fn is_git_executable(&self) -> bool {
        matches!(self, Error::Git(GitError::Executable { .. }))
    }

    pub fn is_git_spawn(&self) -> bool {
        matches!(self, Error::Git(GitError::Spawn))
    }

    /// A domain error wrapped with [`Error::other`], if it has type `T`.
    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        match self {
            Error::Other(error) => error.downcast_ref::<T>(),
            _ => None,
        }
    }

    /// True when the underlying I/O failure is "no such file or directory".
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
    }
}

/// The message shown for every unexpected failure. Nothing about the cause crosses IPC.
pub const INTERNAL_ERROR_MESSAGE: &str = "The request could not be completed.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_serialize_as_the_contract_spells_them() {
        for (code, text) in [
            (ErrorCode::InvalidRequest, "INVALID_REQUEST"),
            (ErrorCode::NotADirectory, "NOT_A_DIRECTORY"),
            (ErrorCode::NotARepository, "NOT_A_REPOSITORY"),
            (ErrorCode::RepositoryUntrusted, "REPOSITORY_UNTRUSTED"),
            (ErrorCode::SourceDirectoryNotFound, "SOURCE_DIRECTORY_NOT_FOUND"),
            (ErrorCode::HostingRateLimit, "HOSTING_RATE_LIMIT"),
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), text);
        }
    }

    #[test]
    fn git_failures_can_be_told_apart() {
        let command = Error::from(GitError::Command(Box::new(GitCommandError {
            args: vec!["status".into()],
            exit_code: Some(128),
            signal: None,
            stdout: b"partial \xff".to_vec(),
            stderr: "fatal: not a git repository".into(),
        })));
        assert!(command.is_git_command());
        assert_eq!(command.git_command().unwrap().stdout_text(), "partial \u{fffd}");
        assert!(Error::from(GitError::Cancelled).is_cancelled());
        assert!(!Error::from(GitError::Timeout).is_cancelled());
        assert!(Error::operation_failed("no").is_expected());
    }

    #[test]
    fn domain_errors_survive_wrapping() {
        #[derive(Debug, thiserror::Error)]
        #[error("stale")]
        struct Stale;
        let error = Error::other(Stale);
        assert!(error.downcast_ref::<Stale>().is_some());
        assert!(error.downcast_ref::<BackendError>().is_none());
    }
}
