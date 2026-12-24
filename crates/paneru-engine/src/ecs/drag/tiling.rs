use std::time::Duration;

use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::lifecycle::Remove;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};
use bevy::time::Time;

use super::{DragState, kept_an_edge};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::{
    Bounds, DockPosition, PresentedOrigin, RepositionMarker, ResizeMarker, SpawnCommandsExt,
    Unmanaged, VerifyWindowSize,
};
use crate::events::{Event, MouseButton};
use crate::manager::{Display, Margins, Origin, Window, WindowManager, origin_from};

const EDGE_TOLERANCE: i32 = 6;
const TILE_TOLERANCE: i32 = 2;
const RESIZE_RELEASE_GRACE: Duration = Duration::from_millis(600);
const NATIVE_RESIZE_SETTLE: Duration = Duration::from_millis(200);
const TILE_RESTORE_HOLD: Duration = Duration::from_secs(1);
/// How long a frame off the slot holds still during a tile hold before the
/// engine writes the slot again. An app can apply a size it was given at the
/// tile's place after the engine's later writes, and macOS then keeps the
/// window on the display beside its slot (miri#386).
const HOLD_REWRITE_SETTLE: Duration = Duration::from_millis(100);
/// How long a frame an app reports before it catches up with the engine's
/// writes stays the engine's own. An app like T3 Code applies the writes of
/// a move one by one, well after the engine sent them, and pauses longer
/// than [`NATIVE_RESIZE_SETTLE`] between them. Past this, a frame that still
/// differs is the app's own size.
const ENGINE_ECHO_LIMIT: Duration = Duration::from_secs(5);
/// How many times a tile that macOS puts back after the hold is restored
/// again before its frame counts as the app's own.
const MAX_RETILES: u8 = 3;

/// The windows a left press may be resizing by an edge: every tiled window
/// whose edge band holds the press point, with the native tabs grouped with
/// it. Two neighboring columns share a boundary, so a press there can resize
/// either one. A tab group resizes as one, so every tab reports the resize.
#[derive(Default, Resource)]
pub enum PointerResize {
    #[default]
    Idle,
    Held(Vec<Entity>),
    Released {
        windows: Vec<Entity>,
        until: Duration,
    },
}

impl PointerResize {
    pub fn resizes(&self, entity: Entity, now: Duration) -> bool {
        match self {
            Self::Held(windows) => windows.contains(&entity),
            Self::Released { windows, until } => now <= *until && windows.contains(&entity),
            Self::Idle => false,
        }
    }

    fn release(&mut self, now: Duration) {
        if let Self::Held(windows) = self {
            *self = Self::Released {
                windows: std::mem::take(windows),
                until: now + RESIZE_RELEASE_GRACE,
            };
        }
    }
}

/// A resize remains a user resize when its last AX notification arrives
/// after mouse-up. The next press starts a separate gesture.
pub fn track_resize_gesture(
    mut events: MessageReader<Event>,
    mut gesture: ResMut<PointerResize>,
    windows: Query<
        (Entity, &Window, &PresentedOrigin, &Bounds),
        bevy::ecs::query::Without<crate::ecs::Unmanaged>,
    >,
    strips: Query<&LayoutStrip>,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
) {
    let now = time.elapsed();
    for event in events.read() {
        match event {
            Event::MouseDown {
                point,
                button: MouseButton::Left,
                ..
            } => {
                let point = origin_from(*point);
                let mut edges: Vec<_> = windows
                    .iter()
                    .filter(|(_, window, presented, bounds)| {
                        let frame = window
                            .margins()
                            .shown(IRect::from_corners(presented.0, presented.0 + bounds.0));
                        frame.inflate(EDGE_TOLERANCE).contains(point)
                            && !frame.inflate(-EDGE_TOLERANCE).contains(point)
                    })
                    .flat_map(|(entity, _, _, _)| {
                        strips
                            .iter()
                            .find_map(|strip| strip.tab_group(entity))
                            .unwrap_or_else(|| vec![entity])
                    })
                    .collect();
                edges.sort_unstable();
                edges.dedup();
                *gesture = if edges.is_empty() {
                    PointerResize::Idle
                } else {
                    PointerResize::Held(edges)
                };
            }
            Event::MouseUp {
                button: MouseButton::Left,
                ..
            }
            | Event::MouseMoved { .. } => gesture.release(now),
            _ => {}
        }
    }
    match &mut *gesture {
        PointerResize::Held(tracked)
        | PointerResize::Released {
            windows: tracked, ..
        } => {
            tracked.retain(|window| windows.contains(*window));
        }
        PointerResize::Idle => {}
    }
    if matches!(*gesture, PointerResize::Held(_)) && !window_manager.left_button_down() {
        gesture.release(now);
    }
    let expired = match &*gesture {
        PointerResize::Held(tracked) => tracked.is_empty(),
        PointerResize::Released { windows, until } => windows.is_empty() || now > *until,
        PointerResize::Idle => false,
    };
    if expired {
        *gesture = PointerResize::Idle;
    }
}

