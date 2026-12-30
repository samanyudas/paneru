//! Dragging a tiled window by its title bar into a column, or out to a new
//! column, on its own display or another display.
//!
//! The pieces are kept apart so each one can be tested on its own:
//!
//! - [`step`] is the pure drag state machine. It turns one input into the
//!   next [`DragState`] and the effects to apply.
//! - [`hit_test`] is the pure drop rule. It turns a [`LayoutSnapshot`] and a
//!   pointer into a [`DropTarget`].
//! - [`drag_events`] feeds platform events to [`step`] and applies its
//!   effects to the [`LayoutStrip`].
//!
pub mod tiling;
#[cfg(any(test, feature = "test-support"))]
pub use tiling::is_macos_tile;
pub use tiling::{NativeFrame, NativeResizeStart, PointerResize, TilingRestore, tiled_in};

use std::cell::OnceCell;
use std::ops::Range;
use std::time::Duration;

use bevy::app::{App, Plugin, PostUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _};
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Changed, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::common_conditions::{
    not, on_message, resource_changed, resource_exists, resource_exists_and_changed,
};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{Commands, NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::math::{BVec2, IRect, IVec2};
use bevy::time::Time;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::debug;

use crate::config::Config;
use crate::ecs::display::{DisplayMoves, Placement};
use crate::ecs::layout::{
    Column, FALLBACK_TOP_BAR_HEIGHT, LayoutStrip, RestoreTo, effective_stack_limit, origin_exposing,
};
use crate::ecs::maximize::restore_tiled;
use crate::ecs::native_membership::NativeMembership;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker, Initializing,
    LayoutPosition, ManualStripOffset, OversizedWidth, Position, PresentedOrigin, RepositionMarker,
    ResizeMarker, Scrolling, SpawnCommandsExt, TopBarHeight, Unmanaged, WidthRatio,
};
use crate::events::{Event, MouseButton};
use crate::manager::{Display, Origin, Size, Window, WindowManager, origin_from};

/// How far the pointer must move from the press before a drag can start.
const DRAG_THRESHOLD: i32 = 4;

/// How far the window's move may differ from the pointer's on each axis and
/// still count as the window following the pointer.
const MOVE_TOLERANCE: i32 = 8;

/// How far a window held at a screen edge must move on its free axis to
/// confirm a drag from that axis alone. Three times [`MOVE_TOLERANCE`], so the
/// match cannot come from the tolerance band alone: a window that barely
/// moves, or moves on its own, stays within that band and confirms nothing.
const STRONG_MOVE: i32 = 3 * MOVE_TOLERANCE;

/// How long the pointer may move past the threshold with no matching window
/// move before the press stops being a possible drag.
const CONFIRM_WINDOW: Duration = Duration::from_millis(250);

/// How long after a drop the dropped window stays watched.
const SETTLE_WINDOW: Duration = Duration::from_millis(600);

/// How long after a drop a macOS tile of the dropped window takes back the
/// drop. macOS applies a tile a few hundred milliseconds after the release.
const TILED_DROP_WINDOW: Duration = Duration::from_secs(1);

/// The most pointer samples a press keeps to match a late window move.
const MAX_SAMPLES: usize = 32;

/// How long the window server must keep reporting the left button up before
/// a press or drag counts as released. The tap can deliver the release a
/// little after the button state changes, so a shorter wait would cancel
/// drops still in flight.
pub const RELEASE_GRACE: Duration = Duration::from_millis(250);

/// The longest a press that never became a drag holds its window, even while
/// the button reads as down. A real drag moves its window within the confirm
/// window, so a hold this long is a stuck button state or a lost release.
/// Ten seconds leaves room for a user who holds a title bar before moving,
/// while a stuck button state still cannot hold a window forever.
const PRESS_LIMIT: Duration = Duration::from_secs(10);

pub type DisplayId = CGDirectDisplayID;

/// Where the windows of the dragged window's layout are, in screen points,
/// taken from the layout rather than live frames, so the dragged window does
/// not hide its own slot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutSnapshot {
    pub managed_strip_displays: Vec<DisplaySnap>,
}

impl LayoutSnapshot {
    /// The display under `pointer`. Displays that touch share an edge row or
    /// column, which belongs to the display it starts, so a display's far
    /// edges count for it only where no other display starts.
    pub fn display_under(&self, pointer: IVec2) -> Option<&DisplaySnap> {
        self.managed_strip_displays
            .iter()
            .filter(|display| display.bounds.contains(pointer))
            .min_by_key(|display| {
                u8::from(pointer.x == display.bounds.max.x)
                    + u8::from(pointer.y == display.bounds.max.y)
            })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplaySnap {
    pub id: DisplayId,
    /// The whole display, which decides which display the pointer is on.
    pub bounds: IRect,
    /// The part of the display the layout uses.
    pub viewport: IRect,
    /// The strip's columns, left to right, including ones scrolled away.
    pub columns: Vec<ColumnSnap>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSnap {
    /// The column's index in its strip.
    pub index: usize,
    pub x: Range<i32>,
    /// One band per stack item, top to bottom.
    pub bands: Vec<Band>,
    pub kind: ColumnKind,
}

/// The visible part of one stack item: from its top bar down to the next
/// item's top, or to the bottom of the viewport for the last one. A native
/// tab group is one item, so it lists every tab.
#[derive(Clone, Debug, PartialEq)]
pub struct Band {
    pub windows: Vec<Entity>,
    pub y: Range<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    Tiled,
    Fullscreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The column already holds as many windows as the stack limit allows.
    StackFull,
    /// A fullscreen column holds only its own window.
    Fullscreen,
}

/// What a drop at the pointer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTarget {
    /// Into column `column`, `slot` items from the top among its other items.
    IntoColumn {
        display: DisplayId,
        column: usize,
        slot: usize,
    },
    /// To a new column at gap `index`, where gap 0 is before the first column.
    NewColumn { display: DisplayId, index: usize },
    /// Nowhere: the window returns to its place.
    Refused { reason: Refusal, display: DisplayId },
    /// Back to its own place, which changes nothing.
    Home,
}

impl ColumnSnap {
    fn holds(&self, entity: Entity) -> bool {
        self.bands.iter().any(|band| band.windows.contains(&entity))
    }
}

/// The drop target for `dragged` with the pointer at `pointer`. `limit` gives
/// the stack limit of each display.
pub fn hit_test(
    snapshot: &LayoutSnapshot,
    dragged: Entity,
    pointer: IVec2,
    limit: impl Fn(DisplayId) -> usize,
) -> DropTarget {
    let Some(display) = snapshot.display_under(pointer) else {
        return DropTarget::Home;
    };
    // A window alone in its column, or a native tab group alone in it,
    // already is a column of its own.
    let lone = display
        .columns
        .iter()
        .find(|column| column.holds(dragged) && column.bands.len() == 1)
        .map(|column| column.index);

    let target = match display
        .columns
        .iter()
        .find(|column| column.x.contains(&pointer.x))
    {
        Some(column) => column_target(display.id, column, dragged, pointer, limit(display.id)),
        None => DropTarget::NewColumn {
            display: display.id,
            index: gap_at(&display.columns, pointer.x),
        },
    };
    match (target, lone) {
        (DropTarget::IntoColumn { column, .. }, Some(own)) if column == own => DropTarget::Home,
        (DropTarget::NewColumn { index, .. }, Some(own)) if index == own || index == own + 1 => {
            DropTarget::Home
        }
        (target, _) => target,
    }
}

/// The drop target with the pointer at `pointer`, over `column`.
fn column_target(
    display: DisplayId,
    column: &ColumnSnap,
    dragged: Entity,
    pointer: IVec2,
    limit: usize,
) -> DropTarget {
    let own = column.holds(dragged);
    // Over its own column a window only reorders its stack, so a window
    // grabbed near either end of its top bar and dragged straight down does
    // not leave the stack.
    let quarter = (column.x.end - column.x.start) / 4;
    if !own && pointer.x < column.x.start + quarter {
        return DropTarget::NewColumn {
            display,
            index: column.index,
        };
    }
    if !own && pointer.x >= column.x.end - quarter {
        return DropTarget::NewColumn {
            display,
            index: column.index + 1,
        };
    }
    if column.kind == ColumnKind::Fullscreen && !own {
        return DropTarget::Refused {
            reason: Refusal::Fullscreen,
            display,
        };
    }
    // A reorder within its own stack never adds a window.
    if !own && column.bands.len() + 1 > limit {
        return DropTarget::Refused {
            reason: Refusal::StackFull,
            display,
        };
    }
    let slot = column
        .bands
        .iter()
        .filter(|band| !band.windows.contains(&dragged))
        .filter(|band| i32::midpoint(band.y.start, band.y.end) < pointer.y)
        .count();
    DropTarget::IntoColumn {
        display,
        column: column.index,
        slot,
    }
}

/// The gap the pointer at `x` in empty space opens: the nearest strip end,
/// or the gap it sits in between two columns.
fn gap_at(columns: &[ColumnSnap], x: i32) -> usize {
    columns
        .iter()
        .find(|column| x < column.x.start)
        .map_or_else(
            || columns.last().map_or(0, |column| column.index + 1),
            |column| column.index,
        )
}

/// How thick an insertion line is, in points.
pub const INSERTION_LINE: i32 = 3;

/// The size of the refusal symbol, in points.
pub const REFUSAL_SYMBOL: i32 = 22;

/// Where the refusal symbol sits from the pointer, down and to the right,
/// like the badge of a cursor.
pub const REFUSAL_OFFSET: IVec2 = IVec2::new(14, 14);

/// What the drag overlay draws, in screen points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayShape {
    /// An insertion line where a release would put the window.
    Line(IRect),
    /// The `nosign` symbol in this square, beside the pointer, for a drop
    /// that would be refused.
    Refusal(IRect),
}

/// Which side of the display a vertical drop edge sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlowSide {
    /// Left side of the display; glow feathers rightward into the viewport.
    Left,
    /// Right side of the display; glow feathers leftward into the viewport.
    Right,
}

/// Proximity-driven edge gradient cue shown along the left or right side of a
/// display when dragging toward off-screen columns on that side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeGlow {
    /// The vertical display edge rectangle, in absolute screen points.
    pub edge: IRect,
    /// Pointer Y coordinate clamped to the display viewport, anchoring the
    /// brightest part of the gradient to the user's cursor height.
    pub focus_y: i32,
    /// Which side of the display the gradient feathers inward from.
    pub side: GlowSide,
    /// Continuous nearness in `0.0..=1.0` (0.0 at the outer ramp edge, 1.0
    /// right at the display edge): lighter when far, darker when near.
    pub intensity: f32,
}

