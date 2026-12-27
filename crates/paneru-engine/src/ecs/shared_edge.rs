use std::time::Duration;

use bevy::app::{App, PostUpdate};
use bevy::ecs::change_detection::{DetectChanges as _, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Added, Changed, Has, With};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{In, IntoSystem as _, Local, Populated, Query, Res};
use bevy::math::{IRect, IVec2};
use bevy::time::Time;
use tracing::debug;

use crate::config::Config;
use crate::ecs::ease::{self, Ease, SlideEase};
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{Column, LayoutStrip, StackItem};
use crate::ecs::systems::AnimationStep;
use crate::ecs::{PostUpdateSet, PresentedOrigin, SelectedVirtualMarker};
use crate::events::Event;
use crate::manager::{Display, Margins, Window, WindowManager};
use crate::platform::WinID;
use crate::types::commands::Side;

pub fn register(app: &mut App) {
    app.add_systems(
        PostUpdate,
        showing_edge_slices
            .pipe(log_showing_edge_slices)
            .in_set(PostUpdateSet::Ui)
            .run_if((|| tracing::enabled!(tracing::Level::DEBUG)).and_then(showing_may_change)),
    );
}

/// Where a window tucked off a display edge shared with another display would
/// show its sliver, had macOS let it stay there. Layout writes it in the step
/// that tucks the window and removes it in the step that stops tucking it.
/// Only [`showing_edge_slices`] decides which of them show.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeSlice {
    /// The would-be sliver's shown frame within its display, in absolute
    /// points: what the same layout shows there with the other display
    /// moved away.
    pub on_screen: IRect,
    /// `on_screen` in the window's own points, from the top left corner of
    /// its shown frame.
    pub in_window: IRect,
    /// The size of the window's shown frame, which its photo covers.
    pub size: IVec2,
    pub side: Side,
    pub display: Entity,
}

impl EdgeSlice {
    /// The slice of a window showing `shown` at its sliver position on a
    /// display with bounds `own`. `None` when none of it is on `own`.
    pub fn new(shown: IRect, own: IRect, display: Entity) -> Option<Self> {
        let side = if shown.center().x < own.center().x {
            Side::West
        } else {
            Side::East
        };
        Self::on_side(shown, own, display, side)
    }

    fn on_side(shown: IRect, own: IRect, display: Entity, side: Side) -> Option<Self> {
        let on_screen = shown.intersect(own);
        if on_screen.is_empty() {
            return None;
        }
        Some(Self {
            on_screen,
            in_window: IRect::from_corners(on_screen.min - shown.min, on_screen.max - shown.min),
            size: shown.size(),
            side,
            display,
        })
    }

    /// The window's shown frame that this slice is a part of.
    pub fn shown(&self) -> IRect {
        let min = self.on_screen.min - self.in_window.min;
        IRect::from_corners(min, min + self.size)
    }

    /// This slice with the window's shown frame moved by `by`, still cut by
    /// the display bounds `own` and still on the side it came from, but held
    /// here where `by` would take it further past the edge.
    pub fn slid(&self, by: IVec2, own: IRect) -> Option<Self> {
        let x = match self.side {
            Side::West => by.x.max(0),
            Side::East => by.x.min(0),
        };
        let shown = self.shown();
        let by = by.with_x(x);
        let shown = IRect::from_corners(shown.min + by, shown.max + by);
        Self::on_side(shown, own, self.display, self.side)
    }
}

/// A slice a sliding photo never goes further past the edge than, and the
/// origin of the window's frame where it shows that slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub slice: EdgeSlice,
    pub origin: IVec2,
}

impl Hold {
    /// `slice`, shown by a window with `margins` round what it shows.
    pub fn of(slice: EdgeSlice, margins: Margins) -> Self {
        Self {
            slice,
            origin: slice.shown().min - margins.min,
        }
    }

    /// The photo of the window with its frame's origin at `at`, on the
    /// display with bounds `own`.
    pub fn photo(&self, at: IVec2, own: IRect) -> Option<EdgeSlice> {
        self.slice.slid(at - self.origin, own)
    }

    /// Whichever of `self` and `other` lies further past the edge.
    pub fn further_out(self, other: Self) -> Self {
        if other.slice.on_screen.width() < self.slice.on_screen.width() {
            other
        } else {
            self
        }
    }
}

