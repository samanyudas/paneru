//! Replays a client or Lua handler's [`LayoutOp`]s against the live world.
//!
//! Unlike other command handlers, each op names a window explicitly rather
//! than acting on the focused one. Because the snapshot a script transformed
//! may be a frame stale, each op is applied independently and best-effort: one
//! that can't be resolved is logged at debug and skipped without affecting
//! the rest.

use crate::types::windowset::LayoutOp;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::platform::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::commands::{Command, Operation, Side};
use crate::config::Config;
use crate::ecs::drag::NativeResizeStart;
use crate::ecs::layout::{
    Column, DisplayViewports, LeftRemovalShift, PARKED_STRIP_SLIVER, RemovableStrips, RestoreTo,
    compensate_left_removal, effective_stack_limit,
};
use crate::ecs::maximize::restore_tiled;
use crate::ecs::native_membership::NativeMembership;
use crate::ecs::params::{LayoutMotion, Windows};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    FocusedMarker, PendingWidthSettlement, RepositionMarker, ReshuffleAroundMarker, ResizeMarker,
    Scrolling, SendMessageTrigger, SpawnCommandsExt, Unmanaged, WidthRun,
};
use crate::events::{Event, Reply};
use crate::manager::{Origin, Size, WindowManager};
use crate::platform::WorkspaceId;
use crate::types::wire::{OpOutcome, Response};
use crate::util::round_px;

#[derive(SystemParam)]
pub(crate) struct LayoutDisplays<'w, 's> {
    viewports: DisplayViewports<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    native: ResMut<'w, NativeMembership>,
}

struct LayoutBatch {
    floated: HashSet<Entity>,
    parked: HashSet<Entity>,
    cross_display: HashMap<Entity, InitialColumnWidth>,
    /// Focus commands and marker changes are deferred. Keep the effective
    /// focus available to later placements and commit the last handoff once.
    focused: Option<Entity>,
    focus_change: Option<FocusChange>,
    ensure_visible: Option<Entity>,
    has_placement: bool,
    notify_subscribers: bool,
}

struct FocusChange {
    window: Option<Entity>,
    raise: bool,
}

struct InitialColumnWidth {
    display: Entity,
    ratio: Option<f64>,
    explicit_set_width: bool,
}

impl LayoutBatch {
    fn set_focus(&mut self, window: Option<Entity>, raise: bool) {
        self.focused = window;
        self.focus_change = Some(FocusChange { window, raise });
    }

    fn finish(
        self,
        original_focus: Option<Entity>,
        windows: &Windows,
        workspaces: &RemovableStrips,
        displays: &mut LayoutDisplays,
        config: &Config,
        commands: &mut Commands,
    ) {
        if let Some(change) = self.focus_change {
            if let Some(window) = change.window {
                commands.focus_entity(window, change.raise);
            } else if let Some(window) = original_focus
                && let Ok(mut entity_commands) = commands.get_entity(window)
            {
                entity_commands.try_remove::<FocusedMarker>();
            }
        }
        if let Some(window) = self
            .ensure_visible
            .filter(|window| Some(*window) == self.focused)
        {
            commands.ensure_visible(window);
        }
        if self.cross_display.is_empty() {
            return;
        }
        for item in workspaces.iter() {
            let Some(display) = item.child_of.map(ChildOf::parent) else {
                continue;
            };
            let Ok((display_obj, dock)) = displays.viewports.get(display) else {
                continue;
            };
            let viewport = display_obj.actual_display_bounds(dock, config);
            if viewport.width() <= 0 || viewport.height() <= 0 {
                continue;
            }
            for column in item.strip.columns() {
                let mut members = Vec::new();
                let mut ratio = None::<f64>;
                let mut explicit_set_width = false;
                for window in column.window_iter() {
                    if let Some(initial) = self.cross_display.get(&window)
                        && initial.display != display
                    {
                        members.push(window);
                        ratio = ratio.into_iter().chain(initial.ratio).reduce(f64::max);
                        explicit_set_width |= initial.explicit_set_width;
                        // Unstack may have queued a reshuffle or width run on the old display.
                        if let Ok(mut entity_commands) = commands.get_entity(window) {
                            entity_commands.try_remove::<(ReshuffleAroundMarker, WidthRun)>();
                        }
                    }
                }
                if !members.is_empty() {
                    let width = if matches!(column, Column::Maximized(_)) {
                        viewport.width()
                    } else if explicit_set_width {
                        ratio
                            .map_or(viewport.width(), |r| {
                                round_px(r * f64::from(viewport.width()))
                            })
                            .max(1)
                    } else {
                        ratio
                            .map_or_else(
                                || {
                                    windows
                                        .moving_frame(members[0])
                                        .map_or(viewport.width(), |frame| frame.width())
                                },
                                |r| round_px(r * f64::from(viewport.width())),
                            )
                            .clamp(1, viewport.width())
                    };
                    for &member in &members {
                        crate::ecs::display::size_for_arrival(
                            member,
                            Size::new(width, viewport.height()),
                            commands,
                        );
                        if explicit_set_width && let Some(share) = ratio {
                            commands.set_width_share(member, share);
                            if share > 1.0 {
                                commands.set_oversized_width(member, true);
                            }
                        }
                    }
                    displays.native.placed(members, None, false);
                }
            }
        }
    }
}