/// Horizontal distance (in points) from a display's left or right edge within
/// which the edge-switch gradient fades in and deepens as the pointer nears
/// the edge.
const EDGE_GLOW_REACH: i32 = 260;

/// What the overlay shows for `state`: where a release would land, the
/// refusal symbol, or nothing.
pub fn overlay_shape(state: &DragState, snapshot: &LayoutSnapshot) -> Option<OverlayShape> {
    let DragState::Dragging(drag) = state else {
        return None;
    };
    let display_of = |id: DisplayId| {
        snapshot
            .managed_strip_displays
            .iter()
            .find(|display| display.id == id)
    };
    match drag.target {
        DropTarget::IntoColumn {
            display,
            column,
            slot,
        } => {
            let display = display_of(display)?;
            let column = display.columns.iter().find(|snap| snap.index == column)?;
            let mut others = column
                .bands
                .iter()
                .filter(|band| !band.windows.contains(&drag.window));
            // The gap above the `slot`-th other item, or below the last.
            let y = match others.nth(slot) {
                Some(band) => band.y.start,
                None => column.bands.last()?.y.end,
            };
            // Only the part of the column on screen.
            let x = column.x.start.max(display.viewport.min.x)
                ..column.x.end.min(display.viewport.max.x);
            if x.is_empty() {
                return None;
            }
            let y = line_across(y, display.viewport.min.y..display.viewport.max.y)?;
            Some(OverlayShape::Line(IRect::new(
                x.start, y.start, x.end, y.end,
            )))
        }
        DropTarget::NewColumn { display, index } => {
            let display = display_of(display)?;
            Some(OverlayShape::Line(new_column_line(display, index)?))
        }
        DropTarget::Refused { .. } => {
            let corner = drag.pointer + REFUSAL_OFFSET;
            Some(OverlayShape::Refusal(IRect::from_corners(
                corner,
                corner + IVec2::splat(REFUSAL_SYMBOL),
            )))
        }
        DropTarget::Home => None,
    }
}