/// A window moving across a shared edge while its photo slides there, as the
/// row it belongs to scrolls. Where the window lies mostly past the edge,
/// its photo shows in its place, because macOS would show the window on the
/// other display. Layout writes where the window goes to
/// [`PresentedOrigin`](crate::ecs::PresentedOrigin) and leaves its
/// `Position` and [`EdgeSlice`] to the slide.
///
/// `at` is the origin of the window's frame at its place in the row, which
/// moves with the row's ease. The photo shows the window there, but held at
/// a [`Hold`] where the row takes it further past the edge, so a hidden
/// column keeps its sliver until the row brings it out.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[require(crate::ecs::ease::SlideEase)]
pub enum Slide {
    /// The window leaves its tuck, where it showed `from`.
    Moving { at: IVec2, from: Hold },
    /// The window has moved to where the photo rests, and holds there under
    /// the photo until the window server shows it there, or until the engine
    /// time `until`. Then the photo closes and the window moves on to where
    /// layout puts it.
    Landing { until: Duration },
    /// The window heads for a tuck that shows `slice`, at its place `to`
    /// in the row, and its photo is on its way if the switch is on. The
    /// window shows itself at `at`, as far toward `to` as it stays mostly on
    /// its display, and waits for the photo as `wait` says.
    Leaving {
        at: IVec2,
        to: IVec2,
        slice: Hold,
        wait: PhotoWait,
    },
    /// The photo slides with the row from `at` to `to`, held at `hold`, and
    /// rests as `slice`. The window tucks under the photo first: the photo
    /// slides once macOS has taken the tuck, or at the engine time `until`.
    Tucking {
        at: IVec2,
        to: IVec2,
        hold: Hold,
        slice: EdgeSlice,
        until: Duration,
    },
}

/// How long a window heading for a tuck has waited for its photo.
///
/// The engine reads the time once as a frame starts, and the frame that asks
/// for the photo can run long, such as one that moves focus to an app that
/// answers slowly. A wait that counted from that frame could end before the
/// photo was even asked for, so it counts from the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoWait {
    /// The window has not stepped yet, and its photo is not asked for.
    Unasked,
    /// The photo was asked for in the window's first step.
    Asked,
    /// The window waits until the engine time.
    Until(Duration),
}

/// The windows of `strip` that show a slice: on each side, every window of
/// each hidden column, out from the nearest one, while the column in front
/// shows a slice that spans its whole height, and every window whose photo
/// slides. A farther column shows under the nearer photos, so its panel is
/// already there when they move away from the edge. The window server
/// shows a new panel a frame late, and the other panels' moves in that
/// frame with it. A hidden stack's slices have gaps, so no column shows
/// behind one at rest. Each comes with the part of its slice no window in
/// its column in front of it covers. A native tab group shows its front
/// tab, and a tabbed stack the tab focused last. They come back to front: a
/// column further past its edge before a nearer one, whose photo covers it.
pub fn showing(
    strip: &LayoutStrip,
    slice_of: impl Fn(Entity) -> Option<EdgeSlice>,
    sliding: impl Fn(Entity) -> bool,
    history: &FocusHistory,
    config: &Config,
) -> Vec<(Entity, EdgeSlice)> {
    let on_side = |column: &Column, side: Side| {
        uncovered(
            back_to_front(strip, column, history, config)
                .into_iter()
                .filter_map(|entity| Some((entity, slice_of(entity)?)))
                .filter(|(_, slice)| slice.side == side)
                .collect(),
        )
    };
    let shown = |columns: Vec<Vec<(Entity, EdgeSlice)>>| {
        let mut whole = vec![false; columns.len()];
        let mut front: Option<Vec<IRect>> = None;
        for (index, slices) in columns.iter().enumerate().rev() {
            if slices.is_empty() {
                continue;
            }
            whole[index] = front.as_ref().is_none_or(|front| {
                !front.is_empty()
                    && slices
                        .iter()
                        .all(|(_, slice)| spans_height(front, slice.on_screen))
            });
            front = Some(
                slices
                    .iter()
                    .filter(|(entity, _)| whole[index] || sliding(*entity))
                    .map(|(_, slice)| slice.on_screen)
                    .collect(),
            );
        }
        let mut shown = Vec::new();
        for (slices, whole) in columns.into_iter().zip(whole) {
            shown.extend(
                slices
                    .into_iter()
                    .filter(|(entity, _)| whole || sliding(*entity)),
            );
        }
        shown
    };
    let west = shown(
        strip
            .columns()
            .map(|column| on_side(column, Side::West))
            .collect(),
    );
    let mut east = strip
        .columns()
        .map(|column| on_side(column, Side::East))
        .collect::<Vec<_>>();
    east.reverse();
    west.into_iter().chain(shown(east)).collect()
}