/// A layout batch changed window membership, layout, or geometry and needs a
/// subscriber check in `PostUpdate` after the layout systems run.
#[derive(Message)]
pub struct LayoutOpsProcessed;

const LAYOUT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct LayoutWaiter {
    reply: Reply,
    deadline: Instant,
    first_tick: bool,
}

/// Explicit waiters for a still layout, separate from operation replies.
#[derive(Default, Resource)]
pub struct LayoutWaiters(Vec<LayoutWaiter>);

impl LayoutWaiters {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn expire_for_test(&mut self) {
        for waiter in &mut self.0 {
            waiter.deadline = Instant::now();
        }
    }
}

pub(crate) fn answer_layout_waiters(
    mut messages: MessageReader<Event>,
    mut pending: ResMut<LayoutWaiters>,
    motion: LayoutMotion,
) {
    let now = Instant::now();
    pending
        .0
        .extend(messages.read().filter_map(|event| match event {
            Event::AwaitLayout { respond_to } => Some(LayoutWaiter {
                reply: respond_to.clone(),
                deadline: now + LAYOUT_WAIT_TIMEOUT,
                first_tick: true,
            }),
            _ => None,
        }));
    if pending.0.is_empty() {
        return;
    }
    let moving = motion.is_animating();
    pending.0.retain_mut(|waiter| {
        // Drops in-process waiters whose receiver was already closed. Mach IPC
        // callers stay bounded by `deadline` because `reader::answer` holds
        // the receiver until a reply is sent and reports `PeerGone` on send.
        if waiter.reply.is_closed() {
            return false;
        }
        // Wait at least one full frame after arrival so follow-up commands
        // emitted via `SendMessageTrigger` (e.g. focused `LayoutOp::SetWidth`,
        // handled on the next frame's PreUpdate) insert their motion markers
        // before settling.
        if (std::mem::take(&mut waiter.first_tick) || moving) && now < waiter.deadline {
            return true;
        }
        _ = waiter.reply.try_send(Response::LayoutWaitComplete);
        false
    });
}

#[derive(SystemParam)]
pub(crate) struct LayoutOpsEnv<'w, 's> {
    windows: Windows<'w, 's>,
    workspaces: RemovableStrips<'w, 's>,
    displays: LayoutDisplays<'w, 's>,
    config: Res<'w, Config>,
    commands: Commands<'w, 's>,
}

