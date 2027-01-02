use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, With};
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::time::{Real, Time};
use tracing::{Level, debug, instrument, warn};

use super::{
    Command, Direction, DisplayFocusRequest, EdgeStep, HeldEdge, MouseMove, MoveFocus, Operation,
    Reach, Side, crossing_landing, display_in_direction, edge_step, filter_window_operations,
    focus_into_view, next_in_screen_order, swap_in_strip, touching_display,
};
use crate::config::Config;
use crate::ecs::display::{DisplayMove as DisplayArrival, DisplayMoves};
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::params::{ActiveDisplay, Windows};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, SelectedVirtualMarker, SpawnCommandsExt, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Display, Size, WindowManager, origin_from};

/// How long macOS gets to make a display active after the engine focuses its
/// desktop. It takes well under this on a display that accepts the focus.
const DESKTOP_FOCUS_WAIT: Duration = Duration::from_millis(500);

/// A desktop focus that macOS may still ignore. It ignores the request and
/// still reports success, so [`check_desktop_focus`] reads the active display
/// until it changes or the wait ends.
#[derive(bevy::ecs::resource::Resource, Default)]
pub(super) struct DesktopFocusCheck(Option<PendingDesktopFocus>);

struct PendingDesktopFocus {
    display_id: u32,
    /// Real time at the start of the frame that sent the request.
    requested: Duration,
    /// Real time when the wait ends. It counts from the start of the next
    /// frame: the request's own frame started before the pump waited for the
    /// key press, so its start can lie up to a whole pump wait before it.
    deadline: Option<Duration>,
}

/// The window display `bounds` shows as active in `strip`: the window that
/// last had focus there when it is visible. The display can have been away since,
/// and its Space can be a new one, so next comes the visible window that had the
/// focus last anywhere, and then the most visible window.
/// A native tab behind another counts as hidden. Returns the window with its
/// visible part.
fn active_window_on_display(
    strip: &LayoutStrip,
    bounds: IRect,
    focus_history: &FocusHistory,
    frame_of: impl Fn(Entity) -> Option<IRect>,
) -> Option<(Entity, IRect)> {
    let visible = |entity: Entity| {
        if strip
            .tab_group(entity)
            .is_some_and(|tabs| tabs.first() != Some(&entity))
        {
            return None;
        }
        frame_of(entity)
            .map(|frame| bounds.intersect(frame))
            .filter(|visible| !visible.is_empty())
    };
    focus_history
        .last_managed(strip.id())
        .filter(|entity| strip.contains(*entity))
        .and_then(|entity| Some((entity, visible(entity)?)))
        .or_else(|| {
            strip
                .window_iter()
                .filter_map(|entity| Some((entity, visible(entity)?)))
                .max_by_key(|(entity, visible)| (focus_history.recency(*entity), visible.width()))
        })
}

#[derive(Debug)]
enum DisplayTarget {
    Next,
    Id(u32),
    Direction(Direction),
    Touching(Side),
}

struct DisplayMove {
    focus: MoveFocus,
    target: DisplayTarget,
}

/// Whether `operation` moves the focused window `entity` to a display, with
/// the focus rule and destination policy.
/// An edge move away from its strip's end takes the column to that end
/// instead, and returns `None`, as for anything else that crosses no display.
fn display_move(
    operation: Operation,
    entity: Entity,
    moves: &mut DisplayMoves,
    held: &mut HeldEdge,
    commands: &mut Commands,
) -> Option<DisplayMove> {
    let (focus, target) = match operation {
        Operation::ToNextDisplay(move_focus) => (move_focus, DisplayTarget::Next),
        Operation::ToDisplay(id, move_focus) => (move_focus, DisplayTarget::Id(id)),
        Operation::MoveToDisplay(direction) => {
            (MoveFocus::Follow, DisplayTarget::Direction(direction))
        }
        Operation::MoveStep(side, reach) => {
            let (_, mut strip, _, _, _) = moves
                .strips
                .iter_mut()
                .find(|(_, strip, _, _, _)| strip.contains(entity))?;
            if swap_in_strip(&mut strip, entity, &side.direction()).is_some() {
                commands.ensure_visible(entity);
                return None;
            }
            if reach == Reach::Strip {
                return None;
            }
            (MoveFocus::Follow, DisplayTarget::Touching(side))
        }
        Operation::MoveEdge(side, reach) => {
            let (_, mut strip, _, _, _) = moves
                .strips
                .iter_mut()
                .find(|(_, strip, _, _, _)| strip.contains(entity))?;
            let step = edge_step(&strip, Some(entity), side);
            if !held.allows(reach, step) {
                return None;
            }
            if let EdgeStep::Column(_) = step {
                if swap_in_strip(&mut strip, entity, &side.end()).is_some() {
                    commands.ensure_visible(entity);
                }
                return None;
            }
            if reach == Reach::Strip {
                return None;
            }
            (
                MoveFocus::Follow,
                DisplayTarget::Direction(side.direction()),
            )
        }
        _ => return None,
    };
    Some(DisplayMove { focus, target })
}

