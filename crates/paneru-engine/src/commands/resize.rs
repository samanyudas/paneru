use bevy::ecs::entity::Entity;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::{Commands, ParamSet, Query, Res, ResMut, Single};
use bevy::math::IRect;
use bevy::time::Time;

use super::{
    Command, Direction, Operation, PagingFocusParams, ResizeDirection, StripPositions,
    filter_window_operations, mark_manual_offset, strip_target_y,
};
use crate::config::Config;
use crate::ecs::drag::NativeResizeStart;
use crate::ecs::focus::PageHapticRequest;
use crate::ecs::layout::{
    Column, ColumnSizing, LayoutStrip, MIN_WINDOW_HEIGHT, RestoreTo, StackItem, anchored_origin,
    clamp_origin_to_viewport, effective_stack_limit, hold_minimum_heights,
};
use crate::ecs::maximize::{FloatingMaximized, MaximizeMorph, RestoredFrame, restore_tiled};
use crate::ecs::params::{ActiveDisplay, ActiveDisplayMut, WindowCtx, Windows};
use crate::ecs::{
    FocusedMarker, MinimumHeight, PendingWidthSettlement, ResizeMotion, SpawnCommandsExt,
    StepPartners, VerifyWindowSize, WidthAnchor, WidthRun,
};
use crate::events::{Event, InputEvent};
use crate::manager::{Origin, Size, Window};
use crate::util::round_px;

#[derive(bevy::ecs::resource::Resource, Default)]
pub(super) struct WidthBatchInterrupted(bool);

fn interrupts_width_run(event: &Event) -> bool {
    let layout_ops_interrupt = |ops: &[crate::types::windowset::LayoutOp]| {
        ops.iter()
            .any(|op| !matches!(op, crate::types::windowset::LayoutOp::SetWidth { .. }))
    };
    match event {
        Event::Command { command } => match command {
            Command::Window(
                Operation::Resize(_) | Operation::ResizeStep(_) | Operation::SetWidth(_),
            )
            | Command::PrintState
            | Command::Lua(_) => false,
            Command::Layout(ops) => layout_ops_interrupt(ops),
            _ => true,
        },
        Event::Apply { ops, .. } => layout_ops_interrupt(ops),
        _ => false,
    }
}

/// Ends every width run when an interrupting command arrives, or
/// when the user scrolls, swipes, drags, or resizes with the mouse.
pub(super) fn end_width_runs(
    mut messages: MessageReader<Event>,
    mut inputs: MessageReader<InputEvent>,
    runs: Query<Entity, With<WidthRun>>,
    mut interrupted: ResMut<WidthBatchInterrupted>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut command = false;
    for event in messages.read() {
        command |= interrupts_width_run(event);
    }
    let mouse_resize = config.mouse_resize_modifier();
    let mut scrolled = false;
    for InputEvent(event) in inputs.read() {
        scrolled |= match event {
            Event::Swipe { .. } | Event::Scroll { .. } | Event::MouseDragged { .. } => true,
            Event::MouseMoved { modifiers, .. } => {
                mouse_resize.is_some_and(|modifier| modifier.matches(*modifiers))
            }
            _ => false,
        };
    }
    interrupted.0 = command || scrolled;
    if !command && !scrolled {
        return;
    }
    for entity in runs {
        if let Ok(mut cmds) = commands.get_entity(entity) {
            cmds.try_remove::<WidthRun>();
        }
    }
}

/// Ends every width run when focus moves to a window.
pub(super) fn end_width_runs_on_focus(
    _trigger: On<Add<FocusedMarker>>,
    runs: Query<Entity, With<WidthRun>>,
    mut commands: Commands,
) {
    for entity in runs {
        if let Ok(mut cmds) = commands.get_entity(entity) {
            cmds.try_remove::<WidthRun>();
        }
    }
}

/// The anchor for a width change: the current run's anchor, otherwise a fresh
/// one from where the column stands.
fn width_anchor(
    run: Option<WidthAnchor>,
    frame: IRect,
    first_at_left: bool,
    last_at_right: bool,
    auto_center: bool,
) -> WidthAnchor {
    if let Some(anchor) = run {
        return anchor;
    }
    if !auto_center && first_at_left {
        WidthAnchor::Left
    } else if !auto_center && last_at_right {
        WidthAnchor::Right
    } else {
        WidthAnchor::Center(frame.center().x)
    }
}

