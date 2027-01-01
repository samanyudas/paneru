//! Keeps the windows of hidden desktops out of sight, and those of the shown
//! ones in their places.

use bevy::ecs::query::Without;
use bevy::ecs::system::{Populated, Query, Res, SystemParam};
use std::collections::{HashMap, HashSet};
use std::task::Poll;
use std::time::Duration;

use crate::ecs::display::DisplayReconcileState;
use crate::ecs::drag::DragState;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::pacing::ShownFrames;
use crate::ecs::params::LayoutMotion;
use crate::ecs::{Position, SelectedVirtualMarker, Unmanaged};
use crate::manager::{Display, Origin, Window, WindowManager};

/// How often Miri looks for windows that are not in their places.
pub(super) const LOOK_INTERVAL: Duration = Duration::from_secs(1);

/// How far from its place a window can be, in points on each axis, and still
/// count as there. macOS keeps 32 points of a parked window above the bottom
/// edge of its display, whatever Miri asks.
const NEAR: i32 = 40;

/// Whether a window at `origin` is where `place` wants it, or as near as macOS
/// lets it be.
pub(crate) fn is_near(origin: Origin, place: Origin) -> bool {
    (origin - place).abs().max_element() <= NEAR
}

type PlacedWindows<'w, 's> = Query<
    'w,
    's,
    (&'static mut Window, &'static Position),
    (Without<Unmanaged>, Without<LayoutStrip>),
>;

/// What the screen shows, and whether that can still change by itself.
#[derive(SystemParam)]
pub(super) struct Desk<'w, 's> {
    motion: LayoutMotion<'w, 's>,
    drag: Res<'w, DragState>,
    displays: Res<'w, DisplayReconcileState>,
    shown_frames: Res<'w, ShownFrames>,
    window_manager: Res<'w, WindowManager>,
}

impl Desk<'_, '_> {
    fn is_busy(&self) -> bool {
        self.motion.is_moving()
            || *self.drag != DragState::Idle
            || self.displays.is_settling()
            || self.window_manager.left_button_down()
            || self.window_manager.screen_locked()
    }
}

/// Moves each window that is not at its place, because its app was too busy to
/// move it or because nothing reported that it moved. It does so only in the
/// Spaces in view that have a hidden desktop. The window server says where the
/// windows are, so an app is asked only about a window that is off.
///
/// It waits while anything moves, is dragged, or cannot answer.
pub(super) fn return_windows_to_their_places(
    hidden: Populated<&LayoutStrip, Without<SelectedVirtualMarker>>,
    strips: Query<&LayoutStrip>,
    mut windows: PlacedWindows,
    displays: Query<&Display>,
    desk: Desk,
) {
    if desk.is_busy() {
        return;
    }
    let spaces = displays
        .iter()
        .filter_map(|display| desk.window_manager.active_display_space(display.id()).ok())
        .filter(|space| hidden.iter().any(|strip| strip.id() == *space))
        .collect::<HashSet<_>>();
    let members = strips
        .iter()
        .filter(|strip| spaces.contains(&strip.id()))
        .flat_map(LayoutStrip::all_windows)
        .collect::<Vec<_>>();
    let ids = members
        .iter()
        .filter_map(|&member| Some(windows.get(member).ok()?.0.id()))
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return;
    }
    let shown = desk
        .shown_frames
        .now(&ids)
        .into_iter()
        .collect::<HashMap<_, _>>();
    for member in members {
        let Ok((mut window, place)) = windows.get_mut(member) else {
            continue;
        };
        let off = shown
            .get(&window.id())
            .is_some_and(|frame| !is_near(window.margins().tracked(*frame).min, place.0));
        // The app's own answer comes first, so that the write is not taken for
        // one that is already in place.
        if off
            && !window.write_pending()
            && let Poll::Ready(Ok(frame)) = window.poll_frame(true)
            && !is_near(frame.min, place.0)
        {
            window.reposition(place.0);
        }
    }
}
