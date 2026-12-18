use arc_swap::{ArcSwap, Guard};
use bevy::ecs::resource::Resource;
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use objc2_core_foundation::{CFData, CFString};
use regex::Regex;
use serde::{Deserialize, Deserializer, de};
use std::{
    collections::HashMap,
    env,
    fs::{OpenOptions, create_dir_all, read_to_string},
    io::{ErrorKind, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::Duration,
};
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use std::{ffi::c_void, ptr::NonNull};
use stdext::function_name;
use tracing::{error, info, warn};

use self::decorations::{
    BorderRadiusOption, DescriptorStyle, IndicatorFormat, IndicatorStyle, MenubarOrientation,
};
use self::swipe::{SwipeGestureDirection, SwipeTarget};

#[cfg(test)]
use crate::commands::{MoveFocus, Operation, ResizeDirection, Side};
use crate::{
    commands::Command,
    errors::{Error, Result},
    manager::ProcessApi,
    platform::{Modifiers, macos_major_version},
};
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use crate::{
    platform::{CFStringRef, OSStatus},
    util::{AXUIWrapper, MacResult},
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SwipePagingConfig {
    pub enabled: bool,
    pub fingers: Option<usize>,
    pub direction: SwipeGestureDirection,
    pub page_distance_cm: f64,
    pub haptics: bool,
}

pub mod decorations;
pub mod padding;
pub mod snippet;
pub mod swipe;

/// A `LazyLock` that determines the path to the application's configuration file.
/// It checks the `PANERU_CONFIG` environment variable first, then standard XDG locations and user home directory.
/// A path in `PANERU_CONFIG` is final: when that file is missing, the default
/// configuration is created there instead of searching the other locations.
/// If no configuration file is found, a minimal one is created in the user's
/// XDG configuration directory so a fresh app installation can start with the
/// built-in defaults.
/// The TOML configuration file, if there is one to use. `None` when an
/// `init.lua` exists, since a script disables the TOML entirely (see
/// [`Config::defaults`]).
#[expect(
    clippy::panic,
    reason = "fatal startup failure when configuration file cannot be created"
)]
pub static CONFIGURATION_FILE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    #[cfg(feature = "lua")]
    if let Some(script) = discover_lua_file() {
        info!(
            "{}: {} is in charge; the TOML configuration is ignored",
            function_name!(),
            script.display()
        );
        return None;
    }
    if let Some(path) = explicit_configuration_file() {
        if create_configuration_file_at(&path).unwrap_or_else(|error| {
            panic!(
                "{}: Unable to create {}: {error}",
                function_name!(),
                path.display()
            )
        }) {
            info!("Created default configuration at {}", path.display());
        }
        return Some(path);
    }
    if let Some(path) = discover_configuration_file() {
        return Some(path);
    }
    Some(create_default_configuration_file().unwrap_or_else(|error| {
        panic!(
            "{}: Unable to create default configuration: {error}",
            function_name!()
        )
    }))
});

const DEFAULT_CONFIGURATION: &str = "# Paneru configuration\n\n[options]\n\n[bindings]\n";

fn default_config_path(filename: &str) -> std::io::Result<PathBuf> {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })?;

    Ok(config_home.join("paneru").join(filename))
}

fn create_default_file_at(path: &Path, content: &str, kind: &str) -> std::io::Result<bool> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{kind} path has no parent"),
        )
    })?;
    create_dir_all(parent)?;

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(content.as_bytes())?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn default_configuration_file() -> std::io::Result<PathBuf> {
    default_config_path("paneru.toml")
}

fn create_default_configuration_file() -> std::io::Result<PathBuf> {
    let path = default_configuration_file()?;
    if create_configuration_file_at(&path)? {
        info!("Created default configuration at {}", path.display());
    }
    Ok(path)
}

fn create_configuration_file_at(path: &Path) -> std::io::Result<bool> {
    create_default_file_at(path, DEFAULT_CONFIGURATION, "configuration")
}

/// The path in `PANERU_CONFIG`, when it is set and not empty.
fn explicit_configuration_file() -> Option<PathBuf> {
    explicit_configuration_path(env::var_os("PANERU_CONFIG"))
}

fn explicit_configuration_path(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// Finds the first existing configuration file from supported locations.
/// Unlike [`CONFIGURATION_FILE`], this does not panic when no file is found.
/// A path in `PANERU_CONFIG` is final: when that file is missing, this returns
/// `None` rather than a file from another location.
pub fn discover_configuration_file() -> Option<PathBuf> {
    if let Some(path) = explicit_configuration_file() {
        if path.exists() {
            return Some(path);
        }
        warn!(
            "{}: $PANERU_CONFIG is set to {}, but the file does not exist.",
            function_name!(),
            path.display()
        );
        return None;
    }

    let standard_paths = [
        env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".paneru")),
        env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".paneru.toml")),
    ];

    let xdg_dirs = xdg::BaseDirectories::with_prefix("paneru");
    let xdg_config_paths = xdg_dirs.find_config_files("paneru.toml");

    standard_paths
        .into_iter()
        .flatten()
        .chain(xdg_config_paths)
        .find(|path| path.exists())
}

/// The default Lua init script, written on first launch when no script exists so the
/// file watcher always has a concrete path to observe for hot reloading.
#[cfg(feature = "lua")]
const DEFAULT_LUA_SCRIPT: &str = "\
-- Paneru Lua configuration (hot-reloaded on save).
--
-- Hook into window-manager events:
--   paneru.on(\"window_focused\", function(e) paneru.log(\"focused \" .. e.window_id) end)
--
-- Bind keys to commands (chord syntax matches [bindings]):
--   paneru.bind(\"alt - b\", \"window balance\")
--
-- ...or to a function. Handlers are given the whole layout as a value they can
-- transform; nothing moves until you return one, so computing a layout and
-- discarding it costs nothing. See CONFIGURATION.md.
--   paneru.bind(\"alt - j\", function(ws)
--     return ws:focus(ws:east(ws:focused()))
--   end)
";

#[cfg(feature = "lua")]
fn default_lua_file() -> std::io::Result<PathBuf> {
    default_config_path("init.lua")
}

/// Finds the first existing Lua init script from supported locations, mirroring
/// [`discover_configuration_file`]. Honors `$PANERU_LUA` first.
#[cfg(feature = "lua")]
pub fn discover_lua_file() -> Option<PathBuf> {
    if let Ok(path_str) = env::var("PANERU_LUA") {
        let path = PathBuf::from(path_str);
        if path.exists() {
            return Some(path);
        }
        warn!(
            "{}: $PANERU_LUA is set to {}, but the file does not exist. Falling back to default locations.",
            function_name!(),
            path.display()
        );
    }

    let standard_paths = [env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".paneru.lua"))];

    let xdg_dirs = xdg::BaseDirectories::with_prefix("paneru");
    let xdg_paths = xdg_dirs.find_config_files("init.lua");

    standard_paths
        .into_iter()
        .flatten()
        .chain(xdg_paths)
        .find(|path| path.exists())
}

/// Returns the path to the Lua init script, creating a default one at the XDG
/// location if none exists.
///
/// Returns `Ok(None)` instead if a `paneru.toml` already exists: planting a
/// script beside an existing TOML would silently override it (see
/// [`CONFIGURATION_FILE`]).
#[cfg(feature = "lua")]
pub fn ensure_lua_file() -> std::io::Result<Option<PathBuf>> {
    if let Some(path) = discover_lua_file() {
        return Ok(Some(path));
    }
    if let Some(toml) = discover_configuration_file() {
        info!(
            "{}: {} is the active configuration; not creating a default init.lua",
            function_name!(),
            toml.display()
        );
        return Ok(None);
    }
    let path = default_lua_file()?;
    if create_lua_file_at(&path)? {
        info!("Created default Lua script at {}", path.display());
    }
    Ok(Some(path))
}

#[cfg(feature = "lua")]
fn create_lua_file_at(path: &Path) -> std::io::Result<bool> {
    create_default_file_at(path, DEFAULT_LUA_SCRIPT, "Lua script")
}

/// Legacy top-level `[options]` keys that have moved to dedicated `[padding]`,
/// `[decorations]`, and `[swipe]` sub-tables.
pub(crate) const DEPRECATED_OPTION_KEYS: [&str; 16] = [
    "padding_top",
    "padding_bottom",
    "padding_left",
    "padding_right",
    "dim_inactive_windows",
    "dim_inactive_color",
    "border_active_window",
    "border_color",
    "border_opacity",
    "border_width",
    "border_radius",
    "swipe_gesture_fingers",
    "swipe_gesture_direction",
    "continuous_swipe",
    "swipe_sensitivity",
    "swipe_deceleration",
];

/// Returns the list of deprecated top-level `[options]` keys present in a TOML config.
pub fn deprecated_options_in_input(input: &str) -> Result<Vec<String>> {
    let value: toml::Value = toml::from_str(input)?;
    let Some(options) = value.get("options").and_then(toml::Value::as_table) else {
        return Ok(Vec::new());
    };

    Ok(DEPRECATED_OPTION_KEYS
        .into_iter()
        .filter(|key| options.contains_key(*key))
        .map(str::to_string)
        .collect())
}

/// Returns deprecated top-level `[options]` keys present in the config file.
pub fn deprecated_options_in_file(path: &Path) -> Result<Vec<String>> {
    let input = read_to_string(path)?;
    deprecated_options_in_input(&input)
}

/// Parses a command argument vector into a [`Command`] (e.g. `["window",
/// "focus", "east"]`), mapping the shared vocabulary crate's parse error into
/// this crate's configuration error.
pub fn parse_command(argv: &[&str]) -> Result<Command> {
    crate::types::commands::parse_command(argv)
        .map_err(|err| Error::InvalidConfig(format!("{}: {err}", function_name!())))
}

/// `Config` manages the application's configuration, including options, keybindings, and window-specific parameters.
/// It provides methods for loading, reloading, and querying configuration settings.
#[derive(Clone, Debug, Resource)]
pub struct Config {
    inner: Arc<ArcSwap<InnerConfig>>,
    reload_generation: Arc<AtomicU64>,
}

