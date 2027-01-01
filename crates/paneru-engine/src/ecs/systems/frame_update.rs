use std::cell::OnceCell;
use std::task::Poll;
use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Mut};
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Has, Or, With, Without};
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use bevy::time::Time;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{Level, debug, instrument};

use crate::config::Config;
use crate::ecs::conflict::{WindowConflictGuard, write_conflict_exit};
use crate::ecs::display::DisplayReconcileState;
use crate::ecs::drag::{DragState, NativeFrame, NativeResizeStart, TilingRestore, tiled_in};
use crate::ecs::layout::{Column, ColumnWidthSource, LayoutStrip, RestoreTo, overlap_area};
use crate::ecs::maximize::{FloatingMaximized, FrameHold, MaximizeRefused};
use crate::ecs::native_membership::{NativeMembership, NativeScope, stranded};
use crate::ecs::refusal::{MemberSizing, RefusalAccess, RefusalBatch, RefusalContext};
use crate::ecs::shared_edge::Slide;
use crate::ecs::state::SaveSession;
use crate::ecs::workspace::parking::is_near;
use crate::ecs::{
    Bounds, DockPosition, MaximumHeight, MinimumHeight, Position, PresentedOrigin,
    RepositionMarker, ResizeMarker, Scrolling, SelectedVirtualMarker, SpawnCommandsExt, Unmanaged,
    VerifyWindowPosition, VerifyWindowSize, WidthLimits,
};
use crate::events::Event;
use crate::manager::{Display, Origin, Window, WindowManager};
use crate::platform::WorkspaceId;

type NativeFrameWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static Unmanaged>,
        Option<&'static ResizeMarker>,
        Has<VerifyWindowSize>,
        Has<RepositionMarker>,
        (
            Option<&'static MinimumHeight>,
            Option<&'static MaximumHeight>,
            Option<&'static WidthLimits>,
            Option<&'static MaximizeRefused>,
            Has<crate::ecs::OversizedWidth>,
        ),
    ),
    (
        Without<LayoutStrip>,
        Without<FloatingMaximized>,
        Without<FrameHold>,
    ),
>;

/// A move or resize notification whose frame is not read yet. It arrived
/// while the engine's own write to the window was still on its way, and
/// reading the frame then would see the frame the window is leaving, so it
/// is read once the write has landed. Or its read is asked of the app's
/// writer, and waits for the app's answer. The app may have changed the
/// window since, and dropping the notification would lose that change.
#[derive(Clone, Copy, Component, Debug, Default, PartialEq, Eq)]
pub struct DeferredFrameRead {
    moved: bool,
    resized: bool,
    /// The read is asked, so the engine runs frames until the app answers.
    pub asked: bool,
}

/// Windows whose frame is read again without a fresh notification: a native
/// resize or tile restore in progress, or a notification deferred until the
/// engine's own write landed.
type FrameRechecks<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Has<NativeResizeStart>,
        Option<&'static DeferredFrameRead>,
    ),
    Or<(With<NativeResizeStart>, With<DeferredFrameRead>)>,
>;

/// How many times the engine writes a tiled window's place back after its
/// app moved it, before it lets the app keep the place it chose. An app that
/// moves the window again after each write would otherwise fight the engine
/// without end.
const FOREIGN_MOVE_ANSWERS: u8 = 3;
/// How long after the last such move the answers start again. A person who
/// runs a window-snapping app's Move Left again a few seconds later gets an
/// answer each time.
const FOREIGN_MOVE_FIGHT: Duration = Duration::from_secs(1);

/// The engine's recent answers to an app moving a tiled window off `slot`,
/// and when the app last did.
#[derive(Component)]
pub struct ForeignMoveAnswers {
    slot: Origin,
    last: Duration,
    count: u8,
}

/// Whether the engine writes `slot` back once more after an app moved the
/// window off it at `now`, and records that answer.
fn answer_foreign_move(
    answers: &mut Query<&mut ForeignMoveAnswers>,
    commands: &mut Commands,
    entity: Entity,
    slot: Origin,
    now: Duration,
) -> bool {
    let fresh = ForeignMoveAnswers {
        slot,
        last: now,
        count: 1,
    };
    match answers.get_mut(entity) {
        Ok(mut answered)
            if answered.slot == slot && now.saturating_sub(answered.last) < FOREIGN_MOVE_FIGHT =>
        {
            answered.last = now;
            if answered.count >= FOREIGN_MOVE_ANSWERS {
                return false;
            }
            answered.count += 1;
        }
        Ok(mut answered) => *answered = fresh,
        Err(_) => {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(fresh);
            }
        }
    }
    true
}