/// The gap a column arriving in `strip`, shown on display `bounds`, takes:
/// right after the active column, the one `focus_display` would focus. An
/// empty strip takes it as its first column. `None` puts it after the last
/// column, when no column is active.
fn arrival_index(
    strip: &LayoutStrip,
    bounds: IRect,
    focus_history: &FocusHistory,
    frame_of: impl Fn(Entity) -> Option<IRect>,
) -> Option<usize> {
    if strip.is_empty() {
        return Some(0);
    }
    let (active, _) = active_window_on_display(strip, bounds, focus_history, frame_of)?;
    strip.index_of(active).ok().map(|index| index + 1)
}

#[derive(SystemParam)]
pub(super) struct DisplayMoveEnv<'w> {
    focus_history: ResMut<'w, FocusHistory>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    native: ResMut<'w, crate::ecs::native_membership::NativeMembership>,
    held: ResMut<'w, HeldEdge>,
}

fn resolve_target_display(
    target: &DisplayTarget,
    source: &Display,
    moves: &DisplayMoves,
) -> Option<(u32, IRect)> {
    let source_bounds = source.bounds();
    let display = match target {
        DisplayTarget::Next => next_in_screen_order(
            (source.physical_bounds(), source.id()),
            moves
                .other_displays()
                .map(|display| (display, display.physical_bounds(), display.id())),
        ),
        DisplayTarget::Id(id) => moves.other_displays().find(|display| display.id() == *id),
        DisplayTarget::Direction(direction) => display_in_direction(
            direction,
            source_bounds,
            moves
                .other_displays()
                .map(|display| (display, display.bounds())),
        ),
        DisplayTarget::Touching(side) => touching_display(
            *side,
            source_bounds,
            moves
                .other_displays()
                .map(|display| (display, display.bounds())),
        ),
    };
    display.map(|display| (display.id(), display.bounds()))
}

fn finish_display_arrival(
    entity: Entity,
    (size, move_focus, at_crossed_edge, unmanaged): (Size, MoveFocus, bool, Option<&Unmanaged>),
    (source_id, source_bounds): (u32, IRect),
    arrival: DisplayArrival,
    moves: &DisplayMoves,
    env: &mut DisplayMoveEnv,
    commands: &mut Commands,
) {
    let bounds = arrival.display_bounds;
    let origin = bounds.min.with_x(bounds.center().x - size.x / 2);
    if arrival.strip.is_none() {
        for member in &arrival.members {
            commands.reposition_entity(*member, origin);
        }
    } else {
        commands.reposition_entity(entity, origin);
    }
    env.native.placed(arrival.members, arrival.maximized, false);
    if matches!(move_focus, MoveFocus::Follow) && env.config.mouse_follows_focus() {
        env.window_manager.warp_mouse(bounds.center());
    }
    if matches!(move_focus, MoveFocus::Stay) {
        if let Some(neighbour) = arrival.left_behind {
            commands.focus_entity_for_command(neighbour, false);
        } else {
            commands.remove_resource::<crate::ecs::focus::PendingSameAppFocus>();
            if let Err(err) = env.window_manager.focus_desktop(source_bounds) {
                warn!("can not focus the desktop of display {source_id}: {err}");
            }
        }
    }
    if let Some(strip) = arrival.strip {
        if matches!(move_focus, MoveFocus::Follow)
            && let Ok((_, layout, _, child, _)) = moves.strips.get(strip)
        {
            env.focus_history.record(layout.id(), entity, unmanaged);
            if let Ok(mut strip_cmds) = commands.get_entity(strip) {
                strip_cmds.try_insert(ActiveWorkspaceMarker);
            }
            if let Ok(mut display_cmds) = commands.get_entity(child.parent()) {
                display_cmds.try_insert(ActiveDisplayMarker);
            }
        }
        commands.place_after_arrival(entity, strip, at_crossed_edge);
    }
}

