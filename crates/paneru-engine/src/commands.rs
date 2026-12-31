use std::time::Duration;

use bevy::app::{PostUpdate, PreUpdate};
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Has, With};
use bevy::ecs::schedule::common_conditions::{on_message, resource_changed};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use tracing::{Level, debug, error, info, instrument};

mod display;
mod manage;
mod query;
mod resize;
#[cfg(test)]
mod tests;

use display::{
    DesktopFocusCheck, check_desktop_focus, focus_display, mouse_to_next_display, to_next_display,
};
pub use manage::{
    consume_windows_handler, expel_windows_handler, stack_windows_handler,
    toggle_tabbed_display_handler,
};
use manage::{copy_window_rule, manage_window};
use resize::{
    WidthBatchInterrupted, balance_strip, end_width_runs, end_width_runs_on_focus, equalize_column,
    resize_window, resize_window_vertical, reveal_clipped_page, snap_window,
};

use crate::config::Config;
use crate::config::snippet::SnippetDialect;
use crate::ecs::focus::{FocusHistory, PageHapticRequest, PromoteFloatingLayer};
use crate::ecs::layout::{Column, LayoutStrip, StackItem, strip_signature};
use crate::ecs::params::{ActiveDisplay, ActiveDisplayMut, Windows};
use crate::ecs::scroll::{PageFocusRequest, PageGestureState, PageInFlight};
use crate::ecs::strip_cover::{StackTurn, cover_enabled};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, FocusOnDeminimize, FocusedMarker,
    ManualStripOffset, NativeFullscreenMarker, Position, RaiseWindow, RepositionMarker,
    SelectedVirtualMarker, SpawnCommandsExt, Timeout, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

pub use crate::types::commands::{
    Command, Direction, MouseMove, MoveFocus, Operation, Reach, ResizeDirection, Side,
};

/// Every strip alongside the two flags that say where it sits: whether it is the
/// one currently on screen, and whether it is its display's selected virtual
/// workspace.
type StripsWithVisibility<'w, 's> = Query<
    'w,
    's,
    (
        &'static ChildOf,
        &'static LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
    ),
>;

pub(super) type StripPositions<'w, 's> =
    Query<'w, 's, (&'static Position, Option<&'static RepositionMarker>), With<LayoutStrip>>;

pub(super) fn strip_target_y(strip_entity: Entity, strips: &StripPositions) -> Option<i32> {
    strips
        .get(strip_entity)
        .ok()
        .map(|(position, moving)| moving.map_or(position.0.y, |RepositionMarker(to)| to.y))
}

#[derive(SystemParam)]
pub(super) struct PagingFocusParams<'w, 's> {
    page_requests: MessageReader<'w, 's, PageFocusRequest>,
    page_state: ResMut<'w, PageGestureState>,
    config: Res<'w, Config>,
    strip_positions: StripPositions<'w, 's>,
    haptics: MessageWriter<'w, PageHapticRequest>,
}

fn register_layout_ops_and_waiters(app: &mut bevy::app::App) {
    // Registered here (not with the Lua systems) and in every build: an IPC
    // client's `Request::WindowSetApply` / `Request::Apply` needs no embedded
    // interpreter, and the mock harness exercises it without one.
    app.add_message::<crate::ecs::layout_ops::LayoutOpsProcessed>();
    app.add_systems(
        PreUpdate,
        crate::ecs::layout_ops::apply_layout_ops
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .before(resize_window)
            .run_if(on_message::<Event>),
    );
    app.init_resource::<crate::ecs::layout_ops::LayoutWaiters>();
    app.add_systems(
        PostUpdate,
        crate::ecs::layout_ops::answer_layout_waiters
            .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
            .run_if(
                // This reader's cursor is the condition's own, so reading here
                // leaves the system's events to it.
                |mut events: MessageReader<Event>,
                 pending: Res<crate::ecs::layout_ops::LayoutWaiters>| {
                    !pending.is_empty()
                        || events
                            .read()
                            .any(|event| matches!(event, Event::AwaitLayout { .. }))
                },
            ),
    );
}

pub fn register_commands(app: &mut bevy::app::App) {
    app.init_resource::<crate::menubar::MenuBarVisibility>()
        .add_systems(
            PreUpdate,
            crate::menubar::menu_bar_command_handler
                .in_set(crate::ecs::PreUpdateSet::Dispatch)
                .run_if(on_message::<Event>),
        )
        .add_systems(
            PostUpdate,
            crate::menubar::save_menu_bar_preference
                .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
                .run_if(resource_changed::<crate::menubar::MenuBarVisibility>),
        );
    register_layout_ops_and_waiters(app);

    query::register_query_commands(app);
    // Empty store so the mock harness and saveless runs still have one to
    // answer from; the real app overwrites it from disk.
    #[cfg(feature = "lua")]
    app.init_resource::<crate::ecs::script_state::ScriptStateStore>();
    app.init_resource::<crate::ecs::tile_overrides::TileOverrides>();
    #[cfg(feature = "lua")]
    app.add_systems(
        PreUpdate,
        crate::ecs::script_state::script_state_handler
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>),
    );
    app.add_systems(
        PreUpdate,
        (
            command_quit_handler,
            command_restart_handler,
            print_internal_state_handler,
            mouse_to_next_display,
            resize_window,
            resize_window_vertical,
            command_center_window,
            to_next_display,
            equalize_column,
            balance_strip,
            manage_window,
            stack_windows_handler,
            command_focus_unmanaged,
            command_focus_managed,
            command_raise_floating,
            command_toggle_floating_layer,
            command_swap_focus,
            snap_window,
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>),
    );
    // `command_move_focus` also consumes `PageFocusRequest` from trackpad paging.
    app.add_systems(
        PreUpdate,
        command_move_focus
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>.or_else(on_message::<PageFocusRequest>)),
    );
    // A separate registration because the tuple above is already near Bevy's
    // 20-system limit.
    //
    // A default dialect so the mock harness has one; the real app overwrites it
    // once it knows whether a Lua script took over the configuration.
    app.init_resource::<SnippetDialect>();
    app.init_resource::<HeldEdge>();
    app.add_message::<DisplayFocusRequest>();
    app.init_resource::<DesktopFocusCheck>();
    app.add_systems(
        PreUpdate,
        (
            copy_window_rule,
            command_focus_window,
            toggle_tabbed_display_handler,
            consume_windows_handler,
            expel_windows_handler,
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch)
            .run_if(on_message::<Event>),
    );
    app.add_systems(
        PreUpdate,
        (
            // A width command and a maximize restore each start a run, which
            // the command would otherwise end in the same pass.
            end_width_runs
                .before(resize_window)
                .before(crate::ecs::maximize::command_toggle)
                .run_if(on_message::<Event>.or_else(on_message::<crate::events::InputEvent>)),
            focus_display
                .after(command_move_focus)
                .run_if(on_message::<Event>.or_else(on_message::<DisplayFocusRequest>)),
            check_desktop_focus.after(focus_display),
        )
            .in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
    app.init_resource::<WidthBatchInterrupted>();
    app.add_observer(end_width_runs_on_focus);
}