type NativeWorkspaces<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        (Option<&'static ChildOf>, Has<SelectedVirtualMarker>),
    ),
>;

#[derive(SystemParam)]
pub struct FrameUpdateEnv<'w, 's> {
    tiling: TilingRestore<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    drag: Res<'w, DragState>,
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    config: Res<'w, Config>,
    display_reconcile: Res<'w, DisplayReconcileState>,
    native: ResMut<'w, NativeMembership>,
    answers: Query<'w, 's, &'static mut ForeignMoveAnswers>,
    presented: Query<'w, 's, (&'static PresentedOrigin, Has<Slide>)>,
    conflict: Option<ResMut<'w, WindowConflictGuard>>,
    exit: MessageWriter<'w, AppExit>,
    time: Res<'w, Time>,
}

#[derive(Clone, Copy)]
struct FrameChange {
    moved: bool,
    resized: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowPlacement {
    Tiled,
    Floating,
    Other,
}

#[derive(Clone, Copy)]
struct FrameObservation {
    entity: Entity,
    new_frame: IRect,
    change: FrameChange,
    placement: WindowPlacement,
    engine: bool,
    repositioning: bool,
    strip_space: Option<WorkspaceId>,
    /// The window is on a desktop that is hidden.
    parked: bool,
}

#[instrument(level = Level::TRACE, skip_all)]
pub fn window_frame_update(
    mut messages: MessageReader<Event>,
    mut windows: NativeFrameWindows,
    mut workspaces: NativeWorkspaces,
    rechecks: FrameRechecks,
    swipes: Query<&Scrolling>,
    mut env: FrameUpdateEnv,
    mut commands: Commands,
) {
    if env
        .conflict
        .as_deref()
        .is_some_and(WindowConflictGuard::is_tripped)
    {
        return;
    }
    let swiping = swipes.iter().any(|scrolling| scrolling.is_user_swiping);
    let (notified, fresh) =
        collect_notified_windows(swiping, &mut messages, &windows, &rechecks, &mut env.native);

    let mut refusals = RefusalBatch::default();
    // Asked of the window server at most once for all windows.
    let locked = OnceCell::new();
    for (entity, moved, resized) in notified {
        if env
            .conflict
            .as_deref()
            .is_some_and(WindowConflictGuard::is_tripped)
        {
            break;
        }
        process_notified_window(
            entity,
            FrameChange { moved, resized },
            swiping,
            (&fresh, &locked),
            (&mut windows, &mut workspaces, &rechecks, &mut refusals),
            &mut env,
            &mut commands,
        );
    }
}

fn collect_notified_windows(
    swiping: bool,
    messages: &mut MessageReader<Event>,
    windows: &NativeFrameWindows,
    rechecks: &FrameRechecks,
    native: &mut NativeMembership,
) -> (Vec<(Entity, bool, bool)>, Vec<Entity>) {
    let mut notified = if swiping {
        Vec::new()
    } else {
        notified_windows(messages, windows)
    };
    // Windows whose app reported a change this frame: a read asked before
    // then may have been answered before the change.
    let fresh: Vec<Entity> = notified.iter().map(|(entity, ..)| *entity).collect();
    for (entity, moved, _) in &notified {
        if *moved {
            native.moved(*entity);
        }
    }
    for (entity, _, deferred) in rechecks {
        let read = deferred.copied().unwrap_or_default();
        match notified
            .iter_mut()
            .find(|(notified, ..)| *notified == entity)
        {
            Some((_, moved, resized)) => {
                *moved |= read.moved;
                *resized |= read.resized;
            }
            None => notified.push((entity, read.moved, read.resized)),
        }
    }
    (notified, fresh)
}

fn recheck_state(
    entity: Entity,
    (tiled, in_strip): (bool, bool),
    unmanaged: Option<&Unmanaged>,
    change: FrameChange,
    rechecks: &FrameRechecks,
    commands: &mut Commands,
) -> (FrameChange, bool, bool) {
    let (native_resize, deferred, asked) =
        rechecks
            .get(entity)
            .map_or((false, false, false), |(_, native, deferred)| {
                (
                    native,
                    deferred.is_some(),
                    deferred.is_some_and(|read| read.asked),
                )
            });
    // A tiled window whose Space just went away is in no strip until macOS
    // says where it is now. It keeps its resize. A window of a hidden desktop
    // does not: it left the slot that the resize would put it back in.
    if !tiled
        && (in_strip || unmanaged.is_some())
        && native_resize
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_remove::<NativeResizeStart>();
    }
    // A resize in progress when the window hid is read once it shows.
    let hidden = matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden));
    let change = FrameChange {
        resized: change.resized || (hidden && native_resize),
        ..change
    };
    (change, deferred, asked)
}