impl Config {
    /// Creates a new `Config` instance by loading the configuration from the specified path.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(Self)` if the configuration is loaded successfully, otherwise `Err(Error)` with an error message.
    pub fn new(path: &Path) -> Result<Self> {
        let input = read_to_string(path)?;
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(&input)?)),
            reload_generation: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The configuration with every option left at its default, used when
    /// there is no TOML file (e.g. a Lua-only setup; see [`CONFIGURATION_FILE`]).
    /// Parses the same text the generated stub would contain.
    pub fn defaults() -> Result<Self> {
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(
                DEFAULT_CONFIGURATION,
            )?)),
            reload_generation: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Loads `path` if there is one, otherwise falls back to the defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(path) => Self::new(path),
            None => Self::defaults(),
        }
    }

    /// Reloads the configuration from the specified path, updating the internal options and keybindings.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the new configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the configuration is reloaded successfully, otherwise `Err(Error)` with an error message.
    pub fn reload_config(&mut self, path: &Path) -> Result<()> {
        let input = read_to_string(path)?;
        let new = InnerConfig::new(&input)?;
        self.inner.store(Arc::new(new));
        self.mark_reloaded();
        Ok(())
    }

    /// Atomically adopts another config's inner data via a lock-free
    /// `ArcSwap::store`, so every shared handle to this `Config` observes the
    /// new settings. Used by the Lua hot-reload path.
    #[cfg(feature = "lua")]
    pub(crate) fn replace_inner_from(&self, other: &Config) {
        self.inner.store(other.inner.load_full());
    }

    /// Records that this config was reloaded after startup so live-reload
    /// systems distinguish reloads from initial resource insertion.
    pub fn mark_reloaded(&self) {
        self.reload_generation.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Monotonic count of reloads applied to this `Config` since startup.
    pub(crate) fn reload_generation(&self) -> u64 {
        self.reload_generation.load(AtomicOrdering::Relaxed)
    }

    /// Returns a read guard to the inner `InnerConfig` for read-only access.
    ///
    /// # Returns
    ///
    /// A `Guard<Arc<InnerConfig>>` allowing read access to `InnerConfig`.
    fn inner(&self) -> Guard<Arc<InnerConfig>> {
        self.inner.load()
    }

    #[cfg(any(test, feature = "test-support", feature = "lua"))]
    #[must_use]
    pub fn options(&self) -> MainOptions {
        self.inner().options.clone()
    }

    pub fn has_animation_speed(&self) -> bool {
        self.inner()
            .options
            .animation_speed
            .is_some_and(|speed| speed.is_finite() && speed > 0.0)
    }

    // Scales window motion duration (higher is shorter, not pixels per
    // second; unset = instant with no animation). Ordinary moves and slides
    // follow the critically damped spring in `ecs::ease` (~237 ms * 14 /
    // speed), while `ResizeMotion` uses a shorter quartic ease-out
    // (`120 ms * 14 / speed`).
    pub fn animation_speed(&self) -> f64 {
        self.inner()
            .options
            .animation_speed
            .filter(|speed| speed.is_finite() && *speed > 0.0)
            // If unset or non-positive/non-finite, set it to something high,
            // so the move happens immediately, effectively disabling animation.
            .unwrap_or(1_000_000.0)
    }

    /// Finds a keybinding matching the given `keycode` and `modifier` mask.
    ///
    /// # Arguments
    ///
    /// * `keycode` - The raw key code of the keybinding to find.
    /// * `mask` - The modifier mask (e.g., `Alt`, `Shift`, `Cmd`, `Ctrl`) of the keybinding.
    ///
    /// # Returns
    ///
    /// `Some(Command)` if a matching keybinding is found, otherwise `None`.
    pub fn find_keybind(&self, keycode: u8, mask: Modifiers) -> Option<Command> {
        let config = self.inner();
        config
            .bindings
            .values()
            .flat_map(|binds| binds.all())
            .find_map(|bind| {
                (bind.code == keycode && bind.modifiers.matches(mask))
                    .then_some(bind.command.clone())
            })
    }

    /// Finds window properties for a window.
    /// It iterates through configured window parameters and returns all matching rules,
    /// ordered from narrowest (most specific) to broadest, breaking ties by the order
    /// the rules appear in configuration.
    /// A rule matches when its title regex matches and each of its bundle ID, role,
    /// subrole, and accessibility identifier (if set) equals the window's. A rule's
    /// role, subrole, or identifier never matches a window that reports none.
    ///
    /// # Arguments
    ///
    /// * `title` - The title of the window to match.
    /// * `bundle_id` - The bundle identifier of the application owning the window.
    /// * `role` - The window's accessibility role, if it reports one.
    /// * `subrole` - The window's accessibility subrole, if it reports one.
    /// * `identifier` - The window's accessibility identifier (`AXIdentifier`), if it reports one.
    ///
    /// # Returns
    ///
    /// A `Vec<WindowParams>` containing all matching window rules in precedence order.
    pub fn find_window_properties(
        &self,
        title: &str,
        bundle_id: &str,
        role: Option<&str>,
        subrole: Option<&str>,
        identifier: Option<&str>,
    ) -> Vec<WindowParams> {
        let mut matched = self
            .inner()
            .windows
            .as_ref()
            .map(|windows| {
                windows
                    .iter()
                    .map(|(_, params)| params)
                    .filter(|params| {
                        let bundle_match =
                            params.bundle_id.as_ref().map(|id| id.as_str() == bundle_id);
                        let role_match = params.role.as_deref().map(|r| Some(r) == role);
                        let subrole_match = params.subrole.as_deref().map(|s| Some(s) == subrole);
                        let identifier_match = params
                            .identifier
                            .as_deref()
                            .map(|id| Some(id) == identifier);
                        bundle_match.is_none_or(|m| m)
                            && role_match.is_none_or(|m| m)
                            && subrole_match.is_none_or(|m| m)
                            && identifier_match.is_none_or(|m| m)
                            && params.title.is_match(title)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Stable sort preserves configuration order for equally specific rules.
        matched.sort_by_key(|a| std::cmp::Reverse(a.specificity()));
        matched
    }

    /// Returns `true` if any window rule for the given bundle ID requests that the
    /// process be forcibly managed even when macOS reports it as unobservable.
    pub fn should_force_manage_process(&self, process: &dyn ProcessApi) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            let Some(bundle_id) = process.bundle_id() else {
                return false;
            };
            windows.iter().any(|(_, params)| {
                params
                    .bundle_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == bundle_id)
                    && params.manage.is_some_and(|manage| manage)
            })
        })
    }

    pub fn sliver_height(&self) -> f64 {
        self.inner()
            .options
            .sliver_height
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
            .clamp(0.1, 1.0)
    }

    pub fn sliver_width(&self) -> i32 {
        i32::from(self.inner().options.sliver_width.unwrap_or(5)).max(1)
    }

    pub fn edge_padding(&self) -> (i32, i32, i32, i32) {
        let config = self.inner();
        let o = &config.options;
        let p = config.padding.as_ref();
        (
            i32::from(p.and_then(|p| p.top).or(o.padding_top).unwrap_or(0)),
            i32::from(p.and_then(|p| p.right).or(o.padding_right).unwrap_or(0)),
            i32::from(p.and_then(|p| p.bottom).or(o.padding_bottom).unwrap_or(0)),
            i32::from(p.and_then(|p| p.left).or(o.padding_left).unwrap_or(0)),
        )
    }

    pub fn preset_column_widths(&self) -> Vec<f64> {
        sanitize_presets(&self.inner().options.preset_column_widths)
    }

    pub fn preset_stack_heights(&self) -> Vec<f64> {
        sanitize_presets(&self.inner().options.preset_stack_heights)
    }

    pub fn swipe_gesture_direction(&self) -> SwipeGestureDirection {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.direction.clone())
            .or_else(|| config.options.swipe_gesture_direction.clone())
            .unwrap_or(SwipeGestureDirection::Natural)
    }

    pub fn swipe_gesture_fingers(&self) -> Option<usize> {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.fingers_count)
            .or(config.options.swipe_gesture_fingers)
    }

    pub fn swipe_gesture_paging(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.paging)
            .unwrap_or(false)
    }

    pub fn swipe_gesture_page_distance_cm(&self) -> f64 {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.page_distance_cm)
            .unwrap_or(2.0)
    }

    pub fn swipe_gesture_window_landing(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.window_landing)
            .unwrap_or(false)
    }

    pub fn swipe_gesture_target(&self) -> SwipeTarget {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.target)
            .unwrap_or_default()
    }

    pub fn swipe_gesture_haptics(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.haptics)
            .unwrap_or(true)
    }

    pub(crate) fn swipe_paging_config(&self) -> SwipePagingConfig {
        SwipePagingConfig {
            enabled: self.swipe_gesture_paging(),
            fingers: self.swipe_gesture_fingers(),
            direction: self.swipe_gesture_direction(),
            page_distance_cm: self.swipe_gesture_page_distance_cm(),
            haptics: self.swipe_gesture_haptics(),
        }
    }

    pub fn swipe_vertical(&self) -> bool {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.vertical)
            // Enabled by default
            .is_none_or(|vertical| vertical)
    }

    pub fn has_dim_inactive_color(&self) -> bool {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .is_some()
            || config.options.dim_inactive_color.is_some()
    }

    pub fn dim_inactive_opacity(&self) -> f32 {
        let config = self.inner();
        let color = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .or(config.options.dim_inactive_color.as_ref());
        if color.is_none() {
            return 0.0;
        }
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.opacity)
            .or(config.options.dim_inactive_windows)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    pub fn dim_inactive_color(&self) -> (f64, f64, f64) {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_deref())
            .or(config.options.dim_inactive_color.as_deref())
            .map_or((0.0, 0.0, 0.0), parse_hex_color)
    }

    pub fn border_active_window(&self) -> bool {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.enabled)
            .or(config.options.border_active_window)
            .unwrap_or(false)
    }

    pub fn border_color(&self, is_dark: bool) -> (f64, f64, f64) {
        let config = self.inner();
        let border = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref());
        border
            .filter(|_| is_dark)
            .and_then(|border| border.color_night.as_deref())
            .or(border.and_then(|border| border.color.as_deref()))
            .or(config.options.border_color.as_deref())
            .map_or((1.0, 1.0, 1.0), parse_hex_color)
    }

    pub fn border_opacity(&self) -> f64 {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.opacity)
            .or(config.options.border_opacity)
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    pub fn border_width(&self) -> f64 {
        let config = self.inner();
        config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.width)
            .or(config.options.border_width)
            .filter(|v| v.is_finite())
            .unwrap_or(2.0)
            .max(0.0)
    }

    pub fn border_radius(&self) -> BorderRadiusOption {
        let config = self.inner();
        match config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.active.as_ref())
            .and_then(|active| active.border.as_ref())
            .and_then(|border| border.radius.clone())
            .or(config.options.border_radius.clone())
            .unwrap_or(BorderRadiusOption::Auto)
        {
            BorderRadiusOption::Auto if macos_major_version() >= 26 => BorderRadiusOption::Auto,
            BorderRadiusOption::Value(value) if value.is_finite() => {
                BorderRadiusOption::Value(value.max(0.0))
            }
            BorderRadiusOption::Value(_) | BorderRadiusOption::Auto => {
                BorderRadiusOption::Value(10.0)
            }
        }
    }

    pub fn menubar_height(&self) -> Option<i32> {
        self.inner().options.menubar_height.map(i32::from)
    }

    pub fn swipe_sensitivity(&self) -> f64 {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.sensitivity)
            .or(config.options.swipe_sensitivity)
            .filter(|v| v.is_finite())
            .unwrap_or(0.35)
            .clamp(0.1, 2.0)
    }

    pub fn continuous_swipe(&self) -> bool {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.continuous)
            .or(config.options.continuous_swipe)
            // Default: true (enabled).
            .unwrap_or(true)
    }

    pub fn swipe_deceleration(&self) -> f64 {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.deceleration)
            .or(config.options.swipe_deceleration)
            .filter(|v| v.is_finite())
            .unwrap_or(4.0)
            .clamp(1.0, 10.0)
    }

    pub fn mouse_resize_modifier(&self) -> Option<Modifiers> {
        self.inner().options.mouse_resize_modifier
    }

    pub fn restore_enabled(&self) -> bool {
        self.inner()
            .restore
            .as_ref()
            .and_then(|restore| restore.enabled)
            .unwrap_or(true)
    }

    pub fn restore_startup_grace(&self) -> Duration {
        Duration::from_millis(
            self.inner()
                .restore
                .as_ref()
                .and_then(|restore| restore.startup_grace_ms)
                .unwrap_or(2000),
        )
    }

    pub fn restore_missing_windows(&self) -> MissingWindowBehavior {
        self.inner()
            .restore
            .as_ref()
            .and_then(|restore| restore.missing_windows)
            .unwrap_or(MissingWindowBehavior::Ignore)
    }

    pub fn swipe_scroll_modifier(&self) -> Modifiers {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.modifier)
            .unwrap_or(Modifiers::ALT)
    }

    pub fn swipe_scroll_vertical_modifier(&self) -> Option<Modifiers> {
        let config = self.inner();
        config
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.vertical_modifier)
    }

    pub fn swipe_scroll_window_step(&self) -> bool {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.scroll.as_ref())
            .and_then(|scroll| scroll.window_step)
            .unwrap_or(false)
    }

    pub fn window_dim_ratio(&self, is_dark: bool) -> Option<f32> {
        let config = self.inner();
        if config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.color.as_ref())
            .is_some()
            || config.options.dim_inactive_color.is_some()
        {
            // This is not our dimming - it's the color one.
            return None;
        }

        let dim = config
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref());

        if is_dark {
            dim.and_then(|d| d.opacity_night)
                .or(dim.and_then(|d| d.opacity))
                .or(config.options.dim_inactive_windows)
        } else {
            dim.and_then(|d| d.opacity)
                .or(config.options.dim_inactive_windows)
        }
    }

    pub fn dim_floating_windows(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.inactive.as_ref())
            .and_then(|inactive| inactive.dim.as_ref())
            .and_then(|dim| dim.dim_floating)
            .unwrap_or(false)
    }

    /// Returns the allowed hidden fraction of a window before a focus change
    /// forces it into view. 0.0 = always bring into view (eager),
    /// 1.0 = never move unless fully invisible (lazy). Default: 0.0.
    pub fn window_hidden_ratio(&self) -> f64 {
        self.inner()
            .options
            .window_hidden_ratio
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    pub fn window_resize_cycle(&self) -> bool {
        self.inner().options.window_resize_cycle.unwrap_or(true)
    }

    /// The share of the display that one step resize adds or removes, five
    /// percentage points unless the option holds a ratio above 0 and up to 1.
    pub fn window_resize_step(&self) -> f64 {
        self.inner()
            .options
            .window_resize_step
            .filter(|step| step.is_finite() && *step > 0.0 && *step <= 1.0)
            .unwrap_or(0.05)
    }

    /// The share of the display's tiling area that a window opening while the
    /// engine runs starts at, when the option holds a ratio above 0 and up to 1.
    /// Without it, such a window keeps the width it opened with.
    pub fn new_window_width(&self) -> Option<f64> {
        self.inner()
            .options
            .new_window_width
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0 && *ratio <= 1.0)
    }

    pub fn display_layout_policy(&self) -> DisplayLayoutPolicy {
        self.inner()
            .options
            .display_layout_policy
            .unwrap_or_default()
    }

    pub fn portable_display_transfer(&self) -> bool {
        self.inner()
            .options
            .portable_display_transfer
            .unwrap_or(false)
    }

    /// How many windows one stack holds, before capping at what fits on a
    /// display (see `effective_stack_limit`).
    pub fn stack_limit(&self) -> StackLimit {
        self.inner().options.stack_limit.unwrap_or_default()
    }

    /// Which side of its stack a stacked window opens on when it is maximized.
    pub fn maximized_window_side(&self) -> MaximizedWindowSide {
        self.inner()
            .options
            .maximized_window_side
            .unwrap_or_default()
    }

    /// Which adjacent column receives focus when the focused window closes or
    /// its app quits.
    pub fn focus_on_close(&self) -> FocusOnClose {
        self.inner().options.focus_on_close.unwrap_or_default()
    }

    pub fn auto_center(&self) -> bool {
        self.inner()
            .options
            .auto_center
            .is_some_and(|center| center)
    }

    pub fn horizontal_mouse_warp(&self) -> Option<i16> {
        self.inner().options.horizontal_mouse_warp
    }

    /// Miri keeps pointer movement from changing focus, so it defaults to `false`.
    pub fn focus_follows_mouse(&self) -> bool {
        self.inner().options.focus_follows_mouse.unwrap_or(false)
    }

    /// Miri keeps keyboard commands from moving the pointer, so it defaults to `false`.
    pub fn mouse_follows_focus(&self) -> bool {
        self.inner().options.mouse_follows_focus.unwrap_or(false)
    }

    pub fn horizontal_mouse_warp_offset(&self) -> i32 {
        self.inner()
            .options
            .horizontal_mouse_warp_offset
            .unwrap_or(0)
    }

    pub fn horizontal_mouse_warp_lowest_below(&self) -> bool {
        self.inner()
            .options
            .horizontal_mouse_warp_lowest_below
            .unwrap_or(false)
    }

    pub fn reap_empty_workspaces(&self) -> bool {
        self.inner()
            .options
            .reap_empty_workspaces
            .is_some_and(|reap| reap)
    }

    pub fn shared_edge_slices(&self) -> bool {
        self.inner().options.shared_edge_slices.unwrap_or(false)
    }

    pub fn slide_window_pictures(&self) -> bool {
        self.inner().options.slide_window_pictures.unwrap_or(false)
    }

    pub fn native_tabs_enabled(&self) -> bool {
        !self
            .inner()
            .options
            .disable_native_tabs
            .is_some_and(|disabled| disabled)
    }

    pub fn workspace_menu_status(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.workspace_menu_status)
            .is_none_or(|enabled| enabled)
    }

    /// Returns `true` if switching strips flashes the virtual workspace number.
    /// Miri turns virtual workspaces off, so it defaults to `false`.
    pub fn workspace_popup_status(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.workspace_popup_status)
            .is_some_and(|enabled| enabled)
    }

    pub fn virtual_workspace_animations(&self) -> bool {
        self.inner()
            .options
            .virtual_workspace_animations
            .is_some_and(|enabled| enabled)
    }

    /// The configured number of virtual workspaces, which scripts can read.
    /// The engine keeps one strip per native Space, so it creates no others.
    #[cfg_attr(not(feature = "lua"), allow(dead_code))]
    pub fn default_workspaces(&self) -> u32 {
        self.inner().default_workspaces.unwrap_or(1).max(1)
    }

    #[cfg_attr(not(feature = "lua"), allow(dead_code))]
    pub fn insert_windows_mid_strip(&self) -> bool {
        // Default is disabled: appending to the end of the strip is the
        // expected behaviour, especially when moving several windows.
        self.inner()
            .options
            .insert_windows_mid_strip
            .is_some_and(|enabled| enabled)
    }

    #[cfg_attr(not(feature = "lua"), allow(dead_code))]
    pub fn create_workspace_automatically(&self) -> bool {
        self.inner()
            .options
            .create_virtual_workspace_automatically
            .is_some_and(|enabled| enabled)
    }
    pub fn menubar_visible(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.visible)
            .unwrap_or(true)
    }

    pub fn menubar_enabled(&self) -> bool {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.enabled)
            .is_none_or(|enabled| enabled)
    }

    pub fn menubar_orientation(&self) -> MenubarOrientation {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.orientation)
            .unwrap_or(MenubarOrientation::Default)
    }
    pub fn menubar_gradient(&self) -> Vec<(f64, f64, f64)> {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.colors.as_ref())
            .into_iter()
            .flatten()
            .filter_map(|hex_string| resolve_menubar_color(hex_string))
            .collect()
    }
    /// True when at least one menubar colour is an explicit hex stop rather than
    /// the empty-string system-appearance sentinel.
    pub fn menubar_has_external_gradient(&self) -> bool {
        !self.menubar_gradient().is_empty()
    }
    pub fn menubar_gradient_angle(&self) -> f64 {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.angle)
            .unwrap_or(90.0)
    }
    pub fn menubar_descriptor_style(&self) -> DescriptorStyle {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.style)
            .unwrap_or(DescriptorStyle::Symbol)
    }
    pub fn menubar_descriptor_text(&self) -> String {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.text.clone())
            .unwrap_or(String::from("VW"))
    }
    pub fn menubar_descriptor_symbol(&self) -> String {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.descriptor.as_ref())
            .and_then(|descriptor_options| descriptor_options.symbol.clone())
            .unwrap_or(String::from("fish.fill"))
    }
    pub fn menubar_indicator_style(&self) -> IndicatorStyle {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.style)
            .unwrap_or(IndicatorStyle::Mono)
    }
    pub fn menubar_indicator_format(&self) -> IndicatorFormat {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.format)
            .unwrap_or(IndicatorFormat::Default)
    }
    pub fn menubar_indicator_font_size(&self) -> f64 {
        const DEFAULT_FONT_SIZE: f64 = 13.0;
        const MIN_FONT_SIZE: f64 = 1.0;
        const MAX_FONT_SIZE: f64 = 24.0;
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.font_size)
            .filter(|font_size| font_size.is_finite())
            .unwrap_or(DEFAULT_FONT_SIZE)
            .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    }
    pub fn menubar_indicator_active_character(&self) -> char {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.active_character)
            .unwrap_or('☉')
    }
    pub fn menubar_indicator_inactive_character(&self) -> char {
        self.inner()
            .decorations
            .as_ref()
            .and_then(|decorations| decorations.menu.as_ref())
            .and_then(|menubar| menubar.indicator.as_ref())
            .and_then(|indicator| indicator.inactive_character)
            .unwrap_or('○')
    }
}