pub fn filter_window_operations<'a, F: Fn(&Operation) -> bool>(
    messages: &'a mut MessageReader<Event>,
    filter: F,
) -> impl Iterator<Item = &'a Operation> {
    messages.read().filter_map(move |event| {
        if let Event::Command {
            command: Command::Window(op),
        } = event
            && filter(op)
        {
            Some(op)
        } else {
            None
        }
    })
}

#[instrument(level = Level::DEBUG, skip(strip), ret)]
pub(crate) fn get_window_in_direction(
    direction: &Direction,
    entity: Entity,
    strip: &LayoutStrip,
) -> Option<Entity> {
    let index = strip.index_of(entity).ok()?;

    match direction {
        Direction::West => strip.left_neighbour(entity),
        Direction::East => strip.right_neighbour(entity),

        Direction::First => strip.first().ok().and_then(Column::top),

        Direction::Last => strip.last().ok().and_then(Column::top),

        Direction::Nth(index) => strip.get(*index).ok().and_then(Column::top),

        Direction::North => match strip.get(index).ok()? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscreen(_) | Column::Maximized(_) => {
                None
            }
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| (index > 0).then(|| stack.get(index - 1)).flatten())
                .and_then(StackItem::top),
        },

        Direction::South => match strip.get(index).ok()? {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscreen(_) | Column::Maximized(_) => {
                None
            }
            Column::Stack(stack) => stack
                .iter()
                .enumerate()
                .find(|(_, item)| item.contains(entity))
                .and_then(|(index, _)| {
                    (index < stack.len() - 1)
                        .then(|| stack.get(index + 1))
                        .flatten()
                })
                .and_then(StackItem::top),
        },
    }
}

/// 45° direction cone, closest by squared Euclidean distance.
/// `First` / `Last` are strip-only and return `None`.
fn pick_nearest_in_direction(
    direction: &Direction,
    focused_center: bevy::math::IVec2,
    candidates: impl IntoIterator<Item = (Entity, bevy::math::IVec2)>,
) -> Option<Entity> {
    candidates
        .into_iter()
        .filter_map(|(entity, center)| {
            let dx = center.x - focused_center.x;
            let dy = center.y - focused_center.y;
            let in_direction = match direction {
                Direction::East => dx > 0 && dy.abs() <= dx.abs(),
                Direction::West => dx < 0 && dy.abs() <= dx.abs(),
                Direction::North => dy < 0 && dx.abs() <= dy.abs(),
                Direction::South => dy > 0 && dx.abs() <= dy.abs(),
                Direction::First | Direction::Last | Direction::Nth(_) => return None,
            };
            in_direction.then_some((entity, dx * dx + dy * dy))
        })
        .min_by_key(|(_, dist_sq)| *dist_sq)
        .map(|(entity, _)| entity)
}

/// The display that lies in `direction` from the display bounded by `from`, in
/// the physical arrangement: the nearest one wholly on that side, preferring
/// one that overlaps `from` along the other axis. Only the four compass
/// directions name a display.
pub(crate) fn display_in_direction<T>(
    direction: &Direction,
    from: IRect,
    displays: impl IntoIterator<Item = (T, IRect)>,
) -> Option<T> {
    let overlaps = |a: (i32, i32), b: (i32, i32)| a.0 < b.1 && b.0 < a.1;
    displays
        .into_iter()
        .filter_map(|(display, bounds)| {
            let horizontal = overlaps((bounds.min.x, bounds.max.x), (from.min.x, from.max.x));
            let vertical = overlaps((bounds.min.y, bounds.max.y), (from.min.y, from.max.y));
            let (beyond, overlap) = match direction {
                Direction::East => (bounds.min.x >= from.max.x, vertical),
                Direction::West => (bounds.max.x <= from.min.x, vertical),
                Direction::North => (bounds.max.y <= from.min.y, horizontal),
                Direction::South => (bounds.min.y >= from.max.y, horizontal),
                Direction::First | Direction::Last | Direction::Nth(_) => return None,
            };
            let offset = (bounds.center() - from.center()).as_i64vec2();
            beyond.then_some((display, !overlap, offset.length_squared()))
        })
        .min_by_key(|(_, apart, distance)| (*apart, *distance))
        .map(|(display, _, _)| display)
}