fn drop_deferred_read(entity: Entity, rechecks: &FrameRechecks, commands: &mut Commands) {
    if rechecks
        .get(entity)
        .is_ok_and(|(_, _, deferred)| deferred.is_some())
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_remove::<DeferredFrameRead>();
    }
}

fn placement_of(tiled: bool, unmanaged: Option<&Unmanaged>) -> WindowPlacement {
    if tiled {
        WindowPlacement::Tiled
    } else if matches!(unmanaged, Some(Unmanaged::Floating)) {
        WindowPlacement::Floating
    } else {
        WindowPlacement::Other
    }
}

fn process_notified_window(
    entity: Entity,
    change: FrameChange,
    swiping: bool,
    (fresh, locked): (&[Entity], &OnceCell<bool>),
    (windows, workspaces, rechecks, refusals): (
        &mut NativeFrameWindows,
        &mut NativeWorkspaces,
        &FrameRechecks,
        &mut RefusalBatch,
    ),
    env: &mut FrameUpdateEnv,
    commands: &mut Commands,
) {
    let Ok((_, mut window, position, bounds, unmanaged, resize, verifying, repositioning, _)) =
        windows.get_mut(entity)
    else {
        drop_deferred_read(entity, rechecks, commands);
        return;
    };
    let strip = workspaces
        .iter()
        .find(|(_, strip, _, _)| strip.contains(entity));
    let strip_space = strip.map(|(_, strip, _, _)| strip.id());
    let parked = strip.is_some_and(|(.., (_, shown))| !shown);
    let tiled =
        unmanaged.is_none() && strip.is_some_and(|(_, strip, _, _)| tiled_in(strip, entity));
    let hidden = matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden));
    let placement = placement_of(tiled, unmanaged);
    let (change, deferred, asked) = recheck_state(
        entity,
        (tiled && !parked, strip.is_some()),
        unmanaged,
        change,
        rechecks,
        commands,
    );
    if swiping
        || !(change.moved
            || change.resized
            || asked
            || (tiled && env.tiling.due(entity, strip.map(|(_, strip, _, _)| strip))))
    {
        return;
    }
    // The engine's own write is still on its way, a display change is
    // still settling before `reconcile_displays` reads the new bounds, the
    // screen is locked and no app answers a read, or the window is hidden or
    // minimized and gets its place back when it shows.
    // A notification waits in `DeferredFrameRead` instead of being dropped
    // or evaluated against stale pre-reconcile display geometry.
    let unreadable = hidden || *locked.get_or_init(|| env.window_manager.screen_locked());
    if unreadable
        || window.write_pending()
        || (tiled && env.display_reconcile.is_settling() && !env.tiling.user_resizes(entity))
    {
        defer_frame_read(entity, change, unreadable, rechecks, commands);
        return;
    }
    let queued_resize = refusals.queued_resize(entity);
    let Some(new_frame) = poll_window_frame(
        entity,
        change,
        (
            tiled,
            deferred,
            fresh.contains(&entity),
            queued_resize.is_some(),
        ),
        &mut window,
        &env.tiling,
        commands,
    ) else {
        return;
    };
    if check_window_conflict(
        entity,
        window.id(),
        new_frame,
        window.margins(),
        tiled && !parked && !swiping && !repositioning && resize.is_none(),
        workspaces,
        env,
    ) {
        return;
    }
    let engine = resize.is_some() || verifying || queued_resize.is_some();
    let managed = IRect::from_corners(position.0, position.0 + bounds.0);
    let outcome = if !tiled || parked {
        NativeFrame::Ordinary
    } else if queued_resize.is_some() {
        env.tiling.observe_superseded_refusal(
            entity,
            new_frame,
            managed,
            window.margins(),
            commands,
        )
    } else {
        env.tiling.observe(
            entity,
            new_frame,
            managed,
            strip.map(|(_, strip, position, _)| (strip, position.0.x)),
            window.margins(),
            commands,
        )
    };

    let obs = FrameObservation {
        entity,
        new_frame,
        change,
        placement,
        engine,
        repositioning,
        strip_space,
        parked,
    };
    apply_frame_outcome(outcome, obs, (windows, workspaces, refusals), env, commands);
}

