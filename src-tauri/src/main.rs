//! The Git Workbench executable.
//!
//! One binary plays three parts: the desktop application, Git's credential helper, and the
//! sequence editor of an interactive rebase. Git starts the last two many times during one
//! operation, with pipes instead of a terminal, so they are decided first and never touch the
//! display, the profile or the web view.

// A release build on Windows has no console window. Pipes a parent process hands over still work.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = git_workbench_lib::helper::run(std::env::args_os()) {
        std::process::exit(code);
    }
    git_workbench_lib::run();
}