/// The display after `from` in screen order: left to right by left edge, then
/// top to bottom, wrapping from the last to the first. Displays at the same
/// origin, such as mirrored ones, follow in display id order.
fn next_in_screen_order<T>(
    from: (IRect, u32),
    displays: impl IntoIterator<Item = (T, IRect, u32)>,
) -> Option<T> {
    let place = |bounds: IRect, id: u32| (bounds.min.x, bounds.min.y, id);
    let from = place(from.0, from.1);
    displays
        .into_iter()
        .map(|(display, bounds, id)| (display, place(bounds, id)))
        .min_by_key(|(_, place)| (*place <= from, *place))
        .map(|(display, _)| display)
}

fn touching_display<T>(
    side: Side,
    from: IRect,
    displays: impl IntoIterator<Item = (T, IRect)>,
) -> Option<T> {
    display_in_direction(
        &side.direction(),
        from,
        displays.into_iter().filter(|(_, bounds)| {
            let touches = match side {
                Side::West => bounds.max.x == from.min.x,
                Side::East => bounds.min.x == from.max.x,
            };
            touches && bounds.min.y < from.max.y && from.min.y < bounds.max.y
        }),
    )
}

/// Focuses `entity` for a command, and scrolls its strip to show it.
fn focus_into_view(entity: Entity, focused: Option<Entity>, commands: &mut Commands) {
    focus_with_verification(entity, focused, None, FocusSource::Command, commands);
    commands.reshuffle_around(entity);
}

const FOCUS_ON_DEMINIMIZE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FocusKind {
    Tiled,
    Floating,
    Minimized,
}

#[derive(Clone, Copy)]
struct FocusCandidate {
    id: i32,
    entity: Entity,
    kind: FocusKind,
}

fn is_focus_window_command(event: &Event) -> bool {
    matches!(
        event,
        Event::Command {
            command: Command::Window(
                Operation::FocusPrevious
                    | Operation::FocusBack
                    | Operation::FocusForward
                    | Operation::FocusId(_)
            )
        }
    )
}

fn collect_focus_candidates(
    windows: &Windows,
    apps: &Query<&Application>,
    workspaces: &Query<(Entity, &LayoutStrip)>,
) -> Vec<FocusCandidate> {
    windows
        .iter()
        .filter_map(|(window, entity)| {
            let is_hidden = windows
                .parent_of(entity)
                .and_then(|app| apps.get(app).ok())
                .is_some_and(|app| app.is_hidden());
            let kind = match windows.get_managed(entity)?.2 {
                None if workspaces.iter().any(|(_, strip)| strip.contains(entity)) => {
                    FocusKind::Tiled
                }
                Some(Unmanaged::Floating) if !is_hidden => FocusKind::Floating,
                Some(Unmanaged::Minimized) if !is_hidden => FocusKind::Minimized,
                _ => return None,
            };
            Some(FocusCandidate {
                id: window.id(),
                entity,
                kind,
            })
        })
        .collect()
}

struct FocusBatchOutcome {
    target: FocusCandidate,
    stepped_target: Option<Entity>,
    cursor_before_steps: Option<usize>,
    batch_visited: Vec<Entity>,
}

fn resolve_focus_batch(
    events: &[&Event],
    candidates: &[FocusCandidate],
    focused: Option<Entity>,
    windows: &Windows,
    apps: &Query<&Application>,
    history: &mut FocusHistory,
) -> Option<FocusBatchOutcome> {
    let find_id = |id| candidates.iter().copied().find(|c| c.id == id);
    let find_active_id = |id| {
        candidates
            .iter()
            .copied()
            .find(|c| c.id == id && c.kind != FocusKind::Minimized)
    };
    let find_active_entity = |entity| {
        candidates
            .iter()
            .copied()
            .find(|c| c.entity == entity && c.kind != FocusKind::Minimized)
    };
    let mut current = focused.and_then(find_active_entity);
    let mut previous = candidates
        .iter()
        .copied()
        .filter(|c| c.kind != FocusKind::Minimized && Some(c.entity) != focused)
        .filter_map(|c| Some((history.window_recency(c.entity)?, c)))
        .max_by_key(|(recency, _)| *recency)
        .map(|(_, c)| c);

    let mut target = None;
    let mut stepped_target = None;
    let mut cursor_before_steps: Option<usize> = None;
    let mut batch_visited = Vec::new();
    for event in events {
        let (next, is_step) = match event {
            Event::WindowFocused { window_id } => {
                if let Some(next) = find_active_id(*window_id)
                    && windows
                        .parent_of(next.entity)
                        .and_then(|app| apps.get(app).ok())
                        .is_some_and(|app| app.is_frontmost())
                {
                    if current.map(|c| c.entity) != Some(next.entity) {
                        previous = current;
                        current = Some(next);
                        history.visits_mut().visit(next.entity);
                        cursor_before_steps = None;
                    }
                    batch_visited.push(next.entity);
                }
                continue;
            }
            Event::Command {
                command: Command::Window(Operation::FocusPrevious),
            } => (previous, false),
            Event::Command {
                command: Command::Window(step @ (Operation::FocusBack | Operation::FocusForward)),
            } => {
                let saved_cursor = history.visits_mut().cursor();
                let next = history
                    .visits_mut()
                    .step(
                        *step == Operation::FocusBack,
                        current.map(|c| c.entity),
                        |entity| find_active_entity(entity).is_some(),
                    )
                    .and_then(find_active_entity);
                if next.is_some() {
                    cursor_before_steps.get_or_insert(saved_cursor);
                }
                (next, true)
            }
            Event::Command {
                command: Command::Window(Operation::FocusId(id)),
            } => (find_id(*id), false),
            _ => continue,
        };
        let Some(next) = next else { continue };
        if next.kind != FocusKind::Minimized && current.map(|c| c.entity) != Some(next.entity) {
            previous = current;
            current = Some(next);
        }
        stepped_target = is_step.then_some(next.entity);
        target = Some(next);
    }

    target.map(|target| FocusBatchOutcome {
        target,
        stepped_target,
        cursor_before_steps,
        batch_visited,
    })
}