/// Computes the display-edge proximity gradient for `state`.
///
/// Shows only along the left or right physical side of the display when
/// off-screen columns actually exist on that side (so you can tell whether you
/// can scroll or switch further left/right), and ramps continuously from `0.0`
/// (far) to `1.0` (right at the display edge). Never shows between windows in
/// the middle of the display or when already at the end of the strip.
#[expect(
    clippy::cast_precision_loss,
    reason = "screen coordinates and counts fit well within floating-point precision"
)]
pub fn edge_glow(state: &DragState, snapshot: &LayoutSnapshot) -> Option<EdgeGlow> {
    let DragState::Dragging(drag) = state else {
        return None;
    };
    let display = snapshot.display_under(drag.pointer)?;
    let (bounds, viewport) = (display.bounds, display.viewport);
    let other_window = |col: &ColumnSnap| !col.holds(drag.window) || col.bands.len() > 1;
    let has_left = display
        .columns
        .iter()
        .any(|col| other_window(col) && col.x.start < viewport.min.x);
    let has_right = display
        .columns
        .iter()
        .any(|col| other_window(col) && col.x.end > viewport.max.x);

    let reach = EDGE_GLOW_REACH;
    let left_prox = if has_left {
        let dist = (drag.pointer.x - bounds.min.x).max(0);
        if dist < reach {
            1.0 - (dist as f32 / reach as f32)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let right_prox = if has_right {
        let dist = (bounds.max.x - drag.pointer.x).max(0);
        if dist < reach {
            1.0 - (dist as f32 / reach as f32)
        } else {
            0.0
        }
    } else {
        0.0
    };

    let (side, intensity, edge_x) = if left_prox >= right_prox && left_prox > 0.0 {
        (GlowSide::Left, left_prox, bounds.min.x)
    } else if right_prox > 0.0 {
        (GlowSide::Right, right_prox, bounds.max.x)
    } else {
        return None;
    };
    let x = line_across(edge_x, bounds.min.x..bounds.max.x)?;
    let edge = IRect::new(x.start, viewport.min.y, x.end, viewport.max.y);
    let focus_y = drag.pointer.y.clamp(viewport.min.y, viewport.max.y);
    Some(EdgeGlow {
        edge,
        focus_y,
        side,
        intensity: intensity.clamp(0.0, 1.0),
    })
}

/// The vertical insertion bar rect for a new column at gap `index` on `display`.
fn new_column_line(display: &DisplaySnap, index: usize) -> Option<IRect> {
    let at = |idx| display.columns.iter().find(|snap| snap.index == idx);
    let before = index.checked_sub(1).and_then(at).map(|snap| snap.x.end);
    let after = at(index).map(|snap| snap.x.start);
    let x = match (before, after) {
        (Some(before), Some(after)) => i32::midpoint(before, after),
        (Some(edge), None) | (None, Some(edge)) => edge,
        (None, None) if display.columns.is_empty() => display.viewport.min.x,
        (None, None) => return None,
    };
    let x = line_across(x, display.viewport.min.x..display.viewport.max.x)?;
    let viewport = display.viewport;
    Some(IRect::new(x.start, viewport.min.y, x.end, viewport.max.y))
}

/// The span of an insertion line centered on `at`, moved inside `within` so a
/// line at a screen edge stays whole and on screen. `None` when `within` is
/// too short to hold a whole line.
fn line_across(at: i32, within: Range<i32>) -> Option<Range<i32>> {
    if within.end - within.start < INSERTION_LINE {
        return None;
    }
    let start = (at - INSERTION_LINE / 2).clamp(within.start, within.end - INSERTION_LINE);
    Some(start..start + INSERTION_LINE)
}

/// The window a press landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PressedWindow {
    pub entity: Entity,
    pub frame: IRect,
    pub top_bar_height: i32,
    /// Whether the window is in a strip, rather than floating.
    pub tiled: bool,
    /// Per axis, whether the window's frame touches a display edge on that
    /// axis, so macOS can hold the window on it while the pointer moves.
    pub screen_edges: BVec2,
    /// Whether the press is on an edge of the window's visible frame, where
    /// it can resize the window, as [`PointerResize`] tracks it.
    pub on_resize_edge: bool,
}

/// One thing that happened, as the drag state machine sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragInput {
    Down {
        point: IVec2,
        button: MouseButton,
        window: Option<PressedWindow>,
    },
    /// The pointer moved with the left button held.
    Dragged {
        point: IVec2,
    },
    /// The left button was released.
    Up {
        point: IVec2,
    },
    /// The pointer moved with no button held.
    Moved {
        point: IVec2,
    },
    /// A window moved, and `frame` is where it is now.
    WindowMoved {
        window: Entity,
        frame: IRect,
    },
    WindowResized {
        window: Entity,
    },
    /// A periodic check while a window is held, with whether the window
    /// server sees the left button down.
    Tick {
        button_down: bool,
    },
    /// A window is no longer managed, or no longer exists.
    WindowGone {
        window: Entity,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Press {
    pub window: Entity,
    pub point: IVec2,
    /// The window's frame when it was pressed.
    pub frame: IRect,
    /// Recent pointer positions, so a window move that lags behind the
    /// pointer still matches where the pointer was.
    pub samples: Vec<IVec2>,
    /// When the pointer first moved past the drag threshold.
    pub moved_at: Option<Duration>,
    /// How far the window had moved from `frame` at its latest move.
    pub window_moved: Option<IVec2>,
    /// When the button first read as up, if it reads up now.
    pub button_up_since: Option<Duration>,
    /// Per axis, whether a display edge can hold the window on that axis.
    pub screen_edges: BVec2,
    /// Whether the press can resize the window by an edge.
    pub on_resize_edge: bool,
    /// When the button went down.
    pub at: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drag {
    pub window: Entity,
    pub pointer: IVec2,
    /// What a release here would do.
    pub target: DropTarget,
    /// When the button first read as up, if it reads up now.
    pub button_up_since: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settle {
    pub window: Entity,
    pub deadline: Duration,
}

/// Where a title-bar drag of a tiled window stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Resource)]
pub enum DragState {
    #[default]
    Idle,
    /// The left button went down in a tiled window's top bar.
    Pressed(Press),
    /// The button was released before its window move was confirmed.
    Released { press: Press, point: IVec2 },
    /// The window did not follow the pointer, and the button may still be
    /// down. macOS may still be dragging the window, so the press keeps it
    /// until the release, and only then does the window go back to its slot.
    Unconfirmed(Press),
    /// The window follows the pointer.
    Dragging(Drag),
    /// A drop just happened.
    Settling(Settle),
}

impl DragState {
    /// Whether a title-bar drag is actively moving a window.
    pub fn is_dragging(&self) -> bool {
        matches!(self, Self::Dragging(_))
    }

    /// Whether a press or drag holds a window, so nothing else should move
    /// it.
    pub fn holds_window(&self) -> bool {
        matches!(
            self,
            Self::Pressed(_) | Self::Released { .. } | Self::Unconfirmed(_) | Self::Dragging(_)
        )
    }

    /// The window a press or drag holds.
    pub fn held_window(&self) -> Option<Entity> {
        self.holds_window().then(|| self.window()).flatten()
    }

    /// The window a press, drag, or settling drop is about.
    pub fn window(&self) -> Option<Entity> {
        match self {
            Self::Idle => None,
            Self::Pressed(press) | Self::Released { press, .. } | Self::Unconfirmed(press) => {
                Some(press.window)
            }
            Self::Dragging(drag) => Some(drag.window),
            Self::Settling(settle) => Some(settle.window),
        }
    }

    /// The window just dropped, while it settles.
    pub fn settling_window(&self) -> Option<Entity> {
        match self {
            Self::Settling(settle) => Some(settle.window),
            _ => None,
        }
    }
}

/// Draws the drag feedback on screen. The app uses
/// [`DragOverlay`](crate::overlay::DragOverlay), and tests record the calls.
pub trait DragOverlayApi {
    /// Shows an insertion line in `line`, in absolute screen points, drawn in
    /// `color`.
    fn show_line(&mut self, line: IRect, color: (f64, f64, f64));
    /// Updates the independent display-edge proximity aura (`None` fades it out).
    fn set_glow(&mut self, glow: Option<EdgeGlow>, color: (f64, f64, f64));
    /// Shows the refusal symbol in `square`, in absolute screen points.
    fn show_refusal(&mut self, square: IRect);
    fn hide(&mut self);
    /// Closes every overlay window at once, so the next show builds them
    /// again for the screens as they are then.
    fn remove(&mut self);
}

/// The drag overlay the engine draws with, as a non-send resource.
pub struct DragOverlayHandle(pub Box<dyn DragOverlayApi>);

/// The shape the drag overlay shows now, its proximity glow, and its most
/// recent line color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct DragFeedback {
    pub shape: Option<OverlayShape>,
    pub glow: Option<EdgeGlow>,
    line_color: (f64, f64, f64),
}

/// The strip and sizes a drop replaced, kept for a moment after the drop.
/// If macOS tiles the dropped window instead, the drop is undone, so the
/// window goes back to its place in the layout.
#[derive(Default, Resource)]
pub struct DropUndo {
    pending: Option<Undo>,
    /// True during the frame `pending` was just armed, so `undo_tiled_drop`
    /// running after `drag_events` does not act before `supersede_native_resize`
    /// commands flush.
    fresh: bool,
    /// Pre-drag strip position captured before `drag_edge_scroll` can move
    /// the strip, keyed by `(window, strip)`.
    drag_strip: Option<(Entity, Entity, Origin)>,
}

impl DropUndo {
    fn clear(&mut self) {
        self.pending = None;
        self.fresh = false;
    }

    fn needs_snapshot(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|undo| undo.after_sizes.is_none())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

struct Undo {
    window: Entity,
    until: Duration,
    /// True once `undo_tiled_drop` observed a qualifying snap before `until`,
    /// so an unconfirmed click hold past `until` does not drop the queued undo.
    qualified: bool,
    strip: Entity,
    layout: LayoutStrip,
    after_layout: Option<LayoutStrip>,
    /// Post-layout effective sizes `(entity, size, oversized)` captured once the
    /// drop's layout pass finishes, so any later resize, width/height command,
    /// or native size adoption invalidates the undo centrally.
    after_sizes: Option<Vec<(Entity, Size, bool)>>,
    sizes: Vec<(Entity, IVec2, Option<f64>)>,
    /// The window's layout position inside `layout` before the drop.
    layout_position: Origin,
    /// The strip's position before the drag (before any edge-scroll).
    strip_position: Origin,
}

/// What the ECS side has to do after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragEffect {
    /// Apply a drop of `window` at `target`.
    Drop { window: Entity, target: DropTarget },
}

/// The drag state after `input` arrives at `now`. `hit` gives the drop
/// target for a window and pointer.
pub fn step(
    state: DragState,
    input: DragInput,
    now: Duration,
    hit: &dyn Fn(Entity, IVec2) -> DropTarget,
) -> (DragState, Vec<DragEffect>) {
    let state = match state {
        DragState::Settling(settle) if now >= settle.deadline => DragState::Idle,
        state => state,
    };
    if let DragInput::Down {
        point,
        button,
        window,
    } = input
        && button == MouseButton::Left
    {
        // A press always starts afresh. One that arrives mid-drag means the
        // release was lost, so the dragged window goes home first.
        let effects = match state {
            DragState::Dragging(drag) => vec![DragEffect::Drop {
                window: drag.window,
                target: DropTarget::Home,
            }],
            _ => vec![],
        };
        return (press(point, button, window, now), effects);
    }

    match (state, input) {
        // Nothing is left to place, so nothing is dropped.
        (state, DragInput::WindowGone { window }) if state.window() == Some(window) => {
            (DragState::Idle, vec![])
        }
        (DragState::Pressed(press), DragInput::Up { point })
            if press
                .moved_at
                .is_some_and(|at| now.saturating_sub(at) <= CONFIRM_WINDOW) =>
        {
            (DragState::Released { press, point }, vec![])
        }
        (DragState::Released { press, point }, input) => {
            if press
                .moved_at
                .is_none_or(|at| now.saturating_sub(at) > CONFIRM_WINDOW)
            {
                return (DragState::Idle, vec![]);
            }
            // The release point stays fixed while native movement catches up.
            if !matches!(
                input,
                DragInput::WindowMoved { .. } | DragInput::WindowResized { .. }
            ) {
                return (DragState::Released { press, point }, vec![]);
            }
            match pressed(press, input, now, hit) {
                DragState::Dragging(drag) => {
                    step(DragState::Dragging(drag), DragInput::Up { point }, now, hit)
                }
                DragState::Pressed(press) => (DragState::Released { press, point }, vec![]),
                // The button is already up, so nothing holds the window.
                DragState::Unconfirmed(_) => (DragState::Idle, vec![]),
                next => (next, vec![]),
            }
        }
        (DragState::Unconfirmed(press), input) => (unconfirmed(press, input, now), vec![]),
        (DragState::Pressed(mut press), DragInput::Tick { button_down }) => {
            if press_ended(&mut press, button_down, now) {
                (DragState::Idle, vec![])
            } else {
                (DragState::Pressed(press), vec![])
            }
        }
        (DragState::Dragging(mut drag), DragInput::Tick { button_down }) => {
            if let_go(&mut drag.button_up_since, button_down, now) {
                (
                    DragState::Idle,
                    vec![DragEffect::Drop {
                        window: drag.window,
                        target: DropTarget::Home,
                    }],
                )
            } else {
                (DragState::Dragging(drag), vec![])
            }
        }
        (DragState::Pressed(press), input) => (pressed(press, input, now, hit), vec![]),
        (DragState::Dragging(mut drag), DragInput::Dragged { point }) => {
            drag.pointer = point;
            drag.target = hit(drag.window, point);
            drag.button_up_since = None;
            (DragState::Dragging(drag), vec![])
        }
        (DragState::Dragging(drag), DragInput::Up { point }) => (
            DragState::Settling(Settle {
                window: drag.window,
                deadline: now + SETTLE_WINDOW,
            }),
            vec![DragEffect::Drop {
                window: drag.window,
                target: hit(drag.window, point),
            }],
        ),
        // The pointer moving with no button held means the release never
        // reached the tap.
        (DragState::Dragging(drag), DragInput::Moved { .. }) => (
            DragState::Idle,
            vec![DragEffect::Drop {
                window: drag.window,
                target: DropTarget::Home,
            }],
        ),
        (state, _) => (state, vec![]),
    }
}

/// The state a press leaves: [`DragState::Pressed`] for the left button in
/// the top bar of a tiled window, otherwise idle.
fn press(
    point: IVec2,
    button: MouseButton,
    window: Option<PressedWindow>,
    now: Duration,
) -> DragState {
    let Some(window) = window else {
        return DragState::Idle;
    };
    let frame = window.frame;
    let in_top_bar = (frame.min.x..frame.max.x).contains(&point.x)
        && (frame.min.y..frame.min.y + window.top_bar_height).contains(&point.y);
    if button != MouseButton::Left || !window.tiled || !in_top_bar {
        return DragState::Idle;
    }
    DragState::Pressed(Press {
        window: window.entity,
        point,
        frame,
        samples: Vec::new(),
        moved_at: None,
        window_moved: None,
        button_up_since: None,
        screen_edges: window.screen_edges,
        on_resize_edge: window.on_resize_edge,
        at: now,
    })
}

/// The next state of a press waiting for its window to follow the pointer.
///
/// The window follows when one of its moves matches one of the pointer's.
/// The two arrive on separate channels, so either can be ahead: a window
/// read late is already past the pointer samples seen so far, and an app
/// slow to report is behind them. Only the confirm window ends a press whose
/// window never follows.
fn pressed(
    mut press: Press,
    input: DragInput,
    now: Duration,
    hit: &dyn Fn(Entity, IVec2) -> DropTarget,
) -> DragState {
    match input {
        DragInput::Dragged { point } => {
            if press.samples.len() == MAX_SAMPLES {
                press.samples.remove(0);
            }
            press.samples.push(point);
            // A drag event means the button is down.
            press.button_up_since = None;
            if press.moved_at.is_none() && past_threshold(point - press.point) {
                press.moved_at = Some(now);
            }
        }
        DragInput::WindowMoved { window, frame } if window == press.window => {
            let moved = if frame.size() == press.frame.size() {
                frame.min - press.frame.min
            } else if press.on_resize_edge || kept_an_edge(press.frame, frame) {
                // A press on an edge may resize the window, from its center
                // with Option held, and a resize from an edge or a corner
                // keeps the opposite edge in place.
                return DragState::Unconfirmed(press);
            } else {
                // macOS gives a window it tiled its earlier size back as the
                // next title-bar drag starts, and keeps the grabbed point at
                // the same share of the title bar.
                grabbed_point(&press, frame) - press.point
            };
            // An app reporting a move it did not make, or a move too small to
            // tell apart from a click, says nothing about a drag.
            if past_threshold(moved) {
                press.window_moved = Some(moved);
            }
        }
        DragInput::Up { .. } | DragInput::Moved { .. } => return DragState::Idle,
        _ => return DragState::Pressed(press),
    }

    // A window that follows only after the deadline is an app moving it, not
    // the pointer.
    if press
        .moved_at
        .is_some_and(|moved_at| now.saturating_sub(moved_at) > CONFIRM_WINDOW)
    {
        return DragState::Unconfirmed(press);
    }
    let follows = press.window_moved.is_some_and(|moved| {
        press
            .samples
            .iter()
            .any(|sample| follows_pointer(moved, *sample - press.point, press.screen_edges))
    });
    match press.samples.last() {
        Some(pointer) if follows => DragState::Dragging(Drag {
            window: press.window,
            pointer: *pointer,
            target: hit(press.window, *pointer),
            button_up_since: press.button_up_since,
        }),
        _ => DragState::Pressed(press),
    }
}

/// Whether `frame` kept an edge of `pressed` in place on each axis, as a
/// resize from an edge or a corner does.
fn kept_an_edge(pressed: IRect, frame: IRect) -> bool {
    (frame.min.x == pressed.min.x || frame.max.x == pressed.max.x)
        && (frame.min.y == pressed.min.y || frame.max.y == pressed.max.y)
}

/// Where the point grabbed at the press is in `frame`, at the same share of
/// the window's width and the same distance below its top.
fn grabbed_point(press: &Press, frame: IRect) -> IVec2 {
    let width = i64::from(press.frame.width().max(1));
    let along = i64::from(press.point.x - press.frame.min.x);
    let x = along * i64::from(frame.width()) / width;
    IVec2::new(
        frame.min.x + i32::try_from(x).unwrap_or(i32::MAX),
        frame.min.y + (press.point.y - press.frame.min.y),
    )
}

/// Whether a window move of `moved` follows a pointer move of `pointer`.
///
/// Normally the window must match the pointer within [`MOVE_TOLERANCE`] on
/// both axes. A display edge can hold a window on one axis: a window whose
/// left edge is on a display's left edge moves only vertically while the
/// pointer also moves sideways. Only for an axis in `screen_edges`, the
/// other axis alone confirms, when it matches the pointer and moves at least
/// [`STRONG_MOVE`].
fn follows_pointer(moved: IVec2, pointer: IVec2, screen_edges: BVec2) -> bool {
    if !past_threshold(pointer) {
        return false;
    }
    let gap = (pointer - moved).abs();
    let along = |gap: i32, moved: i32| gap <= MOVE_TOLERANCE && moved.abs() >= STRONG_MOVE;
    (gap.x <= MOVE_TOLERANCE && gap.y <= MOVE_TOLERANCE)
        || (screen_edges.x && along(gap.y, moved.y))
        || (screen_edges.y && along(gap.x, moved.x))
}

/// The next state of a press that did not become a drag. It keeps its
/// window until the button is released, or until [`PRESS_LIMIT`].
fn unconfirmed(mut press: Press, input: DragInput, now: Duration) -> DragState {
    match input {
        DragInput::Up { .. } | DragInput::Moved { .. } => DragState::Idle,
        DragInput::Tick { button_down } if press_ended(&mut press, button_down, now) => {
            DragState::Idle
        }
        _ => DragState::Unconfirmed(press),
    }
}

/// Whether a press that is not a drag ends at a read of the button: the
/// button has been let go, or the press has reached [`PRESS_LIMIT`] even
/// with the button reading down.
fn press_ended(press: &mut Press, button_down: bool, now: Duration) -> bool {
    let_go(&mut press.button_up_since, button_down, now)
        || now.saturating_sub(press.at) > PRESS_LIMIT
}

/// Records a read of the button in `up_since`, and returns whether the
/// press or drag has been let go: the button has read as up for the whole
/// grace. A read of the button down starts the grace over. A held button
/// never ends a drag, however long the pointer stays still.
fn let_go(up_since: &mut Option<Duration>, button_down: bool, now: Duration) -> bool {
    if button_down {
        *up_since = None;
        return false;
    }
    let since = *up_since.get_or_insert(now);
    now.saturating_sub(since) > RELEASE_GRACE
}

/// Whether a move of `delta` is more than [`DRAG_THRESHOLD`] long.
fn past_threshold(delta: IVec2) -> bool {
    delta.length_squared() > DRAG_THRESHOLD * DRAG_THRESHOLD
}

const EDGE_BAND: i32 = 6;
/// How far in from a display edge the visible part of a column cut off at
/// that edge starts a hold.
const HOLD_ZONE: i32 = 200;
const EDGE_DELAY: Duration = Duration::from_millis(500);
const EDGE_REPEAT: Duration = Duration::from_millis(350);

/// Where a held pointer scrolls a display's strip toward `side`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HoldZone {
    display: DisplayId,
    side: GlowSide,
    /// Screen points, end exclusive.
    x: Range<i32>,
}

#[derive(Component)]
pub struct EdgeHold {
    /// The zone as it was when the hold started. The first scroll uncovers
    /// the cut-off column that made the zone, and the hold must go on while
    /// the pointer stays put.
    zone: HoldZone,
    next_scroll: Duration,
}

/// How far apart two display edges may be and still touch.
const NEIGHBOR_TOLERANCE: u32 = 2;

/// The hold zone that holds `pointer`, if any. On each side of the pointer's
/// display, the zone covers the [`EDGE_BAND`] at an edge with no other
/// display beside it at the pointer's height, and the visible part, up to
/// [`HOLD_ZONE`] wide, of a column that the viewport edge cuts off. A column
/// that holds `dragged` makes no zone.
///
/// `snapshot` names the displays whose strip can scroll. `physical_displays`
/// lists every display, because a neighbor that shows no managed strip, such
/// as one in a native fullscreen space, is still a neighbor. A display beside
/// only part of the edge, or only diagonally across a corner, is no neighbor
/// where it does not touch.
fn hold_zone(
    snapshot: &LayoutSnapshot,
    dragged: Entity,
    physical_displays: &[(DisplayId, IRect)],
    has_warp_neighbor: impl Fn(DisplayId, GlowSide) -> bool,
    pointer: IVec2,
) -> Option<HoldZone> {
    let display = snapshot.display_under(pointer)?;
    let (bounds, viewport) = (display.bounds, display.viewport);
    let band = |side: GlowSide| {
        let touches = |other: &IRect| {
            let adjacent = match side {
                GlowSide::Left => {
                    other.min.x < bounds.min.x
                        && other.max.x.abs_diff(bounds.min.x) <= NEIGHBOR_TOLERANCE
                }
                GlowSide::Right => {
                    other.max.x > bounds.max.x
                        && other.min.x.abs_diff(bounds.max.x) <= NEIGHBOR_TOLERANCE
                }
            };
            adjacent && (other.min.y..other.max.y).contains(&pointer.y)
        };
        let neighbor = physical_displays
            .iter()
            .any(|(id, other)| *id != display.id && touches(other))
            || has_warp_neighbor(display.id, side);
        if neighbor { 0 } else { EDGE_BAND }
    };
    let cut_visible = |side: GlowSide| {
        let edge = match side {
            GlowSide::Left => viewport.min.x,
            GlowSide::Right => viewport.max.x,
        };
        let column = display
            .columns
            .iter()
            .find(|column| column.x.start < edge && edge < column.x.end)
            .filter(|column| !column.holds(dragged))?;
        let visible = match side {
            GlowSide::Left => column.x.end - edge,
            GlowSide::Right => edge - column.x.start,
        };
        Some(visible.min(HOLD_ZONE))
    };
    let left_reach =
        cut_visible(GlowSide::Left).map_or(bounds.min.x, |visible| viewport.min.x + visible);
    let right_reach =
        cut_visible(GlowSide::Right).map_or(bounds.max.x, |visible| viewport.max.x - visible);
    [
        (
            GlowSide::Left,
            bounds.min.x..left_reach.max(bounds.min.x + band(GlowSide::Left)),
        ),
        (
            GlowSide::Right,
            right_reach.min(bounds.max.x - band(GlowSide::Right))..bounds.max.x,
        ),
    ]
    .into_iter()
    .find(|(_, x)| x.contains(&x_on(bounds, pointer)))
    .map(|(side, x)| HoldZone {
        display: display.id,
        side,
        x,
    })
}

/// The pointer's x on a display with `bounds`, with the far edge counted as
/// the display's last point. [`IRect::contains`] puts that edge on the
/// display, and a pointer pushed against the edge rounds onto it.
fn x_on(bounds: IRect, pointer: IVec2) -> i32 {
    pointer.x.min(bounds.max.x - 1)
}

type EdgeStrips<'w, 's> =
    Query<'w, 's, &'static mut Position, (With<LayoutStrip>, Without<Window>)>;

fn start_edge_hold(
    drag: &Drag,
    snapshot: &LayoutSnapshot,
    moves: &DisplayMoves,
    config: &Config,
    now: Duration,
    commands: &mut Commands,
) {
    let all_displays: Vec<&Display> = moves
        .displays
        .iter()
        .map(|(_, display, _, _)| display)
        .collect();
    let physical_displays: Vec<_> = all_displays
        .iter()
        .map(|display| (display.id(), display.physical_bounds()))
        .collect();
    let has_warp_neighbor = |display_id: DisplayId, side: GlowSide| {
        all_displays
            .iter()
            .copied()
            .find(|display| display.id() == display_id)
            .is_some_and(|current| {
                crate::ecs::mouse::has_horizontal_warp_neighbor(
                    current,
                    drag.pointer.y,
                    side == GlowSide::Left,
                    all_displays.iter().copied(),
                    config,
                )
            })
    };
    if let Some(zone) = hold_zone(
        snapshot,
        drag.window,
        &physical_displays,
        has_warp_neighbor,
        drag.pointer,
    ) {
        commands.spawn(EdgeHold {
            zone,
            next_scroll: now + EDGE_DELAY,
        });
    }
}

fn drag_edge_scroll(
    state: Res<DragState>,
    time: Res<Time>,
    mut holds: Query<(Entity, &mut EdgeHold)>,
    mut parameters: bevy::ecs::system::ParamSet<(DisplayMoves, EdgeStrips)>,
    placements: Query<(&LayoutPosition, &Bounds), With<Window>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let DragState::Dragging(drag) = &*state else {
        for (entity, _) in &holds {
            commands.entity(entity).despawn();
        }
        return;
    };
    let snapshot = snapshot_of(
        drag.window,
        &parameters.p0(),
        |entity| {
            placements
                .get(entity)
                .ok()
                .map(|(position, bounds)| (position.0, bounds.0))
        },
        &config,
    );
    let mut current = None;
    for (entity, hold) in &mut holds {
        let held = snapshot.display_under(drag.pointer).is_some_and(|display| {
            display.id == hold.zone.display
                && hold.zone.x.contains(&x_on(display.bounds, drag.pointer))
        });
        if held {
            current = Some(hold);
        } else {
            commands.entity(entity).despawn();
        }
    }
    let Some(mut hold) = current else {
        let moves = parameters.p0();
        start_edge_hold(
            drag,
            &snapshot,
            &moves,
            &config,
            time.elapsed(),
            &mut commands,
        );
        return;
    };
    if time.elapsed() < hold.next_scroll {
        return;
    }
    hold.next_scroll = time.elapsed() + EDGE_REPEAT;
    let (display, side) = (hold.zone.display, hold.zone.side);
    let Some(view) = snapshot
        .managed_strip_displays
        .iter()
        .find(|view| view.id == display)
    else {
        return;
    };
    let shift = match side {
        GlowSide::Left => view
            .columns
            .iter()
            .rev()
            .find(|column| column.x.start < view.viewport.min.x)
            .map(|column| view.viewport.min.x - column.x.start),
        GlowSide::Right => view
            .columns
            .iter()
            .find(|column| column.x.end > view.viewport.max.x)
            .map(|column| view.viewport.max.x - column.x.end),
    };
    let Some(shift) = shift else {
        return;
    };
    let Some(strip) = parameters.p0().shown_strip(display) else {
        return;
    };
    if let Ok(mut position) = parameters.p1().get_mut(strip) {
        position.0.x += shift;
        commands
            .entity(strip)
            .remove::<(RepositionMarker, ManualStripOffset, Scrolling)>();
    }
}

pub struct DragEventsPlugin;

impl Plugin for DragEventsPlugin {
    fn build(&self, app: &mut App) {
        let in_progress = |state: Res<DragState>| *state != DragState::Idle;
        app.init_resource::<DragState>()
            .init_resource::<DragFeedback>()
            .init_resource::<tiling::PointerResize>()
            .init_resource::<DropUndo>()
            .init_resource::<tiling::DroppedWindow>()
            .add_systems(
                Update,
                tiling::track_resize_gesture
                    .before(super::systems::window_frame_update)
                    .in_set(super::UpdateSet::Events)
                    .run_if(on_message::<Event>.or_eager(|resize: Res<PointerResize>| {
                        !matches!(*resize, PointerResize::Idle)
                    })),
            )
            .add_observer(tiling::adopt_cancelled_native_resize)
            .add_systems(
                Update,
                poll_pressed_window
                    .before(super::systems::window_frame_update)
                    .in_set(super::UpdateSet::Events)
                    .run_if(|state: Res<DragState>| awaiting_confirmation(&state).is_some()),
            )
            .add_systems(
                Update,
                (
                    drag_events
                        .after(super::systems::window_frame_update)
                        .before(super::mouse::mouse_up_trigger)
                        // A drop focuses the window after giving it its new
                        // column's width. Run the other way round, the focus
                        // check would read the old size back from the window
                        // before the new one is committed.
                        .after(super::focus::fix_window_size_on_focus)
                        .run_if(on_message::<Event>),
                    drag_watchdog.after(drag_events).run_if(in_progress),
                    undo_tiled_drop
                        .after(super::systems::window_frame_update)
                        .after(drag_events)
                        .run_if(|undo: Res<DropUndo>| undo.pending.is_some()),
                    drag_edge_scroll
                        .after(drag_watchdog)
                        .run_if(in_progress.or_eager(resource_changed::<DragState>)),
                )
                    .in_set(super::UpdateSet::Focus)
                    .run_if(not(resource_exists::<Initializing>)),
            )
            .add_systems(
                Update,
                // After the layout, so the shape is drawn from where the
                // layout put the windows this frame. A display or layout
                // change can move the shape with the pointer still.
                (
                    drag_feedback.run_if(
                        resource_changed::<DragState>
                            .or_eager(displays_changed)
                            .or_eager(layout_changed),
                    ),
                    // An appearance switch or a config reload recolors a
                    // line even with the pointer still.
                    drag_line_color.after(drag_feedback).run_if(
                        resource_exists_and_changed::<super::SystemTheme>
                            .or_eager(resource_changed::<Config>),
                    ),
                    // Runs after `UpdateSet::Layout` so deferred `OversizedWidth`
                    // updates and post-drop `Bounds` have both landed.
                    snapshot_drop_undo.run_if(|undo: Res<DropUndo>| undo.needs_snapshot()),
                )
                    .in_set(super::UpdateSet::Housekeeping)
                    .run_if(not(resource_exists::<Initializing>)),
            )
            .add_systems(
                PostUpdate,
                show_drag_feedback.in_set(super::PostUpdateSet::Ui).run_if(
                    resource_changed::<DragFeedback>
                        .or_eager(on_message::<Event>)
                        .or_eager(drag_overlay_displays_changed),
                ),
            );
    }
}

type WindowInfo<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        Option<&'static Unmanaged>,
        Has<FocusedMarker>,
    ),
>;
type Presented<'w, 's> = Query<'w, 's, (&'static PresentedOrigin, Option<&'static TopBarHeight>)>;
type Placements<'w, 's> =
    Query<'w, 's, (&'static mut LayoutPosition, &'static mut Bounds), With<Window>>;

/// The press whose pointer has passed the drag threshold and whose window
/// has not yet been seen to follow it.
fn awaiting_confirmation(state: &DragState) -> Option<&Press> {
    match state {
        DragState::Pressed(press) | DragState::Released { press, .. }
            if press.moved_at.is_some() =>
        {
            Some(press)
        }
        _ => None,
    }
}

/// Reports a pressed window's move as soon as its own frame shows it.
///
/// An app's `WindowMoved` notification can reach the engine long after the
/// window moved: the window ID lookup behind it took 188ms on a native rig,
/// past the confirm window. While a press waits for its window to follow
/// the pointer, its frame is read each frame instead, and a changed frame is
/// reported as a move. [`step`] still requires the move to match the
/// pointer within the confirm window, so a text selection, which moves no
/// window, never becomes a drag.
fn poll_pressed_window(
    state: Res<DragState>,
    mut windows: Query<&mut Window>,
    mut messages: bevy::ecs::message::MessageWriter<Event>,
) {
    let Some(press) = awaiting_confirmation(&state) else {
        return;
    };
    let Ok(mut window) = windows.get_mut(press.window) else {
        return;
    };
    // The engine's own write to the window is still on its way. Reading
    // would wait on the app every frame, and a frame that changed now would
    // be the engine's move, not the user's. The next frame polls again.
    if window.write_pending() {
        return;
    }
    if window
        .update_frame()
        .is_ok_and(|frame| frame.min != press.frame.min)
    {
        messages.write(Event::WindowMoved {
            window_id: window.id(),
        });
    }
}

#[derive(SystemParam)]
pub(super) struct DragEventEnv<'w, 's> {
    state: ResMut<'w, DragState>,
    time: Res<'w, Time>,
    window_manager: Res<'w, WindowManager>,
    windows: WindowInfo<'w, 's>,
    placements: Placements<'w, 's>,
    presented: Presented<'w, 's>,
    moves: DisplayMoves<'w, 's>,
    config: Res<'w, Config>,
    native: ResMut<'w, NativeMembership>,
    undo: ResMut<'w, DropUndo>,
    dropped: ResMut<'w, tiling::DroppedWindow>,
    resize: Res<'w, PointerResize>,
}

/// Feeds mouse and window events to [`step`] and applies the drops it asks
/// for.
pub(super) fn drag_events(
    mut messages: MessageReader<Event>,
    mut env: DragEventEnv,
    mut commands: Commands,
) {
    let now = env.time.elapsed();
    for event in messages.read() {
        let Some(input) = drag_input(event, now, &env) else {
            continue;
        };
        if *env.state == DragState::Idle && !matches!(input, DragInput::Down { .. }) {
            continue;
        }

        let (next, effects) = {
            let snapshot = OnceCell::new();
            let hit = |dragged, pointer| {
                let snapshot = snapshot.get_or_init(|| {
                    snapshot_of(
                        dragged,
                        &env.moves,
                        |entity| {
                            env.placements
                                .get(entity)
                                .ok()
                                .map(|(position, bounds)| (position.0, bounds.0))
                        },
                        &env.config,
                    )
                });
                hit_test(snapshot, dragged, pointer, |id| {
                    stack_limit(snapshot, id, &env.config)
                })
            };
            step(env.state.clone(), input, now, &hit)
        };
        let accepted_press = matches!(
            input,
            DragInput::Down {
                button: MouseButton::Left,
                ..
            }
        ) && matches!(next, DragState::Pressed(_));
        let confirmed_drag = next.is_dragging();
        if effects.is_empty() {
            restore_ended_hold(&env.state, &next, &env.moves, &mut env.placements);
        }
        // Written only when it differs, so a drag held still does not
        // count as a change and rebuild the feedback.
        env.state.set_if_neq(next);
        if confirmed_drag {
            env.undo.clear();
        }
        if accepted_press {
            env.undo.drag_strip = None;
        }
        if let Some(held) = env.state.held_window()
            && env.undo.drag_strip.is_none_or(|(w, ..)| w != held)
        {
            env.undo.drag_strip = env
                .moves
                .strips
                .iter()
                .find(|(_, strip, _, _, _)| strip.contains(held))
                .map(|(strip, _, position, _, _)| (held, strip, position.0));
        } else if effects.is_empty() && !env.state.holds_window() {
            env.undo.drag_strip = None;
        }

        for DragEffect::Drop { window, target } in effects {
            debug!("dropping {window} at {target:?}");
            let focused = env
                .windows
                .get(window)
                .is_ok_and(|(_, _, _, focused)| focused);
            let drag_strip = env.undo.drag_strip.take();
            env.undo.pending =
                undo_for(window, target, now, drag_strip, &env.moves, &env.placements);
            env.undo.fresh = env.undo.pending.is_some();
            if let Ok((_, bounds)) = env.placements.get(window) {
                env.dropped
                    .dropped(window, bounds.0, now + TILED_DROP_WINDOW);
            }
            let carried = carried_off(window, target, &env.windows, &env.moves);
            apply_drop(
                DropSpec {
                    window,
                    target,
                    focused,
                    carried,
                },
                &mut env.moves,
                &mut env.placements,
                &mut commands,
                &mut env.native,
            );
            if let Some(pending) = env.undo.pending.as_mut()
                && let Ok((_, strip, ..)) = env.moves.strips.get(pending.strip)
            {
                pending.after_layout = Some(strip.clone());
            }
        }
    }
}

/// The drag input `event` makes, if it makes one.
fn drag_input(event: &Event, now: Duration, env: &DragEventEnv) -> Option<DragInput> {
    let find = |window_id| {
        env.windows
            .iter()
            .find(|(_, window, _, _)| window.id() == window_id)
    };
    // macOS may report either tab of a native tab group as the one that
    // moved, so a move of any tab counts as a move of the pressed one.
    let pressed_tab = |entity: Entity| match &*env.state {
        DragState::Pressed(press) | DragState::Released { press, .. }
            if press.window != entity
                && env.moves.strips.iter().any(|(_, strip, _, _, _)| {
                    strip
                        .tab_group(press.window)
                        .is_some_and(|group| group.contains(&entity))
                }) =>
        {
            press.window
        }
        _ => entity,
    };
    let input = match event {
        Event::MouseDown {
            point,
            button,
            window_id,
            clicks,
            ..
        } => {
            // A multi-click (such as a title-bar double-click to maximize or
            // restore) never starts a window drag, and ends any pending
            // press/release hold from the first click so layout and the
            // picture cover run on the same frame as the toggle.
            let window = if *clicks > 1 {
                None
            } else {
                // The window the tap saw under the press, because by now the
                // pressed window may have moved off the point.
                let on_top = window_id.and_then(find).or_else(|| {
                    env.window_manager
                        .find_window_at_point(point)
                        .ok()
                        .and_then(find)
                });
                pressed_window(
                    origin_from(*point),
                    on_top,
                    &env.moves,
                    &env.presented,
                    &env.placements,
                )
                .map(|window| PressedWindow {
                    on_resize_edge: env.resize.resizes(window.entity, now),
                    ..window
                })
            };
            DragInput::Down {
                point: origin_from(*point),
                button: *button,
                window,
            }
        }
        Event::MouseDragged {
            point,
            button: MouseButton::Left,
            ..
        } => DragInput::Dragged {
            point: origin_from(*point),
        },
        Event::MouseUp {
            point,
            button: MouseButton::Left,
            ..
        } => DragInput::Up {
            point: origin_from(*point),
        },
        Event::MouseMoved { point, .. } => DragInput::Moved {
            point: origin_from(*point),
        },
        Event::WindowMoved { window_id } => {
            let (entity, window, _, _) = find(*window_id)?;
            DragInput::WindowMoved {
                window: pressed_tab(entity),
                frame: window.frame(),
            }
        }
        Event::WindowResized { window_id } => {
            let (entity, _, _, _) = find(*window_id)?;
            DragInput::WindowResized {
                window: pressed_tab(entity),
            }
        }
        _ => return None,
    };
    Some(input)
}

/// Per axis, whether `frame` has an edge on the matching edge of a display.
fn screen_edges(frame: IRect, moves: &DisplayMoves) -> BVec2 {
    let near = |a: i32, b: i32| (a - b).abs() <= MOVE_TOLERANCE;
    moves
        .displays
        .iter()
        .fold(BVec2::FALSE, |edges, (_, display, _, _)| {
            let bounds = display.bounds();
            edges
                | BVec2::new(
                    near(frame.min.x, bounds.min.x) || near(frame.max.x, bounds.max.x),
                    near(frame.min.y, bounds.min.y) || near(frame.max.y, bounds.max.y),
                )
        })
}

/// The window a press at `point` landed on, given the window the window
/// server reports on top there now.
///
/// A tiled window is found where the layout last presented it, not by its
/// live frame. The tap can hand over a whole gesture in one update, and by
/// then the window has already followed the pointer away from the press.
/// The presented origin also gives the frame the window had when it was
/// pressed, including the offsets of a window parked as an edge sliver.
fn pressed_window(
    point: IVec2,
    on_top: Option<(Entity, &Window, Option<&Unmanaged>, bool)>,
    moves: &DisplayMoves,
    presented: &Presented,
    placements: &Placements,
) -> Option<PressedWindow> {
    let slots = moves
        .strips
        .iter()
        .flat_map(|(_, strip, _, _, _)| {
            strip.all_windows().into_iter().filter_map(|entity| {
                let (origin, top_bar) = presented.get(entity).ok()?;
                // An app can resize its window after the layout placed it,
                // so the size comes from the current bounds.
                let (_, bounds) = placements.get(entity).ok()?;
                let frame = IRect::from_corners(origin.0, origin.0 + bounds.0);
                let height = top_bar.map_or(FALLBACK_TOP_BAR_HEIGHT, |height| height.0);
                frame.contains(point).then_some((entity, frame, height))
            })
        })
        .collect::<Vec<_>>();
    let tiled = |(entity, frame, top_bar_height): (Entity, IRect, i32)| PressedWindow {
        entity,
        frame,
        top_bar_height,
        tiled: true,
        screen_edges: screen_edges(frame, moves),
        on_resize_edge: false,
    };

    if let Some((entity, window, unmanaged, _)) = on_top {
        // Of the tiled windows whose slot holds the press, such as the tabs
        // of a group, the one on top is the one pressed.
        if let Some(slot) = slots.iter().find(|(slotted, _, _)| *slotted == entity) {
            return Some(tiled(*slot));
        }
        let floating = unmanaged.is_some()
            || !moves
                .strips
                .iter()
                .any(|(_, strip, _, _, _)| strip.contains(entity));
        if floating {
            return Some(PressedWindow {
                entity,
                frame: window.frame(),
                top_bar_height: FALLBACK_TOP_BAR_HEIGHT,
                tiled: false,
                screen_edges: BVec2::FALSE,
                on_resize_edge: false,
            });
        }
    }
    slots.first().copied().map(tiled)
}

#[derive(SystemParam)]
pub(super) struct DragWatchdogEnv<'w, 's> {
    state: ResMut<'w, DragState>,
    time: Res<'w, Time>,
    window_manager: Res<'w, WindowManager>,
    windows: WindowInfo<'w, 's>,
    placements: Placements<'w, 's>,
    moves: DisplayMoves<'w, 's>,
    native: ResMut<'w, NativeMembership>,
    dropped: ResMut<'w, tiling::DroppedWindow>,
}

/// Ends a press or drag the tap never saw end: the button reads as up, or
/// nothing has come for a long time, or the window it holds is gone. A
/// lost release would otherwise keep [`DragState::holds_window`] true and
/// stop every later focus from centering its window.
pub(super) fn drag_watchdog(mut env: DragWatchdogEnv, mut commands: Commands) {
    let Some(window) = env.state.window() else {
        return;
    };
    let gone = env
        .windows
        .get(window)
        .ok()
        .is_none_or(|(_, _, unmanaged, _)| unmanaged.is_some())
        || !env
            .moves
            .strips
            .iter()
            .any(|(_, strip, _, _, _)| strip.contains(window));
    let input = if gone {
        DragInput::WindowGone { window }
    } else {
        DragInput::Tick {
            button_down: env.window_manager.left_button_down(),
        }
    };
    // Neither input asks where the pointer is.
    let home = |_, _| DropTarget::Home;
    let (next, effects) = step(env.state.clone(), input, env.time.elapsed(), &home);
    if effects.is_empty() {
        restore_ended_hold(&env.state, &next, &env.moves, &mut env.placements);
    }
    env.state.set_if_neq(next);
    for DragEffect::Drop { window, target } in effects {
        let focused = env
            .windows
            .get(window)
            .is_ok_and(|(_, _, _, focused)| focused);
        if let Ok((_, bounds)) = env.placements.get(window) {
            env.dropped
                .dropped(window, bounds.0, env.time.elapsed() + TILED_DROP_WINDOW);
        }
        let carried = carried_off(window, target, &env.windows, &env.moves);
        apply_drop(
            DropSpec {
                window,
                target,
                focused,
                carried,
            },
            &mut env.moves,
            &mut env.placements,
            &mut commands,
            &mut env.native,
        );
    }
}

/// Whether any display was added or changed since the last check.
fn displays_changed(displays: Query<(), Changed<Display>>) -> bool {
    !displays.is_empty()
}

type MovedStrips<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<LayoutStrip>,
        Or<(Changed<LayoutStrip>, Changed<Position>)>,
    ),
