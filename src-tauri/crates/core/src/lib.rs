//! Git Workbench's backend.
//!
//! This crate holds every Git semantic and all privileged work: process execution, the filesystem,
//! credentials and repository state. It has no dependency on the desktop shell. The shell crate
//! owns windows, dialogs and event delivery, and reaches this code only through the named channels
//! of the IPC router.

#![forbid(unsafe_code)]
// Many tests need a POSIX shell or Linux and are not compiled elsewhere, which leaves some of their
// helpers without a use there.
#![cfg_attr(
    all(test, not(target_os = "linux")),
    allow(dead_code, unused_imports, unused_mut, unused_variables)
)]

pub mod chosen_file;
pub mod clock;
pub mod dto;
pub mod error;
pub mod git;
pub mod http;
pub mod ipc;
pub mod operations;
pub mod process;
pub mod shell;
pub mod storage;
pub mod text;

// Ported service areas. Each `wp-*` feature gates the modules of one work package while it is
// being ported, so an unfinished package cannot break the build of another.
pub mod ai;
pub mod backend;
pub mod commands;
pub mod hosting;
pub mod repositories;
pub mod stores;
pub mod tools;
pub mod watch;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use error::{BackendError, Error, ErrorCode, GitCommandError, GitError, Result};