fn resolve_menubar_color(hex: &str) -> Option<(f64, f64, f64)> {
    (!hex.is_empty()).then(|| parse_hex_color(hex))
}

fn parse_hex_color(hex: &str) -> (f64, f64, f64) {
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.len() != 6 || !hex.is_ascii() {
        return (1.0, 1.0, 1.0);
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(255);
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(255);
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(255);
    (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    )
}

impl Default for Config {
    /// Returns a default `Config` instance with an empty `InnerConfig`.
    fn default() -> Self {
        Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::default())),
            reload_generation: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl TryFrom<&str> for Config {
    type Error = crate::errors::Error;

    fn try_from(input: &str) -> std::result::Result<Self, Self::Error> {
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(input)?)),
            reload_generation: Arc::new(AtomicU64::new(0)),
        })
    }
}

impl From<(MainOptions, Vec<WindowParams>)> for Config {
    fn from((options, params): (MainOptions, Vec<WindowParams>)) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig {
                options,
                windows: Some(
                    params
                        .into_iter()
                        .enumerate()
                        .map(|(nr, param)| (format!("param{nr}"), param))
                        .collect(),
                ),
                ..Default::default()
            })),
            reload_generation: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum OneOrMore {
    Single(Keybinding),
    Multiple(Vec<Keybinding>),
}

impl OneOrMore {
    fn all(&self) -> Vec<&Keybinding> {
        match self {
            OneOrMore::Single(one) => vec![one],
            OneOrMore::Multiple(many) => many.iter().collect::<Vec<_>>(),
        }
    }

    fn all_mut(&mut self) -> Vec<&mut Keybinding> {
        match self {
            OneOrMore::Single(one) => vec![one],
            OneOrMore::Multiple(many) => many.iter_mut().collect::<Vec<_>>(),
        }
    }

    fn retain(&mut self, keep: impl FnMut(&mut Keybinding) -> bool) {
        let mut many = match std::mem::replace(self, OneOrMore::Multiple(Vec::new())) {
            OneOrMore::Single(one) => vec![one],
            OneOrMore::Multiple(many) => many,
        };
        many.retain_mut(keep);
        *self = OneOrMore::Multiple(many);
    }
}

/// Deserializes `[windows]` entries as an ordered list so equally specific rules
/// break ties deterministically in the order they appear in configuration.
fn deserialize_ordered_windows<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<(String, WindowParams)>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OrderedWindowsVisitor;

    impl<'de> de::Visitor<'de> for OrderedWindowsVisitor {
        type Value = Vec<(String, WindowParams)>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a map of window rules")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: de::MapAccess<'de>,
        {
            let mut entries = Vec::new();
            while let Some((key, value)) = map.next_entry()? {
                entries.push((key, value));
            }
            Ok(entries)
        }
    }

    struct OptionOrderedWindowsVisitor;

    impl<'de> de::Visitor<'de> for OptionOrderedWindowsVisitor {
        type Value = Option<Vec<(String, WindowParams)>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an optional map of window rules")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer
                .deserialize_map(OrderedWindowsVisitor)
                .map(Some)
        }

        fn visit_map<A>(self, map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: de::MapAccess<'de>,
        {
            OrderedWindowsVisitor.visit_map(map).map(Some)
        }
    }

    deserializer.deserialize_option(OptionOrderedWindowsVisitor)
}

/// `InnerConfig` holds the actual configuration data parsed from a file, including options, keybindings, and window parameters.
/// It is typically accessed via an `Arc<RwLock<InnerConfig>>` within the `Config` struct.
#[derive(Deserialize, Debug, Default)]
struct InnerConfig {
    // Defaulted so a config may omit these; otherwise serde requires them.
    #[serde(default)]
    options: MainOptions,
    #[serde(default)]
    bindings: HashMap<String, OneOrMore>,
    #[serde(default, deserialize_with = "deserialize_ordered_windows")]
    windows: Option<Vec<(String, WindowParams)>>,
    decorations: Option<decorations::DecorationsOptions>,
    default_workspaces: Option<u32>,
    swipe: Option<swipe::SwipeOptions>,
    padding: Option<padding::PaddingOptions>,
    restore: Option<RestoreOptions>,
}

impl InnerConfig {
    /// Creates a new `InnerConfig` by reading and parsing the configuration file from the specified `path`.
    ///
    /// # Arguments
    ///
    /// * `path` - A reference to the path of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(InnerConfig)` if the configuration is parsed successfully, otherwise `Err(Error)` with an error message.
    fn new(input: &str) -> Result<InnerConfig> {
        InnerConfig::parse_config(input)
    }

    /// Parses the configuration from a string `input`.
    /// It populates the `code` and `command` fields of `Keybinding` by looking up virtual keys and literal keycodes.
    ///
    /// # Arguments
    ///
    /// * `input` - The string content of the configuration file.
    ///
    /// # Returns
    ///
    /// `Ok(InnerConfig)` if the parsing is successful, otherwise `Err(Error)` with an error message.
    fn parse_config(input: &str) -> Result<InnerConfig> {
        let config: InnerConfig = toml::from_str(input)?;
        if !config.needs_virtual_keys() {
            return Ok(config);
        }

        let virtual_keys = keymap_for_config_parsing();
        Self::parse_config_with_virtual_keys(input, &virtual_keys)
    }

    fn parse_config_with_virtual_keys(
        input: &str,
        virtual_keys: &[(String, u8)],
    ) -> Result<InnerConfig> {
        let mut config: InnerConfig = toml::from_str(input)?;

        config.bindings.retain(|command, bindings| {
            let argv = command.split('_').collect::<Vec<_>>();
            if bindings.all().is_empty() {
                return false;
            }
            let Ok(parsed_command) = parse_command(&argv) else {
                warn!("{}: ignoring unknown command '{command}'", function_name!());
                return false;
            };
            for binding in bindings.all_mut() {
                binding.command = parsed_command.clone();
            }
            // A binding keeps the deserialized code 0 until its key resolves, and
            // 0 is the A key, so a binding whose key name is unknown must go.
            bindings.retain(|binding| {
                if let Some(code) = keycode_for_key_name(&binding.key, virtual_keys) {
                    binding.code = code;
                    info!("bind: {binding:?}");
                    true
                } else {
                    error!("{}: invalid key '{}'", function_name!(), &binding.key);
                    false
                }
            });
            true
        });

        // Resolve passthrough keybinding strings into (keycode, modifiers) pairs.
        if let Some(windows) = &mut config.windows {
            for (_, params) in windows.iter_mut() {
                for input in &params.bindings_passthrough {
                    match resolve_keybinding_str(input, virtual_keys) {
                        Ok(pair) => params.parsed_passthrough.push(pair),
                        Err(err) => error!("passthrough: {err}"),
                    }
                }
            }
        }

        Ok(config)
    }

    fn needs_virtual_keys(&self) -> bool {
        !self.bindings.is_empty()
            || self.windows.as_ref().is_some_and(|windows| {
                windows
                    .iter()
                    .any(|(_, params)| !params.bindings_passthrough.is_empty())
            })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum MissingWindowBehavior {
    Ignore,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct RestoreOptions {
    pub enabled: Option<bool>,
    pub startup_grace_ms: Option<u64>,
    pub missing_windows: Option<MissingWindowBehavior>,
}

/// `MainOptions` represents the primary configuration options for the window manager.
/// These options control various behaviors such as mouse focus, gesture recognition, and window animation.
#[derive(Deserialize, Clone, Debug, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MainOptions {
    /// Enables or disables focus follows mouse behavior.
    pub focus_follows_mouse: Option<bool>,
    /// Enables or disables mouse follows focus behavior.
    pub mouse_follows_focus: Option<bool>,
    /// Warps the mouse to the closest screen when at the edge.
    pub horizontal_mouse_warp: Option<i16>,
    /// Vertical pixel offset applied to the warp landing position, signed by
    /// warp direction. Use to compensate for physical desk arrangement
    /// differing from the macOS arrangement (e.g. portrait monitor sitting
    /// higher or lower than the laptop). When warping downward (target below
    /// source) the offset is added; when warping upward, subtracted.
    pub horizontal_mouse_warp_offset: Option<i32>,
    /// Keeps the lowest display below a horizontal warp row rather than in it.
    pub horizontal_mouse_warp_lowest_below: Option<bool>,
    /// A list of preset column widths (as ratios) used for resizing windows.
    #[serde(default = "default_preset_column_widths")]
    pub preset_column_widths: Vec<f64>,
    /// A list of preset heights (as ratios of the viewport) used when resizing
    /// a window vertically inside a stack.
    #[serde(default = "default_preset_stack_heights")]
    pub preset_stack_heights: Vec<f64>,
    /// Scales window motion durations (higher is shorter, not pixels per
    /// second). At `14`, moves follow a ~237 ms spring and column resizes a
    /// 120 ms ease-out; unset means instant moves without animation.
    pub animation_speed: Option<f64>,
    /// Automatically center the window when switching focus with keyboard.
    pub auto_center: Option<bool>,
    /// Height of off-screen window slivers as a ratio (0.0–1.0) of the display height.
    /// Lower values hide the window's corner radius at screen edges.
    /// Default: 1.0 (full height).
    pub sliver_height: Option<f64>,
    /// Width of off-screen window slivers in pixels.
    /// Default: 5 pixels.
    pub sliver_width: Option<u16>,
    /// Legacy top-level padding (deprecated; use `[padding]`).
    pub padding_top: Option<u16>,
    pub padding_bottom: Option<u16>,
    pub padding_left: Option<u16>,
    pub padding_right: Option<u16>,
    /// Legacy top-level dim options (deprecated; use `[decorations.inactive.dim]`).
    pub dim_inactive_windows: Option<f32>,
    pub dim_inactive_color: Option<String>,
    /// Legacy top-level border options (deprecated; use `[decorations.active.border]`).
    pub border_active_window: Option<bool>,
    pub border_color: Option<String>,
    pub border_opacity: Option<f64>,
    pub border_width: Option<f64>,
    #[serde(
        default,
        deserialize_with = "decorations::deserialize_border_radius_option"
    )]
    pub border_radius: Option<BorderRadiusOption>,
    /// Legacy top-level swipe options (deprecated; use `[swipe]`).
    pub swipe_gesture_fingers: Option<usize>,
    pub swipe_gesture_direction: Option<SwipeGestureDirection>,

    #[allow(dead_code)]
    pub continuous_swipe: Option<bool>,
    pub swipe_sensitivity: Option<f64>,
    pub swipe_deceleration: Option<f64>,
    /// The modifier key used for mouse-based window resizing.
    #[serde(default, deserialize_with = "deserialize_modifier")]
    #[cfg_attr(test, serde(serialize_with = "serialize_modifier"))]
    pub mouse_resize_modifier: Option<Modifiers>,
    /// Override the system menubar height (in pixels).
    /// When set, this value is used instead of the height reported by macOS.
    pub menubar_height: Option<u16>,
    /// How much of a window may be hidden before a focus change forces it into
    /// view. 0.0 (default) = always bring into view. 1.0 = never move unless
    /// fully invisible. E.g. 0.5 = tolerate up to 50% hidden.
    pub window_hidden_ratio: Option<f64>,