/// Whether `front`, taken together, spans the whole height of `back` with no
/// gap, so a panel at `back` shows nowhere beside them, as a stack's gaps
/// would show it.
fn spans_height(front: &[IRect], back: IRect) -> bool {
    let mut spans = front
        .iter()
        .map(|rect| (rect.min.y, rect.max.y))
        .collect::<Vec<_>>();
    spans.sort_unstable();
    let mut reached = back.min.y;
    for (top, bottom) in spans {
        if top > reached {
            break;
        }
        reached = reached.max(bottom);
    }
    reached >= back.max.y
}

/// The windows `column` shows, ordered as the stack orders them on screen:
/// each lower window in front of the one above, and in a tabbed stack the
/// tab focused last in front of the rest.
fn back_to_front(
    strip: &LayoutStrip,
    column: &Column,
    history: &FocusHistory,
    config: &Config,
) -> Vec<Entity> {
    let Column::Stack(items) = column else {
        return column.top().into_iter().collect();
    };
    let mut order = items.iter().filter_map(StackItem::top).collect::<Vec<_>>();
    if strip.column_is_full_height_stack(column, config)
        && let Some(front) = history
            .last_focused_in(column)
            .and_then(|focused| items.iter().find(|item| item.contains(focused)))
            .and_then(StackItem::top)
    {
        order.retain(|top| *top != front);
        order.push(front);
    }
    order
}

/// The windows of `column` that show on screen, back to front: each window
/// of a stack, but only the front window of a full-height or tabbed stack,
/// which hides the rest.
pub fn shown_in(
    strip: &LayoutStrip,
    column: &Column,
    history: &FocusHistory,
    config: &Config,
) -> Vec<Entity> {
    let order = back_to_front(strip, column, history, config);
    if strip.column_is_full_height_stack(column, config) {
        order.last().copied().into_iter().collect()
    } else {
        order
    }
}

/// `back_to_front` with each slice cut where a window in front of it begins,
/// and without the slices that leaves empty. A window in front covers its
/// slice from its top down, as each one reaches the column bottom.
fn uncovered(back_to_front: Vec<(Entity, EdgeSlice)>) -> Vec<(Entity, EdgeSlice)> {
    let mut shown: Vec<(Entity, EdgeSlice)> = Vec::new();
    for (entity, mut slice) in back_to_front.into_iter().rev() {
        let covered_from = shown
            .iter()
            .map(|(_, front)| front.on_screen)
            .filter(|front| !front.intersect(slice.on_screen).is_empty())
            .map(|front| front.min.y)
            .min();
        if let Some(top) = covered_from {
            slice.on_screen.max.y = slice.on_screen.max.y.min(top);
        }
        if slice.on_screen.height() <= 0 {
            continue;
        }
        slice.in_window.max.y = slice.in_window.min.y + slice.on_screen.height();
        shown.push((entity, slice));
    }
    shown.reverse();
    shown
}

