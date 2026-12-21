//! Windows whose placement the user manually overrode with the float toggle
//! (tiled against a floating rule, or floated against tiled defaults/rules).
//! The choice holds while that native window stays open, across engine
//! restarts, so it is kept in a file next to the layout state. A saved tiled
//! placement alone is not an override.
//!
//! A window is known by its window number and its process, and the process by
//! its ID and start time. A later process that reuses the ID, or a window that
//! reuses the number, does not inherit the override.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use bevy::ecs::resource::Resource;
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use crate::ecs::ManualPlacementOverride;
use crate::manager::{Application, Window};
use crate::platform::{Pid, WinID, process_started};
use crate::util::{write_json_atomic, xdg_state_file};

pub const TILE_OVERRIDES_FILE_NAME: &str = "tile-overrides.json";
const SUPPORTED_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct WindowKey {
    bundle_id: String,
    pid: Pid,
    /// The process start time in microseconds since the epoch.
    started: u64,
    window_id: WinID,
}

impl WindowKey {
    fn of(window: &Window, app: &Application) -> Option<Self> {
        let pid = window.pid().ok()?;
        Some(Self {
            bundle_id: app.bundle_id().unwrap_or_default(),
            pid,
            started: process_started(pid)?,
            window_id: window.id(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedTileOverrides {
    version: u32,
    /// Windows tiled against a floating rule. Always serialized (even when
    /// empty) so older engine versions reading this file still see the key.
    #[serde(default)]
    windows: Vec<WindowKey>,
    /// Windows floated against tiled defaults or rules. Omitted when empty and
    /// ignored by older engine versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    floating: Vec<WindowKey>,
}

#[derive(Debug, Default, Resource)]
pub struct TileOverrides {
    windows: HashMap<WindowKey, ManualPlacementOverride>,
    /// Where changes are saved. The mock harness has none.
    path: Option<PathBuf>,
}

impl TileOverrides {
    /// The overrides a previous run saved, without those of processes that
    /// have since exited.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from_path(xdg_state_file(TILE_OVERRIDES_FILE_NAME))
    }

    fn load_from_path(path: PathBuf) -> Self {
        let mut windows = HashMap::new();
        if let Some(saved) = fs::read_to_string(&path)
            .ok()
            .and_then(|data| serde_json::from_str::<SavedTileOverrides>(&data).ok())
            .filter(|saved| saved.version == SUPPORTED_VERSION)
        {
            for key in saved.windows {
                if process_started(key.pid) == Some(key.started) {
                    windows.insert(key, ManualPlacementOverride::Tile);
                }
            }
            for key in saved.floating {
                if process_started(key.pid) == Some(key.started) {
                    windows.insert(key, ManualPlacementOverride::Float);
                }
            }
        }
        Self {
            windows,
            path: Some(path),
        }
    }

    /// The user's persisted placement override for `window`, if any.
    pub(crate) fn get(
        &self,
        window: &Window,
        app: &Application,
    ) -> Option<ManualPlacementOverride> {
        if self.windows.is_empty() {
            return None;
        }
        WindowKey::of(window, app).and_then(|key| self.windows.get(&key).copied())
    }

    /// Whether the user has any persisted manual placement override (tile or
    /// float) for `window`.
    pub(crate) fn has_override(&self, window: &Window, app: &Application) -> bool {
        self.get(window, app).is_some()
    }

    /// Resolves whether `window` should float, applying any persisted user
    /// override over `rule_floating`.
    pub(crate) fn resolves_floating(
        &self,
        window: &Window,
        app: &Application,
        rule_floating: bool,
    ) -> bool {
        match self.get(window, app) {
            Some(ManualPlacementOverride::Float) => true,
            Some(ManualPlacementOverride::Tile) => false,
            None => rule_floating,
        }
    }

    /// Records a manual placement override (`Tile` or `Float`) for `window`.
    pub(crate) fn remember(
        &mut self,
        window: &Window,
        app: &Application,
        choice: ManualPlacementOverride,
    ) {
        if let Some(key) = WindowKey::of(window, app)
            && self.windows.insert(key, choice) != Some(choice)
        {
            self.save();
        }
    }

    /// Ends the override of the window `window_id`, which returned to its
    /// default placement or closed. The window server does not reuse a number
    /// while it runs.
    pub fn forget(&mut self, window_id: WinID) {
        let before = self.windows.len();
        self.windows
            .retain(|window, _| window.window_id != window_id);
        if self.windows.len() != before {
            self.save();
        }
    }

    /// Ends the overrides of every window of the process `pid`, which quit.
    pub fn forget_process(&mut self, pid: Pid) {
        let before = self.windows.len();
        self.windows.retain(|window, _| window.pid != pid);
        if self.windows.len() != before {
            self.save();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    fn save(&self) {
        if let Some(path) = &self.path {
            match self.write(path) {
                Ok(()) => debug!("Tile overrides saved to {}", path.display()),
                Err(err) => error!("Failed to save tile overrides to {}: {err}", path.display()),
            }
        }
    }

    fn write(&self, path: &Path) -> Result<(), std::io::Error> {
        let mut windows = Vec::new();
        let mut floating = Vec::new();
        for (key, &choice) in &self.windows {
            match choice {
                ManualPlacementOverride::Tile => windows.push(key.clone()),
                ManualPlacementOverride::Float => floating.push(key.clone()),
            }
        }
        let saved = SavedTileOverrides {
            version: SUPPORTED_VERSION,
            windows,
            floating,
        };
        write_json_atomic(path, &saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_key(window_id: WinID) -> WindowKey {
        let pid = i32::try_from(std::process::id()).expect("current pid fits i32");
        let started = process_started(pid).expect("current process has start time");
        WindowKey {
            bundle_id: "com.example.app".to_string(),
            pid,
            started,
            window_id,
        }
    }

    #[test]
    fn loads_legacy_file_without_floating_field() {
        let key = live_key(42);
        let path = std::env::temp_dir().join(format!(
            "paneru-tile-overrides-legacy-{}.json",
            std::process::id()
        ));
        let legacy = serde_json::json!({
            "version": 1,
            "windows": [&key],
        });
        fs::write(&path, legacy.to_string()).expect("writing legacy file");

        let loaded = TileOverrides::load_from_path(path.clone());
        let _ = fs::remove_file(&path);

        assert_eq!(
            loaded.windows.get(&key),
            Some(&ManualPlacementOverride::Tile)
        );
        assert_eq!(loaded.windows.len(), 1);
    }

    #[test]
    fn round_trips_tile_and_float_overrides_and_omits_empty_floating() {
        let tile_key = live_key(10);
        let float_key = live_key(20);
        let path = std::env::temp_dir().join(format!(
            "paneru-tile-overrides-roundtrip-{}.json",
            std::process::id()
        ));

        let mut overrides = TileOverrides {
            windows: HashMap::from([
                (tile_key.clone(), ManualPlacementOverride::Tile),
                (float_key.clone(), ManualPlacementOverride::Float),
            ]),
            path: Some(path.clone()),
        };
        overrides.save();

        let reloaded = TileOverrides::load_from_path(path.clone());
        assert_eq!(
            reloaded.windows.get(&tile_key),
            Some(&ManualPlacementOverride::Tile)
        );
        assert_eq!(
            reloaded.windows.get(&float_key),
            Some(&ManualPlacementOverride::Float)
        );

        overrides.forget(20);
        let raw = fs::read_to_string(&path).expect("reading saved json");
        let _ = fs::remove_file(&path);
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert!(parsed.get("windows").is_some());
        assert!(
            parsed.get("floating").is_none(),
            "empty floating list should be omitted for backward-compatible json"
        );
    }

    #[test]
    fn drops_exited_process_entries_on_load() {
        let mut stale_float = live_key(99);
        stale_float.started = stale_float.started.saturating_sub(1);
        let path = std::env::temp_dir().join(format!(
            "paneru-tile-overrides-stale-{}.json",
            std::process::id()
        ));
        let json = serde_json::json!({
            "version": 1,
            "windows": [],
            "floating": [stale_float],
        });
        fs::write(&path, json.to_string()).expect("writing stale file");

        let loaded = TileOverrides::load_from_path(path.clone());
        let _ = fs::remove_file(&path);
        assert!(loaded.windows.is_empty());
    }
}
