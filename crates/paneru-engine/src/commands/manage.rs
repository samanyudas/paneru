use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::Has;
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use tracing::{Level, debug, error, info, instrument};

use super::{
    Direction, Operation, Side, filter_window_operations, focus_into_view, get_window_in_direction,
};
use crate::config::Config;
use crate::config::snippet::{RuleSubject, SnippetDialect, window_rule_snippet};
use crate::ecs::layout::{Column, LayoutStrip, RestoreTo, effective_stack_limit};
use crate::ecs::maximize::restore_tiled;
use crate::ecs::params::{ActiveDisplayMut, Windows};
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, NativeFullscreenMarker, PendingWidthSettlement,
    ResizeMarker, SpawnCommandsExt, Unmanaged, WidthRun, WindowProperties,
};
use crate::events::Event;
use crate::manager::{Application, Display};

type ManageWorkspaces<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        &'static ChildOf,
        Has<NativeFullscreenMarker>,
    ),
>;

#[derive(SystemParam)]
pub(super) struct ManageWindowEnv<'w, 's> {
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    workspaces: ManageWorkspaces<'w, 's>,
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    config: Res<'w, Config>,
    overrides: ResMut<'w, TileOverrides>,
}

/// Floats a specific tiled window by macOS window ID without depending on focus.
/// No-op if the window does not exist, is already unmanaged, or is fullscreen.
fn float_window_by_id(
    target_id: crate::platform::WinID,
    env: &mut ManageWindowEnv,
    commands: &mut Commands,
) {
    let Some((_, entity)) = env.windows.find(target_id) else {
        return;
    };
    let Some((window, entity, unmanaged)) = env.windows.get_managed(entity) else {
        return;
    };
    let app = env
        .windows
        .parent_of(entity)
        .and_then(|parent| env.apps.get(parent).ok());
    if unmanaged.is_some()
        || window.is_full_screen()
        || window.is_minimized()
        || app.is_some_and(|app| app.is_hidden())
        || env
            .workspaces
            .iter()
            .any(|(strip, _, _, is_fs)| is_fs && strip.contains(entity))
    {
        return;
    }
    let rule_floating =
        app.is_some_and(|app| WindowProperties::new(app, window, &env.config).floating());
    if !rule_floating && let Some(app) = app {
        env.overrides
            .remember(window, app, crate::ecs::ManualPlacementOverride::Float);
    } else {
        env.overrides.forget(window.id());
    }
    let inactive_strip = env
        .workspaces
        .iter()
        .find(|(strip, active, _, _)| !active && strip.contains(entity))
        .and_then(|(strip, _, _, _)| {
            strip
                .index_of(entity)
                .ok()
                .map(|index| crate::ecs::PreviousManagedStrip {
                    workspace_id: strip.id(),
                    virtual_index: strip.virtual_index,
                    index,
                    rejoin: crate::ecs::Rejoin::AnyRow,
                })
        });
    if let Some((mut strip, _, child_of, _)) = env
        .workspaces
        .iter_mut()
        .find(|(strip, _, _, _)| strip.maximized(entity).is_some())
        && let Ok((display, dock)) = env.displays.get(child_of.parent())
    {
        let viewport = display.actual_display_bounds(dock, &env.config);
        restore_tiled(entity, &mut strip, RestoreTo::Float, viewport, commands);
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if rule_floating {
            entity_commands.try_remove::<crate::ecs::ManualPlacementOverride>();
        } else {
            entity_commands.try_insert(crate::ecs::ManualPlacementOverride::Float);
        }
        entity_commands.try_insert(Unmanaged::Floating);
        if let Some(previous) = inactive_strip {
            entity_commands.try_insert(previous);
        }
    }
}

/// Toggles the focused window between managed (tiled) and floating, or floats a
/// specific window by ID when given [`Operation::FloatId`].
pub(super) fn manage_window(
    mut messages: MessageReader<Event>,
    mut env: ManageWindowEnv,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::Manage | Operation::FloatId(_))
    })
    .next()
    .cloned() else {
        return;
    };

    if let Operation::FloatId(target_id) = operation {
        float_window_by_id(target_id, &mut env, &mut commands);
        return;
    }

    toggle_focused_window_managed(&mut env, &mut commands);
}

