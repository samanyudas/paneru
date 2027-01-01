use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::time::{Duration, Instant};

use bevy::app::AppExit;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::Has;
use bevy::ecs::system::{NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::math::IRect;
use tracing::{info, warn};

use crate::ecs::drag::DragOverlayHandle;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::overview::{Motion, Overview, OverviewScreenHandle};
use crate::ecs::pacing::ShownFrames;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::workspace::parking::{Parked, is_in_sight, is_near};
use crate::ecs::{
    LayoutPosition, OpenedHidden, Position, PreLaunchFrame, PreviousManagedStrip, Unmanaged,
};
use crate::manager::{Display, WINDOW_CONFLICT_EXIT_CODE, Window, WindowManager};
use crate::overlay::OverlayManager;
use crate::platform::{Pid, PlatformCallbacks, WinID};

type ExitWindow = (
    Entity,
    &'static mut Window,
    Option<&'static Unmanaged>,
    Option<&'static PreLaunchFrame>,
    Has<OpenedHidden>,
    Option<&'static LayoutPosition>,
    Option<&'static PreviousManagedStrip>,
    Has<Parked>,
    Option<&'static Position>,
);

type ExitStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static PreviousStripPosition>,
    ),
>;

/// Where the windows belong, and where they are.
#[derive(SystemParam)]
pub struct ExitDesk<'w, 's> {
    strips: ExitStrips<'w, 's>,
    displays: Query<'w, 's, &'static Display>,
    shown_frames: Option<Res<'w, ShownFrames>>,
}

impl ExitDesk<'_, '_> {
    /// The windows that are out of sight because Miri put them in the corner. One
    /// that came back into view can keep its [`Parked`] for a while, so what
    /// counts is where the window server shows it.
    fn left_in_the_corner(&self, windows: &Query<ExitWindow>) -> HashSet<Entity> {
        let bounds = self
            .displays
            .iter()
            .map(Display::bounds)
            .collect::<Vec<_>>();
        let parked = || windows.iter().filter(|(.., parked, _)| *parked);
        let ids = parked()
            .map(|(_, window, ..)| window.id())
            .collect::<Vec<_>>();
        let shown = self
            .shown_frames
            .as_ref()
            .map(|frames| frames.now(&ids).into_iter().collect::<HashMap<_, _>>())
            .unwrap_or_default();
        parked()
            .filter(|(entity, window, .., place)| {
                let strip = self
                    .strips
                    .iter()
                    .find(|(strip, ..)| strip.contains(*entity));
                if strip.is_some_and(|(strip, ..)| strip.is_fullscreen()) {
                    return false;
                }
                let Some(&frame) = shown.get(&window.id()) else {
                    return true;
                };
                let near = place
                    .is_some_and(|place| is_near(window.margins().tracked(frame).min, place.0));
                match strip {
                    // The place of a hidden desktop's window is the corner. That
                    // of a shown one's can be beside its display.
                    Some((.., hidden)) if near => hidden.is_some(),
                    _ => !is_in_sight(frame, &bounds),
                }
            })
            .map(|(entity, ..)| entity)
            .collect()
    }
}

#[derive(SystemParam)]
pub struct ExitOverlays<'w> {
    platform: Option<NonSendMut<'w, Pin<Box<PlatformCallbacks>>>>,
    overlay_mgr: Option<NonSendMut<'w, OverlayManager>>,
    drag_overlay: Option<NonSendMut<'w, DragOverlayHandle>>,
    covers: Option<NonSendMut<'w, crate::ecs::strip_cover::CoverScreenHandle>>,
    overview: Option<ResMut<'w, Overview>>,
    overview_screen: Option<NonSendMut<'w, OverviewScreenHandle>>,
    conflict: Option<Res<'w, crate::ecs::conflict::WindowConflictGuard>>,
}

// `AxApp::finish()` restores `AXEnhancedUserInterface` via one AX write plus
// an optional verification read on error, each bounded by
// `AX_MESSAGING_TIMEOUT` (250 ms). Reserve bounded grace after retries stop
// for both calls plus scheduling slack so responsive apps finish restoring
// even if a blocked app exhausted the retry budget (total worst-case exit
// cleanup 1.6 s, well under Miri's 3 s stop timeout).
const FINISH_GRACE: Duration = crate::manager::app::AX_MESSAGING_TIMEOUT
    .saturating_mul(2)
    .saturating_add(Duration::from_millis(100));