    /// Whether grow/shrink cycles back when reaching the end of presets. Applies
    /// to both the horizontal and the vertical resize commands.
    /// Default: true (cycles). Set to false to stop at the limits.
    pub window_resize_cycle: Option<bool>,

    /// The share of the display width or height (0.0-1.0) that the step
    /// resize commands add or remove. Default: 0.05.
    pub window_resize_step: Option<f64>,

    /// The share of the display's tiling area (0.0-1.0) that a window opening
    /// while the engine runs starts at. A `[windows]` rule's `width` wins. Windows
    /// found when the engine starts keep their widths. Default: none, so a
    /// new window keeps the width it opened with.
    pub new_window_width: Option<f64>,

    /// How many windows one stack holds: a whole number from 1, or `"fit"`
    /// for as many as fit in the column at the minimum window height. A
    /// number is capped at that same count. Default: 5.
    pub stack_limit: Option<StackLimit>,

    /// Which side of its stack a stacked window opens on, in a column of its
    /// own, when it is maximized: `"left"` or `"right"`. Default: right.
    pub maximized_window_side: Option<MaximizedWindowSide>,

    /// Which adjacent column receives focus when a focused window closes or
    /// its app quits: `"left"` or `"right"`. Falls back to the opposite side
    /// at the end of a strip. Default: left.
    pub focus_on_close: Option<FocusOnClose>,

    /// If enabled, an empty virtual workspace will be removed.
    /// Default: true.
    pub reap_empty_workspaces: Option<bool>,

    /// Disable detection of native macOS tabs. When set, newly-spawned windows are
    /// never auto-merged into a tab group with an existing same-app sibling.
    /// Default: false.
    pub disable_native_tabs: Option<bool>,

    /// Enable animation of virtual workspace swaps.
    /// Off by default, because people use virtual workspaces due to the slow animation of the
    /// native macOS workspaces.
    pub virtual_workspace_animations: Option<bool>,

    /// When moving a window to another virtual workspace, insert it at the column
    /// matching its current on-screen position (keeping it where you see it,
    /// shifting the rest) instead of appending it to the end of the strip.
    /// Off by default.
    pub insert_windows_mid_strip: Option<bool>,

    /// If a non-enumerated (e.g. South) gesture or window movement would target a nonexistent
    /// virtual workspace, create the workspace automatically.
    pub create_virtual_workspace_automatically: Option<bool>,

    /// Show a photo of the nearest hidden column on each display edge shared
    /// with another display. Needs the Screen Recording permission, which
    /// the engine never asks for. Default: false.
    pub shared_edge_slices: Option<bool>,

    /// During a keyboard strip move or a strip swipe, slide pictures of the
    /// strip's windows on a cover over the display, then move the real
    /// windows once in one step. Also requires `animation_speed` to be set
    /// (for example `animation_speed = 14`; unset keeps moves instant with
    /// no cover) and Screen Recording permission, which the engine never asks
    /// for. Default: false.
    pub slide_window_pictures: Option<bool>,

    /// What happens to the layout when a display disconnects, reconnects, or
    /// is swapped for another: `"restore"` puts each display's columns back
    /// when it returns, `"keep"` leaves windows where macOS put them, and
    /// `"rules"` applies the `[windows]` rules again. Default: restore.
    pub display_layout_policy: Option<DisplayLayoutPolicy>,

    /// With the `restore` policy, gives the layout of a display that left
    /// to a different display that arrived in its place, as when one desk
    /// monitor is swapped for another. Default: false.
    pub portable_display_transfer: Option<bool>,
}

/// What happens to the layout when the display configuration changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum DisplayLayoutPolicy {
    /// Each display gets its columns back when it returns.
    #[default]
    Restore,
    /// Windows stay where macOS put them.
    Keep,
    /// The `[windows]` rules place the windows again.
    Rules,
}

/// Returns a default set of column widths.
pub fn default_preset_column_widths() -> Vec<f64> {
    vec![0.25, 0.33333, 0.50, 0.66667, 0.75, 1.0, 1.5, 2.0]
}

fn sanitize_presets(raw: &[f64]) -> Vec<f64> {
    let mut presets: Vec<f64> = raw
        .iter()
        .copied()
        .filter(|r| r.is_finite() && *r > 0.0)
        .collect();
    presets.sort_by(f64::total_cmp);
    presets.dedup();
    presets
}

/// Returns a default set of stacked window heights. Unlike widths there is no
/// vertical scrolling, so ratios never exceed the viewport.
pub fn default_preset_stack_heights() -> Vec<f64> {
    vec![0.25, 0.33333, 0.50, 0.66667, 0.75]
}

/// `Keybinding` represents a keyboard shortcut and the command it triggers.
/// It includes the key, its raw keycode, modifier keys, and the associated command.
#[derive(Debug)]
pub struct Keybinding {
    pub key: String,
    pub code: u8,
    pub modifiers: Modifiers,
    pub command: Command,
}

impl<'de> Deserialize<'de> for Keybinding {
    /// Deserializes a `Keybinding` from a string input. The input string is expected to be in a format like "`modifier+modifier-key`" or "`key`".
    /// Examples: "`ctrl+alt-q`", "`shift-tab`", "`h`".
    ///
    /// # Arguments
    ///
    /// * `deserializer` - The deserializer used to parse the input.
    ///
    /// # Returns
    ///
    /// `Ok(Self)` if the deserialization is successful, otherwise `Err(D::Error)` with a custom error message.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = String::deserialize(deserializer)?;
        let mut parts = input.split('-').map(str::trim).collect::<Vec<_>>();
        let Some(key) = parts.pop() else {
            return Err(de::Error::custom(format!("Missing key: {input:?}")));
        };

        if parts.len() > 1 {
            return Err(de::Error::custom(format!("Too many dashes: {input:?}")));
        }

        let modifiers = match parts.pop() {
            Some(modifiers) => parse_modifiers(modifiers).map_err(de::Error::custom)?,
            None => Modifiers::empty(),
        };

        Ok(Keybinding {
            key: key.to_string(),
            code: 0,
            modifiers,
            command: Command::Quit,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum MaximizedWindowSide {
    Left,
    #[default]
    Right,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum FocusOnClose {
    #[default]
    Left,
    Right,
}

impl From<MaximizedWindowSide> for crate::commands::Side {
    fn from(side: MaximizedWindowSide) -> Self {
        match side {
            MaximizedWindowSide::Left => Self::West,
            MaximizedWindowSide::Right => Self::East,
        }
    }
}

/// How many windows one stack holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackLimit {
    Count(NonZeroUsize),
    /// As many as fit in the column at the minimum window height.
    Fit,
}

impl Default for StackLimit {
    fn default() -> Self {
        Self::Count(NonZeroUsize::MIN.saturating_add(4))
    }
}

impl<'de> Deserialize<'de> for StackLimit {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StackLimitVisitor;

        impl de::Visitor<'_> for StackLimitVisitor {
            type Value = StackLimit;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"a whole number from 1 or "fit""#)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<StackLimit, E> {
                usize::try_from(value)
                    .ok()
                    .and_then(NonZeroUsize::new)
                    .map(StackLimit::Count)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Signed(value), &self))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<StackLimit, E> {
                usize::try_from(value)
                    .ok()
                    .and_then(NonZeroUsize::new)
                    .map(StackLimit::Count)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Unsigned(value), &self))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<StackLimit, E> {
                if value == "fit" {
                    Ok(StackLimit::Fit)
                } else {
                    Err(E::invalid_value(de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(StackLimitVisitor)
    }
}

#[cfg(test)]
impl serde::Serialize for StackLimit {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Count(count) => serializer.serialize_u64(count.get() as u64),
            Self::Fit => serializer.serialize_str("fit"),
        }
    }
}

/// The initial width of a managed window, either fixed or based on the focused window.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(untagged)]
pub enum InitialWindowWidth {
    Ratio(f64),
    Mode(InitialWindowWidthMode),
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialWindowWidthMode {
    ComplementFocused,
}

impl InitialWindowWidth {
    pub fn ratio(self, focused_ratio: Option<f64>) -> f64 {
        match self {
            Self::Ratio(ratio) => ratio,
            Self::Mode(InitialWindowWidthMode::ComplementFocused) => {
                // The first window, or one opened from an almost full-width
                // window, should occupy the display rather than a tiny sliver.
                let Some(ratio) = focused_ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0)
                else {
                    return 1.0;
                };
                if ratio >= 0.95 { 1.0 } else { 1.0 - ratio }
            }
        }
    }
}

#[test]
fn test_initial_window_width_config() {
    let config = Config::try_from(
        r#"
[windows.dynamic]
title = ".*"
width = "complement_focused"
"#,
    )
    .expect("dynamic width rule parses");
    let width = config.find_window_properties("Window 1", "", None, None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.75);
    assert_eq!(width.ratio(Some(0.5)), 0.5);
    assert_eq!(width.ratio(Some(0.95)), 1.0);
    assert_eq!(width.ratio(Some(1.0)), 1.0);
    assert_eq!(width.ratio(None), 1.0);

    let config = Config::try_from(
        r#"
[windows.fixed]
title = ".*"
width = 0.5
"#,
    )
    .expect("fixed width rule still parses");
    let width = config.find_window_properties("Window 1", "", None, None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.5);
}

/// `WindowParams` defines rules and properties for specific windows based on their title or bundle ID.
/// These parameters can override default window management behavior, such as forcing a window to float or setting its initial index.
#[derive(Clone, Debug, Deserialize)]
pub struct WindowParams {
    /// A regular expression to match against the window's title.
    #[serde(deserialize_with = "deserialize_title")]
    title: Regex,
    /// An optional bundle identifier to match against the application's bundle ID.
    bundle_id: Option<String>,
    /// An optional accessibility role (e.g. `AXWindow`) the window must report exactly.
    role: Option<String>,
    /// An optional accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`) the
    /// window must report exactly.
    subrole: Option<String>,
    /// An optional accessibility identifier (`AXIdentifier`) the window must report
    /// exactly.
    identifier: Option<String>,
    /// If `true`, the window will be managed as a floating window (not tiled).
    pub floating: Option<bool>,
    /// If `true`, force the process/window to be managed even if macOS reports it as
    /// unobservable or the window does not look like a standard window.
    pub manage: Option<bool>,
    /// An optional preferred index for the window's position in the window strip.
    pub index: Option<usize>,
    pub vertical_padding: Option<i32>,
    pub horizontal_padding: Option<i32>,
    pub dont_focus: Option<bool>,
    /// A positive initial width ratio relative to the display's tiling area, or
    /// `"complement_focused"` to fill the width left by the focused window.
    /// Fixed ratios above 1.0 create an oversized, horizontally scrollable window.
    /// Overrides the default column width when the window is first managed.
    pub width: Option<InitialWindowWidth>,
    /// Grid placement for floating windows: "cols:rows:x:y:w:h".
    /// Divides the display into a grid and positions the window at the given cell/span.
    pub grid: Option<String>,
    /// Per-window override for the active window border corner radius.
    pub border_radius: Option<f64>,
    /// The display the window belongs on, when that display is present.
    #[serde(default)]
    pub display: Option<DisplayTarget>,
    /// Keyboard shortcuts that should be passed through to this app instead of
    /// being intercepted by paneru. Uses the same `"modifier+modifier-key"`
    /// format as `[bindings]` (e.g. `"ctrl+alt-h"`).
    #[serde(default)]
    bindings_passthrough: Vec<String>,
    /// Resolved `(keycode, modifiers)` pairs from `bindings_passthrough`.
    #[serde(skip)]
    parsed_passthrough: Vec<(u8, Modifiers)>,
}

impl WindowParams {
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "test-only constructor panics on invalid test regex literal"
    )]
    pub fn new(title: &str, bundle_id: Option<String>) -> Self {
        Self {
            title: Regex::new(title).expect("valid test regex"),
            bundle_id,
            role: None,
            subrole: None,
            identifier: None,
            floating: None,
            manage: None,
            index: None,
            vertical_padding: None,
            horizontal_padding: None,
            dont_focus: None,
            width: None,
            grid: None,
            border_radius: None,
            display: None,
            bindings_passthrough: Vec::new(),
            parsed_passthrough: Vec::new(),
        }
    }

    fn has_title_filter(&self) -> bool {
        !matches!(self.title.as_str(), ".*" | "^.*$" | "")
    }

    /// Whether this rule targets a specific kind of window (`identifier`, `role`,
    /// `subrole`, or a non-wildcard `title`) rather than matching every window of
    /// an app or every window globally.
    pub(crate) fn targets_window_kind(&self) -> bool {
        self.identifier.is_some()
            || self.role.is_some()
            || self.subrole.is_some()
            || self.has_title_filter()
    }

    /// Number of narrowing matcher fields this rule specifies. Higher values
    /// win when multiple rules match the same window.
    fn specificity(&self) -> u8 {
        u8::from(self.bundle_id.is_some())
            + u8::from(self.identifier.is_some())
            + u8::from(self.role.is_some())
            + u8::from(self.subrole.is_some())
            + u8::from(self.has_title_filter())
    }

    /// Returns the resolved passthrough keybindings for this window rule.
    pub fn passthrough_keys(&self) -> &[(u8, Modifiers)] {
        &self.parsed_passthrough
    }

    /// Parses the grid string into `(x_ratio, y_ratio, w_ratio, h_ratio)`, all 0.0–1.0.
    pub fn grid_ratios(&self) -> Option<(f64, f64, f64, f64)> {
        let grid = self.grid.as_ref()?;
        let parts: Vec<f64> = grid.split(':').filter_map(|s| s.parse().ok()).collect();
        if parts.len() != 6 {
            return None;
        }
        let (cols, rows) = (parts[0], parts[1]);
        if cols <= 0.0 || rows <= 0.0 {
            return None;
        }
        Some((
            parts[2] / cols,
            parts[3] / rows,
            parts[4] / cols,
            parts[5] / rows,
        ))
    }
}

