use std::collections::HashMap;
use std::num::NonZeroUsize;

use bevy::math::IRect;
use regex::Regex;
use serde::{Deserialize, Deserializer, de};
use stdext::function_name;
use tracing::{error, info, warn};

use super::decorations::{self, BorderRadiusOption};
#[cfg(test)]
use super::keymap::serialize_modifier;
use super::keymap::{
    deserialize_modifier, keycode_for_key_name, keymap_for_config_parsing, parse_modifiers,
    resolve_keybinding_str,
};
use super::swipe::SwipeGestureDirection;
use super::{padding, parse_command, swipe};
use crate::{commands::Command, errors::Result, platform::Modifiers};

#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub(super) enum OneOrMore {
    Single(Keybinding),
    Multiple(Vec<Keybinding>),
}

impl OneOrMore {
    pub(super) fn all(&self) -> &[Keybinding] {
        match self {
            OneOrMore::Single(one) => std::slice::from_ref(one),
            OneOrMore::Multiple(many) => many.as_slice(),
        }
    }

    fn all_mut(&mut self) -> &mut [Keybinding] {
        match self {
            OneOrMore::Single(one) => std::slice::from_mut(one),
            OneOrMore::Multiple(many) => many.as_mut_slice(),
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
pub(super) struct InnerConfig {
    // Defaulted so a config may omit these; otherwise serde requires them.
    #[serde(default)]
    pub(super) options: MainOptions,
    #[serde(default)]
    pub(super) bindings: HashMap<String, OneOrMore>,
    #[serde(default, deserialize_with = "deserialize_ordered_windows")]
    pub(super) windows: Option<Vec<(String, WindowParams)>>,
    pub(super) decorations: Option<decorations::DecorationsOptions>,
    pub(super) default_workspaces: Option<u32>,
    pub(super) swipe: Option<swipe::SwipeOptions>,
    pub(super) padding: Option<padding::PaddingOptions>,
    pub(super) restore: Option<RestoreOptions>,
    #[serde(default)]
    pub(super) overview: OverviewOptions,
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
    pub(super) fn new(input: &str) -> Result<InnerConfig> {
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
        Ok(Self::resolve_virtual_keys(config, &virtual_keys))
    }

    #[cfg(test)]
    pub(super) fn parse_config_with_virtual_keys(
        input: &str,
        virtual_keys: &[(String, u8)],
    ) -> Result<InnerConfig> {
        let config: InnerConfig = toml::from_str(input)?;
        Ok(Self::resolve_virtual_keys(config, virtual_keys))
    }

    fn resolve_virtual_keys(mut config: InnerConfig, virtual_keys: &[(String, u8)]) -> InnerConfig {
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

        config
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

/// The `[overview]` table: what the window overview shows on its cards.
#[derive(Clone, Debug, Deserialize, Default)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct OverviewOptions {
    /// Show pictures of the windows on their cards, if the engine has the
    /// Screen Recording permission, which it never asks for here. Without
    /// either, the cards show app icons and nothing is captured. Default: true.
    pub previews: Option<bool>,

    /// How many of those pictures are live, starting with the selected window
    /// and the ones next to it. The others are still. Default: 4.
    pub live_previews: Option<usize>,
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
    /// Automatically center the focused column when switching focus (`false`,
    /// `"wide"` for displays with aspect ratio >= 2:1, or `true`).
    pub auto_center: Option<AutoCenter>,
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
    /// for as many as fit in the column at the minimum window height (or no
    /// limit when `stack_layout = "full_height"`). A number is capped at that
    /// same count in `"split"` mode. Default: 5.
    pub stack_limit: Option<StackLimit>,

    /// How windows in a multi-window stack share their column's vertical space:
    /// `"split"` divides column height across stacked windows; `"full_height"`
    /// gives every stacked window 100% column height with one window in front.
    /// Default: split.
    pub stack_layout: Option<StackLayout>,

    /// Which side of its stack a stacked window opens on, in a column of its
    /// own, when it is maximized: `"left"` or `"right"`. Default: right.
    pub maximized_window_side: Option<MaximizedWindowSide>,

    /// Which adjacent column receives focus when a focused window closes or
    /// its app quits: `"left"` or `"right"`. Falls back to the opposite side
    /// at the end of a strip. Default: left.
    pub focus_on_close: Option<FocusOnClose>,

    /// If enabled, an empty virtual workspace is removed once it is out of
    /// view. The last one stays.
    /// Default: false.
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

pub(super) fn sanitize_presets(raw: &[f64]) -> Vec<f64> {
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

/// When focusing a column automatically centers it on its display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutoCenter {
    /// Scroll only far enough to reveal the focused column (`auto_center = false`).
    #[default]
    Off,
    /// Center on wide displays (aspect ratio >= 2:1); reveal on narrower displays (`auto_center = "wide"`).
    Wide,
    /// Center on every display (`auto_center = true`).
    Always,
}

impl AutoCenter {
    /// Whether `bounds` qualifies as a wide display (aspect ratio 2:1 or wider).
    ///
    /// Uses display bounds below the menu bar (`Display::bounds()`) rather than
    /// usable viewport bounds so Dock auto-hide and outer padding never flip a
    /// 16:9 or 16:10 display into wide mode, and uses aspect ratio rather than
    /// logical width so display scaling does not misclassify high-density laptop
    /// screens.
    #[must_use]
    pub const fn is_wide_display(bounds: IRect) -> bool {
        let width = bounds.width();
        let height = bounds.height();
        height > 0 && width >= height.saturating_mul(2)
    }

    /// Whether automatic centering applies on a display with `display_bounds`.
    #[must_use]
    pub const fn applies_to(self, display_bounds: IRect) -> bool {
        match self {
            Self::Off => false,
            Self::Wide => Self::is_wide_display(display_bounds),
            Self::Always => true,
        }
    }
}

impl From<bool> for AutoCenter {
    fn from(value: bool) -> Self {
        if value { Self::Always } else { Self::Off }
    }
}

impl<'de> Deserialize<'de> for AutoCenter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AutoCenterVisitor;

        impl de::Visitor<'_> for AutoCenterVisitor {
            type Value = AutoCenter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"false, true, or "wide""#)
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<AutoCenter, E> {
                Ok(AutoCenter::from(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<AutoCenter, E> {
                if value == "wide" {
                    Ok(AutoCenter::Wide)
                } else {
                    Err(E::invalid_value(de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(AutoCenterVisitor)
    }
}

#[cfg(test)]
impl serde::Serialize for AutoCenter {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Off => serializer.serialize_bool(false),
            Self::Wide => serializer.serialize_str("wide"),
            Self::Always => serializer.serialize_bool(true),
        }
    }
}

/// How windows in a multi-window stack share their column's vertical space.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum StackLayout {
    /// Stacked windows divide the column's height vertically.
    #[default]
    Split,
    /// Every stacked window fills the column's full height, with one window in front.
    FullHeight,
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

/// `WindowParams` defines rules and properties for specific windows based on their title or bundle ID.
/// These parameters can override default window management behavior, such as forcing a window to float or setting its initial index.
#[derive(Clone, Debug, Deserialize)]
pub struct WindowParams {
    /// A regular expression to match against the window's title.
    #[serde(deserialize_with = "deserialize_title")]
    pub(super) title: Regex,
    /// An optional bundle identifier to match against the application's bundle ID.
    pub(super) bundle_id: Option<String>,
    /// An optional accessibility role (e.g. `AXWindow`) the window must report exactly.
    pub(super) role: Option<String>,
    /// An optional accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`) the
    /// window must report exactly.
    pub(super) subrole: Option<String>,
    /// An optional accessibility identifier (`AXIdentifier`) the window must report
    /// exactly.
    pub(super) identifier: Option<String>,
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
    /// The number of the desktop that a new window goes to, counted from 1 from
    /// the left.
    #[serde(default, deserialize_with = "deserialize_desktop")]
    pub virtual_workspace: Option<u32>,
    /// Keyboard shortcuts that should be passed through to this app instead of
    /// being intercepted by paneru. Uses the same `"modifier+modifier-key"`
    /// format as `[bindings]` (e.g. `"ctrl+alt-h"`).
    #[serde(default)]
    pub(super) bindings_passthrough: Vec<String>,
    /// Resolved `(keycode, modifiers)` pairs from `bindings_passthrough`.
    #[serde(skip)]
    pub(super) parsed_passthrough: Vec<(u8, Modifiers)>,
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
            virtual_workspace: None,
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
    pub(super) fn specificity(&self) -> u8 {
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

/// The highest desktop that a `[windows]` rule can name, so the most that it can
/// add to a display. macOS has no more Spaces on one.
pub const MAX_RULE_DESKTOP: u32 = 16;

/// Reads the number of a desktop. Any value that is none gives `None`, so the
/// rest of its rule still counts.
fn deserialize_desktop<'de, D>(deserializer: D) -> std::result::Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    struct DesktopVisitor;

    impl<'de> de::Visitor<'de> for DesktopVisitor {
        type Value = Option<u32>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "a desktop number from 1 to {MAX_RULE_DESKTOP}")
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
            let number = u32::try_from(value)
                .ok()
                .filter(|number| (1..=MAX_RULE_DESKTOP).contains(number));
            if number.is_none() {
                warn!("virtual_workspace = {value} is no desktop from 1 to {MAX_RULE_DESKTOP}");
            }
            Ok(number)
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
            let number = u32::try_from(value)
                .ok()
                .filter(|number| (1..=MAX_RULE_DESKTOP).contains(number));
            if number.is_none() {
                warn!("virtual_workspace = {value} is no desktop from 1 to {MAX_RULE_DESKTOP}");
            }
            Ok(number)
        }

        fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
            warn!("virtual_workspace = {value} is no desktop from 1 to {MAX_RULE_DESKTOP}");
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
            warn!("virtual_workspace = {value} is no desktop from 1 to {MAX_RULE_DESKTOP}");
            Ok(None)
        }

        fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
            warn!("virtual_workspace = {value:?} is no desktop from 1 to {MAX_RULE_DESKTOP}");
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> std::result::Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_seq<A: de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            warn!("virtual_workspace must be a desktop from 1 to {MAX_RULE_DESKTOP}");
            Ok(None)
        }

        fn visit_map<A: de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while map
                .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                .is_some()
            {}
            warn!("virtual_workspace must be a desktop from 1 to {MAX_RULE_DESKTOP}");
            Ok(None)
        }
    }

    deserializer.deserialize_any(DesktopVisitor)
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
