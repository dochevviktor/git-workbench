//! Git's credential helper as a standalone program.
//!
//! The desktop application serves as the helper itself when it is started with the hidden helper
//! argument. This program does only that, which lets the credential channel be exercised end to
//! end without the application.

#![forbid(unsafe_code)]

use git_workbench_core::git::credential_helper;

fn main() {
    // Started any other way there is nothing for this program to do.
    std::process::exit(credential_helper::run_from_process().unwrap_or(2));
}