/// Applies layout batches from clients and Lua handlers.
pub(crate) fn apply_layout_ops(
    mut messages: MessageReader<Event>,
    mut env: LayoutOpsEnv,
    mut processed: MessageWriter<LayoutOpsProcessed>,
) {
    let batches: Vec<(Vec<LayoutOp>, Option<Reply>)> = messages
        .read()
        .filter_map(|message| match message {
            Event::Command {
                command: Command::Layout(ops),
            } if !ops.is_empty() => Some((ops.clone(), None)),
            Event::Apply { ops, respond_to } => Some((ops.clone(), Some(respond_to.clone()))),
            _ => None,
        })
        .collect();
    if batches.is_empty() {
        return;
    }

    let has_placement = batches
        .iter()
        .flat_map(|(ops, _)| ops)
        .any(|op| matches!(op, LayoutOp::Place { .. }));
    let original_focus = has_placement
        .then(|| env.windows.focused().map(|(_, entity)| entity))
        .flatten();
    let mut batch = LayoutBatch {
        floated: HashSet::new(),
        parked: HashSet::new(),
        cross_display: HashMap::new(),
        focused: original_focus,
        focus_change: None,
        ensure_visible: None,
        has_placement,
        notify_subscribers: false,
    };
    let mut replies = Vec::new();
    for (ops, reply) in batches {
        // Unmanaged inserts are deferred. Keep the existing per-request
        // tracking for SetFrame and Place.
        batch.floated.clear();
        let mut outcomes = reply.as_ref().map(|_| Vec::with_capacity(ops.len()));
        for op in ops {
            let result = apply(
                &op,
                &env.windows,
                &mut env.workspaces,
                &env.displays,
                &env.config,
                &mut batch,
                &mut env.commands,
            );
            if let Err(reason) = &result {
                debug!(target: "paneru::lua", "skipping {op:?}: {reason}");
            }
            if let Some(outcomes) = &mut outcomes {
                outcomes.push(match result {
                    Ok(()) => OpOutcome::Applied,
                    Err(reason) => OpOutcome::Refused(reason),
                });
            }
        }
        if let (Some(reply), Some(outcomes)) = (reply, outcomes) {
            replies.push((reply, outcomes));
        }
    }
    let notify_subscribers = batch.notify_subscribers;
    batch.finish(
        original_focus,
        &env.windows,
        &env.workspaces,
        &mut env.displays,
        &env.config,
        &mut env.commands,
    );
    for (reply, outcomes) in replies {
        env.commands.queue(move |_: &mut bevy::ecs::world::World| {
            _ = reply.try_send(Response::Applied(outcomes));
        });
    }
    if notify_subscribers {
        // The consumer runs in PostUpdate, after this batch and layout have run.
        processed.write(LayoutOpsProcessed);
    }
}

struct OpContext<'a, 'w, 's> {
    windows: &'a Windows<'w, 's>,
    workspaces: &'a mut RemovableStrips<'w, 's>,
    displays: &'a LayoutDisplays<'w, 's>,
    config: &'a Config,
    batch: &'a mut LayoutBatch,
    commands: &'a mut Commands<'w, 's>,
}