#[derive(SystemParam)]
struct FocusWindowEnv<'w, 's> {
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    workspaces: Query<'w, 's, (Entity, &'static LayoutStrip)>,
    config: Res<'w, Config>,
    pending_deminimize: Query<'w, 's, Entity, With<FocusOnDeminimize>>,
}

/// Direct focus, previous-window focus, and Back/Forward steps share the same
/// eligibility and reveal path. Explicit `FocusId` can also target a minimized
/// window, unminimizing it and focusing once macOS reports deminimization.
fn command_focus_window(
    mut messages: MessageReader<Event>,
    env: FocusWindowEnv,
    mut history: ResMut<FocusHistory>,
    mut commands: Commands,
) {
    let events: Vec<&Event> = messages.read().collect();
    if !events.iter().copied().any(is_focus_window_command) {
        return;
    }

    let candidates = collect_focus_candidates(&env.windows, &env.apps, &env.workspaces);
    let focused = env.windows.focused().map(|(_, entity)| entity);
    let Some(outcome) = resolve_focus_batch(
        &events,
        &candidates,
        focused,
        &env.windows,
        &env.apps,
        &mut history,
    ) else {
        return;
    };

    let FocusCandidate { entity, kind, .. } = outcome.target;
    if outcome.stepped_target == Some(entity) {
        history
            .visits_mut()
            .finish_step_batch(entity, focused, &outcome.batch_visited);
    } else {
        if let Some(saved_cursor) = outcome.cursor_before_steps {
            history.visits_mut().restore_cursor(saved_cursor);
        }
        history.visits_mut().clear_stepping();
    }

    // Any new focus command supersedes an earlier pending deminimize intent.
    for other in &env.pending_deminimize {
        if other != entity
            && let Ok(mut entity_commands) = commands.get_entity(other)
        {
            entity_commands.try_remove::<(FocusOnDeminimize, Timeout)>();
        }
    }

    if kind == FocusKind::Minimized {
        // Restore and focus only once macOS reports `WindowDeminimized`. A
        // failed `AXMinimized` read looks like "not minimized", so reading it
        // here could tile a window that is still in the Dock.
        let Some(window) = env.windows.get(entity) else {
            return;
        };
        if let Err(err) = window.unminimize() {
            debug!("failed to unminimize window {}: {err}", window.id());
            return;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            // The entity has one `Timeout`, so drop any `VerifyFocus` that
            // relied on it.
            entity_commands
                .try_remove::<crate::ecs::VerifyFocus>()
                .try_insert((
                    FocusOnDeminimize,
                    Timeout::for_component::<FocusOnDeminimize>(FOCUS_ON_DEMINIMIZE_TIMEOUT),
                ));
        }
        return;
    }

    if kind == FocusKind::Tiled {
        let strip = env
            .workspaces
            .iter()
            .find(|(_, strip)| strip.contains(entity));
        focus_tiled(entity, focused, None, strip, &env.config, &mut commands);
    } else {
        focus_with_verification(entity, focused, None, FocusSource::Command, &mut commands);
    }
}

/// A plain focus step that crossed toward `crossed` to display `display`.
#[derive(bevy::ecs::message::Message)]
struct DisplayFocusRequest {
    display: u32,
    crossed: Side,
}

/// The window a plain focus step that crossed toward `crossed` lands on in
/// `strip`: in the column nearest the crossed edge, the window that last had
/// focus there.
fn crossing_landing(
    strip: &LayoutStrip,
    crossed: Side,
    focus_history: &FocusHistory,
) -> Option<Entity> {
    let column = match crossed {
        Side::East => strip.first(),
        Side::West => strip.last(),
    }
    .ok()?;
    focus_history.last_focused_in(column)
}

/// Floating windows of `workspace_id` that are on `display_bounds`.
pub(crate) fn visible_floating_entities(
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Vec<Entity> {
    if windows.floating_iter().next().is_none() {
        return Vec::new();
    }
    let workspace_window_ids: std::collections::HashSet<_> = window_manager
        .windows_in_workspace(workspace_id)
        .ok()
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default();

    windows
        .floating_iter()
        .filter_map(|(window, entity)| {
            if !workspace_window_ids.contains(&window.id()) {
                return None;
            }
            let frame = windows.frame(entity)?;
            (!display_bounds.intersect(frame).is_empty()).then_some(entity)
        })
        .collect()
}

fn nearest_float_in_direction(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    display_bounds: IRect,
) -> Option<Entity> {
    let focused_center = windows.frame(focused_entity)?.center();

    let candidates =
        visible_floating_entities(windows, window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|entity| *entity != focused_entity)
            .filter_map(|entity| windows.frame(entity).map(|frame| (entity, frame.center())));

    pick_nearest_in_direction(direction, focused_center, candidates)
}

pub(crate) fn focus_with_verification(
    entity: Entity,
    focused_entity: Option<Entity>,
    paging: Option<&mut PageGestureState>,
    source: FocusSource,
    commands: &mut Commands,
) {
    if focused_entity != Some(entity)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        let page = paging.is_some();
        if let Some(paging) = paging {
            paging.await_focus(entity);
        }
        entity_commands.try_insert((
            crate::ecs::VerifyFocus {
                page,
                ..Default::default()
            },
            Timeout::for_component::<crate::ecs::VerifyFocus>(
                crate::ecs::focus::VERIFY_FOCUS_TIMEOUT,
            ),
        ));
    }
    match source {
        FocusSource::Command => commands.focus_entity_for_command(entity, true),
        FocusSource::Other => commands.focus_entity(entity, true),
    }
}

/// Moves focus `from` one window `to` another of the same full-height stack
/// as a [`StackTurn`], if they share one and the picture cover can show it.
fn turn_stack(
    (from, to): (Entity, Entity),
    (strip_entity, strip): (Entity, &LayoutStrip),
    config: &Config,
    commands: &mut Commands,
) -> bool {
    let column = |entity| strip.index_of(entity).ok();
    let turns = from != to
        && column(from).is_some()
        && column(from) == column(to)
        && strip.is_full_height_stack(to, config)
        && cover_enabled(config);
    if turns && let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
        entity_commands.try_insert(StackTurn { from, to });
        return true;
    }
    false
}

