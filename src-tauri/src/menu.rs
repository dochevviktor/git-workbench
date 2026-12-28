//! The native application menu of macOS.
//!
//! macOS needs a native menu for its global menu bar and the standard editing shortcuts. The other
//! platforms show the document's own title-bar menu, whose shortcuts the document handles; a
//! native menu there would duplicate them, so none is installed.
//!
//! Tab commands such as Command+W and Command+T belong to the document, so this menu has no item
//! that would close the whole window for those shortcuts. Quit is an item of its own rather than
//! the system's, because quitting first lets the backend finish its work.
//!
//! The module is compiled on every platform, so that it is at least type-checked where it cannot
//! run, and used on macOS only.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::Arc;

use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::{AppHandle, Wry};

use crate::app::{log_failure, ShellApp};
use crate::channels::{window_command, WindowAction, APPLICATION_NAME};

const QUIT: &str = "quit";
const RELOAD: &str = "reload";
const DEVELOPER_TOOLS: &str = "toggle-developer-tools";
const RESET_ZOOM: &str = "reset-zoom";
const ZOOM_IN: &str = "zoom-in";
const ZOOM_OUT: &str = "zoom-out";

/// Builds the menu bar: application, Edit, View and Window. Reload and the developer tools are
/// listed in development builds only.
pub fn build(app: &AppHandle, development: bool) -> tauri::Result<Menu<Wry>> {
    let item = |id: &str, text: &str, accelerator: &str| {
        MenuItemBuilder::with_id(id, text).accelerator(accelerator).build(app)
    };
    let quit = item(QUIT, "Quit Git Workbench", "Cmd+Q")?;
    let application = SubmenuBuilder::new(app, APPLICATION_NAME)
        .about(None)
        .separator()
        .services()
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .item(&quit)
        .build()?;
    let edit = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let mut view = SubmenuBuilder::new(app, "View");
    if development {
        view = view.item(&item(RELOAD, "Reload", "Cmd+R")?).item(&item(
            DEVELOPER_TOOLS,
            "Toggle Developer Tools",
            "Alt+Cmd+I",
        )?);
    }
    let view = view
        .item(&item(RESET_ZOOM, "Actual Size", "Cmd+0")?)
        .item(&item(ZOOM_IN, "Zoom In", "Cmd+=")?)
        .item(&item(ZOOM_OUT, "Zoom Out", "Cmd+-")?)
        .separator()
        .fullscreen()
        .build()?;
    let window = SubmenuBuilder::new(app, "Window")
        .minimize()
        .maximize()
        .separator()
        .bring_all_to_front()
        .build()?;
    MenuBuilder::new(app)
        .items(&[&application, &edit, &view, &window])
        .build()
}

/// What a menu item of this menu does to the focused window. `None` for Quit and for items the
/// system handles itself.
fn window_action(id: &str) -> Option<WindowAction> {
    match id {
        RELOAD => Some(WindowAction::Reload),
        DEVELOPER_TOOLS => Some(WindowAction::ToggleDeveloperTools),
        RESET_ZOOM => Some(WindowAction::ResetZoom),
        ZOOM_IN => Some(WindowAction::ZoomIn),
        ZOOM_OUT => Some(WindowAction::ZoomOut),
        _ => None,
    }
}

/// Carries out the menu item `id`.
pub fn activated(shell: &Arc<ShellApp>, id: &str) {
    if id == QUIT {
        shell.request_quit();
        return;
    }
    let (Some(action), Some(caller)) = (window_action(id), shell.focused_caller()) else {
        return;
    };
    if let Err(error) = window_command(shell, caller, action) {
        log_failure("The menu command failed", &error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_items_are_window_commands_and_quit_is_not() {
        assert_eq!(window_action("zoom-in"), Some(WindowAction::ZoomIn));
        assert_eq!(window_action("zoom-out"), Some(WindowAction::ZoomOut));
        assert_eq!(window_action("reset-zoom"), Some(WindowAction::ResetZoom));
        assert_eq!(window_action("reload"), Some(WindowAction::Reload));
        assert_eq!(
            window_action("toggle-developer-tools"),
            Some(WindowAction::ToggleDeveloperTools)
        );
        assert_eq!(window_action("quit"), None);
        assert_eq!(window_action("close"), None);
    }
}