/// Moves the focused window's whole column to another display: the next one in
/// screen order, or the one in a compass direction. An edge move first takes the column to
/// its strip's end on that side, and crosses only from there. The column
/// lands at the crossed edge for a plain keyboard step, otherwise right after
/// the destination's active column, the window `focus_display` would focus there.
pub(super) fn to_next_display(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut moves: DisplayMoves,
    mut env: DisplayMoveEnv,
    mut commands: Commands,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::ToNextDisplay(_)
                | Operation::ToDisplay(..)
                | Operation::MoveToDisplay(_)
                | Operation::MoveEdge(..)
                | Operation::MoveStep(..)
        )
    })
    .next()
    .cloned() else {
        return;
    };

    let Some((window, entity, unmanaged)) = windows
        .focused()
        .and_then(|(_, entity)| windows.get_managed(entity))
    else {
        return;
    };
    if unmanaged.is_some() {
        return;
    }

    let Some(request) = display_move(operation, entity, &mut moves, &mut env.held, &mut commands)
    else {
        return;
    };

    let Some(source) = moves.active_display() else {
        return;
    };
    let source_id = source.id();
    let source_bounds = source.bounds();
    let Some((target_id, target_bounds)) = resolve_target_display(&request.target, source, &moves)
    else {
        debug!("no display to move window to ({:?}).", request.target);
        return;
    };
    let Some(size) = windows.moving_frame(entity).map(|frame| frame.size()) else {
        return;
    };
    // The destination's active column is chosen before anything moves.
    let shown = moves
        .shown_strip(target_id)
        .and_then(|strip| moves.strips.get(strip).ok())
        .map(|(_, strip, _, _, _)| strip);
    if shown.is_none()
        && moves
            .strips
            .iter()
            .find_map(|(_, strip, _, _, _)| strip.get(strip.index_of(entity).ok()?).ok())
            .is_some_and(|column| matches!(column, Column::Stack(_)))
    {
        commands.flash_message(
            "Stack not moved: the other display shows no window strip".to_owned(),
            2.0,
        );
        return;
    }
    let index = shown.and_then(|strip| match request.target {
        DisplayTarget::Touching(Side::East) => Some(0),
        DisplayTarget::Touching(Side::West) => Some(strip.len()),
        _ => arrival_index(strip, target_bounds, &env.focus_history, |entity| {
            windows.frame(entity)
        }),
    });
    let at_crossed_edge = matches!(request.target, DisplayTarget::Touching(_));
    let window_id = window.id();
    let Some(arrival) = moves.move_column_to_display(
        entity,
        target_id,
        index,
        size,
        |entity| windows.frame(entity),
        &mut commands,
    ) else {
        debug!("window {window_id} ({entity}) can not move to display {target_id}.");
        return;
    };
    debug!("moved the column of window (id {window_id}, {entity}) to display {target_id}.");

    finish_display_arrival(
        entity,
        (size, request.focus, at_crossed_edge, unmanaged),
        (source_id, source_bounds),
        arrival,
        &moves,
        &mut env,
        &mut commands,
    );
}