/// Moves focus from `focused` to the tiled window `entity` of `strip` for a
/// command, and brings it into view.
fn focus_tiled(
    entity: Entity,
    focused: Option<Entity>,
    paging: Option<&mut PageGestureState>,
    strip: Option<(Entity, &LayoutStrip)>,
    config: &Config,
    commands: &mut Commands,
) {
    if paging.is_none()
        && let (Some(from), Some(strip)) = (focused, strip)
        && turn_stack((from, entity), strip, config, commands)
    {
        return;
    }
    focus_with_verification(entity, focused, paging, FocusSource::Command, commands);
    // Explicitly reshuffle so the target window is brought into view.
    // This avoids a race where focus-follows-mouse leaves skip_reshuffle
    // set, causing the WindowFocused handler to skip the reshuffle.
    commands.reshuffle_around(entity);
}

/// What asked for a focus change. Only a Miri command moves the pointer
/// when `mouse_follows_focus` is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusSource {
    /// A shortcut, a page gesture, or a command sent to the engine.
    Command,
    /// A click, a scroll, or anything else the user did with the pointer.
    Other,
}

/// A first, last, numbered column jump, or horizontal step into a full-height
/// stack lands on the window last focused in that column rather than on the
/// column top.
fn active_focus_candidate(
    direction: &Direction,
    focused_entity: Entity,
    active_strip: &LayoutStrip,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&NativeFullscreenMarker>)>,
    focus_history: &FocusHistory,
    config: &Config,
) -> Option<Entity> {
    let column_jump = match direction {
        Direction::First => active_strip.first().ok(),
        Direction::Last => active_strip.last().ok(),
        Direction::Nth(index) => active_strip.get(*index).ok(),
        Direction::West if active_strip.contains(focused_entity) => active_strip
            .index_of(focused_entity)
            .ok()
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|idx| active_strip.get(idx).ok())
            .filter(|col| active_strip.column_is_full_height_stack(col, config)),
        Direction::East if active_strip.contains(focused_entity) => active_strip
            .index_of(focused_entity)
            .ok()
            .and_then(|idx| active_strip.get(idx + 1).ok())
            .filter(|col| active_strip.column_is_full_height_stack(col, config)),
        Direction::North | Direction::South | Direction::West | Direction::East => None,
    }
    .map(|column| focus_history.last_focused_in(column));
    if let Some(target) = column_jump {
        target
    } else if active_strip.contains(focused_entity) {
        get_window_in_direction(direction, focused_entity, active_strip).or_else(|| {
            // At the right edge going East, enter the fullscreen workspaces.
            (matches!(direction, Direction::East)
                && active_strip.right_neighbour(focused_entity).is_none())
            .then(|| {
                workspaces
                    .iter()
                    .find(|(strip, _, fullscreen)| {
                        fullscreen.is_some() && strip.id() != active_strip.id()
                    })
                    .and_then(|(strip, _, _)| strip.get(0).ok().and_then(Column::top))
            })
            .flatten()
        })
    } else {
        match direction {
            Direction::East => active_strip.first().ok().and_then(Column::top),
            Direction::West => active_strip.last().ok().and_then(Column::top),
            _ => None,
        }
    }
}

#[derive(SystemParam)]
struct MoveFocusEnv<'w, 's> {
    workspaces: Query<
        'w,
        's,
        (
            &'static LayoutStrip,
            Entity,
            Option<&'static NativeFullscreenMarker>,
        ),
    >,
    window_manager: Res<'w, WindowManager>,
    focus_history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
    display_requests: MessageWriter<'w, DisplayFocusRequest>,
}

struct MoveFocusRequest {
    direction: Direction,
    is_page: bool,
    step: Option<(Side, Reach)>,
}

fn next_move_focus_request(
    messages: &mut MessageReader<Event>,
    paging: &mut PagingFocusParams,
) -> Option<MoveFocusRequest> {
    filter_window_operations(messages, |op| {
        matches!(op, Operation::Focus(_) | Operation::FocusStep(..))
    })
    .find_map(|op| match op {
        Operation::Focus(direction) => Some(MoveFocusRequest {
            direction: direction.clone(),
            is_page: false,
            step: None,
        }),
        Operation::FocusStep(side, reach) => Some(MoveFocusRequest {
            direction: side.direction(),
            is_page: false,
            step: Some((*side, *reach)),
        }),
        _ => None,
    })
    .or_else(|| {
        let generation = paging.page_state.generation;
        let dispatched = matches!(
            paging.page_state.in_flight,
            Some(PageInFlight::Dispatched { .. })
        );
        let request = paging.page_requests.read().find_map(|req| {
            (dispatched && req.generation == generation).then(|| MoveFocusRequest {
                direction: req.direction.clone(),
                is_page: true,
                step: None,
            })
        });
        if dispatched && request.is_none() {
            // The dispatched `PageFocusRequest` was evicted from Bevy's double
            // buffer (e.g. after consecutive keyboard focus preemptions). Reset
            // so `PageInFlight::Dispatched` can never wedge.
            paging.page_state.reset();
        }
        request
    })
}