>;
type MovedWindows<'w, 's> =
    Query<'w, 's, (), (With<Window>, Or<(Changed<LayoutPosition>, Changed<Bounds>)>)>;

/// Whether the layout moved a strip or any window's slot or size since the
/// last check.
fn layout_changed(strips: MovedStrips, windows: MovedWindows) -> bool {
    !strips.is_empty() || !windows.is_empty()
}

/// Keeps [`DragFeedback`] on what the overlay should show for the drag
/// state, which hides it whenever no drag would move a window.
fn drag_feedback(
    mut state: ResMut<DragState>,
    mut feedback: ResMut<DragFeedback>,
    moves: DisplayMoves,
    placements: Query<(&LayoutPosition, &Bounds), With<Window>>,
    config: Res<Config>,
    theme: Option<Res<super::SystemTheme>>,
) {
    let (shape, glow) = match &*state {
        DragState::Dragging(drag) => {
            let snapshot = snapshot_of(
                drag.window,
                &moves,
                |entity| {
                    placements
                        .get(entity)
                        .ok()
                        .map(|(position, bounds)| (position.0, bounds.0))
                },
                &config,
            );
            let target = hit_test(&snapshot, drag.window, drag.pointer, |id| {
                stack_limit(&snapshot, id, &config)
            });
            let mut next = drag.clone();
            next.target = target;
            state.set_if_neq(DragState::Dragging(next));
            (
                overlay_shape(&state, &snapshot),
                edge_glow(&state, &snapshot),
            )
        }
        _ => (None, None),
    };
    let line_color = if matches!(shape, Some(OverlayShape::Line(_))) || glow.is_some() {
        config.border_color(theme.is_some_and(|theme| theme.is_dark))
    } else {
        feedback.line_color
    };
    feedback.set_if_neq(DragFeedback {
        shape,
        glow,
        line_color,
    });
}

