//! Page zoom.
//!
//! Zoom is counted in Chromium's levels, as the Electron shell did: level 0 is 100%, each whole
//! level multiplies the scale by 1.2, one command moves half a level, and the range is -3 to 5.
//! Chromium remembered the level per document, so every window that showed the same page shared
//! it and it survived a restart. The shell keeps that: one level per kind of window, stored in
//! the profile.

use std::path::PathBuf;
use std::sync::Mutex;

use git_workbench_core::ipc::{InspectorKind, WindowKind};
use git_workbench_core::storage::{sibling_path, write_atomic_blocking};
use serde::{Deserialize, Serialize};

pub const MINIMUM_ZOOM_LEVEL: f64 = -3.0;
pub const MAXIMUM_ZOOM_LEVEL: f64 = 5.0;
pub const ZOOM_STEP: f64 = 0.5;

const MAX_FILE_BYTES: u64 = 4096;

/// The level after moving `delta` from `level`, kept inside the allowed range.
pub fn change_level(level: f64, delta: f64) -> f64 {
    (level + delta).clamp(MINIMUM_ZOOM_LEVEL, MAXIMUM_ZOOM_LEVEL)
}

/// The scale factor of a level: `1.2^level`.
pub fn scale_factor(level: f64) -> f64 {
    1.2_f64.powf(level)
}

fn is_level(level: f64) -> bool {
    (MINIMUM_ZOOM_LEVEL..=MAXIMUM_ZOOM_LEVEL).contains(&level) && (level / ZOOM_STEP).fract() == 0.0
}

/// A zoom command of the `window:command` channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomCommand {
    In,
    Out,
    Reset,
}

/// The zoom level of each kind of window.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Levels {
    main: f64,
    commit_details: f64,
    file_history: f64,
    blame: f64,
}

impl Levels {
    fn of(&mut self, kind: WindowKind) -> &mut f64 {
        match kind {
            WindowKind::Main => &mut self.main,
            WindowKind::Inspector(InspectorKind::CommitDetails) => &mut self.commit_details,
            WindowKind::Inspector(InspectorKind::FileHistory) => &mut self.file_history,
            WindowKind::Inspector(InspectorKind::Blame) => &mut self.blame,
        }
    }

    fn is_valid(&self) -> bool {
        [self.main, self.commit_details, self.file_history, self.blame]
            .into_iter()
            .all(is_level)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ZoomFile {
    version: u32,
    levels: Levels,
}

/// The zoom levels of this run, backed by `window-zoom.json` in the profile.
pub struct ZoomLevels {
    path: PathBuf,
    levels: Mutex<Levels>,
}

impl ZoomLevels {
    /// Loads the remembered levels. A file that cannot be understood is renamed aside and the
    /// levels start at 100%.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let levels = match read(&path) {
            Ok(levels) => levels.unwrap_or_default(),
            Err(()) => {
                let retained = sibling_path(&path, &format!("invalid-{}", uuid::Uuid::new_v4()));
                let _ = std::fs::rename(&path, retained);
                Levels::default()
            }
        };
        Self {
            path,
            levels: Mutex::new(levels),
        }
    }

    /// The scale factor windows of `kind` are shown at.
    pub fn factor(&self, kind: WindowKind) -> f64 {
        scale_factor(*self.lock().of(kind))
    }

