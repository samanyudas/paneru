use std::{
    env,
    fs::{OpenOptions, create_dir_all, read_to_string},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use stdext::function_name;
use tracing::{info, warn};

use crate::errors::Result;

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

pub(super) const DEFAULT_CONFIGURATION: &str =
    "# Paneru configuration\n\n[options]\n\n[bindings]\n";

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

pub(super) fn create_default_file_at(
    path: &Path,
    content: &str,
    kind: &str,
) -> std::io::Result<bool> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{kind} path has no parent"),
        )
    })?;
    if !parent.as_os_str().is_empty() {
        create_dir_all(parent)?;
    }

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

pub(super) fn create_configuration_file_at(path: &Path) -> std::io::Result<bool> {
    create_default_file_at(path, DEFAULT_CONFIGURATION, "configuration")
}

/// The path in `PANERU_CONFIG`, when it is set and not empty.
fn explicit_configuration_file() -> Option<PathBuf> {
    explicit_configuration_path(env::var_os("PANERU_CONFIG"))
}

pub(super) fn explicit_configuration_path(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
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

/// Finds the first existing Lua init script from supported locations.
/// Honors `$PANERU_LUA` first, falling back to `$HOME/.paneru.lua` and XDG
/// locations if it does not exist.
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
/// Returns `Ok(None)` instead if a `paneru.toml` already exists or
/// `$PANERU_CONFIG` names one: planting a script beside a TOML would silently
/// override it (see [`CONFIGURATION_FILE`]).
#[cfg(feature = "lua")]
pub fn ensure_lua_file() -> std::io::Result<Option<PathBuf>> {
    if let Some(path) = discover_lua_file() {
        return Ok(Some(path));
    }
    if let Some(toml) = discover_configuration_file().or_else(explicit_configuration_file) {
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
pub(super) fn create_lua_file_at(path: &Path) -> std::io::Result<bool> {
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