/// Keeps a notification for later. While the window is `unreadable`, a read
/// already asked for nothing but a tile restore ends, because an open question
/// keeps the engine running frames.
fn defer_frame_read(
    entity: Entity,
    change: FrameChange,
    unreadable: bool,
    rechecks: &FrameRechecks,
    commands: &mut Commands,
) {
    if !change.moved && !change.resized {
        if unreadable {
            drop_deferred_read(entity, rechecks, commands);
        }
        return;
    }
    let read = DeferredFrameRead {
        moved: change.moved,
        resized: change.resized,
        asked: false,
    };
    let kept = rechecks
        .get(entity)
        .is_ok_and(|(_, _, deferred)| deferred == Some(&read));
    if !kept && let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(read);
    }
}

fn check_window_conflict(
    entity: Entity,
    window_id: crate::platform::WinID,
    new_frame: IRect,
    margins: crate::manager::Margins,
    eligible: bool,
    workspaces: &NativeWorkspaces,
    env: &mut FrameUpdateEnv,
) -> bool {
    let user_interacting = *env.drag != DragState::Idle
        || env.window_manager.left_button_down()
        || env.tiling.user_resizes(entity);
    if user_interacting {
        if let Some(ref mut conflict) = env.conflict {
            conflict.clear_write(entity);
        }
        return false;
    }
    let macos_tile_hold = env.tiling.is_macos_tile_hold(entity, new_frame, margins);
    if eligible
        && !env.display_reconcile.is_settling()
        && let Some(ref mut conflict) = env.conflict
        && conflict.observe_frame_with_context(
            entity,
            window_id,
            new_frame,
            env.time.elapsed(),
            macos_tile_hold,
        )
    {
        // The exit still has to bring the windows of hidden desktops back, and
        // an abort is final.
        if workspaces
            .iter()
            .all(|(_, strip, _, (_, shown))| shown || strip.is_empty())
        {
            env.window_manager.abort_window_writes(Duration::ZERO);
        }
        write_conflict_exit(&mut env.exit);
        return true;
    }
    false
}

fn poll_window_frame(
    entity: Entity,
    change: FrameChange,
    (tiled, deferred, is_fresh, has_queued_resize): (bool, bool, bool, bool),
    window: &mut Window,
    tiling: &TilingRestore,
    commands: &mut Commands,
) -> Option<IRect> {
    // A busy app can leave the read unanswered for the whole
    // Accessibility timeout, so the app's writer asks it, and the frame
    // after it answers reads the answer.
    match window.poll_frame(is_fresh) {
        Poll::Pending => {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(DeferredFrameRead {
                    moved: change.moved,
                    resized: change.resized,
                    asked: true,
                });
            }
            None
        }
        Poll::Ready(read) => {
            if deferred && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<DeferredFrameRead>();
            }
            if let Ok(new_frame) = read {
                Some(new_frame)
            } else {
                if tiled && !has_queued_resize {
                    tiling.retry(entity, commands);
                }
                None
            }
        }
    }
}