type WidthWork<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static NativeResizeStart>,
        Has<VerifyWindowSize>,
        Has<PendingWidthSettlement>,
    ),
>;

/// Selects the next preset ratio in `direction` (ignoring non-finite or
/// non-positive entries and sorting ascending defensively). The `0.05`
/// dead-band keeps float rounding from re-selecting the preset the window is
/// already at.
fn next_preset_ratio(
    presets: &[f64],
    current_ratio: f64,
    direction: ResizeDirection,
    cycle: bool,
) -> f64 {
    let mut sorted: Vec<f64> = presets
        .iter()
        .copied()
        .filter(|r| r.is_finite() && *r > 0.0)
        .collect();
    sorted.sort_by(f64::total_cmp);
    let fallback = *sorted.first().unwrap_or(&0.5);
    let last = *sorted.last().unwrap_or(&fallback);
    match direction {
        ResizeDirection::Grow => sorted
            .iter()
            .copied()
            .find(|&r| r > current_ratio + 0.05)
            .unwrap_or(if cycle { fallback } else { last }),
        ResizeDirection::Shrink => sorted
            .iter()
            .rev()
            .copied()
            .find(|&r| r < current_ratio - 0.05)
            .unwrap_or(if cycle { last } else { fallback }),
    }
}

fn clear_native_resize_start(commands: &mut Commands, entity: Entity) {
    if let Ok(mut cmds) = commands.get_entity(entity) {
        cmds.try_remove::<NativeResizeStart>();
    }
}

fn resize_and_clear_native(commands: &mut Commands, entity: Entity, size: Size) {
    if size.x > 0 && size.y > 0 {
        clear_native_resize_start(commands, entity);
    }
    commands.resize_entity(entity, size);
}

fn restore_maximized_for_resize(
    entity: Entity,
    active_display: &mut ActiveDisplayMut,
    config: &Config,
    commands: &mut Commands,
) -> Option<RestoredFrame> {
    active_display.strip().maximized(entity)?;
    let viewport = active_display.actual_bounds(config);
    let limit = effective_stack_limit(config, viewport.height());
    let strip_entity = active_display.active_strip_entity();
    let restored = restore_tiled(
        entity,
        active_display.active_strip(),
        RestoreTo::Home { limit },
        viewport,
        commands,
    );
    if restored.is_some()
        && let Ok(mut strip_commands) = commands.get_entity(strip_entity)
    {
        strip_commands.try_insert(MaximizeMorph(entity));
    }
    restored
}

fn target_width_ratio(operation: &Operation, current_ratio: f64, config: &Config) -> Option<f64> {
    let widths = config.preset_column_widths();
    match operation {
        Operation::SetWidth(ratio) if ratio.is_finite() && *ratio > 0.0 => Some(*ratio),
        Operation::Resize(direction) => Some(next_preset_ratio(
            &widths,
            current_ratio,
            *direction,
            config.window_resize_cycle(),
        )),
        Operation::ResizeStep(direction) => {
            let step = config.window_resize_step();
            Some(step_ratio(current_ratio, *direction, step, step, 1.0))
        }
        _ => None,
    }
}