/// The display a `[windows]` rule puts its windows on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayTarget {
    /// The computer's own screen: `"built-in"`.
    BuiltIn,
    /// Any other screen: `"external"`.
    External,
    /// The display holding the menu bar origin: `"main"`.
    Main,
    /// A display UUID or the name macOS shows, ignoring case.
    Named(String),
}

impl<'de> Deserialize<'de> for DisplayTarget {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = String::deserialize(deserializer)?;
        let target = input.trim();
        if target.is_empty() {
            return Err(de::Error::custom("display must name a display"));
        }
        Ok(match target.to_ascii_lowercase().as_str() {
            "built-in" | "builtin" => Self::BuiltIn,
            "external" => Self::External,
            "main" | "primary" => Self::Main,
            _ => Self::Named(target.to_owned()),
        })
    }
}

/// Deserializes a regular expression from a string for window titles.
fn deserialize_title<'de, D>(deserializer: D) -> std::result::Result<Regex, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Regex::new(&s).map_err(de::Error::custom)
}

fn deserialize_modifier<'de, D>(deserializer: D) -> std::result::Result<Option<Modifiers>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(s) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    parse_modifiers(&s)
        .map(Some)
        .map_err(|e: Error| serde::de::Error::custom(e.to_string()))
}

#[cfg(test)]
#[expect(
    clippy::ref_option,
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
pub(crate) fn serialize_modifier<S: serde::Serializer>(
    val: &Option<Modifiers>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_some(&val.as_ref().map(Modifiers::bits))
}

#[cfg(feature = "lua")]
pub(crate) fn format_modifiers(modifiers: Modifiers) -> String {
    let mut rem = modifiers;
    let mut parts = Vec::new();
    for (mask, name) in [
        (Modifiers::ALT, "alt"),
        (Modifiers::LALT, "lalt"),
        (Modifiers::RALT, "ralt"),
        (Modifiers::SHIFT, "shift"),
        (Modifiers::LSHIFT, "lshift"),
        (Modifiers::RSHIFT, "rshift"),
        (Modifiers::CMD, "cmd"),
        (Modifiers::LCMD, "lcmd"),
        (Modifiers::RCMD, "rcmd"),
        (Modifiers::CTRL, "ctrl"),
        (Modifiers::LCTRL, "lctrl"),
        (Modifiers::RCTRL, "rctrl"),
        (Modifiers::FN, "fn"),
    ] {
        if rem.contains(mask) {
            parts.push(name);
            rem.remove(mask);
        }
    }
    parts.join(" + ")
}

/// Builds a [`Config`] from the Lua table passed to `paneru.setup{...}`,
/// reusing the same serde `Deserialize` that parses the TOML file. Keybindings
/// are not read here — they go through the Lua keybind pipeline via
/// `paneru.bind` — so any `bindings` field is cleared.
///
/// # Errors
///
/// Returns an error if `value` is not a table or fails to deserialize.
#[cfg(feature = "lua")]
pub(crate) fn config_from_lua(lua: &mlua::Lua, value: mlua::Value) -> mlua::Result<Config> {
    use mlua::LuaSerdeExt;

    if !value.is_table() {
        return Err(mlua::Error::RuntimeError(
            "paneru.setup: expected a table".to_string(),
        ));
    }

    let mut inner: InnerConfig = lua.from_value(value)?;
    inner.bindings.clear();
    // Keyed Lua tables have unspecified iteration order; sort by rule key for
    // deterministic equal-specificity tie-breaking (TOML preserves file order).
    if let Some(windows) = &mut inner.windows {
        windows.sort_by(|a, b| a.0.cmp(&b.0));
    }

    // Resolve window passthrough chords into keycodes, mirroring the TOML
    // second pass. `parsed_passthrough` is `#[serde(skip)]`, so it starts empty.
    let needs_keys = inner.windows.as_ref().is_some_and(|windows| {
        windows
            .iter()
            .any(|(_, params)| !params.bindings_passthrough.is_empty())
    });
    if needs_keys {
        // The primed keymap, not a fresh one: this runs on the Lua worker, and
        // generating it goes through Carbon/TIS. See [`prime_virtual_keymap`].
        let virtual_keys = virtual_keymap();
        if let Some(windows) = &mut inner.windows {
            for (_, params) in windows.iter_mut() {
                for chord in &params.bindings_passthrough {
                    match resolve_keybinding_str(chord, virtual_keys) {
                        Ok(pair) => params.parsed_passthrough.push(pair),
                        Err(err) => error!("paneru.setup passthrough: {err}"),
                    }
                }
            }
        }
    }

    Ok(Config {
        inner: Arc::new(ArcSwap::from_pointee(inner)),
        reload_generation: Arc::new(AtomicU64::new(0)),
    })
}

/// Resolves a keybinding chord string like `"ctrl+alt-h"` into a `(keycode, Modifiers)`
/// pair, generating the layout-aware virtual keymap on demand.
///
/// This is the entry point used by the Lua runtime's `paneru.bind`, so scripted
/// keybinds accept the exact same chord syntax as the TOML `[bindings]` table.
#[cfg(feature = "lua")]
pub(crate) fn resolve_chord(input: &str) -> Result<(u8, Modifiers)> {
    // Fast path: avoids the virtual keymap for common chords, keeping this
    // testable headlessly.
    if let Ok(resolved) = resolve_keybinding_str(input, &[]) {
        return Ok(resolved);
    }
    resolve_keybinding_str(input, virtual_keymap())
}

/// The layout-aware virtual keymap, computed once.
///
/// `generate_virtual_keymap` goes through Carbon/TIS, which is main-thread/
/// GUI-session sensitive, but `paneru.bind` runs on the Lua worker thread. So
/// the daemon primes this from the main thread at startup; the worker only
/// ever reads what was left behind.
#[cfg(feature = "lua")]
static VIRTUAL_KEYMAP: std::sync::OnceLock<Vec<(String, u8)>> = std::sync::OnceLock::new();

/// Computes the virtual keymap now, on the calling thread. Call once from the
/// main thread before anything can reach [`resolve_chord`].
#[cfg(feature = "lua")]
pub(crate) fn prime_virtual_keymap() {
    let _ = VIRTUAL_KEYMAP.set(generate_virtual_keymap());
}

/// The primed keymap. Falls back to computing it in place if priming never
/// happened (harmless in unit tests, rare elsewhere).
#[cfg(feature = "lua")]
fn virtual_keymap() -> &'static [(String, u8)] {
    VIRTUAL_KEYMAP.get_or_init(keymap_for_config_parsing)
}

#[cfg(not(any(test, feature = "test-support")))]
fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    generate_virtual_keymap()
}

#[cfg(any(test, feature = "test-support"))]
fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    test_virtual_keymap()
}

/// Resolves a keybinding string like `"ctrl+alt-h"` into a `(keycode, Modifiers)` pair.
fn resolve_keybinding_str(input: &str, virtual_keys: &[(String, u8)]) -> Result<(u8, Modifiers)> {
    let mut parts: Vec<&str> = input.split('-').map(str::trim).collect();
    let key = parts
        .pop()
        .ok_or_else(|| Error::InvalidConfig("Empty keybinding string".to_string()))?;

    let modifiers = match parts.pop() {
        Some(mods) => parse_modifiers(mods)?,
        None => Modifiers::empty(),
    };

    if !parts.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "Too many dashes in keybinding: {input:?}"
        )));
    }

    let code = keycode_for_key_name(key, virtual_keys).ok_or_else(|| {
        Error::InvalidConfig(format!("Unknown key '{key}' in keybinding: {input:?}"))
    })?;

    Ok((code, modifiers))
}

fn keycode_for_key_name(key: &str, virtual_keys: &[(String, u8)]) -> Option<u8> {
    // A keypad key yields to the US position of the same name. On AZERTY only
    // the keypad types digits, and "1" must still bind the top-row key.
    let typed_by = |keypad: bool| {
        virtual_keys
            .iter()
            .find(|(k, c)| k == key && is_keypad(*c) == keypad)
            .map(|(_, c)| *c)
    };
    typed_by(false)
        .or_else(|| virtual_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
        .or_else(|| typed_by(true))
        .or_else(|| literal_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
}

fn is_keypad(code: u8) -> bool {
    virtual_keycode().any(|(name, c)| *c == code && name.starts_with("keypad"))
}

/// Parses a string containing modifier names (e.g., "alt", "shift", "cmd", "ctrl") separated by "+", and returns their combined bitmask.
///
/// # Arguments
///
/// * `input` - The string containing modifier names (e.g., "ctrl+alt").
///
/// # Returns
///
/// `Ok(Modifiers)` with the combined modifier bitmask if parsing is successful, otherwise `Err(String)` with an error message for an invalid modifier.
fn parse_modifiers(input: &str) -> Result<Modifiers> {
    let mut out = Modifiers::empty();

    let modifiers = input.split('+').map(str::trim).collect::<Vec<_>>();
    for modifier in &modifiers {
        out |= match *modifier {
            "alt" => Modifiers::ALT,
            "lalt" => Modifiers::LALT,
            "ralt" => Modifiers::RALT,
            "shift" => Modifiers::SHIFT,
            "lshift" => Modifiers::LSHIFT,
            "rshift" => Modifiers::RSHIFT,
            "cmd" => Modifiers::CMD,
            "lcmd" => Modifiers::LCMD,
            "rcmd" => Modifiers::RCMD,
            "ctrl" => Modifiers::CTRL,
            "lctrl" => Modifiers::LCTRL,
            "rctrl" => Modifiers::RCTRL,
            "fn" => Modifiers::FN,
            _ => {
                return Err(Error::InvalidConfig(format!(
                    "{}: Invalid modifier: {modifier}",
                    function_name!()
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// Returns a reference to the currently selected keyboard layout input source that is ASCII-capable.
    ///
    /// # Returns
    ///
    /// A raw pointer to the `TISInputSourceRef` (a `c_void` pointer) if successful, otherwise `null_mut()`.
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;

    /// Retrieves a specified property of an input source.
    ///
    /// # Arguments
    ///
    /// * `keyboard` - The raw pointer to the `TISInputSourceRef`.
    /// * `property` - The `CFStringRef` representing the property to retrieve (e.g., `kTISPropertyUnicodeKeyLayoutData`).
    ///
    /// # Returns
    ///
    /// A raw pointer to `CFData` containing the property value.
    fn TISGetInputSourceProperty(keyboard: *const c_void, property: CFStringRef) -> *mut CFData;

    /// Translates a virtual key code to a Unicode string according to the specified keyboard layout.
    ///
    /// # Arguments
    ///
    /// * `keyLayoutPtr` - A pointer to the keyboard layout data.
    /// * `virtualKeyCode` - The virtual key code to translate.
    /// * `keyAction` - The key action (e.g., `UCKeyAction::Down`).
    /// * `modifierKeyState` - The state of the modifier keys (e.g., `kUCKeyModifierAlphaLockBit`).
    /// * `keyboardType` - The type of keyboard, typically obtained from `LMGetKbdType()`.
    /// * `keyTranslateOptions` - Options for the translation process.
    /// * `deadKeyState` - A mutable reference to a `u32` representing the dead key state.
    /// * `maxStringLength` - The maximum length of the output Unicode string buffer.
    /// * `actualStringLength` - A mutable reference to an `isize` to store the actual length of the output Unicode string.
    /// * `unicodeString` - A mutable pointer to the buffer to store the resulting Unicode string.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    fn UCKeyTranslate(
        keyLayoutPtr: *mut u8,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: &mut u32,
        maxStringLength: usize,
        actualStringLength: &mut isize,
        unicodeString: *mut u16,
    ) -> OSStatus;

    /// Returns the keyboard type for the system.
    ///
    /// # Returns
    ///
    /// A `u8` representing the keyboard type.
    fn LMGetKbdType() -> u8;

    /// A constant `CFStringRef` representing the property key for Unicode keyboard layout data.
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;

}

/// Returns an iterator over static tuples of virtual key names and their corresponding keycodes.
/// These keycodes identify physical keys on an ANSI-standard US keyboard layout.
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
fn virtual_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /*
     *  Summary:
     *    Virtual keycodes
     *
     *  Discussion:
     *    These constants are the virtual keycodes defined originally in
     *    Inside Mac Volume V, pg. V-191. They identify physical keys on a
     *    keyboard. Those constants with "ANSI" in the name are labeled
     *    according to the key position on an ANSI-standard US keyboard.
     *    For example, kVK_ANSI_A indicates the virtual keycode for the key
     *    with the letter 'A' in the US keyboard layout. Other keyboard
     *    layouts may have the 'A' key label on a different physical key;
     *    in this case, pressing 'A' will generate a different virtual
     *    keycode.
     */
    static VIRTUAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("a", 0x00),
            ("s", 0x01),
            ("d", 0x02),
            ("f", 0x03),
            ("h", 0x04),
            ("g", 0x05),
            ("z", 0x06),
            ("x", 0x07),
            ("c", 0x08),
            ("v", 0x09),
            ("section", 0x0a), // iso keyboards only.
            ("b", 0x0b),
            ("q", 0x0c),
            ("w", 0x0d),
            ("e", 0x0e),
            ("r", 0x0f),
            ("y", 0x10),
            ("t", 0x11),
            ("1", 0x12),
            ("2", 0x13),
            ("3", 0x14),
            ("4", 0x15),
            ("6", 0x16),
            ("5", 0x17),
            ("equal", 0x18),
            ("9", 0x19),
            ("7", 0x1a),
            ("minus", 0x1b),
            ("8", 0x1c),
            ("0", 0x1d),
            ("rightbracket", 0x1e),
            ("o", 0x1f),
            ("u", 0x20),
            ("leftbracket", 0x21),
            ("i", 0x22),
            ("p", 0x23),
            ("l", 0x25),
            ("j", 0x26),
            ("quote", 0x27),
            ("k", 0x28),
            ("semicolon", 0x29),
            ("backslash", 0x2a),
            ("comma", 0x2b),
            ("slash", 0x2c),
            ("n", 0x2d),
            ("m", 0x2e),
            ("period", 0x2f),
            ("grave", 0x32),
            ("keypaddecimal", 0x41),
            ("keypadmultiply", 0x43),
            ("keypadplus", 0x45),
            ("keypadclear", 0x47),
            ("keypaddivide", 0x4b),
            ("keypadenter", 0x4c),
            ("keypadminus", 0x4e),
            ("keypadequals", 0x51),
            ("keypad0", 0x52),
            ("keypad1", 0x53),
            ("keypad2", 0x54),
            ("keypad3", 0x55),
            ("keypad4", 0x56),
            ("keypad5", 0x57),
            ("keypad6", 0x58),
            ("keypad7", 0x59),
            ("keypad8", 0x5b),
            ("keypad9", 0x5c),
        ]
    });
    VIRTUAL_KEYCODE.iter()
}

/// Returns an iterator over static tuples of literal key names and their corresponding keycodes.
/// These keycodes are for keys that are independent of the keyboard layout (e.g., Return, Tab, Space).
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
fn literal_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /* keycodes for keys that are independent of keyboard layout*/
    static LITERAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("return", 0x24),
            ("tab", 0x30),
            ("space", 0x31),
            ("delete", 0x33),
            ("escape", 0x35),
            ("command", 0x37),
            ("shift", 0x38),
            ("capslock", 0x39),
            ("option", 0x3a),
            ("control", 0x3b),
            ("rightcommand", 0x36),
            ("rightshift", 0x3c),
            ("rightoption", 0x3d),
            ("rightcontrol", 0x3e),
            ("function", 0x3f),
            ("f17", 0x40),
            ("volumeup", 0x48),
            ("volumedown", 0x49),
            ("mute", 0x4a),
            ("f18", 0x4f),
            ("f19", 0x50),
            ("f20", 0x5a),
            ("f5", 0x60),
            ("f6", 0x61),
            ("f7", 0x62),
            ("f3", 0x63),
            ("f8", 0x64),
            ("f9", 0x65),
            ("f11", 0x67),
            ("f13", 0x69),
            ("f16", 0x6a),
            ("f14", 0x6b),
            ("f10", 0x6d),
            ("contextualmenu", 0x6e),
            ("f12", 0x6f),
            ("f15", 0x71),
            ("help", 0x72),
            ("home", 0x73),
            ("pageup", 0x74),
            ("forwarddelete", 0x75),
            ("f4", 0x76),
            ("end", 0x77),
            ("f2", 0x78),
            ("pagedown", 0x79),
            ("f1", 0x7a),
            ("leftarrow", 0x7b),
            ("rightarrow", 0x7c),
            ("downarrow", 0x7d),
            ("uparrow", 0x7e),
        ]
    });
    LITERAL_KEYCODE.iter()
}