fn command_move_focus(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    mut env: MoveFocusEnv,
    mut paging: PagingFocusParams,
    mut commands: Commands,
) {
    let Some(MoveFocusRequest {
        direction,
        is_page,
        step,
    }) = next_move_focus_request(&mut messages, &mut paging)
    else {
        return;
    };
    let direction = &direction;
    if is_page {
        paging.page_state.in_flight = None;
    }

    let active_strip = active_display.active_strip();

    // On a fullscreen space, swap to the last column in the workspace.
    if let Some(fullscreen) = active_display.fullscreen()
        && matches!(direction, Direction::West)
    {
        focus_from_fullscreen(
            fullscreen,
            active_strip.id(),
            &env,
            &windows,
            is_page,
            &mut paging.page_state,
            &mut commands,
        );
        return;
    }

    let Some((_, focused_entity)) = windows.focused() else {
        return;
    };

    if let Some((_, _, Some(Unmanaged::Floating))) = windows.get_managed(focused_entity)
        && !matches!(direction, Direction::Nth(_))
    {
        if let Some(entity) = nearest_float_in_direction(
            direction,
            focused_entity,
            &windows,
            &env.window_manager,
            active_strip.id(),
            active_display.bounds(),
        ) {
            focus_with_verification(
                entity,
                Some(focused_entity),
                is_page.then_some(&mut *paging.page_state),
                FocusSource::Command,
                &mut commands,
            );
        }
        return;
    }

    if let Some((side, Reach::Display)) = step
        && active_strip.contains(focused_entity)
        && edge_step(active_strip, Some(focused_entity), side) == EdgeStep::Display
        && let Some(target) = touching_display(
            side,
            active_display.bounds(),
            active_display
                .other()
                .map(|display| (display, display.bounds())),
        )
    {
        env.display_requests.write(DisplayFocusRequest {
            display: target.id(),
            crossed: side,
        });
        return;
    }

    if is_page
        && reveal_clipped_page(
            direction,
            focused_entity,
            &windows,
            &active_display,
            &mut paging,
            &mut commands,
        )
    {
        return;
    }

    if let Some(entity) = active_focus_candidate(
        direction,
        focused_entity,
        active_strip,
        &env.workspaces,
        &env.focus_history,
        &env.config,
    ) {
        focus_tiled(
            entity,
            Some(focused_entity),
            is_page.then_some(&mut *paging.page_state),
            Some((active_display.active_strip_entity(), active_strip)),
            &env.config,
            &mut commands,
        );
    }
}

fn focus_from_fullscreen(
    fullscreen: &NativeFullscreenMarker,
    space_id: WorkspaceId,
    env: &MoveFocusEnv,
    windows: &Windows,
    is_page: bool,
    page_state: &mut PageGestureState,
    commands: &mut Commands,
) {
    let strip = if let Some(origin) = &fullscreen.origin {
        env.workspaces
            .iter()
            .find(|(_, entity, _)| *entity == origin.layout_strip)
            .or_else(|| {
                env.workspaces
                    .iter()
                    .find(|(strip, _, _)| strip.id() == origin.workspace_id)
            })
            .map(|(strip, _, _)| strip)
    } else {
        // The nearest desktop with a window to the left, or else to the right.
        let displays = env.window_manager.present_displays();
        let spaces = displays
            .iter()
            .find_map(|(_, spaces)| spaces.contains(&space_id).then_some(&spaces[..]))
            .unwrap_or_default();
        let at = spaces.iter().position(|id| *id == space_id).unwrap_or(0);
        let (before, after) = spaces.split_at(at);
        before.iter().rev().chain(after).find_map(|id| {
            env.workspaces.iter().find_map(|(strip, _, marker)| {
                (strip.id() == *id && marker.is_none() && !strip.is_empty()).then_some(strip)
            })
        })
    };

    if let Some(entity) = strip.and_then(|strip| strip.last().ok().and_then(Column::top)) {
        debug!("fullscreen: swap raising {entity}");
        focus_with_verification(
            entity,
            windows.focused().map(|(_, e)| e),
            is_page.then_some(page_state),
            FocusSource::Command,
            commands,
        );
    }
}

fn preferred_floating_target(
    workspace_id: WorkspaceId,
    visible_floats: &[Entity],
    focus_history: &FocusHistory,
) -> Option<Entity> {
    focus_history
        .last_floating(workspace_id)
        .filter(|entity| visible_floats.contains(entity))
        .or_else(|| visible_floats.first().copied())
}

fn preferred_managed_target(strip: &LayoutStrip, focus_history: &FocusHistory) -> Option<Entity> {
    focus_history
        .last_managed(strip.id())
        .filter(|entity| strip.contains(*entity))
        .or_else(|| strip.all_columns().into_iter().next())
}

fn command_focus_unmanaged(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusUnmanaged))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let workspace_id = active_display.active_strip().id();
    let visible_floats =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds);

    if let Some(entity) = preferred_floating_target(workspace_id, &visible_floats, &focus_history) {
        commands.focus_entity_for_command(entity, true);
    }
}

fn command_focus_managed(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::FocusManaged))
        .next()
        .is_none()
    {
        return;
    }

    let active_strip = active_display.active_strip();

    if let Some(entity) = preferred_managed_target(active_strip, &focus_history) {
        commands.focus_entity_for_command(entity, true);
        commands.reshuffle_around(entity);
    }
}

/// Focuses `target` synchronously before enqueueing ordered `RaiseWindow` calls
/// for the floating tier. Making `target`'s app frontmost first demotes the
/// previously focused app so `kAXRaiseAction` on sibling floats can lift them
/// above it, and raising `target` last keeps it on top.
fn raise_floating_tier(
    target: Option<Entity>,
    visible_floats: impl IntoIterator<Item = Entity>,
    commands: &mut Commands,
) {
    let Some(target) = target else {
        return;
    };
    commands.focus_entity_for_command(target, false);
    for entity in visible_floats
        .into_iter()
        .filter(|&entity| entity != target)
    {
        commands.trigger(RaiseWindow {
            entity,
            with_strip: false,
        });
    }
    commands.trigger(RaiseWindow {
        entity: target,
        with_strip: false,
    });
}