/// The slices that show on every display now, from the strip each display
/// shows, each strip's back to front.
pub fn showing_edge_slices(
    any_slice: Query<(), With<EdgeSlice>>,
    strips: Query<(&LayoutStrip, &ChildOf), With<SelectedVirtualMarker>>,
    displays: Query<&Display>,
    windows: Query<(&Window, Option<&EdgeSlice>, Has<Slide>)>,
    window_manager: Res<WindowManager>,
    history: Res<FocusHistory>,
    config: Res<Config>,
) -> Vec<(WinID, EdgeSlice)> {
    if any_slice.is_empty() {
        return Vec::new();
    }
    let mut active_spaces: Vec<(Entity, Option<crate::platform::WorkspaceId>)> = Vec::new();
    strips
        .iter()
        .filter(|(strip, child_of)| {
            let display_entity = child_of.parent();
            let space = if let Some((_, cached)) = active_spaces
                .iter()
                .find(|(entity, _)| *entity == display_entity)
            {
                *cached
            } else {
                let looked_up = displays
                    .get(display_entity)
                    .ok()
                    .and_then(|display| window_manager.active_display_space(display.id()).ok());
                active_spaces.push((display_entity, looked_up));
                looked_up
            };
            space == Some(strip.id())
        })
        .flat_map(|(strip, _)| {
            showing(
                strip,
                |entity| {
                    windows
                        .get(entity)
                        .ok()
                        .and_then(|(_, slice, _)| slice.copied())
                },
                |entity| windows.get(entity).is_ok_and(|(_, _, sliding)| sliding),
                &history,
                &config,
            )
        })
        .filter_map(|(entity, slice)| Some((windows.get(entity).ok()?.0.id(), slice)))
        .collect()
}

/// Whether the showing slices may have changed: a slice moved, appeared, or
/// went, a photo stopped sliding, a strip reordered its columns or tabs, a
/// display switched strips, or macOS switched a Space.
pub fn showing_may_change(
    changed: Query<(), Changed<EdgeSlice>>,
    removed: RemovedComponents<EdgeSlice>,
    stopped: RemovedComponents<Slide>,
    strips: Query<(), Changed<LayoutStrip>>,
    selected: Query<(), Added<SelectedVirtualMarker>>,
    mut messages: MessageReader<Event>,
) -> bool {
    let space_changed = messages
        .read()
        .filter(|event| {
            matches!(
                event,
                Event::SpaceChanged | Event::SpaceCurrentChanged { .. }
            )
        })
        .count()
        > 0;
    space_changed
        || !changed.is_empty()
        || !removed.is_empty()
        || !stopped.is_empty()
        || !strips.is_empty()
        || !selected.is_empty()
}

pub fn log_showing_edge_slices(
    In(showing): In<Vec<(WinID, EdgeSlice)>>,
    mut logged: Local<Vec<(WinID, EdgeSlice)>>,
) {
    if *logged == showing {
        return;
    }
    let described = showing
        .iter()
        .map(|(id, slice)| {
            let (on, crop) = (slice.on_screen, slice.in_window);
            format!(
                "{id} {:?} on_screen=({},{})-({},{}) in_window=({},{})-({},{})",
                slice.side,
                on.min.x,
                on.min.y,
                on.max.x,
                on.max.y,
                crop.min.x,
                crop.min.y,
                crop.max.x,
                crop.max.y
            )
        })
        .collect::<Vec<_>>();
    debug!("showing edge slices: [{}]", described.join(", "));
    *logged = showing;
}

/// Where a slide shows now, and where it heads. `None` while it lands, at
/// rest under its photo.
pub fn slide_heading(slide: &Slide, presented: IVec2) -> Option<(IVec2, IVec2)> {
    match *slide {
        Slide::Moving { at, .. } => Some((at, presented)),
        Slide::Leaving { at, to, .. } | Slide::Tucking { at, to, .. } => Some((at, to)),
        Slide::Landing { .. } => None,
    }
}

/// Steps the ease of each slide, before pacing reads how far each photo
/// steps this frame and the photos step by it. A photo that waits for its
/// window to tuck under it holds its place on the curve, as it does not
/// move. A slide that lands forgets its motion, so the next one starts from
/// rest.
pub fn step_slides(
    slides: Populated<(&Window, Ref<Slide>, &PresentedOrigin, &mut SlideEase)>,
    step: Res<AnimationStep>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let duration = ease::duration(&config);
    for (window, slide, presented, mut ease) in slides {
        let waits = matches!(*slide, Slide::Tucking { until, .. }
            if window.write_pending() && time.elapsed() < until);
        match slide_heading(&slide, presented.0) {
            Some((at, to)) => {
                if slide.is_added() {
                    ease.0.restart();
                }
                if waits {
                    ease.0.hold();
                } else if let Some(step_secs) = step.step_for_motion(slide.is_added()) {
                    let now = time.elapsed_secs_f64();
                    ease.0
                        .step(at, to, slide.is_added(), (now, step_secs), duration);
                } else {
                    ease.0.hold();
                }
            }
            None => ease.0 = Ease::default(),
        }
    }
}