/// Represents the action of a key, used in `UCKeyTranslate`.
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
enum UCKeyAction {
    /// The key is going down.
    Down = 0, // key is going down
              /*
              Up = 1,      // key is going up
              AutoKey = 2, // auto-key down
              Display = 3, // get information for key display (as in Key Caps)
              */
}

/// Generates a vector of (`key_name`, keycode) tuples for virtual keys based on the current ASCII-capable keyboard layout.
/// This involves using macOS Carbon API functions to translate virtual keycodes to Unicode characters.
///
/// # Returns
///
/// A `Vec<(String, u8)>` containing the translated key names and their keycodes. Returns an empty vector if an error occurs during keyboard layout fetching.
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
fn generate_virtual_keymap() -> Vec<(String, u8)> {
    // macOS aborts the process when two threads use the keyboard layout API
    // at once, so only one thread builds a keymap at a time.
    static KEYBOARD_LAYOUT_API: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = KEYBOARD_LAYOUT_API
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: `KEYBOARD_LAYOUT_API` serializes Carbon TIS calls; the returned
    // `TISInputSourceRef` is owned per the CoreFoundation Copy rule and null-checked
    // by `AXUIWrapper::from_retained`.
    let keyboard = AXUIWrapper::from_retained(unsafe {
        TISCopyCurrentASCIICapableKeyboardLayoutInputSource()
    })
    .ok();
    let keyboard_layout = keyboard
        .and_then(|keyboard| {
            // SAFETY: `KEYBOARD_LAYOUT_API` serializes TIS calls, `keyboard` is a live
            // `TISInputSourceRef`, and `kTISPropertyUnicodeKeyLayoutData` is a static
            // Carbon constant; `NonNull::new` checks the returned `CFData` pointer.
            NonNull::new(unsafe {
                TISGetInputSourceProperty(
                    keyboard.as_ptr::<c_void>(),
                    kTISPropertyUnicodeKeyLayoutData,
                )
            })
        })
        .and_then(|uchr| {
            // SAFETY: `uchr` is a non-null `CFData` from `kTISPropertyUnicodeKeyLayoutData`;
            // `CFData::byte_ptr` reads its layout bytes (cast to `*mut u8` for the FFI signature).
            NonNull::new(unsafe { CFData::byte_ptr(uchr.as_ref()).cast_mut() })
        });
    let Some(keyboard_layout) = keyboard_layout else {
        error!(
            "{}: problem fetching current virtual keyboard layout.",
            function_name!()
        );
        return vec![];
    };

    let mut state = 0u32;
    let mut chars = vec![0u16; 256];
    let mut got: isize = 0;
    virtual_keycode()
        .filter_map(|(_, keycode)| {
            // SAFETY: `keyboard_layout` points to valid `UCKeyboardLayout` bytes,
            // `chars` has capacity `chars.len()`, `state` and `got` are valid
            // out-references, and `KEYBOARD_LAYOUT_API` serializes Carbon calls.
            unsafe {
                UCKeyTranslate(
                    keyboard_layout.as_ptr(),
                    (*keycode).into(),
                    UCKeyAction::Down as u16,
                    0,
                    LMGetKbdType().into(),
                    1,
                    &mut state,
                    chars.len(),
                    &mut got,
                    chars.as_mut_ptr(),
                )
            }
            .to_result(function_name!())
            .ok()
            .map(|()| {
                // SAFETY: `UCKeyTranslate` succeeded and wrote `got` UTF-16 code units
                // (at most `chars.len()`) into `chars`.
                let name = unsafe { CFString::with_characters(None, chars.as_ptr(), got) }
                    .map(|chars| chars.to_string());
                name.zip(Some(*keycode))
            })
        })
        .flatten()
        .collect()
}

/// macOS aborts the process when two threads use the keyboard layout API at
/// once, as tests and a config reload off the main thread can.
#[test]
fn keymaps_built_on_several_threads_at_once_do_not_abort() {
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..5 {
                    generate_virtual_keymap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("building a keymap");
    }
}

#[cfg(any(test, feature = "test-support"))]
fn test_virtual_keymap() -> Vec<(String, u8)> {
    virtual_keycode()
        .map(|(key, code)| ((*key).to_string(), *code))
        .collect()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
fn test_config_parsing() {
    let input = r#"
[options]
focus_follows_mouse = true

[bindings]
quit = "ctrl+alt-q"
window_manage = "ctrl+alt-t"
window_stack = ["ctrl-s", "alt-s"]
window_shrink = "alt-d"
window_snap = "fn-x"

[windows]

[windows.pip]
title = "picture.*picture"
bundle_id = "com.something.apple"
floating = true
index = 1
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };

    assert_eq!(config.inner().options.focus_follows_mouse, Some(true));

    // Modifiers: alt = 1<<0, ctrl = 1<<3.
    let keycode = find_key('q');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT | Modifiers::CTRL),
        Some(Command::Quit)
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT | Modifiers::LCTRL),
        Some(Command::Quit)
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT | Modifiers::RCTRL),
        Some(Command::Quit)
    ));

    let keycode = find_key('t');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT | Modifiers::CTRL),
        Some(Command::Window(Operation::Manage))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT | Modifiers::LCTRL),
        Some(Command::Window(Operation::Manage))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT | Modifiers::RCTRL),
        Some(Command::Window(Operation::Manage))
    ));

    let keycode = find_key('s');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CTRL),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LCTRL),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RCTRL),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT),
        Some(Command::Window(Operation::Stack(Side::West)))
    ));

    let keycode = find_key('d');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::LALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    assert!(matches!(
        config.find_keybind(keycode, Modifiers::RALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
    ));

    let props = config.find_window_properties(
        "picture in picture",
        "com.something.apple",
        None,
        None,
        None,
    );
    assert_eq!(props[0].floating, Some(true));
    assert_eq!(props[0].index, Some(1));

    let keycode = find_key('x');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::FN),
        Some(Command::Window(Operation::Snap))
    ));

    let defaults = Config::default();
    assert_eq!(defaults.swipe_sensitivity(), 0.35);
    assert_eq!(defaults.swipe_deceleration(), 4.0);
}

#[test]
fn test_config_parsing_absolute_virtual_workspace_bindings() {
    let input = r#"
[options]

[bindings]
window_virtualnum_3 = "cmd + alt - 3"
window_virtualsendnum_3 = "cmd + alt + shift - 3"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };
    let keycode = find_key('3');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT),
        Some(Command::Window(Operation::VirtualNumber(2)))
    ));
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT | Modifiers::SHIFT),
        Some(Command::Window(Operation::VirtualMoveNumber(
            2,
            MoveFocus::Stay
        )))
    ));
}

/// `window_fullwidth`, the binding older configs use, and `window_maximize`
/// both bind the maximize toggle.
#[test]
fn test_config_parsing_maximize_bindings() {
    let input = r#"
[bindings]
window_fullwidth = "ctrl+alt-f"
window_maximize = "ctrl+alt-m"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let bound = |name: &str| {
        let keycode = keycode_for_key_name(name, &virtual_keys).unwrap();
        config.find_keybind(keycode, Modifiers::CTRL | Modifiers::ALT)
    };
    let maximize = parse_command(&["window", "maximize"]).ok();
    assert!(maximize.is_some(), "window maximize parses");
    assert_eq!(bound("f"), maximize, "window_fullwidth");
    assert_eq!(bound("m"), maximize, "window_maximize");
}

#[test]
fn test_config_parsing_drops_binding_with_unknown_key() {
    let input = r#"
[bindings]
window_focus_west = ["ctrl+alt-lefarrow", "ctrl+alt-h"]
window_focus_east = "ctrl+alt-rigtharrow"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("an unknown key must not reject the whole file"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys).unwrap();
    let chord = Modifiers::CTRL | Modifiers::ALT;

    assert_eq!(
        config.find_keybind(keycode("a"), chord),
        None,
        "a mistyped key name must not bind the A key, whose keycode is 0"
    );
    assert_eq!(
        config.find_keybind(keycode("h"), chord),
        Some(Command::Window(Operation::Focus(
            crate::commands::Direction::West
        ))),
        "the binding's valid chords must still work"
    );
}

#[test]
fn test_config_parsing_drops_binding_with_unknown_command() {
    let input = r#"
[bindings]
window_nonexistent_command = "ctrl+alt-p"
window_focus_west = "ctrl+alt-h"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("an unknown command must not reject the whole file"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys).unwrap();
    let chord = Modifiers::LCTRL | Modifiers::LALT;

    assert_eq!(
        config.find_keybind(keycode("p"), chord),
        None,
        "an unknown command binding must be skipped"
    );
    assert_eq!(
        config.find_keybind(keycode("h"), chord),
        Some(Command::Window(Operation::Focus(
            crate::commands::Direction::West
        ))),
        "valid bindings in the same table must still load"
    );

    for invalid_chord in ["hyper-p", "ctrl+alt-h-extra"] {
        let invalid = format!("[bindings]\nwindow_nonexistent_command = \"{invalid_chord}\"\n");
        assert!(
            InnerConfig::parse_config_with_virtual_keys(&invalid, &virtual_keys).is_err(),
            "invalid chord syntax '{invalid_chord}' must still reject the file even on an unknown command"
        );
    }
}

#[test]
fn test_digit_names_bind_the_top_row_when_only_the_keypad_types_digits() {
    // AZERTY's top row types these characters without Shift.
    let azerty = [
        (0x12, "&"),
        (0x13, "é"),
        (0x14, "\""),
        (0x15, "'"),
        (0x16, "§"),
        (0x17, "("),
        (0x19, "ç"),
        (0x1a, "è"),
        (0x1c, "!"),
        (0x1d, "à"),
        (0x43, "*"),
        (0x52, "0"),
        (0x53, "1"),
        (0x54, "2"),
        (0x55, "3"),
        (0x56, "4"),
        (0x57, "5"),
        (0x58, "6"),
        (0x59, "7"),
        (0x5b, "8"),
        (0x5c, "9"),
    ];
    let virtual_keys = test_virtual_keymap()
        .into_iter()
        .map(
            |(name, code)| match azerty.iter().find(|(c, _)| *c == code) {
                Some((_, character)) => ((*character).to_string(), code),
                None => (name, code),
            },
        )
        .collect::<Vec<_>>();
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys);

    for (digit, top_row) in [
        ("1", 0x12),
        ("2", 0x13),
        ("3", 0x14),
        ("4", 0x15),
        ("5", 0x17),
        ("6", 0x16),
        ("7", 0x1a),
        ("8", 0x1c),
        ("9", 0x19),
        ("0", 0x1d),
    ] {
        assert_eq!(
            keycode(digit),
            Some(top_row),
            "{digit} must bind the top-row key"
        );
    }
    assert_eq!(keycode("&"), Some(0x12));
    assert_eq!(
        keycode("keypad1"),
        Some(0x53),
        "keypad names must still bind the keypad"
    );
    assert_eq!(
        keycode("*"),
        Some(0x43),
        "a character that only a keypad key types must still bind that key"
    );
}

#[test]
fn test_config_parsing_stack_bindings() {
    let input = r#"
[options]

[bindings]
window_stack = "alt - 1"
window_stack_west = "alt - 2"
window_stack_east = "alt - 3"
window_unstack = "alt - 4"
window_unstack_east = "alt - 5"
window_unstack_west = "alt - 6"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let bound = |key: char| {
        let keycode = virtual_keycode()
            .find_map(|(s, v)| (format!("{key}") == *s).then_some(*v))
            .unwrap();
        config.find_keybind(keycode, Modifiers::ALT)
    };
    let expected = [
        ('1', Operation::Stack(Side::West)),
        ('2', Operation::Stack(Side::West)),
        ('3', Operation::Stack(Side::East)),
        ('4', Operation::Unstack(Side::East)),
        ('5', Operation::Unstack(Side::East)),
        ('6', Operation::Unstack(Side::West)),
    ];
    for (key, operation) in expected {
        assert_eq!(bound(key), Some(Command::Window(operation)), "alt - {key}");
    }
}