/// The window dropped last, its size before the drop, and until when a
/// change of its size counts as a snapping app's tile. Magnet and Rectangle
/// set their frame on mouse-up, and their thirds and other layouts are not
/// rectangles macOS tiles to.
#[derive(Default, Resource)]
pub struct DroppedWindow(Option<(Entity, IVec2, Duration)>);

/// How far a size may be outside the sizes between a dropped window's size
/// and the engine's new size and still be the app applying that resize.
const RESIZE_STEP_TOLERANCE: i32 = 2;

impl DroppedWindow {
    pub fn dropped(&mut self, window: Entity, size: IVec2, until: Duration) {
        self.0 = Some((window, size, until));
    }

    /// Whether `size` on `entity` is a snapping app's tile. While the engine
    /// resizes the window to `target` (or while late AX resize echoes arrive
    /// at the landed slot after verification clears), an app shows sizes
    /// between the size before the drop and `target`, so only a size outside
    /// them is a tile. When `target` is `None`, the window moved away from the
    /// slot after verification cleared, so any new size counts as a tile.
    fn snaps(&self, entity: Entity, now: Duration, size: IVec2, target: Option<IVec2>) -> bool {
        self.0.is_some_and(|(window, before, until)| {
            window == entity
                && now <= until
                && target.is_none_or(|target| {
                    let low = before.min(target) - RESIZE_STEP_TOLERANCE;
                    let high = before.max(target) + RESIZE_STEP_TOLERANCE;
                    size.cmplt(low).any() || size.cmpgt(high).any()
                })
        })
    }
}

/// Half, quarter, and fill rectangles in macOS's visible frame. A two-point
/// tolerance admits rounding between AX and display geometry.
#[must_use]
pub fn is_macos_tile(frame: IRect, visible: IRect) -> bool {
    let middle = visible.center();
    let x = [
        (visible.min.x, visible.max.x),
        (visible.min.x, middle.x),
        (middle.x, visible.max.x),
    ];
    let y = [
        (visible.min.y, visible.max.y),
        (visible.min.y, middle.y),
        (middle.y, visible.max.y),
    ];
    x.into_iter().any(|(left, right)| {
        y.into_iter().any(|(top, bottom)| {
            let expected = IRect::new(left, top, right, bottom);
            (frame.min - expected.min).abs().max_element() <= TILE_TOLERANCE
                && (frame.max - expected.max).abs().max_element() <= TILE_TOLERANCE
        })
    })
}

/// Horizontal thirds and two-thirds rectangles in the visible frame (the
/// layouts Magnet and Rectangle snap to that macOS native tiling does not).
fn is_third_tile_within(frame: IRect, visible: IRect, tolerance: i32) -> bool {
    let width = visible.width();
    let third = width / 3;
    let two_thirds = (width * 2) / 3;
    let xs = [
        (visible.min.x, visible.min.x + third),
        (visible.min.x + third, visible.min.x + two_thirds),
        (visible.min.x + two_thirds, visible.max.x),
        (visible.min.x, visible.min.x + two_thirds),
        (visible.min.x + third, visible.max.x),
    ];
    xs.into_iter().any(|(left, right)| {
        let expected = IRect::new(left, visible.min.y, right, visible.max.y);
        (frame.min - expected.min).abs().max_element() <= tolerance
            && (frame.max - expected.max).abs().max_element() <= tolerance
    })
}

fn is_third_tile(frame: IRect, visible: IRect) -> bool {
    is_third_tile_within(frame, visible, TILE_TOLERANCE)
}

pub fn tiled_in(strip: &LayoutStrip, entity: Entity) -> bool {
    strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
        .is_some_and(|column| !matches!(column, Column::Fullscreen(_)))
}