fn toggle_focused_window_managed(env: &mut ManageWindowEnv, commands: &mut Commands) {
    let Some((window, entity, unmanaged)) = env
        .windows
        .focused()
        .and_then(|(_, entity)| env.windows.get_managed(entity))
    else {
        return;
    };
    if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) || window.is_minimized()
    {
        debug!(
            "not toggling window {}: window is minimized or hidden",
            window.id()
        );
        return;
    }
    if window.is_full_screen() {
        debug!(
            "not toggling window {}: window is in native full screen",
            window.id()
        );
        return;
    }
    // The focus mark stays on the last managed window while macOS focuses a
    // window the engine does not manage. Only skip when the owning app is no
    // longer frontmost or reports another window, so an app too busy to answer
    // can still float its window.
    let app = env
        .windows
        .parent_of(entity)
        .and_then(|parent| env.apps.get(parent).ok());
    let focused_elsewhere = app.is_some_and(|app| {
        !app.is_frontmost() || app.focused_window_id().is_ok_and(|id| id != window.id())
    });
    if focused_elsewhere {
        debug!(
            "not toggling window {}: macOS has focused another window",
            window.id()
        );
        return;
    }
    debug!(
        "window: {} {entity} unmanaged: {}.",
        window.id(),
        unmanaged.is_some()
    );
    let was_unmanaged = unmanaged.is_some();
    let rule_floating =
        app.is_some_and(|app| WindowProperties::new(app, window, &env.config).floating());
    // Tiling a window that a floating rule matches overrides the rule for that
    // window alone, until it floats again or closes. Floating a window that
    // rules/defaults keep tiled likewise records a manual Float override until
    // the user tiles it again or closes it.
    let manual_override = if was_unmanaged {
        if let Some(app) = app
            && matches!(unmanaged, Some(Unmanaged::Floating))
            && rule_floating
        {
            env.overrides
                .remember(window, app, crate::ecs::ManualPlacementOverride::Tile);
            Some(crate::ecs::ManualPlacementOverride::Tile)
        } else {
            env.overrides.forget(window.id());
            None
        }
    } else if !rule_floating && let Some(app) = app {
        env.overrides
            .remember(window, app, crate::ecs::ManualPlacementOverride::Float);
        Some(crate::ecs::ManualPlacementOverride::Float)
    } else {
        env.overrides.forget(window.id());
        (!rule_floating).then_some(crate::ecs::ManualPlacementOverride::Float)
    };
    // A maximized window is restored first, so it floats at the size it had
    // before.
    if !was_unmanaged
        && let Some((mut strip, _, child_of, _)) = env
            .workspaces
            .iter_mut()
            .find(|(strip, _, _, _)| strip.maximized(entity).is_some())
        && let Ok((display, dock)) = env.displays.get(child_of.parent())
    {
        let viewport = display.actual_display_bounds(dock, &env.config);
        restore_tiled(entity, &mut strip, RestoreTo::Float, viewport, commands);
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if let Some(choice) = manual_override {
            entity_commands.try_insert(choice);
        } else {
            entity_commands.try_remove::<crate::ecs::ManualPlacementOverride>();
        }
        if was_unmanaged {
            entity_commands.try_remove::<Unmanaged>();
        } else {
            entity_commands.try_insert(Unmanaged::Floating);
        }
    }

    // Going floating -> managed only flips the component. Nothing else in
    // the pipeline reinserts the window into a strip, so if it had been
    // stripped of membership (spawn-floating path in window_unmanaged_trigger
    // strip.removes; orphan rescue in find_orphaned_workspaces despawns the
    // strip) the toggle is invisible — the window stays where it floated
    // and the user thinks the keybind is broken. Append to the active
    // strip and reshuffle so the layout pipeline tiles it.
    if was_unmanaged
        && !env
            .workspaces
            .iter()
            .any(|(strip, _, _, _)| strip.contains(entity))
        && let Some(mut strip) = env
            .workspaces
            .iter_mut()
            .find_map(|(strip, active, _, _)| active.then_some(strip))
    {
        strip.append(entity);
        commands.reshuffle_around(entity);
    }
}

/// Copies a `[windows]` configuration rule for the focused window to the
/// clipboard, so the user can paste a working starting point instead of
/// guessing the app's bundle id and transcribing the title into a regex.
pub(super) fn copy_window_rule(
    mut messages: MessageReader<Event>,
    windows: Windows,
    apps: Query<&Application>,
    dialect: Res<SnippetDialect>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::CopyRule))
        .next()
        .is_none()
    {
        return;
    }

    let Some((window, app)) = windows
        .focused()
        .and_then(|(window, entity)| Some((window, apps.get(windows.parent_of(entity)?).ok()?)))
    else {
        debug!("no focused window to copy a rule for");
        return;
    };

    let bundle_id = app.bundle_id().unwrap_or_default();
    let title = window.title().unwrap_or_default();
    let role = window.role().unwrap_or_default();
    let subrole = window.subrole().unwrap_or_default();
    let snippet = window_rule_snippet(
        *dialect,
        &RuleSubject {
            app_name: app.name(),
            bundle_id: &bundle_id,
            title: &title,
            role: &role,
            subrole: &subrole,
        },
    );

    if crate::pasteboard::copy_to_clipboard(&snippet) {
        info!("copied window rule for {}", app.name());
        commands.flash_message("Window rule copied".to_owned(), 1.5);
    } else {
        error!("unable to copy the window rule to the clipboard");
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn stack_windows_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::Stack(_) | Operation::Unstack(_))
    })
    .next()
    .cloned() else {
        return;
    };

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let viewport = active_display.actual_bounds(&config);
        let limit = effective_stack_limit(&config, viewport.height());
        let strip = active_display.active_strip();
        // A maximized window, and a maximized column it would join, are
        // restored where they stand first, so the window goes where the
        // layout the user sees says.
        let target = match operation {
            Operation::Stack(Side::West) => strip.left_neighbour(entity),
            Operation::Stack(Side::East) => strip.right_neighbour(entity),
            _ => None,
        };
        for window in std::iter::once(entity).chain(target) {
            restore_tiled(window, strip, RestoreTo::Here, viewport, &mut commands);
        }
        match operation {
            Operation::Stack(side) => {
                _ = strip.stack_within_limit(entity, side, limit);
            }
            Operation::Unstack(side) => {
                _ = strip.unstack(entity, side);
            }
            _ => {}
        }

        // Stacking/unstacking moves the focused window to a new column slot
        // (into a neighbouring column, or out to its own column).
        // Reshuffle around it so it is brought fully back into view; the
        // edge-clamp in reshuffle_layout_strip keeps the strip pinned so the
        // leftmost window touches the left edge and the rightmost the right.
        commands.reshuffle_around(entity);
    }
}