/// Samples the line color again for a line already shown, without
/// rebuilding the layout snapshot.
fn drag_line_color(
    mut feedback: ResMut<DragFeedback>,
    config: Res<Config>,
    theme: Option<Res<super::SystemTheme>>,
) {
    if !matches!(feedback.shape, Some(OverlayShape::Line(_))) && feedback.glow.is_none() {
        return;
    }
    let line_color = config.border_color(theme.is_some_and(|theme| theme.is_dark));
    let shape = feedback.shape;
    let glow = feedback.glow;
    feedback.set_if_neq(DragFeedback {
        shape,
        glow,
        line_color,
    });
}

fn drag_overlay_displays_changed(
    changed: Query<(), Changed<Display>>,
    mut removed: RemovedComponents<Display>,
) -> bool {
    let removed = removed.read().count() > 0;
    !changed.is_empty() || removed
}

/// Draws [`DragFeedback`] when it changes. The line takes the focus border's
/// color.
///
/// A display change closes the overlay windows and draws again, even when
/// the shape is the same. The windows and the conversion from screen points
/// both follow the screens, and a resolution change can leave a shape's
/// screen points as they were.
type ShownMark = (Option<OverlayShape>, (f64, f64, f64));

fn show_drag_feedback(
    feedback: Res<DragFeedback>,
    mut messages: MessageReader<Event>,
    changed_displays: Query<(), Changed<Display>>,
    mut removed_displays: RemovedComponents<Display>,
    overlay: Option<NonSendMut<DragOverlayHandle>>,
    mut shown_mark: bevy::ecs::system::Local<Option<ShownMark>>,
) {
    let display_event = messages.read().fold(false, |seen, event| {
        seen | matches!(
            event,
            Event::DisplayAdded { .. }
                | Event::DisplayRemoved { .. }
                | Event::DisplayMoved { .. }
                | Event::DisplayResized { .. }
                | Event::DisplayConfigured { .. }
                | Event::DisplayChanged
        )
    });
    let screens_changed =
        display_event | !changed_displays.is_empty() | (removed_displays.read().count() > 0);
    if !screens_changed && !feedback.is_changed() {
        return;
    }
    let Some(mut overlay) = overlay else {
        return;
    };
    let overlay = &mut overlay.0;
    if screens_changed {
        overlay.remove();
        *shown_mark = None;
    }
    let mark_key = (
        feedback.shape,
        if matches!(feedback.shape, Some(OverlayShape::Line(_))) {
            feedback.line_color
        } else {
            (0.0, 0.0, 0.0)
        },
    );
    if *shown_mark != Some(mark_key) {
        match feedback.shape {
            Some(OverlayShape::Line(line)) => overlay.show_line(line, feedback.line_color),
            Some(OverlayShape::Refusal(square)) => overlay.show_refusal(square),
            None => overlay.hide(),
        }
        *shown_mark = Some(mark_key);
    }
    overlay.set_glow(feedback.glow, feedback.line_color);
}