// Conflict shutdown cancels queued writes immediately and stops between AX
// calls, so a writer needs at most one already-in-flight AX call plus an
// optional offscreen staging unwind before `FINISH_GRACE` restores
// `AXEnhancedUserInterface` (1.1 s worst case, well under Miri's 3 s timeout).
const CONFLICT_FINISH_GRACE: Duration =
    FINISH_GRACE.saturating_add(crate::manager::app::AX_MESSAGING_TIMEOUT.saturating_mul(2));

/// Restores user-visible window state before Paneru shuts down: clears any
/// brightness dim, closes the window overview, removes the drag overlay and the dim/border overlay window,
/// and puts every tiled window where [`exit_frame`] says, so none is left
/// parked off-screen. A window in a strip stays on that strip's display.
/// Hidden apps' windows still hold tiled frames, so they are restored too;
/// floating windows stay where they are, and so do minimized ones that were not
/// parked. After a clash with another window manager, only the windows that
/// Miri left in the corner move.
pub fn cleanup_on_exit(
    mut exit_events: MessageReader<AppExit>,
    mut all_windows: Query<ExitWindow>,
    desk: ExitDesk,
    window_manager: Res<WindowManager>,
    mut overlays: ExitOverlays,
    mut dim_state: Option<ResMut<crate::ecs::focus::WindowDimState>>,
) {
    let (saw_exit, saw_conflict) =
        exit_events
            .read()
            .fold((false, false), |(_, conflict), exit| {
                (
                    true,
                    conflict || *exit == AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE),
                )
            });
    if !saw_exit {
        return;
    }
    let is_conflict = overlays
        .conflict
        .as_deref()
        .is_some_and(crate::ecs::conflict::WindowConflictGuard::is_tripped)
        || saw_conflict;
    let started = Instant::now();
    if is_conflict {
        // The other window manager has the windows in view now.
        window_manager.cancel_window_writes();
    }

    if let Some(ref mut platform) = overlays.platform {
        platform.disable_input_tap();
    }
    if let Some(ref mut covers) = overlays.covers {
        for display in covers.0.shown() {
            covers.0.hide(display);
        }
    }
    if let (Some(overview), Some(screen)) = (&mut overlays.overview, &mut overlays.overview_screen)
    {
        overview.close(&mut *screen.0, Motion::Instant);
    }
    // First, because restoring windows below goes through slow
    // accessibility calls, and a drag line or symbol must not stay on
    // screen meanwhile.
    if let Some(ref mut drag_overlay) = overlays.drag_overlay {
        drag_overlay.0.remove();
    }
    let mut ids = all_windows
        .iter()
        .map(|(_, w, ..)| w.id())
        .collect::<Vec<_>>();
    if let Some(ref mut dim_state) = dim_state {
        for id in dim_state.extra_dimmed_ids() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        dim_state.clear_fades();
    }
    info!("exit cleanup: restoring {} window(s)", ids.len());
    let reset: Vec<(WinID, f32)> = ids.into_iter().map(|id| (id, 0.0)).collect();
    window_manager.dim_windows(&reset);

    if let Some(ref mut overlay_mgr) = overlays.overlay_mgr {
        overlay_mgr.remove_all();
    }

    let trusted = window_manager.accessibility_trusted();
    let targets = if trusted {
        if is_conflict && all_windows.iter().any(|(.., parked, _)| parked) {
            // An app can be in a move still, which says where its window ends up.
            window_manager.wait_window_writes_landed(crate::manager::app::AX_MESSAGING_TIMEOUT);
        }
        place_exit_windows(&mut all_windows, &desk, is_conflict)
    } else {
        info!("exit cleanup: Accessibility permission revoked; skipping window placement");
        Vec::new()
    };
    if is_conflict && targets.is_empty() {
        info!("exit cleanup: external window conflict; no hidden window to bring back");
        if !window_manager.abort_window_writes(CONFLICT_FINISH_GRACE) {
            warn!("exit cleanup: window writer cleanup timed out after conflict");
        }
    } else if trusted {
        settle_exit_frames(&mut all_windows, &window_manager, targets, started);
    }
}