/// Applies one op, or explains why it could not be.
fn apply<'w, 's>(
    op: &LayoutOp,
    windows: &Windows<'w, 's>,
    workspaces: &mut RemovableStrips<'w, 's>,
    displays: &LayoutDisplays<'w, 's>,
    config: &Config,
    batch: &mut LayoutBatch,
    commands: &mut Commands<'w, 's>,
) -> Result<(), String> {
    // Resolve up front so every arm below can assume the window still exists.
    let resolve = |window_id| {
        windows
            .find(window_id)
            .map(|(_, entity)| entity)
            .ok_or_else(|| format!("window {window_id} is gone"))
    };

    let mut ctx = OpContext {
        windows,
        workspaces,
        displays,
        config,
        batch,
        commands,
    };

    match *op {
        LayoutOp::Focus(window_id) => {
            let entity = resolve(window_id)?;
            if ctx.batch.has_placement {
                ctx.batch.set_focus(Some(entity), true);
            } else {
                ctx.commands.focus_entity(entity, true);
            }
        }

        LayoutOp::Swap(window_id, other) => {
            apply_swap(resolve(window_id)?, other, &mut ctx)?;
        }

        LayoutOp::MoveToWorkspace {
            window, workspace, ..
        } => {
            resolve(window)?;
            if workspace == 0 {
                return Err("workspaces are numbered from 1".into());
            }
            warn!(target: "paneru::lua", "Virtual workspaces are disabled, so {op:?} does nothing");
            return Err("virtual workspaces are disabled".into());
        }

        LayoutOp::View { workspace } => {
            if workspace == 0 {
                return Err("workspaces are numbered from 1".into());
            }
            warn!(target: "paneru::lua", "Virtual workspaces are disabled, so {op:?} does nothing");
            return Err("virtual workspaces are disabled".into());
        }

        LayoutOp::Place {
            window,
            space,
            workspace,
            index,
        } => {
            let entity = resolve(window)?;
            let result = if ctx.batch.floated.contains(&entity) {
                Err("window was floated in this batch")
            } else {
                place_column(entity, (space, workspace, index), &mut ctx)
            };
            ctx.batch.notify_subscribers |= result?;
        }

        LayoutOp::SetFloating { window, floating } => {
            apply_floating(resolve(window)?, floating, &mut ctx);
        }

        LayoutOp::SetManaged { window, managed } => {
            apply_floating(resolve(window)?, !managed, &mut ctx);
        }

        LayoutOp::SetWidth { window, ratio } => {
            apply_set_width(resolve(window)?, ratio, &mut ctx)?;
        }

        LayoutOp::SetFrame { window, frame } => {
            apply_set_frame(resolve(window)?, op, frame, &mut ctx);
        }

        LayoutOp::Stack { window, onto, tabs } => {
            apply_stack(resolve(window)?, onto, tabs, &mut ctx)?;
        }

        LayoutOp::Unstack(window_id) => {
            apply_unstack(resolve(window_id)?, &mut ctx)?;
        }
    }
    Ok(())
}

fn apply_swap(entity: Entity, other: i32, ctx: &mut OpContext) -> Result<(), String> {
    let Some((_, other_entity)) = ctx.windows.find(other) else {
        return Err(format!("window {other} is gone"));
    };
    if ctx.batch.floated.contains(&entity) || ctx.batch.floated.contains(&other_entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_entity, left, right)) = ctx.workspaces.iter().find_map(|item| {
        let left = item.strip.index_of(entity).ok()?;
        let right = item.strip.index_of(other_entity).ok()?;
        Some((item.entity, left, right))
    }) else {
        return Err("the two windows share no strip".into());
    };
    if left == right {
        return Ok(());
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("one of the windows is missing from its strip".into());
    };
    item.strip.swap(left, right);
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_floating(entity: Entity, floating: bool, ctx: &mut OpContext) {
    if floating {
        ctx.batch.floated.insert(entity);
    } else {
        ctx.batch.floated.remove(&entity);
    }
    set_floating(
        entity,
        floating,
        ctx.workspaces,
        &ctx.displays.viewports,
        ctx.config,
        ctx.commands,
    );
    ctx.batch.notify_subscribers = true;
}