/// The stack limit of display `id`, from the height its layout uses.
fn stack_limit(snapshot: &LayoutSnapshot, id: DisplayId, config: &Config) -> usize {
    snapshot
        .managed_strip_displays
        .iter()
        .find(|display| display.id == id)
        .map_or(1, |display| {
            effective_stack_limit(config, display.viewport.height())
        })
}

fn snapshot_of(
    dragged: Entity,
    moves: &DisplayMoves,
    layout_slot: impl Fn(Entity) -> Option<(IVec2, IVec2)>,
    config: &Config,
) -> LayoutSnapshot {
    if !moves
        .strips
        .iter()
        .any(|(_, strip, _, _, _)| strip.contains(dragged))
    {
        return LayoutSnapshot::default();
    }
    LayoutSnapshot {
        managed_strip_displays: moves
            .displays
            .iter()
            .filter_map(|(_, display, dock, _)| {
                let strip_entity = moves.shown_strip(display.id())?;
                let (_, strip, strip_position, _, _) = moves.strips.get(strip_entity).ok()?;
                let viewport = display.actual_display_bounds(dock, config);
                let origin = strip_position.0;
                let slot = |entity: Entity| {
                    layout_slot(entity).map(|(position, size)| (position + origin, size))
                };

                let columns = strip
                    .columns()
                    .enumerate()
                    .filter_map(|(index, column)| {
                        let (items, kind) = match column {
                            Column::Single(entity) => (vec![vec![*entity]], ColumnKind::Tiled),
                            Column::Fullscreen(entity) => {
                                (vec![vec![*entity]], ColumnKind::Fullscreen)
                            }
                            // A drop into a maximized column restores it first.
                            Column::Tabs(_) | Column::Maximized(_) => {
                                (vec![column.window_iter().collect()], ColumnKind::Tiled)
                            }
                            Column::Stack(items) => (
                                items
                                    .iter()
                                    .map(|item| item.window_iter().collect())
                                    .collect(),
                                ColumnKind::Tiled,
                            ),
                        };
                        let width = column
                            .window_iter()
                            .filter_map(slot)
                            .map(|(_, size)| size.x)
                            .max()?;
                        let tops = items
                            .iter()
                            .map(|windows: &Vec<Entity>| {
                                windows
                                    .first()
                                    .and_then(|entity| slot(*entity))
                                    .map(|(origin, _)| origin)
                            })
                            .collect::<Option<Vec<_>>>()?;
                        let left = tops.first()?.x;
                        let bands = items
                            .into_iter()
                            .enumerate()
                            .map(|(at, windows)| {
                                let top = tops[at].y;
                                let bottom = tops.get(at + 1).map_or(viewport.max.y, |next| next.y);
                                Band {
                                    windows,
                                    y: top..bottom.max(top),
                                }
                            })
                            .collect();
                        Some(ColumnSnap {
                            index,
                            x: left..left + width,
                            bands,
                            kind,
                        })
                    })
                    .collect();

                Some(DisplaySnap {
                    id: display.id(),
                    bounds: display.physical_bounds(),
                    viewport,
                    columns,
                })
            })
            .collect(),
    }
}