#[derive(Component, Clone, Copy)]
pub struct NativeResizeStart {
    origin: Origin,
    size: IVec2,
    strip_x: Option<i32>,
    phase: Phase,
    /// Whether the window has shown its restored size since the last tile,
    /// which an app that refuses the size never does.
    reached: bool,
    /// The size of the tile the window was last restored from. macOS can
    /// finish a tile animation after the restore, so the window then shows
    /// this size at the slot the engine moved it back to.
    tile: Option<IVec2>,
    retiles: u8,
    /// Until when a hold that ended before the app moved the window to the
    /// slot waits for the app to catch up with the engine's writes.
    catch_up: Option<Duration>,
    /// The frame the window showed at the last check of that wait.
    caught: Option<IRect>,
    /// The frame the window showed when that wait last wrote the slot.
    written: Option<IRect>,
    /// The frame off the slot, not a tile, that the window has shown while
    /// the hold lasts, and since when.
    beside: Option<(IRect, Duration)>,
    /// Whether the engine wrote its frame again after the app kept another
    /// one while the engine was done writing.
    reasserted: bool,
    /// Whether this observation started on an ambiguous same-origin thirds
    /// rectangle inside `TILED_DROP_WINDOW` that should undo the drop if it
    /// persists past `NATIVE_RESIZE_SETTLE`.
    snap_candidate: bool,
}

#[derive(Clone, Copy)]
enum Phase {
    Observing {
        frame: IRect,
        changed: Duration,
        /// When the frames began to come while the engine moved the window
        /// or a drag held it, if they did. Until the app shows the frame the
        /// engine wrote, such frames are the app catching up, not its own
        /// size, for at most [`ENGINE_ECHO_LIMIT`].
        echo: Option<Duration>,
    },
    Holding {
        until: Duration,
    },
    Settling {
        settlement: Settlement,
        retry: Duration,
    },
    Refused {
        frame: IRect,
    },
}

#[derive(Clone, Copy)]
enum Settlement {
    Adopt(IRect),
    Refused,
}

impl NativeResizeStart {
    fn new(origin: Origin, size: IVec2, strip_x: Option<i32>, phase: Phase) -> Self {
        Self {
            origin,
            size,
            strip_x,
            phase,
            reached: false,
            tile: None,
            retiles: 0,
            catch_up: None,
            caught: None,
            written: None,
            beside: None,
            reasserted: false,
            snap_candidate: false,
        }
    }

    pub fn snap_candidate(&self) -> bool {
        self.snap_candidate
    }

    pub fn observing_snap_candidate(&self) -> bool {
        self.snap_candidate
            && matches!(
                self.phase,
                Phase::Observing { .. }
                    | Phase::Settling {
                        settlement: Settlement::Adopt(_),
                        ..
                    }
            )
    }

    fn with_phase(self, phase: Phase) -> Self {
        Self { phase, ..self }
    }

    fn slot(&self) -> IRect {
        IRect::from_corners(self.origin, self.origin + self.size)
    }

    fn settlement(&self, now: Duration) -> Option<Settlement> {
        match self.phase {
            Phase::Observing {
                frame,
                changed,
                echo,
            } => (now >= changed + NATIVE_RESIZE_SETTLE
                && echo.is_none_or(|since| self.reasserted || now >= since + ENGINE_ECHO_LIMIT))
            .then_some(Settlement::Adopt(frame)),
            Phase::Holding { until } => (now >= until).then_some(Settlement::Refused),
            Phase::Settling { settlement, .. } => Some(settlement),
            Phase::Refused { .. } => None,
        }
    }

    fn due(&self, now: Duration) -> bool {
        match self.phase {
            Phase::Settling { retry, .. } => now >= retry,
            Phase::Refused { .. } => true,
            _ => self.settlement(now).is_some() || self.reasserts(now) || self.rewrites(now),
        }
    }

    /// This hold, noting that the window shows `frame`, which is not a tile.
    fn shown(self, frame: IRect, now: Duration) -> Self {
        let beside = (frame != self.slot()).then(|| match self.beside {
            Some((seen, since)) if seen == frame => (seen, since),
            _ => (frame, now),
        });
        Self { beside, ..self }
    }

    /// Whether, while the hold lasts, the window has kept a frame off the
    /// slot for [`HOLD_REWRITE_SETTLE`] that no write of the slot has seen.
    fn rewrites(&self, now: Duration) -> bool {
        matches!(self.phase, Phase::Holding { until } if now < until)
            && self.beside.is_some_and(|(frame, since)| {
                now >= since + HOLD_REWRITE_SETTLE && self.written != Some(frame)
            })
    }

    /// Whether the app has held a frame for [`NATIVE_RESIZE_SETTLE`] while
    /// catching up with the engine, so the engine writes its frame again
    /// instead of waiting out [`ENGINE_ECHO_LIMIT`]. An app can lose writes
    /// it did not answer in time.
    fn reasserts(&self, now: Duration) -> bool {
        !self.reasserted
            && matches!(
                self.phase,
                Phase::Observing { changed, echo: Some(_), .. } if now >= changed + NATIVE_RESIZE_SETTLE
            )
    }