/// Pulls the column to the right of the focused window's column into it,
/// respecting the display's stack limit and restoring any maximized column
/// involved before merging.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn consume_windows_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Consume))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let viewport = active_display.actual_bounds(&config);
        let limit = effective_stack_limit(&config, viewport.height());
        let strip = active_display.strip();
        let Ok(index) = strip.index_of(entity) else {
            return;
        };
        let Ok(own_col) = strip.get(index) else {
            return;
        };
        let Ok(neighbor_col) = strip.get(index + 1) else {
            return;
        };
        if matches!(own_col, Column::Fullscreen(_)) || matches!(neighbor_col, Column::Fullscreen(_))
        {
            return;
        }
        let item_count = |column: &Column| match column {
            Column::Single(_) | Column::Tabs(_) | Column::Maximized(_) => 1,
            Column::Stack(items) => items.len(),
            Column::Fullscreen(_) => 0,
        };
        if item_count(&own_col) + item_count(&neighbor_col) > limit {
            return;
        }
        let neighbor_top = neighbor_col.top();
        let strip_entity = active_display.active_strip_entity();
        let strip = active_display.active_strip();
        for window in std::iter::once(entity).chain(neighbor_top) {
            restore_tiled(window, strip, RestoreTo::Here, viewport, &mut commands);
        }
        if strip.consume(entity).is_err() {
            return;
        }
        if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
            entity_commands.try_remove::<crate::ecs::Scrolling>();
        }
        commands.reshuffle_around(entity);
    }
}

/// Pulls the focused window out of its stack into its own column to the
/// right, leaving focus on a sibling remaining in the stack.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn expel_windows_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Expel))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let strip = active_display.strip();
        let Some(sibling) = get_window_in_direction(&Direction::South, entity, strip)
            .or_else(|| get_window_in_direction(&Direction::North, entity, strip))
        else {
            return;
        };

        let strip_entity = active_display.active_strip_entity();
        if active_display
            .active_strip()
            .unstack(entity, Side::East)
            .is_err()
        {
            return;
        }
        if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
            entity_commands.try_remove::<crate::ecs::Scrolling>();
        }
        focus_into_view(sibling, Some(entity), &mut commands);
    }
}

/// Toggles the focused window's stack between a normal split display and a
/// tabbed display (one window visible at a time, sharing the full column
/// rect — cycle with the existing `Focus` North/South directions). A no-op
/// on anything that isn't a multi-window `Column::Stack`.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn toggle_tabbed_display_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleTabbedDisplay)
    })
    .next()
    .is_none()
    {
        return;
    }

    if let Some((_, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
        && unmanaged.is_none()
    {
        let strip = active_display.active_strip();
        let members: Vec<bevy::ecs::entity::Entity> = strip
            .index_of(entity)
            .ok()
            .and_then(|idx| strip.get(idx).ok())
            .map(|col| col.window_iter().collect())
            .unwrap_or_default();
        // `None` means the toggle wasn't applicable (not in a multi-window
        // Stack) — stay silent rather than reporting it the same way as a
        // real "turned tabs off", which previously made repeated presses on
        // a non-stacked window look like a stuck toggle.
        if let Some(now_tabbed) = strip.toggle_tabbed_display(entity) {
            for member in members {
                if let Ok(mut entity_commands) = commands.get_entity(member) {
                    entity_commands
                        .try_remove::<(ResizeMarker, WidthRun, PendingWidthSettlement)>();
                }
            }
            commands.reshuffle_around(entity);
            commands.flash_message(
                if now_tabbed { "Tabs on" } else { "Tabs off" }.to_string(),
                1.0,
            );
        }
    }
}
