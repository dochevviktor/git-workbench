//! Where a main window is put and what is remembered about it.
//!
//! The rules (which display a saved window returns to, its size limits, the file format and its
//! name per workspace) are the core crate's `stores::window_state`. This module is the part that
//! needs a desktop: it reads the displays' work areas and a window's current bounds, both in
//! logical pixels as the Electron build saved them, and says how a restored state is applied.

use std::path::Path;
use std::time::Duration;

use git_workbench_core::stores::named_workspaces::DEFAULT_WORKSPACE_ID;
use git_workbench_core::stores::window_state::{
    has_usable_display, restore_window_bounds, SavedWindowState, WindowBounds, WindowStateStore,
};
use tauri::{AppHandle, Monitor, WebviewWindow};

/// How long after the last move or resize the state is written.
pub const SAVE_DELAY: Duration = Duration::from_millis(250);

/// A main window cannot be made smaller than this, unless it was restored smaller because the
/// display is.
const MINIMUM_WIDTH: i32 = 880;
const MINIMUM_HEIGHT: i32 = 600;

/// The file of one workspace's window: `window-state.json` for the default workspace, which is
/// the file every profile already has, and `window-state-<workspaceId>.json` for the others.
pub fn state_file_name(workspace_id: &str) -> String {
    if workspace_id == DEFAULT_WORKSPACE_ID {
        "window-state.json".to_owned()
    } else {
        format!("window-state-{workspace_id}.json")
    }
}

pub fn store_for_workspace(profile_directory: &Path, workspace_id: &str) -> WindowStateStore {
    WindowStateStore::new(profile_directory.join(state_file_name(workspace_id)))
}

/// A rectangle given in physical pixels, in logical ones.
pub fn logical_bounds(x: i32, y: i32, width: u32, height: u32, scale_factor: f64) -> WindowBounds {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    // Within `i32` after the clamp, so the casts cannot wrap.
    let logical = |value: f64| (value / scale).round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    WindowBounds {
        x: logical(f64::from(x)),
        y: logical(f64::from(y)),
        width: logical(f64::from(width)),
        height: logical(f64::from(height)),
    }
}

fn work_area(monitor: &Monitor) -> WindowBounds {
    let area = monitor.work_area();
    logical_bounds(
        area.position.x,
        area.position.y,
        area.size.width,
        area.size.height,
        monitor.scale_factor(),
    )
}

/// The work area of every display, the primary one first. Empty when the system reports none.
pub fn work_areas(app: &AppHandle) -> Vec<WindowBounds> {
    let primary = app.primary_monitor().ok().flatten();
    let others = app.available_monitors().unwrap_or_default();
    let is_primary = |monitor: &Monitor| {
        primary
            .as_ref()
            .is_some_and(|primary| primary.name() == monitor.name() && primary.position() == monitor.position())
    };
    primary
        .iter()
        .chain(others.iter().filter(|monitor| !is_primary(monitor)))
        .map(work_area)
        .collect()
}

/// How a main window is created.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// The state the window starts from; what is saved until the window first changes.
    pub restored: SavedWindowState,
    /// Whether the position is applied. Without a usable display only the size is, and the system
    /// places the window.
    pub positioned: bool,
    pub minimum_width: f64,
    pub minimum_height: f64,
}

/// Decides where the window of a workspace opens, from what was saved for it and the displays
/// there are now.
pub fn placement(saved: Option<&SavedWindowState>, work_areas: &[WindowBounds]) -> Placement {
    let restored = restore_window_bounds(saved, work_areas);
    Placement {
        restored,
        positioned: has_usable_display(work_areas),
        minimum_width: f64::from(MINIMUM_WIDTH.min(restored.bounds.width)),
        minimum_height: f64::from(MINIMUM_HEIGHT.min(restored.bounds.height)),
    }
}

/// The window's position and content size now, in logical pixels. `None` when the system does not
/// answer, which happens while a window is being destroyed.
pub fn current_bounds(window: &WebviewWindow) -> Option<WindowBounds> {
    let position = window.outer_position().ok()?;
    let size = window.inner_size().ok()?;
    let scale_factor = window.scale_factor().ok()?;
    Some(logical_bounds(
        position.x,
        position.y,
        size.width,
        size.height,
        scale_factor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: WindowBounds = WindowBounds {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn each_workspace_has_its_own_file_and_the_default_one_keeps_the_original_name() {
        assert_eq!(state_file_name("default"), "window-state.json");
        assert_eq!(
            state_file_name("123e4567-e89b-12d3-a456-426614174000"),
            "window-state-123e4567-e89b-12d3-a456-426614174000.json"
        );
    }

    #[test]
    fn a_saved_state_round_trips_through_the_workspace_store() {
        let profile = tempfile::tempdir().unwrap();
        let store = store_for_workspace(profile.path(), "default");
        assert_eq!(store.read(), None);
        let state = SavedWindowState {
            bounds: WindowBounds {
                x: 40,
                y: 60,
                width: 1000,
                height: 700,
            },
            maximized: true,
        };
        store.write(&state).unwrap();
        assert!(profile.path().join("window-state.json").is_file());
        assert_eq!(store_for_workspace(profile.path(), "default").read(), Some(state));
        // Another workspace does not see it.
        let other = store_for_workspace(profile.path(), "123e4567-e89b-12d3-a456-426614174000");
        assert_eq!(other.read(), None);
    }

    #[test]
    fn physical_pixels_become_logical_ones() {
        assert_eq!(
            logical_bounds(200, -100, 2560, 1440, 2.0),
            WindowBounds {
                x: 100,
                y: -50,
                width: 1280,
                height: 720
            }
        );
        assert_eq!(logical_bounds(3, 3, 1921, 1081, 1.5).width, 1281);
        // A scale the system cannot mean is taken as one.
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(logical_bounds(10, 20, 300, 400, scale).width, 300, "{scale}");
        }
    }

    #[test]
    fn a_first_window_is_centred_at_the_default_size_with_the_full_minimum() {
        let placed = placement(None, &[DISPLAY]);
        assert_eq!(
            placed.restored.bounds,
            WindowBounds {
                x: 320,
                y: 130,
                width: 1280,
                height: 820
            }
        );
        assert!(placed.positioned && !placed.restored.maximized);
        assert_eq!((placed.minimum_width, placed.minimum_height), (880.0, 600.0));
    }

    #[test]
    fn a_small_display_lowers_the_minimum_to_what_fits() {
        let small = WindowBounds {
            x: 0,
            y: 0,
            width: 800,
            height: 500,
        };
        let placed = placement(None, &[small]);
        assert_eq!(
            (placed.restored.bounds.width, placed.restored.bounds.height),
            (800, 500)
        );
        assert_eq!((placed.minimum_width, placed.minimum_height), (800.0, 500.0));
    }

    #[test]
    fn without_a_usable_display_only_the_size_is_applied() {
        let headless = WindowBounds {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        for areas in [&[headless][..], &[]] {
            let placed = placement(None, areas);
            assert!(!placed.positioned);
            assert_eq!(
                (placed.restored.bounds.width, placed.restored.bounds.height),
                (1280, 820)
            );
        }
    }
}