    /// This start, noting that the window showed `size` while it holds.
    pub fn seen(self, size: IVec2) -> Option<Self> {
        (!self.reached && size == self.size && matches!(self.phase, Phase::Holding { .. }))
            .then_some(Self {
                reached: true,
                ..self
            })
    }

    /// This hold, waiting [`NATIVE_RESIZE_SETTLE`] more, when the window at
    /// `frame` has yet to reach the slot's origin, or is off the slot and
    /// either changed since the last check or kept still only since the
    /// slot was last written, within [`ENGINE_ECHO_LIMIT`] of the restore.
    /// An app that refuses a size still takes the move and then keeps its
    /// frame across a write of the slot, so one that has not moved, still
    /// changes its frame, or may have lost the last write, is still applying
    /// the engine's writes. The flag says whether the slot is written again:
    /// when the wait begins, and when a frame holds still that the last
    /// write did not see.
    fn catching_up(self, frame: IRect, now: Duration) -> Option<(Self, bool)> {
        let Phase::Holding { until } = self.phase else {
            return None;
        };
        let deadline = self
            .catch_up
            .unwrap_or(until + ENGINE_ECHO_LIMIT.saturating_sub(TILE_RESTORE_HOLD));
        let off = frame != self.slot();
        let changing = off && self.caught != Some(frame);
        let unconfirmed = off && !changing && self.written != Some(frame);
        let write = self.catch_up.is_none() || unconfirmed;
        ((frame.min != self.origin || changing || unconfirmed) && now < deadline).then_some((
            Self {
                phase: Phase::Holding {
                    until: now + NATIVE_RESIZE_SETTLE,
                },
                catch_up: Some(deadline),
                caught: Some(frame),
                written: if write { Some(frame) } else { self.written },
                ..self
            },
            write,
        ))
    }

    pub fn misses_only_height(&self, frame: IRect) -> bool {
        frame.min == self.origin && frame.width() == self.size.x && frame.height() != self.size.y
    }

    /// The restore to start again while the hold lasts: `frame` is a tile,
    /// or shows the size of the tile the window was restored from.
    fn again(self, tile: bool, frame: IRect, now: Duration) -> Option<Self> {
        let shows_tile = tile || self.tile == Some(frame.size());
        (shows_tile && frame != self.slot()).then(|| Self {
            phase: match self.phase {
                Phase::Holding { until } => Phase::Holding { until },
                _ => Phase::Holding {
                    until: now + TILE_RESTORE_HOLD,
                },
            },
            tile: if tile { Some(frame.size()) } else { self.tile },
            beside: None,
            ..self
        })
    }

    /// The restore to start again when `frame`, read after the hold, is a
    /// tile. After the window showed its restored size, a tile frame is
    /// macOS putting the tile back, which an app may never have reported.
    fn retile(self, tile: bool, frame: IRect, now: Duration) -> Option<Self> {
        (tile && frame != self.slot() && self.reached && self.retiles < MAX_RETILES).then_some(
            Self {
                phase: Phase::Holding {
                    until: now + TILE_RESTORE_HOLD,
                },
                reached: false,
                retiles: self.retiles + 1,
                catch_up: None,
                caught: None,
                written: None,
                beside: None,
                ..self
            },
        )
    }

    /// Whether the window showed its restored size since the last tile, so
    /// a different size now is macOS's, for the tile restore to judge.
    pub fn reached(&self) -> bool {
        self.reached
    }

