//! Replays a script's [`LayoutOp`]s (returned by a Lua handler that
//! transformed a `WindowSet`) against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

use crate::types::windowset::LayoutOp;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, Without};
use bevy::ecs::system::{Commands, Query, Res};
use bevy::math::IRect;
use bevy::platform::collections::HashSet;
use tracing::{debug, warn};

use crate::commands::{Command, Operation, Side};
use crate::config::Config;
use crate::ecs::drag::NativeResizeStart;
use crate::ecs::layout::{Column, LayoutStrip, RestoreTo, effective_stack_limit};
use crate::ecs::maximize::restore_tiled;
use crate::ecs::params::Windows;
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, SendMessageTrigger, SpawnCommandsExt, Unmanaged, Window,
};
use crate::events::Event;
use crate::manager::{Display, Origin, Size};
use crate::platform::WinID;
use crate::util::round_px;

type Workspaces<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Option<&'static ChildOf>,
    ),
    Without<Window>,
>;

type Displays<'w, 's> = Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>;

/// Applies the layout operations a Lua handler returned.
pub(crate) fn apply_layout_ops(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: Workspaces,
    displays: Displays,
    config: Res<Config>,
    mut commands: Commands,
) {
    let batches: Vec<Vec<LayoutOp>> = messages
        .read()
        .filter_map(|message| match message {
            Event::Command {
                command: Command::Layout(ops),
            } => Some(ops.clone()),
            _ => None,
        })
        .collect();

    for ops in batches {
        // `Unmanaged` inserts don't take effect until commands flush, so track
        // what this batch floated to tell a just-floated window from one still
        // genuinely tiled (needed by `SetFrame`).
        let mut floated: HashSet<Entity> = HashSet::new();
        for op in ops {
            apply(
                op,
                &windows,
                &mut workspaces,
                &displays,
                &config,
                &mut floated,
                &mut commands,
            );
        }
    }
}

fn apply_set_width(
    op: &LayoutOp,
    entity: Entity,
    ratio: f64,
    windows: &Windows,
    workspaces: &mut Workspaces,
    displays: &Displays,
    (config, commands): (&Config, &mut Commands),
) {
    if !ratio.is_finite() || ratio <= 0.0 {
        debug!(target: "paneru::lua", "skipping {op:?}: a width ratio must be positive");
        return;
    }
    let focused = windows
        .focused()
        .is_some_and(|(_, focused)| focused == entity);
    if !focused {
        restore_first(
            entity,
            |viewport| RestoreTo::Home {
                limit: effective_stack_limit(config, viewport.height()),
            },
            workspaces,
            displays,
            config,
            commands,
        );
    }
    if let Some((_, strip, ..)) = workspaces
        .iter()
        .find(|(_, strip, ..)| strip.contains(entity))
        && let Some(column) = strip
            .index_of(entity)
            .ok()
            .and_then(|index| strip.get(index).ok())
    {
        for member in column.window_iter() {
            if let Ok(mut entity_commands) = commands.get_entity(member) {
                entity_commands.try_remove::<NativeResizeStart>();
            }
        }
    }
    if focused {
        commands.trigger(SendMessageTrigger(Event::Command {
            command: Command::Window(Operation::SetWidth(ratio)),
        }));
        return;
    }
    let Some((_, strip, _, parent)) = workspaces
        .iter()
        .find(|(_, strip, ..)| strip.contains(entity))
    else {
        debug!(target: "paneru::lua", "skipping {op:?}: the window is in no strip");
        return;
    };
    let Some(viewport) = parent
        .and_then(|parent| displays.get(parent.parent()).ok())
        .map(|(display, dock)| display.actual_display_bounds(dock, config))
    else {
        debug!(target: "paneru::lua", "skipping {op:?}: the strip is on no display");
        return;
    };
    let width = round_px(ratio * f64::from(viewport.width()));
    let members: Vec<Entity> = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
        .map_or_else(|| vec![entity], |column| column.window_iter().collect());
    let oversized = ratio > 1.0;
    for member in members {
        if let Some(size) = windows.size(member) {
            commands.resize_entity(member, size.with_x(width));
        }
        commands.set_oversized_width(member, oversized);
    }
    commands.reshuffle_around(entity);
}