fn apply_frame_outcome(
    outcome: NativeFrame,
    obs: FrameObservation,
    (windows, workspaces, refusals): (
        &mut NativeFrameWindows,
        &mut NativeWorkspaces,
        &mut RefusalBatch,
    ),
    env: &mut FrameUpdateEnv,
    commands: &mut Commands,
) {
    // While the engine sets the size, a new size is not the app's to keep, so
    // only the move is left to answer.
    let only_moved = matches!(outcome, NativeFrame::Moved) || obs.engine;
    let adopts_move = match outcome {
        NativeFrame::Deferred => false,
        NativeFrame::Restored(strip_x) => {
            if let Some(x) = strip_x
                && let Some((_, _, mut strip_position, _)) = workspaces
                    .iter_mut()
                    .find(|(_, strip, _, _)| strip.contains(obs.entity))
            {
                strip_position.0.x = x;
            }
            false
        }
        NativeFrame::Refused(expected_size) => {
            let mut access = NativeFrameRefusal {
                windows,
                workspaces,
            };
            refusals.reconcile(
                &mut access,
                RefusalContext::from_native_frame(obs.entity, expected_size, obs.new_frame),
                commands,
            );
            false
        }
        NativeFrame::KeptRefusal => {
            keep_refused_height(obs.entity, obs.new_frame, windows, commands);
            false
        }
        NativeFrame::Settled => {
            adopt_native_size(
                (obs.entity, obs.new_frame, false),
                windows,
                workspaces,
                &env.displays,
                &env.config,
                commands,
            );
            !obs.repositioning
        }
        NativeFrame::Ordinary => {
            // macOS can report a floating window's zoom as a move an
            // update before the resize. The new `Position` with the old
            // `Bounds` would write the old size back.
            if (obs.change.resized || obs.placement == WindowPlacement::Floating) && !obs.engine {
                let user_resizes = env.tiling.user_resizes(obs.entity);
                // The user's edge resize of a maximized window ends
                // maximize, and the window keeps the width it was given.
                if user_resizes
                    && let Some((_, mut strip, _, _)) = workspaces
                        .iter_mut()
                        .find(|(_, strip, _, _)| strip.maximized(obs.entity).is_some())
                {
                    strip.unmaximize(obs.entity, RestoreTo::Here);
                    commands.write_message(SaveSession);
                }
                adopt_native_size(
                    (obs.entity, obs.new_frame, user_resizes),
                    windows,
                    workspaces,
                    &env.displays,
                    &env.config,
                    commands,
                );
            }
            // Our own move, echoed back: `animate_entities` lerps from the
            // current `Position`, so overwriting it with the echoed frame
            // mid-animation restarts each step from behind, and the two
            // chase each other.
            // A left-corner resize of a floating window moves its origin,
            // and its app can report only the resize. The new `Bounds`
            // writes the frame back, so a stale `Position` would undo
            // the move.
            (obs.change.moved || obs.placement != WindowPlacement::Tiled) && !obs.repositioning
        }
        NativeFrame::Moved => obs.change.moved && !obs.repositioning,
    };

    if adopts_move && obs.parked {
        park_again(obs, windows, env, commands);
    } else if adopts_move {
        adopt_window_move(obs, only_moved, windows, env, commands);
    }
}

/// The display that shows most of `frame`. macOS has a window on that one,
/// even when the window's middle is off every display.
fn showing_most_of(
    frame: IRect,
    displays: &Query<(&Display, Option<&DockPosition>)>,
) -> Option<CGDirectDisplayID> {
    displays
        .iter()
        .map(|(display, _)| (display.id(), overlap_area(display.bounds(), frame)))
        .filter(|(_, area)| *area > 0)
        .max_by_key(|(_, area)| *area)
        .map(|(id, _)| id)
}

/// Puts the window of a hidden desktop back in the corner when its app showed
/// it. macOS can hold it a little higher there, which is no reason to write.
fn park_again(
    obs: FrameObservation,
    windows: &mut NativeFrameWindows,
    env: &mut FrameUpdateEnv,
    commands: &mut Commands,
) {
    let Ok((_, mut window, position, ..)) = windows.get_mut(obs.entity) else {
        return;
    };
    if !is_near(obs.new_frame.min, position.0)
        && *env.drag == DragState::Idle
        && !env.window_manager.left_button_down()
        && answer_foreign_move(
            &mut env.answers,
            commands,
            obs.entity,
            position.0,
            env.time.elapsed(),
        )
    {
        window.reposition(position.0);
    }
}