fn apply_column_width_resize(
    entity: Entity,
    (frame, display_bounds, viewport, size, next_ratio): (IRect, IRect, IRect, Size, f64),
    (restored, runs, interrupted, elapsed): (
        Option<RestoredFrame>,
        &Query<&WidthRun>,
        bool,
        std::time::Duration,
    ),
    (strip, strip_entity): (&LayoutStrip, Entity),
    ctx: &mut WindowCtx,
) {
    let column_members = strip
        .index_of(entity)
        .ok()
        .and_then(|idx| strip.get(idx).ok())
        .map(|column| column.window_iter().collect::<Vec<_>>());
    if size.x > 0
        && size.y > 0
        && let Some(members) = column_members.as_deref()
    {
        let oversized = next_ratio > 1.0;
        for &member in members {
            clear_native_resize_start(&mut ctx.commands, member);
            ctx.commands.set_oversized_width(member, oversized);
            ctx.commands.set_width_share(member, next_ratio);
        }
    } else if size.x > 0 && size.y > 0 {
        ctx.commands.set_width_share(entity, next_ratio);
    }
    let anchor = width_anchor(
        restored
            .map(|restored| restored.anchor)
            .or_else(|| runs.get(entity).ok().map(|run| run.anchor)),
        frame,
        strip.index_of(entity).ok() == Some(0) && frame.min.x == viewport.min.x,
        strip
            .last()
            .is_ok_and(|column| column.window_iter().any(|window| window == entity))
            && frame.max.x == viewport.max.x,
        ctx.config.auto_center_for(display_bounds),
    );
    let origin = anchored_origin(anchor, frame, size, viewport);
    ctx.commands.reposition_entity(entity, origin);
    if let Ok(mut cmds) = ctx.commands.get_entity(entity) {
        cmds.try_insert(PendingWidthSettlement::new(
            size.x,
            strip_entity,
            viewport,
            elapsed,
        ));
        if !interrupted {
            cmds.try_insert(WidthRun { anchor });
        }
    }

    // Resize all windows in the column so stacked siblings share the new width.
    if let Some(Column::Stack(stack)) = strip
        .index_of(entity)
        .ok()
        .and_then(|idx| strip.get(idx).ok())
    {
        for sibling in stack.iter().flat_map(StackItem::window_iter) {
            if sibling != entity
                && let Some(frame) = ctx.windows.moving_frame(sibling)
            {
                ctx.commands
                    .resize_entity(sibling, frame.size().with_x(size.x));
            }
        }
    }

    ctx.commands.resize_entity(entity, size);
    ctx.commands.reshuffle_around(entity);
    for moved in std::iter::once(strip_entity).chain(strip.window_iter()) {
        if let Ok(mut cmds) = ctx.commands.get_entity(moved) {
            cmds.try_insert(ResizeMotion);
        }
    }
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct ResizeRunEnv<'w, 's> {
    engine_work: WidthWork<'w, 's>,
    runs: Query<'w, 's, &'static WidthRun>,
    strips: StripPositions<'w, 's>,
    interrupted: Res<'w, WidthBatchInterrupted>,
    time: Res<'w, Time>,
    layout_ops_processed: MessageWriter<'w, crate::ecs::layout_ops::LayoutOpsProcessed>,
}

/// Resizes the focused window to the next or previous preset column width, or
/// by one `window_resize_step` of the display width.
pub(super) fn resize_window(
    mut messages: MessageReader<Event>,
    mut ctx: ParamSet<(WindowCtx, Query<&mut Window, Without<FloatingMaximized>>)>,
    mut run_env: ResizeRunEnv,
    mut active_display: ActiveDisplayMut,
) {
    let Some(operation) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::Resize(_) | Operation::ResizeStep(_) | Operation::SetWidth(_)
        )
    })
    .next() else {
        return;
    };

    let Some(entity) = ctx.p0().windows.focused().map(|(_, entity)| entity) else {
        return;
    };
    // A maximized window is restored first, and the change starts from the
    // width it had before.
    let restored = {
        let WindowCtx {
            config,
            mut commands,
            ..
        } = ctx.p0();
        restore_maximized_for_resize(entity, &mut active_display, &config, &mut commands)
    };
    let (native_resize, verifying, settling) = run_env.engine_work.get(entity).unwrap_or_default();
    // A write still on its way to the app counts as pending engine work: its
    // frame is the one the engine asked for, and reading the app's frame
    // would wait on the app.
    let writing = ctx
        .p1()
        .get(entity)
        .is_ok_and(|window| window.write_pending());
    let pending = ctx.p0().windows.is_resizing(entity) || verifying || settling || writing;
    let held = native_resize.and_then(|start| start.held_size(run_env.time.elapsed()));
    let native = (restored.is_none()
        && !matches!(operation, Operation::SetWidth(_))
        && !pending
        && held.is_none())
    .then(|| ctx.p1().get_mut(entity).ok()?.update_frame().ok())
    .flatten();
    let mut window_ctx = ctx.p0();
    let Some(frame) = window_ctx.windows.frame(entity) else {
        return;
    };
    // A resize during a strip animation (such as Center) keeps the center the
    // window is sliding to; a resize replacing one still running keeps the
    // center on screen because the width is also still changing.
    let settled_origin = if restored.is_some() || window_ctx.windows.is_resizing(entity) {
        frame.min
    } else if let Ok((_, Some(strip_dest))) =
        run_env.strips.get(active_display.active_strip_entity())
        && let Some(slot) = window_ctx.windows.layout_position(entity)
    {
        strip_dest.0 + slot.0
    } else {
        window_ctx
            .windows
            .moving_frame(entity)
            .map_or(frame.min, |moving| moving.min)
    };
    let frame = restored.map_or_else(
        || IRect::from_corners(settled_origin, settled_origin + frame.size()),
        |restored| IRect::from_corners(frame.min, frame.min + restored.size),
    );
    let viewport = active_display.actual_bounds(&window_ctx.config);
    // Pending resizes count, so a quick second press moves on to the next preset.
    let width = if restored.is_some() {
        frame.width()
    } else if pending {
        window_ctx
            .windows
            .moving_frame(entity)
            .unwrap_or(frame)
            .width()
    } else {
        held.or(native.map(|native| native.size()))
            .map_or(frame.width(), |size| size.x)
    };
    let current_ratio = f64::from(width) / f64::from(viewport.width());
    let Some(next_ratio) = target_width_ratio(operation, current_ratio, &window_ctx.config) else {
        return;
    };

    let new_width = round_px(next_ratio * f64::from(viewport.width()));
    let size = Size::new(new_width, frame.height());
    let display_bounds = active_display.display().bounds();
    let strip = active_display.strip();
    let strip_entity = active_display.active_strip_entity();
    apply_column_width_resize(
        entity,
        (frame, display_bounds, viewport, size, next_ratio),
        (
            restored,
            &run_env.runs,
            run_env.interrupted.0,
            run_env.time.elapsed(),
        ),
        (strip, strip_entity),
        &mut window_ctx,
    );
    if matches!(operation, Operation::SetWidth(_)) {
        run_env
            .layout_ops_processed
            .write(crate::ecs::layout_ops::LayoutOpsProcessed);
    }
}