    pub fn held_size(&self, now: Duration) -> Option<IVec2> {
        matches!(self.phase, Phase::Holding { until } if now < until).then_some(self.size)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn target_origin(&self) -> Origin {
        self.origin
    }

    /// This tile restore, aimed at the slot `origin` and `size` instead.
    pub fn retarget(self, origin: Origin, size: IVec2) -> Self {
        Self {
            origin,
            size,
            strip_x: None,
            reached: false,
            beside: None,
            written: None,
            caught: None,
            ..self
        }
    }

    /// Whether macOS tiled the window and the engine is putting it back.
    pub fn restores_tile(&self) -> bool {
        matches!(self.phase, Phase::Holding { .. })
    }

    pub fn needs_frame(&self) -> bool {
        !matches!(self.phase, Phase::Settling { .. } | Phase::Refused { .. })
    }

    fn refused(&self) -> Option<IRect> {
        match self.phase {
            Phase::Refused { frame } => Some(frame),
            _ => None,
        }
    }

    /// When the frames being observed began to come while the engine moved
    /// the window, if they did.
    fn echo(&self) -> Option<Duration> {
        match self.phase {
            Phase::Observing { echo, .. } => echo,
            _ => None,
        }
    }

    fn adopts_when_cancelled(&self) -> bool {
        matches!(
            self.phase,
            Phase::Observing { echo: None, .. }
                | Phase::Settling {
                    settlement: Settlement::Adopt(_),
                    ..
                }
        )
    }
}

pub fn supersede_native_resize_in_world(world: &mut World, members: &[Entity]) {
    for &member in members {
        if world.get::<NativeResizeStart>(member).is_none() {
            continue;
        }
        let accepted_size = world.get::<Bounds>(member).map(|bounds| bounds.0);
        // Direct removal runs the adoption observer synchronously. Preserve
        // the accepted Bounds after that observer, before layout can run.
        world.entity_mut(member).remove::<NativeResizeStart>();
        if let Some(size) = accepted_size
            && let Some(mut bounds) = world.get_mut::<Bounds>(member)
        {
            bounds.0 = size;
        }
        write_size_again(world, member);
    }
}

/// Writes the size the layout gives `member` once more and checks it, because
/// the window may still show a size it gave itself, or keep that one.
pub fn write_size_again(world: &mut World, member: Entity) {
    if let Some(mut bounds) = world.get_mut::<Bounds>(member) {
        bounds.set_changed();
        world.entity_mut(member).insert(VerifyWindowSize::default());
    }
}

pub fn supersede_native_resize(members: &[Entity], commands: &mut Commands) {
    let members = members.to_vec();
    commands.queue(move |world: &mut World| {
        supersede_native_resize_in_world(world, &members);
    });
}

pub(super) fn adopt_cancelled_native_resize(
    removed: On<Remove<NativeResizeStart>>,
    mut windows: Query<(&Window, &NativeResizeStart, &mut Bounds), Without<Unmanaged>>,
    strips: Query<&LayoutStrip>,
) {
    let Ok((window, start, mut bounds)) = windows.get_mut(removed.entity) else {
        return;
    };
    if !start.adopts_when_cancelled() || !strips.iter().any(|strip| tiled_in(strip, removed.entity))
    {
        return;
    }
    let size = window.frame().size();
    if bounds.0 != size {
        bounds.0 = size;
    }
}

type Presented<'w, 's> = Query<
    'w,
    's,
    (
        &'static PresentedOrigin,
        Option<&'static ResizeMarker>,
        Option<&'static RepositionMarker>,
        Has<VerifyWindowSize>,
        Option<&'static NativeResizeStart>,
    ),
>;

#[derive(SystemParam)]
pub struct TilingRestore<'w, 's> {
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    presented: Presented<'w, 's>,
    gesture: Res<'w, PointerResize>,
    drag: Res<'w, DragState>,
    dropped: Res<'w, DroppedWindow>,
    time: Res<'w, Time>,
}

pub enum NativeFrame {
    Ordinary,
    Moved,
    Deferred,
    Restored(Option<i32>),
    Settled,
    Refused(IVec2),
    KeptRefusal,
}

struct TileSnapFlags {
    tile: bool,
    third_tile: bool,
    matches_third_rect: bool,
}

struct ObserveInput<'a> {
    entity: Entity,
    frame: IRect,
    managed: IRect,
    origin: IVec2,
    margins: Margins,
    now: Duration,
    strip_x: Option<i32>,
    resize: Option<&'a ResizeMarker>,
    reposition: Option<&'a RepositionMarker>,
    verifying: bool,
    moving: bool,
    snap: TileSnapFlags,
}

impl ObserveInput<'_> {
    fn engine(&self) -> bool {
        self.resize.is_some() || self.verifying
    }
}

impl TilingRestore<'_, '_> {
    /// Whether the user is resizing `entity` by an edge with the pointer.
    pub fn user_resizes(&self, entity: Entity) -> bool {
        self.gesture.resizes(entity, self.time.elapsed())
    }

    /// Whether `entity` is in an active macOS tile-restore hold and `frame`
    /// matches a macOS native half/quarter/fill tile rectangle.
    pub fn is_macos_tile_hold(&self, entity: Entity, frame: IRect, margins: Margins) -> bool {
        self.presented
            .get(entity)
            .is_ok_and(|(.., start)| start.is_some_and(NativeResizeStart::restores_tile))
            && self.displays.iter().any(|(display, dock)| {
                is_macos_tile(margins.shown(frame), display.visible_bounds(dock))
            })
    }

    /// Whether a title-bar press or drag holds `entity`, itself or as a
    /// native tab of the window it holds. `strip` is the strip that holds
    /// `entity`.
    fn drags(&self, entity: Entity, strip: Option<&LayoutStrip>) -> bool {
        let Some(dragged) = self.drag.held_window() else {
            return false;
        };
        dragged == entity
            || strip
                .and_then(|strip| strip.tab_group(dragged))
                .is_some_and(|tabs| tabs.contains(&entity))
    }