fn adopt_window_move(
    obs: FrameObservation,
    only_moved: bool,
    windows: &mut NativeFrameWindows,
    env: &mut FrameUpdateEnv,
    commands: &mut Commands,
) {
    let Ok((_, mut window, mut position, ..)) = windows.get_mut(obs.entity) else {
        return;
    };
    if position.0 == obs.new_frame.min {
        return;
    }

    let placed = IRect::from_corners(position.0, position.0 + obs.new_frame.size());
    // The arrangement as it is now. The engine reads a display change
    // only once it settles, and macOS carries windows with their
    // display before that.
    let stranding = || {
        let bounds: Vec<_> = env
            .window_manager
            .present_displays()
            .into_iter()
            .map(|(display, _)| display.bounds())
            .collect();
        stranded(obs.new_frame, bounds.iter().copied()) && !stranded(placed, bounds)
    };
    let display_of = |frame: IRect| {
        env.displays
            .iter()
            .find(|(display, _)| display.bounds().contains(frame.center()))
            .map(|(display, _)| display.id())
    };
    // Whether the engine has read the arrangement macOS has now. While
    // a display moves, macOS carries its windows before the engine
    // reads the new bounds, and a carried window can stay inside the
    // old bounds.
    let arrangement_read = || {
        let mut present: Vec<_> = env
            .window_manager
            .present_displays()
            .into_iter()
            .map(|(display, _)| {
                (
                    display.id(),
                    display.physical_bounds(),
                    display.backing_scale().to_bits(),
                )
            })
            .collect();
        let mut known: Vec<_> = env
            .displays
            .iter()
            .map(|(display, _)| {
                (
                    display.id(),
                    display.physical_bounds(),
                    display.backing_scale().to_bits(),
                )
            })
            .collect();
        present.sort_by_key(|(id, _, _)| *id);
        known.sort_by_key(|(id, _, _)| *id);
        present == known
    };
    // Whether the window's strip is the Space its display shows. macOS
    // files a window that the engine moves into the Space its display
    // shows, so a window in a hidden Space gets no write.
    let shown = |display| {
        obs.strip_space.is_some()
            && env.window_manager.active_display_space(display).ok() == obs.strip_space
    };
    // An app moved its tiled window on the same display without a
    // resize, as a window-snapping app's Move Left does. The window
    // keeps its place in the strip, so it goes back to its column. A
    // window the left button holds, even from outside its title bar,
    // goes where the pointer takes it, and a window that macOS carries
    // to another display, or off every display, is handled below.
    let slot = env.presented.get(obs.entity).ok();
    // Where an answer writes the window: its slot, unless a slide
    // across a shared edge owns `Position`.
    let target = match slot {
        Some((origin, false)) => origin.0,
        _ => position.0,
    };
    let home = IRect::from_corners(target, target + obs.new_frame.size());
    let displaced = || {
        only_moved
            && !env.drag.holds_window()
            && !env.window_manager.left_button_down()
            && showing_most_of(obs.new_frame, &env.displays).is_some_and(|to| {
                display_of(placed) == Some(to) && display_of(home) == Some(to) && shown(to)
            })
            && arrangement_read()
    };
    if obs.placement == WindowPlacement::Tiled && *env.drag == DragState::Idle && stranding() {
        // An app moved its tiled window off every display, as System
        // Settings does after you rearrange the displays in it. A
        // window a person holds goes where the pointer takes it.
        if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
            entity_commands.try_insert(VerifyWindowPosition::default());
        }
    } else if obs.placement == WindowPlacement::Tiled
        && displaced()
        && answer_foreign_move(
            &mut env.answers,
            commands,
            obs.entity,
            // The slot the layout placed the window in. `Position`
            // holds the app's origin once the engine stops answering,
            // and must not start the count again.
            slot.map_or(position.0, |(origin, _)| origin.0),
            env.time.elapsed(),
        )
    {
        // Back to the slot, even after the engine let an app keep
        // another place.
        position.0 = target;
        // A check already under way keeps its remaining writes
        // instead of starting over.
        if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
            entity_commands.try_insert_if_new(VerifyWindowPosition::default());
        }
    } else {
        // macOS reports a window's new Space before its new frame, as
        // a Mission Control drop onto another display does. Native
        // membership refused that report while the frame was still on
        // the old display, and no second report comes, so the frame
        // that arrives on the other display must reopen it.
        if *env.drag == DragState::Idle
            && display_of(obs.new_frame).is_some_and(|to| display_of(placed) != Some(to))
        {
            env.native.request(NativeScope::EverySpace);
        }
        window.adopt_origin();
        position.0 = obs.new_frame.min;
    }
}

fn notified_windows(
    messages: &mut MessageReader<Event>,
    windows: &NativeFrameWindows,
) -> Vec<(Entity, bool, bool)> {
    let mut notified: Vec<(Entity, bool, bool)> = Vec::new();
    for event in messages.read() {
        let found = match event {
            Event::WindowMoved { window_id } | Event::WindowResized { window_id } => windows
                .iter()
                .find(|(_, window, ..)| window.id() == *window_id),
            Event::WindowChangedUnnamed { element, .. } => windows
                .iter()
                .find(|(_, window, ..)| window.element().is_some_and(|own| own == *element)),
            _ => continue,
        };
        let moved = match event {
            Event::WindowMoved { .. } => true,
            Event::WindowChangedUnnamed { resized, .. } => !resized,
            _ => false,
        };
        let Some((entity, ..)) = found else {
            if matches!(event, Event::WindowChangedUnnamed { .. }) {
                debug!("no managed window has the element of an unnamed change");
            }
            continue;
        };
        match notified
            .iter_mut()
            .find(|(notified, ..)| *notified == entity)
        {
            Some((_, was_moved, was_resized)) => {
                *was_moved |= moved;
                *was_resized |= !moved;
            }
            None => notified.push((entity, moved, !moved)),
        }
    }
    notified
}

