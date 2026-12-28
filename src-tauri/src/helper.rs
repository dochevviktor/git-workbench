//! Helper modes of the executable.
//!
//! Git starts this same binary as its credential helper and as the sequence editor of an
//! interactive rebase. Such a run talks over pipes, never shows a window, and has to finish before
//! GTK, the web view or Tauri are initialized. `main` therefore calls [`run`] with the raw
//! arguments before anything else.
//!
//! Each helper has one small function below, which hands the launch to the core crate's entry
//! for it. Those two functions are the only connections between this binary and the helpers.

use std::ffi::OsString;

use git_workbench_core::git::credential_helper as core_credential_helper;
use git_workbench_core::repositories::rebase_sequence_editor as core_sequence_editor;

/// What a helper function answers: the process exit code when the launch was a run of that
/// helper, or `None` when it was not.
pub type HelperExit = Option<i32>;

/// CONNECTION 1 OF 2: Git's credential helper (`--gw-credential-helper <get|store|erase>`).
///
/// `arguments` are the process arguments after the executable, so `arguments[0]` is the hidden
/// selector when there is one. The helper reads Git's request from standard input, asks the
/// broker of the running application over the channel its environment names, and prints the
/// answer.
fn credential_helper(arguments: &[OsString]) -> HelperExit {
    let (selector, rest) = arguments.split_first()?;
    (selector == core_credential_helper::HELPER_ARGUMENT).then(|| core_credential_helper::entry(rest.to_vec()))
}

/// CONNECTION 2 OF 2: the sequence editor of an interactive rebase
/// (`--git-workbench-rebase-sequence-editor <plan> <todo>`).
///
/// Same arguments as [`credential_helper`].
fn rebase_sequence_editor(arguments: &[OsString]) -> HelperExit {
    core_sequence_editor::editor_arguments(arguments).map(core_sequence_editor::run)
}

/// Runs the helper this launch asks for and returns its exit code. `None` means this is an
/// ordinary launch of the application.
///
/// `arguments` is the whole command line, executable first. Nothing here touches the display, the
/// profile or the network.
pub fn run(arguments: impl IntoIterator<Item = OsString>) -> HelperExit {
    let arguments: Vec<OsString> = arguments.into_iter().skip(1).collect();
    dispatch(&[credential_helper, rebase_sequence_editor], &arguments)
}

/// Asks each helper in turn; the first that takes the launch decides the exit code.
fn dispatch(helpers: &[fn(&[OsString]) -> HelperExit], arguments: &[OsString]) -> HelperExit {
    helpers.iter().find_map(|helper| helper(arguments))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn an_ordinary_launch_is_not_a_helper_run() {
        for launch in [
            arguments(&["git-workbench"]),
            arguments(&["git-workbench", "/work/repository"]),
            arguments(&["git-workbench", "--user-data-dir=/tmp/profile"]),
            arguments(&["git-workbench", "--credential-helper", "get"]),
            // The selector counts only as the first argument.
            arguments(&["git-workbench", "/work/repository", "--gw-credential-helper", "get"]),
            arguments(&["git-workbench", "get", "--git-workbench-rebase-sequence-editor"]),
            arguments(&[]),
        ] {
            assert_eq!(run(launch), None);
        }
    }

    #[test]
    fn the_sequence_editor_takes_its_launch_and_fails_without_a_plan() {
        // No plan and no todo: the editor refuses and reports a failed run to Git.
        assert_eq!(
            run(arguments(&["git-workbench", "--git-workbench-rebase-sequence-editor"])),
            Some(1)
        );
    }

    #[test]
    fn the_first_helper_that_takes_the_launch_decides_and_sees_no_executable() {
        fn first(arguments: &[OsString]) -> HelperExit {
            (arguments.first()? == "--first").then_some(i32::try_from(arguments.len()).unwrap())
        }
        fn second(arguments: &[OsString]) -> HelperExit {
            (arguments.first()? == "--second").then_some(7)
        }
        let helpers: &[fn(&[OsString]) -> HelperExit] = &[first, second];
        assert_eq!(dispatch(helpers, &arguments(&["--first", "get", "extra"])), Some(3));
        assert_eq!(dispatch(helpers, &arguments(&["--second"])), Some(7));
        // The selector is the first argument only.
        assert_eq!(dispatch(helpers, &arguments(&["get", "--first"])), None);
        assert_eq!(dispatch(helpers, &arguments(&[])), None);
    }
}
