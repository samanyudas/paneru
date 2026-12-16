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

/// Applies one op, or explains why it could not be.
#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
fn apply(
    op: LayoutOp,
    windows: &Windows,
    workspaces: &mut Workspaces,
    displays: &Displays,
    config: &Config,
    floated: &mut HashSet<Entity>,
    commands: &mut Commands,
) {
    let resolve = |window_id, op: &LayoutOp| -> Option<Entity> {
        let Some((_, entity)) = windows.find(window_id) else {
            debug!(
                target: "paneru::lua",
                "skipping {op:?}: window {window_id} is gone since the handler ran"
            );
            return None;
        };
        Some(entity)
    };

    match op {
        LayoutOp::Focus(window_id) => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
            commands.focus_entity(entity, true);
        }

        LayoutOp::Swap(window_id, other) => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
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
            let (Ok(left), Ok(right)) = (strip.index_of(entity), strip.index_of(other_entity))
            else {
                return;
            };
            strip.swap(left, right);
            commands.reshuffle_around(entity);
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
        } => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
            if floating {
                floated.insert(entity);
            } else {
                floated.remove(&entity);
            }
            set_floating(entity, floating, workspaces, displays, config, commands);
        }

        LayoutOp::SetManaged {
            window: window_id,
            managed,
        } => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
            if managed {
                floated.remove(&entity);
            } else {
                floated.insert(entity);
            }
            set_floating(entity, !managed, workspaces, displays, config, commands);
        }

        LayoutOp::SetWidth {
            window: window_id,
            ratio,
        } => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
            if !ratio.is_finite() || ratio <= 0.0 {
                debug!(target: "paneru::lua", "skipping {op:?}: a width ratio must be positive");
                return;
            }
            let focused = windows
                .focused()
                .is_some_and(|(_, focused)| focused == entity);
            // A maximized window goes back to its stack first, as for the
            // width commands. The focused one takes `resize_window` below,
            // which restores it itself.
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
            // The interactive resize path (`resize_window`, used by the menubar
            // width picker) does the real work for the focused window: pixel
            // size, viewport clamping, stacked siblings, reshuffle.
            if focused {
                commands.trigger(SendMessageTrigger(Event::Command {
                    command: Command::Window(Operation::SetWidth(ratio)),
                }));
                return;
            }
            // Any other window is resized here, against the usable width of
            // the display its strip is on. Storing a `WidthRatio` would not
            // do: nothing reacts to it, and the next bounds sync recomputes it
            // from the live frame.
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
            // Stacked siblings share a column, and so its width.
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

        LayoutOp::SetFrame {
            window: window_id,
            frame,
        } => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
            // The layout engine owns a tiled window's geometry and will move
            // it back, so warn if the target isn't floated.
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

        LayoutOp::Stack {
            window: window_id,
            onto,
            ..
        } => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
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
            let (Ok(entity_index), Ok(onto_index)) =
                (strip.index_of(entity), strip.index_of(onto_entity))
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
            // `LayoutStrip::stack` joins a column onto its left neighbour, so
            // first bring the window, alone, to just right of `onto`'s column:
            // the window set told the script it would land in `onto`'s column,
            // not in whichever one happened to sit to its left.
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

        LayoutOp::Unstack(window_id) => {
            let Some(entity) = resolve(window_id, &op) else {
                return;
            };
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