fn apply_set_width(entity: Entity, ratio: f64, ctx: &mut OpContext) -> Result<(), String> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return Err("a width ratio must be positive".into());
    }
    if ctx.batch.floated.contains(&entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_viewport, item_active, initial_members)) =
        ctx.workspaces.iter().find_map(|item| {
            if !item.strip.contains(entity) {
                return None;
            }
            let viewport = item
                .child_of
                .and_then(|parent| ctx.displays.viewports.get(parent.parent()).ok())
                .map(|(display, dock)| display.actual_display_bounds(dock, ctx.config));
            let members: Vec<Entity> = item
                .strip
                .index_of(entity)
                .ok()
                .and_then(|index| item.strip.get(index).ok())
                .map_or_else(|| vec![entity], |column| column.window_iter().collect());
            Some((viewport, item.active, members))
        })
    else {
        return Err("the window is in no strip".into());
    };
    if !ctx.batch.cross_display.is_empty() {
        for &member in &initial_members {
            if let Some(initial) = ctx.batch.cross_display.get_mut(&member) {
                initial.ratio = Some(ratio);
                initial.explicit_set_width = true;
            }
        }
    }
    let is_focused = if ctx.batch.has_placement {
        ctx.batch.focused == Some(entity)
    } else {
        ctx.windows
            .focused()
            .is_some_and(|(_, focused)| focused == entity)
    };
    let delegate_to_resize_cmd =
        is_focused && item_active && !ctx.batch.cross_display.contains_key(&entity);
    if !delegate_to_resize_cmd && strip_viewport.is_none() {
        return Err("the strip is on no display".into());
    }
    if !delegate_to_resize_cmd {
        restore_first(
            entity,
            |viewport| RestoreTo::Home {
                limit: effective_stack_limit(ctx.config, viewport.height()),
            },
            ctx.workspaces,
            &ctx.displays.viewports,
            ctx.config,
            ctx.commands,
        );
    }
    let members: Vec<Entity> = ctx
        .workspaces
        .iter()
        .find(|item| item.strip.contains(entity))
        .and_then(|item| {
            let index = item.strip.index_of(entity).ok()?;
            item.strip.get(index).ok()
        })
        .map_or(initial_members, |column| column.window_iter().collect());
    for &member in &members {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(member) {
            entity_commands.try_remove::<NativeResizeStart>();
        }
    }
    if delegate_to_resize_cmd {
        ctx.commands.trigger(SendMessageTrigger(Event::Command {
            command: Command::Window(Operation::SetWidth(ratio)),
        }));
        return Ok(());
    }
    let Some(viewport) = strip_viewport else {
        return Err("the strip is on no display".into());
    };
    let width = round_px(ratio * f64::from(viewport.width()));
    let oversized = ratio > 1.0;
    for member in members {
        if let Some(size) = ctx.windows.size(member) {
            ctx.commands.resize_entity(member, size.with_x(width));
        }
        ctx.commands.set_oversized_width(member, oversized);
        ctx.commands.set_width_share(member, ratio);
    }
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_set_frame(
    entity: Entity,
    op: &LayoutOp,
    frame: paneru_types::types::state::Frame,
    ctx: &mut OpContext,
) {
    if !ctx.batch.floated.contains(&entity)
        && ctx
            .windows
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
    let group = ctx
        .workspaces
        .iter()
        .find_map(|item| item.strip.tab_group(entity))
        .unwrap_or_else(|| vec![entity]);
    for member in group {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(member) {
            entity_commands.try_remove::<NativeResizeStart>();
        }
    }
    ctx.commands.reposition_entity(entity, origin);
    ctx.commands.resize_entity(entity, size);
    ctx.batch.notify_subscribers = true;
}

fn toggle_column_tabbed_display(
    strip: &mut crate::ecs::layout::LayoutStrip,
    column_index: usize,
    active: Entity,
    commands: &mut Commands,
) -> Option<bool> {
    let members: Vec<Entity> = strip
        .get(column_index)
        .ok()
        .map(|col| col.window_iter().collect())
        .unwrap_or_default();
    let now_tabbed = strip.toggle_tabbed_display(active)?;
    for member in members {
        if let Ok(mut entity_commands) = commands.get_entity(member) {
            entity_commands.try_remove::<(ResizeMarker, WidthRun, PendingWidthSettlement)>();
        }
    }
    Some(now_tabbed)
}

