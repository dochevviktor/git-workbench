//! Git semantics, one module per area. Every function takes the runner and paths it works on;
//! none of them knows about windows, sessions or IPC.

/// Whether a look at a working file failed because the file is not there. A parent folder of a
/// deleted file may have become a file meanwhile; Unix then says "not a directory", not "not found".
pub(crate) fn is_missing(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

pub mod gitflow_journal;
pub mod integration_preview;
pub mod interactive_rebase_artifacts;
pub mod rebase_sequence_editor;
pub mod stash_application;
pub mod topology_paths;
pub mod working_snapshot;
pub mod working_tree;

pub mod network;
pub mod push_preview;
pub mod remote;
pub(crate) mod unfinished_clone;

pub mod file_history;
pub mod patch;

pub mod pending_operation;
pub mod person;
pub mod raw_changes;

pub mod additional_image_formats;
pub mod diff;
pub mod image_diff;
pub mod lfs;
pub mod lfs_management;
pub mod lfs_payload;
pub mod revision;

pub mod history;
pub mod stash;

pub mod submodule;

pub mod worktree;

pub mod settings;
pub mod statistics;

pub mod bisect;
pub mod commit;
pub mod signing;

pub mod conflict;

pub mod recovery;

mod branch_deletion;
pub(crate) mod files_in_the_way;
pub mod reference;

pub mod complete_stash;
pub mod partial_stash;
pub mod staging;

pub mod lean_branching;
pub mod merge_rebase;

pub mod history_operation;

pub mod interactive_rebase;

pub mod gitflow;