/// Asks each window to go where [`exit_frame`] says, and returns what was asked.
/// A window of a hidden desktop goes where it would be if that desktop showed.
/// With `only_hidden`, only the windows that are still in the corner move.
fn place_exit_windows(
    all_windows: &mut Query<ExitWindow>,
    desk: &ExitDesk,
    only_hidden: bool,
) -> Vec<(WinID, Option<Pid>, IRect)> {
    let ExitDesk {
        strips, displays, ..
    } = desk;
    let hidden = only_hidden.then(|| desk.left_in_the_corner(all_windows));
    let display_bounds = displays.iter().map(Display::bounds).collect::<Vec<_>>();
    let mut targets = Vec::new();
    for (entity, mut window, unmanaged, pre_launch, opened_hidden, slot, left, parked, _) in
        all_windows
    {
        let own = strips.iter().find(|(strip, ..)| strip.contains(entity));
        // A minimized window comes back to the desktop that it left.
        let home = own.or_else(|| {
            strips
                .iter()
                .find(|(strip, ..)| left.is_some_and(|left| left.left(strip)))
        });
        let stays = hidden.as_ref().map_or_else(
            || !parked && matches!(unmanaged, Some(Unmanaged::Floating | Unmanaged::Minimized)),
            |hidden| !hidden.contains(&entity),
        );
        if opened_hidden || stays {
            continue;
        }
        let current = own
            .and_then(|(.., previous)| previous)
            .zip(slot)
            .map_or_else(
                || window.shown_frame(),
                |(previous, slot)| {
                    let origin = previous.origin + slot.0;
                    let frame = IRect::from_corners(origin, origin + window.frame().size());
                    window.margins().shown(frame)
                },
            );
        let bounds = home
            .and_then(|(_, child, ..)| displays.get(child.parent()).ok())
            .map(Display::bounds);
        let candidates = bounds
            .as_ref()
            .map_or(display_bounds.as_slice(), std::slice::from_ref);
        let Some(target) = exit_frame(current, pre_launch.map(|f| f.0), candidates) else {
            break;
        };
        info!(
            "exit cleanup: window {} -> origin {:?}, size {:?}",
            window.id(),
            target.min,
            target.size()
        );
        let target = window.margins().tracked(target);
        window.place(target);
        targets.push((window.id(), window.pid().ok(), target));
    }
    targets
}