fn apply_stack(
    op: &LayoutOp,
    entity: Entity,
    onto: WinID,
    windows: &Windows,
    workspaces: &mut Workspaces,
    displays: &Displays,
    (config, commands): (&Config, &mut Commands),
) {
    let Some((_, onto_entity)) = windows.find(onto) else {
        debug!(target: "paneru::lua", "skipping {op:?}: window {onto} is gone");
        return;
    };
    // The window, and a maximized column it would join, are restored
    // where they stand first, as for the stack commands.
    for window in [entity, onto_entity] {
        restore_first(
            window,
            |_| RestoreTo::Here,
            workspaces,
            displays,
            config,
            commands,
        );
    }
    let Some((_, mut strip, ..)) = workspaces
        .iter_mut()
        .find(|(_, strip, ..)| strip.contains(entity) && strip.contains(onto_entity))
    else {
        debug!(target: "paneru::lua", "skipping {op:?}: the two windows share no strip");
        return;
    };
    let (Ok(entity_index), Ok(onto_index)) = (strip.index_of(entity), strip.index_of(onto_entity))
    else {
        return;
    };
    if entity_index == onto_index
        || [entity_index, onto_index]
            .iter()
            .any(|&at| matches!(strip.get(at), Ok(Column::Fullscreen(_))))
    {
        return;
    }
    strip.remove(entity);
    let Ok(index) = strip.index_of(onto_entity) else {
        return;
    };
    strip.insert_at(index + 1, entity);
    if strip.stack(entity, Side::West).is_err() {
        debug!(target: "paneru::lua", "skipping {op:?}: the layout refused the stack");
        return;
    }
    commands.reshuffle_around(entity);
}

fn apply_swap(
    op: &LayoutOp,
    entity: Entity,
    other: WinID,
    windows: &Windows,
    workspaces: &mut Workspaces,
    commands: &mut Commands,
) {
    let Some((_, other_entity)) = windows.find(other) else {
        debug!(target: "paneru::lua", "skipping {op:?}: window {other} is gone");
        return;
    };
    let Some((_, mut strip, ..)) = workspaces
        .iter_mut()
        .find(|(_, strip, ..)| strip.contains(entity) && strip.contains(other_entity))
    else {
        debug!(target: "paneru::lua", "skipping {op:?}: the two windows share no strip");
        return;
    };
    if let (Ok(left), Ok(right)) = (strip.index_of(entity), strip.index_of(other_entity)) {
        strip.swap(left, right);
        commands.reshuffle_around(entity);
    }
}

fn apply_set_frame(
    op: &LayoutOp,
    entity: Entity,
    frame: crate::types::state::Frame,
    windows: &Windows,
    workspaces: &Workspaces,
    floated: &HashSet<Entity>,
    commands: &mut Commands,
) {
    if !floated.contains(&entity)
        && windows
            .get_managed(entity)
            .is_some_and(|(_, _, unmanaged)| unmanaged.is_none())
    {
        debug!(
            target: "paneru::lua",
            "{op:?} targets a tiled window; float it first or the layout will move it back"
        );
    }
    let origin = Origin::new(frame.x, frame.y);
    let size = Size::new(frame.width.max(1), frame.height.max(1));
    let group = workspaces
        .iter()
        .find_map(|(_, strip, ..)| strip.tab_group(entity))
        .unwrap_or_else(|| vec![entity]);
    for member in group {
        if let Ok(mut entity_commands) = commands.get_entity(member) {
            entity_commands.try_remove::<NativeResizeStart>();
        }
    }
    commands.reposition_entity(entity, origin);
    commands.resize_entity(entity, size);
}

fn apply_unstack(
    op: &LayoutOp,
    entity: Entity,
    workspaces: &mut Workspaces,
    displays: &Displays,
    config: &Config,
    commands: &mut Commands,
) {
    restore_first(
        entity,
        |_| RestoreTo::Here,
        workspaces,
        displays,
        config,
        commands,
    );
    let Some((_, mut strip, ..)) = workspaces
        .iter_mut()
        .find(|(_, strip, ..)| strip.contains(entity))
    else {
        return;
    };
    if strip.unstack(entity, Side::East).is_err() {
        debug!(target: "paneru::lua", "skipping {op:?}: the window is not in a stack");
        return;
    }
    commands.reshuffle_around(entity);
}

fn resolve_window(windows: &Windows, window_id: WinID, op: &LayoutOp) -> Option<Entity> {
    let Some((_, entity)) = windows.find(window_id) else {
        debug!(
            target: "paneru::lua",
            "skipping {op:?}: window {window_id} is gone since the handler ran"
        );
        return None;
    };
    Some(entity)
}