/// The undo for a drop of `window` that moves it within its own strip.
fn undo_for(
    window: Entity,
    target: DropTarget,
    now: Duration,
    drag_strip: Option<(Entity, Entity, Origin)>,
    moves: &DisplayMoves,
    placements: &Placements,
) -> Option<Undo> {
    let (strip, layout, current_strip_pos, parent, _) = moves
        .strips
        .iter()
        .find(|(_, strip, _, _, _)| strip.contains(window))?;
    let display = match target {
        DropTarget::IntoColumn { display, .. } | DropTarget::NewColumn { display, .. } => display,
        DropTarget::Home | DropTarget::Refused { .. } => return None,
    };
    let (_, source, _, _) = moves.displays.get(parent.parent()).ok()?;
    if source.id() != display {
        return None;
    }
    let layout_position = placements.get(window).ok()?.0.0;
    let strip_position = drag_strip
        .filter(|&(w, s, _)| w == window && s == strip)
        .map_or(current_strip_pos.0, |(_, _, pos)| pos);
    let sizes = layout
        .all_windows()
        .into_iter()
        .filter_map(|entity| {
            Some((
                entity,
                placements.get(entity).ok()?.1.0,
                moves.width_ratios.get(entity).ok().map(|share| share.0),
            ))
        })
        .collect();
    Some(Undo {
        window,
        until: now + TILED_DROP_WINDOW,
        qualified: false,
        strip,
        layout: layout.clone(),
        after_layout: None,
        after_sizes: None,
        sizes,
        layout_position,
        strip_position,
    })
}

fn strip_sizes(
    strip: &LayoutStrip,
    mut read: impl FnMut(Entity) -> Option<(Size, bool)>,
) -> Option<Vec<(Entity, Size, bool)>> {
    strip
        .all_windows()
        .into_iter()
        .map(|entity| {
            let (size, oversized) = read(entity)?;
            Some((entity, size, oversized))
        })
        .collect()
}

type SnapshotWindowSizes<'w, 's> = Query<
    'w,
    's,
    (
        &'static Bounds,
        Option<&'static ResizeMarker>,
        Has<OversizedWidth>,
    ),
    With<Window>,
>;

type UndoWindowState<'w, 's> =
    Query<'w, 's, (Option<&'static ResizeMarker>, Has<OversizedWidth>), With<Window>>;

impl Undo {
    fn matches_strip(
        &self,
        current: &LayoutStrip,
        placements: &Placements,
        window_state: &UndoWindowState,
    ) -> bool {
        let expected_layout = self.after_layout.as_ref().unwrap_or(&self.layout);
        if !current.same_arrangement(expected_layout) {
            return false;
        }
        let Some(expected) = self.after_sizes.as_ref() else {
            return true;
        };
        let actual = strip_sizes(current, |entity| {
            let (_, bounds) = placements.get(entity).ok()?;
            let (resize, oversized) = window_state.get(entity).ok()?;
            Some((resize.map_or(bounds.0, |resize| resize.0), oversized))
        });
        actual.as_deref() == Some(expected.as_slice())
    }
}

fn snapshot_drop_undo(
    mut undo: ResMut<DropUndo>,
    strips: Query<&LayoutStrip>,
    windows: SnapshotWindowSizes,
) {
    let Some(pending) = undo.pending.as_mut() else {
        return;
    };
    let expected_layout = pending.after_layout.as_ref().unwrap_or(&pending.layout);
    let snapshot = strips
        .get(pending.strip)
        .ok()
        .filter(|current| current.same_arrangement(expected_layout))
        .and_then(|current| {
            strip_sizes(current, |entity| {
                let (bounds, resize, oversized) = windows.get(entity).ok()?;
                Some((resize.map_or(bounds.0, |resize| resize.0), oversized))
            })
        });
    if let Some(sizes) = snapshot {
        pending.after_sizes = Some(sizes);
    } else {
        undo.clear();
    }
}

#[derive(SystemParam)]
pub(super) struct UndoDropEnv<'w, 's> {
    undo: ResMut<'w, DropUndo>,
    drag_state: Res<'w, DragState>,
    time: Res<'w, Time>,
    tiles: Query<'w, 's, &'static NativeResizeStart>,
    strips: Query<
        'w,
        's,
        (
            &'static mut LayoutStrip,
            &'static mut Position,
            &'static ChildOf,
        ),
        Without<Window>,
    >,
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    config: Res<'w, Config>,
    placements: Placements<'w, 's>,
    window_state: UndoWindowState<'w, 's>,
}

/// Undoes a drop when macOS tiles the dropped window instead: the strip and
/// its sizes go back to how they were before the drop, and the window keeps
/// focus.
pub(super) fn undo_tiled_drop(mut env: UndoDropEnv, mut commands: Commands) {
    if env.drag_state.is_dragging() {
        env.undo.clear();
        return;
    }
    if std::mem::take(&mut env.undo.fresh) {
        return;
    }
    let Some(pending) = env.undo.pending.as_mut() else {
        return;
    };
    let strip_changed = env
        .strips
        .get(pending.strip)
        .ok()
        .is_none_or(|(current, ..)| {
            !pending.matches_strip(current, &env.placements, &env.window_state)
        });
    if strip_changed {
        env.undo.clear();
        return;
    }
    let start = env.tiles.get(pending.window).ok().copied();
    let restoring = start.is_some_and(|start| {
        start.restores_tile()
            && (pending.qualified || env.time.elapsed() <= pending.until || start.snap_candidate())
    });
    if restoring {
        pending.qualified = true;
    }
    if env.drag_state.holds_window() {
        return;
    }
    if !pending.qualified {
        let observing_candidate = start.is_some_and(|start| start.observing_snap_candidate());
        if env.time.elapsed() > pending.until && !observing_candidate {
            env.undo.clear();
        }
        return;
    }
    let Some(undone) = env.undo.pending.take() else {
        return;
    };
    restore_undone_drop(undone, start, &mut env, &mut commands);
}

fn restore_undone_drop(
    undone: Undo,
    start: Option<NativeResizeStart>,
    env: &mut UndoDropEnv,
    commands: &mut Commands,
) {
    let Undo {
        window,
        strip,
        layout,
        sizes,
        layout_position,
        strip_position,
        ..
    } = undone;
    let Ok((mut current, mut current_strip_pos, parent)) = env.strips.get_mut(strip) else {
        return;
    };
    // A window that came or went meanwhile would be lost or doubled.
    let mut before = layout.all_windows();
    let mut now = current.all_windows();
    before.sort_unstable();
    now.sort_unstable();
    if before != now {
        return;
    }
    *current = layout;
    let mut home = None;
    for (entity, size, width_ratio) in sizes {
        if let Ok((mut position, mut bounds)) = env.placements.get_mut(entity) {
            bounds.0 = size;
            position.set_changed();
        }
        if let Some(share) = width_ratio {
            commands.set_width_share(entity, share);
        } else if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<WidthRatio>();
        }
        if entity == window {
            home = Some(size);
        }
    }
    // The tile restore goes on, now for the window's own slot, so a tile
    // that macOS finishes after the undo still goes back there.
    if let Some(size) = home {
        let restored_strip =
            env.displays
                .get(parent.parent())
                .ok()
                .map_or(strip_position, |(display, dock)| {
                    let viewport = display.actual_display_bounds(dock, &env.config);
                    origin_exposing(layout_position, size, strip_position, viewport)
                });
        if current_strip_pos.0 != restored_strip {
            current_strip_pos.0 = restored_strip;
        }
        if let Ok(mut strip_commands) = commands.get_entity(strip) {
            strip_commands.try_remove::<(RepositionMarker, ManualStripOffset, Scrolling)>();
        }
        let origin = layout_position + restored_strip;
        commands.reposition_entity(window, origin);
        commands.resize_entity(window, size);
        if let Ok(mut entity_commands) = commands.get_entity(window) {
            if let Some(start) = start.filter(tiling::NativeResizeStart::restores_tile) {
                entity_commands.try_insert(start.retarget(origin, size));
            } else if start.is_some() {
                entity_commands.try_remove::<NativeResizeStart>();
            }
        }
    }
    commands.ensure_visible(window);
    commands.focus_entity(window, false);
}

