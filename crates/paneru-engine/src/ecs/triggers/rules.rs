use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, Without};
use bevy::ecs::system::{Commands, Local, NonSendMut, Populated, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use notify::event::{MetadataKind, ModifyKind};
use notify::{EventKind, Watcher};
use std::path::PathBuf;
use tracing::{Level, debug, error, info, instrument};

use crate::config::Config;
use crate::ecs::display_rules::RuleScope;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, FloatsWhenRestored, LayoutPosition, Position,
    PreviousManagedStrip, Rejoin, Unmanaged, WindowProperties,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager, WindowPadding};
use crate::util::symlink_target;

const MAX_WINDOW_PADDING: i32 = 50;

pub(super) fn clamped_window_padding(properties: &WindowProperties) -> (i32, i32) {
    (
        properties.horizontal_padding().clamp(0, MAX_WINDOW_PADDING),
        properties.vertical_padding().clamp(0, MAX_WINDOW_PADDING),
    )
}

type ManagedWindowPadding<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Window,
        &'static ChildOf,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
    ),
    Without<Unmanaged>,
>;

/// Re-applies per-window `horizontal_padding` and `vertical_padding` rules to
/// already-open managed windows whenever [`Config`] changes (TOML or Lua reload).
///
/// Only windows whose clamped padding actually changed are mutated or marked
/// dirty; floating, minimized, and hidden windows are excluded (becoming tiled
/// again re-applies padding in [`super::window_managed_trigger`]).
#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn refresh_window_padding(
    mut windows: ManagedWindowPadding,
    apps: Query<&Application>,
    config: Res<Config>,
) {
    for (mut window, child_of, mut position, mut bounds, mut layout_position) in &mut windows {
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        let properties = WindowProperties::new(app, &window, &config);
        let (horizontal, vertical) = clamped_window_padding(&properties);
        if horizontal == window.horizontal_padding() && vertical == window.vertical_padding() {
            continue;
        }
        window.set_padding(WindowPadding::Horizontal(horizontal));
        window.set_padding(WindowPadding::Vertical(vertical));
        if !window.is_full_screen() {
            layout_position.set_changed();
            position.set_changed();
            bounds.set_changed();
        }
    }
}

type ReloadPlacementWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static ChildOf,
        Option<&'static Unmanaged>,
        Option<&'static crate::ecs::ManualPlacementOverride>,
    ),
>;

type ReloadPlacementStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<crate::ecs::NativeFullscreenMarker>,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct WindowRuleParams<'w, 's> {
    windows: ReloadPlacementWindows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    workspaces: ReloadPlacementStrips<'w, 's>,
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    overrides: Res<'w, TileOverrides>,
    config: Res<'w, Config>,
}

/// Re-applies floating/tiled window rules to already-open windows after a live
/// config reload (TOML or Lua), using the remaining rules and normal defaults,
/// and moves each window to the display its rule names.
///
/// Manual Float or Tile overrides take priority until the user cancels them or
/// closes the window. Minimized windows update their `FloatsWhenRestored`
/// marker so deminimizing honors the current rules; hidden windows re-evaluate
/// rules when their app shows again, and native-fullscreen windows are left on
/// their fullscreen strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn refresh_window_placement(
    mut params: WindowRuleParams,
    mut last_generation: Local<u64>,
    mut commands: Commands,
) {
    let generation = params.config.reload_generation();
    if *last_generation == generation {
        return;
    }
    *last_generation = generation;
    apply_window_rules(&mut params, RuleScope::Display, &mut commands);
}

/// Applies every `[windows]` rule to the open windows, as the `rules` display
/// layout policy does after a display change: floating or tiled, the display,
/// the width, and the column index.
pub(crate) fn reapply_window_rules(mut params: WindowRuleParams, mut commands: Commands) {
    apply_window_rules(&mut params, RuleScope::All, &mut commands);
}