/// One step from `ratio` in `direction`, kept between `min_ratio` and
/// `maximum`. A ratio already outside that range never moves further out of it.
fn step_ratio(
    ratio: f64,
    direction: ResizeDirection,
    step: f64,
    min_ratio: f64,
    maximum: f64,
) -> f64 {
    match direction {
        ResizeDirection::Grow => (ratio + step).min(maximum.max(ratio)),
        ResizeDirection::Shrink => (ratio - step).max(ratio.min(min_ratio)),
    }
}

/// Cycles the focused window's height through `preset_stack_heights`, or
/// changes it by one `window_resize_step` of the display height. See
/// [`stepped_heights`] for which windows absorb the difference.
///
/// Only stacks are eligible: `binpack_heights` stretches a column's lone member
/// to the full strip height, so a height written anywhere else is overwritten on
/// the next layout pass.
pub(super) fn resize_window_vertical(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    minimum_heights: Query<&MinimumHeight>,
    step_partners: Query<&StepPartners>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let Some((direction, stepped)) = filter_window_operations(&mut messages, |op| {
        matches!(
            op,
            Operation::ResizeVertical(_) | Operation::ResizeVerticalStep(_)
        )
    })
    .find_map(|op| match *op {
        Operation::ResizeVertical(direction) => Some((direction, false)),
        Operation::ResizeVerticalStep(direction) => Some((direction, true)),
        _ => None,
    }) else {
        return;
    };

    let Some((_, entity)) = windows.focused() else {
        return;
    };

    let strip = active_display.active_strip();
    if strip.is_full_height_stack(entity, &config) {
        return;
    }
    let Some(Column::Stack(items)) = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
    else {
        return;
    };
    let Some(position) = items.iter().position(|item| item.contains(entity)) else {
        return;
    };
    // Pending resizes count: holding the key down must keep advancing through
    // the presets instead of re-reading a mid-animation height.
    let Some(heights) = items
        .iter()
        .map(|item| {
            item.top()
                .and_then(|entity| windows.moving_frame(entity))
                .map(|frame| frame.height())
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };

    // A height an app is known to refuse is never asked for: the layout
    // would hold the window at its minimum while the resize kept pulling it.
    let floors = items
        .iter()
        .map(|item| {
            item.top()
                .and_then(|entity| minimum_heights.get(entity).ok())
                .map_or(MIN_WINDOW_HEIGHT, |minimum| {
                    minimum.0.max(MIN_WINDOW_HEIGHT)
                })
        })
        .collect::<Vec<_>>();
    if items.len() < 2 || heights.iter().sum::<i32>() < floors.iter().sum::<i32>() {
        return;
    }
    let room = (0..items.len())
        .filter(|index| *index != position)
        .map(|index| (heights[index] - floors[index]).max(0))
        .sum::<i32>();

    let viewport = active_display.actual_bounds(&config);
    let current_ratio = f64::from(heights[position]) / f64::from(viewport.height());
    let presets = config.preset_stack_heights();
    let next_ratio = if stepped {
        // The vertical floor is `MIN_WINDOW_HEIGHT` enforced below, so use 0.0
        // here to avoid stranding a large `window_resize_step` above it.
        step_ratio(
            current_ratio,
            direction,
            config.window_resize_step(),
            0.0,
            1.0,
        )
    } else {
        next_preset_ratio(
            &presets,
            current_ratio,
            direction,
            config.window_resize_cycle(),
        )
    };
    let new_height = round_px(next_ratio * f64::from(viewport.height()))
        .clamp(floors[position], heights[position] + room);

    // Leaving the column's total untouched is what makes the new height
    // survive `binpack_heights`, which hands the column's last item the
    // remainder.
    let new_heights = stepped_heights(&heights, &floors, position, new_height);
    apply_vertical_step_heights(
        entity,
        position,
        &items,
        (&heights, &new_heights),
        (&windows, &step_partners),
        &mut commands,
    );
}

fn apply_vertical_step_heights(
    entity: Entity,
    position: usize,
    items: &[StackItem],
    (heights, new_heights): (&[i32], &[i32]),
    (windows, step_partners): (&Windows, &Query<&StepPartners>),
    commands: &mut Commands,
) {
    // A step the window has not confirmed yet, such as while the key is held,
    // still counts: the window may refuse both at once.
    let mut partners = step_partners
        .get(entity)
        .map(|partners| partners.0.clone())
        .unwrap_or_default();
    for (index, item) in items.iter().enumerate() {
        if index != position && new_heights[index] == heights[index] {
            continue;
        }
        if index != position
            && let Some(top) = item.top()
        {
            let moved = new_heights[index] - heights[index];
            add_step_partner(&mut partners, top, moved);
            let mut back = step_partners
                .get(top)
                .map(|partners| partners.0.clone())
                .unwrap_or_default();
            add_step_partner(&mut back, entity, -moved);
            if let Ok(mut entity_commands) = commands.get_entity(top) {
                entity_commands.try_insert(StepPartners(back));
            }
        }
        for member in item.window_iter() {
            if let Some(size) = windows
                .size(member)
                .map(|size| size.with_y(new_heights[index]))
            {
                resize_and_clear_native(commands, member, size);
            }
        }
    }
    if !partners.is_empty()
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(StepPartners(partners));
    }
}