fn command_raise_floating(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::RaiseFloating))
        .next()
        .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();
    let visible_floats: Vec<Entity> =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|&entity| !active_strip.contains(entity))
            .collect();

    let target = preferred_floating_target(workspace_id, &visible_floats, &focus_history);

    if target.is_some() {
        commands.trigger(PromoteFloatingLayer(Some(workspace_id)));
    }
    raise_floating_tier(target, visible_floats, &mut commands);
}

/// Focus-and-raise are deliberately coupled here: macOS AX raise can't lift a
/// window above another app's frontmost window, so the target tier is focused
/// to bring its app forward and sibling windows are raised beneath it.
fn command_toggle_floating_layer(
    mut messages: MessageReader<Event>,
    active_display: ActiveDisplay,
    mut focus_history: ResMut<FocusHistory>,
    window_manager: Res<WindowManager>,
    windows: Windows,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| {
        matches!(op, Operation::ToggleFloatingLayer)
    })
    .next()
    .is_none()
    {
        return;
    }

    let display_bounds = active_display.bounds();
    let active_strip = active_display.active_strip();
    let workspace_id = active_strip.id();

    let visible_floats: Vec<Entity> =
        visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
            .into_iter()
            .filter(|&entity| !active_strip.contains(entity))
            .collect();
    let floating_target = preferred_floating_target(workspace_id, &visible_floats, &focus_history);
    let managed_target = preferred_managed_target(active_strip, &focus_history);

    // When both tiers exist on this workspace, switch directly to the opposite
    // tier of the currently focused window (one press in either direction, even
    // after manual focus via click, Cmd-Tab, or FFM). Fall back to flipping
    // remembered layer order when one tier is empty or focus lives elsewhere.
    let desired_front = match windows.focused().map(|(_, entity)| entity) {
        Some(entity) if visible_floats.contains(&entity) && managed_target.is_some() => Some(false),
        Some(entity) if active_strip.contains(entity) && floating_target.is_some() => Some(true),
        _ => None,
    };

    let floating_front = focus_history.toggle_floating_front(workspace_id, desired_front);

    if floating_front {
        raise_floating_tier(floating_target, visible_floats, &mut commands);
    } else if let Some(entity) = managed_target {
        commands.focus_entity_for_command(entity, false);
        commands.trigger(RaiseWindow {
            entity,
            with_strip: true,
        });
    }

    debug!("floating layer -> front: {floating_front}");
}

#[instrument(level = Level::DEBUG, skip_all)]
fn command_swap_focus(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut active_display: ActiveDisplayMut,
    mut commands: Commands,
) {
    let Some(Operation::Swap(direction)) =
        filter_window_operations(&mut messages, |op| matches!(op, Operation::Swap(_))).next()
    else {
        return;
    };

    let active_strip = active_display.active_strip();
    let mut handler = || {
        let (_, current) = windows.focused()?;
        swap_in_strip(active_strip, current, direction)?;
        Some(current)
    };

    // Keep the focused window on-screen, but don't anchor it: if its new
    // layout slot is already visible with the strip where it is, the strip
    // stays put and per-window animation slides the window into the slot.
    // Only when the slot would fall off the edge does the strip scroll —
    // and only by the shortfall.
    if let Some(window) = handler() {
        commands.ensure_visible(window);
    } else {
        debug!(
            "swap {direction:?}: handler returned None (focused={:?}, strip_len={})",
            windows.focused().map(|(_, e)| e),
            active_strip.len()
        );
    }
}

/// Moves `current` in `direction` within `strip`, as `window_swap_*` does.
/// Toward another column, the whole column moves past every column between
/// the two. Within a stack, the window trades places with the item in
/// `direction`. Returns `None`, changing nothing, when nothing lies in
/// `direction`, or when the column already holds the place it names.
fn swap_in_strip(strip: &mut LayoutStrip, current: Entity, direction: &Direction) -> Option<()> {
    let index = strip.index_of(current).ok()?;
    let other_window = get_window_in_direction(direction, current, strip)?;
    let new_index = strip.index_of(other_window).ok()?;
    debug!(
        "swap {direction:?}: current={current} idx={index}, other={other_window} idx={new_index}, strip_len={}",
        strip.len()
    );

    match index.cmp(&new_index) {
        std::cmp::Ordering::Less => {
            (index..new_index).for_each(|idx| strip.swap(idx, idx + 1));
        }
        std::cmp::Ordering::Greater => {
            (new_index..index)
                .rev()
                .for_each(|idx| strip.swap(idx, idx + 1));
        }
        std::cmp::Ordering::Equal if matches!(direction, Direction::North | Direction::South) => {
            let Some(Column::Stack(stack)) = strip.get_column_mut(index) else {
                return None;
            };
            let pos_a = stack.iter().position(|i| i.contains(current))?;
            let pos_b = stack.iter().position(|i| i.contains(other_window))?;
            stack.swap(pos_a, pos_b);
        }
        std::cmp::Ordering::Equal => return None,
    }
    Some(())
}

/// What an edge command does from the window `focused` in `strip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeStep {
    /// Reach the strip's end column, at this index.
    Column(usize),
    /// Cross to the display beyond the strip's end.
    Display,
}

/// Where an edge command toward `side` goes: to the strip's end column on
/// that side, unless `focused` is already in it or the strip has no column.
/// Then it goes to the display on that side.
fn edge_step(strip: &LayoutStrip, focused: Option<Entity>, side: Side) -> EdgeStep {
    let Some(last) = strip.len().checked_sub(1) else {
        return EdgeStep::Display;
    };
    let edge = match side {
        Side::West => 0,
        Side::East => last,
    };
    match focused.and_then(|entity| strip.index_of(entity).ok()) {
        Some(index) if index == edge => EdgeStep::Display,
        _ => EdgeStep::Column(edge),
    }
}