    pub fn due(&self, entity: Entity, strip: Option<&LayoutStrip>) -> bool {
        let now = self.time.elapsed();
        self.presented
            .get(entity)
            .is_ok_and(|(_, resize, reposition, verifying, start)| {
                start.is_some_and(|start| {
                    start.due(now) && !Self::blocks(start, now, resize, reposition, verifying)
                })
            })
            && !self.drags(entity, strip)
    }

    fn blocks(
        start: &NativeResizeStart,
        now: Duration,
        resize: Option<&ResizeMarker>,
        reposition: Option<&RepositionMarker>,
        verifying: bool,
    ) -> bool {
        match start.settlement(now) {
            Some(Settlement::Refused) => {
                resize.is_some_and(|resize| resize.0 != start.size)
                    || reposition.is_some_and(|reposition| reposition.0 != start.origin)
            }
            _ => resize.is_some() || reposition.is_some() || verifying,
        }
    }

    pub fn observe(
        &self,
        entity: Entity,
        frame: IRect,
        managed: IRect,
        strip: Option<(&LayoutStrip, i32)>,
        margins: Margins,
        commands: &mut Commands,
    ) -> NativeFrame {
        let now = self.time.elapsed();
        let Ok((origin, resize, reposition, verifying, start)) = self.presented.get(entity) else {
            return NativeFrame::Ordinary;
        };
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            return NativeFrame::Ordinary;
        };
        if self.gesture.resizes(entity, now) {
            if start.is_some() {
                entity_commands.try_remove::<NativeResizeStart>();
            }
            return NativeFrame::Ordinary;
        }
        let engine = resize.is_some() || verifying;
        // Right after a drop, a new size is a snapping app's tile, unless
        // it is the app applying the engine's own resize or emitting a late
        // resize echo at the landed slot's origin (not matching a third-party
        // thirds snap rectangle).
        let echo_at_slot =
            !engine && (frame.min - managed.min).abs().max_element() <= RESIZE_STEP_TOLERANCE;
        let matches_third_rect = !engine
            && frame.size() != managed.size()
            && self.displays.iter().any(|(display, dock)| {
                is_third_tile(margins.shown(frame), display.visible_bounds(dock))
            });
        let third_tile = echo_at_slot
            && matches_third_rect
            && self.dropped.snaps(entity, now, frame.size(), None);
        let target =
            (engine || echo_at_slot).then(|| resize.map_or(managed.size(), |resize| resize.0));
        let tile = self.is_tile(entity, frame, managed, target, margins);
        let strip_x = strip.map(|(_, x)| x);
        let moving = reposition.is_some() || self.drags(entity, strip.map(|(strip, _)| strip));
        if let Some(refused) = start.and_then(NativeResizeStart::refused) {
            if engine {
                return NativeFrame::Deferred;
            }
            if refused == frame {
                return NativeFrame::KeptRefusal;
            }
            entity_commands.try_remove::<NativeResizeStart>();
        }
        let obs = ObserveInput {
            entity,
            frame,
            managed,
            origin: origin.0,
            margins,
            now,
            strip_x,
            resize,
            reposition,
            verifying,
            moving,
            snap: TileSnapFlags {
                tile,
                third_tile,
                matches_third_rect,
            },
        };
        let Some(&start) = start.filter(|start| start.refused().is_none()) else {
            return Self::observe_fresh_frame(&obs, commands);
        };
        // The app caught up with the engine's writes (or a transient echo cleared).
        if matches!(start.phase, Phase::Observing { .. }) && frame == managed {
            entity_commands.try_remove::<NativeResizeStart>();
            return NativeFrame::Moved;
        }
        self.observe_active_resize(start, &obs, commands)
    }

    fn observe_fresh_frame(obs: &ObserveInput<'_>, commands: &mut Commands) -> NativeFrame {
        if obs.frame == obs.managed {
            return NativeFrame::Moved;
        }
        let slot = NativeResizeStart::new(
            obs.origin,
            obs.resize.map_or(obs.managed.size(), |resize| resize.0),
            None,
            Phase::Holding {
                until: obs.now + TILE_RESTORE_HOLD,
            },
        );
        if obs.snap.tile && obs.frame != slot.slot() {
            let slot = NativeResizeStart {
                tile: Some(obs.frame.size()),
                ..slot
            };
            return Self::restore(obs.entity, slot, commands);
        }
        if obs.resize.is_some() {
            return NativeFrame::Ordinary;
        }
        // Even while the engine still checks the size.
        if obs.frame.size() == obs.managed.size() {
            return NativeFrame::Moved;
        }
        if obs.verifying {
            return NativeFrame::Ordinary;
        }
        let mut observing = NativeResizeStart::new(
            obs.origin,
            obs.managed.size(),
            obs.strip_x,
            Phase::Observing {
                frame: obs.frame,
                changed: obs.now,
                echo: obs.moving.then_some(obs.now),
            },
        );
        observing.snap_candidate = obs.snap.third_tile;
        if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
            entity_commands.try_insert(observing);
        }
        NativeFrame::Deferred
    }

    fn observe_refused_settlement(
        start: NativeResizeStart,
        obs: &ObserveInput<'_>,
        commands: &mut Commands,
    ) -> NativeFrame {
        if Self::blocks(&start, obs.now, obs.resize, obs.reposition, obs.verifying)
            || (obs.verifying && start.misses_only_height(obs.frame))
        {
            return NativeFrame::Deferred;
        }
        let tile = obs.snap.tile || start.tile == Some(obs.frame.size());
        if let Some(again) = start.retile(tile, obs.frame, obs.now) {
            return Self::restore(obs.entity, again, commands);
        }
        if let Some((waiting, write)) = start.catching_up(obs.frame, obs.now) {
            if write {
                return Self::restore(obs.entity, waiting, commands);
            }
            if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
                entity_commands.try_insert(waiting);
            }
            return NativeFrame::Deferred;
        }
        if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
            entity_commands.try_remove::<(ResizeMarker, RepositionMarker, VerifyWindowSize)>();
            entity_commands.try_insert(start.with_phase(Phase::Refused { frame: obs.frame }));
        }
        NativeFrame::Refused(start.size)
    }

    fn observe_active_resize(
        &self,
        start: NativeResizeStart,
        obs: &ObserveInput<'_>,
        commands: &mut Commands,
    ) -> NativeFrame {
        let settlement = start.settlement(obs.now);
        if !matches!(settlement, Some(Settlement::Refused))
            && let Some(again) = start.again(obs.snap.tile, obs.frame, obs.now)
        {
            return Self::restore(obs.entity, again, commands);
        }
        match settlement {
            Some(Settlement::Refused) => {
                return Self::observe_refused_settlement(start, obs, commands);
            }
            _ if obs.resize.is_none()
                && !obs.moving
                && matches!(start.phase, Phase::Holding { .. }) =>
            {
                let shown = start.shown(obs.frame, obs.now);
                if !obs.verifying && shown.rewrites(obs.now) {
                    let written = NativeResizeStart {
                        written: Some(obs.frame),
                        ..shown
                    };
                    return Self::restore(obs.entity, written, commands);
                }
                if shown.beside != start.beside
                    && let Ok(mut entity_commands) = commands.get_entity(obs.entity)
                {
                    entity_commands.try_insert(shown);
                }
                return NativeFrame::Deferred;
            }
            _ if obs.engine() || obs.moving || matches!(start.phase, Phase::Holding { .. }) => {
                if obs.moving
                    && let Phase::Observing {
                        frame,
                        changed,
                        echo: None,
                    } = start.phase
                    && let Ok(mut entity_commands) = commands.get_entity(obs.entity)
                {
                    entity_commands.try_insert(start.with_phase(Phase::Observing {
                        frame,
                        changed,
                        echo: Some(obs.now),
                    }));
                }
                return NativeFrame::Deferred;
            }
            None if start.reasserts(obs.now)
                && matches!(start.phase, Phase::Observing { frame: seen, .. } if seen == obs.frame) =>
            {
                if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
                    entity_commands.try_insert(NativeResizeStart {
                        phase: Phase::Observing {
                            frame: obs.frame,
                            changed: obs.now,
                            echo: start.echo(),
                        },
                        reasserted: true,
                        ..start
                    });
                }
                commands.reposition_entity(obs.entity, obs.managed.min);
                commands.resize_entity(obs.entity, obs.managed.size());
                return NativeFrame::Deferred;
            }
            Some(Settlement::Adopt(seen)) if seen == obs.frame => {
                if !kept_an_edge(start.slot(), obs.frame)
                    || (start.snap_candidate && obs.frame.size() != obs.managed.size())
                {
                    let hold = start.with_phase(Phase::Holding {
                        until: obs.now + TILE_RESTORE_HOLD,
                    });
                    return Self::restore(obs.entity, hold, commands);
                }
                if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
                    entity_commands.try_remove::<NativeResizeStart>();
                }
                return NativeFrame::Settled;
            }
            _ => {}
        }
        self.record_observing_change(start, obs, commands);
        NativeFrame::Deferred
    }

    fn record_observing_change(
        &self,
        start: NativeResizeStart,
        obs: &ObserveInput<'_>,
        commands: &mut Commands,
    ) {
        if matches!(start.phase, Phase::Observing { frame: seen, .. } if seen == obs.frame) {
            return;
        }
        let one_pt_jitter = matches!(
            start.phase,
            Phase::Observing { frame: seen, .. }
                | Phase::Settling {
                    settlement: Settlement::Adopt(seen),
                    ..
                }
                if (obs.frame.min - seen.min).abs().max_element() <= 1
                    && (obs.frame.max - seen.max).abs().max_element() <= 1
        );
        let within_third_jitter = !obs.engine()
            && obs.frame.size() != obs.managed.size()
            && one_pt_jitter
            && self.displays.iter().any(|(display, dock)| {
                is_third_tile_within(
                    obs.margins.shown(obs.frame),
                    display.visible_bounds(dock),
                    TILE_TOLERANCE + 1,
                )
            });
        if let Ok(mut entity_commands) = commands.get_entity(obs.entity) {
            entity_commands.try_insert(NativeResizeStart {
                phase: Phase::Observing {
                    frame: obs.frame,
                    changed: obs.now,
                    echo: start.echo().or(obs.moving.then_some(obs.now)),
                },
                snap_candidate: obs.snap.third_tile
                    || (start.snap_candidate
                        && (obs.snap.matches_third_rect || within_third_jitter)),
                ..start
            });
        }
    }

    fn is_tile(
        &self,
        entity: Entity,
        frame: IRect,
        managed: IRect,
        target: Option<IVec2>,
        margins: Margins,
    ) -> bool {
        let now = self.time.elapsed();
        self.displays.iter().any(|(display, dock)| {
            is_macos_tile(margins.shown(frame), display.visible_bounds(dock))
        }) || (frame.size() != managed.size()
            && self.dropped.snaps(entity, now, frame.size(), target))
    }

    /// Checks whether a window whose `NativeResizeStart` was just superseded by
    /// a sibling's same-pass widening is itself refusing that original restore
    /// in this same update. Non-refusal frames preserve move-only outcomes
    /// (`NativeFrame::Moved`, or `NativeFrame::Ordinary` when no active native
    /// resize exists) so cross-display moves still trigger a Space membership
    /// refresh while keeping the queued widening intact.
    pub fn observe_superseded_refusal(
        &self,
        entity: Entity,
        frame: IRect,
        managed: IRect,
        margins: Margins,
        commands: &mut Commands,
    ) -> NativeFrame {
        let now = self.time.elapsed();
        let Ok((_, resize, reposition, verifying, start)) = self.presented.get(entity) else {
            return NativeFrame::Deferred;
        };
        let fallback = || {
            if frame.size() == managed.size() {
                NativeFrame::Moved
            } else if start.is_none_or(|start| start.refused().is_some()) {
                NativeFrame::Ordinary
            } else {
                NativeFrame::Deferred
            }
        };
        if self.gesture.resizes(entity, now) {
            return fallback();
        }
        let Some(&start) = start.filter(|start| start.refused().is_none()) else {
            return fallback();
        };
        if !matches!(start.settlement(now), Some(Settlement::Refused))
            || Self::blocks(&start, now, resize, reposition, verifying)
            || (verifying && start.misses_only_height(frame))
        {
            return fallback();
        }
        let engine = resize.is_some() || verifying;
        let echo_at_slot =
            !engine && (frame.min - managed.min).abs().max_element() <= RESIZE_STEP_TOLERANCE;
        let target =
            (engine || echo_at_slot).then(|| resize.map_or(managed.size(), |resize| resize.0));
        let tile = self.is_tile(entity, frame, managed, target, margins)
            || start.tile == Some(frame.size());
        if start.retile(tile, frame, now).is_some() || start.catching_up(frame, now).is_some() {
            return fallback();
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<(ResizeMarker, RepositionMarker, VerifyWindowSize)>();
            entity_commands.try_insert(start.with_phase(Phase::Refused { frame }));
        }
        NativeFrame::Refused(start.size)
    }

    pub fn retry(&self, entity: Entity, commands: &mut Commands) {
        let now = self.time.elapsed();
        if let Ok((.., Some(start))) = self.presented.get(entity)
            && let Some(settlement) = start.settlement(now)
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_insert(NativeResizeStart {
                phase: Phase::Settling {
                    settlement,
                    retry: now + NATIVE_RESIZE_SETTLE,
                },
                ..*start
            });
        }
    }

    fn restore(entity: Entity, start: NativeResizeStart, commands: &mut Commands) -> NativeFrame {
        commands.reposition_entity(entity, start.origin);
        commands.resize_entity(entity, start.size);
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(start);
        }
        NativeFrame::Restored(start.strip_x)
    }
}