fn add_step_partner(partners: &mut Vec<(Entity, i32)>, partner: Entity, moved: i32) {
    match partners.iter_mut().find(|(entry, _)| *entry == partner) {
        Some((_, total)) => *total += moved,
        None => partners.push((partner, moved)),
    }
}

/// A stacked column's `heights` once the window at `position` takes
/// `height`. A shrink goes to the nearest window, the one below first. A grow
/// takes from the nearest windows first, each down to its floor in `floors`,
/// so a neighbour at its minimum does not stop it.
fn stepped_heights(heights: &[i32], floors: &[i32], position: usize, height: i32) -> Vec<i32> {
    let nearest = (1..heights.len())
        .flat_map(|distance| [Some(position + distance), position.checked_sub(distance)])
        .flatten()
        .filter(|index| *index < heights.len());
    let mut stepped = heights.to_vec();
    stepped[position] = height;
    let mut change = height - heights[position];
    for index in nearest {
        if change == 0 {
            break;
        }
        let given = if change < 0 {
            change
        } else {
            change.min((heights[index] - floors[index]).max(0))
        };
        stepped[index] -= given;
        change -= given;
    }
    stepped
}

/// Distributes heights equally among all windows in the currently focused stack.
pub(super) fn equalize_column(
    mut messages: MessageReader<Event>,
    current_focus: Single<(&Window, Entity), With<FocusedMarker>>,
    windows: Windows,
    active_display: ActiveDisplay,
    minimum_heights: Query<&MinimumHeight>,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Equalize))
        .next()
        .is_none()
    {
        return;
    }

    let (_, entity) = *current_focus;
    let active_strip = active_display.active_strip();
    if active_strip.is_full_height_stack(entity, &config) {
        return;
    }
    let Ok(column) = active_strip
        .index_of(entity)
        .and_then(|index| active_strip.get(index))
    else {
        return;
    };

    if let Column::Stack(stack) = column {
        let total = active_display.actual_bounds(&config).height();
        let Ok(count) = i32::try_from(stack.len()) else {
            return;
        };
        let mut heights = vec![total / count; stack.len()];
        // Windows with a known minimum keep it, and the rest share what is
        // left, so no resize asks for a height the app refuses.
        let minimums = stack
            .iter()
            .map(|item| {
                item.top()
                    .and_then(|entity| minimum_heights.get(entity).ok())
                    .map_or(0, |minimum| minimum.0)
            })
            .collect::<Vec<_>>();
        hold_minimum_heights(&mut heights, &minimums, MIN_WINDOW_HEIGHT, total);

        for (item, height) in stack.iter().zip(heights) {
            for entity in item.window_iter() {
                if let Some(size) = windows.size(entity).map(|size| size.with_y(height)) {
                    resize_and_clear_native(&mut commands, entity, size);
                }
            }
        }
    }
}