fn apply_stack(entity: Entity, onto: i32, tabs: bool, ctx: &mut OpContext) -> Result<(), String> {
    let Some((_, onto_entity)) = ctx.windows.find(onto) else {
        return Err(format!("window {onto} is gone"));
    };
    if entity == onto_entity {
        return Err("cannot stack a window onto itself".into());
    }
    if ctx.batch.floated.contains(&entity) || ctx.batch.floated.contains(&onto_entity) {
        return Err("window was floated in this batch".into());
    }
    let Some((strip_entity, entity_index, onto_index, has_fullscreen, is_stack, is_tabbed)) =
        ctx.workspaces.iter().find_map(|item| {
            let entity_index = item.strip.index_of(entity).ok()?;
            let onto_index = item.strip.index_of(onto_entity).ok()?;
            let has_fullscreen = [entity_index, onto_index]
                .iter()
                .any(|&at| matches!(item.strip.get(at), Ok(Column::Fullscreen(_))));
            let is_stack = matches!(item.strip.get(entity_index), Ok(Column::Stack(_)));
            let is_tabbed = item.strip.is_tabbed_display(entity);
            Some((
                item.entity,
                entity_index,
                onto_index,
                has_fullscreen,
                is_stack,
                is_tabbed,
            ))
        })
    else {
        return Err("the two windows share no strip".into());
    };
    if has_fullscreen {
        return Err("cannot stack a fullscreen window".into());
    }
    if entity_index == onto_index {
        if tabs == is_tabbed {
            return Ok(());
        }
        if !is_stack {
            return Err("the layout refused the stack".into());
        }
        let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
            return Err("one of the windows is missing from its strip".into());
        };
        let strip = &mut item.strip;
        let active = ctx
            .windows
            .focused()
            .map(|(_, focused)| focused)
            .filter(|&focused| strip.index_of(focused).ok() == Some(entity_index))
            .unwrap_or(onto_entity);
        if toggle_column_tabbed_display(strip, entity_index, active, ctx.commands).is_none() {
            return Err("the layout refused the stack".into());
        }
        ctx.commands.reshuffle_around(active);
        ctx.batch.notify_subscribers = true;
        return Ok(());
    }
    for window in [entity, onto_entity] {
        restore_first(
            window,
            |_| RestoreTo::Here,
            ctx.workspaces,
            &ctx.displays.viewports,
            ctx.config,
            ctx.commands,
        );
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("one of the windows is missing from its strip".into());
    };
    let strip = &mut item.strip;
    strip.remove(entity);
    let Ok(index) = strip.index_of(onto_entity) else {
        return Err("the target window is missing from its strip".into());
    };
    strip.insert_at(index + 1, entity);
    if strip.stack(entity, Side::West).is_err() {
        return Err("the layout refused the stack".into());
    }
    if let Ok(column) = strip.get(index)
        && let Some(master) = column.top()
        && let Some(share) = ctx.windows.width_ratio(master)
    {
        ctx.commands.set_width_share(entity, share);
    }
    if tabs != strip.is_tabbed_display(entity) {
        let active = ctx
            .windows
            .focused()
            .map(|(_, focused)| focused)
            .filter(|&focused| strip.index_of(focused).ok() == Some(index))
            .unwrap_or(onto_entity);
        toggle_column_tabbed_display(strip, index, active, ctx.commands);
    }
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

fn apply_unstack(entity: Entity, ctx: &mut OpContext) -> Result<(), String> {
    if ctx.batch.floated.contains(&entity) {
        return Err("window was floated in this batch".into());
    }
    let was_maximized = ctx
        .workspaces
        .iter()
        .any(|item| item.strip.maximized(entity).is_some());
    restore_first(
        entity,
        |_| RestoreTo::Here,
        ctx.workspaces,
        &ctx.displays.viewports,
        ctx.config,
        ctx.commands,
    );
    let Some((strip_entity, in_stack)) = ctx.workspaces.iter().find_map(|item| {
        let index = item.strip.index_of(entity).ok()?;
        let in_stack = matches!(item.strip.get(index), Ok(Column::Stack(_)));
        Some((item.entity, in_stack))
    }) else {
        return Err("the window is in no strip".into());
    };
    if !in_stack {
        if was_maximized {
            ctx.commands.reshuffle_around(entity);
            ctx.batch.notify_subscribers = true;
            return Ok(());
        }
        return Err("the window is not in a stack".into());
    }
    let Ok(mut item) = ctx.workspaces.get_mut(strip_entity) else {
        return Err("the window is in no strip".into());
    };
    let strip = &mut item.strip;
    if strip.unstack(entity, Side::East).is_err() {
        return Err("the window is not in a stack".into());
    }
    ctx.commands.reshuffle_around(entity);
    ctx.batch.notify_subscribers = true;
    Ok(())
}

struct PlacePlan {
    source_entity: Entity,
    target_entity: Entity,
    source_display: Entity,
    source_display_bounds: IRect,
    source_bounds: IRect,
    target_display_bounds: IRect,
    cross_display: bool,
    from: usize,
    column: Column,
    moved_focus: Option<Entity>,
    neighbour: Option<Entity>,
    column_width: Option<i32>,
    removed_left: bool,
    park_target: bool,
}