#[derive(SystemParam)]
pub(super) struct DisplayFocusEnv<'w, 's> {
    layout_strips: Query<'w, 's, &'static LayoutStrip, With<SelectedVirtualMarker>>,
    focus_history: Res<'w, FocusHistory>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    held: ResMut<'w, HeldEdge>,
    desktop_check: ResMut<'w, DesktopFocusCheck>,
    clock: Res<'w, Time<Real>>,
}

/// Focuses the display in a compass direction from the active one: the window
/// that last had focus on it when that window is visible, otherwise its most
/// visible window. A display without one gets its desktop focused instead, so
/// it becomes the active display. The pointer moves only with
/// `mouse_follows_focus`.
///
/// A plain focus step that crossed to a display lands in its column nearest
/// the crossed edge instead.
///
/// An edge focus first focuses its strip's end column on that side, as
/// `window_focus_first` and `_last` do, and crosses only from there. From a
/// window outside the strip, such as a floating one, it focuses the end column.
pub(super) fn focus_display(
    mut messages: MessageReader<Event>,
    mut requests: MessageReader<DisplayFocusRequest>,
    windows: Windows,
    active_display: ActiveDisplay,
    mut env: DisplayFocusEnv,
    mut commands: Commands,
) {
    let crossed = requests
        .read()
        .next()
        .map(|request| (request.display, request.crossed));
    let target = if let Some((id, _)) = crossed {
        active_display.other().find(|display| display.id() == id)
    } else {
        let Some(operation) = filter_window_operations(&mut messages, |op| {
            matches!(op, Operation::FocusDisplay(_) | Operation::FocusEdge(..))
        })
        .next()
        .cloned() else {
            return;
        };
        let direction = match operation {
            Operation::FocusDisplay(direction) => direction,
            Operation::FocusEdge(side, reach) => {
                let strip = active_display.active_strip();
                let focused = windows.focused().map(|(_, entity)| entity);
                let step = edge_step(strip, focused, side);
                if !env.held.allows(reach, step) {
                    return;
                }
                if let EdgeStep::Column(index) = step {
                    // A newer focus replaces the request the check waits on.
                    env.desktop_check.0 = None;
                    if let Some(entity) = strip
                        .get(index)
                        .ok()
                        .and_then(|column| env.focus_history.last_focused_in(column))
                    {
                        focus_into_view(entity, focused, &mut commands);
                    }
                    return;
                }
                if reach == Reach::Strip {
                    return;
                }
                side.direction()
            }
            _ => return,
        };

        display_in_direction(
            &direction,
            active_display.bounds(),
            active_display
                .other()
                .map(|display| (display, display.bounds())),
        )
    };
    let Some(target) = target else {
        return;
    };
    let target_bounds = target.bounds();
    env.desktop_check.0 = None;
    commands.insert_resource(crate::ecs::workspace::space_switch::KeyboardGoal::default());

    let strip = env
        .window_manager
        .active_display_space(target.id())
        .ok()
        .and_then(|id| env.layout_strips.iter().find(|strip| strip.id() == id));
    if let Some(entity) = crossed.and_then(|(_, side)| {
        strip.and_then(|strip| crossing_landing(strip, side, &env.focus_history))
    }) {
        focus_into_view(
            entity,
            windows.focused().map(|(_, entity)| entity),
            &mut commands,
        );
        return;
    }
    if let Some((entity, frame)) = strip.and_then(|strip| {
        active_window_on_display(strip, target_bounds, &env.focus_history, |entity| {
            windows.frame(entity)
        })
    }) {
        if env.config.mouse_follows_focus() {
            env.window_manager.warp_mouse(frame.center());
        }
        commands.focus_entity_for_command(entity, true);
        return;
    }
    commands.remove_resource::<crate::ecs::focus::PendingSameAppFocus>();
    commands.insert_resource(crate::ecs::workspace::focus_hold::FocusHold::default());
    match env.window_manager.focus_desktop(target_bounds) {
        Ok(()) => {
            env.desktop_check.0 = Some(PendingDesktopFocus {
                display_id: target.id(),
                requested: env.clock.elapsed(),
                deadline: None,
            });
        }
        Err(err) => warn!(
            "can not focus the desktop of display {}: {err}",
            target.id()
        ),
    }
    if env.config.mouse_follows_focus() {
        env.window_manager.warp_mouse(target_bounds.center());
    }
}

