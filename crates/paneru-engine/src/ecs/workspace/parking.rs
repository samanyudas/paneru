//! Keeps the windows of hidden desktops out of sight, and those of the shown
//! ones in their places.

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::{Commands, Query, Res, SystemParam};
use bevy::math::IRect;
use std::collections::{HashMap, HashSet};
use std::task::Poll;
use std::time::Duration;

use crate::ecs::display::DisplayReconcileState;
use crate::ecs::drag::DragState;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::pacing::ShownFrames;
use crate::ecs::params::LayoutMotion;
use crate::ecs::systems::exit_frame;
use crate::ecs::{NativeFullscreenMarker, Position, SelectedVirtualMarker, Unmanaged};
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

/// Miri put this window in the corner, because its desktop is hidden, or moved
/// it to another desktop. It keeps this, whatever becomes of it or its desktop,
/// until the window server shows it where it belongs in view.
#[derive(Component)]
pub struct Parked;

type HiddenDesktops<'w, 's> = Query<
    'w,
    's,
    &'static LayoutStrip,
    (
        Without<SelectedVirtualMarker>,
        Without<NativeFullscreenMarker>,
    ),
>;

pub(super) fn note_parked_windows(
    hidden: HiddenDesktops,
    parked: Query<(), With<Parked>>,
    mut commands: Commands,
) {
    for window in hidden.iter().flat_map(LayoutStrip::all_windows) {
        if !parked.contains(window)
            && let Ok(mut entity_commands) = commands.get_entity(window)
        {
            entity_commands.try_insert(Parked);
        }
    }
}

type ParkedWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Position,
        Option<&'static Unmanaged>,
    ),
    (With<Parked>, Without<LayoutStrip>),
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
        *self.drag != DragState::Idle
            || self.displays.is_settling()
            || self.window_manager.left_button_down()
            || self.window_manager.screen_locked()
    }
}

/// Moves each parked window that is not at its place, because its app was too
/// busy to move it or because nothing reported that it moved: in the corner
/// while its desktop is hidden, and back in view after that. The window server
/// says where the windows are, so an app is asked only about a window that is
/// off.
///
/// It waits while anything is dragged or cannot answer, and leaves the windows
/// that macOS does not show now. Those in view wait while anything moves, too.
pub(super) fn return_windows_to_their_places(
    mut windows: ParkedWindows,
    strips: Query<(&LayoutStrip, Has<SelectedVirtualMarker>)>,
    displays: Query<&Display>,
    desk: Desk,
    mut commands: Commands,
) {
    if windows.is_empty() || desk.is_busy() {
        return;
    }
    let moving = desk.motion.is_moving();
    let in_view = displays
        .iter()
        .filter_map(|display| desk.window_manager.active_display_space(display.id()).ok())
        .collect::<HashSet<_>>();
    let bounds = displays.iter().map(Display::bounds).collect::<Vec<_>>();
    let ids = windows
        .iter()
        .map(|(_, window, ..)| window.id())
        .collect::<Vec<_>>();
    let shown = desk
        .shown_frames
        .now(&ids)
        .into_iter()
        .collect::<HashMap<_, _>>();
    for (entity, mut window, mut place, unmanaged) in &mut windows {
        let Some(&frame) = shown.get(&window.id()) else {
            continue;
        };
        let strip = strips.iter().find(|(strip, _)| strip.contains(entity));
        let hidden = match (strip, unmanaged) {
            (Some((strip, selected)), None)
                if in_view.contains(&strip.id()) && !strip.is_fullscreen() =>
            {
                !selected
            }
            (None, Some(Unmanaged::Floating)) if !moving => {
                // It has no place of its own, so any that shows it will do.
                if !is_in_sight(frame, &bounds)
                    && let Some(target) = exit_frame(frame, None, &bounds)
                {
                    place.0 = window.margins().tracked(target).min;
                }
                false
            }
            _ => continue,
        };
        if moving && !hidden {
            continue;
        }
        if is_near(window.margins().tracked(frame).min, place.0) {
            if !hidden && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<Parked>();
            }
            continue;
        }
        // The app's own answer comes first, so that the write is not taken for
        // one that is already in place.
        if !window.write_pending()
            && let Poll::Ready(Ok(frame)) = window.poll_frame(true)
            && !is_near(frame.min, place.0)
        {
            window.reposition(place.0);
        }
    }
}

/// Whether more of `frame` shows than macOS shows of a window in the corner.
pub(crate) fn is_in_sight(frame: IRect, displays: &[IRect]) -> bool {
    displays
        .iter()
        .any(|display| display.intersect(frame).size().min_element() > NEAR)
}