fn apply_window_rules(params: &mut WindowRuleParams, scope: RuleScope, commands: &mut Commands) {
    let mut ordered = params.windows.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(entity, ..)| *entity);
    for (entity, window, child_of, unmanaged, manual_override) in ordered {
        if window.is_full_screen()
            || params
                .workspaces
                .iter()
                .any(|(strip, _, _, is_fs)| is_fs && strip.contains(entity))
        {
            continue;
        }
        let Ok(app) = params.apps.get(child_of.parent()) else {
            continue;
        };
        let properties = WindowProperties::new(app, window, &params.config);
        if matches!(unmanaged, Some(Unmanaged::Hidden)) {
            if scope == RuleScope::All || properties.display_target().is_some() {
                commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::defer(world, entity, scope);
                });
            }
            continue;
        }
        if manual_override.is_none() && !params.overrides.has_override(window, app) {
            let desired_floating = properties.floating();
            if matches!(unmanaged, Some(Unmanaged::Minimized)) {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    if desired_floating {
                        entity_commands.try_insert(FloatsWhenRestored);
                    } else {
                        entity_commands.try_remove::<FloatsWhenRestored>();
                    }
                }
                if scope == RuleScope::All || properties.display_target().is_some() {
                    commands.queue(move |world: &mut World| {
                        crate::ecs::display_rules::defer(world, entity, scope);
                    });
                }
                continue;
            }
            set_floating(
                entity,
                matches!(unmanaged, Some(Unmanaged::Floating)),
                desired_floating,
                &mut params.workspaces,
                &params.displays,
                &params.config,
                commands,
            );
        }
        if matches!(unmanaged, Some(Unmanaged::Minimized)) {
            if scope == RuleScope::All || properties.display_target().is_some() {
                commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::defer(world, entity, scope);
                });
            }
            continue;
        }
        if scope == RuleScope::All || properties.display_target().is_some() {
            commands.queue(move |world: &mut World| {
                crate::ecs::display_rules::place(world, entity, &properties, scope);
            });
        }
    }
}

/// Floats tiled `entity` when `desired` and tiles floating `entity` when not.
fn set_floating(
    entity: Entity,
    is_floating: bool,
    desired: bool,
    workspaces: &mut ReloadPlacementStrips,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) {
    if !is_floating && desired {
        let inactive_strip = workspaces
            .iter()
            .find(|(strip, _, active, _)| !active && strip.contains(entity))
            .and_then(|(strip, _, _, _)| {
                strip
                    .index_of(entity)
                    .ok()
                    .map(|index| PreviousManagedStrip {
                        workspace_id: strip.id(),
                        virtual_index: strip.virtual_index,
                        index,
                        rejoin: Rejoin::AnyRow,
                    })
            });
        if let Some((mut strip, strip_parent, _, _)) = workspaces
            .iter_mut()
            .find(|(strip, _, _, _)| strip.maximized(entity).is_some())
            && let Ok((display, dock)) = displays.get(strip_parent.parent())
        {
            let viewport = display.actual_display_bounds(dock, config);
            crate::ecs::maximize::restore_tiled(
                entity,
                &mut strip,
                crate::ecs::layout::RestoreTo::Float,
                viewport,
                commands,
            );
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(Unmanaged::Floating);
            // `window_unmanaged_trigger` records `Rejoin::VisibleRow`; for a
            // window on an inactive strip, allow a later rule removal to
            // return it to its original strip instead of pulling it onto the
            // active one.
            if let Some(previous) = inactive_strip {
                entity_commands.try_insert(previous);
            }
        }
    } else if is_floating
        && !desired
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_remove::<Unmanaged>();
    }
}

/// Computes the passthrough keybinding set for the given window/app and
/// publishes it to the input thread. Called on focus change and config reload.
pub(in crate::ecs) fn update_passthrough(window: &Window, app: &Application, config: &Config) {
    let properties = WindowProperties::new(app, window, config);
    crate::platform::input::set_focused_passthrough(properties.passthrough_keys());
}

/// Computes the app-level passthrough keybinding set for `bundle_id` (matching
/// rules that apply regardless of window title) and publishes it to the input
/// thread.
pub(in crate::ecs) fn update_bundle_passthrough(bundle_id: &str, config: &Config) {
    let keys = config
        .find_window_properties("", bundle_id, None, None, None)
        .into_iter()
        .flat_map(|p| p.passthrough_keys().to_vec())
        .collect();
    crate::platform::input::set_focused_passthrough(keys);
}