/// Dragging an edge is a deliberate width change. Other resizes of the window,
/// an app's own among them, don't replace the column's share.
fn record_user_edge_resize_share(
    (entity, new_width, should_record): (Entity, i32, bool),
    strip: &LayoutStrip,
    strip_child: Option<&ChildOf>,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) {
    if !should_record {
        return;
    }
    let Some((display, dock)) = strip_child.and_then(|child| displays.get(child.parent()).ok())
    else {
        return;
    };
    let viewport = display.actual_display_bounds(dock, config).width();
    if viewport > 0 {
        let share = f64::from(new_width) / f64::from(viewport);
        for member in strip.column_members(entity) {
            commands.set_width_share(member, share);
        }
    }
}

fn adopt_native_size(
    (entity, new_frame, user_resizes): (Entity, IRect, bool),
    windows: &mut NativeFrameWindows,
    workspaces: &mut NativeWorkspaces,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) {
    let tabbed = workspaces
        .iter()
        .find(|(_, strip, _, _)| strip.contains(entity))
        .is_some_and(|(_, strip, _, _)| strip.tabbed(entity));

    let (old_frame, width_changed, limits_cleared, active_entity_max) = {
        let Ok((
            _,
            mut window,
            position,
            mut bounds,
            ..,
            (minimum_height, maximum_height, width_limits, maximize_refused, _),
        )) = windows.get_mut(entity)
        else {
            return;
        };

        let limits_cleared = width_limits.is_some_and(|limits| {
            limits.min.is_some_and(|min| new_frame.width() < min)
                || limits.max.is_some_and(|max| new_frame.width() > max)
        });
        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        let width_changed = old_frame.width() != new_frame.width();
        let size_changed = old_frame.size() != new_frame.size();
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            if minimum_height.is_some_and(|minimum| new_frame.height() < minimum.0) {
                entity_commands.try_remove::<MinimumHeight>();
            }
            if maximum_height.is_some_and(|maximum| new_frame.height() > maximum.0) {
                entity_commands.try_remove::<MaximumHeight>();
            }
            if limits_cleared {
                entity_commands.try_remove::<WidthLimits>();
            }
            if maximize_refused.is_some_and(|refused| refused.cleared_by(new_frame.width())) {
                entity_commands.try_remove::<MaximizeRefused>();
            }
            if width_changed {
                commands.set_oversized_width(entity, false);
            }
        }
        if size_changed {
            window.adopt_size();
            if tabbed {
                bounds.bypass_change_detection().0 = new_frame.size();
            } else {
                bounds.0 = new_frame.size();
            }
        }
        let active_entity_max = (!limits_cleared)
            .then(|| width_limits.and_then(|limits| limits.max))
            .flatten();
        (old_frame, width_changed, limits_cleared, active_entity_max)
    };

    // If the window was resized, shift LayoutStrip slightly to avoid moving right corner.
    let Some((_, strip, mut strip_position, (strip_child, shown))) = workspaces
        .iter_mut()
        .find(|(_, strip, _, _)| strip.contains(entity))
    else {
        // Floating window, don't nudge the strip.
        return;
    };
    record_user_edge_resize_share(
        (entity, new_frame.width(), width_changed && user_resizes),
        &strip,
        strip_child,
        displays,
        config,
        commands,
    );
    if tabbed {
        if width_changed && let Some(group) = strip.tab_group(entity) {
            for member in group {
                commands.set_oversized_width(member, false);
            }
        }
        // Native tabs share a single layout slot. Keep the strip anchored
        // and let the tab sync/layout systems propagate the new size.
        return;
    }

    if shown && old_frame.min.x != new_frame.min.x && width_changed {
        let viewport_width = strip_child
            .and_then(|child| displays.get(child.parent()).ok())
            .map_or(0, |(d, dock)| d.actual_display_bounds(dock, config).width());
        let effective_width = adopted_row_width(
            entity,
            &strip,
            windows,
            viewport_width,
            new_frame.width(),
            limits_cleared,
            active_entity_max,
        );
        // Search marke: reposition_entity - Updating position directly to reduce jitter.
        strip_position.0.x += old_frame.width() - effective_width;
    }

    // When the user drags the top edge of a stacked window, we adjust the window above to
    // accomodate.
    let diff = old_frame.min.y - new_frame.min.y;
    if diff.abs() > 0
        && !strip.is_full_height_stack(entity, config)
        && let Some(above_entity) = strip.above(entity)
        && let Ok((_, _, _, mut above_bounds, ..)) = windows.get_mut(above_entity)
        && above_bounds.0.y - diff > 200
    {
        above_bounds.0.y -= diff;
    }
}