fn apply_float_flag(
    entity: Entity,
    floating: bool,
    floated: &mut HashSet<Entity>,
    workspaces: &mut Workspaces,
    displays: &Displays,
    (config, commands): (&Config, &mut Commands),
) {
    if floating {
        floated.insert(entity);
    } else {
        floated.remove(&entity);
    }
    set_floating(entity, floating, workspaces, displays, config, commands);
}

/// Applies one op, or explains why it could not be.
fn apply(
    op: LayoutOp,
    windows: &Windows,
    workspaces: &mut Workspaces,
    displays: &Displays,
    config: &Config,
    floated: &mut HashSet<Entity>,
    commands: &mut Commands,
) {
    match op {
        LayoutOp::Focus(window_id) => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                commands.focus_entity(entity, true);
            }
        }
        LayoutOp::Swap(window_id, other) => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_swap(&op, entity, other, windows, workspaces, commands);
            }
        }
        LayoutOp::MoveToWorkspace { .. } => {
            warn!(target: "paneru::lua", "Virtual workspaces are disabled, so {op:?} does nothing");
        }
        LayoutOp::View { workspace } => {
            let Some(index) = workspace.checked_sub(1) else {
                debug!(target: "paneru::lua", "skipping {op:?}: workspaces are numbered from 1");
                return;
            };
            commands.trigger(SendMessageTrigger(Event::Command {
                command: Command::Window(Operation::VirtualNumber(index)),
            }));
        }
        LayoutOp::SetFloating {
            window: window_id,
            floating,
        }
        | LayoutOp::SetManaged {
            window: window_id,
            managed: floating,
        } => {
            let floating = match op {
                LayoutOp::SetManaged { managed, .. } => !managed,
                _ => floating,
            };
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_float_flag(
                    entity,
                    floating,
                    floated,
                    workspaces,
                    displays,
                    (config, commands),
                );
            }
        }
        LayoutOp::SetWidth {
            window: window_id,
            ratio,
        } => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_set_width(
                    &op,
                    entity,
                    ratio,
                    windows,
                    workspaces,
                    displays,
                    (config, commands),
                );
            }
        }
        LayoutOp::SetFrame {
            window: window_id,
            frame,
        } => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_set_frame(&op, entity, frame, windows, workspaces, floated, commands);
            }
        }
        LayoutOp::Stack {
            window: window_id,
            onto,
            ..
        } => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_stack(
                    &op,
                    entity,
                    onto,
                    windows,
                    workspaces,
                    displays,
                    (config, commands),
                );
            }
        }
        LayoutOp::Unstack(window_id) => {
            if let Some(entity) = resolve_window(windows, window_id, &op) {
                apply_unstack(&op, entity, workspaces, displays, config, commands);
            }
        }
    }
}

/// Takes a window out of the tiling layout or puts it back. Mirrors
/// `manage_window`: floating→tiled has to re-append the window to a strip
/// itself, since nothing downstream does it automatically.
fn set_floating(
    entity: Entity,
    floating: bool,
    workspaces: &mut Workspaces,
    displays: &Displays,
    config: &Config,
    commands: &mut Commands,
) {
    // A maximized window is restored first, as the float toggle does.
    if floating {
        restore_first(
            entity,
            |_| RestoreTo::Float,
            workspaces,
            displays,
            config,
            commands,
        );
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        if floating {
            entity_commands.try_insert(Unmanaged::Floating);
        } else {
            entity_commands.try_remove::<Unmanaged>();
        }
    }

    if !floating
        && !workspaces
            .iter()
            .any(|(_, strip, ..)| strip.contains(entity))
        && let Some((_, mut strip, ..)) = workspaces.iter_mut().find(|(_, _, active, _)| *active)
    {
        strip.append(entity);
        commands.reshuffle_around(entity);
    }
}

/// Restores `entity` first when it is maximized in a strip, as the native
/// command an op matches does. `to` picks where it goes from the viewport of
/// the display that shows its strip.
fn restore_first(
    entity: Entity,
    to: impl FnOnce(IRect) -> RestoreTo,
    workspaces: &mut Workspaces,
    displays: &Displays,
    config: &Config,
    commands: &mut Commands,
) {
    if let Some((_, mut strip, _, Some(child_of))) = workspaces
        .iter_mut()
        .find(|(_, strip, ..)| strip.maximized(entity).is_some())
        && let Ok((display, dock)) = displays.get(child_of.parent())
    {
        let viewport = display.actual_display_bounds(dock, config);
        restore_tiled(entity, &mut strip, to(viewport), viewport, commands);
    }
}