/// Whether the fresh press of a held edge key crossed to another display.
/// The key's repeats then do nothing, so a hold crosses at most once and stops
/// where it arrived.
#[derive(bevy::ecs::resource::Resource, Default)]
struct HeldEdge {
    crossed: bool,
}

impl HeldEdge {
    /// Whether an edge command with `reach` may take `step`. A fresh press
    /// starts a new hold.
    fn allows(&mut self, reach: Reach, step: EdgeStep) -> bool {
        match reach {
            Reach::Display => {
                self.crossed = step == EdgeStep::Display;
                true
            }
            Reach::Strip => !self.crossed,
        }
    }
}

/// Records that the user placed this strip's offset by hand, so
/// `reshuffle_layout_strip` keeps it instead of re-deriving one from the
/// focused window's frame. The mark is dropped again as soon as the strip's
/// shape changes, the user swipes, or a window has to be scrolled into view.
fn mark_manual_offset(
    strip_entity: Entity,
    strip: &LayoutStrip,
    windows: &Windows,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(strip_entity) {
        entity_commands.try_insert(ManualStripOffset {
            signature: strip_signature(strip, windows),
            fresh: true,
        });
    }
}

/// Centers the focused window on the active display.
fn command_center_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    strips: StripPositions,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Center))
        .next()
        .is_none()
    {
        return;
    }

    if let Some((_, entity)) = windows.focused()
        && let Some(size) = windows.size(entity)
        && let Some(mut origin) = windows.origin(entity)
    {
        let center = active_display.bounds().center().x;
        origin.x = center - size.x / 2;

        if active_display.active_strip().contains(entity)
            && let Some(layout_position) = windows.layout_position(entity)
        {
            // Directly reposition the strip (bypasses hidden_ratio check), and
            // record the placement as deliberate so a later reshuffle - a
            // repeated focus event, a return from another display - does not
            // re-derive the offset and undo the centering.
            let strip_entity = active_display.active_strip_entity();
            let mut strip_position = origin - layout_position.0;
            // Centering is horizontal only. Keep the strip's target y so centering
            // mid-way through a vertical transition does not strand the strip.
            if let Some(target_y) = strip_target_y(strip_entity, &strips) {
                strip_position.y = target_y;
            }
            commands.reposition_entity(strip_entity, strip_position);
            mark_manual_offset(
                strip_entity,
                active_display.active_strip(),
                &windows,
                &mut commands,
            );
        } else {
            commands.reposition_entity(entity, origin);
        }

        // Centering moves the window, not the pointer, unless the pointer is
        // asked to follow focus. Warping regardless also re-associates the
        // pointer, which undoes a hold another app has on it mid-gesture.
        if config.mouse_follows_focus() {
            window_manager.warp_mouse(active_display.bounds().center());
        }
    }
}

pub fn command_quit_handler(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Quit
            }
        )
    }) {
        _ = window_manager.quit();
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn command_restart_handler(mut messages: MessageReader<Event>) {
    if messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::Restart
            }
        )
    }) && let Err(err) = crate::platform::service::Service::request_restart()
    {
        error!("failed to restart service: {err}");
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn print_internal_state_handler(
    mut messages: MessageReader<Event>,
    focused: Query<(&Window, Entity), With<FocusedMarker>>,
    windows: Query<(&Window, Entity, &ChildOf, Option<&Unmanaged>)>,
    apps: Query<&Application>,
    workspaces: StripsWithVisibility,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
) {
    if !messages.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::PrintState,
            }
        )
    }) {
        return;
    }

    let focused = focused.single().ok();
    let print_window = |(window, entity, child, unmanaged): (
        &Window,
        Entity,
        &ChildOf,
        Option<_>,
    )| {
        let bundle_id = apps
            .get(child.parent())
            .ok()
            .and_then(|app| app.bundle_id())
            .unwrap_or_default();
        format!(
            "\tid: {}, {entity}, {}:{}, {}x{}{}{}, bundle: {}, role: {}, subrole: {}, title: '{:.70}'",
            window.id(),
            window.frame().min.x,
            window.frame().min.y,
            window.frame().width(),
            window.frame().height(),
            if focused.is_some_and(|(_, focus)| focus == entity) {
                ", focused"
            } else {
                ""
            },
            unmanaged.map(|m| format!(", {m:?}")).unwrap_or_default(),
            bundle_id,
            window.role().unwrap_or_default(),
            window.subrole().unwrap_or_default(),
            window.title().unwrap_or_default()
        )
    };

    let mut seen = EntityHashSet::new();

    for (display, display_entity, active) in displays {
        for (_, strip, strip_entity, active_workspace, selected) in workspaces
            .iter()
            .filter(|child| child.0.parent() == display_entity)
        {
            let windows = strip
                .window_iter()
                .filter_map(|entity| windows.get(entity).ok())
                .inspect(|(_, entity, _, _)| {
                    seen.insert(*entity);
                })
                .map(print_window)
                .collect::<Vec<_>>();

            let display_id = display.id();
            info!(
                "Display {display_id}{}, workspace id {} ({strip_entity}){}{}: {strip}:\n{}",
                if active { ", active" } else { "" },
                strip.id(),
                if active_workspace { ", active" } else { "" },
                if selected { ", selected" } else { "" },
                windows.join("\n")
            );
        }
    }

    let remaining = windows
        .iter()
        .filter(|entity| !seen.contains(&entity.1))
        .map(print_window)
        .collect::<Vec<_>>();
    info!("Remaining:\n{}", remaining.join("\n"));

    if let Some(pool) = bevy::tasks::ComputeTaskPool::try_get() {
        info!("Running with {} threads", pool.thread_num());
    }
}