#[test]
fn test_parse_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "resize"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "grow"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
}

#[test]
fn test_parse_vertical_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "vertical"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "grow"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(parse_command(&["window", "vertical", "wider"]).is_err());
}

#[test]
fn test_parse_restart_command() {
    assert!(matches!(
        parse_command(&["restart"]).unwrap(),
        Command::Restart
    ));
}

#[test]
fn test_parse_absolute_virtual_workspace_commands() {
    assert!(matches!(
        parse_command(&["window", "virtualnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualNumber(2))
    ));
    assert!(parse_command(&["workspace", "virtual", "3"]).is_err());
    assert!(matches!(
        parse_command(&["window", "virtualmove", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsend", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualmovenum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsendnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualadd"]).unwrap(),
        Command::Window(Operation::VirtualAdd)
    ));
}

#[test]
fn test_default_workspaces() {
    let base = "[options]\n[bindings]\n";
    let config = Config::try_from(base).unwrap();
    assert_eq!(config.default_workspaces(), 1);

    let config = Config::try_from(&*format!("default_workspaces = 4\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 4);

    // Zero is clamped up to 1 (the physical space always exists).
    let config = Config::try_from(&*format!("default_workspaces = 0\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 1);
}

#[test]
fn test_grid_ratios() {
    use regex::Regex;

    let make = |grid: Option<&str>| WindowParams {
        title: Regex::new(".*").unwrap(),
        bundle_id: None,
        role: None,
        subrole: None,
        identifier: None,
        floating: None,
        manage: None,
        index: None,
        vertical_padding: None,
        horizontal_padding: None,
        dont_focus: None,
        width: None,
        grid: grid.map(Into::into),
        border_radius: None,
        display: None,
        bindings_passthrough: vec![],
        parsed_passthrough: vec![],
    };

    // Standard 2x2 grid, cell (1,1), span 1x1 → bottom-right quarter.
    assert_eq!(
        make(Some("2:2:1:1:1:1")).grid_ratios(),
        Some((0.5, 0.5, 0.5, 0.5))
    );

    // 3x3 grid, cell (0,0), span 2x1 → top-left, 2/3 width, 1/3 height.
    assert_eq!(
        make(Some("3:3:0:0:2:1")).grid_ratios(),
        Some((0.0, 0.0, 2.0 / 3.0, 1.0 / 3.0))
    );

    // Full screen: 1x1 grid, cell (0,0), span 1x1.
    assert_eq!(
        make(Some("1:1:0:0:1:1")).grid_ratios(),
        Some((0.0, 0.0, 1.0, 1.0))
    );

    // Invalid: too few parts.
    assert_eq!(make(Some("2:2:1:1")).grid_ratios(), None);

    // Invalid: zero columns.
    assert_eq!(make(Some("0:2:0:0:1:1")).grid_ratios(), None);

    // No grid set.
    assert_eq!(make(None).grid_ratios(), None);
}

#[test]
fn test_parse_hex_color_valid() {
    assert_eq!(
        parse_hex_color("#89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("#000000"), (0.0, 0.0, 0.0));
    assert_eq!(parse_hex_color("#FFFFFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_no_hash() {
    assert_eq!(
        parse_hex_color("89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_invalid_length() {
    // Short strings fall back to white.
    assert_eq!(parse_hex_color("#FFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color(""), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF"), (1.0, 1.0, 1.0));
}

#[test]
fn test_parse_hex_color_malformed_hex() {
    // Non-hex digits fall back to 255 per channel.
    assert_eq!(parse_hex_color("ZZZZZZ"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("GG0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_border_color_night_fallback() {
    const RED: (f64, f64, f64) = (1.0, 0.0, 0.0);
    const GREEN: (f64, f64, f64) = (0.0, 1.0, 0.0);
    const BLUE: (f64, f64, f64) = (0.0, 0.0, 1.0);
    const WHITE: (f64, f64, f64) = (1.0, 1.0, 1.0);
    let cases = [
        ("color = '#FF0000'\ncolor_night = '#00FF00'", "", RED, GREEN),
        ("color = '#FF0000'", "border_color = '#0000FF'", RED, RED),
        (
            "color_night = '#00FF00'",
            "border_color = '#0000FF'",
            BLUE,
            GREEN,
        ),
        ("color_night = '#00FF00'", "", WHITE, GREEN),
        ("", "border_color = '#0000FF'", BLUE, BLUE),
        ("", "", WHITE, WHITE),
    ];
    for (border, legacy, light, dark) in cases {
        let config = Config::try_from(&*format!(
            "[options]\n{legacy}\n[bindings]\n[decorations.active.border]\n{border}"
        ))
        .unwrap();
        assert_eq!(
            config.border_color(false),
            light,
            "light: {border} {legacy}"
        );
        assert_eq!(config.border_color(true), dark, "dark: {border} {legacy}");
    }
}

#[test]
fn test_config_defaults() {
    let config = Config::default();
    assert_eq!(config.dim_inactive_opacity(), 0.0);
    assert_eq!(config.dim_inactive_color(), (0.0, 0.0, 0.0));
    assert!(!config.border_active_window());
    assert_eq!(config.border_color(false), (1.0, 1.0, 1.0));
    assert_eq!(config.border_color(true), (1.0, 1.0, 1.0));
    assert_eq!(config.border_opacity(), 1.0);
    assert_eq!(config.border_width(), 2.0);
    // Automatic radius detection is enabled on macOS 26 and newer; earlier
    // releases use the fixed-radius fallback.
    let expected_radius = if macos_major_version() >= 26 {
        BorderRadiusOption::Auto
    } else {
        BorderRadiusOption::Value(10.0)
    };
    assert_eq!(config.border_radius(), expected_radius);
    assert_eq!(config.menubar_height(), None);
    assert!(config.menubar_enabled());
}

#[test]
fn test_menubar_enabled_is_independent_of_workspace_indicator() {
    for menu_options in [
        "",
        "[decorations.menu]\n",
        "[decorations.menu]\nenabled = true",
    ] {
        let config = Config::try_from(
            format!(
                "[options]\n[bindings]\n[decorations]\nworkspace_menu_status = false\n{menu_options}"
            )
            .as_str(),
        )
        .expect("config should parse");
        assert!(config.menubar_enabled());
        assert!(!config.workspace_menu_status());
    }

    let config = Config::try_from("[options]\n[bindings]\n[decorations.menu]\nenabled = false")
        .expect("config should parse");
    assert!(!config.menubar_enabled());
    assert!(config.workspace_menu_status());
}

#[test]
fn test_first_launch_creates_parseable_config_without_overwriting_it() {
    let unique = format!(
        "paneru-first-launch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let directory = std::env::temp_dir().join(unique);
    let path = directory.join("paneru.toml");

    assert!(create_configuration_file_at(&path).unwrap());
    Config::new(&path).expect("generated configuration should parse");

    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&path, custom).unwrap();
    assert!(!create_configuration_file_at(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn defaults_config_matches_the_generated_stub() {
    let stub = InnerConfig::new(DEFAULT_CONFIGURATION).expect("the stub should parse");
    let defaults = Config::defaults().expect("defaults should always build");
    assert_eq!(
        format!("{stub:?}"),
        format!("{:?}", defaults.inner.load()),
        "a missing TOML should behave exactly like the generated stub"
    );
}

#[test]
fn test_window_rules_manage() {
    let input = r#"
[options]

[bindings]

[windows.btt_main]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "BetterTouchTool"
manage = true

[windows.btt_floating]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "Screenshot.*"
floating = true
"#;
    let config = Config::try_from(input).expect("config should parse");

    // Main window should match the manage rule.
    let props = config.find_window_properties(
        "BetterTouchTool",
        "com.hegenberg.BetterTouchTool",
        None,
        None,
        None,
    );
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].manage, Some(true));

    // Screenshot window matches the floating rule.
    let props = config.find_window_properties(
        "Screenshot 1",
        "com.hegenberg.BetterTouchTool",
        None,
        None,
        None,
    );
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].floating, Some(true));
}

#[test]
fn test_window_rules_match_role_and_subrole() {
    let input = r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true

[windows.sheets]
title = ".*"
role = "AXSheet"
index = 3

[windows.app_standard]
bundle_id = "com.example.app"
title = ".*"
role = "AXWindow"
subrole = "AXStandardWindow"
width = 0.5

[windows.plain]
bundle_id = "com.example.plain"
title = ".*"
dont_focus = true
"#;
    let config = Config::try_from(input).expect("config should parse");
    let matched = |title, bundle_id, role, subrole| {
        let mut names = config
            .find_window_properties(title, bundle_id, role, subrole, None)
            .iter()
            .map(|params| {
                if params.floating == Some(true) {
                    "dialogs"
                } else if params.index == Some(3) {
                    "sheets"
                } else if matches!(params.width, Some(InitialWindowWidth::Ratio(0.5))) {
                    "app_standard"
                } else {
                    "plain"
                }
            })
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };

    // A subrole-only rule matches any app's dialog, and nothing else.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), Some("AXDialog")),
        vec!["dialogs"]
    );
    assert_eq!(
        matched(
            "Main",
            "com.other",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        Vec::<&str>::new()
    );
    // A rule's subrole never matches a window that reports none.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), None),
        Vec::<&str>::new()
    );

    // A role-only rule: the role must match.
    assert_eq!(
        matched("Sheet", "com.other", Some("AXSheet"), None),
        vec!["sheets"]
    );
    assert_eq!(
        matched("Sheet", "com.other", None, None),
        Vec::<&str>::new()
    );

    // Role and subrole together: both must match, alongside bundle_id.
    assert_eq!(
        matched(
            "Main",
            "com.example.app",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        vec!["app_standard"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.app",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs"],
        "app_standard's subrole excludes the app's dialog"
    );

    // A rule without role/subrole matches as before, whatever the window reports.
    assert_eq!(
        matched("Main", "com.example.plain", None, None),
        vec!["plain"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.plain",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs", "plain"]
    );
}

#[test]
fn test_restore_config_defaults() {
    let config = Config::try_from("[options]\n\n[bindings]\n").expect("config should parse");

    assert!(config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_secs(2));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_explicit_values() {
    let config = Config::try_from(
        r#"
[options]

[restore]
enabled = false
startup_grace_ms = 750
missing_windows = "ignore"

[bindings]
"#,
    )
    .expect("config should parse");

    assert!(!config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_millis(750));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_rejects_unsupported_missing_window_policy() {
    let err = Config::try_from(
        r#"
[options]

[restore]
missing_windows = "reserve"

[bindings]
"#,
    )
    .expect_err("unsupported restore missing-window policy should fail");

    assert!(err.to_string().contains("unknown variant"));
}

#[test]
fn test_static_virtual_key_names_can_be_bound() {
    let config = Config::try_from(
        r#"
[options]

[bindings]
window_grow = "alt - minus"
"#,
    )
    .unwrap();
    let minus_keycode = virtual_keycode()
        .find_map(|(key, code)| (*key == "minus").then_some(*code))
        .unwrap();

    assert!(matches!(
        config.find_keybind(minus_keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Grow)))
    ));
}

#[cfg(test)]
#[cfg(feature = "lua")]
mod lua_setup_tests {
    use super::*;
    use mlua::Lua;

    /// Runs a `paneru.setup`-style table (as a Lua chunk that returns it) through
    /// the same `config_from_lua` path `paneru.setup` uses.
    fn config_from_source(source: &str) -> Config {
        let lua = Lua::new();
        let value: mlua::Value = lua.load(source).eval().expect("lua chunk should evaluate");
        config_from_lua(&lua, value).expect("config_from_lua should succeed")
    }

    #[test]
    fn setup_table_populates_accessors() {
        let config = config_from_source(
            r"return {
                default_workspaces = 3,
                options = {
                    sliver_width = 9,
                    focus_follows_mouse = false,
                    preset_stack_heights = { 0.3, 0.7 },
                },
                padding = { top = 10, bottom = 4 },
            }",
        );
        assert_eq!(config.default_workspaces(), 3);
        assert_eq!(config.sliver_width(), 9);
        assert!(!config.focus_follows_mouse());
        assert_eq!(config.preset_stack_heights(), vec![0.3, 0.7]);
        let (top, _right, bottom, _left) = config.edge_padding();
        assert_eq!((top, bottom), (10, 4));
    }

    #[test]
    fn missing_options_and_bindings_are_ok() {
        // Regression guard for the `#[serde(default)]` fix: a table that omits
        // `options` and `bindings` must still deserialize.
        let config = config_from_source(r"return { padding = { top = 4 } }");
        assert_eq!(config.default_workspaces(), 1);
        assert_eq!(config.edge_padding().0, 4);
    }

    #[test]
    fn window_rule_passthrough_is_resolved() {
        let config = config_from_source(
            r#"return {
                windows = { term = { title = "kitty", bindings_passthrough = { "ctrl+alt-h" } } },
            }"#,
        );
        let rules = config.find_window_properties("kitty", "", None, None, None);
        assert_eq!(rules.len(), 1);
        assert!(
            !rules[0].passthrough_keys().is_empty(),
            "passthrough chords should resolve to keycodes"
        );
    }

    #[test]
    fn setup_table_sets_the_stack_limit() {
        let limit = |value: &str| {
            config_from_source(&format!(
                "return {{ options = {{ stack_limit = {value} }} }}"
            ))
            .stack_limit()
        };
        assert_eq!(limit("3"), StackLimit::Count(NonZeroUsize::new(3).unwrap()));
        assert_eq!(limit("\"fit\""), StackLimit::Fit);

        let lua = Lua::new();
        let zero = lua
            .load("return { options = { stack_limit = 0 } }")
            .eval()
            .expect("lua chunk should evaluate");
        assert!(config_from_lua(&lua, zero).is_err());
    }

    #[test]
    fn window_rule_role_and_subrole_are_matched() {
        let config = config_from_source(
            r#"return {
                windows = {
                    dialogs = { title = ".*", subrole = "AXDialog", floating = true },
                    sheets = { title = ".*", role = "AXSheet", index = 2 },
                },
            }"#,
        );

        let rules =
            config.find_window_properties("Save", "", Some("AXWindow"), Some("AXDialog"), None);
        assert_eq!(rules.len(), 1, "only the subrole rule matches a dialog");
        assert_eq!(rules[0].floating, Some(true));

        let rules = config.find_window_properties("Sheet", "", Some("AXSheet"), None, None);
        assert_eq!(rules.len(), 1, "only the role rule matches a sheet");
        assert_eq!(rules[0].index, Some(2));

        assert!(
            config
                .find_window_properties(
                    "Main",
                    "",
                    Some("AXWindow"),
                    Some("AXStandardWindow"),
                    None,
                )
                .is_empty(),
            "neither rule matches a standard window"
        );
    }

    #[test]
    fn non_table_argument_is_rejected() {
        let lua = Lua::new();
        assert!(config_from_lua(&lua, mlua::Value::Integer(3)).is_err());
    }
}

#[test]
fn test_window_rules_match_identifier_and_precedence() {
    let input = r#"
[windows.global_gaps]
title = ".*"
horizontal_padding = 4

[windows.app_wide]
bundle_id = "com.example.editor"
title = ".*"
floating = true
dont_focus = true

[windows.preview_kind]
bundle_id = "com.example.editor"
identifier = "preview-panel"
title = ".*"
floating = false
"#;
    let config = Config::try_from(input).expect("config should parse");

    // Narrower identifier rule wins for `floating` (false), while falling back
    // to the app-wide rule for `dont_focus` (true) and global rule for padding.
    let preview = config.find_window_properties(
        "Preview — Draft.md",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        Some("preview-panel"),
    );
    assert_eq!(preview.len(), 3);
    assert_eq!(preview.iter().find_map(|p| p.floating), Some(false));
    assert_eq!(preview.iter().find_map(|p| p.dont_focus), Some(true));
    assert_eq!(preview.iter().find_map(|p| p.horizontal_padding), Some(4));

    // A document window without the preview identifier misses the narrower rule
    // and gets the app-wide floating = true rule.
    let doc = config.find_window_properties(
        "Draft.md",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        Some("document-window"),
    );
    assert_eq!(doc.len(), 2);
    assert_eq!(doc.iter().find_map(|p| p.floating), Some(true));

    // A window with no identifier never matches a rule that requires one.
    let no_id = config.find_window_properties(
        "Untitled",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        None,
    );
    assert_eq!(no_id.len(), 2);
    assert_eq!(no_id.iter().find_map(|p| p.floating), Some(true));
}

#[test]
fn test_window_rules_equal_specificity_uses_config_order() {
    let input = r#"
[windows.first_rule]
bundle_id = "com.example.app"
title = "Preview"
floating = true

[windows.second_rule]
bundle_id = "com.example.app"
subrole = "AXDialog"
title = ".*"
floating = false
dont_focus = true
"#;
    let config = Config::try_from(input).expect("config should parse");
    // Both rules have specificity 2 (bundle_id + one window-kind matcher).
    // `first_rule` appears earlier so its `floating = true` wins; `second_rule`
    // still supplies `dont_focus = true` because `first_rule` left it unset.
    let props = config.find_window_properties(
        "Preview",
        "com.example.app",
        Some("AXWindow"),
        Some("AXDialog"),
        None,
    );
    assert_eq!(props.len(), 2);
    assert_eq!(props.iter().find_map(|p| p.floating), Some(true));
    assert_eq!(props.iter().find_map(|p| p.dont_focus), Some(true));

    // Reversing their order flips the tie-breaker.
    let reversed = r#"
[windows.second_rule]
bundle_id = "com.example.app"
subrole = "AXDialog"
title = ".*"
floating = false
dont_focus = true

[windows.first_rule]
bundle_id = "com.example.app"
title = "Preview"
floating = true
"#;
    let config = Config::try_from(reversed).expect("config should parse");
    let props = config.find_window_properties(
        "Preview",
        "com.example.app",
        Some("AXWindow"),
        Some("AXDialog"),
        None,
    );
    assert_eq!(props.iter().find_map(|p| p.floating), Some(false));
    assert_eq!(props.iter().find_map(|p| p.dont_focus), Some(true));
}

#[test]
fn menubar_visibility_defaults_to_shown_and_can_be_turned_off() {
    let shown = Config::try_from("").expect("an empty config parses");
    assert!(shown.menubar_visible());
    let hidden =
        Config::try_from("[decorations.menu]\nvisible = false\n").expect("the menu config parses");
    assert!(!hidden.menubar_visible());
}

#[test]
fn an_explicit_configuration_path_is_used_only_when_not_empty() {
    assert_eq!(explicit_configuration_path(None), None);
    assert_eq!(explicit_configuration_path(Some("".into())), None);
    assert_eq!(
        explicit_configuration_path(Some("/tmp/miri/config.toml".into())),
        Some(PathBuf::from("/tmp/miri/config.toml"))
    );
}

#[test]
fn a_missing_explicit_configuration_is_created_at_that_path() {
    let directory = std::env::temp_dir().join(format!("paneru-explicit-{}", std::process::id()));
    let path = directory.join("nested").join("config.toml");
    let _ = std::fs::remove_dir_all(&directory);
    assert!(create_configuration_file_at(&path).expect("the file is created"));
    assert_eq!(
        std::fs::read_to_string(&path).expect("the file is readable"),
        DEFAULT_CONFIGURATION
    );
    assert!(!create_configuration_file_at(&path).expect("an existing file is kept"));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn gesture_paging_defaults_and_overrides_are_resolved() {
    let defaults = Config::default();
    assert!(!defaults.swipe_gesture_paging());
    assert_eq!(defaults.swipe_gesture_page_distance_cm(), 2.0);
    assert!(defaults.swipe_gesture_haptics());

    let enabled = Config::try_from(
        "[swipe.gesture]\npaging = true\npage_distance_cm = 3.5\nhaptics = false\n",
    )
    .unwrap();
    assert!(enabled.swipe_gesture_paging());
    assert_eq!(enabled.swipe_gesture_page_distance_cm(), 3.5);
    assert!(!enabled.swipe_gesture_haptics());

    let disabled = Config::try_from("[swipe.gesture]\npaging = false\nhaptics = true\n").unwrap();
    assert!(!disabled.swipe_gesture_paging());
    assert!(disabled.swipe_gesture_haptics());
}

#[test]
fn gesture_target_defaults_to_the_pointer_and_rejects_unknown_values() {
    assert_eq!(
        Config::default().swipe_gesture_target(),
        SwipeTarget::Pointer
    );
    for (value, target) in [
        ("pointer", SwipeTarget::Pointer),
        ("focused", SwipeTarget::Focused),
    ] {
        let source = format!("[swipe.gesture]\ntarget = \"{value}\"\n");
        assert_eq!(
            Config::try_from(source.as_str())
                .unwrap()
                .swipe_gesture_target(),
            target
        );
    }
    assert!(Config::try_from("[swipe.gesture]\ntarget = \"display\"\n").is_err());
}

#[test]
fn gesture_page_distance_rejects_nonpositive_and_nonfinite_values() {
    for value in ["0", "-1", "nan", "inf", "-inf"] {
        let source = format!("[swipe.gesture]\npage_distance_cm = {value}\n");
        assert!(
            Config::try_from(source.as_str()).is_err(),
            "accepted {value}"
        );
    }
}

#[test]
fn new_window_width_reads_a_ratio_above_zero_and_up_to_one() {
    let width = |value: &str| {
        Config::try_from(format!("[options]\nnew_window_width = {value}\n").as_str())
            .unwrap()
            .new_window_width()
    };
    assert_eq!(Config::default().new_window_width(), None);
    assert_eq!(width("0.5"), Some(0.5));
    assert_eq!(width("1"), Some(1.0));
    for value in ["0", "-0.5", "1.5", "nan", "inf"] {
        assert_eq!(width(value), None, "accepted {value}");
    }
}

#[test]
fn display_layout_policy_reads_restore_keep_or_rules() {
    let policy = |value: &str| {
        Config::try_from(format!("[options]\ndisplay_layout_policy = {value}\n").as_str())
            .map(|config| config.display_layout_policy())
    };
    assert_eq!(
        Config::default().display_layout_policy(),
        DisplayLayoutPolicy::Restore
    );
    assert_eq!(policy("\"restore\"").unwrap(), DisplayLayoutPolicy::Restore);
    assert_eq!(policy("\"keep\"").unwrap(), DisplayLayoutPolicy::Keep);
    assert_eq!(policy("\"rules\"").unwrap(), DisplayLayoutPolicy::Rules);
    assert!(policy("\"forget\"").is_err());
    assert!(policy("1").is_err());
}

#[test]
fn portable_display_transfer_is_off_unless_set() {
    let transfer = |value: &str| {
        Config::try_from(format!("[options]\nportable_display_transfer = {value}\n").as_str())
            .unwrap()
            .portable_display_transfer()
    };
    assert!(!Config::default().portable_display_transfer());
    assert!(transfer("true"));
    assert!(!transfer("false"));
}

#[test]
fn window_rule_display_names_a_kind_or_a_display() {
    let target = |value: &str| {
        Config::try_from(format!("[windows.rule]\ntitle = \".*\"\ndisplay = {value}\n").as_str())
            .map(|config| {
                config.find_window_properties("Window", "", None, None, None)[0]
                    .display
                    .clone()
            })
    };
    for (value, expected) in [
        ("\"built-in\"", DisplayTarget::BuiltIn),
        ("\"Builtin\"", DisplayTarget::BuiltIn),
        ("\"external\"", DisplayTarget::External),
        ("\"main\"", DisplayTarget::Main),
        ("\"PRIMARY\"", DisplayTarget::Main),
        (
            "\" DELL U2720Q \"",
            DisplayTarget::Named("DELL U2720Q".into()),
        ),
        (
            "\"37D8832A-2D66-02CA-B9F7-8F30A301B230\"",
            DisplayTarget::Named("37D8832A-2D66-02CA-B9F7-8F30A301B230".into()),
        ),
    ] {
        assert_eq!(target(value).unwrap(), Some(expected), "{value}");
    }
    assert!(target("\"\"").is_err());
    assert!(target("\"   \"").is_err());
    let unset = Config::try_from("[windows.rule]\ntitle = \".*\"\n").unwrap();
    assert_eq!(
        unset.find_window_properties("Window", "", None, None, None)[0].display,
        None
    );
}

#[test]
fn test_window_params_targets_window_kind() {
    let parse_first = |toml: &str| {
        Config::try_from(toml)
            .expect("config should parse")
            .inner()
            .windows
            .as_ref()
            .expect("windows table present")[0]
            .1
            .clone()
    };

    for title in [".*", "^.*$", ""] {
        let global = parse_first(&format!("[windows.rule]\ntitle = \"{title}\"\n"));
        assert!(!global.targets_window_kind(), "global {title:?}");
        assert_eq!(global.specificity(), 0, "global {title:?}");

        let app_wide = parse_first(&format!(
            "[windows.rule]\nbundle_id = \"notion.id\"\ntitle = \"{title}\"\n"
        ));
        assert!(!app_wide.targets_window_kind(), "app-wide {title:?}");
        assert_eq!(app_wide.specificity(), 1, "app-wide {title:?}");
    }

    let by_identifier = parse_first(
        "[windows.rule]\nbundle_id = \"notion.id\"\nidentifier = \"fixed-panel\"\ntitle = \".*\"\n",
    );
    assert!(by_identifier.targets_window_kind());
    assert_eq!(by_identifier.specificity(), 2);

    let by_role = parse_first("[windows.rule]\nrole = \"AXWindow\"\ntitle = \".*\"\n");
    assert!(by_role.targets_window_kind());
    assert_eq!(by_role.specificity(), 1);

    let by_subrole = parse_first(
        "[windows.rule]\nbundle_id = \"com.example.tools\"\nsubrole = \"AXFloatingWindow\"\ntitle = \".*\"\n",
    );
    assert!(by_subrole.targets_window_kind());
    assert_eq!(by_subrole.specificity(), 2);

    let by_exact_title = parse_first(
        "[windows.rule]\nbundle_id = \"com.example.tools\"\ntitle = \"^Fixed Tool$\"\n",
    );
    assert!(by_exact_title.targets_window_kind());
    assert_eq!(by_exact_title.specificity(), 2);

    let by_partial_title = parse_first("[windows.rule]\ntitle = \"Preview\"\n");
    assert!(by_partial_title.targets_window_kind());
    assert_eq!(by_partial_title.specificity(), 1);
}

#[test]
fn non_finite_numeric_options_and_unsorted_presets_are_sanitized() {
    let config = Config::try_from(
        r"
[options]
animation_speed = nan
sliver_height = nan
window_hidden_ratio = nan
border_opacity = nan
border_width = inf
border_radius = inf
dim_inactive_windows = nan
dim_inactive_color = '#000000'
preset_column_widths = [0.75, nan, -0.5, 0.0, inf, 0.25, 0.5, 0.5]
preset_stack_heights = [0.8, nan, 0.2, 0.5, 0.2]

[swipe]
sensitivity = nan
deceleration = nan
",
    )
    .expect("TOML 1.1 accepts nan/inf floats");

    assert!(!config.has_animation_speed());
    assert!(config.animation_speed().is_finite() && config.animation_speed() > 0.0);
    assert!(!crate::ecs::ease::animates(crate::ecs::ease::duration(
        &config
    )));
    assert_eq!(config.sliver_height(), 1.0);
    assert_eq!(config.window_hidden_ratio(), 0.0);
    assert_eq!(config.border_opacity(), 1.0);
    assert_eq!(config.border_width(), 2.0);
    assert_eq!(config.border_radius(), BorderRadiusOption::Value(10.0));
    assert_eq!(config.dim_inactive_opacity(), 0.0);
    assert_eq!(config.swipe_sensitivity(), 0.35);
    assert_eq!(config.swipe_deceleration(), 4.0);
    assert_eq!(config.preset_column_widths(), vec![0.25, 0.5, 0.75]);
    assert_eq!(config.preset_stack_heights(), vec![0.2, 0.5, 0.8]);

    let zero_speed = Config::try_from("[options]\nanimation_speed = 0.0\n").unwrap();
    assert!(!zero_speed.has_animation_speed());
    assert!(!crate::ecs::ease::animates(crate::ecs::ease::duration(
        &zero_speed
    )));
}