    /// Applies a command to the windows of `kind`, remembers the result and returns the new scale
    /// factor. A failed write only costs the memory of the level, so its error is returned for
    /// the log and the zoom still applies.
    pub fn apply(&self, kind: WindowKind, command: ZoomCommand) -> (f64, std::io::Result<()>) {
        let mut levels = self.lock();
        let level = levels.of(kind);
        *level = match command {
            ZoomCommand::In => change_level(*level, ZOOM_STEP),
            ZoomCommand::Out => change_level(*level, -ZOOM_STEP),
            ZoomCommand::Reset => 0.0,
        };
        let factor = scale_factor(*level);
        let file = ZoomFile {
            version: 1,
            levels: *levels,
        };
        let written = serde_json::to_string(&file)
            .map_err(std::io::Error::from)
            .and_then(|mut contents| {
                contents.push('\n');
                write_atomic_blocking(&self.path, contents.as_bytes())
            });
        (factor, written)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Levels> {
        self.levels.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn read(path: &std::path::Path) -> Result<Option<Levels>, ()> {
    let size = match std::fs::metadata(path) {
        Ok(details) => details.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if size > MAX_FILE_BYTES {
        return Err(());
    }
    let text = std::fs::read_to_string(path).map_err(|_| ())?;
    let file: ZoomFile = serde_json::from_str(&text).map_err(|_| ())?;
    if file.version != 1 || !file.levels.is_valid() {
        return Err(());
    }
    Ok(Some(file.levels))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLAME: WindowKind = WindowKind::Inspector(InspectorKind::Blame);

    #[test]
    fn levels_move_in_half_steps_and_stop_at_the_limits() {
        assert_eq!(change_level(0.0, ZOOM_STEP), 0.5);
        assert_eq!(change_level(0.0, -ZOOM_STEP), -0.5);
        assert_eq!(change_level(4.5, ZOOM_STEP), 5.0);
        assert_eq!(change_level(5.0, ZOOM_STEP), 5.0);
        assert_eq!(change_level(-2.5, -ZOOM_STEP), -3.0);
        assert_eq!(change_level(-3.0, -ZOOM_STEP), -3.0);
        // A level from outside the range comes back into it.
        assert_eq!(change_level(9.0, ZOOM_STEP), 5.0);
        assert_eq!(change_level(-9.0, -ZOOM_STEP), -3.0);
    }

    #[test]
    fn a_level_is_a_power_of_one_point_two() {
        assert_eq!(scale_factor(0.0), 1.0);
        assert!((scale_factor(1.0) - 1.2).abs() < 1e-12);
        assert!((scale_factor(-1.0) - 1.0 / 1.2).abs() < 1e-12);
        assert!((scale_factor(0.5) - 1.2_f64.sqrt()).abs() < 1e-12);
        assert!((scale_factor(MAXIMUM_ZOOM_LEVEL) - 2.48832).abs() < 1e-9);
        assert!((scale_factor(MINIMUM_ZOOM_LEVEL) - 0.578_703_703_7).abs() < 1e-9);
    }

    #[test]
    fn each_kind_of_window_has_its_own_level_and_it_is_remembered() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("window-zoom.json");
        let zoom = ZoomLevels::load(&path);
        assert_eq!(zoom.factor(WindowKind::Main), 1.0);
        assert!(!path.exists(), "nothing is written until the zoom changes");

        let (factor, written) = zoom.apply(WindowKind::Main, ZoomCommand::In);
        written.unwrap();
        assert_eq!(factor, scale_factor(0.5));
        zoom.apply(WindowKind::Main, ZoomCommand::In).1.unwrap();
        zoom.apply(BLAME, ZoomCommand::Out).1.unwrap();
        assert_eq!(zoom.factor(WindowKind::Main), scale_factor(1.0));
        assert_eq!(zoom.factor(BLAME), scale_factor(-0.5));
        assert_eq!(zoom.factor(WindowKind::Inspector(InspectorKind::FileHistory)), 1.0);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"version\":1,\"levels\":{\"main\":1.0,\"commitDetails\":0.0,\"fileHistory\":0.0,\"blame\":-0.5}}\n"
        );

        let reloaded = ZoomLevels::load(&path);
        assert_eq!(reloaded.factor(WindowKind::Main), scale_factor(1.0));
        assert_eq!(reloaded.factor(BLAME), scale_factor(-0.5));
        assert_eq!(reloaded.apply(WindowKind::Main, ZoomCommand::Reset).0, 1.0);
        assert_eq!(ZoomLevels::load(&path).factor(WindowKind::Main), 1.0);
    }

    #[test]
    fn the_limits_hold_however_often_a_command_repeats() {
        let directory = tempfile::tempdir().unwrap();
        let zoom = ZoomLevels::load(directory.path().join("window-zoom.json"));
        for _ in 0..40 {
            zoom.apply(WindowKind::Main, ZoomCommand::In).1.unwrap();
        }
        assert_eq!(zoom.factor(WindowKind::Main), scale_factor(MAXIMUM_ZOOM_LEVEL));
        for _ in 0..40 {
            zoom.apply(WindowKind::Main, ZoomCommand::Out).1.unwrap();
        }
        assert_eq!(zoom.factor(WindowKind::Main), scale_factor(MINIMUM_ZOOM_LEVEL));
    }

    #[test]
    fn a_file_with_levels_outside_the_rules_is_set_aside() {
        for contents in [
            r#"{"version":1,"levels":{"main":9,"commitDetails":0,"fileHistory":0,"blame":0}}"#,
            r#"{"version":1,"levels":{"main":0.25,"commitDetails":0,"fileHistory":0,"blame":0}}"#,
            r#"{"version":2,"levels":{"main":0,"commitDetails":0,"fileHistory":0,"blame":0}}"#,
            r#"{"version":1,"levels":{"main":0}}"#,
            "[]",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("window-zoom.json");
            std::fs::write(&path, contents).unwrap();
            assert_eq!(ZoomLevels::load(&path).factor(WindowKind::Main), 1.0, "{contents}");
            assert!(!path.exists());
            let retained: Vec<_> = std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(retained.len(), 1);
            assert_eq!(std::fs::read_to_string(&retained[0]).unwrap(), contents);
        }
    }
}