fn plan_place_column(
    entity: Entity,
    (space, workspace, index): (WorkspaceId, u32, usize),
    ctx: &OpContext,
) -> Result<PlacePlan, &'static str> {
    let workspace = workspace
        .checked_sub(1)
        .ok_or("workspaces are numbered from 1")?;
    let source = ctx
        .workspaces
        .iter()
        .find(|item| item.strip.contains(entity))
        .ok_or("window is not tiled")?;
    let target = ctx
        .workspaces
        .iter()
        .find(|item| item.strip.id() == space && item.strip.virtual_index == workspace)
        .ok_or("destination workspace is gone")?;
    if source.strip.is_fullscreen() || target.strip.is_fullscreen() {
        return Err("cannot place a column in or out of a fullscreen strip");
    }

    let source_display = source.child_of.ok_or("source has no display")?.parent();
    let target_display = target
        .child_of
        .ok_or("destination has no display")?
        .parent();
    let cross_display = source_display != target_display;
    if !cross_display && source.strip.id() != space {
        return Err("cannot change native Spaces on the same display");
    }
    let (source_viewport, source_dock) = ctx
        .displays
        .viewports
        .get(source_display)
        .map_err(|_| "source display is gone")?;
    let (target_viewport, _) = ctx
        .displays
        .viewports
        .get(target_display)
        .map_err(|_| "destination display is gone")?;
    let shown = |display_id, space| {
        ctx.displays
            .window_manager
            .active_display_space(display_id)
            .is_ok_and(|shown| shown == space)
    };
    if !shown(source_viewport.id(), source.strip.id()) {
        return Err("source native Space is not shown");
    }
    if cross_display && !shown(target_viewport.id(), space) {
        return Err("destination native Space is not shown");
    }

    let from = source
        .strip
        .index_of(entity)
        .map_err(|_| "source column is gone")?;
    let column = source
        .strip
        .get(from)
        .map_err(|_| "source column is gone")?;
    let source_focus = ctx.batch.focused.filter(|_| source.active);
    let moved_focus =
        source_focus.filter(|focused| column.window_iter().any(|member| member == *focused));
    if source.entity == target.entity && index >= source.strip.len() {
        return Err("column index is outside the destination");
    }
    let neighbour = moved_focus.and_then(|focused| {
        source
            .strip
            .left_neighbour(focused)
            .or_else(|| source.strip.right_neighbour(focused))
    });
    let column_width = column.width(&|member| ctx.windows.moving_frame(member));
    let removed_left = !source.has_previous_position
        && source_focus.is_some_and(|focused| {
            source
                .strip
                .index_of(focused)
                .is_ok_and(|focused_index| from < focused_index)
        });
    Ok(PlacePlan {
        source_entity: source.entity,
        target_entity: target.entity,
        source_display,
        source_display_bounds: source_viewport.bounds(),
        source_bounds: source_viewport.actual_display_bounds(source_dock, ctx.config),
        target_display_bounds: target_viewport.bounds(),
        cross_display,
        from,
        column: column.clone(),
        moved_focus,
        neighbour,
        column_width,
        removed_left,
        park_target: !target.active && !target.has_previous_position && !target.selected,
    })
}