/// Reports a desktop focus that macOS ignored. The request returns success even
/// then, so an active display that has not changed when [`DESKTOP_FOCUS_WAIT`]
/// ends is the only sign. The check ends early once the display is active, so
/// a later switch back, by the user or the engine, is not taken for a refusal.
pub(super) fn check_desktop_focus(
    mut check: ResMut<DesktopFocusCheck>,
    clock: Res<Time<Real>>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let Some(pending) = check.0.as_mut() else {
        return;
    };
    let display_id = pending.display_id;
    if !displays.iter().any(|display| display.id() == display_id) {
        debug!("display {display_id} went away before its desktop focus was checked.");
        check.0 = None;
        return;
    }
    let active = window_manager.active_display_id();
    if active.as_ref().is_ok_and(|&active| active == display_id) {
        check.0 = None;
        return;
    }
    let now = clock.elapsed();
    if pending.deadline.is_none() && now > pending.requested {
        pending.deadline = Some(now + DESKTOP_FOCUS_WAIT);
    }
    if pending.deadline.is_none_or(|deadline| now < deadline) {
        return;
    }
    check.0 = None;
    match active {
        Ok(active) => {
            warn!(
                "macOS did not make display {display_id} active after the engine focused its \
                 desktop. Display {active} is still active."
            );
            commands.flash_message("macOS did not switch to the other display".to_owned(), 2.5);
        }
        Err(err) => warn!(
            "can not tell whether display {display_id} became active after the engine focused \
             its desktop: {err}"
        ),
    }
}

/// Moves the mouse pointer to the next available display, or to a display by ID.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn mouse_to_next_display(
    mut messages: MessageReader<Event>,
    windows: Windows,
    layout_strips: Query<(&LayoutStrip, Entity, Has<SelectedVirtualMarker>)>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let Some(target) = messages.read().find_map(|event| match event {
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        } => Some(None),
        Event::Command {
            command: Command::Mouse(MouseMove::ToDisplay(id)),
        } => Some(Some(*id)),
        _ => None,
    }) else {
        return;
    };

    let other = if let Some(id) = target {
        displays.iter().find(|display| display.id() == id)
    } else {
        let Some(cursor_position) = window_manager.cursor_position().map(origin_from) else {
            return;
        };
        displays
            .iter()
            .find(|display| display.physical_bounds().contains(cursor_position))
            .and_then(|current| {
                next_in_screen_order(
                    (current.physical_bounds(), current.id()),
                    displays
                        .iter()
                        .filter(|display| display.id() != current.id())
                        .map(|display| (display, display.physical_bounds(), display.id())),
                )
            })
            .or_else(|| {
                displays
                    .iter()
                    .find(|display| !display.physical_bounds().contains(cursor_position))
            })
    };
    let Some(other) = other else {
        debug!("no other display to move mouse to: {target:?}.");
        return;
    };
    let Some((other_strip, _)) = window_manager
        .active_display_space(other.id())
        .ok()
        .and_then(|id| {
            layout_strips
                .iter()
                .filter(|(strip, _, _)| strip.id() == id)
                .min_by_key(|(strip, _, selected)| (!*selected, strip.virtual_index))
                .map(|(strip, entity, _)| (strip, entity))
        })
    else {
        return;
    };

    // Keep the first window on equal-width ties (e.g. top window of a stack).
    let Some((visible_frame, entity)) = other_strip
        .window_iter()
        .filter_map(|entity| {
            let visible = other.bounds().intersect(windows.frame(entity)?);
            (!visible.is_empty()).then_some((visible, entity))
        })
        .reduce(|best, cand| {
            if cand.0.width() > best.0.width() {
                cand
            } else {
                best
            }
        })
    else {
        debug!("no suitable windows on the other display to move the mouse.");
        window_manager.warp_mouse(other.bounds().center());
        return;
    };

    debug!("warping mouse to {visible_frame:?}");
    window_manager.warp_mouse(visible_frame.center());

    commands.focus_entity(entity, true);
}