/// Makes all columns in the active strip the same width as the focused window.
pub(super) fn balance_strip(
    mut messages: MessageReader<Event>,
    sizing: ColumnSizing,
    active_display: ActiveDisplay,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Balance))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, focused_entity)) = sizing.windows.focused() else {
        return;
    };
    let strip = active_display.active_strip();
    let viewport_width = active_display.actual_bounds(&config).width();
    let allow_oversized =
        strip.maximized(focused_entity).is_none() && sizing.allows_oversized(focused_entity);
    // A maximized window counts with the width it returns to; a window mid-resize
    // counts with the width it is heading for.
    let focused_width = match strip.maximized(focused_entity) {
        Some(before) => Some(
            before
                .width()
                .of_viewport(viewport_width)
                .min(viewport_width),
        ),
        None => sizing.windows.moving_frame(focused_entity).map(|frame| {
            if allow_oversized {
                frame.width()
            } else {
                frame.width().min(viewport_width)
            }
        }),
    };
    let Some(focused_width) = focused_width else {
        return;
    };
    let share = (viewport_width > 0).then(|| f64::from(focused_width) / f64::from(viewport_width));

    for column in strip.columns() {
        if matches!(column, Column::Fullscreen(_) | Column::Maximized(_)) {
            continue;
        }

        for entity in column.window_iter() {
            if let Some(size) = sizing
                .windows
                .size(entity)
                .map(|size| size.with_x(focused_width))
            {
                resize_and_clear_native(&mut commands, entity, size);
                commands.set_oversized_width(entity, allow_oversized);
            }
            if let Some(share) = share {
                commands.set_width_share(entity, share);
            }
        }
    }

    commands.reshuffle_around(focused_entity);
}

/// Slides the strip so the focused window is fully visible, snapping to the
/// nearest edge: left-aligned when the window overflows left, right-aligned
/// when it overflows right. No resize - the window keeps its current size.
/// Bypasses the lazy-viewport check since the user explicitly asked to reveal.
pub(super) fn snap_window(
    mut messages: MessageReader<Event>,
    windows: Windows,
    active_display: ActiveDisplay,
    strips: StripPositions,
    config: Res<Config>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Snap))
        .next()
        .is_none()
    {
        return;
    }

    let Some((_, entity)) = windows.focused() else {
        return;
    };
    let Some(strip_position) =
        snap_strip_position(entity, &windows, &active_display, &strips, &config)
    else {
        return;
    };
    reposition_strip_to_snap(strip_position, &active_display, &windows, &mut commands);
}

