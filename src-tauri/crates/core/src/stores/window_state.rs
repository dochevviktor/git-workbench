//! The saved position, size and maximized state of a main window, and how it is restored onto the
//! displays that exist now.
//!
//! The displays are plain rectangles (their work areas, the primary display first), so nothing here
//! depends on a desktop. Reading and writing are synchronous: a bounded synchronous write at close
//! also survives an immediate quit after the last window closed.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::support::{integral_numbers, with_suffix};
use crate::error::{Error, Result};
use crate::ipc::validate::{check, int_between, Validate, Validation};
use crate::storage::write_atomic_blocking;

/// The largest window-state file that is read.
const MAX_WINDOW_STATE_BYTES: u64 = 4096;
/// A display smaller than this in either direction is not a usable window constraint. Ozone
/// headless can report a 1×1 virtual display.
const MIN_USABLE_EXTENT: i32 = 64;

/// A rectangle in screen coordinates: saved window bounds, or the work area of a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Validate for WindowBounds {
    /// The limits of saved bounds. Work areas come from the system and are not held to them.
    fn validate(&self) -> Validation {
        int_between(self.x.into(), -100_000, 100_000, "window x")?;
        int_between(self.y.into(), -100_000, 100_000, "window y")?;
        int_between(self.width.into(), 1, 32_768, "window width")?;
        int_between(self.height.into(), 1, 32_768, "window height")
    }
}

/// The normal (not maximized) bounds of a window and whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedWindowState {
    pub bounds: WindowBounds,
    pub maximized: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowStateFile {
    version: u32,
    bounds: WindowBounds,
    maximized: bool,
}

impl Validate for WindowStateFile {
    fn validate(&self) -> Validation {
        check(self.version == 1, "window state version")?;
        self.bounds.validate()
    }
}

fn is_usable(area: &WindowBounds) -> bool {
    area.width >= MIN_USABLE_EXTENT && area.height >= MIN_USABLE_EXTENT
}

/// Whether any display can constrain a window. When none can, a window is created with the
/// restored size only and the system places it.
pub fn has_usable_display(work_areas: &[WindowBounds]) -> bool {
    work_areas.iter().any(is_usable)
}

/// Half of `value`, rounded to the nearest integer with halves towards positive infinity, like
/// `Math.round(value / 2)`.
fn half(value: i64) -> i64 {
    (value + 1).div_euclid(2)
}

fn clamp_to_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Keeps the title bar and full normal bounds reachable after a monitor or scale change.
///
/// `work_areas` lists the primary display first. The window goes to the usable display it overlaps
/// most. Its size is at least 880×600 and at most the display's, and it is moved so that all of it
/// is on that display. Saved bounds that overlap no usable display are discarded: the window is
/// centred on the primary display. Without saved state the window is 1280×820, centred there.
pub fn restore_window_bounds(saved: Option<&SavedWindowState>, work_areas: &[WindowBounds]) -> SavedWindowState {
    let primary = work_areas.iter().copied().find(is_usable).unwrap_or(WindowBounds {
        x: 0,
        y: 0,
        width: 1280,
        height: 820,
    });
    let original = saved.map(|saved| saved.bounds);
    let extent = |start: i32, length: i32| (i64::from(start), i64::from(start) + i64::from(length));
    let overlap = |area: &WindowBounds| -> i64 {
        let Some(original) = original else {
            return 0;
        };
        let along = |(start, end): (i64, i64), (area_start, area_end): (i64, i64)| {
            (end.min(area_end) - start.max(area_start)).max(0)
        };
        along(extent(original.x, original.width), extent(area.x, area.width))
            * along(extent(original.y, original.height), extent(area.y, area.height))
    };
    // The display with the largest overlap; among equals the one listed first.
    let mut area = primary;
    let mut best = overlap(&primary);
    if original.is_some() {
        for candidate in work_areas.iter().filter(|area| is_usable(area)) {
            let covered = overlap(candidate);
            if covered > best {
                area = *candidate;
                best = covered;
            }
        }
    }
    let visible = original.is_some() && best > 0;
    let width = i64::from(area.width).min(i64::from(original.map_or(1280, |bounds| bounds.width)).max(880));
    let height = i64::from(area.height).min(i64::from(original.map_or(820, |bounds| bounds.height)).max(600));
    let place = |saved: Option<i32>, start: i32, length: i32, size: i64| -> i64 {
        let (start, end) = extent(start, length);
        match saved {
            Some(position) => start.max(i64::from(position).min(end - size)),
            None => start + half(end - start - size),
        }
    };
    let position = |pick: fn(&WindowBounds) -> i32| original.filter(|_| visible).map(|bounds| pick(&bounds));
    SavedWindowState {
        bounds: WindowBounds {
            x: clamp_to_i32(place(position(|bounds| bounds.x), area.x, area.width, width)),
            y: clamp_to_i32(place(position(|bounds| bounds.y), area.y, area.height, height)),
            width: clamp_to_i32(width),
            height: clamp_to_i32(height),
        },
        maximized: saved.is_some_and(|saved| saved.maximized),
    }
}