/// Whether `window` is on a display other than the one that a drop at
/// `target` puts it on. With "Displays have separate Spaces" on, macOS moves
/// a window onto the display that holds most of it during a drag, whatever
/// the pointer does.
fn carried_off(
    window: Entity,
    target: DropTarget,
    windows: &WindowInfo,
    moves: &DisplayMoves,
) -> bool {
    let Ok((_, shown, _, _)) = windows.get(window) else {
        return false;
    };
    let destination = match target {
        DropTarget::IntoColumn { display, .. } | DropTarget::NewColumn { display, .. } => {
            Some(display)
        }
        DropTarget::Home | DropTarget::Refused { .. } => moves
            .strips
            .iter()
            .find(|(_, strip, _, _, _)| strip.contains(window))
            .and_then(|(_, _, _, child, _)| moves.displays.get(child.parent()).ok())
            .map(|(_, display, _, _)| display.id()),
    };
    let center = shown.frame().center();
    moves
        .displays
        .iter()
        .find(|(_, display, _, _)| display.bounds().contains(center))
        .is_some_and(|(_, display, _, _)| Some(display.id()) != destination)
}

struct DropSpec {
    window: Entity,
    target: DropTarget,
    focused: bool,
    carried: bool,
}

fn apply_cross_display_drop(
    window: Entity,
    (display, placement, carried, restored_share): (
        CGDirectDisplayID,
        Placement,
        bool,
        Option<f64>,
    ),
    moves: &mut DisplayMoves,
    placements: &mut Placements,
    commands: &mut Commands,
    native: &mut NativeMembership,
) {
    let size = placements.get(window).ok().map(|(_, bounds)| bounds.0);
    let transfer = size.and_then(|size| {
        moves.move_to_display(
            window,
            display,
            placement,
            size,
            |entity| {
                placements.get(entity).ok().map(|(position, bounds)| {
                    IRect::from_corners(position.0, position.0 + bounds.0)
                })
            },
            commands,
        )
    });
    if let Some(transfer) = transfer {
        if let Some(share) = restored_share {
            for member in &transfer.members {
                commands.set_width_share(*member, share);
            }
        }
        tiling::supersede_native_resize(&transfer.members, commands);
        restore_drop_members(&transfer.members, placements);
        native.placed(transfer.members, transfer.maximized, carried);
        if let Some(dest_strip) = transfer.strip {
            if let Ok(mut strip_commands) = commands.get_entity(dest_strip) {
                strip_commands.try_insert(ActiveWorkspaceMarker);
            }
            if let Ok((_, _, _, parent, _)) = moves.strips.get(dest_strip)
                && let Ok(mut display_commands) = commands.get_entity(parent.parent())
            {
                display_commands.try_insert(ActiveDisplayMarker);
            }
        }
    } else if let Some((_, strip, _, _, _)) = moves
        .strips
        .iter()
        .find(|(_, strip, _, _, _)| strip.contains(window))
    {
        let members = strip.tab_group(window).unwrap_or_else(|| vec![window]);
        restore_drop_members(&members, placements);
        native.placed(members, None, carried);
    }
    commands.ensure_visible(window);
    commands.focus_entity(window, false);
}

/// Moves `drop.window` to `drop.target` in its strip, then sends it to its
/// slot, which is its old one for [`DropTarget::Home`] and a refusal.
/// `drop.carried` says that macOS had moved the window off the display the
/// drop puts it on.
fn apply_drop(
    drop: DropSpec,
    moves: &mut DisplayMoves,
    placements: &mut Placements,
    commands: &mut Commands,
    native: &mut NativeMembership,
) {
    let DropSpec {
        window,
        target,
        focused,
        carried,
    } = drop;
    let restored_share = restore_joined_column(window, target, moves, placements, commands);
    let Some((source, _, _, source_display, _)) = moves
        .strips
        .iter()
        .find(|(_, strip, _, _, _)| strip.contains(window))
    else {
        return;
    };
    let source_display = source_display.parent();
    let destination = match target {
        DropTarget::IntoColumn {
            display,
            column,
            slot,
        } => Some((display, Placement::Into(column, slot))),
        DropTarget::NewColumn { display, index } => Some((display, Placement::Column(index))),
        DropTarget::Home | DropTarget::Refused { .. } => None,
    };
    if let Some((display, placement)) = destination
        && moves
            .displays
            .get(source_display)
            .is_ok_and(|(_, source, _, _)| source.id() != display)
    {
        apply_cross_display_drop(
            window,
            (display, placement, carried, restored_share),
            moves,
            placements,
            commands,
            native,
        );
        return;
    }
    let Ok((_, mut strip, _, _, _)) = moves.strips.get_mut(source) else {
        return;
    };
    // A native tab group moves as one, so every tab goes where it goes.
    let members = strip.tab_group(window).unwrap_or_else(|| vec![window]);
    let source_can_move = tiling::tiled_in(&strip, window);

    let accepted = match target {
        DropTarget::IntoColumn { column, slot, .. } => {
            let destination_can_join = strip
                .get(column)
                .is_ok_and(|column| !matches!(column, Column::Fullscreen(_)));
            let mut joined_width = None;
            let mut joined_share = None;
            if destination_can_join && strip.index_of(window).ok() != Some(column) {
                // The window takes the width and share of the column it joins,
                // even as its new top window.
                joined_width = strip.get(column).ok().and_then(|column| {
                    column.width(&|entity| {
                        placements.get(entity).ok().map(|(position, bounds)| {
                            IRect::from_corners(position.0, position.0 + bounds.0)
                        })
                    })
                });
                joined_share = restored_share.or_else(|| {
                    strip
                        .get(column)
                        .ok()
                        .and_then(crate::ecs::layout::Column::top)
                        .and_then(|top| moves.width_ratios.get(top).ok())
                        .map(|share| share.0)
                });
            }
            let accepted =
                destination_can_join && strip.insert_into_column(window, column, slot).is_ok();
            if accepted {
                for member in &members {
                    if let Some(width) = joined_width
                        && let Ok((_, mut bounds)) = placements.get_mut(*member)
                    {
                        bounds.0.x = width;
                    }
                    if let Some(share) = joined_share {
                        commands.set_width_share(*member, share);
                    }
                }
            }
            accepted
        }
        DropTarget::NewColumn { index, .. } => strip.insert_as_column(window, index).is_ok(),
        DropTarget::Refused { .. } | DropTarget::Home => false,
    };
    if source_can_move && accepted {
        tiling::supersede_native_resize(&members, commands);
    }

    // The user's drag left the window where it was released. Marking its
    // slot changed sends it there, even when the slot did not move.
    restore_drop_members(&members, placements);
    native.placed(members, None, carried);
    commands.ensure_visible(window);
    if !focused {
        commands.focus_entity(window, false);
    }
}

/// Restores a maximized window whose column `window` is dropped into, where
/// it stands, so `window` joins it at the width and share it had before.
fn restore_joined_column(
    window: Entity,
    target: DropTarget,
    moves: &mut DisplayMoves,
    placements: &mut Placements,
    commands: &mut Commands,
) -> Option<f64> {
    let DropTarget::IntoColumn {
        display, column, ..
    } = target
    else {
        return None;
    };
    let viewport = moves
        .displays
        .iter()
        .find(|(_, shown, _, _)| shown.id() == display)
        .and_then(|(entity, ..)| moves.viewport(entity))?;
    let (_, mut strip, ..) = moves
        .shown_strip(display)
        .and_then(|strip| moves.strips.get_mut(strip).ok())?;
    let top = strip
        .get(column)
        .ok()
        .and_then(crate::ecs::layout::Column::top)
        .filter(|top| *top != window && strip.maximized(*top).is_some())?;
    let restored = restore_tiled(top, &mut strip, RestoreTo::Here, viewport, commands)?;
    // The join reads the column's width before the restore's commands apply.
    for member in strip
        .get(column)
        .iter()
        .flat_map(|column| column.window_iter())
    {
        if let Ok((_, mut bounds)) = placements.get_mut(member) {
            bounds.0 = restored.size;
        }
    }
    Some(restored.width_share)
}

fn restore_ended_hold(
    previous: &DragState,
    next: &DragState,
    moves: &DisplayMoves,
    placements: &mut Placements,
) {
    if previous.holds_window()
        && !next.holds_window()
        && let Some(window) = previous.window()
    {
        let members = moves
            .strips
            .iter()
            .find_map(|(_, strip, _, _, _)| strip.tab_group(window))
            .unwrap_or_else(|| vec![window]);
        restore_drop_members(&members, placements);
    }
}

fn restore_drop_members(members: &[Entity], placements: &mut Placements) {
    for &member in members {
        if let Ok((mut position, _)) = placements.get_mut(member) {
            position.set_changed();
        }
    }
}