fn snap_strip_position(
    entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    strips: &StripPositions,
    config: &Config,
) -> Option<Origin> {
    let layout_position = windows.layout_position(entity)?;
    let mut frame = windows.moving_frame(entity)?;

    let display_bounds = active_display.actual_bounds(config);

    // Clamp the frame into the display and reposition the *strip* (not the
    // window) so the layout stays consistent.
    let size = frame.size();
    frame.min = clamp_origin_to_viewport(frame.min, size, display_bounds);
    let mut strip_position = frame.min - layout_position.0;
    // Snapping is horizontal only. Keep the strip's target y so snapping a
    // shorter or vertically displaced window does not move the strip vertically.
    if let Some(target_y) = strip_target_y(active_display.active_strip_entity(), strips) {
        strip_position.y = target_y;
    }
    Some(strip_position)
}

/// A page gesture reveals a mouse-focused window that is clipped on the side
/// being swiped toward before advancing focus to the next window.
pub(super) fn reveal_clipped_page(
    direction: &Direction,
    focused_entity: Entity,
    windows: &Windows,
    active_display: &ActiveDisplay,
    paging: &mut PagingFocusParams,
    commands: &mut Commands,
) -> bool {
    if !active_display.active_strip().contains(focused_entity) {
        return false;
    }
    let Some(frame) = windows.moving_frame(focused_entity) else {
        return false;
    };
    let bounds = active_display.actual_bounds(&paging.config);
    let clipped_on_swipe_side = match direction {
        Direction::West => frame.min.x < bounds.min.x,
        Direction::East => frame.max.x > bounds.max.x,
        _ => false,
    };
    if !clipped_on_swipe_side {
        return false;
    }

    let Some(target) = snap_strip_position(
        focused_entity,
        windows,
        active_display,
        &paging.strip_positions,
        &paging.config,
    ) else {
        return false;
    };
    let Ok((position, reposition)) = paging
        .strip_positions
        .get(active_display.active_strip_entity())
    else {
        return false;
    };
    if target == reposition.map_or(position.0, |pending| pending.0) {
        return false;
    }

    reposition_strip_to_snap(target, active_display, windows, commands);
    if paging.config.swipe_gesture_haptics() {
        paging.haptics.write(PageHapticRequest);
    }
    true
}

fn reposition_strip_to_snap(
    strip_position: Origin,
    active_display: &ActiveDisplay,
    windows: &Windows,
    commands: &mut Commands,
) {
    let strip_entity = active_display.active_strip_entity();
    commands.reposition_entity(strip_entity, strip_position);
    mark_manual_offset(
        strip_entity,
        active_display.active_strip(),
        windows,
        commands,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_ratio_clamps_within_bounds_without_jumping_out_of_range_ratios() {
        let approx = |actual: f64, expected: f64| {
            assert!(
                (actual - expected).abs() < 1e-12,
                "expected {expected}, got {actual}"
            );
        };

        // Normal clamping within [min_ratio, 1.0].
        approx(step_ratio(0.9, ResizeDirection::Grow, 0.25, 0.25, 1.0), 1.0);
        approx(
            step_ratio(0.3, ResizeDirection::Shrink, 0.25, 0.25, 1.0),
            0.25,
        );

        // Already oversized (> 1.0): Grow holds steady, Shrink steps back down.
        approx(step_ratio(1.5, ResizeDirection::Grow, 0.25, 0.25, 1.0), 1.5);
        approx(
            step_ratio(1.5, ResizeDirection::Shrink, 0.25, 0.25, 1.0),
            1.25,
        );

        // Already below min_ratio: Shrink holds steady, Grow steps back up.
        approx(
            step_ratio(0.15, ResizeDirection::Shrink, 0.25, 0.25, 1.0),
            0.15,
        );
        approx(
            step_ratio(0.15, ResizeDirection::Grow, 0.25, 0.25, 1.0),
            0.4,
        );

        // Vertical floor (min_ratio = 0.0) allows shrinking below a large step.
        approx(step_ratio(0.5, ResizeDirection::Shrink, 0.5, 0.0, 1.0), 0.0);
        approx(
            step_ratio(0.75, ResizeDirection::Shrink, 0.5, 0.0, 1.0),
            0.25,
        );
    }
}