/// Some apps, Chromium browsers among them, apply a frame only after the
/// accessibility call returns, and can drop a size that arrives mid-change. The
/// engine is exiting, so it rechecks every window a few times and places again
/// any that has not landed. A window whose frame cannot be read is not checked
/// again, and the whole pass stops at a deadline, so an app that does not
/// respond cannot hold up Stop or Quit.
///
/// Each app's writer carries the writes off this thread, and the process ends
/// once this returns, so every check, and the return, first waits for the
/// writes asked for so far to reach their apps, within the same deadline. The
/// deadline counts from `started`, when the exit began.
fn settle_exit_frames(
    all_windows: &mut Query<ExitWindow>,
    window_manager: &WindowManager,
    mut pending: Vec<(WinID, Option<Pid>, IRect)>,
    started: Instant,
) {
    const ROUNDS: usize = 5;
    const WAIT: Duration = Duration::from_millis(60);
    const BUDGET: Duration = Duration::from_secs(1);

    let retry_deadline = started + BUDGET;
    let writes_landed = || {
        window_manager
            .wait_window_writes_landed(retry_deadline.saturating_duration_since(Instant::now()))
    };
    let mut remaining_by_pid: HashMap<Pid, usize> = HashMap::new();
    let mut unknown_pid: usize = 0;
    for (_, pid, _) in &pending {
        match pid {
            Some(pid) => *remaining_by_pid.entry(*pid).or_insert(0) += 1,
            None => unknown_pid += 1,
        }
    }
    let finish_settled_sinks = |remaining: &HashMap<Pid, usize>, unknown: usize| {
        if unknown == 0 {
            let keep_open: Vec<Pid> = remaining.keys().copied().collect();
            window_manager.finish_window_sinks_except(&keep_open);
        }
    };
    if !pending.is_empty() {
        finish_settled_sinks(&remaining_by_pid, unknown_pid);
    }
    for _ in 0..ROUNDS {
        if pending.is_empty() || !writes_landed() || Instant::now() + WAIT > retry_deadline {
            break;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "bounded shutdown settle wait during daemon exit"
        )]
        std::thread::sleep(WAIT);
        pending.retain(|(id, pid, target)| {
            let mut drop_target = |pid: Option<Pid>| {
                let mut settled = false;
                if let Some(pid) = pid {
                    if let Some(count) = remaining_by_pid.get_mut(&pid) {
                        *count -= 1;
                        if *count == 0 {
                            remaining_by_pid.remove(&pid);
                            settled = true;
                        }
                    }
                } else {
                    unknown_pid = unknown_pid.saturating_sub(1);
                    if unknown_pid == 0 {
                        settled = true;
                    }
                }
                if settled {
                    finish_settled_sinks(&remaining_by_pid, unknown_pid);
                }
                false
            };
            if Instant::now() > retry_deadline {
                return true;
            }
            let Some((_, mut window, ..)) = all_windows.iter_mut().find(|(_, w, ..)| w.id() == *id)
            else {
                return drop_target(*pid);
            };
            match window.update_frame() {
                Ok(actual) if actual == *target => drop_target(*pid),
                // The read itself can outlast the deadline.
                Ok(_) if Instant::now() > retry_deadline => true,
                Ok(_) => {
                    window.place(*target);
                    true
                }
                Err(err) => {
                    warn!("exit cleanup: window {id} cannot be checked: {err}");
                    drop_target(*pid)
                }
            }
        });
    }
    let flush_timeout = retry_deadline
        .saturating_duration_since(Instant::now())
        .max(FINISH_GRACE);
    if !window_manager.flush_window_writes(flush_timeout) {
        warn!("exit cleanup: window writer cleanup timed out before exit");
    }
    for (id, _, target) in pending {
        warn!("exit cleanup: window {id} did not reach {target:?}");
    }
}

/// The frame Paneru tracks for a window whose macOS frame is `frame`.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn padded(frame: IRect, (horizontal, vertical): (i32, i32)) -> IRect {
    let padding = bevy::math::IVec2::new(horizontal, vertical);
    IRect::from_corners(frame.min - padding, frame.max + padding)
}

/// Where a tiled window goes when the engine exits, as a macOS frame. A window
/// open before the engine started goes back to that frame, and a window opened
/// later keeps its current one. Either moves only as far as it must to sit
/// fully on one display, and shrinks to 90% of that display if it is larger. A
/// recorded frame no display overlaps any more is dropped for the current one.
/// `None` when no display is connected.
pub fn exit_frame(current: IRect, pre_launch: Option<IRect>, displays: &[IRect]) -> Option<IRect> {
    let overlap = |frame: IRect, bounds: &IRect| {
        let shared = frame.intersect(*bounds).size();
        i64::from(shared.x.max(0)) * i64::from(shared.y.max(0))
    };
    let frame = pre_launch
        .filter(|saved| displays.iter().any(|bounds| overlap(*saved, bounds) > 0))
        .unwrap_or(current);
    displays
        .iter()
        .map(|bounds| (overlap(frame, bounds), fit_on_display(frame, *bounds)))
        .max_by_key(|(shared, fitted)| {
            let shift = (fitted.min - frame.min).as_i64vec2().length_squared();
            (*shared, std::cmp::Reverse(shift))
        })
        .map(|(_, fitted)| fitted)
}

/// `frame` moved the least distance that puts it fully inside `bounds`, shrunk
/// to 90% of `bounds` first if it is larger.
fn fit_on_display(frame: IRect, bounds: IRect) -> IRect {
    let mut size = frame.size();
    if size.x > bounds.width() || size.y > bounds.height() {
        size = size.min(bounds.size() * 9 / 10);
    }
    let origin = frame.min.clamp(bounds.min, bounds.max - size);
    IRect::from_corners(origin, origin + size)
}
