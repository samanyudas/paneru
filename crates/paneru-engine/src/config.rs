use std::{
    fs::read_to_string,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use arc_swap::{ArcSwap, Guard};
use bevy::ecs::resource::Resource;
use stdext::function_name;
#[cfg(feature = "lua")]
use tracing::error;

use self::decorations::{
    BorderRadiusOption, DescriptorStyle, IndicatorFormat, IndicatorStyle, MenubarOrientation,
};
use self::swipe::{SwipeGestureDirection, SwipeTarget};
use crate::{
    commands::Command,
    errors::{Error, Result},
    manager::ProcessApi,
    platform::{Modifiers, macos_major_version},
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
mod files;
mod keymap;
pub mod padding;
mod schema;
pub mod snippet;
pub mod swipe;
#[cfg(test)]
mod tests;

use self::files::DEFAULT_CONFIGURATION;
#[cfg(all(test, feature = "lua"))]
pub(crate) use self::files::DEPRECATED_OPTION_KEYS;
pub use self::files::{
    CONFIGURATION_FILE, deprecated_options_in_file, deprecated_options_in_input,
    discover_configuration_file,
};
#[cfg(feature = "lua")]
pub use self::files::{discover_lua_file, ensure_lua_file};
pub(crate) use self::keymap::deserialize_modifier;
#[cfg(test)]
pub(crate) use self::keymap::serialize_modifier;
#[cfg(feature = "lua")]
pub(crate) use self::keymap::{format_modifiers, prime_virtual_keymap, resolve_chord};
pub use self::schema::{
    AutoCenter, DisplayLayoutPolicy, DisplayTarget, FocusOnClose, InitialWindowWidth,
    InitialWindowWidthMode, Keybinding, MainOptions, MaximizedWindowSide, MissingWindowBehavior,
    OverviewOptions, RestoreOptions, StackLayout, StackLimit, WindowParams,
    default_preset_column_widths, default_preset_stack_heights,
};
use self::schema::{InnerConfig, sanitize_presets};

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
            .flat_map(schema::OneOrMore::all)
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

    /// Returns `true` if any configured `[windows]` rule sets `manage = true`.
    pub fn has_forced_manage_rules(&self) -> bool {
        self.inner().windows.as_ref().is_some_and(|windows| {
            windows
                .iter()
                .any(|(_, params)| params.manage == Some(true))
        })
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

    /// How many fingers swipe the window overview open and closed. `None`
    /// when the strip swipe uses the same number.
    pub fn overview_swipe_fingers(&self) -> Option<usize> {
        self.inner()
            .swipe
            .as_ref()
            .and_then(|swipe| swipe.gesture.as_ref())
            .and_then(|gesture| gesture.overview_fingers)
            .filter(|fingers| Some(*fingers) != self.swipe_gesture_fingers())
    }

    /// Whether the cards of the window overview show pictures of the windows.
    pub fn overview_previews(&self) -> bool {
        self.inner().overview.previews.unwrap_or(false)
    }

    /// How many pictures in the window overview are live.
    pub fn overview_live_previews(&self) -> usize {
        self.inner().overview.live_previews.unwrap_or(4)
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
    /// display in split mode (see `effective_stack_limit`).
    pub fn stack_limit(&self) -> StackLimit {
        self.inner().options.stack_limit.unwrap_or_default()
    }

    /// How windows in a multi-window stack share their column's vertical space.
    pub fn stack_layout(&self) -> StackLayout {
        self.inner().options.stack_layout.unwrap_or_default()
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

    pub fn auto_center_mode(&self) -> AutoCenter {
        self.inner().options.auto_center.unwrap_or_default()
    }

    /// Whether automatic centering applies on a display with `display_bounds`.
    pub fn auto_center_for(&self, display_bounds: bevy::math::IRect) -> bool {
        self.auto_center_mode().applies_to(display_bounds)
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

impl std::str::FromStr for Config {
    type Err = crate::errors::Error;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Config {
            inner: Arc::new(ArcSwap::from_pointee(InnerConfig::new(input)?)),
            reload_generation: Arc::new(AtomicU64::new(0)),
        })
    }
}

impl TryFrom<&str> for Config {
    type Error = crate::errors::Error;

    fn try_from(input: &str) -> std::result::Result<Self, Self::Error> {
        input.parse()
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
        let virtual_keys = keymap::virtual_keymap();
        if let Some(windows) = &mut inner.windows {
            for (_, params) in windows.iter_mut() {
                for chord in &params.bindings_passthrough {
                    match keymap::resolve_keybinding_str(chord, virtual_keys) {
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