/// The window-state document of one window.
pub struct WindowStateStore {
    path: PathBuf,
}

impl WindowStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The saved state, or `None` when there is none. A file that is too large or not a valid
    /// version 1 document, or a directory in its place, is set aside as `<name>.invalid-<uuid>`
    /// when that is possible. A file that cannot be read now is not damaged, and stays.
    pub fn read(&self) -> Option<SavedWindowState> {
        match self.read_document() {
            Ok(state) => Some(state),
            Err(Error::Io(error)) if error.kind() != std::io::ErrorKind::IsADirectory => None,
            Err(_) => {
                // Keep unreadable data untouched when it cannot be moved.
                let invalid = with_suffix(&self.path, &format!(".invalid-{}", uuid::Uuid::new_v4()));
                let _ = std::fs::rename(&self.path, invalid);
                None
            }
        }
    }

    fn read_document(&self) -> Result<SavedWindowState> {
        let details = std::fs::metadata(&self.path)?;
        if details.is_dir() {
            // Windows only says that access is denied when it is read.
            return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory).into());
        }
        if details.len() > MAX_WINDOW_STATE_BYTES {
            return Err(Error::internal("Window state exceeds its size limit."));
        }
        let text = String::from_utf8_lossy(&std::fs::read(&self.path)?).into_owned();
        let value = integral_numbers(serde_json::from_str::<Value>(&text)?);
        let document: WindowStateFile = serde_json::from_value(value)?;
        document.validate().map_err(|invalid| Error::internal(invalid.0))?;
        Ok(SavedWindowState {
            bounds: document.bounds,
            maximized: document.maximized,
        })
    }

    /// Replaces the document through a private temporary sibling. State outside the saved limits
    /// is refused before anything is written.
    pub fn write(&self, state: &SavedWindowState) -> Result<()> {
        let document = WindowStateFile {
            version: 1,
            bounds: state.bounds,
            maximized: state.maximized,
        };
        document.validate().map_err(|invalid| Error::internal(invalid.0))?;
        let mut content = serde_json::to_string(&document)?;
        content.push('\n');
        write_atomic_blocking(&self.path, content.as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const MAIN: WindowBounds = WindowBounds {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    };
    const LEFT: WindowBounds = WindowBounds {
        x: -1600,
        y: 0,
        width: 1600,
        height: 900,
    };

    fn bounds(x: i32, y: i32, width: i32, height: i32) -> WindowBounds {
        WindowBounds { x, y, width, height }
    }

    fn state(x: i32, y: i32, width: i32, height: i32, maximized: bool) -> SavedWindowState {
        SavedWindowState {
            bounds: bounds(x, y, width, height),
            maximized,
        }
    }

    fn names_in(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn restores_normal_bounds_and_maximized_state_on_the_matching_monitor() {
        let saved = state(-1500, 50, 1200, 750, true);
        assert_eq!(restore_window_bounds(Some(&saved), &[MAIN, LEFT]), saved);
    }

    #[test]
    fn returns_off_screen_bounds_to_the_primary_monitor_and_clamps_oversize_windows() {
        assert_eq!(
            restore_window_bounds(None, &[bounds(0, 0, 1, 1)]),
            state(0, 0, 1280, 820, false)
        );
        assert_eq!(
            restore_window_bounds(Some(&state(-8000, -9000, 4000, 3000, false)), &[MAIN]),
            SavedWindowState {
                bounds: MAIN,
                maximized: false
            }
        );
        let tiny = bounds(0, 0, 800, 550);
        assert_eq!(
            restore_window_bounds(None, &[tiny]),
            SavedWindowState {
                bounds: tiny,
                maximized: false
            }
        );
    }

    #[test]
    fn persists_a_versioned_atomic_record_and_quarantines_invalid_state_without_losing_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("window-state.json");
        let saved = state(40, 50, 1100, 700, true);
        WindowStateStore::new(&path).write(&saved).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap(),
            json!({ "version": 1, "bounds": { "x": 40, "y": 50, "width": 1100, "height": 700 }, "maximized": true })
        );
        assert_eq!(WindowStateStore::new(&path).read(), Some(saved));
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(WindowStateStore::new(&path).read(), None);
        let quarantined = names_in(root.path())
            .into_iter()
            .find(|name| name.starts_with("window-state.json.invalid-"))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(quarantined)).unwrap(),
            "{broken"
        );
        assert!(!names_in(root.path()).iter().any(|name| name.ends_with(".tmp")));
    }

    #[test]
    fn the_document_keeps_the_format_of_existing_profiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile").join("window-state.json");
        let store = WindowStateStore::new(&path);
        assert_eq!(store.read(), None);
        assert!(!root.path().join("profile").exists());
        store.write(&state(40, 50, 1100, 700, true)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"version\":1,\"bounds\":{\"x\":40,\"y\":50,\"width\":1100,\"height\":700},\"maximized\":true}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        store.write(&state(-100_000, 100_000, 1, 32_768, false)).unwrap();
        assert_eq!(store.read(), Some(state(-100_000, 100_000, 1, 32_768, false)));
        assert_eq!(names_in(path.parent().unwrap()), ["window-state.json"]);
        // State outside the saved limits is refused and the previous document stays.
        for invalid in [
            state(100_001, 0, 800, 600, false),
            state(0, -100_001, 800, 600, false),
            state(0, 0, 0, 600, false),
            state(0, 0, 800, 32_769, false),
        ] {
            assert!(store.write(&invalid).is_err());
        }
        assert_eq!(store.read(), Some(state(-100_000, 100_000, 1, 32_768, false)));
        assert_eq!(names_in(path.parent().unwrap()), ["window-state.json"]);
    }

    #[test]
    fn a_failed_save_leaves_no_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("window-state.json");
        // A directory with something in it cannot be replaced by the document.
        std::fs::create_dir_all(path.join("keep")).unwrap();
        let store = WindowStateStore::new(&path);
        assert!(store.write(&state(40, 50, 1100, 700, true)).is_err());
        assert_eq!(names_in(root.path()), ["window-state.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_now_is_not_set_aside() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("window-state.json");
        let store = WindowStateStore::new(&path);
        let saved = state(40, 50, 1100, 700, true);
        store.write(&saved).unwrap();
        let allow = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        // An account that may read every file cannot make this happen.
        let refused = std::fs::read(&path).is_err();
        assert_eq!(store.read(), (!refused).then_some(saved));
        assert_eq!(names_in(root.path()), ["window-state.json"]);
        allow(0o600);
        assert_eq!(store.read(), Some(saved));
    }

    #[test]
    fn documents_are_read_exactly_as_the_schema_allows() {
        let valid =
            json!({ "version": 1, "bounds": { "x": 40, "y": 50, "width": 1100, "height": 700 }, "maximized": true });
        let with = |change: &dyn Fn(&mut Value)| {
            let mut value = valid.clone();
            change(&mut value);
            value.to_string()
        };
        let accepted = [
            valid.to_string(),
            // Numbers JavaScript reads as integers, and insignificant white space.
            "{ \"version\": 1.0, \"bounds\": { \"x\": 4e1, \"y\": 50.0, \"width\": 1100, \"height\": 700 },\n \"maximized\": true }\n".to_owned(),
            format!("{}{}", valid, " ".repeat(4096 - valid.to_string().len())),
        ];
        for text in accepted {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("window-state.json");
            std::fs::write(&path, &text).unwrap();
            assert_eq!(
                WindowStateStore::new(&path).read(),
                Some(state(40, 50, 1100, 700, true)),
                "{text}"
            );
            assert_eq!(names_in(root.path()), ["window-state.json"]);
        }
        let rejected = [
            "{broken".to_owned(),
            String::new(),
            "null".to_owned(),
            format!("{}{}", valid, " ".repeat(4097 - valid.to_string().len())),
            with(&|value| value["version"] = json!(2)),
            with(&|value| value["extra"] = json!(1)),
            with(&|value| value["bounds"]["extra"] = json!(1)),
            with(&|value| value["bounds"]["x"] = json!(0.5)),
            with(&|value| value["bounds"]["x"] = json!(100_001)),
            with(&|value| value["bounds"]["y"] = json!(-100_001)),
            with(&|value| value["bounds"]["width"] = json!(0)),
            with(&|value| value["bounds"]["height"] = json!(32_769)),
            with(&|value| value["bounds"]["height"] = json!("700")),
            with(&|value| value["maximized"] = json!(null)),
            with(&|value| {
                value.as_object_mut().unwrap().remove("maximized");
            }),
        ];
        for text in rejected {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("window-state.json");
            std::fs::write(&path, &text).unwrap();
            assert_eq!(WindowStateStore::new(&path).read(), None, "{text}");
            let kept = names_in(root.path());
            assert_eq!(kept.len(), 1, "{text}");
            assert!(kept[0].starts_with("window-state.json.invalid-"), "{text}");
            assert_eq!(std::fs::read_to_string(root.path().join(&kept[0])).unwrap(), text);
        }
        // Something that cannot be read as a file at all is set aside the same way.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("window-state.json");
        std::fs::create_dir(&path).unwrap();
        assert_eq!(WindowStateStore::new(&path).read(), None);
        assert!(names_in(root.path())[0].starts_with("window-state.json.invalid-"));
    }

    #[test]
    fn a_saved_position_is_kept_only_where_it_is_visible() {
        let right = bounds(1920, 0, 2560, 1400);
        // The display with the larger overlap wins; equal overlaps go to the one listed first.
        assert_eq!(
            restore_window_bounds(Some(&state(1500, 100, 1000, 700, false)), &[MAIN, right]),
            state(1920, 100, 1000, 700, false)
        );
        assert_eq!(
            restore_window_bounds(Some(&state(1420, 100, 1000, 700, false)), &[MAIN, right]),
            state(920, 100, 1000, 700, false)
        );
        assert_eq!(
            restore_window_bounds(Some(&state(1420, 100, 1000, 700, false)), &[right, MAIN]),
            state(1920, 100, 1000, 700, false)
        );
        // Bounds that only touch a display are not on it: the window is centred on the primary.
        assert_eq!(
            restore_window_bounds(Some(&state(-1000, 0, 1000, 700, true)), &[MAIN]),
            state(460, 170, 1000, 700, true)
        );
        // A visible window is moved, not centred, until all of it is on the display.
        assert_eq!(
            restore_window_bounds(Some(&state(1800, 900, 900, 650, false)), &[MAIN]),
            state(1020, 390, 900, 650, false)
        );
        assert_eq!(
            restore_window_bounds(Some(&state(-300, -200, 900, 650, false)), &[MAIN]),
            state(0, 0, 900, 650, false)
        );
        // A small saved size grows to the minimum, and the position follows the new size.
        assert_eq!(
            restore_window_bounds(Some(&state(1700, 800, 200, 100, false)), &[MAIN]),
            state(1040, 440, 880, 600, false)
        );
        // Unusable displays are ignored, also as the primary one.
        assert_eq!(
            restore_window_bounds(Some(&state(10, 10, 1000, 700, false)), &[bounds(0, 0, 4000, 63), LEFT]),
            state(-1300, 100, 1000, 700, false)
        );
        assert_eq!(
            restore_window_bounds(Some(&state(10, 10, 1000, 700, true)), &[]),
            state(10, 10, 1000, 700, true)
        );
        assert_eq!(restore_window_bounds(None, &[]), state(0, 0, 1280, 820, false));
        // Odd remainders are centred like `Math.round`: the half goes to the right and down.
        assert_eq!(
            restore_window_bounds(None, &[bounds(0, 0, 1281, 821)]),
            state(1, 1, 1280, 820, false)
        );
        assert_eq!(
            restore_window_bounds(None, &[bounds(-7, -3, 1283, 823)]),
            state(-5, -1, 1280, 820, false)
        );
        assert!(has_usable_display(&[bounds(0, 0, 1, 1), MAIN]));
        assert!(!has_usable_display(&[bounds(0, 0, 1, 1), bounds(0, 0, 4000, 63)]));
        assert!(!has_usable_display(&[]));
    }
}