/// Computes the app-level passthrough keybinding set for `app` (matching rules
/// that apply regardless of window title) and publishes it to the input thread.
/// Used when an app becomes frontmost before (or without) a focused window, so
/// the previous app's passthrough keys do not linger.
pub(in crate::ecs) fn update_app_passthrough(app: &Application, config: &Config) {
    let bundle_id = app.bundle_id().unwrap_or_default();
    update_bundle_passthrough(&bundle_id, config);
}

/// Re-applies the configuration side effects that must follow any config change:
/// the per-display menubar-height override and the focused window's passthrough
/// keys. Shared by the TOML reload trigger ([`refresh_configuration_trigger`])
/// and the Lua reload system so both config sources behave identically on reload.
pub(crate) fn apply_config_side_effects(
    config: &Config,
    displays: &mut Query<&mut Display>,
    windows: &Windows,
    applications: &Query<&Application>,
) {
    let height = config.menubar_height();
    for mut display in &mut *displays {
        display.set_menubar_height_override(height);
    }

    // Recompute passthrough keys for the currently focused window only if its
    // app is still frontmost; otherwise fall back to the frontmost app so a
    // stale FocusedMarker does not restore exclusions after switching to an
    // app with no managed windows (e.g. Finder desktop).
    if let Some((window, entity)) = windows.focused()
        && let Some(parent) = windows.parent_of(entity)
        && let Ok(app) = applications.get(parent)
        && app.is_frontmost()
    {
        update_passthrough(window, app, config);
    } else if let Some(app) = applications.iter().find(|app| app.is_frontmost()) {
        update_app_passthrough(app, config);
    } else if let Some(bundle_id) = crate::manager::app::native_frontmost_bundle_id() {
        update_bundle_passthrough(&bundle_id, config);
    } else {
        crate::platform::input::set_focused_passthrough(Vec::new());
    }
}

/// The TOML files to reload after `events`, each one once.
///
/// Programs save in different ways. Some write into the file. Others put a new
/// file in its place, which macOS reports as only a rename, or as a removal
/// and a creation. So this asks whether the file is there now, not what the
/// event says happened to it. Only a change of permissions or extended
/// attributes says that the content is the same.
pub(super) fn changed_config_files<'a>(
    events: impl Iterator<Item = &'a notify::Event>,
) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    for event in events {
        match event.kind {
            // `PollWatcher` reports a new modification time.
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)) => (),
            EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_)) => continue,
            _ => (),
        }
        for path in &event.paths {
            // The Lua init script shares this watcher and `ConfigRefresh` event;
            // it is reloaded separately by `lua_reload_system`. Skip it here so
            // we never try to TOML-parse a Lua file.
            let is_lua = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"));
            if !is_lua && !changed.contains(path) && path.exists() {
                changed.push(path.clone());
            }
        }
    }
    changed
}

/// Reloads the configuration when its file changes. A file that is gone keeps
/// the last settings and stays watched, because a new one may take its place.
pub(in crate::ecs) fn refresh_configuration_trigger(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
    mut config: ResMut<Config>,
    mut watcher: Option<NonSendMut<Box<dyn Watcher>>>,
    windows: Windows,
    mut displays: Query<&mut Display>,
    applications: Query<&Application>,
) {
    let changed = changed_config_files(messages.read().filter_map(|event| match event {
        Event::ConfigRefresh(event) => Some(event),
        _ => None,
    }));
    let Some(ref mut watcher) = watcher else {
        return;
    };
    // An init.lua disables the TOML path entirely, so there is nothing here
    // to reload (see `CONFIGURATION_FILE`).
    if changed.is_empty() || crate::config::CONFIGURATION_FILE.is_none() {
        return;
    }

    for path in &changed {
        if let Some(symlink) = symlink_target(path) {
            debug!(
                "symlink '{}' changed, replacing the watcher.",
                symlink.display()
            );
            if let Some(new_watcher) = crate::ecs::rewatch_configs(&window_manager, path.as_path())
            {
                **watcher = new_watcher;
            }
        }
        info!("Reloading configuration file; {}", path.display());
        _ = config.reload_config(path.as_path()).inspect_err(|err| {
            error!("loading config '{}': {err}", path.display());
        });
    }

    apply_config_side_effects(&config, &mut displays, &windows, &applications);
}