/// The width layout will render `entity` at after `adopt_native_size` adopts a
/// native width change, using the same column sizing rules as layout so a
/// left-edge resize keeps the right edge anchored.
fn adopted_row_width(
    entity: Entity,
    strip: &LayoutStrip,
    windows: &NativeFrameWindows,
    viewport_width: i32,
    new_width: i32,
    limits_cleared: bool,
    active_entity_max: Option<i32>,
) -> i32 {
    struct AdoptedWidthView<'a, 'w, 's> {
        entity: Entity,
        windows: &'a NativeFrameWindows<'w, 's>,
        limits_cleared: bool,
    }

    impl ColumnWidthSource for AdoptedWidthView<'_, '_, '_> {
        fn window_frame(&self, member: Entity) -> Option<IRect> {
            self.windows
                .get(member)
                .ok()
                .map(|(_, _, pos, bounds, _, resize, ..)| {
                    let size = resize.map_or(bounds.0, |r| bounds.0.with_x(r.0.x));
                    IRect::from_corners(pos.0, pos.0 + size)
                })
        }

        fn width_limits(&self, member: Entity) -> WidthLimits {
            if member == self.entity && self.limits_cleared {
                WidthLimits::default()
            } else {
                self.windows
                    .get(member)
                    .ok()
                    .and_then(|(.., (_, _, limits, _, _))| limits.copied())
                    .unwrap_or_default()
            }
        }

        fn allow_oversized(&self, member: Entity) -> bool {
            member != self.entity
                && self
                    .windows
                    .get(member)
                    .is_ok_and(|(.., (_, _, _, _, oversized))| oversized)
        }
    }

    let view = AdoptedWidthView {
        entity,
        windows,
        limits_cleared,
    };
    let column_width = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
        .and_then(|column| column.effective_width_with(viewport_width, &view));
    column_width.map_or_else(
        || {
            if viewport_width > 0 {
                new_width.min(viewport_width)
            } else {
                new_width
            }
        },
        |col_w| active_entity_max.map_or(col_w, |max| col_w.min(max)),
    )
}

fn keep_refused_height(
    entity: Entity,
    new_frame: IRect,
    windows: &mut NativeFrameWindows,
    commands: &mut Commands,
) {
    let Ok((_, _, position, mut bounds, ..)) = windows.get_mut(entity) else {
        return;
    };
    if bounds.is_changed() {
        return;
    }
    if position.0 == new_frame.min && bounds.0.x == new_frame.width() {
        bounds.bypass_change_detection().0.y = new_frame.height();
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<NativeResizeStart>();
    }
}

struct NativeFrameRefusal<'a, 'w1, 's1, 'w2, 's2> {
    windows: &'a mut NativeFrameWindows<'w1, 's1>,
    workspaces: &'a NativeWorkspaces<'w2, 's2>,
}

impl RefusalAccess for NativeFrameRefusal<'_, '_, '_, '_, '_> {
    fn column_of(&self, entity: Entity) -> Option<Column> {
        self.workspaces.iter().find_map(|(_, strip, _, _)| {
            strip
                .index_of(entity)
                .ok()
                .and_then(|index| strip.get(index).ok().cloned())
        })
    }

    fn member_sizing(&self, entity: Entity) -> Option<MemberSizing> {
        self.windows.get(entity).ok().map(
            |(_, _, pos, bounds, _, resize, .., (_, _, limits, _, _))| MemberSizing {
                origin: pos.0,
                bounds: bounds.0,
                resize: resize.map(|resize| resize.0),
                limits: limits.copied(),
            },
        )
    }

    fn with_window_mut<R>(
        &mut self,
        entity: Entity,
        f: impl FnOnce(&Window, Option<&mut Mut<Position>>, &mut Mut<Bounds>, bool) -> R,
    ) -> Option<R> {
        let (_, window, mut position, mut bounds, _, resize, ..) =
            self.windows.get_mut(entity).ok()?;
        let has_resize = resize.is_some();
        Some(f(&window, Some(&mut position), &mut bounds, has_resize))
    }
}