/// Place a whole tiled column without switching displays or workspaces.
/// Returns `Ok(true)` if the column moved or changed slots, `Ok(false)` if it
/// was already at the requested slot.
fn place_column(
    entity: Entity,
    target_slot: (WorkspaceId, u32, usize),
    ctx: &mut OpContext,
) -> Result<bool, &'static str> {
    let plan = plan_place_column(entity, target_slot, ctx)?;
    let index = target_slot.2;

    if plan.source_entity == plan.target_entity {
        if plan.from != index {
            let mut item = ctx
                .workspaces
                .get_mut(plan.source_entity)
                .map_err(|_| "source workspace is gone")?;
            item.strip.move_column(plan.from, index);
            if plan.moved_focus.is_some() {
                ctx.batch.ensure_visible = plan.moved_focus;
            }
            return Ok(true);
        }
        return Ok(false);
    }

    let [mut source, mut target] = ctx
        .workspaces
        .get_many_mut([plan.source_entity, plan.target_entity])
        .map_err(|_| "source or destination workspace is gone")?;
    if !source
        .strip
        .transfer_column(&mut target.strip, plan.from, index)
    {
        return Err("invalid destination column slot");
    }
    if plan.removed_left
        && let Some(width) = plan.column_width.filter(|width| *width > 0)
        && let Some(position) = source.position.as_deref_mut()
    {
        let shift_settle = source
            .scrolling
            .as_deref()
            .and_then(|scrolling| scrolling.landing_focus)
            .and_then(|dest| source.strip.index_of(dest).ok())
            .is_none_or(|dest_idx| dest_idx >= plan.from);
        compensate_left_removal(
            LeftRemovalShift {
                removed_width: width,
                shift_settle,
                has_manual_offset: source.has_manual_offset,
                display_bounds: plan.source_display_bounds,
                viewport_min_x: plan.source_bounds.min.x,
            },
            position,
            source.reposition.as_deref_mut(),
            source.scrolling.as_deref_mut(),
            ctx.config,
        );
    }
    if plan.park_target
        && ctx.batch.parked.insert(target.entity)
        && let Some(position) = target.position.as_deref_mut()
    {
        let previous = PreviousStripPosition {
            origin: position.0,
            focus: Vec::new(),
        };
        position.0 = plan.target_display_bounds.max - PARKED_STRIP_SLIVER;
        if let Ok(mut entity_commands) = ctx.commands.get_entity(target.entity) {
            entity_commands
                .try_insert(previous)
                .try_remove::<(Scrolling, RepositionMarker)>();
        }
    }
    if plan.moved_focus.is_some() {
        ctx.batch.ensure_visible = None;
        ctx.batch.set_focus(plan.neighbour, false);
    }
    if plan.cross_display {
        let fallback_ratio = plan
            .column_width
            .filter(|_| plan.source_bounds.width() > 0)
            .map(|width| f64::from(width) / f64::from(plan.source_bounds.width()));
        for window in plan.column.window_iter() {
            ctx.batch
                .cross_display
                .entry(window)
                .or_insert(InitialColumnWidth {
                    display: plan.source_display,
                    ratio: ctx.windows.width_ratio(window).or(fallback_ratio),
                    explicit_set_width: false,
                });
        }
    }
    Ok(true)
}

/// Takes a window out of the tiling layout or puts it back. Mirrors
/// `manage_window`: floating->tiled has to re-append the window to a strip
/// itself, since nothing downstream does it automatically.
fn set_floating(
    entity: Entity,
    floating: bool,
    workspaces: &mut RemovableStrips,
    viewports: &DisplayViewports,
    config: &Config,
    commands: &mut Commands,
) {
    // A maximized window is restored first, as the float toggle does.
    if floating {
        restore_first(
            entity,
            |_| RestoreTo::Float,
            workspaces,
            viewports,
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
        && !workspaces.iter().any(|item| item.strip.contains(entity))
        && let Some(mut item) = workspaces.iter_mut().find(|item| item.active)
    {
        item.strip.append(entity);
        commands.reshuffle_around(entity);
    }
}

/// Restores `entity` first when it is maximized in a strip, as the native
/// command an op matches does. `to` picks where it goes from the viewport of
/// the display that shows its strip.
fn restore_first(
    entity: Entity,
    to: impl FnOnce(IRect) -> RestoreTo,
    workspaces: &mut RemovableStrips,
    viewports: &DisplayViewports,
    config: &Config,
    commands: &mut Commands,
) {
    let Some((strip_entity, viewport)) = workspaces.iter().find_map(|item| {
        item.strip.maximized(entity)?;
        let child_of = item.child_of?;
        let (display, dock) = viewports.get(child_of.parent()).ok()?;
        Some((item.entity, display.actual_display_bounds(dock, config)))
    }) else {
        return;
    };
    if let Ok(mut item) = workspaces.get_mut(strip_entity) {
        restore_tiled(entity, &mut item.strip, to(viewport), viewport, commands);
    }
}
